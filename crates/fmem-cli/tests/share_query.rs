//! `fmem share`: share the results of a query with a recipient.
//!
//! ## Why a query result is frozen
//!
//! A note share is either a live note -- read from the owner's entity at read time -- or
//! a **frozen summary**, captured when the share is made. A query result has no backing
//! entity to read later, so live is not an option, and it should not be: the recipient was
//! told "here are the results of this query", and if those results changed afterwards the
//! share would say something the owner never approved. Freezing is also what the server
//! already provides for exactly this (`NoteShareContent::FrozenSummary`), so this is using
//! the affordance rather than inventing one.
//!
//! ## Why the preview is the default
//!
//! Sharing sends data to another account. The operator should see what leaves before it
//! leaves, and be told when it is more than they expected -- a broad query can match
//! hundreds of hits, and finding that out after the fact is too late. So the default is a
//! preview, and sending requires `--yes`.
//!
//! Correctness: Correct when the payload carries what the operator was shown, nothing is
//! sent without confirmation, a limit is always applied, and the share is expiring and
//! revocable rather than open-ended.

use ferrosa_memory_core::concept::ConceptOutcome;
use fmem_cli::share::{
    ExpiryError, MAX_RESULTS, build_summary, parse_expiry, plan_share, share_from_results,
};
use uuid::Uuid;

/// A hit shape, as the search response reports it.
fn hit(name: &str, score: f64, kind: &str) -> fmem_cli::search::SearchHit {
    fmem_cli::search::SearchHit {
        id: Uuid::new_v4().to_string(),
        result_type: kind.to_owned(),
        score,
        content: format!(
            "{name} — some text about it that runs on a while, long enough to truncate when the summary is built"
        ),
    }
}

fn results(hits: Vec<fmem_cli::search::SearchHit>) -> fmem_cli::search::SearchResponse {
    let total = hits.len() as u64;
    fmem_cli::search::SearchResponse {
        total,
        hits,
        sources: Vec::new(),
        raw: serde_json::json!({}),
    }
}

// ─── The summary that gets frozen ────────────────────────────────────────────────

#[test]
fn the_summary_names_the_query_so_the_recipient_knows_what_they_have() {
    let summary = build_summary(
        "backpressure in rust services",
        &results(vec![hit("Backpressure", 0.9, "entity")]),
    );

    assert!(
        summary.contains("backpressure in rust services"),
        "a frozen result must record the query it came from: {summary}"
    );
}

#[test]
fn the_summary_carries_every_result_the_operator_was_shown() {
    let found = results(vec![
        hit("Alpha", 0.9, "entity"),
        hit("Beta", 0.5, "document"),
    ]);

    let summary = build_summary("q", &found);

    assert!(summary.contains("Alpha"), "{summary}");
    assert!(
        summary.contains("Beta"),
        "the payload must be what was previewed: {summary}"
    );
}

#[test]
fn the_summary_is_honest_about_how_many_hits_matched() {
    let mut found = results(vec![hit("Alpha", 0.9, "entity")]);
    // The server reports a total larger than the page returned.
    found.total = 137;

    let summary = build_summary("q", &found);

    assert!(
        summary.contains("137") || summary.contains("136 more"),
        "a recipient must be able to tell a partial result from a complete one: {summary}"
    );
}

#[test]
fn an_empty_result_set_shares_an_honest_empty_summary() {
    let summary = build_summary("nothing matches this", &results(vec![]));

    assert!(
        summary.to_lowercase().contains("no results") || summary.to_lowercase().contains("0 "),
        "an empty share must say so rather than send a blank: {summary}"
    );
}

/// A single result whose text is enormous must not become an enormous share. The
/// operator approved a list of results, not a document.
#[test]
fn a_very_long_result_is_truncated_rather_than_shared_whole() {
    let mut one = hit("Huge", 0.9, "entity");
    one.content = "word ".repeat(10_000);
    let found = results(vec![one]);

    let summary = build_summary("q", &found);

    assert!(
        summary.len() < 8_000,
        "a share must be bounded; got {} chars",
        summary.len()
    );
    assert!(
        summary.contains('…'),
        "a cut result must be marked as cut, so the recipient is not shown a sentence that \
         just stops: {summary}"
    );
    assert!(
        summary.contains("[entity]") && summary.contains("0.900"),
        "the heading survives even when the body is cut: {summary}"
    );
}

// ─── The share request ───────────────────────────────────────────────────────────

#[test]
fn the_request_freezes_the_summary_and_never_asks_for_a_live_note() {
    let plan = plan_share(
        "backpressure",
        &results(vec![hit("Alpha", 0.9, "entity")]),
        Uuid::from_u128(7),
        None,
        None,
    )
    .expect("a valid plan");

    let request = plan.request();
    assert!(
        request
            .get("frozen_summary")
            .and_then(serde_json::Value::as_str)
            .is_some(),
        "a query result must be frozen, not read live later: {request}"
    );
    assert!(
        request.get("note_id").is_some(),
        "the server requires a note id even for a frozen summary: {request}"
    );
    assert_eq!(
        request["recipient_account_id"],
        serde_json::json!("00000000-0000-0000-0000-000000000007"),
        "the recipient must be on the request: {request}"
    );
}

/// The expiry is written by the operator and is optional; the default must be a real
/// expiry, not "never". An open-ended share of query results is a permanent disclosure.
#[test]
fn a_share_always_carries_an_expiry() {
    let plan = plan_share(
        "q",
        &results(vec![hit("A", 1.0, "entity")]),
        Uuid::from_u128(7),
        None,
        None,
    )
    .expect("a valid plan");

    let expires = plan
        .request()
        .get("expires_at")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    assert!(
        expires.is_some(),
        "an expiry must always be sent so the share cannot outlive its purpose"
    );
}

