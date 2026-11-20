-- Ferrosa Memory MCP Server — where GitHub disagrees with a person's decision.
-- Run after 080_knowledge_review_index.cql.
--
-- The GitHub watcher (specs/review-inbox D6) decides pull_request claims that
-- are still open: merged becomes approved, closed unmerged becomes rejected.
-- A claim a person already decided is never rewritten from GitHub. When the
-- two disagree (approved in the app and closed on GitHub, or rejected and
-- merged) the decision stands and the disagreement is recorded here, so the
-- item's detail can show it (C15).
--
-- One row per item, overwritten by a later observation. A point read by
-- (tenant_id, knowledge_id) is the only access path: the detail of one item.
CREATE TABLE IF NOT EXISTS agent_memory.knowledge_github_disagreement (
    tenant_id    uuid,
    knowledge_id uuid,
    stored_state text,
    outcome      text,
    actor        text,
    pr_url       text,
    observed_at  timestamp,
    PRIMARY KEY ((tenant_id, knowledge_id))
);
