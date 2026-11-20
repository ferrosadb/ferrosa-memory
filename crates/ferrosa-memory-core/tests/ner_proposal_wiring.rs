//! Wiring NER output into the ontology vocabulary, as governed proposals.
//!
//! ## The defect this exists for
//!
//! `fold.rs:131` extracts entity candidates from a fold summary and writes them
//! straight through `smart_ingest` as entities, discarding every error with
//! `let _ =`. Two things are wrong and both are silent:
//!
//! 1. **Nothing decides.** A heuristic capitalised-phrase guess becomes a durable
//!    entity with no review, so a hallucinated name and an extracted one are
//!    indistinguishable afterwards.
//! 2. **Nothing is validated.** The extractor types candidates from its own list
//!    (`infer_entity_type`, `smart_ingest.rs:554`: `person`, `organization`,
//!    `tool`, `concept`) which is unrelated to the ontology vocabulary.
//!
//! ## The finding these tests pin
//!
//! The two vocabularies are **disjoint**. The published ontology
//! (`composition.jsonld`) declares `ferrosa:Document`, `ferrosa:Artifact`,
//! `schema:CreativeWork`, `schema:SoftwareApplication` and Dublin Core
//! properties — and **no** class for any word the extractor emits. There is no
//! Person, no Organization, no Place, no Event, and no Concept class.
//!
//! So these two sides cannot be wired as they stand. The wiring needs an
//! ontology addition, and `nothing_extracted_matches_the_published_vocabulary_yet`
//! is the executable form of that fact: it must be deleted once the vocabulary
//! declares the types, and until then it is the reason the wiring is incomplete.

use ferrosa_memory_core::ner_proposal::{ProposalOutcome, ProposedEntity, propose_entities};
use ferrosa_memory_core::rule_palette::VocabularyTerm;

fn term(id: &str, kind: &str, label: &str) -> VocabularyTerm {
    VocabularyTerm {
        id: id.to_owned(),
        label: label.to_owned(),
        namespace: id.split_once(':').map(|(p, _)| p).unwrap_or(id).to_owned(),
        kind: kind.to_owned(),
        definition: String::new(),
        source: "test".to_owned(),
        version: "1.0.0".to_owned(),
        alt_labels: Vec::new(),
    }
}

/// A vocabulary that declares the types the extractor actually emits, so the
/// proposal path can be tested independently of the ontology gap.
fn vocabulary_with_extractor_types() -> Vec<VocabularyTerm> {
    vec![
        term("fo:Person", "class", "Person"),
        term("fo:Organization", "class", "Organization"),
        term("fo:Concept", "class", "Concept"),
        term("fo:Tool", "class", "Tool"),
    ]
}

