-- The v66 startup backfill streams historical tags into the v65 projections.
-- The marker makes that repair resumable and prevents a full-corpus scan on
-- every subsequent connection. New writes maintain the projections directly.

CREATE TABLE IF NOT EXISTS agent_memory.search_tag_backfill_status (
    job          text PRIMARY KEY,
    completed_at timestamp
);
