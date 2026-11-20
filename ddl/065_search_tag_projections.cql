-- Indexed exact-tag projections for the listener's cross-bucket search.
--
-- Tags on entity_store are JSON text and artifact_tag is keyed by artifact,
-- so neither can answer a tenant-wide tag lookup without a scan. These
-- projections make tag retrieval a bounded partition read; the owning write
-- paths maintain them and startup backfill populates existing rows.

CREATE TABLE IF NOT EXISTS agent_memory.entity_by_tag (
    tenant_id  uuid,
    tag        text,
    session_id uuid,
    entity_id  uuid,
    PRIMARY KEY ((tenant_id, tag), session_id, entity_id)
);

CREATE TABLE IF NOT EXISTS agent_memory.artifact_by_tag (
    tenant_id  uuid,
    tag        text,
    artifact_id text,
    PRIMARY KEY ((tenant_id, tag), artifact_id)
);
