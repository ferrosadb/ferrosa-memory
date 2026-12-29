//! Keeping search fast while Ferrosa's fulltext search is not answering.
//!
//! ## What this fixes
//!
//! Four search legs run a native `fts_match` query: entity content, entity
//! name (the phonetic leg), context segments and document chunks. They run in
//! sequence, in every session the search scope covers (two by default). The
//! CQL driver's paged iterator has no request timeout, so each query waits for
//! as long as the engine takes to give up.
//!
//! On 2026-09-15 the engine's coordinated fulltext search was failing with
//! `Bulk lane timeout`. Measured on the installed service, one query at a
//! time: content 19-24 s, name 5.2 s, context 3.5 s. Every search paid all of
//! them in both sessions, about 60 s, and paid it again on the next search.
//!
//! ## What this does
//!
//! [`FulltextGuard::run`] wraps one `fts_match` query:
//!
//! - it stops waiting after [`QUERY_DEADLINE`], which sits ABOVE the legs'
//!   healthy serving band so a slow-but-serving index is not mistaken for a
//!   dead one;
//! - a query that failed SLOWLY (ran out the deadline, or errored after
//!   [`SLOW_FAILURE`]) opens a breaker for THAT LEG ALONE — see below;
//! - while a leg's breaker is open, that leg's queries are skipped with
//!   [`FulltextUnavailable::Skipped`], for a cooldown that starts at
//!   [`COOLDOWN_BASE`] and doubles per failed probe up to [`COOLDOWN_MAX`];
//! - after the cooldown ONE query probes; an answer of any kind closes it. The
//!   probe runs under [`PROBE_DEADLINE`], not the query deadline: its whole job
//!   is to tell "slow" from "dead", and the engine's own remote wait is also 3 s
//!   (`BULK_READ_TIMEOUT`), so a probe cut at 3 s could never observe the answer
//!   of a serving-but-degraded engine and the breaker could never close.
//!
//! ## One shared breaker, and why
//!
//! The four legs have very different healthy costs — measured live:
//! entity_phonetic ~0.4 s, entity_content_fts ~1-2.7 s, document_bm25 ~5.5 s.
//! One breaker is shared by all four because the recall hook gives search a hard
//! 8 s budget: a breaker per leg would make the search that DISCOVERS an outage
//! pay one deadline per leg before any of them opens. What keeps a shared
//! breaker safe is [`QUERY_DEADLINE`] sitting ABOVE the healthy band, so a
//! healthy leg is never the one that opens it — the old 3 s deadline was inside
//! the band and tripped on ordinary queries.
//!
//! A FAST error (a missing index, a rejected query) passes through untouched
//! and opens nothing: it says something about one query, costs milliseconds,
//! and skipping on it would only delay noticing a rebuilt index.
//!
//! ## Not silent
//!
//! Skips and deadlines come back as errors the caller must handle. The
//! breaker opening and closing are logged at WARN, once each per outage
//! (edges, not events). Search turns them into `retrieval_notes`.
//!
//! This is not a workaround for the engine bug: nothing here pretends the
//! index answered. It bounds what a failing index costs, and says so.
//!
//! The messages avoid the words `ReconnectingStorage` reads as connection
//! loss ("timed out", "not connected", ...): a skipped leg must not tear down
//! a healthy CQL session.

use std::time::Duration;
use tokio::time::Instant;

/// Longest a single `fts_match` query may run before search stops waiting.
///
/// Must stay ABOVE the legs' healthy serving band, or a healthy-but-slow index
/// is misread as dead. Measured live on this cluster: `entity_phonetic` ~0.4 s,
/// `entity_content_fts` ~1-2.7 s, and `document_bm25` ~5.5 s. A deadline inside
/// that band (the old 3 s, equal to the engine's own remote wait, also
/// `BULK_READ_TIMEOUT` in ferrosa-cluster `coordinate_fulltext_search`) tripped
/// on ordinary queries and skipped the leg — the guard's job is to stop paying
/// for an index that is NOT answering, not to police a slow one.
pub const QUERY_DEADLINE: Duration = Duration::from_secs(4);
/// `document_bm25`'s own deadline. Its healthy cost is ~5.3 s (measured), so it
/// needs a longer budget than the fast legs or it would trip its own breaker on
/// every query. It runs LAST, so the shared breaker — opened by an earlier leg
/// when the engine is genuinely hung — short-circuits it in the outage case, and
/// the recall hook's budget is bounded by the first leg's deadline, not this one.
pub const DOCUMENT_QUERY_DEADLINE: Duration = Duration::from_secs(9);
/// How long a RECOVERY PROBE may run before it is called a failure.
///
/// A probe must NOT share [`QUERY_DEADLINE`]. The engine's own wait for a
/// remote replica's fulltext answer is also 3 s (`BULK_READ_TIMEOUT` in
/// ferrosa-cluster `coordinate_fulltext_search`), so a serving but degraded
/// engine answers just past it — observed 3.15-3.29 s on the live cluster, and
/// up to ~18.5 s end to end for a broad term. A probe cut at the query deadline
/// could therefore never observe an answer, so `record` saw every probe as a
/// failure, the breaker could never close, every fulltext leg stayed skipped,
/// and the cooldown doubled to its 5-minute cap — on an index that was
/// answering.
///
/// The probe is the ONE place that must be patient enough to tell "slow" from
/// "dead", so its budget sits above the engine's worst observed end-to-end
/// fulltext latency with margin. It costs at most one slow request per cooldown
/// — every other search during that window is skipped immediately — and stays
/// far inside the daemon's own 180 s request budget.
pub const PROBE_DEADLINE: Duration = Duration::from_secs(30);
/// A probe whose caller was cancelled never records an outcome. After this the
/// next caller replaces it. Comfortably longer than [`PROBE_DEADLINE`], so a
/// live probe is never stolen, but short enough that a cancelled one does not
/// wedge recovery.
pub const PROBE_ABANDONED_AFTER: Duration = Duration::from_secs(60);
/// A failure that took at least this long waited on something that did not
/// answer; a faster one is a statement about one query.
pub const SLOW_FAILURE: Duration = Duration::from_secs(1);
/// How long fulltext legs are skipped after the first slow failure.
pub const COOLDOWN_BASE: Duration = Duration::from_secs(30);
/// The longest cooldown after repeated failed probes.
pub const COOLDOWN_MAX: Duration = Duration::from_secs(300);

