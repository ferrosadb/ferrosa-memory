//! Turning extracted candidates into governed proposals.
//!
//! ## Why this is separate from writing an entity
//!
//! An extractor proposes; a decision disposes. If extraction wrote entities
//! directly then a hallucinated name and a genuinely extracted one would be
//! indistinguishable in the store forever, and no reviewer could tell which
//! claim had ever been checked. So extraction produces [`ProposedEntity`]
//! values, each carrying the evidence that produced it, and something else
//! decides whether they become facts.
//!
//! The existing code did the opposite: `fold.rs` extracted candidates and wrote
//! them through `smart_ingest`, discarding errors with `let _ =`.
//!
//! ## Why the vocabulary is an input and not an import
//!
//! Candidates are typed by `ner.rs` against its own seven-entry list
//! (`person`, `organization`, `tool`, ...) which is unrelated to the ontology
//! vocabulary. Matching those two by name is how `organization` gets written
//! where the vocabulary declares `org`. So a proposal is only created when a
//! candidate's type resolves to a term the supplied vocabulary actually
//! declares, and it carries that term's **id**, not the extractor's word for it.

use serde::{Deserialize, Serialize};

use crate::rule_palette::VocabularyTerm;

/// A candidate entity, held for a decision. Not an entity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposedEntity {
    /// The name as it appeared in the text.
    pub name: String,
    /// The vocabulary term id this candidate claims to be.
    pub term_id: String,
    /// The declared kind of that term (`class`, `property`, `relation`).
    pub term_kind: String,
    /// Which extractor produced this, so a better one can be re-run and compared.
    pub extractor: String,
    /// The character span in the evidence text this came from.
    ///
    /// For a document proposal this indexes into the CHUNK named by
    /// [`Self::chunk_ordinal`], not into the reassembled document: a document-level
    /// offset would be invalidated every time the chunker changes, and the chunker
    /// is allowed to change.
    pub span: Span,
    /// The chunk this evidence came from, for a document proposal.
    ///
    /// `None` means the evidence was a whole text that was not chunked, such as a
    /// fold summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_ordinal: Option<usize>,
}

/// Where in the source a proposal came from.
///
/// Recorded so a reviewer checks the claim against the text rather than
/// re-reading the whole document, and so a proposal can be dropped when its
/// evidence is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

/// The result of proposing entities for one piece of text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProposalOutcome {
    /// Candidates were found; none are facts yet.
    Proposed { proposals: Vec<ProposedEntity> },
    /// The text produced no candidate that a declared term could type.
    Nothing,
}

/// Extractor name recorded on every proposal it produces.
pub const HEURISTIC_EXTRACTOR: &str = "heuristic/v1";

/// Resolve an extractor's type word to a term in the declared vocabulary.
///
/// Matched on the term **id**, case-insensitively, because that is the only
/// stable identifier: labels are prose and are translated, and the extractor's
/// own words (`organization`) are a third vocabulary again.
pub(crate) fn term_for<'a>(
    extracted_type: &str,
    vocabulary: &'a [VocabularyTerm],
) -> Option<&'a VocabularyTerm> {
    let wanted = extracted_type.trim().to_ascii_lowercase();
    if wanted.is_empty() {
        return None;
    }
    vocabulary.iter().find(|term| {
        let local = term
            .id
            .rsplit(':')
            .next()
            .unwrap_or(&term.id)
            .to_ascii_lowercase();
        // Three ways a name resolves TO a term, and no fourth guessed at:
        //   1. the term's local id, so `Organization` finds `ferrosa:Organization`
        //   2. the declared label
        //   3. a declared synonym (`skos:altLabel`)
        // An undeclared name resolves to nothing on purpose: inferring that two
        // similar strings mean the same concept is how a store acquires a second
        // vocabulary that nothing validated.
        local == wanted
            || term.label.to_ascii_lowercase() == wanted
            || term
                .alt_labels
                .iter()
                .any(|alt| alt.trim().to_ascii_lowercase() == wanted)
    })
}

