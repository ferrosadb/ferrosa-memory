//! Turning `fmem search` leg flags into a fusion selection.
//!
//! ## What these tests are for
//!
//! The point of the flags is to isolate a retrieval leg so its fanout can be
//! watched. That only works if selecting `--bm25` really does zero everything else:
//! a stale ANN weight left on means the experiment shows a blend and the operator
//! draws a conclusion about BM25 from a number BM25 did not produce.
//!
//! So the tests are mostly about *exclusion*. Each leg flag must produce exactly the
//! weights for that leg and zero for every other.
//!
//! Correctness: Correct when a leg selection names exactly that leg's weights, no
//! leg selection leaves the server's own default alone, and a knob the server would
//! reject fails here instead of on the wire.

use fmem_cli::search::{FusionSelection, LEGS, build_fusion_selection, parse_weight_override};

/// Every key the server's `FusionConfig::set_weight` actually accepts, checked against
/// the match arms in `hybrid_search.rs`. Kept here as an independent list so the guard
/// below fails when the CLI offers a knob the server would reject.
///
/// `scene_weight`, `profile_weight` and `foresight_weight` are fields on the struct but
/// have NO match arm, so naming one is rejected with `unknown fusion weight key` -- found
/// by running the command against the live server, not by reading the struct.
const SERVER_WEIGHT_KEYS: &[&str] = &[
    "ann_weight",
    "context_ann_weight",
    "context_bm25_weight",
    "datalog_frontier_weight",
    "document_ann_weight",
    "document_bm25_weight",
    "document_phonetic_weight",
    "entity_content_fts_weight",
    "fold_weight",
    "pagerank_weight",
    "phonetic_weight",
    "reputation_weight",
    "warmth_weight",
    "workspace_weight",
];

fn weights_of(selection: &FusionSelection) -> Vec<(String, f64)> {
    let mut sorted = selection.weights.clone();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    sorted
}

fn non_zero(selection: &FusionSelection) -> Vec<String> {
    let mut keys: Vec<String> = selection
        .weights
        .iter()
        .filter(|(_, weight)| *weight != 0.0)
        .map(|(key, _)| key.clone())
        .collect();
    keys.sort();
    keys
}

// ─── The guard that keeps the CLI honest about what the server accepts ─────────

#[test]
fn every_leg_names_weight_keys_the_server_actually_has() {
    for leg in LEGS {
        for key in leg.weight_keys {
            assert!(
                SERVER_WEIGHT_KEYS.contains(key),
                "leg --{} names `{key}`, which the server's FusionConfig has no field \
                 for, so selecting it would be rejected on the wire",
                leg.flag
            );
        }
    }
}

#[test]
fn no_two_legs_claim_the_same_flag() {
    let mut flags: Vec<&str> = LEGS.iter().map(|leg| leg.flag).collect();
    let before = flags.len();
    flags.sort();
    flags.dedup();
    assert_eq!(before, flags.len(), "two legs share a flag name");
}

#[test]
fn every_leg_is_documented() {
    for leg in LEGS {
        assert!(
            !leg.summary.trim().is_empty(),
            "--{} has no help text, so nobody can discover it",
            leg.flag
        );
    }
}

// ─── Selecting nothing must leave the server's default alone ───────────────────

#[test]
fn no_legs_sends_no_weights_at_all() {
    let selection = build_fusion_selection(&[], &[], None).expect("empty selection is valid");

    assert!(
        weights_of(&selection).is_empty(),
        "sending weights when the operator asked for none replaces the server's tuned \
         default with our guess: {selection:?}"
    );
    assert_eq!(selection.profile, None);
}

/// The field being empty is not the point; what goes on the wire is. An empty
/// selection must serialise to *nothing*, not to an empty object, because the server
/// treats a present `fusion_weights` as "use these" and would replace its configured
/// defaults with a set of no weights at all.
#[test]
fn an_empty_selection_serialises_to_no_fusion_weights_field() {
    let selection = build_fusion_selection(&[], &[], None).expect("empty selection is valid");

    assert_eq!(
        selection.weights_json(),
        None,
        "an empty selection must send no fusion_weights field"
    );
}

