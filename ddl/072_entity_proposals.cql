-- Entity proposals extracted from content, awaiting a decision.
--
-- Extraction does not decide. A candidate produced by NER or the LLM becomes a row
-- here carrying the vocabulary term it claims to be and the evidence it came from;
-- only a decision creates an entity. Without this separation a hallucinated name
-- and an extracted one are indistinguishable in the entity store afterwards.
--
-- `evidence_span_start` / `evidence_span_end` index into `evidence_text`, which for
-- a document is the CHUNK named by `chunk_ordinal`, not a reassembled document: a
-- document-level offset is invalidated every time the chunker changes, and the
-- chunker is allowed to change.
--
-- The primary key is the proposal's identity, derived from the evidence (source,
-- chunk ordinal, span, extractor version), so re-running extraction is idempotent:
-- the same evidence from the same extractor version lands on the same row instead of
-- duplicating or re-opening a decided item.
--
-- Partitioned by (tenant_id, session_id), matching the entity store, so a proposal
-- is as scoped as the entity it would become. A refused or undiscovered proposal
-- must never leak across sessions.

CREATE TABLE IF NOT EXISTS agent_memory.entity_proposals (
    tenant_id           uuid,
    session_id          uuid,
    proposal_id         uuid,
    entity_name         text,
    term_id             text,
    term_kind           text,
    extractor           text,
    extractor_version   text,
    evidence_text       text,
    evidence_span_start int,
    evidence_span_end   int,
    chunk_ordinal       int,
    source_doc_id       text,
    -- 'proposed' until a decision moves it. A decided row keeps its reason so the
    -- acceptance is auditable rather than inferred from the entity's existence.
    status              text,
    decided_by          uuid,
    decided_at          timestamp,
    decision_reason     text,
    created_at          timestamp,
    PRIMARY KEY ((tenant_id, session_id), proposal_id)
);

-- Listing undecided proposals for a session is the reviewer's read. Status is in the
-- clustering position rather than needing an index, but the entity the proposal is
-- about is looked up too, so it gets one.
CREATE INDEX IF NOT EXISTS idx_entity_proposals_name
    ON agent_memory.entity_proposals (entity_name);

CREATE INDEX IF NOT EXISTS idx_entity_proposals_status
    ON agent_memory.entity_proposals (status);