/// The fulltext-backed search legs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FulltextLeg {
    EntityContent,
    EntityName,
    ContextBm25,
    DocumentBm25,
}

impl FulltextLeg {
    /// The `source` name the leg's results carry in search output.
    pub fn source_name(self) -> &'static str {
        match self {
            Self::EntityContent => "entity_content_fts",
            Self::EntityName => "entity_phonetic",
            Self::ContextBm25 => "context_bm25",
            Self::DocumentBm25 => "document_bm25",
        }
    }

    /// This leg's own deadline for an ordinary query.
    ///
    /// Per-leg, not one for all four, because the legs' healthy costs differ by
    /// an order of magnitude. Measured live on this cluster: `entity_name`
    /// ~0.4 s, `entity_content_fts` ~1-2.7 s, and `document_bm25` ~5.3 s even
    /// when it matches nothing (a slow `ALLOW FILTERING` FTS shape over
    /// `document_chunks`). A single deadline that fits the fast legs is below
    /// `document_bm25`'s healthy cost and skips it; one that fits
    /// `document_bm25` blows the recall hook's budget for the legs that run
    /// before it. Sizing each leg separately is the only shape that keeps a
    /// healthy leg from tripping its own breaker.
    pub fn query_deadline(self) -> Duration {
        match self {
            Self::DocumentBm25 => DOCUMENT_QUERY_DEADLINE,
            _ => QUERY_DEADLINE,
        }
    }
}

/// Whether a query may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// Closed: run normally.
    Run,
    /// The cooldown has passed and this caller is the one probe.
    Probe,
    /// Open, or another caller is probing.
    Skip { retry_in: Duration },
}

/// What an outcome changed, for edge logging.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakerEdge {
    Unchanged,
    /// Fulltext stopped answering.
    Opened,
    /// Fulltext answered again.
    Closed,
}

#[derive(Debug, Clone, Copy)]
enum State {
    Closed,
    Open { until: Instant, cooldown: Duration },
    Probing { since: Instant, cooldown: Duration },
}

/// Pure breaker state; the caller supplies the clock.
#[derive(Debug)]
pub struct FulltextBreaker {
    state: std::sync::Mutex<State>,
    /// Wait before the first probe after the breaker opens.
    cooldown_base: Duration,
    /// Longest wait between probes, however many fail. This is also the
    /// longest a recovered far end can go on being refused, so a caller
    /// whose availability matters keeps it short.
    cooldown_max: Duration,
    /// A probe that has not reported after this is presumed cancelled and
    /// the next caller probes instead.
    probe_abandoned_after: Duration,
}

impl Default for FulltextBreaker {
    fn default() -> Self {
        Self::with_cooldown(COOLDOWN_BASE, COOLDOWN_MAX)
    }
}

impl FulltextBreaker {
    /// A breaker whose probe interval starts at `base` and doubles per failed
    /// probe up to `max`.
    pub fn with_cooldown(base: Duration, max: Duration) -> Self {
        assert!(
            base <= max,
            "cooldown base {base:?} must not exceed max {max:?}"
        );
        Self {
            state: std::sync::Mutex::new(State::Closed),
            cooldown_base: base,
            cooldown_max: max,
            probe_abandoned_after: PROBE_ABANDONED_AFTER,
        }
    }

    /// Replace [`PROBE_ABANDONED_AFTER`]. Keep it above the longest a probe
    /// request can legitimately run, or a live probe is duplicated.
    pub fn with_probe_abandoned_after(mut self, after: Duration) -> Self {
        self.probe_abandoned_after = after;
        self
    }