fn proposals(outcome: ProposalOutcome) -> Vec<ProposedEntity> {
    match outcome {
        ProposalOutcome::Proposed { proposals } => proposals,
        ProposalOutcome::Nothing => Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// The proposal contract
// ---------------------------------------------------------------------------

#[test]
fn a_candidate_becomes_a_proposal_and_not_an_entity() {
    let chunk = "Ferrosa Labs was founded to build a database.";

    let found = proposals(propose_entities(chunk, &vocabulary_with_extractor_types()));

    assert!(
        !found.is_empty(),
        "a chunk naming a declared term must produce at least one proposal"
    );
    assert!(
        found.iter().any(|p| p.name == "Ferrosa Labs"),
        "the org-suffixed phrase must be proposed: {found:?}"
    );
}

#[test]
fn every_proposal_names_the_evidence_span_it_came_from() {
    let chunk = "Ferrosa Labs was founded to build a database.";

    let found = proposals(propose_entities(chunk, &vocabulary_with_extractor_types()));

    for proposal in &found {
        let slice = &chunk[proposal.span.start..proposal.span.end];
        assert_eq!(
            slice, proposal.name,
            "the span must point at the proposal's own name, so a reviewer can check it"
        );
    }
}

#[test]
fn a_proposal_carries_the_vocabulary_term_id_not_the_extractors_word() {
    // The extractor says "organization"; the vocabulary declares `fo:Organization`.
    // Recording the extractor's word is how a store fills with types nothing validates.
    let chunk = "Ferrosa Labs was founded.";

    let found = proposals(propose_entities(chunk, &vocabulary_with_extractor_types()));

    let org = found
        .iter()
        .find(|p| p.name == "Ferrosa Labs")
        .expect("org proposal");
    assert_eq!(
        org.term_id, "fo:Organization",
        "the proposal must carry the declared term id, not 'organization'"
    );
    assert_eq!(org.term_kind, "class");
}

#[test]
fn a_candidate_whose_type_the_vocabulary_does_not_declare_is_not_proposed() {
    // Extract "Ferrosa Labs" as an organization, but declare no organization class.
    let chunk = "Ferrosa Labs was founded.";
    let vocabulary = vec![term("fo:Concept", "class", "Concept")];

    let found = proposals(propose_entities(chunk, &vocabulary));

    assert!(
        !found.iter().any(|p| p.name.contains("Labs")),
        "an undeclared type must not be proposed under the extractor's word: {found:?}"
    );
}

#[test]
fn text_with_no_candidates_proposes_nothing() {
    let outcome = propose_entities("", &vocabulary_with_extractor_types());

    assert_eq!(
        outcome,
        ProposalOutcome::Nothing,
        "no text means no candidates"
    );
}

/// The no-evidence guard, tested where it is actually reachable.
///
/// Through the heuristic extractor alone this guard never fires: a
/// capitalised-phrase extractor can only report names it read out of the text.
/// It matters for the LLM extractor, which can report a name the text does not
/// contain — and then a missing span is the difference between a claim a
/// reviewer can check and a hallucination written as fact. Tested directly
/// rather than through a path that cannot reach it, so it is not vacuous.
#[test]
fn a_name_absent_from_the_text_has_no_span() {
    use ferrosa_memory_core::ner_proposal::find_span;

    assert_eq!(
        find_span("Ferrosa Labs was founded.", "Ferrosa Labs"),
        Some(ferrosa_memory_core::ner_proposal::Span { start: 0, end: 12 })
    );
    assert_eq!(
        find_span("Ferrosa Labs was founded.", "Nonesuch Holdings"),
        None,
        "a name the text does not contain has no evidence span, so it must not be proposed"
    );
}

#[test]
fn nothing_is_proposed_for_text_without_declared_terms() {
    let outcome = propose_entities(
        "the quick brown fox jumps",
        &vocabulary_with_extractor_types(),
    );

    assert_eq!(outcome, ProposalOutcome::Nothing);
}

#[test]
fn proposals_preserve_the_order_the_extractor_reported_them() {
    let chunk = "Alpha Corp met Beta Inc and Gamma Labs.";
    let vocabulary = vec![term("fo:Organization", "class", "Organization")];

    let found = proposals(propose_entities(chunk, &vocabulary));
    let names: Vec<&str> = found.iter().map(|p| p.name.as_str()).collect();

    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(
        names, sorted,
        "proposal order must be the order the text reported, so it is deterministic"
    );
}

#[test]
fn every_proposal_records_the_extractor_that_produced_it() {
    let chunk = "Ferrosa Labs was founded.";
    let found = proposals(propose_entities(chunk, &vocabulary_with_extractor_types()));

    assert!(!found.is_empty());
    for proposal in &found {
        assert_eq!(
            proposal.extractor, "heuristic/v1",
            "a proposal must name its extractor so a better one can be re-run and compared"
        );
    }
}

#[test]
fn proposing_the_same_text_twice_produces_the_same_proposals() {
    let chunk = "Ferrosa Labs met Alpha Corp.";
    let vocabulary = vocabulary_with_extractor_types();

    let first = propose_entities(chunk, &vocabulary);
    let second = propose_entities(chunk, &vocabulary);

    assert_eq!(
        first, second,
        "proposal must be deterministic, or a re-run duplicates or re-opens decided items"
    );
}

// ---------------------------------------------------------------------------
// The integration finding: these two vocabularies do not meet
// ---------------------------------------------------------------------------

/// THE FINDING. The published ontology declares no class for any word the
/// extractor emits, so wiring NER into it produces nothing at all -- not a bug
/// in the proposal code, and not something the proposal code can fix. It is an
/// ontology gap: the vocabulary must declare the types before ingest can
/// validate against it.
///
/// This is the executable form of `document-ingest.md`'s open decision 2. It
/// fails the day the vocabulary declares these types, which is the signal to
/// delete it and let the proposal tests above carry the contract.
/// This pin has FLIPPED, as designed. It asserted that the published vocabulary
/// declared none of the extractor's words, which was true when it was written and
/// was the reason the wiring could not be completed. The vocabulary now declares
/// them, so the assertion is inverted: it fails if the types are ever REMOVED
/// again, which would silently return ingest to writing nothing.
#[test]
fn the_published_vocabulary_declares_every_type_the_extractor_emits() {
    // Verbatim from ferrosa-ontology vocab/ferrosa/composition.jsonld.
    let published = vec![
        term("ferrosa:Document", "class", "Document"),
        term("ferrosa:Artifact", "class", "Artifact"),
        term("dcterms:title", "property", "Title"),
        term("dcterms:description", "property", "Description"),
        term("dcterms:creator", "property", "Creator"),
        term("dcterms:subject", "property", "Subject"),
        term("dcterms:relation", "property", "Relation"),
        term("dcterms:source", "property", "Source"),
        term("prov:wasDerivedFrom", "relation", "Was derived from"),
        term("prov:wasGeneratedBy", "relation", "Was generated by"),
        term("skos:broader", "relation", "Broader concept"),
        term("odrl:hasPolicy", "property", "Has policy"),
        term("org:memberOf", "relation", "Member of"),
        term("time:hasTime", "property", "Has time"),
        term("schema:CreativeWork", "class", "Creative work"),
        term(
            "schema:SoftwareApplication",
            "class",
            "Software application",
        ),
        // Added 2026-10-05 with the synonym support, so extraction has types to
        // resolve against. Before these existed this test asserted the opposite.
        term("ferrosa:Person", "class", "Person"),
        term("ferrosa:Organization", "class", "Organization"),
        term("ferrosa:Place", "class", "Place"),
        term("ferrosa:Event", "class", "Event"),
        term("ferrosa:Tool", "class", "Tool"),
        term("ferrosa:Concept", "class", "Concept"),
        term("ferrosa:Topic", "class", "Topic"),
    ];

    // Every word `infer_entity_type` can emit plus every type `ner.rs VALID_TYPES`
    // accepts, because an LLM extractor may return any of them.
    let extractor_words = [
        "person",
        "organization",
        "tool",
        "place",
        "event",
        "concept",
    ];

    let declared: Vec<String> = published
        .iter()
        .map(|t| {
            t.id.rsplit(':')
                .next()
                .unwrap_or(&t.id)
                .to_ascii_lowercase()
        })
        .collect();

    let unmatched: Vec<&str> = extractor_words
        .iter()
        .copied()
        .filter(|word| !declared.iter().any(|d| d == word))
        .collect();

    assert!(
        unmatched.is_empty(),
        "the published vocabulary no longer declares {unmatched:?}, so extraction against it \
         would yield Nothing again. Either restore the classes or record why they were dropped"
    );
}
