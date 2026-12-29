//! Whether a count is a number, or a reason there is no number.
//!
//! `get_stats` used to end every count with `.unwrap_or(0)` — twelve of them in
//! one function. On 2026-09-13 that turned a server refusal into this, on a
//! tenant holding 103,375 entities and 40,311 typed edges:
//!
//! ```text
//! entity_count: 0, edge_count: 0, node_count: 0
//! hint: "Memory is empty. Start ingesting entities, decisions, and patterns."
//! ```
//!
//! What the server actually said, and it was right to:
//!
//! ```text
//! secondary index 'idx_entity_by_tenant' on agent_memory.entity_store is not
//! current; refusing to return incomplete results while index backfill is
//! pending or failed
//! ```
//!
//! The storage layer refused to hand back a count it knew was short. The caller
//! turned that into a confident, reassuring, wrong answer — the exact shape the
//! fail-loud rule exists to prevent. An agent believing it re-ingests a corpus
//! that already exists; a person believing it concludes they lost everything.
//!
//! So a count is now a number OR a reason, never a number standing in for one.

use std::fmt;

/// What one count knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CountOutcome {
    /// The count succeeded. This number is real.
    Known(usize),
    /// A secondary index is mid-rebuild, so the server refused rather than
    /// return a short count. The data is there; it cannot be counted yet.
    Rebuilding,
    /// Something else went wrong, carried verbatim so a reader can act on it.
    Unavailable(String),
    /// A recount failed; this is the previous count and how old it is. It is
    /// a real number, but not a complete answer.
    Stale {
        count: usize,
        age_secs: u64,
        error: String,
    },
}

impl CountOutcome {
    /// The number, when there is one.
    ///
    /// Returns `None` rather than 0 for every non-answer. A caller that wants a
    /// number has to decide what to do without one, which is the decision that
    /// was being made silently before.
    #[must_use]
    pub fn value(&self) -> Option<usize> {
        match self {
            Self::Known(n) | Self::Stale { count: n, .. } => Some(*n),
            Self::Rebuilding | Self::Unavailable(_) => None,
        }
    }

    /// Whether this count could not be taken.
    #[must_use]
    pub fn is_answered(&self) -> bool {
        matches!(self, Self::Known(_))
    }
}

impl fmt::Display for CountOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Known(n) => write!(f, "{n}"),
            Self::Rebuilding => write!(f, "indexes rebuilding"),
            Self::Unavailable(why) => write!(f, "unavailable: {why}"),
            Self::Stale {
                count,
                age_secs,
                error,
            } => write!(
                f,
                "stale: {count} as of {age_secs}s ago; recount failed: {error}"
            ),
        }
    }
}

/// Turn a count result into an outcome, recognising the one refusal that has a
/// specific, actionable meaning.
///
/// The server's refusal is deliberately distinctive text. Matching it is how
/// "the number is not available" becomes "the number is not available YET,
/// because an index is being rebuilt", which is the difference between a reader
/// investigating and a reader waiting.
pub fn classify_count<E: fmt::Display>(result: Result<usize, E>) -> CountOutcome {
    match result {
        Ok(n) => CountOutcome::Known(n),
        Err(error) => {
            let text = error.to_string();
            if mentions_a_stale_index(&text) {
                CountOutcome::Rebuilding
            } else {
                CountOutcome::Unavailable(text)
            }
        }
    }
}

/// Whether an error is the storage layer refusing to read through an index that
/// is not current.
///
/// Matches on TWO markers, not one. "index" alone appears in errors that have
/// nothing to do with a backfill, and reporting those as "rebuilding" would
/// send a reader off to wait for something that is never going to finish.
#[must_use]
pub fn mentions_a_stale_index(error: &str) -> bool {
    let lowered = error.to_lowercase();
    lowered.contains("index")
        && (lowered.contains("is not current")
            || lowered.contains("backfill is pending")
            || lowered.contains("refusing to return incomplete results"))
}

/// The one-line status for a stats response.
///
/// Ordered by what a reader most needs to know. "Indexes are rebuilding" beats
/// every other message because it explains the missing numbers AND says they
/// are coming; without it a reader sees blanks and invents a reason.
///
/// "Memory is empty" is now reachable ONLY when both counts were actually
/// taken and were actually zero. That sentence caused this whole investigation
/// by being printed over a tenant with 2.6 million rows.
#[must_use]
pub fn stats_hint(entity: &CountOutcome, edge: &CountOutcome, healthy: &str) -> String {
    if matches!(entity, CountOutcome::Rebuilding) || matches!(edge, CountOutcome::Rebuilding) {
        return "Indexes are rebuilding, so some counts are unavailable. The data is \
                there and cannot be counted until the backfill finishes — check \
                `ferrosa-ctl index list`."
            .to_string();
    }
    if let CountOutcome::Unavailable(why) = entity {
        return format!("Entity count unavailable: {why}");
    }
    if let CountOutcome::Unavailable(why) = edge {
        return format!("Edge count unavailable: {why}");
    }
    if let CountOutcome::Stale {
        age_secs, error, ..
    } = edge
    {
        return format!(
            "Edge count is {age_secs}s old: the recount failed ({error}). The number \
             shown is the last one counted."
        );
    }
    match (entity.value(), edge.value()) {
        (Some(0), _) => {
            "Memory is empty. Start ingesting entities, decisions, and patterns with ingest."
                .to_string()
        }
        (Some(_), Some(0)) => {
            "Entities exist but no connections. Use the consolidate tool to discover relationships."
                .to_string()
        }
        _ => healthy.to_string(),
    }
}

