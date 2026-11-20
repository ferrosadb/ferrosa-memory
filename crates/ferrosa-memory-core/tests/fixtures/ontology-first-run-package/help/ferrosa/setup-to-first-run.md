# Setup to first run

## Goal

Reach a verified first run for the Ferrosa Memory component without guessing
about deployment state.

## Facts to establish

1. The memory component has a configured endpoint and tenant binding.
2. The endpoint responds using the expected protocol and version.
3. A trusted health observation reports `healthy`.
4. A bounded read/write smoke test succeeds without exposing credential values.

## Guidance rules

- If configuration is missing, explain which non-secret fact is missing.
- If health is missing, ask the user to run the approved health check and return
  its result as a fact.
- If health is unhealthy, explain the observed failure and stop before proposing
  permission changes.
- Never print, store, or request a credential value in the ontology or model
  context. Refer only to a secret name or capability.
- Do not claim first-run success until a trusted runtime observation and smoke
  test support it.

## Evidence

Answers should cite the setup predicate, rule id, package version, and runtime
observation that supports them.
