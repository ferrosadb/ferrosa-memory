//! Ontology synonyms: a term must be findable by the other names people use.
//!
//! ## Why this exists
//!
//! The extractor types a candidate `organization`. The ontology calls the same
//! concept `ferrosa:Organization`. An operator calls it "org", or writes "company".
//! Every one of those is a different string for one term, and matching on the
//! string means an alias that is not declared is an alias that does not work.
//!
//! The term id is the authority. Synonyms are declared **on the term**, so there
//! is exactly one place a name resolves and no second vocabulary to keep in sync.
//!
//! ## Why SKOS and not an invented field
//!
//! `skos:altLabel` is the standard for "other names for this concept", and
//! `skos:` is already in the package's `@context`. Inventing a Ferrosa-only field
//! would mean the ontology is no longer portable to a standard processor, and the
//! alternative names would be invisible to every tool that is not ours.

use ferrosa_memory_core::ner_proposal::{ProposalOutcome, ProposedEntity, propose_entities};
use ferrosa_memory_core::rule_palette::VocabularyTerm;

fn term(id: &str, kind: &str, label: &str, alt_labels: &[&str]) -> VocabularyTerm {
    VocabularyTerm {
        id: id.to_owned(),
        label: label.to_owned(),
        namespace: id.split_once(':').map(|(p, _)| p).unwrap_or(id).to_owned(),
        kind: kind.to_owned(),
        definition: String::new(),
        source: "test".to_owned(),
        version: "1.0.0".to_owned(),
        alt_labels: alt_labels.iter().map(|s| (*s).to_owned()).collect(),
    }
}

fn proposals(outcome: ProposalOutcome) -> Vec<ProposedEntity> {
    match outcome {
        ProposalOutcome::Proposed { proposals } => proposals,
        ProposalOutcome::Nothing => Vec::new(),
    }
}

/// The extractor's word must resolve through a declared synonym.
#[test]
fn a_candidate_resolves_through_a_declared_synonym() {
    // The extractor emits "organization"; the term is ferrosa:Organization and
    // declares the synonym rather than relying on the id happening to look similar.
    let vocabulary = vec![term(
        "ferrosa:Organization",
        "class",
        "Organization",
        &["org", "company", "organisation"],
    )];
    let chunk = "Ferrosa Labs was founded.";

    let found = proposals(propose_entities(chunk, &vocabulary));

    let proposed = found
        .iter()
        .find(|p| p.name == "Ferrosa Labs")
        .unwrap_or_else(|| panic!("the synonym must resolve; got {found:?}"));
    assert_eq!(
        proposed.term_id, "ferrosa:Organization",
        "a synonym match must still record the canonical term id"
    );
}

/// A synonym matching is case-insensitive, because prose is not.
#[test]
fn a_synonym_matches_regardless_of_case() {
    let vocabulary = vec![term(
        "ferrosa:Organization",
        "class",
        "Organization",
        &["ORG"],
    )];
    let found = proposals(propose_entities("Ferrosa Labs was founded.", &vocabulary));

    assert!(
        found.iter().any(|p| p.term_id == "ferrosa:Organization"),
        "an uppercase synonym must resolve: {found:?}"
    );
}

/// The label is still a match. Synonyms add names; they do not replace the ones
/// that already worked.
#[test]
fn the_label_still_resolves_when_synonyms_exist() {
    let vocabulary = vec![term(
        "ferrosa:Organization",
        "class",
        "organization",
        &["org"],
    )];
    let found = proposals(propose_entities("Ferrosa Labs was founded.", &vocabulary));

    assert!(found.iter().any(|p| p.term_id == "ferrosa:Organization"));
}

/// A synonym for a different term must not capture the candidate.
#[test]
fn a_synonym_belongs_to_its_own_term_only() {
    let vocabulary = vec![
        term("ferrosa:Tool", "class", "Tool", &["instrument"]),
        term("ferrosa:Organization", "class", "Organization", &["org"]),
    ];
    let found = proposals(propose_entities("Ferrosa Labs was founded.", &vocabulary));

    let proposed = found.iter().find(|p| p.name == "Ferrosa Labs").unwrap();
    assert_eq!(
        proposed.term_id, "ferrosa:Organization",
        "the organization synonym must not resolve to the tool term"
    );
}

/// The boundary of resolution, stated exactly: a name resolves when it is the
/// term's id, its label, or a declared synonym — and not otherwise.
///
/// This is the case that matters. A synonym exists precisely because the name is
/// NOT any of the other two, so a term whose id and label both differ from the
/// extractor's word needs an explicit `skos:altLabel` to claim those candidates.
/// Guessing the relationship would let two unrelated concepts with similar names
/// silently merge, which is worse than losing a candidate.
#[test]
fn a_name_that_is_neither_id_label_nor_declared_synonym_resolves_to_nothing() {
    // The extractor says "organization"; this term is `fo:Org` labelled "Org",
    // with no synonym. Nothing about it claims the word "organization".
    let vocabulary = vec![term("fo:Org", "class", "Org", &[])];

    let found = proposals(propose_entities("Ferrosa Labs was founded.", &vocabulary));

    assert!(
        !found.iter().any(|p| p.name.contains("Labs")),
        "a name that is not the id, the label, or a declared synonym must resolve to \
         nothing rather than be guessed at: {found:?}"
    );
}

/// And the same term DOES claim it once the synonym is declared, so the guard
/// above is about declaration and not about the code being unable to match.
#[test]
fn declaring_the_synonym_is_what_lets_the_term_claim_the_candidate() {
    let vocabulary = vec![term("fo:Org", "class", "Org", &["organization"])];

    let found = proposals(propose_entities("Ferrosa Labs was founded.", &vocabulary));

    assert!(
        found.iter().any(|p| p.term_id == "fo:Org"),
        "the declared synonym must resolve to the term: {found:?}"
    );
}