/// The connectivity nudge (`_hint`), from real counts only.
///
/// Returns `None` unless BOTH counts were actually taken. A claim about how
/// connected memory is, made from a count that timed out, is the same lie as
/// "Memory is empty" over a refused count.
#[must_use]
pub fn connectivity_hint(entity: &CountOutcome, edge: &CountOutcome) -> Option<&'static str> {
    let (CountOutcome::Known(entities), CountOutcome::Known(edges)) = (entity, edge) else {
        return None;
    };
    if *entities > 0 && *edges == 0 {
        Some(
            "Entities exist but no connections. Use the edge tool to link related entities — \
             connected facts are knowledge, isolated facts are data.",
        )
    } else if *entities > 20 && *edges < 5 {
        Some(
            "Many entities but few connections. Use the consolidate tool to discover \
             CO_OCCURS relationships automatically.",
        )
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The live error this module exists for, verbatim from the server on
    /// 2026-09-13.
    const REFUSAL: &str = "server error: cluster error: storage: invalid data: secondary \
        index 'idx_entity_by_tenant' on agent_memory.entity_store is not current; refusing \
        to return incomplete results while index backfill is pending or failed";

    #[derive(Debug)]
    struct Err(String);
    impl fmt::Display for Err {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{}", self.0)
        }
    }
    fn err(text: &str) -> Result<usize, Err> {
        Result::Err(Err(text.to_owned()))
    }

    /// A refused count is NOT zero.
    ///
    /// This is the whole bug. `.unwrap_or(0)` turned the refusal above into
    /// `entity_count: 0` on a tenant holding 103,375 entities.
    #[test]
    fn a_refused_count_is_never_reported_as_zero() {
        let outcome = classify_count(err(REFUSAL));
        assert_eq!(outcome, CountOutcome::Rebuilding);
        assert_eq!(outcome.value(), None, "a refusal must not present a number");
        assert!(!outcome.is_answered());
    }

    /// And the reader is told it is rebuilding, not that memory is empty.
    #[test]
    fn the_hint_says_indexes_are_rebuilding() {
        let hint = stats_hint(
            &CountOutcome::Rebuilding,
            &CountOutcome::Known(0),
            "healthy",
        );
        assert!(hint.to_lowercase().contains("rebuild"), "{hint}");
        assert!(
            !hint.contains("Memory is empty"),
            "the sentence that started this investigation must not be reachable here: {hint}"
        );
    }

    /// One refused count must not silence the ones that worked.
    ///
    /// Measured on the live box: entity_store's count was refused while
    /// typed_edges counted fine at 40,284 — and stats reported BOTH as 0. A
    /// caller that zeroes everything on one failure throws away the numbers it
    /// does have.
    #[test]
    fn a_count_that_succeeded_survives_one_that_did_not() {
        let entities = classify_count(err(REFUSAL));
        let edges = classify_count(Ok::<usize, Err>(40_284));

        assert_eq!(entities.value(), None);
        assert_eq!(
            edges.value(),
            Some(40_284),
            "the edge count was taken successfully and must still be reported"
        );
    }

    /// "Memory is empty" is reachable ONLY when the count really succeeded at 0.
    #[test]
    fn empty_is_claimed_only_when_the_count_actually_said_zero() {
        let hint = stats_hint(&CountOutcome::Known(0), &CountOutcome::Known(0), "healthy");
        assert!(hint.contains("Memory is empty"), "{hint}");
    }

    /// An unrelated failure is NOT reported as a rebuild.
    ///
    /// Telling someone to wait for a backfill that is not running sends them
    /// away from a problem that needs them. The marker has to be specific.
    #[test]
    fn an_unrelated_error_is_not_dressed_up_as_a_rebuild() {
        for text in [
            "connection refused",
            "keyspace agent_memory does not exist",
            "timed out waiting for a coordinator",
            // Says "index" but is not a backfill refusal.
            "no index found for column tenant_id",
        ] {
            let outcome = classify_count(err(text));
            assert_ne!(
                outcome,
                CountOutcome::Rebuilding,
                "{text:?} is not a rebuild and must not be reported as one"
            );
            assert_eq!(outcome.value(), None, "but it is still not a number");
        }
    }

    /// The live read timeout, verbatim from 2026-09-14.
    ///
    /// This is the one the first fix missed. `classify_count` returned
    /// Unavailable correctly and the response said so — but the hint was
    /// decided by a second copy of the precedence written inline in dispatch,
    /// which handled Rebuilding and then fell through to `entity_count == 0`.
    /// `entity_count` is `value().unwrap_or(0)`, so an unavailable count IS a
    /// zero by the time that branch reads it, and a tenant holding ~103,000
    /// entities was told "Memory is empty" underneath an honest status field.
    #[test]
    fn a_timed_out_count_never_says_memory_is_empty() {
        const TIMEOUT: &str = "Database returned an error: Not enough nodes responded to \
            the read request in time to satisfy required consistency level (consistency: \
            One, received: 0, required: 1, data_present: false)";

        let entity = classify_count(err(TIMEOUT));
        let edge = classify_count(err(TIMEOUT));
        assert!(matches!(entity, CountOutcome::Unavailable(_)));

        let hint = stats_hint(&entity, &edge, "healthy");
        assert!(
            !hint.contains("Memory is empty"),
            "a count that timed out must not be reported as an empty memory: {hint}"
        );
        assert!(hint.contains("unavailable"), "{hint}");
    }

    /// And the same when only ONE of the two fails.
    ///
    /// The edge count succeeded at 40,469 while the entity count timed out, so
    /// a rule that only looks at entities would still reach the empty branch.
    #[test]
    fn one_failed_count_beside_a_good_one_still_suppresses_empty() {
        let entity = classify_count(err("read timeout: CL=ONE, received=0"));
        let edge = CountOutcome::Known(40_469);

        let hint = stats_hint(&entity, &edge, "healthy");
        assert!(!hint.contains("Memory is empty"), "{hint}");
        assert_eq!(
            edge.value(),
            Some(40_469),
            "the good count is still reported"
        );
    }

    /// An unrelated failure still reaches the reader, with its reason.
    #[test]
    fn an_unavailable_count_carries_why() {
        let hint = stats_hint(
            &classify_count(err("connection refused")),
            &CountOutcome::Known(5),
            "healthy",
        );
        assert!(hint.contains("connection refused"), "{hint}");
    }

    /// Rebuilding outranks every other message.
    ///
    /// It explains the missing numbers AND says they are coming. Any other
    /// hint leaves the reader inventing a reason for the blanks.
    #[test]
    fn rebuilding_outranks_the_other_hints() {
        let hint = stats_hint(
            &classify_count(err("connection refused")),
            &CountOutcome::Rebuilding,
            "healthy",
        );
        assert!(hint.to_lowercase().contains("rebuild"), "{hint}");
    }

    /// The `_hint` line must obey the same rule as `hint`.
    ///
    /// On 2026-09-28 a tenant with 102,853 entities and 254,601 edges got
    /// `edge_count_status: "unavailable: Request timeout"` AND
    /// `_hint: "Entities exist but no connections. Use create_edge..."` in the
    /// same response. The `_hint` rule was a third copy of the precedence,
    /// written inline in dispatch over the zeroed numbers.
    #[test]
    fn no_connectivity_hint_when_the_edge_count_is_unknown() {
        let entity = CountOutcome::Known(102_853);
        for edge in [
            CountOutcome::Unavailable("Request timeout".to_string()),
            CountOutcome::Rebuilding,
        ] {
            assert_eq!(connectivity_hint(&entity, &edge), None, "edge={edge:?}");
        }
    }

    #[test]
    fn connectivity_hints_only_from_real_numbers() {
        let none = connectivity_hint(&CountOutcome::Known(10), &CountOutcome::Known(0));
        assert!(none.is_some_and(|h| h.contains("no connections")));
        let few = connectivity_hint(&CountOutcome::Known(30), &CountOutcome::Known(2));
        assert!(few.is_some_and(|h| h.contains("few connections")));
        assert_eq!(
            connectivity_hint(&CountOutcome::Known(30), &CountOutcome::Known(500)),
            None
        );
        assert_eq!(
            connectivity_hint(
                &CountOutcome::Unavailable("timeout".to_string()),
                &CountOutcome::Known(0)
            ),
            None,
            "unknown entities cannot anchor a connectivity claim"
        );
    }

    /// A successful count still reads as a plain number on the wire.
    #[test]
    fn a_known_count_displays_as_the_number() {
        assert_eq!(CountOutcome::Known(103_375).to_string(), "103375");
        assert_eq!(CountOutcome::Rebuilding.to_string(), "indexes rebuilding");
    }
}
