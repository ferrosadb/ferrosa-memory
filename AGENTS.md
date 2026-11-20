# Agent Rules

## Schema Migrations

All schema changes must include a versioned migration. Never change a schema without bumping the migration version and registering the migration in order.

Migrations must be automatic, ordered, and data-preserving:

- A deployment at version `N` must be able to reach version `M` by applying every migration `N+1`, `N+2`, ... `M` in sequence.
- A migration must preserve, transform, or explicitly supersede legacy rows. It must not damage, silently drop, or orphan old data.
- If a primary-key or incompatible type change requires table recreation, use a staging/copy/swap migration with row-count verification and a recoverable failure mode.
- Startup migration logic must fail loud on schema drift or copy mismatch rather than continuing with a partially migrated schema.

## Tests That Need Something

Run tests with `cargo nextest run --workspace --all-features`; its default
profile is what CI runs. Plain `cargo test` also runs the tests below, and they
fail without their requirement.

- Never `#[ignore]` a test, skip it, or return early when its environment is
  missing.
- A test that needs something the default run cannot provide goes in a module
  named for the requirement: `needs_cluster`, `needs_auth_node`,
  `needs_loopback_net`, `needs_tmux`, `needs_object_store`, `needs_db_restart`,
  `needs_embed_server`, or `slow`. Each has a profile in `.config/nextest.toml`
  that runs exactly its tests (`cargo nextest run --profile needs_loopback_net`).
- Without its requirement, the test FAILS naming the missing variable
  (`TestClusterConfig::from_env_or_panic` for the test cluster).
- CI runs the default and `needs_loopback_net` profiles. The others need a
  Ferrosa cluster or another service; run them locally against one.

## Graph Boundary

Ferrosa Memory is a client of Ferrosa graph APIs, not an owner of graph backing-table encodings.

- Serving-path graph mutations must go through the graph client / public graph API path (`GraphClient` behind `ReconnectingStorage`), not raw CQL writes to graph-owned tables.
- Direct CQL remains acceptable for app-owned Ferrosa Memory tables such as entities, temporal events, context segments, feedback, and configuration registries.
- If a graph API cannot express a needed mutation or traversal, file/fix the Ferrosa graph issue instead of adding a local backing-table workaround.
- Maintenance tools that intentionally repair graph backing rows must be documented as maintenance-only and must not become runtime serving paths.