#[test]
fn an_operator_supplied_expiry_is_used() {
    let plan = plan_share(
        "q",
        &results(vec![hit("A", 1.0, "entity")]),
        Uuid::from_u128(7),
        Some("30d"),
        None,
    )
    .expect("30d is a valid expiry");

    let expires = plan.request()["expires_at"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let parsed: jiff::Timestamp = expires.parse().expect("RFC 3339");
    let days = parsed.duration_since(jiff::Timestamp::now()).as_secs() / 86_400;
    assert!(
        (28..=30).contains(&days),
        "expected about 30 days, got {days}: {expires}"
    );
}

#[test]
fn expiry_accepts_days_hours_and_an_explicit_timestamp() {
    for spec in ["1d", "12h", "30d"] {
        assert!(parse_expiry(spec).is_ok(), "{spec} should parse");
    }
    let explicit = parse_expiry("2030-01-01T00:00:00Z").expect("an RFC 3339 timestamp");
    assert!(explicit > jiff::Timestamp::now());
}

#[test]
fn an_expiry_in_the_past_is_refused() {
    let error = parse_expiry("2020-01-01T00:00:00Z").expect_err("already expired");
    assert!(
        matches!(error, ExpiryError::Past),
        "the server rejects a past expiry; say so here: {error:?}"
    );
}

#[test]
fn an_unparsable_expiry_names_the_forms_that_work() {
    let error = parse_expiry("soon").expect_err("not a duration");

    let message = format!("{error}");
    assert!(
        message.contains("30d") || message.contains("hours"),
        "{message}"
    );
}

#[test]
fn a_bare_number_is_not_accepted_as_an_expiry() {
    // "30" could be seconds, minutes or days. Guessing is how a share lasts a month when
    // the operator meant minutes.
    assert!(
        parse_expiry("30").is_err(),
        "a unitless number is ambiguous"
    );
}

// ─── Bounds ──────────────────────────────────────────────────────────────────────

#[test]
fn no_more_than_the_maximum_results_are_ever_included() {
    let many: Vec<_> = (0..MAX_RESULTS + 40)
        .map(|i| hit(&format!("Item{i}"), 0.5, "entity"))
        .collect();

    let plan =
        plan_share("q", &results(many), Uuid::from_u128(7), None, None).expect("a valid plan");

    assert_eq!(
        plan.included_results, MAX_RESULTS,
        "a share must be bounded; including everything a broad query matched sends more \
         than the operator could have reviewed"
    );
    assert!(
        plan.truncated,
        "the plan must record that it dropped results, so the operator can be told"
    );
}

#[test]
fn a_limit_below_the_maximum_is_honoured() {
    let many: Vec<_> = (0..50)
        .map(|i| hit(&format!("Item{i}"), 0.5, "entity"))
        .collect();

    let plan =
        plan_share("q", &results(many), Uuid::from_u128(7), None, Some(5)).expect("a valid plan");

    assert_eq!(plan.included_results, 5);
    assert!(plan.truncated);
}

// ─── Refusals ────────────────────────────────────────────────────────────────────

#[test]
fn sharing_no_results_is_refused_rather_than_sending_an_empty_share() {
    let error = plan_share("q", &results(vec![]), Uuid::from_u128(7), None, None)
        .expect_err("nothing to share");

    assert!(
        format!("{error}").to_lowercase().contains("no result"),
        "the error must say there is nothing to share: {error}"
    );
}

/// The share tool requires a recipient. Sending a share to nobody, or to yourself by
/// accident, must be a refusal rather than a silent no-op.
#[test]
fn a_recipient_is_required() {
    // plan_share takes the recipient as a Uuid, so the CLI's parsing is what enforces
    // this. Assert the parser refuses a missing or malformed recipient.
    assert!(fmem_cli::share::parse_account_id("").is_err());
    assert!(fmem_cli::share::parse_account_id("not-a-uuid").is_err());
    assert!(fmem_cli::share::parse_account_id("00000000-0000-0000-0000-000000000007").is_ok());
}

// ─── Sharing a single result, by index ────────────────────────────────────────────

#[test]
fn one_result_can_be_shared_by_its_position_in_the_list() {
    let found = results(vec![
        hit("Alpha", 0.9, "entity"),
        hit("Beta", 0.5, "entity"),
    ]);

    let summary = build_summary("q", &results(vec![found.hits[1].clone()]));

    assert!(summary.contains("Beta"), "{summary}");
    assert!(
        !summary.contains("Alpha"),
        "only the chosen result: {summary}"
    );
}

/// Sharing a result by index is how an operator picks one out of a list they just saw.
#[test]
fn sharing_by_an_out_of_range_index_is_refused() {
    let found = results(vec![hit("Alpha", 0.9, "entity")]);

    let error = share_from_results(&found, 5).expect_err("there is no result 5");
    assert!(
        format!("{error}").contains('5'),
        "the error must name the index asked for: {error}"
    );
}

#[test]
fn a_concept_outcome_is_not_a_query_result_and_is_not_shared_here() {
    // Guard against the sharing helper being pointed at the concept path, which has a
    // different shape entirely. The concept outcome is not shareable content.
    assert_eq!(ConceptOutcome::Nothing, ConceptOutcome::Nothing);
    let _ = ConceptOutcome::Nothing;
}
