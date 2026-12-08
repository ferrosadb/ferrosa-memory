-- Two-person approval (U45, D10): each approval is pinned to the exact
-- version of the artifact the person reviewed, so two-person authorization
-- composes only approvals that agree on kind, reference AND version. Legacy
-- rows keep NULL, authorize in default mode as they always did, and never
-- compose into a two-person approval because what they reviewed is unknown.
-- Additive: no existing column or row is changed or dropped.
ALTER TABLE agent_memory.approvals_by_target ADD reviewed_version bigint;
