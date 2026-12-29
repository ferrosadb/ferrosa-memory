//! Asks the decision server whether an ingest repeats a stored fact.
//!
//! When dedup finds an exact-name candidate, the name alone cannot tell "the
//! same fact was refreshed" from "an unrelated fact borrowed this name". With
//! `[models.decision]` configured, `smart_ingest` asks. Without it, an equal
//! name updates.
//!
//! A server that is down, slow or malformed fails open to the exact-name
//! verdict: a decision model's outage must not make ingest unavailable. The
//! client logs when the outage starts and ends.

use crate::models::{DecisionClient, ModelError};
use serde_json::json;

/// The midpoint of a calibrated probability.
pub const SAME_FACT_THRESHOLD: f64 = 0.5;

/// Longest wait for the question. An agent's stop hook waits on the ingest
/// that asks it, so this stays short however long `timeout_ms` is.
pub const DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);

/// Characters of each text the question carries.
pub const MAX_TEXT_CHARS: usize = 4_000;

const QUESTION: &str = "Does the incoming text describe the SAME fact as the existing text? Answer yes only when they state the same information, not merely a related topic.";

/// The first `max` characters of `text`, cut on a character boundary.
#[must_use]
pub fn truncate_chars(text: &str, max: usize) -> &str {
    match text.char_indices().nth(max) {
        Some((cut, _)) => &text[..cut],
        None => text,
    }
}

/// Whether `incoming` states the same fact as `existing`.
///
/// # Errors
///
/// The server failed or was late. The caller keeps the exact-name verdict.
pub async fn same_fact(
    client: &DecisionClient,
    existing: &str,
    incoming: &str,
) -> Result<bool, ModelError> {
    let state = json!({
        "existing": truncate_chars(existing, MAX_TEXT_CHARS),
        "incoming": truncate_chars(incoming, MAX_TEXT_CHARS),
    });
    let questions = [("same_fact", QUESTION)];
    let scores = client
        .ask_within(&state, &questions, Some(DEADLINE))
        .await?;
    Ok(scores[0] >= SAME_FACT_THRESHOLD)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_cuts_on_a_character_boundary() {
        assert_eq!(truncate_chars("héllo", 2), "hé");
        assert_eq!(truncate_chars("abc", 10), "abc");
        assert_eq!(truncate_chars("", 3), "");
    }
}
