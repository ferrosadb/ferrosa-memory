-- Forget (Q-RET-01): a lease on the journal, and retract marks on the edges
-- and facts of a retracted item.
--
-- ## The journal lease
--
-- A confirm, a restore of one of its items and crash recovery can all work the
-- same journal, and a forget's writes span several tables, so no single
-- conditional write orders them. Whoever works the journal claims it first
-- and renews before each target.
--
-- lease_version: the fencing token. Every claim and renewal sets it to one
-- more than the value it read, conditionally on that value (`IF lease_version
-- = ?`), so of two claimants exactly one wins and an overtaken holder finds
-- out at its next renewal. It is an `int` because Ferrosa never matches an LWT
-- condition on a `timestamp` column (ferrosa t_07632c59).
--
-- lease_expires_at: when the holder's lease runs out. A claimer takes over
-- only once its own clock is past this plus a skew margin.
--
-- ## Retract marks
--
-- A retract no longer removes an item's edges and facts: it marks them with
-- its forget_id, and every reader skips a marked row. A restore removes the
-- marks, so the rows come back exactly as they were, every property and
-- timestamp included. Only a hard delete removes them.
--
-- An edge has one mark per endpoint, so when both ends of an edge are
-- retracted the edge stays hidden until both are restored:
--
--   typed_edges     src_retracted_by, dst_retracted_by
--   co_occurs_with  a_retracted_by,   b_retracted_by
--   mentioned_in    retracted_by      (a fold is never retracted)
--   supersedes      retracted_by      (both facts belong to one entity)
--   temporal_events retracted_by      (the item's facts)
--
-- The edge tables are graph-owned: the server writes their marks through the
-- graph API (`SET r.<mark>` / `REMOVE r.<mark>`), never through CQL.
--
-- Additive only: existing rows read null for every new column (no lease, no
-- mark, so visible). A binary without this migration never reads or writes
-- them; during a mixed-version deploy an old replica does not filter marked
-- rows, so it shows a retracted item's edges until it is upgraded.

ALTER TABLE agent_memory.forget_journal ADD lease_version int;
ALTER TABLE agent_memory.forget_journal ADD lease_expires_at timestamp;

ALTER TABLE agent_memory.typed_edges ADD src_retracted_by uuid;
ALTER TABLE agent_memory.typed_edges ADD dst_retracted_by uuid;
ALTER TABLE agent_memory.co_occurs_with ADD a_retracted_by uuid;
ALTER TABLE agent_memory.co_occurs_with ADD b_retracted_by uuid;
ALTER TABLE agent_memory.mentioned_in ADD retracted_by uuid;
ALTER TABLE agent_memory.supersedes ADD retracted_by uuid;
ALTER TABLE agent_memory.temporal_events ADD retracted_by uuid;
