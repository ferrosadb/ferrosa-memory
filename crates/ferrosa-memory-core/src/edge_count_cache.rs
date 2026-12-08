use crate::storage::EdgeCountSnapshot;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};
use uuid::Uuid;

/// Reuse an edge count for one minute; stats callers commonly poll at 10 s.
pub(crate) const CACHE_TTL: jiff::SignedDuration = Duration::from_secs(60);
/// Keep an unavailable graph backend from turning stats polling into a retry storm.
pub(crate) const RETRY_BACKOFF: jiff::SignedDuration = Duration::from_secs(30);
const MAX_CACHE_ENTRIES: usize = 1024;

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(crate) struct EdgeCountScope {
    pub(crate) tenant_id: Uuid,
    pub(crate) session_id: Option<Uuid>,
}

#[derive(Debug, Default)]
struct Entry {
    count: Option<usize>,
    as_of: Option<SystemTime>,
    sampled_at: Option<Instant>,
    refreshing: bool,
    retry_after: Option<Instant>,
}

/// Process-local, tenant-isolated snapshots for the expensive graph count.
/// The tenant key comes from authenticated server context and is never exposed
/// to MCP callers.
#[derive(Debug, Default)]
pub(crate) struct EdgeCountCache {
    entries: Mutex<HashMap<EdgeCountScope, Entry>>,
}

impl EdgeCountCache {
    /// Return the latest snapshot and claim a single refresh when stale.
    pub(crate) fn snapshot_or_start_refresh(
        &self,
        scope: EdgeCountScope,
        now: Instant,
    ) -> (EdgeCountSnapshot, bool) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if !entries.contains_key(&scope) && entries.len() >= MAX_CACHE_ENTRIES {
            let victim = entries
                .iter()
                .filter(|(_, entry)| !entry.refreshing)
                .min_by_key(|(_, entry)| entry.sampled_at)
                .map(|(scope, _)| *scope);
            let Some(victim) = victim else {
                return (
                    EdgeCountSnapshot {
                        stale: true,
                        ..EdgeCountSnapshot::default()
                    },
                    false,
                );
            };
            entries.remove(&victim);
        }
        let entry = entries.entry(scope).or_default();
        let stale = entry
            .sampled_at
            .is_none_or(|sampled_at| now.saturating_duration_since(sampled_at) >= CACHE_TTL);
        let retry_ready = entry
            .retry_after
            .is_none_or(|retry_after| now >= retry_after);
        let should_refresh = stale && !entry.refreshing && retry_ready;
        if should_refresh {
            entry.refreshing = true;
        }

        (
            EdgeCountSnapshot {
                count: entry.count,
                as_of: entry.as_of,
                stale,
                refreshing: entry.refreshing,
            },
            should_refresh,
        )
    }

    pub(crate) fn record_success(
        &self,
        scope: EdgeCountScope,
        count: usize,
        sampled_at: Instant,
        as_of: SystemTime,
    ) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = entries.entry(scope).or_default();
        entry.count = Some(count);
        entry.as_of = Some(as_of);
        entry.sampled_at = Some(sampled_at);
        entry.refreshing = false;
        entry.retry_after = None;
    }

    pub(crate) fn record_failure(&self, scope: EdgeCountScope, failed_at: Instant) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = entries.entry(scope).or_default();
        entry.refreshing = false;
        entry.retry_after = Some(failed_at + RETRY_BACKOFF);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use uuid::Uuid;

    fn scope(tenant_id: Uuid) -> EdgeCountScope {
        EdgeCountScope {
            tenant_id,
            session_id: None,
        }
    }

    #[test]
    fn cold_stats_snapshot_returns_without_a_count_and_starts_one_refresh() {
        let cache = EdgeCountCache::default();
        let tenant = Uuid::new_v4();
        let now = Instant::now();

        let (snapshot, refresh) = cache.snapshot_or_start_refresh(scope(tenant), now);

        assert!(refresh);
        assert_eq!(snapshot.count, None);
        assert_eq!(snapshot.as_of, None);
        assert!(snapshot.stale);
        assert!(snapshot.refreshing);
    }

    #[test]
    fn concurrent_stats_snapshot_does_not_schedule_another_refresh() {
        let cache = EdgeCountCache::default();
        let tenant = Uuid::new_v4();
        let now = Instant::now();
        let (_, first_refresh) = cache.snapshot_or_start_refresh(scope(tenant), now);

        let (snapshot, second_refresh) = cache.snapshot_or_start_refresh(scope(tenant), now);

        assert!(first_refresh);
        assert!(!second_refresh);
        assert!(snapshot.refreshing);
    }

    #[test]
    fn cached_counts_are_isolated_by_authenticated_tenant_and_session() {
        let cache = EdgeCountCache::default();
        let tenant = Uuid::new_v4();
        let now = Instant::now();
        let tenant_scope = scope(tenant);
        let session_scope = EdgeCountScope {
            tenant_id: tenant,
            session_id: Some(Uuid::new_v4()),
        };
        cache.snapshot_or_start_refresh(tenant_scope, now);
        cache.record_success(tenant_scope, 4, now, SystemTime::now());

        let (tenant_snapshot, _) = cache.snapshot_or_start_refresh(tenant_scope, now);
        let (session_snapshot, session_refresh) =
            cache.snapshot_or_start_refresh(session_scope, now);

        assert_eq!(tenant_snapshot.count, Some(4));
        assert_eq!(session_snapshot.count, None);
        assert!(session_refresh);
    }

    #[test]
    fn expired_count_is_returned_as_stale_with_its_original_timestamp() {
        let cache = EdgeCountCache::default();
        let tenant = Uuid::new_v4();
        let start = Instant::now();
        let sampled_at = UNIX_EPOCH + Duration::from_secs(1234);
        cache.snapshot_or_start_refresh(scope(tenant), start);
        cache.record_success(scope(tenant), 42, start, sampled_at);

        let expired_at = start + CACHE_TTL + Duration::from_secs(1);
        let (snapshot, refresh) = cache.snapshot_or_start_refresh(scope(tenant), expired_at);

        assert!(refresh);
        assert_eq!(snapshot.count, Some(42));
        assert_eq!(snapshot.as_of, Some(sampled_at));
        assert!(snapshot.stale);
        assert!(snapshot.refreshing);
    }

    #[test]
    fn failed_refresh_preserves_last_count_and_backs_off_retries() {
        let cache = EdgeCountCache::default();
        let tenant = Uuid::new_v4();
        let start = Instant::now();
        let sampled_at = SystemTime::now();
        cache.snapshot_or_start_refresh(scope(tenant), start);
        cache.record_success(scope(tenant), 42, start, sampled_at);

        let expired_at = start + CACHE_TTL + Duration::from_secs(1);
        cache.snapshot_or_start_refresh(scope(tenant), expired_at);
        cache.record_failure(scope(tenant), expired_at);

        let (after_failure, retry_immediately) =
            cache.snapshot_or_start_refresh(scope(tenant), expired_at + Duration::from_secs(1));
        let (_, retry_after_backoff) = cache.snapshot_or_start_refresh(
            scope(tenant),
            expired_at + RETRY_BACKOFF + Duration::from_secs(1),
        );

        assert_eq!(after_failure.count, Some(42));
        assert_eq!(after_failure.as_of, Some(sampled_at));
        assert!(after_failure.stale);
        assert!(!after_failure.refreshing);
        assert!(!retry_immediately);
        assert!(retry_after_backoff);
    }
}
