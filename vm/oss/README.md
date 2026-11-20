# Open-source stack eval VM

A Lima VM, `ferrosa-oss-eval`, that runs only the open-source Ferrosa stack,
built from local source, so evals can run against it before anything ships:

- **Ferrosa** (single node), from a Ferrosa checkout you point it at.
- **ferrosa-memory** (public tree): `ferrosa-memory-mcp` over HTTP, `fmem`,
  `ferrosa-memory-eval`.
- **Ollama** serving `nomic-embed-text-v2-moe` for embeddings: the repo's
  default provider and model, so semantic retrieval is real and the evals
  measure what a default install does. Pinned in `guest/provision.sh` (release
  asset SHA-256, model manifest digest). llama.cpp was tried first and dropped:
  it rejects input past the model's 512-token context, which the ingest path
  sends (forge t_5876f544).

Requirements: Apple Silicon macOS, `limactl` (2.x), `git`, `python3`.

## What runs where

| Service | Guest | Host |
|---|---|---|
| Ferrosa CQL | 127.0.0.1:9042 | 127.0.0.1:**29042** |
| Ferrosa web (`/readyz`, `/metrics`) | 127.0.0.1:9090 | 127.0.0.1:**29090** |
| ferrosa-memory-mcp (`/mcp`, `/healthz/ready`) | 127.0.0.1:18765 | 127.0.0.1:**53971** |
| Ollama embeddings | 127.0.0.1:11434 | not forwarded |
| Ferrosa graph 7474, Bolt 7687, SPARQL 8080, Postgres 5432 | guest loopback | not forwarded |

Every other guest port is explicitly not forwarded (`lima.yaml`), so the VM
cannot take a port from a Ferrosa or memory server already running on the host.

Services are systemd units in the guest, `Restart=always`:
`ferrosa-oss-db`, `ferrosa-oss-embed` (Ollama), `ferrosa-oss-memory`. State
lives under `/var/lib/ferrosa-oss-eval` (data, build targets, models, eval
runs); configs
under `/etc/ferrosa-oss-eval`; binaries in `/opt/ferrosa-oss-eval/bin`.

## Up and provision

```bash
vm/oss/up.sh --ferrosa-src /path/to/ferrosa      # or: make vm-oss-up FERROSA_SRC=...
```

1. Takes the ferrosa-memory tree for `--rev` (default `HEAD`) with `git archive`
   into `~/.cache/ferrosa-oss-eval/memory-<sha12>` and points `current` at it.
   In a checkout that carries the public exporter it is the public export of
   that commit instead, so the VM sees exactly what would be published.
   **Uncommitted changes are not built.**
2. Creates the VM on first run (8 CPU, 16 GiB, 120 GiB disk) with two read-only
   mounts: the Ferrosa checkout at `/src/ferrosa`, the export cache at
   `/src/exports`. Starts it if stopped.
3. Runs `guest/provision.sh` in the guest: apt packages, rustup (each repo's
   `rust-toolchain.toml` picks the toolchain), release builds into the guest's
   own target dirs, Ollama + model, configs, units, migrations (`migrate
   --replication-factor 1`, only while the keyspace does not exist: after that
   the server's startup migrations own the schema), tenant + HTTP credentials
   via the repo's own `ferrosa-memory provision-tenant`, then waits for every
   service to be ready.

Re-running converges: nothing is duplicated, and only services whose binary or
config changed restart. `--embeddings synthetic` swaps Ollama for the
deterministic synthetic provider. Do not provision while an eval run is in
progress: it refuses (provision-tenant would re-tenant the run's principals).

## Credentials

All generated inside the guest, under `/etc/ferrosa-oss-eval/secrets` (0700),
and never printed: the Ferrosa admin seed password, the memory server config
that holds it, the HTTP auth file (SHA-256 hashes), and `mcp-client.env`, the
one copy of the client password. A host client gets the Authorization value by
pipe, never on a terminal:

```bash
limactl shell ferrosa-oss-eval -- bash /src/exports/current/vm/oss/guest/client-auth.sh | your-client
```

## Health and smoke

```bash
vm/oss/smoke.sh       # or: make vm-oss-smoke
```

Checks Ferrosa `/readyz`, memory `/healthz/ready`, MCP `initialize` and
`tools/list`, then ingests a fact with a fresh marker and searches for it, all
through the host ports.

## Rebuild after a change

Commit the change (memory) or check it out (Ferrosa), then re-run `up.sh`. A
dirty Ferrosa tree is built as is and recorded as `<sha>-dirty`.

## Evals

```bash
vm/oss/run-evals.sh   # or: make vm-oss-evals
BRIGHT_SPLITS="biology economics psychology" BRIGHT_MAX_DOCS=2000 vm/oss/run-evals.sh
```

Runs, inside the guest, only what needs no paid API (`guest/run-evals.sh`
lists the knobs). Each MCP suite runs as its own principal with a fresh tenant
(`guest/eval-principal.py`), because over HTTP the server owns the session and
ignores a caller's `session_id`, so suites would otherwise see each other's
documents; the principals are removed, with a memory-server restart, when the
run ends. The suites: `run-official-evals.py --self-test`, `ferrosa-memory-eval
fixture-smoke` (in-process lexical and live MCP), BRIGHT-Pro on capped splits
(local BM25 baseline vs the live MCP server), MemoryBench (balanced) as an MCP
retrieval proxy, and the fusion-profile ablations. The corpora come from
Hugging Face (public datasets, no token). Reports stay in the guest under
`/var/lib/ferrosa-oss-eval/evals/runs/<stamp>/`; the summary is copied to
`vm/oss/results/<stamp>.md`. `RESULTS.md` records the latest numbers.

## Tear down

```bash
limactl stop ferrosa-oss-eval
limactl delete ferrosa-oss-eval          # this instance only
rm -rf ~/.cache/ferrosa-oss-eval          # the exported trees
```
