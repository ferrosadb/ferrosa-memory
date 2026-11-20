-- Immutable JSON-LD application revisions plus a compare-and-set current head.
-- All reads and writes are tenant-scoped by the authenticated fmem context.

CREATE TABLE IF NOT EXISTS agent_memory.application_revision_by_id (
    tenant_id        uuid,
    application_id   text,
    revision_id      text,
    previous_revision text,
    digest           text,
    context_uri      text,
    document_json    text,
    created_by       uuid,
    created_at       timestamp,
    PRIMARY KEY ((tenant_id, application_id), revision_id)
);

CREATE TABLE IF NOT EXISTS agent_memory.application_revision_head (
    tenant_id      uuid,
    application_id text,
    revision_id    text,
    digest         text,
    updated_at     timestamp,
    PRIMARY KEY ((tenant_id, application_id))
);

-- Tenant-scoped application directory for discovery in the native app and fai.
-- The revision tables partition by tenant AND application for revision reads;
-- this separate table makes listing all applications a bounded tenant query.
CREATE TABLE IF NOT EXISTS agent_memory.application_catalog_by_tenant (
    tenant_id      uuid,
    application_id text,
    revision_id    text,
    digest         text,
    updated_at     timestamp,
    PRIMARY KEY ((tenant_id), application_id)
) WITH CLUSTERING ORDER BY (application_id ASC);