#[test]
fn a_selection_serialises_its_legs_and_not_the_others() {
    let selection =
        build_fusion_selection(&["dl", "fts"], &[], None).expect("a frontier with a seed");

    let json = selection
        .weights_json()
        .expect("a selection must send weights");
    assert_eq!(
        json.get("datalog_frontier_weight"),
        Some(&serde_json::json!(1.0)),
        "the selected leg goes on the wire: {json}"
    );
    assert_eq!(
        json.get("document_bm25_weight"),
        Some(&serde_json::json!(0.0)),
        "an unselected leg must be sent EXPLICITLY OFF. Omitting it leaves the \
         server's default in place, and the server default is a leg the operator did \
         not ask for -- which is how `--fts` came back with ANN and phonetic \
         candidates in its fanout: {json}"
    );
    assert_eq!(
        json.get("entity_content_fts_weight"),
        Some(&serde_json::json!(1.0)),
        "the seed leg the frontier needs must be on: {json}"
    );
}

/// The invariant the whole command rests on: after selecting a leg, every weight key
/// is either one the operator asked for or explicitly zero. Nothing is left to the
/// server's default, because a default is an unmeasured leg.
#[test]
fn selecting_a_leg_turns_every_other_key_explicitly_off() {
    let selection = build_fusion_selection(&["fts"], &[], None).expect("fts is a known leg");

    for key in SERVER_WEIGHT_KEYS {
        let weight = selection
            .weights
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, weight)| *weight);
        if *key == "entity_content_fts_weight" {
            assert_eq!(weight, Some(1.0), "{key} is the selected leg");
        } else {
            assert_eq!(
                weight,
                Some(0.0),
                "{key} must be explicitly off; leaving it unset lets the server default \
                 it on and the fanout then describes a blend"
            );
        }
    }
}

// ─── Each leg, alone, must exclude every other ─────────────────────────────────

#[test]
fn bm25_alone_turns_off_every_other_leg() {
    let selection = build_fusion_selection(&["bm25"], &[], None).expect("bm25 is a known leg");

    let on = non_zero(&selection);
    assert!(
        on.iter()
            .all(|key| key.contains("bm25") || key.starts_with("entity_content_fts")),
        "only the lexical legs may be on when --bm25 is the only flag; got {on:?}"
    );
    assert!(
        on.contains(&"document_bm25_weight".to_string()),
        "the document lexical leg must be on: {on:?}"
    );
}

#[test]
fn fts_alone_turns_on_only_the_fulltext_leg() {
    let selection = build_fusion_selection(&["fts"], &[], None).expect("fts is a known leg");

    assert_eq!(
        non_zero(&selection),
        vec!["entity_content_fts_weight".to_string()],
        "--fts is the entity full-text leg and nothing else"
    );
}

#[test]
fn vec_alone_turns_on_the_vector_legs_and_off_the_lexical_ones() {
    let selection = build_fusion_selection(&["vec"], &[], None).expect("vec is a known leg");

    assert_eq!(
        non_zero(&selection),
        vec![
            "ann_weight".to_string(),
            "context_ann_weight".to_string(),
            "document_ann_weight".to_string(),
        ],
        "the vector leg is the three ANN sources; any bm25 left on makes the \
         measurement describe a blend"
    );
}

/// The frontier cannot run alone (see `dl_alone_is_refused_because_the_frontier_needs_seeds`),
/// so the observable case is the frontier beside a seed leg.
#[test]
fn dl_beside_a_seed_turns_on_the_frontier_and_that_leg() {
    let selection = build_fusion_selection(&["dl", "fts"], &[], None)
        .expect("a frontier with a seed is a real query");

    assert_eq!(
        non_zero(&selection),
        vec![
            "datalog_frontier_weight".to_string(),
            "entity_content_fts_weight".to_string(),
        ],
        "the frontier and its seed, and nothing else"
    );
}

#[test]
fn two_legs_combine_without_leaking_a_third() {
    let selection = build_fusion_selection(&["bm25", "vec"], &[], None).expect("known legs");

    let on = non_zero(&selection);
    let expected = [
        "ann_weight",
        "context_ann_weight",
        "document_ann_weight",
        "document_bm25_weight",
    ];
    for key in expected {
        assert!(on.contains(&key.to_string()), "{key} must be on: {on:?}");
    }
    assert_eq!(
        on.len(),
        5,
        "exactly the two legs' weights, nothing else: {on:?}"
    );
}

