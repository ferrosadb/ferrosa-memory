# ferrosa-memory-core

`ferrosa-memory-core` owns the Ferrosa Memory storage abstraction, MCP tool
dispatch, CQL-backed application tables, and HTTP/workbench handlers. The MCP
binary supplies transport and connection lifecycle around this crate.

Optional retrieval judging reports the effective `enabled` state for each
request, including a request override of the configured default. `applied`
remains false when the provider is unavailable or no judging occurs. Disabled
requests make no provider connection, and request overrides never modify the
stored judge configuration. Provider/model labels identify configuration; they
do not establish availability or successful application.

Application diagnostic files default to 10 MiB per file and five files,
including the active file: at most 50 MiB per service stream. Retention removes
archives older than seven days at startup and rollover, and rotates active
files when their size limit or a UTC day boundary is reached. These are policy
defaults, not measured healthy traffic baselines. Override them with
`FERROSA_DIAGNOSTIC_LOG_MAX_FILE_BYTES`, `FERROSA_DIAGNOSTIC_LOG_MAX_FILES`, and
`FERROSA_DIAGNOSTIC_LOG_MAX_AGE_SECS`. Invalid limits fail explicitly and use
stderr; the installer independently bounds that physical sink.

The application file is the canonical tracing stream when it opens successfully;
ordinary tracing payload is then omitted from stderr. Startup notices and direct
stderr remain distinct, and MCP stdout stays reserved for protocol messages.
Legacy daily files share the same retention budget; oversized legacy diagnostic
files are discarded on startup rather than retained above the declared cap.

## Graph HTTPS CA trust

For a graph endpoint signed by a private CA, configure its PEM CA file separately
from CQL's `ferrosa.tls_ca_path`:

```toml
[graph]
http_url = "https://cluster.example:17474"
tls_ca_path = "/etc/ferrosa/cluster-ca.pem"
```

The MCP server and its `reconcile-dangling-edges` maintenance tool add these CA
certificates to reqwest's normal roots. Certificate and hostname verification
remain enabled. Missing, unreadable, empty, or invalid configured CA files reject
graph client construction before graph IO; errors omit the path and file
contents. Omitting `graph.tls_ca_path` preserves the existing trust behavior.
`GraphClient::from_config_with_ca` and `connect_with_ca` accept an optional path;
existing `GraphConfig` literals and constructors remain supported. Basic auth and
the CQL-configured graph keyspace are unchanged.

## Entity Scope Contract

`list_entities`, `get_stats` (including the `stats` alias), and
`count_entities_by_type` use the same entity scope defaults:

| Request | `list_entities` | `get_stats` / `stats` | `count_entities_by_type` |
| --- | --- | --- | --- |
| Omit `session_id` | Tenant-wide listing (`scope: "all"`) | Tenant-wide stats (`scope: "tenant"`) | Tenant-wide histogram (`scope: "tenant"`) |
| Supply `session_id` | That session | That session | That session |

`list_entities` honors an explicit `scope` or `include_cross_session` override;
without either, an explicit `session_id` selects session scope. The two count
tools report `session_id: null` for their tenant-wide default and the supplied
UUID for session-scoped results.

The storage layer must aggregate tenant-wide type counts from paged CQL rows
using the minimal `entity_type` and `state` projection. Do not materialize all
tenant rows merely to build a histogram.

See [`../../specs/implemented/feat-count-entities-by-type.md`](../../specs/implemented/feat-count-entities-by-type.md)
for the detailed response contract and invariants.

## Entity Type Enum Contract

The `ingest` and `upsert_entity` tool schemas build their `entity_type` enum
from the type registry, not from a hardcoded list: `tool_definitions(entity_types)`
is called with `CqlStorage::default_entity_types()` as the fallback and with
`CqlStorage::load_entity_types()` as the live source. A type that is written by
the serving path but absent from that enum is unselectable by a caller even
though storage accepts it — the schema and the storage layer disagree silently.

A committed note materializes as an entity of `entity_type: "note"`, written by
whichever process commits the note through this crate's storage API. Because of
the rule above, `note`
MUST be a member of `default_entity_types()` and seeded into `ddl/019_type_registry.cql`;
otherwise a note is stored but not discoverable by type through `ingest`/`upsert_entity`.
Notes are written at `EntityScope::Global` under the caller's memory tenant, so a
tenant-scoped search finds them. The pin is
`dispatch::tool_schemas::tests::ingest_entity_type_enum_offers_the_note_type`, which
asserts the built enum contains `"note"`; keep it in step with the registry whenever a
serving-path type is added.

