//! Creating concepts and linking mentions to them.
//!
//! ## Why concepts are a separate job from entities
//!
//! Extraction proposes a NAME per mention. That is not a concept: the same concept
//! appears in many chunks, in many documents, spelled `memory`, `Memory`, and
//! `memory ` — and a store that makes one node per mention produces a graph where
//! nothing is ever connected to anything, because every "memory" is a different
//! node.
//!
//! So a concept is created ONCE per canonical name, and each mention becomes a LINK
//! to it. The link is the evidence; the concept is the identity. That is what makes
//! "everything about X" answerable.
//!
//! ## The link relation is declared, not invented
//!
//! `ferrosa:mentions` (domain `ferrosa:Artifact`, range `ferrosa:Concept`) was added
//! to the ontology for exactly this. A document mentions a concept; the relation
//! asserts reference and nothing more, so linking never claims more than was
//! observed.

use ferrosa_memory_core::concept::{
    ConceptLink, ConceptOutcome, concepts_from_front_matter, link_concepts,
};
use ferrosa_memory_core::ner_proposal::{
    ProposalOutcome, ProposedEntity, Span, propose_document_chunks,
};
use ferrosa_memory_core::rule_palette::VocabularyTerm;
use uuid::Uuid;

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

fn vocabulary() -> Vec<VocabularyTerm> {
    vec![
        term("ferrosa:Concept", "class", "Concept"),
        term("ferrosa:Organization", "class", "Organization"),
        term("ferrosa:Tool", "class", "Tool"),
    ]
}

/// Build a proposal the way extraction would, without depending on the extractor's
/// capitalisation heuristics for every case.
fn proposal(name: &str, term_id: &str, start: usize, chunk: usize) -> ProposedEntity {
    ProposedEntity {
        name: name.to_owned(),
        term_id: term_id.to_owned(),
        term_kind: "class".to_owned(),
        extractor: "heuristic/v1".to_owned(),
        span: Span {
            start,
            end: start + name.len(),
        },
        chunk_ordinal: Some(chunk),
    }
}

fn links(outcome: ConceptOutcome) -> Vec<ConceptLink> {
    match outcome {
        ConceptOutcome::Linked { links } => links,
        ConceptOutcome::Nothing => Vec::new(),
    }
}

#[test]
fn a_concept_mention_becomes_a_link_to_that_concept() {
    let proposals = vec![proposal("Backpressure", "ferrosa:Concept", 0, 0)];

    let found = links(link_concepts(Uuid::nil(), &proposals));

    assert_eq!(found.len(), 1, "one mention is one link: {found:?}");
    assert_eq!(found[0].relation, "ferrosa:mentions");
    assert_eq!(
        found[0].term_id, "ferrosa:Concept",
        "the link carries the declared term, not the extractor's word"
    );
}

/// THE reason concepts exist as their own identity: the same concept named with
/// different case or trailing whitespace is ONE concept, not three.
#[test]
fn the_same_concept_named_differently_is_one_identity() {
    let proposals = vec![
        proposal("Backpressure", "ferrosa:Concept", 0, 0),
        proposal("backpressure", "ferrosa:Concept", 100, 1),
        proposal("  Backpressure ", "ferrosa:Concept", 200, 2),
    ];

    let found = links(link_concepts(Uuid::nil(), &proposals));

    let mut ids: Vec<_> = found.iter().map(|l| l.concept_id).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(
        ids.len(),
        1,
        "case and whitespace variants are one concept; got {} distinct ids: {found:?}",
        ids.len()
    );
    assert_eq!(
        found.len(),
        3,
        "but each mention is its own link: the link is the evidence, the concept is the identity"
    );
}

/// The identity must be derived, not random, or a re-run creates a second concept
/// node for the same concept and the graph forks.
#[test]
fn a_concept_identity_is_stable_across_runs() {
    let proposals = vec![proposal("Backpressure", "ferrosa:Concept", 0, 0)];

    let first = link_concepts(Uuid::nil(), &proposals);
    let second = link_concepts(Uuid::nil(), &proposals);

    assert_eq!(
        first, second,
        "the same mention must resolve to the same concept identity every time"
    );
}

