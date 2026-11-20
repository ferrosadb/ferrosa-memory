# ferrosa-memory

Ferrosa Memory: a Rust MCP server exposing Ferrosa DB as typed, durable memory
for LLM agents (storage, search, ingest, consolidation, tiers, Datalog), plus
peer-to-peer memory sharing.

## What this repository contains

The public workspace is seven crates:

| Crate | Purpose |
|-------|---------|
| `ferrosa-memory-core` | Storage, search, ingest, consolidation, authorization decisions |
| `ferrosa-memory-mcp` | The MCP server |
| `fmem-cli` | The `fmem` command-line client |
| `ferrosa-memory-p2p` | Peer-to-peer sharing: packs, pack crypto, peer sessions, signaling |
| `ferrosa-peer-path` | The WebRTC data-channel transport and its packet budget |
| `ferrosa-memory-batch` | Batch ingest |
| `ferrosa-memory-eval` | Evaluation harness |

Other processes can extend a running memory by registering capabilities with
it at runtime. Nothing in this workspace depends on them at compile time, and
every authorization decision stays in this repository. `fmem <name>` runs an
`fmem-<name>` helper found beside `fmem` or on `PATH`, and fails loudly when
none exists.

## Stack

- Rust (Tokio async runtime)
- No Python in the server; all algorithms are in Rust (see ADR-001, ADR-002)

## Agent Rules

Follow [AGENTS.md](AGENTS.md). In particular, every schema change must include
an ordered, versioned, automatic, data-preserving migration. Migrations must
support upgrading from version `N` to `M` by applying `N+1`, `N+2`, ... `M` in
sequence, and must never silently drop, damage, or orphan legacy data.

## Architecture

See [specs/](specs/) for architecture specs, DSM analysis, threat model and
FMEA.

## No Workarounds for Ferrosa Bugs

This project is a test program for the Ferrosa database. Never build
workarounds, fallback logic, or compatibility shims here for missing or broken
Ferrosa functionality. If the database has a bug, report it against
[ferrosadb/ferrosa](https://github.com/ferrosadb/ferrosa) and fix it there.

Serving-path graph writes must use Ferrosa's graph API through `GraphClient` /
`ReconnectingStorage`. Do not add direct CQL writes to graph-owned backing
tables such as `typed_edges`, `folded_into`, `mentioned_in`, `co_occurs_with`,
or `supersedes` to make tests pass. Direct CQL is only appropriate for
app-owned Ferrosa Memory tables.

## Contributing

Report bugs and propose changes through
[GitHub issues](https://github.com/ferrosadb/ferrosa-memory/issues) and pull
requests. See [CONTRIBUTING.md](CONTRIBUTING.md) for the local gate, which
mirrors `.github/workflows/ci.yml`.

## Related Projects

- [ferrosadb/ferrosa](https://github.com/ferrosadb/ferrosa): the database
  engine.
- [ferrosadb/forge](https://github.com/ferrosadb/forge): the CLI/MCP companion
  tool (`ingest` for codebase/docs to memory, plus code analysis).
