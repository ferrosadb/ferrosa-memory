-- Grants for the ferrosa-memory runtime role. Applied after every table
-- migration, as the admin session, on every start (idempotent).
--
-- This file creates NO roles and sets NO passwords. `ferrosa_admin` and
-- `ferrosa_user` are created by ferrosa's own startup bootstrap
-- (ferrosa-schema::auth::bootstrap), which owns their credentials: random in
-- production, an explicit FERROSA_SEED_ADMIN_PASSWORD when given. A password
-- here would be published with this repository, and a failed statement used
-- to echo it into the daemon log. If the roles are missing, the
-- GRANTs below fail loudly, which is the right outcome: memory must not
-- create a superuser with a known password.

-- Application grants — ferrosa_user can read everything in agent_memory
-- but write only to application-owned tables. The graph-owned tables
-- (typed_edges, folded_into, mentioned_in, co_occurs_with, supersedes,
-- derived_edges_by_pred, derived_edges_by_src) are NOT granted MODIFY
-- to ferrosa_user — they are reachable only via Cypher under
-- ferrosa_admin.

USE agent_memory;

GRANT SELECT ON KEYSPACE agent_memory TO ferrosa_user;

-- Application-owned tables (writable by ferrosa_user)
GRANT MODIFY ON agent_memory.entity_store      TO ferrosa_user;
GRANT MODIFY ON agent_memory.entity_by_tag     TO ferrosa_user;
GRANT MODIFY ON agent_memory.artifact_by_tag   TO ferrosa_user;
GRANT MODIFY ON agent_memory.tag_catalog       TO ferrosa_user;
GRANT MODIFY ON agent_memory.search_tag_backfill_status TO ferrosa_user;
GRANT MODIFY ON agent_memory.tool_usage_log    TO ferrosa_user;
GRANT MODIFY ON agent_memory.temporal_events   TO ferrosa_user;
GRANT MODIFY ON agent_memory.feedback_outcomes TO ferrosa_user;
GRANT MODIFY ON agent_memory.intentions        TO ferrosa_user;
GRANT MODIFY ON agent_memory.memo_cache        TO ferrosa_user;
GRANT MODIFY ON agent_memory.plan_state        TO ferrosa_user;
GRANT MODIFY ON agent_memory.trajectory_folds  TO ferrosa_user;
GRANT MODIFY ON agent_memory.audit_log         TO ferrosa_user;
GRANT MODIFY ON agent_memory.entity_warmth     TO ferrosa_user;
GRANT MODIFY ON agent_memory.rules_by_id       TO ferrosa_user;
GRANT MODIFY ON agent_memory.rules_by_family   TO ferrosa_user;
GRANT MODIFY ON agent_memory.rules_active_by_state TO ferrosa_user;
GRANT MODIFY ON agent_memory.derived_cache_by_query  TO ferrosa_user;
GRANT MODIFY ON agent_memory.derived_cache_by_pred   TO ferrosa_user;
GRANT MODIFY ON agent_memory.derived_cache_ttl_track TO ferrosa_user;
GRANT MODIFY ON agent_memory.derivation_provenance   TO ferrosa_user;
GRANT MODIFY ON agent_memory.confidence_scores       TO ferrosa_user;
GRANT MODIFY ON agent_memory.derived_keys_by_tenant  TO ferrosa_user;

-- Forget feature (v0.16): retraction audit/restore records + the forget
-- journal are application-owned and written by ferrosa_user via the forget
-- tool and its purge sweep.
GRANT MODIFY ON agent_memory.retraction    TO ferrosa_user;
GRANT MODIFY ON agent_memory.forget_journal TO ferrosa_user;

-- Remote knowledge sharing (migration 041): teacher/learner transfer tables.
-- All application-owned, written by ferrosa_user via the remote-memory tools
-- (teach/pull/import). Additive grants — additive to the forget feature above.
GRANT MODIFY ON agent_memory.memory_remotes      TO ferrosa_user;
GRANT MODIFY ON agent_memory.remote_policy_facts TO ferrosa_user;
GRANT MODIFY ON agent_memory.teaching_packets    TO ferrosa_user;
GRANT MODIFY ON agent_memory.teaching_items      TO ferrosa_user;
GRANT MODIFY ON agent_memory.remote_stubs        TO ferrosa_user;
GRANT MODIFY ON agent_memory.memory_provenance   TO ferrosa_user;
GRANT MODIFY ON agent_memory.memory_conflicts    TO ferrosa_user;
GRANT MODIFY ON agent_memory.memory_feedback     TO ferrosa_user;
GRANT MODIFY ON agent_memory.import_batches      TO ferrosa_user;

