//! A tenant's edge count, remembered between `get_stats` calls.
//!
//! Counting a tenant's edges scans whole tables: `co_occurs_with` is
//! partitioned by `entity_a`, not by tenant, so `count(*) ... WHERE tenant_id
//! = ? ALLOW FILTERING` reads every row. On 2026-09-28 that was 193,181 rows
//! taking 10–49 s depending on node and machine load, past the driver's 30 s
//! request timeout, so every `get_stats` reported the edge count unavailable.
//!
//! The count changes slowly and `get_stats` is a health read, so the last
//! answer is served for [`EDGE_COUNT_TTL`] and recounted after. A recount that
//! fails serves the previous answer marked STALE with its age and the error —
//! a designed, labelled fallback, never a silent number.
//!
//! At most one recount runs at a time, and a failed one is not retried for
//! [`RECOUNT_FAILURE_BACKOFF`]. Without either, every call after a failure
//! recounted again: on 2026-10-05 that was 121 failed full-table scans in under
//! two hours, each adding load to a cluster that was already refusing work.
//! Calls that do not recount are answered from what the cache holds, with the
//! failure that is being waited out (see [`CachedEdgeCount::Hold`]).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::stats_health::CountOutcome;

/// How long a counted edge total is served before it is recounted.
pub const EDGE_COUNT_TTL: jiff::SignedDuration = Duration::from_secs(300);

/// How long after a failed recount the next one may start.
pub const RECOUNT_FAILURE_BACKOFF: jiff::SignedDuration = Duration::from_secs(60);

/// A recount that never reported (its caller was cancelled) is presumed lost
/// after this and the next caller takes it over. Above the slowest observed
/// count (87 s) so a live recount is not duplicated.
pub const RECOUNT_ABANDONED_AFTER: jiff::SignedDuration = Duration::from_secs(180);

/// What the cache can say about a tenant's edge count right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CachedEdgeCount {
    /// Counted within the TTL; serve as-is.
    Fresh { count: usize, age: jiff::SignedDuration },
    /// Needs a recount, and this caller now owns it. `previous` is served
    /// only if the recount fails.
    NeedsRecount { previous: Option<(usize, Duration)> },
    /// Do not recount: one is running, or one failed less than
    /// [`RECOUNT_FAILURE_BACKOFF`] ago. Answer with `previous` (stale) or
    /// unavailable, naming `reason`. See [`EdgeCountCache::held`].
    Hold {
        previous: Option<(usize, Duration)>,
        reason: String,
    },
}

#[derive(Debug, Default)]
struct Entry {
    counted: Option<(usize, Instant)>,
    /// The last recount failure, while it is the latest outcome.
    failed: Option<(Instant, String)>,
    /// When the running recount started.
    recounting_since: Option<Instant>,
}

#[derive(Debug, Default)]
pub struct EdgeCountCache {
    entries: HashMap<uuid::Uuid, Entry>,
}

impl EdgeCountCache {
    /// Look up `tenant` as of `now`.
    ///
    /// Answering [`CachedEdgeCount::NeedsRecount`] claims the recount: until
    /// [`record`](Self::record) reports it, other callers are held.
    pub fn lookup(&mut self, tenant: uuid::Uuid, now: Instant) -> CachedEdgeCount {
        let entry = self.entries.entry(tenant).or_default();
        let previous = entry
            .counted
            .map(|(count, at)| (count, now.saturating_duration_since(at)));
        if let Some((count, age)) = previous
            && age <= EDGE_COUNT_TTL
        {
            return CachedEdgeCount::Fresh { count, age };
        }
        if let Some(since) = entry.recounting_since
            && now.saturating_duration_since(since) < RECOUNT_ABANDONED_AFTER
        {
            return CachedEdgeCount::Hold {
                previous,
                reason: "an edge recount is already running".to_string(),
            };
        }
        if let Some((at, error)) = &entry.failed
            && now.saturating_duration_since(*at) < RECOUNT_FAILURE_BACKOFF
        {
            let retry_in = RECOUNT_FAILURE_BACKOFF - now.saturating_duration_since(*at);
            return CachedEdgeCount::Hold {
                previous,
                reason: format!(
                    "{error} (recount failed; next attempt in {}s)",
                    retry_in.as_secs().max(1)
                ),
            };
        }
        entry.recounting_since = Some(now);
        CachedEdgeCount::NeedsRecount { previous }
    }

