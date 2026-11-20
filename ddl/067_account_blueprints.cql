-- Account-scoped launch blueprints.
--
-- A BLUEPRINT is a reusable launch configuration: an operator picks one,
-- changes options, and REALIZES it into something running. Realizing does not
-- consume it, so this table holds templates, never runs.
--
-- A blueprint is a GRAPH. It carries `nodes` and `edges`, per teams-wiring
-- D11: "a blueprint may realize to a team -- its nodes are exactly runtime +
-- harness + prompt + capabilities, which is what a blueprint already is. One
-- mechanism, whether it realizes one agent or several." A single-agent
-- blueprint is a one-node, zero-edge blueprint and is stored the same way.
-- The first real blueprint is `note-to-work-items`, the team that actually
-- ran: a `claude` summariser handing to a `codex` filer across one edge, which
-- a single flat runtime/harness pair could not have expressed.
--
-- WHY THIS IS A NEW KEY SHAPE AND NOT A REUSE OF (tenant_id, session_id)
--
-- Everything else this server stores partitions on (tenant_id, session_id):
-- memory belongs to a conversation on a machine. A blueprint does not. It
-- belongs to the ACCOUNT (teams-wiring D7), and a coordinator on ANY machine
-- pulls it to run it -- so keying it to the session that happened to author it
-- would make it invisible from the next machine, which is the exact failure
-- D7 rejects machine-scoped and phone-local definitions for.
--
-- So the partition key is the account alone. `account_id` is the gateway
-- account the control session authenticates as (`offer.account_id`, carried as
-- `TenantContext::tenant_id` on a control session) -- NOT the per-install
-- memory tenant that notes and search use. Those are different ids and the
-- listener holds both; a blueprint filed under the memory tenant would be
-- stored, reported as saved, and absent from every other machine on the
-- account.
--
-- Clustering on `blueprint_id` makes listing an account's blueprints ONE
-- partition read and a put a single-row upsert. A blueprint id is a stable
-- slug chosen by whoever authored it ("note-to-work-items"), not a uuid, so
-- the clustering order is the order the operator sees.
--
-- THIS SETS THE PATTERN THE TEAM GRAPH TABLES FOLLOW. The nodes and edges of
-- a team are account-scoped by the same argument, so they partition on the
-- account and cluster on their own identifier. This is the first table under
-- D7 and the shape is deliberate, not incidental.
--
-- WHY `nodes` AND `edges` ARE TEXT AND NOT TYPED CQL COLLECTIONS
--
-- They hold the JSON arrays verbatim, exactly as they arrived.
--
-- The names inside them -- a node's `runtime` and `harness`, each entry of its
-- `capabilities` -- are the coordinator's own `Runtime::name()`,
-- `Harness::name()` and `Capability::name()` spellings. The store must never
-- normalise one it does not know. Per D9 the coordinator's enum is canonical
-- and this is a projection of it, so any shape declared here can only ever be
-- older than the build that wrote the row: a blueprint written by a newer
-- build has to come back spelled exactly as it went in, and a typed CQL
-- collection of a closed shape is where that guarantee gets quietly lost --
-- not only an unknown NAME, but an unknown FIELD on a node, which a closed
-- shape drops just as silently.
--
-- Nothing needs to query inside the graph. The row is keyed by account and
-- blueprint id and is always read whole, so TEXT costs nothing that a typed
-- column would have bought.

CREATE TABLE IF NOT EXISTS agent_memory.account_blueprints (
    account_id    uuid,
    blueprint_id  text,
    title         text,
    summary       text,
    outcome       text,
    icon          text,
    stage         text,
    solution_kind text,
    nodes         text,
    edges         text,
    updated_at    timestamp,
    PRIMARY KEY ((account_id), blueprint_id)
) WITH CLUSTERING ORDER BY (blueprint_id ASC);