/// A selected leg is on at a uniform weight, so two legs compared in one query are
/// comparable. A per-leg default (bm25 heavier than vec) would make the comparison
/// about the defaults.
#[test]
fn selected_legs_are_on_at_the_same_weight() {
    let selection = build_fusion_selection(&["bm25", "vec"], &[], None).expect("known legs");

    let values: Vec<f64> = selection
        .weights
        .iter()
        .filter(|(_, weight)| *weight != 0.0)
        .map(|(_, weight)| *weight)
        .collect();
    assert!(
        values.windows(2).all(|pair| pair[0] == pair[1]),
        "legs compared in one query must carry equal weight: {values:?}"
    );
}

// ─── Overrides ─────────────────────────────────────────────────────────────────

#[test]
fn an_override_sets_the_weight_of_a_selected_leg() {
    let selection =
        build_fusion_selection(&["bm25"], &[("document_bm25_weight".into(), 4.0)], None)
            .expect("valid override");

    let bm25 = selection
        .weights
        .iter()
        .find(|(key, _)| key == "document_bm25_weight")
        .map(|(_, weight)| *weight);
    assert_eq!(
        bm25,
        Some(4.0),
        "the override must win over the leg default"
    );
}

#[test]
fn an_override_can_name_a_leg_no_flag_selected() {
    let selection = build_fusion_selection(&[], &[("document_phonetic_weight".into(), 2.0)], None)
        .expect("an override alone is a selection");

    assert_eq!(
        non_zero(&selection),
        vec!["document_phonetic_weight".to_string()],
        "an override is itself a request for that leg, with the others off"
    );
}

#[test]
fn an_overridden_unselected_leg_stays_off() {
    let selection = build_fusion_selection(&["vec"], &[("document_bm25_weight".into(), 0.0)], None)
        .expect("zeroing a leg is how the operator excludes it explicitly");

    assert_eq!(
        non_zero(&selection),
        vec![
            "ann_weight".to_string(),
            "context_ann_weight".to_string(),
            "document_ann_weight".to_string(),
        ],
        "an explicit zero must not turn a leg on"
    );
}

/// The server rejects an unknown key with a 400. Catching it here means the operator
/// gets the typo and the list of real names instead of a protocol error.
#[test]
fn an_unknown_weight_key_is_refused_before_the_round_trip() {
    let error = build_fusion_selection(&[], &[("document_bm52_weight".into(), 1.0)], None)
        .expect_err("a typo'd key must not be sent");

    let message = format!("{error}");
    assert!(
        message.contains("document_bm52_weight"),
        "the error must name the key that was wrong: {message}"
    );
    assert!(
        SERVER_WEIGHT_KEYS.iter().any(|key| message.contains(key)),
        "the error should list what the operator could have meant: {message}"
    );
}

#[test]
fn an_unknown_leg_is_refused_and_the_known_ones_are_named() {
    let error = build_fusion_selection(&["b25m"], &[], None).expect_err("a typo'd leg is refused");

    let message = format!("{error}");
    assert!(message.contains("b25m"), "{message}");
    assert!(
        message.contains("bm25"),
        "the error should name the real legs: {message}"
    );
}

#[test]
fn a_weight_outside_the_servers_range_is_refused_here() {
    let error = build_fusion_selection(&[], &[("ann_weight".into(), 11.0)], None)
        .expect_err("the server accepts 0..=10");
    assert!(
        format!("{error}").contains("10"),
        "the error must say the bound: {error}"
    );
}

#[test]
fn parse_weight_override_reads_key_equals_value() {
    let (key, value) = parse_weight_override("datalog_frontier_weight=3.5").expect("valid");

    assert_eq!(key, "datalog_frontier_weight");
    assert_eq!(value, 3.5);
}

#[test]
fn parse_weight_override_refuses_a_missing_value() {
    assert!(
        parse_weight_override("datalog_frontier_weight").is_err(),
        "a flag with no value must not silently become a default"
    );
    assert!(
        parse_weight_override("=2.0").is_err(),
        "an empty key is not a key"
    );
    assert!(
        parse_weight_override("ann_weight=heavy").is_err(),
        "a non-number is an error"
    );
}

