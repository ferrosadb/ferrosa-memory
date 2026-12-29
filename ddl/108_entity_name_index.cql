-- Migration 108: entity_name_index. Partitioned by the LOOKUP key so the
-- cross-session exact-name dedup (smart_ingest) is one single-partition read
-- instead of a tenant-wide ALLOW FILTERING scan over entity_store.
-- Same shape as migration 075's item_locator: maintained on the write path,
-- backfilled resumably at startup, and never authoritative on its own — a hit
-- is confirmed against entity_store before it decides anything.
--
-- entity_id is the last clustering column: two entities may share a name in
-- one session (a reused name for a different fact creates exactly that), and the
-- delete must address one of them. ferrosa drops a DELETE predicate on a
-- non-key column without an error, so a key short of entity_id deleted every
-- same-name row in the session.
--
-- The backfill status row is also its checkpoint: paging_state is where an
-- interrupted backfill resumes, completed_at is set only when it finishes.

CREATE TABLE IF NOT EXISTS agent_memory.entity_name_index (
    tenant_id    uuid,
    entity_name  text,
    entity_type  text,
    session_id   uuid,
    entity_id    uuid,
    indexed_at   timestamp,
    PRIMARY KEY ((tenant_id, entity_name), entity_type, session_id, entity_id)
);

CREATE TABLE IF NOT EXISTS agent_memory.entity_name_index_backfill_status (
    source_table text PRIMARY KEY,
    rows_indexed bigint,
    rows_skipped bigint,
    paging_state blob,
    completed_at timestamp
);
