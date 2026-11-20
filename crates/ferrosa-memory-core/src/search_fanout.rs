//! What retrieval work one `hybrid_search` call actually issues.
//!
//! `hybrid_search` queries a set of session partitions, and within each it runs
//! a set of retrieval legs — phonetic, full-text, BM25, ANN, folds. Both
//! dimensions are loops, and every leg is `.await`ed in turn, so the work is the
//! CROSS PRODUCT of sessions and legs, issued strictly one at a time.
//!
//! Measured on the live cluster 2026-09-21, same query, varying only how many
//! legs the fusion profile enables:
//!
//! ```text
//! semantic-only    0.37s
//! bm25-only        6.04s
//! default         19.88s
//! ```
//!
//! Latency tracks the NUMBER of legs, not the cost of any one: a single
//! full-text leg is ~1.4s replica-side, and the default profile over three
//! session partitions issues dozens of them back to back.
//!
//! This module makes that fan-out explicit and countable instead of implicit in
//! the shape of two nested loops. [`plan_legs`] answers "what will this search
//! issue?" as data, which is both the number worth reporting in diagnostics and
//! the input a concurrent executor needs: the legs are independent — each
//! produces candidates that are only combined later, during fusion — so nothing
//! about the plan forces them to run in sequence.

use uuid::Uuid;

/// Whether a signal's weight enables it. Mirrors `hybrid_search::source_enabled`.
fn enabled(weight: f64) -> bool {
    weight > 0.0
}

/// One unit of retrieval work: one leg against one session partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegTask {
    /// The session partition this leg queries.
    pub session: Uuid,
    /// Stable leg name, matching the `source` field on the results it produces
    /// and the key used for per-leg failure reporting.
    pub leg: &'static str,
}

/// The weights `plan_legs` consults, named so a caller cannot transpose them.
///
/// A struct rather than a long argument list because these are all `f64` and a
/// swapped pair would compile and silently plan the wrong legs.
#[derive(Debug, Clone, Copy)]
pub struct LegWeights {
    pub phonetic: f64,
    pub entity_content_fts: f64,
    pub ann: f64,
    pub fold: f64,
    pub context_bm25: f64,
    pub context_ann: f64,
    pub document_bm25: f64,
    pub document_phonetic: f64,
    pub document_ann: f64,
}

/// One row of the leg table: stable name, how to read its weight, and whether
/// it needs a query embedding.
type LegSpec = (&'static str, fn(&LegWeights) -> f64, bool);

/// Every leg, in a fixed order. One table, so adding a leg cannot leave the
/// planner and the executor disagreeing about what exists.
const LEGS: &[LegSpec] = &[
    ("entity_phonetic", |w| w.phonetic, false),
    ("entity_content_fts", |w| w.entity_content_fts, false),
    ("entity_ann", |w| w.ann, true),
    ("fold", |w| w.fold, true),
    ("context_bm25", |w| w.context_bm25, false),
    ("context_ann", |w| w.context_ann, true),
    ("document_bm25", |w| w.document_bm25, false),
    ("document_phonetic", |w| w.document_phonetic, false),
    ("document_ann", |w| w.document_ann, true),
];

/// The retrieval work a search will issue, as data.
///
/// One task per (session, enabled leg). A leg that needs an embedding is only
/// planned when one is available — without it the leg cannot run at all, so
/// planning it would overstate the fan-out and, in a concurrent executor, spawn
/// work guaranteed to do nothing.
///
/// Order is deterministic — sessions in the order given, legs in one fixed
/// internal order — so a plan can be compared across calls and a concurrent
/// executor can fuse in plan order rather than completion order.
pub fn plan_legs(sessions: &[Uuid], weights: &LegWeights, has_embedding: bool) -> Vec<LegTask> {
    let mut tasks = Vec::new();
    for &session in sessions {
        for (leg, weight_of, needs_embedding) in LEGS {
            if !enabled(weight_of(weights)) {
                continue;
            }
            if *needs_embedding && !has_embedding {
                continue;
            }
            tasks.push(LegTask { session, leg });
        }
    }
    tasks
}

/// How many retrieval round trips a plan issues.
///
/// Worth reporting: run sequentially this is a multiplier on latency, and it is
/// the number that explains a slow search far better than any single leg's
/// timing does.
pub fn fanout_width(plan: &[LegTask]) -> usize {
    plan.len()
}

/// What one planned leg produced.
///
/// The failure is carried, not discarded: a leg that errored contributed
/// nothing, and that must not be mistaken for a leg that matched nothing. The
/// cause is a formatted string rather than the error itself so an outcome stays
/// comparable and cheap to move, and the format matches the one
/// `record_leg_failure` already writes into `retrieval_notes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegOutcome<T> {
    /// Which leg against which session partition.
    pub task: LegTask,
    /// What it returned, or why it had nothing.
    pub outcome: Result<T, String>,
}

