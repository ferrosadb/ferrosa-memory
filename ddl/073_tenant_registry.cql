-- The memory server's tenant registry (enterprise memory tenants, phase M1).
--
-- Before this migration a tenant was implicit: the auth file's principals were
-- the tenant list, and a consolidation worker started only for a tenant an auth
-- file named. Every replica had its own auth file, so onboarding a tenant meant
-- editing each one and sending each a SIGHUP.
--
-- A tenant now comes into existence by registration. Every replica polls this
-- table and starts a consolidation worker for every `active` tenant; replicas
-- coordinate the work itself through the consolidation lease queue (049).
--
-- `kind` is personal | org | group | security_domain, owned by the control
-- plane, or `legacy` for a tenant adopted from an auth-file principal (whose
-- kind the memory server cannot know). `status` is active | archived. Unknown
-- values are refused when read, never defaulted.
--
-- Additive only. Nothing is moved or re-keyed: every memory table keeps finding
-- a tenant's rows by `tenant_id` exactly as before. Existing tenants are
-- registered by the startup adoption (tenant_registry.rs), with
-- INSERT ... IF NOT EXISTS, so a registration made by the control plane is
-- never overwritten by it.

CREATE TABLE IF NOT EXISTS agent_memory.tenant_registry (
    tenant_id     uuid PRIMARY KEY,
    kind          text,
    status        text,
    registered_at timestamp,
    registered_by text
);

-- One row per adoption rule set ('auth-file-v1'): when it last completed and
-- how many auth-file tenants it saw. Operators read it to confirm adoption ran;
-- the adoption itself is idempotent and does not depend on it.
CREATE TABLE IF NOT EXISTS agent_memory.tenant_registry_adoption (
    adoption          text PRIMARY KEY,
    tenants_seen      int,
    last_completed_at timestamp
);
