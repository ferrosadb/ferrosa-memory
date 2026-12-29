-- Partition directory for counts. Session keys use consolidation:<uuid>.
-- Separate record kinds keep arbitrary cache keys distinct from the verification marker.
CREATE TABLE IF NOT EXISTS agent_memory.derived_keys_by_tenant (
    tenant_id uuid,
    kind text,
    cache_key text,
    registered_ms bigint,
    PRIMARY KEY ((tenant_id), kind, cache_key)
);
