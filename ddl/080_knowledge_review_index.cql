-- Ferrosa Memory MCP Server — the Review inbox's order, as an index.
-- Run after 079_co_occurs_decay.cql.
--
-- The Review inbox lists claims by priority descending, then newest first,
-- then id (specs/review-inbox D2, I5), and pages through them with a cursor.
-- Neither table in 056 can serve that: knowledge_by_state is banded by
-- priority and ordered by creation within a band, so two priorities in one
-- band interleave by age; knowledge_by_expiry is ordered by expiry. Sorting a
-- fetched page of either is right for the first page and wrong after it.
--
-- One partition per state, like knowledge_by_state, so a decision is a MOVE
-- between partitions and a view reads only the states it shows.
--
-- review_key is {inverted_priority:010}-{inverted_created_millis:013}-{id}:
-- an ASCENDING read is the review order, and a cursor is one key. Inverted
-- rather than declared DESC because this engine accepts CLUSTERING ORDER BY
-- DESC and ignores it (056; ../ferrosa/specs/bug-clustering-order-desc-ignored.md).
--
-- expires_at rides on the row so a view can tell a lapsed claim from an open
-- one without reading the item: expiry is derived at read time (I3), and
-- reading every lapsed item to discard it would make the open view's cost
-- grow with the number of claims nobody reviewed.
--
-- Items written before this table existed are indexed by the startup backfill
-- (knowledge::backfill_review_index), which records completion in
-- knowledge_review_backfill_status. Readers refuse to list claims until that
-- marker exists, so an upgrade never shows a partial queue as a complete one.
CREATE TABLE IF NOT EXISTS agent_memory.knowledge_by_review (
    tenant_id    uuid,
    state        text,
    review_key   text,
    knowledge_id uuid,
    expires_at   timestamp,
    PRIMARY KEY ((tenant_id, state), review_key)
);

CREATE TABLE IF NOT EXISTS agent_memory.knowledge_review_backfill_status (
    job          text PRIMARY KEY,
    rows_indexed bigint,
    completed_at timestamp
);