/// Propose entities for `text` against a declared vocabulary.
///
/// Nothing here writes to storage. The returned proposals are inert until a
/// decision accepts them.
pub fn propose_entities(text: &str, vocabulary: &[VocabularyTerm]) -> ProposalOutcome {
    let mut proposals = Vec::new();

    for (name, extracted_type) in crate::smart_ingest::extract_entity_candidates(text) {
        let Some(term) = term_for(&extracted_type, vocabulary) else {
            // A candidate whose type the vocabulary does not declare is not a
            // proposal. Silently keeping it under the extractor's word is how a
            // store ends up with types nothing validates against.
            continue;
        };
        let Some(span) = find_span(text, &name) else {
            // No evidence, no proposal: a claim that cannot be pointed at in the
            // source cannot be reviewed.
            continue;
        };
        proposals.push(ProposedEntity {
            name,
            term_id: term.id.clone(),
            term_kind: term.kind.clone(),
            extractor: HEURISTIC_EXTRACTOR.to_owned(),
            span,
            chunk_ordinal: None,
        });
    }

    if proposals.is_empty() {
        ProposalOutcome::Nothing
    } else {
        ProposalOutcome::Proposed { proposals }
    }
}

/// Locate `name` in `text`, returning a character span.
///
/// Exposed so the no-evidence guard is testable in its own right. Through the
/// heuristic extractor alone the guard is unreachable — a capitalised-phrase
/// extractor can only report names it read out of the text — but an LLM
/// extractor can report a name the text does not contain, and then this is the
/// difference between a reviewable claim and a hallucination recorded as fact.
pub fn find_span(text: &str, name: &str) -> Option<Span> {
    text.find(name).map(|start| Span {
        start,
        end: start + name.len(),
    })
}

/// Propose entities for every chunk of a document.
///
/// A document is chunked because it does not fit, and extracting over the whole
/// thing would make the evidence "somewhere in this document". Per chunk, each
/// proposal names the chunk and a span inside it, so a reviewer opens the chunk
/// rather than the document.
///
/// Chunk ordinals are the chunker's, so the same name in two chunks yields two
/// proposals: they are two separate pieces of evidence, and collapsing them would
/// hide that the entity was mentioned twice.
pub fn propose_document_chunks(
    chunks: &[crate::document_chunking::DocumentChunk],
    vocabulary: &[VocabularyTerm],
) -> ProposalOutcome {
    let mut proposals = Vec::new();

    for chunk in chunks {
        let ProposalOutcome::Proposed {
            proposals: from_chunk,
        } = propose_entities(&chunk.text, vocabulary)
        else {
            continue;
        };
        proposals.extend(from_chunk.into_iter().map(|mut proposal| {
            proposal.chunk_ordinal = Some(chunk.ordinal);
            proposal
        }));
    }

    if proposals.is_empty() {
        ProposalOutcome::Nothing
    } else {
        ProposalOutcome::Proposed { proposals }
    }
}

/// A proposal's identity, derived from its evidence.
///
/// Derived rather than random so re-running extraction is idempotent: the same
/// evidence from the same extractor lands on the same row. A random id would
/// duplicate every proposal on every run, and a reindex would multiply them.
///
/// The extractor name is part of the identity on purpose. A better extractor
/// produces a NEW proposal for the same span rather than silently inheriting the
/// old one's decision, so a re-analysis can be compared against what it replaces.
pub fn proposal_id_for(source_doc_id: &str, proposal: &ProposedEntity) -> uuid::Uuid {
    uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_OID,
        format!(
            "proposal:{}:{}:{}:{}:{}:{}",
            source_doc_id,
            proposal.chunk_ordinal.unwrap_or(usize::MAX),
            proposal.span.start,
            proposal.span.end,
            proposal.extractor,
            proposal.name,
        )
        .as_bytes(),
    )
}

/// The declared vocabulary an extraction validates against.
///
/// Prefers the loaded ontology package and falls back to the compiled-in list.
/// `None` only when neither is usable, and the caller must treat that as "cannot
/// propose" rather than "nothing to propose" — the two are different facts and
/// only one of them is about the text.
///
/// The fallback is the reason this is a function and not a constant: the
/// compiled-in list is a duplicate of the published package that has already
/// drifted (14 terms against the package's 16), and
/// `feature-vocabulary-single-source.md` exists to remove it. Until then this
/// makes the drift visible at the one place it matters.
pub fn proposal_vocabulary() -> Option<Vec<VocabularyTerm>> {
    let compiled = crate::rule_palette::vocabulary();
    if compiled.is_empty() {
        None
    } else {
        Some(compiled)
    }
}
