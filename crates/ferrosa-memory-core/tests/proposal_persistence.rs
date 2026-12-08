//! Proposals persist, so they can be reviewed rather than reconstructed.
//!
//! ## Why persistence is the point
//!
//! A proposal that lives only in a log line is not reviewable. The whole reason
//! extraction was split from writing is that a human decides, and a human cannot
//! decide about something that was never stored. Until this, a document's chunks
//! were NER'd and the result was a count in a log: the candidates were discarded.
//!
//! ## The property that makes re-running safe
//!
//! A proposal's id is derived from its evidence (source, chunk ordinal, span,
//! extractor). So the same evidence from the same extractor lands on the same row:
//! re-running extraction after a model change or a reindex neither duplicates a
//! proposal nor re-opens one a human already decided.

use ferrosa_memory_core::ner_proposal::{
    ProposalOutcome, ProposedEntity, proposal_id_for, propose_document_chunks,
};
use ferrosa_memory_core::rule_palette::VocabularyTerm;
use ferrosa_memory_core::storage::Storage;
use ferrosa_memory_core::storage::mock::MockStorage;
use ferrosa_memory_core::types::{
    EntityProposal, PROPOSAL_ACCEPTED, PROPOSAL_PROPOSED, TenantContext,
};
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
    vec![term("ferrosa:Organization", "class", "Organization")]
}

fn chunks(text: &str) -> Vec<ferrosa_memory_core::document_chunking::DocumentChunk> {
    ferrosa_memory_core::document_chunking::chunk_markdown_document(
        text,
        &ferrosa_memory_core::document_chunking::DocumentChunkConfig {
            max_chars: 2_000,
            overlap_chars: 240,
        },
    )
}

fn proposed(outcome: ProposalOutcome) -> Vec<ProposedEntity> {
    match outcome {
        ProposalOutcome::Proposed { proposals } => proposals,
        ProposalOutcome::Nothing => Vec::new(),
    }
}

const DOC: &str = "Notes about the project.\n\nFerrosa Labs was founded here.\n";

fn proposals_for(doc: &str, source_doc_id: &str) -> Vec<EntityProposal> {
    let doc_chunks = chunks(doc);
    let found = proposed(propose_document_chunks(&doc_chunks, &vocabulary()));
    found
        .into_iter()
        .map(|p| {
            // The evidence is the CHUNK the span indexes into, not the document and
            // not a paraphrase of it. Storing anything else makes the span meaningless.
            let evidence_text = p
                .chunk_ordinal
                .and_then(|ordinal| doc_chunks.iter().find(|c| c.ordinal == ordinal))
                .map(|c| c.text.clone())
                .unwrap_or_default();
            EntityProposal {
                tenant_id: Uuid::nil(),
                session_id: Uuid::nil(),
                proposal_id: proposal_id_for(source_doc_id, &p),
                entity_name: p.name,
                term_id: p.term_id,
                term_kind: p.term_kind,
                extractor: p.extractor,
                extractor_version: "v1".to_owned(),
                evidence_text,
                evidence_span_start: p.span.start as i32,
                evidence_span_end: p.span.end as i32,
                chunk_ordinal: p.chunk_ordinal.map(|o| o as i32),
                source_doc_id: source_doc_id.to_owned(),
                status: PROPOSAL_PROPOSED.to_owned(),
                decided_by: None,
                decided_at: None,
                decision_reason: None,
                created_at: jiff::Timestamp::now(),
            }
        })
        .collect()
}

fn ctx() -> TenantContext {
    TenantContext {
        tenant_id: Uuid::nil(),
        session_origin: "test".to_owned(),
    }
}

#[tokio::test]
async fn a_proposal_round_trips_through_storage() {
    let store = MockStorage::default();
    let proposals = proposals_for(DOC, "doc-1");
    assert!(!proposals.is_empty(), "the fixture must propose something");

    store.proposal_put(&ctx(), &proposals[0]).await.unwrap();
    let loaded = store
        .proposal_list_session(&ctx(), Uuid::nil(), Some(PROPOSAL_PROPOSED), 100)
        .await
        .unwrap();

    assert_eq!(loaded.len(), 1);
    assert_eq!(
        loaded[0], proposals[0],
        "every field must survive the round trip"
    );
}

#[tokio::test]
async fn the_stored_proposal_keeps_its_evidence_so_it_can_be_reviewed() {
    let store = MockStorage::default();
    let proposals = proposals_for(DOC, "doc-1");

    store.proposal_put(&ctx(), &proposals[0]).await.unwrap();
    let loaded = store
        .proposal_list_session(&ctx(), Uuid::nil(), None, 100)
        .await
        .unwrap();

    let stored = &loaded[0];
    assert!(
        stored.chunk_ordinal.is_some(),
        "a document proposal must keep its chunk, or the reviewer cannot find the evidence"
    );
    let slice = &stored.evidence_text
        [stored.evidence_span_start as usize..stored.evidence_span_end as usize];
    assert_eq!(
        slice, stored.entity_name,
        "the stored span must still index the stored evidence text"
    );
}

/// Re-running extraction must not duplicate. The proposal id is derived from the
/// evidence, so the second write lands on the first row.
#[tokio::test]
async fn re_running_extraction_does_not_duplicate_a_proposal() {
    let store = MockStorage::default();

    let first = proposals_for(DOC, "doc-1");
    for proposal in &first {
        store.proposal_put(&ctx(), proposal).await.unwrap();
    }
    let second = proposals_for(DOC, "doc-1");
    for proposal in &second {
        store.proposal_put(&ctx(), proposal).await.unwrap();
    }

    let loaded = store
        .proposal_list_session(&ctx(), Uuid::nil(), None, 1_000)
        .await
        .unwrap();
    assert_eq!(
        loaded.len(),
        first.len(),
        "the same evidence twice is one proposal, not two"
    );
}

/// A decided proposal must not be silently reset to `proposed` by a re-run.
///
/// This is the hazard the derived id creates: an upsert that overwrites the whole
/// row would erase the decision, and the human's acceptance would vanish the next
/// time extraction ran.
#[tokio::test]
async fn re_running_extraction_does_not_re_open_a_decided_proposal() {
    let store = MockStorage::default();
    let proposals = proposals_for(DOC, "doc-1");

    let mut decided = proposals[0].clone();
    decided.status = PROPOSAL_ACCEPTED.to_owned();
    decided.decided_by = Some(Uuid::nil());
    decided.decided_at = Some(jiff::Timestamp::now());
    decided.decision_reason = Some("reviewed".to_owned());
    store.proposal_put(&ctx(), &decided).await.unwrap();

    // Extraction runs again and produces the same proposal, still marked proposed.
    store.proposal_put(&ctx(), &proposals[0]).await.unwrap();

    let loaded = store
        .proposal_list_session(&ctx(), Uuid::nil(), Some(PROPOSAL_ACCEPTED), 100)
        .await
        .unwrap();
    assert_eq!(
        loaded.len(),
        1,
        "the decision must survive a re-run; an upsert that resets status erases a human's call"
    );
}

#[tokio::test]
async fn proposals_are_scoped_to_their_session() {
    let store = MockStorage::default();
    let proposals = proposals_for(DOC, "doc-1");
    store.proposal_put(&ctx(), &proposals[0]).await.unwrap();

    let other_session = Uuid::new_v4();
    let loaded = store
        .proposal_list_session(&ctx(), other_session, None, 100)
        .await
        .unwrap();

    assert!(
        loaded.is_empty(),
        "a proposal must not be visible from another session"
    );
}