-- Lexical/document indexing: ferrosa_user writes these on the serving path
-- during document/context ingest (CqlStorage::context_segment_put /
-- document_chunk_put). Missing grants make document ingest fail under auth.
GRANT MODIFY ON agent_memory.context_segments        TO ferrosa_user;
GRANT MODIFY ON agent_memory.context_segment_terms   TO ferrosa_user;
GRANT MODIFY ON agent_memory.document_chunks         TO ferrosa_user;
GRANT MODIFY ON agent_memory.document_terms          TO ferrosa_user;
GRANT MODIFY ON agent_memory.document_phonetic_terms TO ferrosa_user;

-- Session task continuity (migration 039): written by the session-task tools
-- via CqlStorage on the runtime session.
GRANT MODIFY ON agent_memory.session_tasks_by_id      TO ferrosa_user;
GRANT MODIFY ON agent_memory.session_tasks_by_status  TO ferrosa_user;
GRANT MODIFY ON agent_memory.session_tasks_by_workspace TO ferrosa_user;
GRANT MODIFY ON agent_memory.session_task_events      TO ferrosa_user;
GRANT MODIFY ON agent_memory.session_task_focus_stack TO ferrosa_user;
GRANT MODIFY ON agent_memory.session_task_policies    TO ferrosa_user;
GRANT MODIFY ON agent_memory.session_task_aliases     TO ferrosa_user;

-- Alias + approval stores (CqlStorage::alias_put / approval_append).
GRANT MODIFY ON agent_memory.aliases_by_name     TO ferrosa_user;
GRANT MODIFY ON agent_memory.approvals_by_target TO ferrosa_user;

-- Type registry: seeded by the runtime ferrosa_user at MCP server STARTUP
-- (seed_sprint1_types), not by the migrate binary. Without these grants an
-- auth-enabled cold start logs `entity insert failed` as a non-fatal warn and
-- the type/edge registry silently never persists.
GRANT MODIFY ON agent_memory.entity_types TO ferrosa_user;
GRANT MODIFY ON agent_memory.edge_types   TO ferrosa_user;

-- Temporal edge stream (CqlStorage::temporal_edge_put). App-owned — NOT the
-- graph-engine edge tables listed below.
GRANT MODIFY ON agent_memory.temporal_edges TO ferrosa_user;

-- Consolidation, profile, retrieval-learning, and foresight tables are all
-- written by CqlStorage on the application serving path. Omitting these
-- grants makes an auth-enabled deployment fail only after a session reaches
-- the corresponding feature, rather than at migration time.
GRANT MODIFY ON agent_memory.consolidation_requests TO ferrosa_user;
GRANT MODIFY ON agent_memory.consolidation_runs     TO ferrosa_user;
GRANT MODIFY ON agent_memory.mem_scenes             TO ferrosa_user;
GRANT MODIFY ON agent_memory.mem_profiles           TO ferrosa_user;
GRANT MODIFY ON agent_memory.retrieval_traces       TO ferrosa_user;
GRANT MODIFY ON agent_memory.foresight_facts        TO ferrosa_user;

-- Control tables (migrations 051-052): server-owned cursor allocation, replay
-- log, and idempotent typed-command results.
GRANT MODIFY ON agent_memory.mobile_control_cursor_state TO ferrosa_user;
GRANT MODIFY ON agent_memory.mobile_control_events       TO ferrosa_user;
GRANT MODIFY ON agent_memory.mobile_control_commands     TO ferrosa_user;

-- Session archives (migration 053): a swiped-away session's raw tmux buffer is
-- written on the serving path, so the runtime role must be able to write it.
-- Without this an auth-enabled deployment fails on the first archive rather
-- than at migration time.
GRANT MODIFY ON agent_memory.session_archives TO ferrosa_user;

-- Knowledge tiers (migration 054): source provenance, alias and tier rules,
-- and human promotions. All four are written on the serving path -- ingest
-- records a source, and the permissions UI edits rules and promotions.
GRANT MODIFY ON agent_memory.entity_source   TO ferrosa_user;
GRANT MODIFY ON agent_memory.tier_root_alias TO ferrosa_user;
GRANT MODIFY ON agent_memory.tier_root_rule  TO ferrosa_user;
GRANT MODIFY ON agent_memory.tier_promotion  TO ferrosa_user;

-- Tier source projection (migration 055): ingest writes the by-root projection
-- alongside entity_source, so it needs the grant entity_source already has.
GRANT MODIFY ON agent_memory.entity_source_by_root TO ferrosa_user;

