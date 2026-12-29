//! Mixed-version support for Ferrosa's `fts_score()` function.
//!
//! Memory 0.8.6 projects `fts_score(col)` so the engine's BM25 score ranks
//! full-text hits. Ferrosa gained that function in v0.40.0. A memory that
//! talks to an older ferrosa gets `unknown function: <ks>.fts_score(text)` on
//! every scored query, and before this module every full-text leg then failed
//! and search degraded to the bounded entity scan.
//!
//! ## What this does
//!
//! [`FtsScoreSupport::run`] wraps one scored leg:
//!
//! - the scored query runs first (the normal, healthy path);
//! - if it fails with the engine's "unknown function ... fts_score" error, the
//!   capability is recorded as missing, ONE WARN is logged on that edge, and
//!   the leg is answered by the unscored `fts_match` query instead, with
//!   rank-derived scores (the same `1 / (rank + 1)` the storage trait's default
//!   uses);
//! - while the capability is missing the scored query is skipped, so an old
//!   engine does not pay a failing round trip per leg per search;
//! - every [`REPROBE_AFTER`] one caller tries the scored query again, so an
//!   engine that was upgraded is noticed without restarting memory. The
//!   recovery is logged once;
//! - any OTHER error (a timeout, a missing index, a rejected query) is
//!   returned untouched and changes nothing: only the one known error selects
//!   the fallback.
//!
//! ## Not silent
//!
//! [`FtsScoreSupport::is_missing`] feeds `Storage::fts_score_unavailable`,
//! which `hybrid_search` turns into a `retrieval_notes` entry on every search
//! that runs while the fallback is engaged. The fallback never routes to the
//! entity-store scan: that scan stays reserved for a failed index.

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::storage::Scored;

/// How long a missing capability is trusted before one caller probes again.
pub const REPROBE_AFTER: Duration = Duration::from_secs(300);

/// The retrieval note a search carries while the unscored fallback is engaged.
pub const FTS_SCORE_MISSING_NOTE: &str = "The engine does not support fts_score() (ferrosa older than 0.40), so full-text legs used unscored matches ranked by match order rather than BM25. Upgrade ferrosa to restore BM25 ranking.";

/// A change in what the engine is known to support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupportEdge {
    /// The capability was just found missing.
    BecameMissing,
    /// The capability answered after having been missing.
    Recovered,
    /// No change.
    Unchanged,
}

pub(crate) fn incomplete_scored_match(message: &str) -> bool {
    message.contains(
        "fts_score() with a post-filter that drops rows requires a complete scored match set",
    )
}

/// Whether `error` is the engine saying `fts_score` does not exist.
///
/// Matches the message ferrosa 0.38 returns: `unknown function:
/// agent_memory.fts_score(text)`. Requires both phrases so an unrelated
/// "unknown function" (or an error that merely mentions the column) is not
/// mistaken for it.
pub fn is_missing_fts_score(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}").to_ascii_lowercase();
    text.contains("unknown function") && text.contains("fts_score")
}

/// The capability state. Lock-free: `0` means supported or not yet known, any
/// other value is the millisecond (since `epoch`) at which the next probe may
/// run.
#[derive(Debug)]
pub struct FtsScoreSupport {
    epoch: Instant,
    next_probe_ms: AtomicU64,
}

impl Default for FtsScoreSupport {
    fn default() -> Self {
        Self {
            epoch: Instant::now(),
            next_probe_ms: AtomicU64::new(0),
        }
    }
}

impl FtsScoreSupport {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Whether the engine is currently believed to lack `fts_score`.
    pub fn is_missing(&self) -> bool {
        self.next_probe_ms.load(Ordering::Acquire) != 0
    }