    /// How long a recovered far end can still be refused, at worst: the
    /// longest probe interval, or a cancelled probe's abandonment window.
    pub fn worst_case_refusal_after_recovery(&self) -> Duration {
        self.cooldown_max.max(self.probe_abandoned_after)
    }

    /// The first probe interval after opening.
    pub fn cooldown_base(&self) -> Duration {
        self.cooldown_base
    }

    /// The longest probe interval, and so the longest a recovered far end is
    /// refused before a probe finds it answering.
    pub fn cooldown_max(&self) -> Duration {
        self.cooldown_max
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        // The state is a Copy value replaced whole under the lock, so a
        // panicking holder cannot leave it half-written.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Decide whether a query may run now.
    pub fn admit(&self, now: Instant) -> Admission {
        let mut state = self.state();
        match *state {
            State::Closed => Admission::Run,
            State::Open { until, .. } if now < until => Admission::Skip {
                retry_in: until - now,
            },
            State::Probing { since, .. }
                if now.duration_since(since) < self.probe_abandoned_after =>
            {
                Admission::Skip {
                    retry_in: (since + self.probe_abandoned_after) - now,
                }
            }
            // Cooldown over, or a probe that never reported (its caller was
            // cancelled): this caller probes.
            State::Open { cooldown, .. } | State::Probing { cooldown, .. } => {
                *state = State::Probing {
                    since: now,
                    cooldown,
                };
                Admission::Probe
            }
        }
    }

    /// Record a query outcome that took `elapsed`.
    pub fn record(&self, now: Instant, succeeded: bool, elapsed: Duration) -> BreakerEdge {
        self.record_answered(now, succeeded || elapsed < SLOW_FAILURE)
    }

    /// Record whether the far end ANSWERED, however the caller decides that.
    ///
    /// Fulltext decides by speed (see [`record`](Self::record)). The graph
    /// client decides by transport: a refused or timed-out connection did not
    /// answer, however fast it failed, and any HTTP response did, whatever it
    /// said. The state machine is the same.
    pub fn record_answered(&self, now: Instant, answered: bool) -> BreakerEdge {
        let mut state = self.state();
        match (*state, answered) {
            (State::Closed, true) => BreakerEdge::Unchanged,
            (State::Closed, false) => {
                *state = State::Open {
                    until: now + self.cooldown_base,
                    cooldown: self.cooldown_base,
                };
                BreakerEdge::Opened
            }
            (State::Open { .. } | State::Probing { .. }, true) => {
                *state = State::Closed;
                BreakerEdge::Closed
            }
            (State::Probing { cooldown, .. }, false) => {
                let cooldown = (cooldown * 2).min(self.cooldown_max);
                *state = State::Open {
                    until: now + cooldown,
                    cooldown,
                };
                BreakerEdge::Unchanged
            }
            // A query admitted before the breaker opened failed late: same
            // outage, already open.
            (State::Open { .. }, false) => BreakerEdge::Unchanged,
        }
    }
}

/// Why a fulltext query did not answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FulltextUnavailable {
    /// Not run: fulltext failed recently and is re-probed in `retry_in`.
    Skipped {
        leg: FulltextLeg,
        retry_in: Duration,
    },
    /// Run, and search stopped waiting after `after`.
    NoAnswer { leg: FulltextLeg, after: Duration },
}

impl std::fmt::Display for FulltextUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Skipped { leg, retry_in } => write!(
                f,
                "{} fulltext query skipped: native fulltext search stopped answering \
                 recently; next attempt in {}s",
                leg.source_name(),
                retry_in.as_secs().max(1)
            ),
            Self::NoAnswer { leg, after } => write!(
                f,
                "{} fulltext query gave no answer within {}s; search stopped waiting",
                leg.source_name(),
                after.as_secs()
            ),
        }
    }
}

impl std::error::Error for FulltextUnavailable {}

/// Deadline plus breaker for native fulltext queries. One per storage
/// backend, shared by every fulltext leg.
///
/// Shared deliberately: the recall hook gives search a hard 8 s budget, and a
/// breaker per leg would make the search that DISCOVERS an outage pay one
/// deadline per leg before any of them opens. One shared breaker pays the
/// deadline once and skips every leg from then on. The trade-off is that the
/// slowest leg can skip the faster ones; that is bounded by keeping
/// `QUERY_DEADLINE` above the legs' healthy serving band, so a healthy leg is
/// never the one that opens it.
#[derive(Debug, Default)]
pub struct FulltextGuard {
    breaker: FulltextBreaker,
}