    /// What to report for a [`CachedEdgeCount::Hold`]: the previous count
    /// marked stale, or unavailable when there is none. Never zero.
    pub fn held(previous: Option<(usize, Duration)>, reason: String) -> CountOutcome {
        match previous {
            Some((count, age)) => CountOutcome::Stale {
                count,
                age_secs: age.as_secs(),
                error: reason,
            },
            None => crate::stats_health::classify_count(Err::<usize, _>(reason)),
        }
    }

    /// Whether the latest recount for `tenant` failed. Read before and after
    /// [`record`](Self::record) to log the edges of an outage, not each call.
    pub fn is_failing(&self, tenant: uuid::Uuid) -> bool {
        self.entries
            .get(&tenant)
            .is_some_and(|entry| entry.failed.is_some())
    }

    /// Fold a recount into the cache and decide what to report.
    ///
    /// Success replaces the entry. Failure keeps the old entry and, when there
    /// is one, reports it as [`CountOutcome::Stale`]; with none it is
    /// [`CountOutcome::Unavailable`] — never zero. Either way the recount is
    /// over, and a failure starts the backoff.
    pub fn record(
        &mut self,
        tenant: uuid::Uuid,
        recount: Result<usize, String>,
        previous: Option<(usize, Duration)>,
        now: Instant,
    ) -> CountOutcome {
        let entry = self.entries.entry(tenant).or_default();
        entry.recounting_since = None;
        match recount {
            Ok(count) => {
                entry.counted = Some((count, now));
                entry.failed = None;
                CountOutcome::Known(count)
            }
            Err(error) => {
                entry.failed = Some((now, error.clone()));
                Self::held(previous, error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tenant() -> uuid::Uuid {
        uuid::Uuid::from_u128(7)
    }

    #[test]
    fn a_fresh_count_is_served_without_recounting() {
        let mut cache = EdgeCountCache::default();
        let t0 = Instant::now();
        let prev = match cache.lookup(tenant(), t0) {
            CachedEdgeCount::NeedsRecount { previous } => previous,
            other => panic!("empty cache must ask for a count: {other:?}"),
        };
        assert_eq!(
            cache.record(tenant(), Ok(254_601), prev, t0),
            CountOutcome::Known(254_601)
        );
        assert_eq!(
            cache.lookup(tenant(), t0 + Duration::from_secs(60)),
            CachedEdgeCount::Fresh {
                count: 254_601,
                age: jiff::SignedDuration::from_secs(60)
            }
        );
    }

    #[test]
    fn an_old_count_asks_for_a_recount_and_offers_itself_as_fallback() {
        let mut cache = EdgeCountCache::default();
        let t0 = Instant::now();
        cache.record(tenant(), Ok(100), None, t0);
        let later = t0 + EDGE_COUNT_TTL + Duration::from_secs(1);
        assert_eq!(
            cache.lookup(tenant(), later),
            CachedEdgeCount::NeedsRecount {
                previous: Some((100, EDGE_COUNT_TTL + Duration::from_secs(1)))
            }
        );
    }

    #[test]
    fn a_failed_recount_serves_the_old_count_marked_stale() {
        let mut cache = EdgeCountCache::default();
        let t0 = Instant::now();
        cache.record(tenant(), Ok(100), None, t0);
        let later = t0 + Duration::from_secs(900);
        let prev = match cache.lookup(tenant(), later) {
            CachedEdgeCount::NeedsRecount { previous } => previous,
            other => panic!("{other:?}"),
        };
        let outcome = cache.record(tenant(), Err("Request timeout".into()), prev, later);
        assert_eq!(
            outcome,
            CountOutcome::Stale {
                count: 100,
                age_secs: 900,
                error: "Request timeout".into()
            }
        );
        assert_eq!(
            outcome.value(),
            Some(100),
            "a stale count still carries its number"
        );
        assert!(!outcome.is_answered(), "but it is not a complete answer");
        assert!(outcome.to_string().contains("stale"), "{outcome}");
    }

    #[test]
    fn a_failed_first_count_is_unavailable_not_zero() {
        let mut cache = EdgeCountCache::default();
        let outcome = cache.record(
            tenant(),
            Err("Request timeout".into()),
            None,
            Instant::now(),
        );
        assert_eq!(outcome.value(), None);
        assert!(matches!(outcome, CountOutcome::Unavailable(_)));
    }

    #[test]
    fn a_failed_recount_is_held_for_the_backoff_then_retried() {
        let mut cache = EdgeCountCache::default();
        let t0 = Instant::now();
        assert!(matches!(
            cache.lookup(tenant(), t0),
            CachedEdgeCount::NeedsRecount { previous: None }
        ));
        cache.record(tenant(), Err("Request timeout".into()), None, t0);
        assert!(cache.is_failing(tenant()));

        match cache.lookup(tenant(), t0 + Duration::from_secs(10)) {
            CachedEdgeCount::Hold { previous, reason } => {
                assert_eq!(previous, None);
                assert!(reason.contains("Request timeout"), "{reason}");
                assert!(matches!(
                    EdgeCountCache::held(previous, reason),
                    CountOutcome::Unavailable(_)
                ));
            }
            other => panic!("inside the backoff a recount must not start: {other:?}"),
        }
        assert!(matches!(
            cache.lookup(
                tenant(),
                t0 + RECOUNT_FAILURE_BACKOFF + Duration::from_secs(1)
            ),
            CachedEdgeCount::NeedsRecount { .. }
        ));
    }

    #[test]
    fn only_one_recount_runs_at_a_time() {
        let mut cache = EdgeCountCache::default();
        let t0 = Instant::now();
        cache.record(tenant(), Ok(100), None, t0);
        let late = t0 + EDGE_COUNT_TTL + Duration::from_secs(1);
        let previous = match cache.lookup(tenant(), late) {
            CachedEdgeCount::NeedsRecount { previous } => previous,
            other => panic!("{other:?}"),
        };
        match cache.lookup(tenant(), late + Duration::from_secs(1)) {
            CachedEdgeCount::Hold { previous, .. } => {
                assert_eq!(previous.map(|(count, _)| count), Some(100));
            }
            other => panic!("a second caller must not start a second recount: {other:?}"),
        }
        cache.record(tenant(), Ok(120), previous, late + Duration::from_secs(5));
        assert!(!cache.is_failing(tenant()));
        assert!(matches!(
            cache.lookup(tenant(), late + Duration::from_secs(6)),
            CachedEdgeCount::Fresh { count: 120, .. }
        ));
    }

    #[test]
    fn an_abandoned_recount_is_taken_over() {
        let mut cache = EdgeCountCache::default();
        let t0 = Instant::now();
        assert!(matches!(
            cache.lookup(tenant(), t0),
            CachedEdgeCount::NeedsRecount { .. }
        ));
        // Never recorded: the caller was cancelled.
        assert!(matches!(
            cache.lookup(
                tenant(),
                t0 + RECOUNT_ABANDONED_AFTER + Duration::from_secs(1)
            ),
            CachedEdgeCount::NeedsRecount { .. }
        ));
    }

    #[test]
    fn tenants_do_not_share_counts() {
        let mut cache = EdgeCountCache::default();
        let t0 = Instant::now();
        cache.record(tenant(), Ok(5), None, t0);
        assert_eq!(
            cache.lookup(uuid::Uuid::from_u128(8), t0),
            CachedEdgeCount::NeedsRecount { previous: None }
        );
    }
}
