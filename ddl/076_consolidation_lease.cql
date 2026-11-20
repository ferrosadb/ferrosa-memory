-- Consolidation: remember a write that landed during a run, version the
-- lease so a takeover cannot win against a renewal, and anchor warmth decay
-- so two overlapping runs decay once.
--
-- generation / claimed_generation: every write bumps `generation` with one
-- compare-and-set on the state and generation it read; a claim records the
-- generation its run covers in `claimed_generation`. Completion closes the
-- row only while the two are equal; otherwise a write may postdate what the
-- run read, and the row goes back to `pending`. A write used to reopen only a
-- `completed`/`failed` request, so one that arrived mid-run was never
-- consolidated unless another write came later.
--
-- lease_version: bumped by every claim and renewal. A takeover compares-and-
-- sets on the version it read, so a renewal that lands between the claimer's
-- read and its CAS makes the CAS fail. Keyed on attempt_count alone, a
-- renewal changed nothing the CAS looked at.
--
-- entity_warmth.decayed_at: when a decay pass last decayed the row. Decay
-- used to be measured from last_accessed_at alone, so every pass re-applied
-- the whole idle period and two runs of one session decayed it twice. The
-- next pass now measures from max(last_accessed_at, decayed_at).
--
-- Additive only: existing rows read null (generation and claimed generation
-- both null, so equal: no rerun; no version yet, which a CAS on
-- `lease_version = null` matches; never decayed, so decay is
-- measured from the last access exactly as before). A binary without this
-- migration never reads or writes these columns, so old and new replicas can
-- share the tables mid-deploy. During that window an old replica's decay pass
-- does not stamp decayed_at, so a new replica's next pass can re-apply the
-- interval the old one decayed: the pre-migration over-decay, bounded to the
-- deploy. Likewise a write by an old replica does not bump the generation, and
-- an old holder's completion does not check it, so in that window a mid-run
-- write can go unconsolidated exactly as it did before this migration.

ALTER TABLE agent_memory.consolidation_requests ADD generation int;
ALTER TABLE agent_memory.consolidation_requests ADD claimed_generation int;
ALTER TABLE agent_memory.consolidation_requests ADD lease_version int;
ALTER TABLE agent_memory.entity_warmth ADD decayed_at timestamp;
