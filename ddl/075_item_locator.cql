-- Resolve any stored item by its id alone.
--
-- entity_store, document_chunks and context_segments are all partitioned by
-- (tenant_id, session_id), so a lookup by id needed the session that owned the
-- row — which `search` never returned and callers must not have to supply.
-- This table maps (tenant_id, item_id) to every (session_id, item_kind) the id
-- is stored under: one single-partition read turns an id into the primary key
-- of the row itself.
--
-- The write path maintains it beside every insert into those three tables. The
-- startup backfill streams the rows that predate this migration into it and
-- records completion per source table in item_locator_backfill_status, so the
-- repair is resumable and never rescans once done.

CREATE TABLE IF NOT EXISTS agent_memory.item_locator (
    tenant_id   uuid,
    item_id     uuid,
    session_id  uuid,
    item_kind   text,
    located_at  timestamp,
    PRIMARY KEY ((tenant_id, item_id), session_id, item_kind)
);

CREATE TABLE IF NOT EXISTS agent_memory.item_locator_backfill_status (
    source_table text PRIMARY KEY,
    rows_located bigint,
    completed_at timestamp
);