/// Two different concepts must not collapse into one because they share a prefix.
#[test]
fn distinct_concepts_keep_distinct_identities() {
    let proposals = vec![
        proposal("Backpressure", "ferrosa:Concept", 0, 0),
        proposal("Backpropagation", "ferrosa:Concept", 100, 1),
    ];

    let found = links(link_concepts(Uuid::nil(), &proposals));

    assert_ne!(
        found[0].concept_id, found[1].concept_id,
        "different concepts must not share an identity"
    );
}

/// A mention of an Organization is not a concept. Linking it as one would put a
/// company in the concept space and make "everything about X" wrong.
#[test]
fn a_non_concept_proposal_does_not_become_a_concept_link() {
    let proposals = vec![
        proposal("Ferrosa Labs", "ferrosa:Organization", 0, 0),
        proposal("Backpressure", "ferrosa:Concept", 100, 1),
    ];

    let found = links(link_concepts(Uuid::nil(), &proposals));

    assert_eq!(found.len(), 1, "only the concept is linked: {found:?}");
    assert_eq!(found[0].concept_name, "Backpressure");
}

// ─── Concept creation from what a document declares ───────────────────────────
//
// Capitalisation is not evidence. A corpus states its concepts in front matter
// (`tags: [rust, memory, allocator]`) and those are all lowercase, so a concept pass
// that keys off capitalisation cannot see the concepts the author declared. These
// tests take the declaration as the source.

const DECLARING_DOC: &str = "---\ntitle: \"Rust and Memory Allocators\"\ntags: [rust, memory, allocator, jemalloc]\n---\n\n# Body\n\nText.\n";

#[test]
fn a_declared_concept_is_created_without_being_capitalised() {
    let found = links(concepts_from_front_matter(Uuid::nil(), DECLARING_DOC));

    let names: Vec<&str> = found.iter().map(|l| l.concept_name.as_str()).collect();
    assert!(
        names.contains(&"rust") && names.contains(&"jemalloc"),
        "lowercase declared concepts must be created; got {names:?}"
    );
}

/// The point of taking concepts from the declaration: a capitalised word in the
/// body is not thereby a concept, and a lowercase declared tag is.
#[test]
fn capitalisation_in_the_body_does_not_create_a_concept() {
    let doc = format!("{DECLARING_DOC}\nBackpressure matters, and Ferrosa Labs too.\n");

    let found = links(concepts_from_front_matter(Uuid::nil(), &doc));

    let names: Vec<&str> = found.iter().map(|l| l.concept_name.as_str()).collect();
    assert!(
        !names
            .iter()
            .any(|n| n.contains("Backpressure") || n.contains("Ferrosa")),
        "a capitalised body word is not a declared concept; got {names:?}"
    );
}

#[test]
fn quoted_and_bracketed_tag_forms_both_parse() {
    let doc = "---\ntags: \"solo\"\ncategory: rust\n---\nbody\n";

    let found = links(concepts_from_front_matter(Uuid::nil(), doc));

    let names: Vec<&str> = found.iter().map(|l| l.concept_name.as_str()).collect();
    assert!(
        names.contains(&"solo"),
        "a quoted scalar must parse: {names:?}"
    );
}

/// The key reuses the crate's existing tag rule, so there is one normalization
/// dialect rather than a second one invented here.
#[test]
fn the_concept_key_uses_the_crates_tag_normalization() {
    let doc = "---\ntags: [  Rust  , memory ]\n---\nbody\n";

    let found = links(concepts_from_front_matter(Uuid::nil(), doc));

    let rust = found.iter().find(|l| l.concept_key == "rust");
    assert!(
        rust.is_some(),
        "the key is the trimmed, lowercased tag; got {:?}",
        found
            .iter()
            .map(|l| (&l.concept_name, &l.concept_key))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        rust.unwrap().concept_name,
        "Rust",
        "display keeps the author's spelling even though the key is normalized"
    );
}

#[test]
fn a_document_with_no_front_matter_creates_no_concepts() {
    assert_eq!(
        concepts_from_front_matter(Uuid::nil(), "# Just a body\n\nNo declaration here.\n"),
        ConceptOutcome::Nothing,
        "nothing declared means nothing created: guessing is what produced the defect"
    );
}