// ─── Profiles ──────────────────────────────────────────────────────────────────

#[test]
fn a_profile_passes_through_without_weights() {
    let selection =
        build_fusion_selection(&[], &[], Some("bm25-only")).expect("a named profile is valid");

    assert_eq!(selection.profile.as_deref(), Some("bm25-only"));
    assert!(
        weights_of(&selection).is_empty(),
        "a profile and explicit weights are two answers to one question; the profile \
         alone must be sent so the server's definition of the profile is used"
    );
}

#[test]
fn a_profile_together_with_a_leg_is_refused_as_ambiguous() {
    let error = build_fusion_selection(&["bm25"], &[], Some("bm25-only"))
        .expect_err("profile plus legs is ambiguous");

    assert!(
        format!("{error}").contains("bm25-only"),
        "the error must name the profile: {error}"
    );
}

// --- The datalog frontier is derived, not a source ---------------------------

/// Measured against the live server: `datalog_frontier_candidates` takes the other
/// legs' entity results as its seeds and returns nothing without them
/// (`hybrid_search.rs:1103-1111`). It graph-expands FROM results; it does not produce
/// them. So `--dl` alone is not a search, and running it silently returns zero, which
/// reads exactly like "the frontier found nothing" rather than "the frontier was never
/// given anything to expand".
#[test]
fn dl_alone_is_refused_because_the_frontier_needs_seeds() {
    let error = build_fusion_selection(&["dl"], &[], None)
        .expect_err("the frontier cannot run without a leg to seed it");

    let message = format!("{error}");
    assert!(
        message.contains("seed") || message.contains("another leg"),
        "the error must explain that the frontier expands from other legs: {message}"
    );
    assert!(
        message.contains("--fts") || message.contains("--vec") || message.contains("--bm25"),
        "and suggest a leg that can seed it: {message}"
    );
}

#[test]
fn dl_alongside_a_seed_leg_is_accepted() {
    let selection = build_fusion_selection(&["dl", "fts"], &[], None)
        .expect("a frontier with a seed leg is a real query");

    let on = non_zero(&selection);
    assert!(
        on.contains(&"datalog_frontier_weight".to_string()),
        "{on:?}"
    );
    assert!(
        on.contains(&"entity_content_fts_weight".to_string()),
        "{on:?}"
    );
}

/// A `--weight datalog_frontier_weight=N` with nothing to seed it is the same mistake
/// spelled differently.
#[test]
fn a_frontier_weight_without_a_seed_leg_is_refused() {
    let error = build_fusion_selection(&[], &[("datalog_frontier_weight".into(), 2.0)], None)
        .expect_err("a frontier weight alone asks for a leg that cannot run");

    assert!(
        format!("{error}").contains("seed") || format!("{error}").contains("another leg"),
        "{error}"
    );
}

/// The help has to say what the leg is, or an operator reasonably reads `--dl` as a
/// retrieval source and draws a wrong conclusion from its empty output.
#[test]
fn the_dl_leg_documents_that_it_expands_from_other_legs() {
    let dl = LEGS
        .iter()
        .find(|leg| leg.flag == "dl")
        .expect("the dl leg exists");

    let summary = dl.summary.to_lowercase();
    assert!(
        summary.contains("expand") || summary.contains("from") || summary.contains("seed"),
        "the help must not present the frontier as an independent source: {:?}",
        dl.summary
    );
}

/// The module's `summary` and the CLI's clap doc are two places the same help text is
/// written. They drifted once -- the fix landed in the module while `--help` still said
/// "the datalog frontier only" -- so the binary's own help is checked, not just the
/// constant. Run through the compiled CLI so it cannot pass on the source alone.
#[test]
fn the_clap_help_does_not_call_the_frontier_a_source() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_fmem"))
        .args(["search", "--help"])
        .output()
        .expect("run fmem search --help");
    let help = String::from_utf8_lossy(&output.stdout).to_string();

    let dl_doc = help
        .lines()
        .skip_while(|line| !line.trim_start().starts_with("--dl"))
        .take(5)
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    assert!(
        dl_doc.contains("expand") || dl_doc.contains("seed") || dl_doc.contains("another leg"),
        "the compiled --help must not describe the frontier as a retrieval source: {dl_doc}"
    );
}