## Approval Authorization Contract

Rules and claims authorize through the approval log
(`approvals_by_target`), and the runtime loads only what a person approved
from a controller device. Two modes, decided once at startup:

- **Default (single-approver, never regressed).** The newest decision for the
  artifact decides. One approval from a different controller device than the
  submitter activates the artifact.
- **Enhanced security mode** (`[security] enhanced_security_mode = true`, or
  `FERROSA_MEMORY_ENHANCED_SECURITY_MODE` in the environment; the env var
  wins). A rule or claim authorizes only after TWO distinct approvals of the
  same artifact kind, reference and reviewed version, from two different
  approver devices, each with a required review note. The same device
  approving twice is refused (`duplicate_device_approval`). While the second
  approval is pending the artifact stays unauthorized and its claim stays
  `proposed` — fail closed, matching the checked evaluator.

Every decision is ledgered with the reviewer (the gateway-vouched controller
device), its review note, and — since migration 70 — the reviewed version.
Legacy rows without a reviewed version authorize in default mode as they
always did and never compose into a two-person approval. Disabling enhanced
mode does not retroactively cancel artifacts approved while it was on.

The mode is read once per process (`install_enhanced_security_mode`, called by
both server binaries at startup) and logged with its source; changing it is an
operator action that requires a restart.

## Fulltext Search Availability Contract

Native `fts_match` search backs four search legs (`entity_content_fts`,
`entity_phonetic`/entity name, `context_bm25`, `document_bm25`). One
`fulltext_guard` breaker is shared by all four.

The shared breaker is deliberate. The recall hook gives a search a hard 8 s
budget, so a breaker per leg would make the search that *discovers* an outage pay
one deadline per leg before any of them opens. Keeping it safe is the deadline's
job, not the breaker's:

| Budget | Value | Applies to | Purpose |
| --- | --- | --- | --- |
| `QUERY_DEADLINE` | 4 s | `entity_content_fts`, `entity_phonetic`, `context_bm25` | stop paying for an index that is NOT answering |
| `DOCUMENT_QUERY_DEADLINE` | 9 s | `document_bm25` | same, sized to its slower healthy cost |
| `PROBE_DEADLINE` | 30 s | the single recovery probe | tell "slow" from "dead" |

Each leg's deadline must sit ABOVE that leg's healthy serving band, measured live
on this cluster: `entity_phonetic` ~0.4 s, `entity_content_fts` ~1–2.7 s,
`document_bm25` ~5.3 s even when it matches nothing (a slow `ALLOW FILTERING` FTS
shape over `document_chunks`). A single deadline below `document_bm25`'s healthy
cost skips it on every search; one above it, applied to the fast legs, blows the
recall hook's budget for the legs that run before it. Hence one deadline per leg.
The engine's own wait for a remote replica's fulltext answer is 3 s
(`BULK_READ_TIMEOUT` in ferrosa-cluster `coordinate_fulltext_search`), which is
why a 3 s deadline here was inside the band and tripped on ordinary queries.

The recovery probe is the one place that must be patient enough to tell "slow"
from "dead", so its budget sits well above the worst observed end-to-end fulltext
latency. It costs at most one slow request per cooldown; every other search in
that window is skipped immediately.

Invariants that must hold:

- A genuinely hung engine still stops the probe at `PROBE_DEADLINE`, still opens
  the breaker, and still backs off — the guard must never become a no-op.
- The search that discovers an outage pays the deadline ONCE, not once per leg
  (the shared breaker's reason for existing).
- A fast error (missing/rejected index) still passes through and opens nothing.
- A skipped leg is never silent: it surfaces as `retrieval_notes`.

See [`src/fulltext_guard.rs`](src/fulltext_guard.rs) for the implementation and
its unit tests.

### Source-ordered conversation retrieval

`ingest_conversation` imports a bounded page with original source identities,
roles, timestamps and order, and verifies native entities/indexes and both temporal
link directions before acknowledging readiness. The caller serializes writers per
conversation; partial failures require exact same-page replay, not a transaction
claim. `context` validates the anchor and returns whole neighboring source records
within its count/token bounds, with explicit truncation and continuation flags.

Search and initialization guidance use canonical public tool names while dispatch
retains legacy aliases. Structured context hints identify validated source anchors.
Subset clients must use only their exposed capabilities; optional discovery and
workflows are conditional. Empty or partial retrieval never establishes that a
fact does not exist. Judge requests preserve the resolved conversation affinity
and configured sampling controls across the pool HTTP boundary.