    /// Whether this caller should send the scored query. True when the
    /// capability is not known to be missing, and for exactly one caller once
    /// the reprobe time has passed.
    fn should_try_scored(&self, now_ms: u64) -> bool {
        let due = self.next_probe_ms.load(Ordering::Acquire);
        if due == 0 {
            return true;
        }
        if now_ms < due {
            return false;
        }
        let next = now_ms.saturating_add(Self::reprobe_ms());
        self.next_probe_ms
            .compare_exchange(due, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    fn reprobe_ms() -> u64 {
        u64::try_from(REPROBE_AFTER.as_millis()).unwrap_or(u64::MAX)
    }

    fn record_missing(&self, now_ms: u64) -> SupportEdge {
        let next = now_ms.saturating_add(Self::reprobe_ms()).max(1);
        match self.next_probe_ms.swap(next, Ordering::AcqRel) {
            0 => SupportEdge::BecameMissing,
            _ => SupportEdge::Unchanged,
        }
    }

    fn record_supported(&self) -> SupportEdge {
        match self.next_probe_ms.swap(0, Ordering::AcqRel) {
            0 => SupportEdge::Unchanged,
            _ => SupportEdge::Recovered,
        }
    }

    /// Run one scored leg, falling back to its unscored form when the engine
    /// lacks `fts_score`. `leg` names the leg in the log line.
    pub async fn run<T, S, SF, U, UF>(
        &self,
        leg: &'static str,
        scored: S,
        unscored: U,
    ) -> anyhow::Result<Vec<Scored<T>>>
    where
        S: FnOnce() -> SF,
        SF: Future<Output = anyhow::Result<Vec<Scored<T>>>>,
        U: FnOnce() -> UF,
        UF: Future<Output = anyhow::Result<Vec<T>>>,
    {
        let now_ms = self.now_ms();
        if self.should_try_scored(now_ms) {
            match scored().await {
                Ok(hits) => {
                    if self.record_supported() == SupportEdge::Recovered {
                        tracing::warn!(
                            leg,
                            "engine answers fts_score() again; full-text legs are BM25 ranked"
                        );
                    }
                    return Ok(hits);
                }
                // A scoped match may lose rows after LIMIT. Retry only this
                // query through the same tenant/session-scoped match path.
                // The engine still supports BM25 for other queries.
                Err(error) if incomplete_scored_match(&format!("{error:#}")) => {
                    tracing::warn!(
                        leg,
                        "incomplete scoped BM25 result; retrying scoped matches in match order"
                    );
                }
                Err(error) if is_missing_fts_score(&error) => {
                    if self.record_missing(now_ms) == SupportEdge::BecameMissing {
                        tracing::warn!(
                            leg,
                            error = %format!("{error:#}"),
                            "engine lacks fts_score() (ferrosa older than 0.40); full-text legs \
                             fall back to unscored matches ranked by match order, and searches \
                             say so in retrieval_notes (logged once; rechecked every 5 minutes)"
                        );
                    }
                }
                Err(error) => return Err(error),
            }
        }
        let hits = unscored().await?;
        Ok(rank_scored(hits))
    }
}

/// Scores for an unscored result list: preserve the engine's match order with
/// `1 / (rank + 1)`, as the storage trait's default scored methods do.
pub fn rank_scored<T>(items: Vec<T>) -> Vec<Scored<T>> {
    items
        .into_iter()
        .enumerate()
        .map(|(rank, item)| Scored::new(item, 1.0 / (rank as f64 + 1.0)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    const OLD_ENGINE_ERROR: &str = "unknown function: agent_memory.fts_score(text)";

    fn scored_hits() -> Vec<Scored<&'static str>> {
        vec![Scored::new("a", 7.5), Scored::new("b", 3.0)]
    }

    #[test]
    fn classifier_matches_only_the_missing_function_error() {
        assert!(is_missing_fts_score(&anyhow::anyhow!(OLD_ENGINE_ERROR)));
        assert!(is_missing_fts_score(
            &anyhow::anyhow!(OLD_ENGINE_ERROR).context("entity content native FTS query failed")
        ));
        for other in [
            "unknown function: agent_memory.other_fn(text)",
            "fts_score column is not indexed",
            "Bulk lane timeout",
            "no such index on bm25_text",
        ] {
            assert!(
                !is_missing_fts_score(&anyhow::anyhow!(other)),
                "{other} must not select the fallback"
            );
        }
    }

    /// Contract: with `fts_score` available the scored query answers and the
    /// unscored query is never sent.
    #[tokio::test]
    async fn scored_path_is_used_when_the_engine_supports_it() {
        let support = FtsScoreSupport::default();
        let unscored_calls = AtomicUsize::new(0);

        let hits = support
            .run(
                "document_bm25",
                || async { Ok(scored_hits()) },
                || async {
                    unscored_calls.fetch_add(1, Ordering::Relaxed);
                    Ok(vec!["x"])
                },
            )
            .await
            .expect("scored path");

        assert_eq!(hits.len(), 2);
        assert!(
            (hits[0].score - 7.5).abs() < f64::EPSILON,
            "engine BM25 score kept"
        );
        assert_eq!(unscored_calls.load(Ordering::Relaxed), 0);
        assert!(!support.is_missing());
    }

    /// Contract: a missing function selects the unscored query, flags the
    /// degraded state for the retrieval note, and ranks by match order.
    #[tokio::test]
    async fn unscored_path_is_used_when_the_function_is_missing() {
        let support = FtsScoreSupport::default();

        let hits = support
            .run(
                "document_bm25",
                || async { Err(anyhow::anyhow!(OLD_ENGINE_ERROR)) },
                || async { Ok(vec!["first", "second"]) },
            )
            .await
            .expect("fallback path");

        assert_eq!(hits.len(), 2, "the fallback must return real matches");
        assert_eq!(hits[0].item, "first");
        assert!((hits[0].score - 1.0).abs() < f64::EPSILON);
        assert!((hits[1].score - 0.5).abs() < f64::EPSILON);
        assert!(support.is_missing(), "degraded state must be observable");
    }

    #[tokio::test]
    async fn incomplete_scoped_matches_retry_once_without_disabling_other_scores() {
        let support = FtsScoreSupport::default();
        let hits = support
            .run(
                "context_bm25",
                || async {
                    Err(anyhow::anyhow!(
                        "fts_score() with a post-filter that drops rows requires a complete scored match set; remove the post-filter or use a larger LIMIT"
                    ).context("scoped search"))
                },
                || async { Ok(vec!["within session"]) },
            )
            .await
            .expect("scoped fallback");
        assert_eq!(hits[0].item, "within session");
        assert!(!support.is_missing());
        let next = support
            .run(
                "document_bm25",
                || async { Ok(scored_hits()) },
                || async { panic!("next query must still use native scores") },
            )
            .await
            .unwrap();
        assert_eq!(next[0].score, 7.5);
    }

    /// While missing, later queries skip the scored round trip, and the edge
    /// (the single WARN) fires exactly once.
    #[tokio::test]
    async fn missing_capability_is_cached_and_the_edge_fires_once() {
        let support = FtsScoreSupport::default();
        let scored_calls = AtomicUsize::new(0);

        for _ in 0..3 {
            let hits = support
                .run(
                    "context_bm25",
                    || async {
                        scored_calls.fetch_add(1, Ordering::Relaxed);
                        Err(anyhow::anyhow!(OLD_ENGINE_ERROR))
                    },
                    || async { Ok(vec!["m"]) },
                )
                .await
                .expect("fallback");
            assert_eq!(hits.len(), 1);
        }

        assert_eq!(
            scored_calls.load(Ordering::Relaxed),
            1,
            "the scored query must not be re-sent every search"
        );
        assert_eq!(
            support.record_missing(support.now_ms()),
            SupportEdge::Unchanged
        );
    }

    /// Negative control: any other error fails loudly, runs no fallback and
    /// does not mark the capability missing.
    #[tokio::test]
    async fn other_errors_still_fail_loudly() {
        let support = FtsScoreSupport::default();
        let unscored_calls = AtomicUsize::new(0);

        let err = support
            .run(
                "entity_content_fts",
                || async { Err::<Vec<Scored<&str>>, _>(anyhow::anyhow!("Bulk lane timeout")) },
                || async {
                    unscored_calls.fetch_add(1, Ordering::Relaxed);
                    Ok(vec!["x"])
                },
            )
            .await
            .expect_err("a non-capability error must propagate");

        assert!(format!("{err:#}").contains("Bulk lane timeout"));
        assert_eq!(
            unscored_calls.load(Ordering::Relaxed),
            0,
            "no silent fallback"
        );
        assert!(!support.is_missing());
    }

    /// A failing unscored query is also an error, not an empty success.
    #[tokio::test]
    async fn fallback_errors_propagate() {
        let support = FtsScoreSupport::default();
        let err = support
            .run(
                "document_bm25",
                || async { Err::<Vec<Scored<&str>>, _>(anyhow::anyhow!(OLD_ENGINE_ERROR)) },
                || async { Err::<Vec<&str>, _>(anyhow::anyhow!("index missing")) },
            )
            .await
            .expect_err("fallback failure must surface");
        assert!(format!("{err:#}").contains("index missing"));
    }

    /// After the reprobe time exactly one caller retries the scored query; an
    /// upgraded engine is noticed and the degraded state clears.
    #[test]
    fn reprobe_admits_one_caller_and_recovery_clears_the_state() {
        let support = FtsScoreSupport::default();
        assert_eq!(support.record_missing(0), SupportEdge::BecameMissing);
        let due = REPROBE_AFTER.as_millis() as u64;

        assert!(!support.should_try_scored(due - 1), "too early to probe");
        assert!(
            support.should_try_scored(due),
            "first caller after the deadline probes"
        );
        assert!(!support.should_try_scored(due), "a second caller does not");

        assert_eq!(support.record_supported(), SupportEdge::Recovered);
        assert!(!support.is_missing());
        assert_eq!(support.record_supported(), SupportEdge::Unchanged);
    }
}
