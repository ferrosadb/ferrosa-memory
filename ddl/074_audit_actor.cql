-- The acting user on audit rows.
--
-- A service that writes on behalf of a user can name that user in a signed
-- assertion. These columns hold the user, their device, the actor kind and the
-- assertion's jti and issuer. The open-source build leaves them null.
--
-- Additive only: existing rows keep null actor columns, and tenant-principal
-- and stdio writes go on writing exactly the columns they wrote before.

ALTER TABLE agent_memory.audit_log ADD actor_sub text;
ALTER TABLE agent_memory.audit_log ADD actor_device text;
ALTER TABLE agent_memory.audit_log ADD actor_act text;
ALTER TABLE agent_memory.audit_log ADD assertion_jti uuid;
ALTER TABLE agent_memory.audit_log ADD assertion_iss text;
