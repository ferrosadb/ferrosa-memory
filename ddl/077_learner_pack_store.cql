-- Learner pack apply store: P2P pack ingest backed by the database.
--
-- Before this migration a received pack landed as files in a directory
-- (applied-<pack>-v<version>.json). Those files are imported into these tables
-- at receive start; this migration adds tables only and touches no existing
-- row.
--
-- A pack is staged under (pack_id, pack_version, content_digest), then made
-- visible by one LWT on its learner_pack_applied row, which compares the
-- version the writer observed. Readers resolve a pack only through that row,
-- so staging that never flipped is invisible; staging at or below the applied
-- version that is not the applied one is removed on the next touch of the pack
-- and on store open.

CREATE TABLE IF NOT EXISTS agent_memory.learner_pack_applied (
    tenant_id       uuid,
    pack_id         uuid,
    applied_version bigint,
    content_digest  text,
    applied_at      timestamp,
    PRIMARY KEY ((tenant_id), pack_id)
);

CREATE TABLE IF NOT EXISTS agent_memory.learner_pack_stage (
    tenant_id      uuid,
    pack_id        uuid,
    pack_version   bigint,
    content_digest text,
    chunk_count    int,
    complete       boolean,
    staged_at      timestamp,
    PRIMARY KEY ((tenant_id, pack_id), pack_version, content_digest)
);

CREATE TABLE IF NOT EXISTS agent_memory.learner_pack_stage_chunk (
    tenant_id      uuid,
    pack_id        uuid,
    pack_version   bigint,
    content_digest text,
    chunk_index    int,
    bytes          blob,
    PRIMARY KEY ((tenant_id, pack_id, pack_version, content_digest), chunk_index)
);
