//! A document's CHUNKS are NER'd, not just its top-level content.
//!
//! ## Why chunk-level and not document-level
//!
//! A document is chunked because it does not fit. Extraction over the whole thing
//! would either be one enormous prompt or a sample, and either way the evidence
//! for a proposal would be "somewhere in this document" rather than a place in the
//! text a reviewer can open. Per chunk, a proposal names the chunk it came from and
//! a span inside that chunk.
//!
//! ## What this pins
//!
//! `propose_entities` works on a string. Nothing calls it per chunk, so a real
//! document's chunks have never been NER'd: only the fold summary path proposes,
//! and only for the summary text. These tests pin the chunk-level pass and the
//! two properties that make it useful: proposals carry the chunk they came from,
//! and a document is covered in full rather than in one sampled place.

use ferrosa_memory_core::document_chunking::{DocumentChunkConfig, chunk_markdown_document};
use ferrosa_memory_core::ner_proposal::{ProposalOutcome, ProposedEntity, propose_document_chunks};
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

fn vocabulary() -> Vec<VocabularyTerm> {
    vec![
        term("ferrosa:Organization", "class", "Organization"),
        term("ferrosa:Person", "class", "Person"),
        term("ferrosa:Tool", "class", "Tool"),
    ]
}

fn chunk_config() -> DocumentChunkConfig {
    DocumentChunkConfig {
        max_chars: 2_000,
        overlap_chars: 240,
    }
}

fn proposals(outcome: ProposalOutcome) -> Vec<ProposedEntity> {
    match outcome {
        ProposalOutcome::Proposed { proposals } => proposals,
        ProposalOutcome::Nothing => Vec::new(),
    }
}

#[test]
fn a_documents_chunks_are_each_extracted() {
    // Two entities far enough apart to land in different chunks.
    let document = format!(
        "Notes about the project.\n\n{} Ferrosa Labs was founded.\n\n{} Acme Inc later joined.\n",
        "padding sentence. ".repeat(120),
        "more padding here. ".repeat(120),
    );
    let chunks = chunk_markdown_document(&document, &chunk_config());
    assert!(
        chunks.len() >= 2,
        "the fixture must produce more than one chunk to test chunk coverage; got {}",
        chunks.len()
    );

    let found = proposals(propose_document_chunks(&chunks, &vocabulary()));

    // Both entities must be found, which is only possible if more than the first
    // chunk was examined.
    assert!(
        found.iter().any(|p| p.name.contains("Ferrosa Labs")),
        "the first chunk's entity must be proposed: {found:?}"
    );
    assert!(
        found.iter().any(|p| p.name.contains("Acme Inc")),
        "a later chunk's entity must be proposed too, or the pass only sampled the first chunk: {found:?}"
    );
}

#[test]
fn every_proposal_names_the_chunk_it_came_from() {
    // Multi-chunk on purpose. With a single chunk, any ordinal is trivially right,
    // so a hardcoded ordinal would pass. The entity sits in the SECOND chunk, so
    // the recorded ordinal has to be the real one.
    let document = format!(
        "Notes about the project.\n\n{} the record shows Ferrosa Labs was founded here.\n",
        "padding sentence. ".repeat(120),
    );
    let chunks = chunk_markdown_document(&document, &chunk_config());
    assert!(
        chunks.len() >= 2,
        "fixture must produce more than one chunk"
    );

    let found = proposals(propose_document_chunks(&chunks, &vocabulary()));

    let proposal = found
        .iter()
        .find(|p| p.name.contains("Ferrosa Labs"))
        .expect("a proposal");
    let ordinal = proposal
        .chunk_ordinal
        .expect("a document proposal must name its chunk");
    assert_ne!(
        ordinal, 0,
        "the entity is not in chunk 0, so a hardcoded ordinal must not pass"
    );
    let chunk = chunks
        .iter()
        .find(|c| c.ordinal == ordinal)
        .expect("chunk exists");
    assert!(
        chunk.text.contains("Ferrosa Labs"),
        "the named chunk must be the one holding the evidence"
    );
}

/// The span is inside the CHUNK, not the document. A span into a document that was
/// reassembled would be wrong the moment the chunker changes, and the chunker is
/// allowed to change.
#[test]
fn the_evidence_span_is_local_to_the_chunk() {
    let document = "Notes on the project.\n\nFerrosa Labs was founded here.\n";
    let chunks = chunk_markdown_document(document, &chunk_config());

    let found = proposals(propose_document_chunks(&chunks, &vocabulary()));

    let proposal = found
        .iter()
        .find(|p| p.name.contains("Ferrosa Labs"))
        .expect("a proposal");
    let ordinal = proposal.chunk_ordinal.expect("chunk ordinal");
    let chunk = chunks
        .iter()
        .find(|c| c.ordinal == ordinal)
        .expect("the named chunk exists");
    let slice = &chunk.text[proposal.span.start..proposal.span.end];
    assert_eq!(
        slice, proposal.name,
        "the span must index into the chunk named by chunk_ordinal"
    );
}

#[test]
fn a_document_with_no_declared_terms_proposes_nothing() {
    let document = "# Notes\n\nthe quick brown fox\n";
    let chunks = chunk_markdown_document(document, &chunk_config());

    let outcome = propose_document_chunks(&chunks, &vocabulary());

    assert_eq!(outcome, ProposalOutcome::Nothing);
}

#[test]
fn an_empty_document_proposes_nothing() {
    let chunks = chunk_markdown_document("", &chunk_config());

    let outcome = propose_document_chunks(&chunks, &vocabulary());

    assert_eq!(outcome, ProposalOutcome::Nothing);
}

/// The same name in two chunks is two proposals, not one.
///
/// They are two separate pieces of evidence, and deduplicating them would hide
/// that the entity was mentioned twice — which is a weak but real signal about
/// importance. Deduplication belongs to a later decision, not to extraction.
#[test]
fn the_same_name_in_two_chunks_is_two_proposals() {
    let document = format!(
        "Notes about the project.\n\nFerrosa Labs was founded.\n\n{} the record shows Ferrosa Labs again.\n",
        "padding sentence. ".repeat(120),
    );
    let chunks = chunk_markdown_document(&document, &chunk_config());
    assert!(chunks.len() >= 2, "fixture must produce two chunks");

    let found = proposals(propose_document_chunks(&chunks, &vocabulary()));
    let occurrences = found
        .iter()
        .filter(|p| p.name.contains("Ferrosa Labs"))
        .count();

    assert!(
        occurrences >= 2,
        "each mention is its own evidence and must be its own proposal; got {occurrences}"
    );
}
