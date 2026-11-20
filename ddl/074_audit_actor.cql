-- The acting user on audit rows (enterprise memory tenants, phase M2).
--
-- A gateway request is authenticated as the gateway, but it acts for a user
-- named in a signed assertion. Every write it makes appends one audit_log row
-- carrying that user, their device, the actor kind and the assertion's jti and
-- issuer, so a compromised or buggy gateway leaves a signed trail.
--
-- Additive only: existing rows keep null actor columns, and tenant-principal
-- and stdio writes go on writing exactly the columns they wrote before.

ALTER TABLE agent_memory.audit_log ADD actor_sub text;
ALTER TABLE agent_memory.audit_log ADD actor_device text;
ALTER TABLE agent_memory.audit_log ADD actor_act text;
ALTER TABLE agent_memory.audit_log ADD assertion_jti uuid;
ALTER TABLE agent_memory.audit_log ADD assertion_iss text;