/// Run every planned leg and collect what each produced.
///
/// The legs share no data — each produces candidates that are only combined
/// later, during fusion — so nothing about the plan forces them to run one at a
/// time. Running them concurrently turns the fan-out from a multiplier on
/// latency into the cost of the SLOWEST leg.
///
/// Two guarantees the caller depends on:
///
/// - **Output is in PLAN order, never completion order.** Fusion combines these
///   lists positionally against a parallel weights vector, so ordering by
///   whichever leg happened to answer first would make two identical searches
///   return different results.
/// - **A failing leg does not fail the search**, and does not vanish either: it
///   comes back as an `Err` outcome that still names its leg and session.
///
/// Concurrency here is cooperative — the futures are polled together on one
/// task rather than spawned. That is deliberate: `tokio::spawn` would demand
/// `'static`, and every leg borrows `storage` and `ctx`. Polling them together
/// gives full overlap of the network round trips, which is where the time
/// actually goes.
pub async fn run_legs<T, F, Fut>(plan: &[LegTask], run: F) -> Vec<LegOutcome<T>>
where
    F: Fn(LegTask) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    let legs = plan.iter().map(|&task| {
        let leg = run(task);
        async move {
            LegOutcome {
                task,
                outcome: leg.await.map_err(|e| format!("{e:#}")),
            }
        }
    });
    // `join_all` yields results positionally, so plan order survives whatever
    // order the legs actually finished in.
    futures_util::future::join_all(legs).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_on() -> LegWeights {
        LegWeights {
            phonetic: 1.0,
            entity_content_fts: 1.5,
            ann: 1.0,
            fold: 1.0,
            context_bm25: 1.5,
            context_ann: 1.0,
            document_bm25: 2.5,
            document_phonetic: 1.0,
            document_ann: 1.5,
        }
    }

    fn all_off() -> LegWeights {
        LegWeights {
            phonetic: 0.0,
            entity_content_fts: 0.0,
            ann: 0.0,
            fold: 0.0,
            context_bm25: 0.0,
            context_ann: 0.0,
            document_bm25: 0.0,
            document_phonetic: 0.0,
            document_ann: 0.0,
        }
    }

    fn sessions(n: usize) -> Vec<Uuid> {
        (0..n).map(|i| Uuid::from_u128(i as u128 + 1)).collect()
    }

    fn legs_of(plan: &[LegTask]) -> Vec<&'static str> {
        plan.iter().map(|t| t.leg).collect()
    }

    /// No sessions means no work, not "query everything".
    #[test]
    fn no_sessions_plans_nothing() {
        assert!(plan_legs(&[], &all_on(), true).is_empty());
    }

    /// Every weight off means no retrieval at all.
    #[test]
    fn every_weight_disabled_plans_nothing() {
        assert!(plan_legs(&sessions(3), &all_off(), true).is_empty());
    }

    /// A disabled leg is not planned, however many sessions there are.
    #[test]
    fn a_disabled_leg_is_never_planned() {
        let mut w = all_on();
        w.document_bm25 = 0.0;
        let plan = plan_legs(&sessions(3), &w, true);
        assert!(
            !legs_of(&plan).contains(&"document_bm25"),
            "a zero-weighted leg must not be planned"
        );
    }

    /// Vector legs cannot run without a query embedding, so planning them would
    /// overstate the fan-out and spawn work guaranteed to do nothing.
    #[test]
    fn vector_legs_are_not_planned_without_an_embedding() {
        let plan = plan_legs(&sessions(1), &all_on(), false);
        for vector_leg in ["entity_ann", "fold", "context_ann", "document_ann"] {
            assert!(
                !legs_of(&plan).contains(&vector_leg),
                "{vector_leg} needs an embedding and must not be planned without one"
            );
        }
        // The lexical legs are unaffected.
        assert!(legs_of(&plan).contains(&"entity_content_fts"));
        assert!(legs_of(&plan).contains(&"document_bm25"));
    }

    #[test]
    fn vector_legs_are_planned_when_an_embedding_is_available() {
        let plan = plan_legs(&sessions(1), &all_on(), true);
        for vector_leg in ["entity_ann", "fold", "context_ann", "document_ann"] {
            assert!(legs_of(&plan).contains(&vector_leg), "{vector_leg} missing");
        }
    }

    /// The fan-out is the CROSS PRODUCT — every enabled leg runs against every
    /// session partition. This is the multiplier that makes a search slow while
    /// each individual leg looks fine.
    #[test]
    fn the_plan_is_the_cross_product_of_sessions_and_enabled_legs() {
        let per_session = plan_legs(&sessions(1), &all_on(), true).len();
        for n in 1..=4 {
            let plan = plan_legs(&sessions(n), &all_on(), true);
            assert_eq!(
                fanout_width(&plan),
                per_session * n,
                "{n} sessions should issue {n}x the per-session legs"
            );
        }
    }

    /// The live default: `scope=both` resolves to three session partitions
    /// (caller, tenant-global, nil) and the default profile enables every leg.
    /// Run sequentially that is 27 round trips for one search — which is what
    /// a ~20s default search actually is.
    #[test]
    fn the_live_default_shape_issues_dozens_of_round_trips() {
        let plan = plan_legs(&sessions(3), &all_on(), true);
        assert_eq!(fanout_width(&plan), 27);
    }

    /// Deterministic: sessions in the order given, legs in a fixed order. A
    /// concurrent executor fuses in plan order rather than completion order, so
    /// the plan must not wobble between calls.
    #[test]
    fn the_plan_order_is_deterministic() {
        let s = sessions(2);
        assert_eq!(
            plan_legs(&s, &all_on(), true),
            plan_legs(&s, &all_on(), true)
        );
    }

    /// Sessions appear in the order supplied, so the caller's own session is
    /// planned first when it is listed first.
    #[test]
    fn sessions_are_planned_in_the_order_given() {
        let s = sessions(3);
        let plan = plan_legs(&s, &all_on(), true);
        let first_of_each: Vec<Uuid> = {
            let mut seen = Vec::new();
            for t in &plan {
                if !seen.contains(&t.session) {
                    seen.push(t.session);
                }
            }
            seen
        };
        assert_eq!(first_of_each, s);
    }

    /// Each (session, leg) pair appears exactly once — no leg is issued twice
    /// against the same partition.
    #[test]
    fn no_session_leg_pair_is_planned_twice() {
        let plan = plan_legs(&sessions(3), &all_on(), true);
        let mut pairs: Vec<(Uuid, &str)> = plan.iter().map(|t| (t.session, t.leg)).collect();
        let before = pairs.len();
        pairs.sort();
        pairs.dedup();
        assert_eq!(
            pairs.len(),
            before,
            "a (session, leg) pair was planned twice"
        );
    }

    /// A negative weight is disabled, not enabled-by-absolute-value.
    #[test]
    fn a_negative_weight_is_disabled() {
        let mut w = all_off();
        w.phonetic = -1.0;
        assert!(plan_legs(&sessions(1), &w, true).is_empty());
    }

    // ---- run_legs --------------------------------------------------------

    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// The live default shape: three session partitions x nine legs.
    fn live_plan() -> Vec<LegTask> {
        plan_legs(&sessions(3), &all_on(), true)
    }

    #[tokio::test]
    async fn an_empty_plan_runs_nothing() {
        let ran = Arc::new(Mutex::new(0usize));
        let seen = Arc::clone(&ran);
        let outcomes: Vec<LegOutcome<()>> = run_legs(&[], move |_| {
            let seen = Arc::clone(&seen);
            async move {
                *seen.lock().unwrap() += 1;
                Ok(())
            }
        })
        .await;
        assert!(outcomes.is_empty());
        assert_eq!(*ran.lock().unwrap(), 0, "an empty plan must issue no work");
    }

    /// Every planned leg runs, exactly once. A leg silently skipped is a
    /// silently short result set.
    #[tokio::test]
    async fn every_planned_leg_runs_exactly_once() {
        let plan = live_plan();
        let outcomes = run_legs(&plan, |task| async move { Ok(task) }).await;

        assert_eq!(outcomes.len(), plan.len());
        let mut ran: Vec<LegTask> = outcomes.iter().map(|o| o.task).collect();
        let before = ran.len();
        ran.sort_by_key(|t| (t.session, t.leg));
        ran.dedup();
        assert_eq!(ran.len(), before, "a leg ran twice");
    }

    /// The determinism guarantee. Completion order is REVERSED against plan
    /// order here: the last leg answers instantly, the first takes longest.
    /// Fusion combines these lists positionally against a parallel weights
    /// vector, so ordering by whoever answered first would make two identical
    /// searches return different results.
    #[tokio::test(start_paused = true)]
    async fn outcomes_come_back_in_plan_order_not_completion_order() {
        let plan = live_plan();
        let n = plan.len();
        let position: HashMap<(Uuid, &'static str), usize> = plan
            .iter()
            .enumerate()
            .map(|(i, t)| ((t.session, t.leg), i))
            .collect();

        let outcomes = run_legs(&plan, |task| {
            // Plan position 0 sleeps longest, the last sleeps not at all.
            let delay = (n - position[&(task.session, task.leg)]) as u64;
            async move {
                tokio::time::sleep(Duration::from_secs(delay)).await;
                Ok(task)
            }
        })
        .await;

        let got: Vec<LegTask> = outcomes.iter().map(|o| o.task).collect();
        assert_eq!(
            got, plan,
            "outcomes must follow the plan, not the order legs happened to finish"
        );
    }

    /// A failing leg contributes nothing but must not fail the search — and
    /// must not vanish either. `hybrid_search` reports it in `retrieval_notes`,
    /// which it can only do if the failure survives with its identity.
    #[tokio::test]
    async fn a_failing_leg_is_reported_and_the_others_still_answer() {
        let plan = live_plan();
        let outcomes = run_legs(&plan, |task| async move {
            if task.leg == "document_bm25" {
                anyhow::bail!("bulk lane timeout");
            }
            Ok(task)
        })
        .await;

        assert_eq!(outcomes.len(), plan.len(), "a failure must not drop legs");

        let failed: Vec<&LegOutcome<LegTask>> =
            outcomes.iter().filter(|o| o.outcome.is_err()).collect();
        assert_eq!(
            failed.len(),
            3,
            "document_bm25 fails against each of the three sessions"
        );
        for o in &failed {
            assert_eq!(o.task.leg, "document_bm25", "the wrong leg was blamed");
            assert!(
                o.outcome
                    .as_ref()
                    .unwrap_err()
                    .contains("bulk lane timeout"),
                "the cause must survive: {:?}",
                o.outcome
            );
        }
        assert!(
            outcomes
                .iter()
                .filter(|o| o.task.leg != "document_bm25")
                .all(|o| o.outcome.is_ok()),
            "one leg failing must not fail its neighbours"
        );
    }

    /// THE POINT OF THE MODULE.
    ///
    /// Measured on the live cluster 2026-09-21: a default search took 19.88 s
    /// while a single-leg profile took 0.37 s, because the legs were awaited
    /// one at a time. Here each of the 27 legs takes 1 s of virtual time. Run
    /// sequentially that is 27 s; run concurrently it is 1 s.
    ///
    /// The clock is VIRTUAL (`start_paused`), so this is exact rather than a
    /// wall-clock race: fully overlapped, 27 one-second legs cost one second.
    /// Asserting under two seconds pins full overlap and still leaves room for
    /// an executor that polls in batches, while sequential execution (27 s) and
    /// any accidental serialisation fail loudly.
    #[tokio::test(start_paused = true)]
    async fn the_legs_run_concurrently_rather_than_one_after_another() {
        let plan = live_plan();
        assert_eq!(plan.len(), 27, "guarding the shape this test reasons about");

        let started = tokio::time::Instant::now();
        let outcomes = run_legs(&plan, |task| async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Ok(task)
        })
        .await;
        let elapsed = started.elapsed();

        assert_eq!(outcomes.len(), 27);
        assert!(
            elapsed < Duration::from_secs(2),
            "27 one-second legs took {elapsed:?}; concurrent they cost 1s, \
             sequential 27s — this is the ~20s live search"
        );
    }

    /// Concurrency must not be bought by abandoning slow legs. The whole
    /// fan-out waits for its slowest member and still returns every answer.
    #[tokio::test(start_paused = true)]
    async fn a_slow_leg_is_waited_for_not_dropped() {
        let plan = live_plan();
        let outcomes = run_legs(&plan, |task| async move {
            let delay = if task.leg == "fold" { 30 } else { 1 };
            tokio::time::sleep(Duration::from_secs(delay)).await;
            Ok(task)
        })
        .await;

        assert_eq!(outcomes.len(), plan.len());
        assert!(
            outcomes.iter().all(|o| o.outcome.is_ok()),
            "a slow leg must be awaited, not cancelled into a failure"
        );
    }
}