/// A `tags:` line in the body is prose, not a declaration. This corpus contains bug
/// reports that quote configuration verbatim, so a parser that scanned the whole
/// document for a `tags:` key would mint concepts out of quoted text.
#[test]
fn a_tags_line_in_the_body_is_not_a_declaration() {
    // The `tags:` line must start a line to be a real false positive: a quoted
    // `tags:` mid-sentence is rejected by the key match alone, which is why this
    // fixture looks like a snippet explaining front matter rather than prose.
    let doc =
        "# Front matter explained\n\nA document declares concepts like this:\n\ntags: [phantom]\n";

    assert_eq!(
        concepts_from_front_matter(Uuid::nil(), doc),
        ConceptOutcome::Nothing,
        "only a front matter block declares concepts"
    );
}

/// A structure this parser does not understand must yield nothing rather than
/// mis-parse into phantom tags. A nested block is the case that arrives first.
#[test]
fn an_unsupported_structure_yields_no_phantom_tags() {
    let doc = "---\ntags:\n  nested: thing\n  other: value\n---\nbody\n";

    let found = links(concepts_from_front_matter(Uuid::nil(), doc));

    assert!(
        found.is_empty(),
        "a nested block is not a tag list; got {:?}",
        found.iter().map(|l| &l.concept_name).collect::<Vec<_>>()
    );
}

#[test]
fn no_proposals_links_nothing() {
    assert_eq!(link_concepts(Uuid::nil(), &[]), ConceptOutcome::Nothing);
}

/// The display name keeps the form the author used; only the identity is
/// canonicalised. Rewriting the author's spelling would be a silent edit of the
/// source.
#[test]
fn the_link_keeps_the_authors_spelling_for_display() {
    let proposals = vec![proposal("  BackPressure ", "ferrosa:Concept", 0, 0)];

    let found = links(link_concepts(Uuid::nil(), &proposals));

    assert_eq!(
        found[0].concept_name.trim(),
        "BackPressure",
        "the display name must be the author's, not the canonicalised key"
    );
}

/// The end-to-end shape: a document's chunks are extracted, and the concepts among
/// them are created once and linked from each mention.
///
/// The fixture is built around a limitation of the heuristic extractor that this
/// test exists to make visible: it only recognises CAPITALISED spans, so a lowercase
/// `backpressure` in running prose is invisible to it. That is an extractor
/// limitation and not a linking one, but it bounds what concept linking can see
/// today, so the fixture uses capitalised mentions rather than pretending the
/// lowercase ones would have been found.
#[test]
fn a_documents_concepts_are_created_once_and_linked_per_mention() {
    // One capitalised mention in chunk 0, and another past the overlap boundary so
    // it lands in chunk 1. The padding is lowercase so it proposes nothing itself.
    let doc = format!(
        "Backpressure is a scheduling property.\n\n{}Backpressure appears again here.\n",
        "padding sentence. ".repeat(130),
    );
    let chunks = ferrosa_memory_core::document_chunking::chunk_markdown_document(
        &doc,
        &ferrosa_memory_core::document_chunking::DocumentChunkConfig {
            max_chars: 2_000,
            overlap_chars: 240,
        },
    );
    assert!(chunks.len() >= 2, "fixture must produce two chunks");

    let ProposalOutcome::Proposed { proposals } = propose_document_chunks(&chunks, &vocabulary())
    else {
        panic!("the fixture must propose something");
    };

    let found = links(link_concepts(Uuid::nil(), &proposals));
    let backpressure: Vec<&ConceptLink> = found
        .iter()
        .filter(|l| l.concept_name.eq_ignore_ascii_case("backpressure"))
        .collect();

    assert!(
        backpressure.len() >= 2,
        "both mentions must be linked: {found:?}"
    );
    let mut ids: Vec<_> = backpressure.iter().map(|l| l.concept_id).collect();
    ids.dedup();
    assert_eq!(
        ids.len(),
        1,
        "and both must link to ONE concept, not one per mention"
    );
}