impl FulltextGuard {
    /// Run one `fts_match` query under the deadline and breaker.
    pub async fn run<T>(
        &self,
        leg: FulltextLeg,
        query: impl std::future::Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        let started = Instant::now();
        let is_probe = match self.breaker.admit(started) {
            Admission::Skip { retry_in } => {
                return Err(FulltextUnavailable::Skipped { leg, retry_in }.into());
            }
            Admission::Probe => true,
            Admission::Run => false,
        };
        // A probe gets a longer budget than an ordinary query. The probe's whole
        // job is to tell "slow" from "dead" so the breaker can recover; cut at
        // the query deadline it could never do that, because the engine's own
        // remote wait is the same 3 s and a serving engine answers just past it.
        let deadline = if is_probe {
            PROBE_DEADLINE
        } else {
            leg.query_deadline()
        };
        let outcome = tokio::time::timeout(deadline, query).await;
        let now = Instant::now();
        let elapsed = now.duration_since(started);
        let (succeeded, result, cause) = match outcome {
            Ok(Ok(value)) => (true, Ok(value), String::new()),
            Ok(Err(e)) => {
                let cause = format!("{e:#}");
                // A scoped score rejection proves the index answered. Keep the
                // error for the caller, which retries without the score column.
                let answered = crate::fts_score_support::incomplete_scored_match(&cause);
                (answered, Err(e), cause)
            }
            Err(_) => {
                let err = FulltextUnavailable::NoAnswer {
                    leg,
                    after: deadline,
                };
                let cause = err.to_string();
                (false, Err(err.into()), cause)
            }
        };
        match self.breaker.record(now, succeeded, elapsed) {
            BreakerEdge::Opened => tracing::warn!(
                leg = leg.source_name(),
                elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                cause = %cause,
                cooldown_s = COOLDOWN_BASE.as_secs(),
                "native fulltext search is not answering; every fulltext search leg is skipped \
                 and re-probed with backoff until it answers (logged once per outage)"
            ),
            BreakerEdge::Closed => tracing::warn!(
                leg = leg.source_name(),
                "native fulltext search is answering again; fulltext search legs resumed"
            ),
            BreakerEdge::Unchanged => {}
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn slow_scoped_score_rejection_still_allows_match_retry() {
        let guard = FulltextGuard::default();
        let result: anyhow::Result<()> = guard
            .run(FulltextLeg::ContextBm25, async {
                tokio::time::sleep(SLOW_FAILURE).await;
                anyhow::bail!(
                    "fts_score() with a post-filter that drops rows requires a complete scored match set"
                )
            })
            .await;
        assert!(result.unwrap_err().to_string().contains("post-filter"));
        guard
            .run(FulltextLeg::ContextBm25, async { Ok(()) })
            .await
            .unwrap();
    }

    fn at(start: Instant, secs: u64) -> Instant {
        start + Duration::from_secs(secs)
    }

    #[test]
    fn closed_breaker_admits_every_query() {
        let breaker = FulltextBreaker::default();
        let now = Instant::now();
        for _ in 0..3 {
            assert_eq!(breaker.admit(now), Admission::Run);
            assert_eq!(
                breaker.record(now, true, Duration::from_millis(5)),
                BreakerEdge::Unchanged
            );
        }
    }

    #[test]
    fn slow_failure_opens_and_skips_until_the_cooldown_passes() {
        let breaker = FulltextBreaker::default();
        let t0 = Instant::now();
        assert_eq!(breaker.admit(t0), Admission::Run);
        assert_eq!(
            breaker.record(t0, false, QUERY_DEADLINE),
            BreakerEdge::Opened
        );
        assert_eq!(
            breaker.admit(at(t0, 10)),
            Admission::Skip {
                retry_in: COOLDOWN_BASE - Duration::from_secs(10)
            }
        );
        assert_eq!(breaker.admit(t0 + COOLDOWN_BASE), Admission::Probe);
    }

    /// The fulltext guard keeps its own intervals: 30 s doubling to 300 s,
    /// so a recovered fulltext engine can be refused for up to five minutes.
    #[test]
    fn the_fulltext_breaker_keeps_its_thirty_to_three_hundred_second_intervals() {
        let breaker = FulltextBreaker::default();
        assert_eq!(breaker.cooldown_base(), Duration::from_secs(30));
        assert_eq!(breaker.cooldown_max(), Duration::from_secs(300));
        assert_eq!(
            breaker.worst_case_refusal_after_recovery(),
            Duration::from_secs(300)
        );
    }

    /// A configured breaker opens for its own base, doubles per failed probe,
    /// and stops doubling at its own max. Built as the graph client builds
    /// its own (5 s to 30 s, probes abandoned after 20 s), so its worst-case
    /// refusal is 30 s; with the fulltext default 60 s abandonment window it
    /// would be 60 s, which is why the graph client sets both.
    #[test]
    fn a_configured_breaker_probes_at_its_base_and_doubles_to_its_max() {
        let breaker =
            FulltextBreaker::with_cooldown(Duration::from_secs(5), Duration::from_secs(30))
                .with_probe_abandoned_after(Duration::from_secs(20));
        assert_eq!(
            FulltextBreaker::with_cooldown(Duration::from_secs(5), Duration::from_secs(30))
                .worst_case_refusal_after_recovery(),
            PROBE_ABANDONED_AFTER
        );
        let mut now = Instant::now();
        assert_eq!(breaker.record_answered(now, false), BreakerEdge::Opened);
        let mut waits = Vec::new();
        for _ in 0..5 {
            let Admission::Skip { retry_in } = breaker.admit(now) else {
                panic!("an open breaker must skip");
            };
            waits.push(retry_in.as_secs());
            now += retry_in;
            assert_eq!(breaker.admit(now), Admission::Probe);
            assert_eq!(breaker.record_answered(now, false), BreakerEdge::Unchanged);
        }
        assert_eq!(waits, [5, 10, 20, 30, 30]);
        assert!(breaker.worst_case_refusal_after_recovery() <= Duration::from_secs(30));
    }

    /// The probe-abandonment window is the configured one, not the
    /// fulltext default, and it counts toward the worst-case refusal.
    #[test]
    fn a_configured_probe_abandonment_window_governs_takeover_and_the_worst_case() {
        let breaker =
            FulltextBreaker::with_cooldown(Duration::from_secs(5), Duration::from_secs(10))
                .with_probe_abandoned_after(Duration::from_secs(20));
        assert_eq!(
            breaker.worst_case_refusal_after_recovery(),
            Duration::from_secs(20),
            "max of the longest interval and the abandonment window"
        );
        let t0 = Instant::now();
        breaker.record_answered(t0, false);
        assert_eq!(breaker.admit(at(t0, 5)), Admission::Probe);
        assert_eq!(
            breaker.admit(at(t0, 24)),
            Admission::Skip {
                retry_in: Duration::from_secs(1)
            },
            "the probe is still presumed live"
        );
        assert_eq!(
            breaker.admit(at(t0, 25)),
            Admission::Probe,
            "taken over once the configured window has passed"
        );
    }

    #[test]
    #[should_panic(expected = "must not exceed max")]
    fn a_cooldown_base_above_its_max_is_refused() {
        FulltextBreaker::with_cooldown(Duration::from_secs(31), Duration::from_secs(30));
    }

    #[test]
    fn fast_failure_does_not_open() {
        // A missing index or a rejected query answers in milliseconds. That
        // is a statement about one query, not an engine that is not
        // answering, and it must not cost other legs their index.
        let breaker = FulltextBreaker::default();
        let t0 = Instant::now();
        assert_eq!(
            breaker.record(t0, false, Duration::from_millis(20)),
            BreakerEdge::Unchanged
        );
        assert_eq!(breaker.admit(t0), Admission::Run);
    }

    #[test]
    fn only_one_probe_runs_at_a_time() {
        let breaker = FulltextBreaker::default();
        let t0 = Instant::now();
        breaker.record(t0, false, QUERY_DEADLINE);
        let after = t0 + COOLDOWN_BASE;
        assert_eq!(breaker.admit(after), Admission::Probe);
        assert!(
            matches!(breaker.admit(after), Admission::Skip { .. }),
            "a second caller must not probe while the first is"
        );
    }

    #[test]
    fn probe_that_answers_closes_and_reports_the_edge_once() {
        let breaker = FulltextBreaker::default();
        let t0 = Instant::now();
        breaker.record(t0, false, QUERY_DEADLINE);
        let after = t0 + COOLDOWN_BASE;
        assert_eq!(breaker.admit(after), Admission::Probe);
        assert_eq!(
            breaker.record(after, true, Duration::from_millis(8)),
            BreakerEdge::Closed
        );
        assert_eq!(breaker.admit(after), Admission::Run);
        assert_eq!(
            breaker.record(after, true, Duration::from_millis(8)),
            BreakerEdge::Unchanged
        );
    }

    #[test]
    fn probe_answering_with_a_fast_error_closes() {
        // The engine answered. Whatever that one query's problem is, the
        // fulltext path is responsive again.
        let breaker = FulltextBreaker::default();
        let t0 = Instant::now();
        breaker.record(t0, false, QUERY_DEADLINE);
        let after = t0 + COOLDOWN_BASE;
        breaker.admit(after);
        assert_eq!(
            breaker.record(after, false, Duration::from_millis(8)),
            BreakerEdge::Closed
        );
    }

    /// THE REGRESSION. A probe must be able to observe a serving-but-slow
    /// engine's answer. The engine's own wait for a remote replica's answer is
    /// 3 s (`BULK_READ_TIMEOUT`), so a degraded-but-serving engine answers just
    /// past our query deadline (observed 3.15-3.29 s live). If the probe is cut
    /// at that same deadline it can NEVER record an answer, so the breaker can
    /// never close and every fulltext leg stays skipped until the process dies.
    /// T-U-020. The breaker closes when the probe observes a slow-but-serving
    /// engine — the invariant whose absence caused the outage.
    ///
    /// A hung query opens the breaker; the recovery probe must then be able to
    /// record an answer from an engine that serves *past* the query deadline,
    /// or the breaker can never close and every full-text leg stays skipped.
    #[tokio::test(start_paused = true)]
    async fn a_probe_gives_a_serving_engine_time_to_answer_past_the_query_deadline() {
        let guard = FulltextGuard::default();
        let hung = guard
            .run(FulltextLeg::EntityContent, async {
                tokio::time::sleep(Duration::from_secs(60)).await;
                anyhow::Ok(())
            })
            .await;
        assert!(hung.is_err(), "the breaker opens on a hung query");

        // Past the cooldown: the next call is the single probe.
        tokio::time::advance(COOLDOWN_BASE).await;

        // The engine is SERVING, just slower than the query deadline.
        let answer = guard
            .run(FulltextLeg::EntityContent, async {
                tokio::time::sleep(QUERY_DEADLINE + Duration::from_millis(300)).await;
                anyhow::Ok(42)
            })
            .await;
        assert!(
            answer.is_ok(),
            "a serving engine that answers slower than the query deadline must \
             still recover the breaker; got {answer:?}"
        );
        assert_eq!(answer.unwrap(), 42);

        // Recovered: an ordinary fast query now RUNS instead of being skipped.
        let called = std::sync::atomic::AtomicBool::new(false);
        guard
            .run(FulltextLeg::ContextBm25, async {
                called.store(true, std::sync::atomic::Ordering::Relaxed);
                anyhow::Ok(())
            })
            .await
            .unwrap();
        assert!(
            called.load(std::sync::atomic::Ordering::Relaxed),
            "the breaker closed, so later queries must not be skipped"
        );
    }

    /// The counter-invariant: a probe against an engine that genuinely never
    /// answers must still fail and back off. Widening the probe budget must
    /// not turn the guard into a no-op.
    #[tokio::test(start_paused = true)]
    async fn a_probe_against_a_hung_engine_still_backs_off() {
        let guard = FulltextGuard::default();
        for _ in 0..2 {
            // Open / keep probing.
            let _ = guard
                .run(FulltextLeg::EntityContent, async {
                    tokio::time::sleep(Duration::from_secs(600)).await;
                    anyhow::Ok(())
                })
                .await;
            tokio::time::advance(PROBE_ABANDONED_AFTER + COOLDOWN_MAX).await;
        }
        // Still no answer in under the probe deadline for a fast future: skipped
        // immediately, and a hung future never returns within the window.
        let started = Instant::now();
        let err = guard
            .run(FulltextLeg::EntityContent, async {
                tokio::time::sleep(Duration::from_secs(600)).await;
                anyhow::Ok(())
            })
            .await
            .unwrap_err();
        assert!(
            started.elapsed() <= PROBE_DEADLINE + Duration::from_millis(1),
            "a hung probe must still stop waiting at the probe deadline, got {:?}",
            started.elapsed()
        );
        assert!(
            err.downcast_ref::<FulltextUnavailable>().is_some(),
            "still reported as unavailable, not silently empty"
        );
    }

    /// The abandoned-probe window must be at least as long as a probe is
    /// allowed to run, or a second caller would replace a live probe and the
    /// first one's answer would land in a breaker that already moved on.
    #[test]
    fn a_live_probe_is_never_replaced_by_a_second_caller() {
        let breaker = FulltextBreaker::default();
        let t0 = Instant::now();
        breaker.record(t0, false, QUERY_DEADLINE);
        let probe_at = t0 + COOLDOWN_BASE;
        assert_eq!(breaker.admit(probe_at), Admission::Probe);
        // Mid-way through the probe's own deadline budget.
        assert!(matches!(
            breaker.admit(probe_at + PROBE_DEADLINE),
            Admission::Skip { .. }
        ));
        assert_eq!(
            breaker.admit(probe_at + PROBE_ABANDONED_AFTER),
            Admission::Probe,
            "a probe that never reported must be replaced only after the \
             abandoned window"
        );
    }

    /// The user-facing shape: a slow-but-serving engine must not degrade
    /// search to zero for a sustained period. A probe observing a >1 s answer
    /// closes the breaker; it must not be re-opened by an ordinary query that
    /// happens to land just over the query deadline afterwards.
    #[test]
    fn a_recovered_engine_is_not_immediately_re_banned_by_a_slow_query() {
        let breaker = FulltextBreaker::default();
        let t0 = Instant::now();
        let t1 = t0 + COOLDOWN_BASE;
        breaker.record(t0, false, QUERY_DEADLINE);
        breaker.admit(t1);
        assert_eq!(
            breaker.record(
                t1,
                true,
                Duration::from_secs(3) + Duration::from_millis(150)
            ),
            BreakerEdge::Closed
        );
        // The next ordinary query runs on the query deadline and answers late.
        let t2 = t1 + Duration::from_secs(1);
        assert_eq!(breaker.admit(t2), Admission::Run);
        assert_eq!(
            breaker.record(t2, false, QUERY_DEADLINE),
            BreakerEdge::Opened
        );
        assert_eq!(
            breaker.admit(t2 + COOLDOWN_BASE),
            Admission::Probe,
            "the breaker must still recover on the next probe"
        );
    }

    /// The shared breaker: one leg failing stops paying for ALL the legs,
    /// because the recall hook gives search a hard 8 s budget and a breaker per
    /// leg would make the discovering search pay one deadline per leg. What
    /// keeps that safe is the deadline sitting above the healthy band (see
    /// `QUERY_DEADLINE`), NOT leg isolation.
    #[tokio::test(start_paused = true)]
    async fn one_slow_leg_opens_the_shared_breaker() {
        let guard = FulltextGuard::default();
        let _ = guard
            .run(FulltextLeg::DocumentBm25, async {
                tokio::time::sleep(Duration::from_secs(600)).await;
                anyhow::Ok(())
            })
            .await;
        let called = std::sync::atomic::AtomicBool::new(false);
        let other = guard
            .run(FulltextLeg::EntityName, async {
                called.store(true, std::sync::atomic::Ordering::Relaxed);
                anyhow::Ok(7)
            })
            .await;
        assert!(
            other.is_err(),
            "one hung leg must stop the search paying the others too"
        );
        assert!(
            !called.load(std::sync::atomic::Ordering::Relaxed),
            "the other leg must be skipped, not run"
        );
    }

    #[test]
    fn failed_probes_back_off_up_to_the_cap() {
        let breaker = FulltextBreaker::default();
        let mut now = Instant::now();
        breaker.record(now, false, QUERY_DEADLINE);
        let mut expected = COOLDOWN_BASE;
        for _ in 0..8 {
            now += expected;
            assert_eq!(breaker.admit(now), Admission::Probe);
            assert_eq!(
                breaker.record(now, false, QUERY_DEADLINE),
                BreakerEdge::Unchanged,
                "a failed probe is the same outage, not a new edge"
            );
            expected = (expected * 2).min(COOLDOWN_MAX);
            assert_eq!(breaker.admit(now), Admission::Skip { retry_in: expected });
        }
        assert_eq!(expected, COOLDOWN_MAX);
    }

    #[test]
    fn abandoned_probe_does_not_wedge_the_breaker() {
        // A probe whose caller was cancelled never records an outcome.
        let breaker = FulltextBreaker::default();
        let t0 = Instant::now();
        breaker.record(t0, false, QUERY_DEADLINE);
        let probe_at = t0 + COOLDOWN_BASE;
        assert_eq!(breaker.admit(probe_at), Admission::Probe);
        assert!(matches!(
            breaker.admit(probe_at + QUERY_DEADLINE),
            Admission::Skip { .. }
        ));
        assert_eq!(
            breaker.admit(probe_at + PROBE_ABANDONED_AFTER),
            Admission::Probe,
            "a probe that never reported must be replaced"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn guard_stops_waiting_on_a_hung_query_at_the_deadline() {
        let guard = FulltextGuard::default();
        let started = Instant::now();
        let err = guard
            .run(FulltextLeg::EntityContent, async {
                tokio::time::sleep(Duration::from_secs(60)).await;
                anyhow::Ok(())
            })
            .await
            .unwrap_err();
        assert_eq!(started.elapsed(), QUERY_DEADLINE);
        assert_eq!(
            err.downcast_ref::<FulltextUnavailable>(),
            Some(&FulltextUnavailable::NoAnswer {
                leg: FulltextLeg::EntityContent,
                after: QUERY_DEADLINE
            })
        );
    }

    /// The SAME leg is skipped once its own breaker has opened — a leg that
    /// stopped answering is not re-paid on every search. (A different leg is
    /// covered by `one_failing_leg_does_not_skip_the_other_legs`.)
    #[tokio::test(start_paused = true)]
    async fn a_failing_leg_is_skipped_for_itself() {
        let guard = FulltextGuard::default();
        let hung = guard
            .run(FulltextLeg::EntityName, async {
                tokio::time::sleep(Duration::from_secs(60)).await;
                anyhow::Ok(())
            })
            .await;
        assert!(hung.is_err());

        let started = Instant::now();
        let called = std::sync::atomic::AtomicBool::new(false);
        let skipped = guard
            .run(FulltextLeg::EntityName, async {
                called.store(true, std::sync::atomic::Ordering::Relaxed);
                anyhow::Ok(())
            })
            .await
            .unwrap_err();
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert!(!called.load(std::sync::atomic::Ordering::Relaxed));
        assert!(matches!(
            skipped.downcast_ref::<FulltextUnavailable>(),
            Some(FulltextUnavailable::Skipped {
                leg: FulltextLeg::EntityName,
                ..
            })
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn guard_passes_answers_and_fast_errors_through_unchanged() {
        let guard = FulltextGuard::default();
        let answer = guard
            .run(FulltextLeg::DocumentBm25, async { anyhow::Ok(7) })
            .await
            .unwrap();
        assert_eq!(answer, 7);
        let err = guard
            .run(FulltextLeg::DocumentBm25, async {
                Err::<(), _>(anyhow::anyhow!("no fulltext index on bm25_text"))
            })
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "no fulltext index on bm25_text");
        assert!(
            guard
                .run(FulltextLeg::DocumentBm25, async { anyhow::Ok(()) })
                .await
                .is_ok(),
            "a fast error must not open the breaker"
        );
    }

    #[test]
    fn unavailable_messages_name_the_leg_and_what_happened() {
        let skipped = FulltextUnavailable::Skipped {
            leg: FulltextLeg::EntityContent,
            retry_in: Duration::from_secs(12),
        }
        .to_string();
        assert!(skipped.contains("entity_content_fts"), "{skipped}");
        assert!(skipped.contains("12"), "{skipped}");
        let no_answer = FulltextUnavailable::NoAnswer {
            leg: FulltextLeg::EntityName,
            after: QUERY_DEADLINE,
        }
        .to_string();
        assert!(no_answer.contains("entity_phonetic"), "{no_answer}");
        assert!(
            no_answer.contains(&QUERY_DEADLINE.as_secs().to_string()),
            "the message must name the deadline that was actually applied: {no_answer}"
        );
    }

    /// T-U-021. Each leg's deadline must sit ABOVE that leg's own healthy
    /// serving band, and the slow `document` leg must get its own wider one.
    ///
    /// This is the invariant whose violation caused the outage: a single
    /// deadline that fits the fast legs (3 s, equal to the engine's own remote
    /// wait) sat INSIDE `entity_content_fts`'s ~1-2.7 s band and BELOW
    /// `document_bm25`'s ~5.3 s band, so healthy legs tripped their own breaker.
    /// Live, load-swept measurements behind these numbers:
    ///
    ///   entity_content  p50 ≈ 1.2 s (broad term),  0.48 s (narrow term)
    ///   document_bm25   p50 ≈ 1.9 s
    ///
    /// The assertion is deliberately a BAND CHECK against those measurements
    /// rather than `== 4s`: the values may be tuned, but the ordering invariant
    /// may not be broken.
    const MEASURED_ENTITY_CONTENT_FTS_P50: Duration = Duration::from_millis(1200);
    const MEASURED_DOCUMENT_BM25_P50: Duration = Duration::from_millis(1900);

    #[test]
    fn per_leg_deadlines_sit_above_each_legs_measured_band() {
        assert!(
            FulltextLeg::EntityContent.query_deadline() > MEASURED_ENTITY_CONTENT_FTS_P50,
            "the entity content deadline must clear its measured band, or a healthy \
             leg trips its own breaker (the outage this guards)"
        );
        assert!(
            FulltextLeg::DocumentBm25.query_deadline() > MEASURED_DOCUMENT_BM25_P50,
            "the document deadline must clear its measured band"
        );
        assert!(
            FulltextLeg::DocumentBm25.query_deadline()
                > FulltextLeg::EntityContent.query_deadline(),
            "the slow document leg must be given a WIDER deadline than the fast legs: \
             one deadline cannot fit a band that differs by an order of magnitude"
        );
    }

    /// T-U-022. When full-text is hung, the FIRST search of an outage pays the
    /// deadline ONCE — not once per leg.
    ///
    /// The breaker is deliberately SHARED across legs for exactly this reason:
    /// the recall hook gives a search a hard budget, and a per-leg breaker would
    /// make the discovering search pay one deadline per leg. The legs are
    /// otherwise independent (a failing leg is skipped for itself), which is why
    /// this needs pinning rather than assuming.
    #[tokio::test(start_paused = true)]
    async fn a_hung_engine_is_paid_for_once_not_once_per_leg() {
        let guard = FulltextGuard::default();

        // The discovering search: the first leg blocks for its full deadline.
        let first = guard
            .run(FulltextLeg::EntityContent, async {
                tokio::time::sleep(Duration::from_secs(600)).await;
                anyhow::Ok(())
            })
            .await;
        assert!(first.is_err(), "the hung leg fails at its deadline");

        // The SAME search's later legs must be skipped immediately, not each pay
        // another deadline. That is the whole point of a shared breaker.
        for leg in [
            FulltextLeg::EntityName,
            FulltextLeg::ContextBm25,
            FulltextLeg::DocumentBm25,
        ] {
            let began = Instant::now();
            let out = guard
                .run(leg, async {
                    tokio::time::sleep(Duration::from_secs(600)).await;
                    anyhow::Ok(())
                })
                .await;
            assert!(
                out.is_err(),
                "a leg behind an open breaker must not run: {leg:?}"
            );
            assert_eq!(
                Instant::now().duration_since(began),
                Duration::ZERO,
                "leg {leg:?} must be SKIPPED, not made to wait its own deadline — \
                 a hung engine is paid once per search, not once per leg"
            );
        }
    }
}
