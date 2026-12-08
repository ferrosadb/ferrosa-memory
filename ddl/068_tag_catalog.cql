-- The tag catalog: which tags exist in a tenant, findable by their first letters.
--
-- entity_by_tag (v65) is keyed by search TERM, so it can say who carries a term
-- but cannot list or prefix-search the tags themselves. This table holds the
-- tags. tag_key is the lowercased tag, which makes a prefix a bounded,
-- case-insensitive range read inside one tenant's partition; tag is the tag as
-- it was written.
--
-- A candidate index, not a count. Rows are added by the paths that write
-- entity_by_tag and by `repair-search-tags`, and are never removed: a tag whose
-- last carrier is gone can still be listed, and its count from entity_by_tag is
-- then zero, which the search does not show. A stored count would need counter
-- decrements and resets, which drift; the derived count is exact.

CREATE TABLE IF NOT EXISTS agent_memory.tag_catalog (
    tenant_id uuid,
    tag_key   text,
    tag       text,
    PRIMARY KEY (tenant_id, tag_key, tag)
);