-- Knowledge items (migration 056): the item, its version history and the two
-- lookup projections are all written on the serving path when knowledge is
-- captured, revised or expired.
GRANT MODIFY ON agent_memory.knowledge_item      TO ferrosa_user;
GRANT MODIFY ON agent_memory.knowledge_version   TO ferrosa_user;
GRANT MODIFY ON agent_memory.knowledge_by_state  TO ferrosa_user;
GRANT MODIFY ON agent_memory.knowledge_by_expiry TO ferrosa_user;
-- Migration 80: every propose and decide moves the item's review row.
GRANT MODIFY ON agent_memory.knowledge_by_review TO ferrosa_user;
GRANT MODIFY ON agent_memory.knowledge_review_backfill_status TO ferrosa_user;
-- Migration 81: the GitHub watcher records a disagreement with a decision.
GRANT MODIFY ON agent_memory.knowledge_github_disagreement TO ferrosa_user;

-- Note-share trust (migrations 057, 060): entitlements are granted and revoked
-- by the runtime, each read bumps a counter, and every decision is audited.
GRANT MODIFY ON agent_memory.note_share_entitlements  TO ferrosa_user;
GRANT MODIFY ON agent_memory.note_share_read_counters TO ferrosa_user;
GRANT MODIFY ON agent_memory.note_share_audit         TO ferrosa_user;

-- Memory artifacts (migrations 061-064): content-addressed blobs, review and
-- approval records, links and tags, all written by the artifact view on the
-- serving path.
GRANT MODIFY ON agent_memory.artifact_blob     TO ferrosa_user;
GRANT MODIFY ON agent_memory.artifact_by_state TO ferrosa_user;
GRANT MODIFY ON agent_memory.artifact_link     TO ferrosa_user;
GRANT MODIFY ON agent_memory.artifact_tag      TO ferrosa_user;
GRANT MODIFY ON agent_memory.artifact_reviewer TO ferrosa_user;
GRANT MODIFY ON agent_memory.artifact_approval TO ferrosa_user;

-- Account-scoped launch blueprints (migration 067). The open-source build does
-- not write them. The grant stays so that existing databases do not change.
GRANT MODIFY ON agent_memory.account_blueprints TO ferrosa_user;

-- Application revisions (migration 069): the revision, the head pointer and the
-- tenant catalog. The open-source build does not write them. The grants stay so
-- that existing databases do not change.
GRANT MODIFY ON agent_memory.entity_proposals               TO ferrosa_user;
GRANT MODIFY ON agent_memory.application_revision_by_id    TO ferrosa_user;
GRANT MODIFY ON agent_memory.application_revision_head     TO ferrosa_user;
GRANT MODIFY ON agent_memory.application_catalog_by_tenant TO ferrosa_user;

-- Tenant registry (migration 073): every replica adopts its auth-file tenants
-- into the registry at startup as the runtime role. Without these grants adoption
-- fails on an auth-enabled deployment and no registered tenant gets a worker.
GRANT MODIFY ON agent_memory.tenant_registry          TO ferrosa_user;
GRANT MODIFY ON agent_memory.tenant_registry_adoption TO ferrosa_user;

-- Item locator (migration 075): every entity, chunk and segment insert on the
-- serving path writes its locator row, and the startup backfill records its
-- progress. Without these grants every ingest fails with Unauthorized.
GRANT MODIFY ON agent_memory.item_locator                 TO ferrosa_user;
GRANT MODIFY ON agent_memory.item_locator_backfill_status TO ferrosa_user;

-- Learner pack store (migration 077): p2p-receive stages a received pack,
-- flips the applied pointer with an LWT and removes dead staging, all as the
-- runtime role. Without these grants every received pack fails with
-- Unauthorized on an auth-enabled deployment.
GRANT MODIFY ON agent_memory.learner_pack_applied     TO ferrosa_user;
GRANT MODIFY ON agent_memory.learner_pack_stage       TO ferrosa_user;
GRANT MODIFY ON agent_memory.learner_pack_stage_chunk TO ferrosa_user;

-- Entity name index (migration 108): entity_put writes the name index as the runtime
-- role, and the startup backfill records its checkpoint as the runtime role.
-- Without these grants every entity write fails with Unauthorized on an
-- auth-enabled deployment.
GRANT MODIFY ON agent_memory.entity_name_index                 TO ferrosa_user;
GRANT MODIFY ON agent_memory.entity_name_index_backfill_status TO ferrosa_user;

-- graph-owned tables: NOT GRANTED to ferrosa_user on purpose.
