-- The control-plane schema the memory server's grant reader depends on, for
-- the live test tests/control_plane_grants_live.rs ONLY. Never applied by the
-- memory server.
--
-- Copied verbatim from ferrosa-dbaas crates/dbaas-cql-client/src/schema.rs at
-- fef4058 (PR #203; identical on dbaas main at 2bfec45, v0.10.1):
-- the keyspaces at RF 1 (the runner's `bootstrap_keyspace_ddl(1)` form), the
-- four pre-D1 contract tables, every table of migrations 42 and 43, and the
-- statements of migrations 44 (`memory_grant_reader_statements`) and 45
-- (`memory_access_audit_statements`). If dbaas changes any of these, re-copy.

CREATE KEYSPACE IF NOT EXISTS control WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1};
CREATE KEYSPACE IF NOT EXISTS audit WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1};

-- Pre-D1 contract tables.
CREATE TABLE IF NOT EXISTS control.accounts (
    account_id        uuid PRIMARY KEY,
    email             text,
    name              text,
    avatar_url        text,
    provider          text,
    provider_user_id  text,
    is_admin          boolean,
    created_at        timestamp,
    updated_at        timestamp
);

CREATE TABLE IF NOT EXISTS control.actor_group_members_by_principal (
    tenant_id       uuid,
    principal_kind  text,
    principal_id    uuid,
    group_id        uuid,
    added_by        uuid,
    added_at        timestamp,
    PRIMARY KEY ((tenant_id, principal_kind, principal_id), group_id)
);

CREATE TABLE IF NOT EXISTS control.organization_authority (
    org_id              uuid,
    record_kind         text,
    record_id           uuid,
    authority_version   bigint,
    revocation_epoch    bigint,
    state_json          text,
    mutation_id         uuid,
    audit_json          text,
    created_at          timestamp,
    PRIMARY KEY ((org_id), record_kind, record_id)
);

CREATE TABLE IF NOT EXISTS control.org_authority_by_account (
    account_id          uuid,
    org_id              uuid,
    org_name            text,
    role                text,
    authority_version   bigint,
    PRIMARY KEY ((account_id), org_id)
);

CREATE TABLE IF NOT EXISTS audit.events (
    tenant_id       uuid,
    year_month      text,
    event_id        timeuuid,
    event_type      text,
    actor           text,
    actor_email     text,
    payload         text,
    PRIMARY KEY ((tenant_id, year_month), event_id)
) WITH CLUSTERING ORDER BY (event_id DESC);

-- Migration 42.
CREATE TABLE IF NOT EXISTS control.memory_tenant_authority (
    tenant_id           uuid,
    record_kind         text,
    record_id           uuid,
    authority_version   bigint,
    revocation_epoch    bigint,
    status              text,
    kind                text,
    owner_org           uuid,
    owner_account       uuid,
    grant_count         int,
    state_json          text,
    mutation_id         uuid,
    audit_json          text,
    created_at          timestamp,
    PRIMARY KEY ((tenant_id), record_kind, record_id)
);

CREATE TABLE IF NOT EXISTS control.memory_tenant_grants (
    tenant_id           uuid,
    principal_type      text,
    principal_id        text,
    access_right        text,
    expires_at          timestamp,
    authority_version   bigint,
    PRIMARY KEY ((tenant_id), principal_type, principal_id)
);

CREATE TABLE IF NOT EXISTS control.memory_tenant_grants_by_principal (
    principal_type      text,
    principal_id        text,
    tenant_id           uuid,
    access_right        text,
    expires_at          timestamp,
    kind                text,
    status              text,
    authority_version   bigint,
    PRIMARY KEY ((principal_type, principal_id), tenant_id)
);

CREATE TABLE IF NOT EXISTS control.memory_tenants_by_org (
    owner_org           uuid,
    tenant_id           uuid,
    short_id            text,
    name                text,
    kind                text,
    status              text,
    authority_version   bigint,
    PRIMARY KEY ((owner_org), tenant_id)
);

CREATE TABLE IF NOT EXISTS control.memory_tenant_short_ids (
    short_id            text,
    tenant_id           uuid,
    claimed_at          timestamp,
    PRIMARY KEY ((short_id))
);

CREATE TABLE IF NOT EXISTS control.backfill_jobs (
    job_name            text,
    completed_at        timestamp,
    report_json         text,
    PRIMARY KEY ((job_name))
);

-- Migration 43.
CREATE TABLE IF NOT EXISTS control.security_domain_authority (
    domain_id           uuid,
    record_kind         text,
    record_id           uuid,
    authority_version   bigint,
    revocation_epoch    bigint,
    owner_org           uuid,
    status              text,
    member_count        int,
    state_json          text,
    mutation_id         uuid,
    audit_json          text,
    created_at          timestamp,
    PRIMARY KEY ((domain_id), record_kind, record_id)
);

CREATE TABLE IF NOT EXISTS control.security_domains (
    owner_org           uuid,
    domain_id           uuid,
    name                text,
    classification      text,
    status              text,
    authority_version   bigint,
    PRIMARY KEY ((owner_org), domain_id)
);

CREATE TABLE IF NOT EXISTS control.security_domain_members (
    domain_id           uuid,
    member_type         text,
    member_id           uuid,
    added_by            text,
    added_at            timestamp,
    authority_version   bigint,
    PRIMARY KEY ((domain_id), member_type, member_id)
);

CREATE TABLE IF NOT EXISTS control.security_domain_members_by_principal (
    owner_org           uuid,
    member_type         text,
    member_id           uuid,
    domain_id           uuid,
    authority_version   bigint,
    PRIMARY KEY ((owner_org, member_type, member_id), domain_id)
);

-- Migration 44.
CREATE ROLE IF NOT EXISTS memory_grant_reader WITH LOGIN = false;
GRANT SELECT ON control.memory_tenant_authority TO memory_grant_reader;
GRANT SELECT ON control.memory_tenant_grants TO memory_grant_reader;
GRANT SELECT ON control.memory_tenant_grants_by_principal TO memory_grant_reader;
GRANT SELECT ON control.actor_group_members_by_principal TO memory_grant_reader;
GRANT SELECT ON control.security_domain_members_by_principal TO memory_grant_reader;
GRANT SELECT ON control.security_domain_authority TO memory_grant_reader;
GRANT SELECT ON control.org_authority_by_account TO memory_grant_reader;
GRANT SELECT ON control.organization_authority TO memory_grant_reader;
GRANT SELECT ON control.accounts TO memory_grant_reader;

-- Migration 45.
CREATE TABLE IF NOT EXISTS audit.memory_access_events (
    tenant_id       uuid,
    year_month      text,
    event_id        timeuuid,
    event_type      text,
    actor           text,
    payload         text,
    PRIMARY KEY ((tenant_id, year_month), event_id)
) WITH CLUSTERING ORDER BY (event_id DESC);
GRANT MODIFY ON audit.memory_access_events TO memory_grant_reader;
