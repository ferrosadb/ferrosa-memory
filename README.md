# Ferrosa Memory

[![MCP Toplist](https://mcptoplist.com/badge/pulsemcp%2Fferrosa-memory.svg)](https://mcptoplist.com/server/pulsemcp%2Fferrosa-memory)

Ferrosa Memory is durable working memory for AI agents. It turns one-off agent
sessions into a long-running, searchable knowledge system: plans survive restarts,
important facts keep their history, documents become retrievable by meaning, and
future sessions can pick up work without rebuilding the same context from scratch.

It runs as an [MCP](https://modelcontextprotocol.io/) server backed by Ferrosa DB.
Agents call normal MCP tools; Ferrosa Memory handles storage, retrieval,
consolidation, and governance behind those tools.

## Community and support

Join the [Ferrosa Discord](https://discord.gg/BTpKMp9HRM) to discuss deployments,
ask questions, and report issues with the community and maintainers.

## Why it exists

Most agent workflows still behave like disposable chat windows. When the process
ends, the useful context disappears with it:

- subagents recompute work that already happened;
- plans and decisions get buried in transcripts;
- entities discovered in one session are invisible to the next;
- retrieval returns loose fragments instead of the surrounding project frame;
- stale deadlines and superseded facts keep polluting prompts.

Ferrosa Memory fixes that by giving agents a typed memory plane instead of a pile
of logs. It stores facts, plans, folds, documents, graph edges, skills, feedback,
and future constraints as first-class records that can be searched, explained,
aged out, superseded, or deleted.

## What it gives agents

- **Context that survives restarts** — restore the active workspace, branch,
  entities, plan state, and recent decisions at session start.
- **Less repeated work** — memoize sub-call results by content hash and reuse
  previously computed answers.
- **Long-running plans** — keep hierarchical plan nodes in storage and retrieve
  only the relevant path when work resumes.
- **Entity-aware recall** — track people, projects, files, concepts, and links
  with phonetic deduplication and graph traversal.
- **Temporal memory** — store timestamped facts with supersession so “latest
  valid answer” beats stale context.
- **Time-bounded foresight** — represent future constraints with
  `valid_from`/`valid_until`, then automatically stop surfacing them after they
  expire.
- **Document recall** — ingest documents as document, section, and chunk records
  with BM25, vector, phonetic, and graph-based candidate generation.
- **Whole folders** — `fmem monitor ~/notes` keeps the notes, code and logs in a
  folder searchable, and follows edits, renames and deletions.
- **Consolidated scenes** — background consolidation folds clusters of related
  entities into coherent retrievable scenes, then expands them back to member
  entities during recall.
- **Retrieval feedback** — record traces, abstentions, judge results, and user
  feedback for offline tuning and regression detection.
- **Modern MCP draft support** — shared HTTP clients can discover capabilities,
  read task resources, and subscribe to workspace task updates with the
  `2026-07-28` per-request protocol.
- **Operational controls** — tenant isolation, audit trails, reversible
  forgetting, rule governance, and fail-loud health checks.

## How it works

Ferrosa Memory is a thin product layer over Ferrosa's public data interfaces. MCP
clients talk to Ferrosa Memory; Ferrosa Memory decides which memory tool is being
used, authenticates the request, writes app-owned memory records through CQL,
and uses Ferrosa graph/query interfaces for graph-owned data.

```mermaid
%%{init: {'theme':'dark','themeVariables':{'primaryColor':'#16161f','primaryTextColor':'#e8e8ed','primaryBorderColor':'#e2725b','lineColor':'#9494a3','secondaryColor':'#1c1c28','tertiaryColor':'#111118','clusterBkg':'#111118','clusterBorder':'#1e1e2a','edgeLabelBackground':'#111118','nodeTextColor':'#e8e8ed'}}}%%
graph TD
    subgraph Clients
        CC[Claude Code]
        CA[Claude.ai]
        TP[Third-party MCP clients]
    end

    subgraph MCP["Ferrosa Memory MCP server"]
        TR[Tool router]
        AT[Auth and tenant scope]
        MEM[Memory tools]
        DAT[Datalog engine]
        CU[Compression and upkeep]
    end

    subgraph DB["Ferrosa DB"]
        APP[App-owned memory tables]
        IDX["BM25 · Vector · Phonetic · B-tree"]
        GRAPH["Graph interfaces"]
        ST["NVMe → S3 → Glacier"]
    end

    CC -->|stdio| TR
    CA -->|HTTP+SSE| TR
    TP -->|HTTP+SSE| TR
    TR --> AT
    AT --> MEM
    MEM -->|direct CQL for memory records| APP
    MEM -->|graph reads/writes| GRAPH
    DAT -->|local inference over memory data| MEM
    CU -->|compression and background consolidation| MEM
    APP --- IDX
    GRAPH --- IDX
    APP --- ST
    GRAPH --- ST
```

The key boundary is ownership, not syntax. Direct CQL is correct for tables owned
by Ferrosa Memory, such as entities, folds, context segments, temporal facts,
feedback, configuration, and retrieval traces. Graph-owned backing tables are not
a public API; graph reads and writes go through graph interfaces.

| Surface | Contract |
|---------|----------|
| App-owned memory tables | Direct CQL is allowed. Ferrosa Memory owns the schema and migrations. |
| Graph reads and writes | Use graph interfaces, not direct mutation of graph backing tables such as `typed_edges`, `folded_into`, `mentioned_in`, `co_occurs_with`, or `supersedes`. |
| Datalog tools | Local Ferrosa Memory inference over Ferrosa-backed graph and app data. It is not a Ferrosa wire-protocol contract. |

That keeps the product honest: Ferrosa Memory uses Ferrosa instead of cloning
Ferrosa behavior locally. If a public Ferrosa interface cannot express a needed
operation, the fix belongs in Ferrosa's public graph/query surface rather than in
a private backing-table workaround.

## Keep folders in memory

```sh
fmem monitor ~/notes          # shows where the text goes, asks, and reads it
fmem monitor list             # state, counts, and what was skipped and why
fmem monitor remove 1         # deletes what is stored; the files stay
```

Everything readable in the folder is then found by `search`, with its file and
lines. A running memory server reads files as they are added, edited, renamed and
deleted. Hidden and ignored files, build output and files that hold secrets are
skipped, and passwords and keys that are recognized elsewhere are removed before
text is stored. The text goes to your database and your embedding server.

See [Keep folders in memory](docs/folder-monitor.md) for what is read, what happens
on edit and delete, forgetting, and how to stop.

## Search review and tuning

Use `fmem search "rust" --review` to inspect and rate results. At the review
prompt, `+ 1` marks result 1 useful, `- 2` marks result 2 irrelevant, and `0 3`
marks result 3 neutral. `show 1` displays the full result. `apply` saves the
ratings and reruns the search; `rerun` discards pending ratings and searches
again. `q` or end of input exits without saving pending ratings. Feedback names
the search's query ID, so another attached agent's search cannot redirect it.

Search settings live on the MCP server and apply to every attached agent:

```sh
fmem tune show
fmem tune set skill_min_relevance=60% skill_limit=2
fmem tune set fusion.document_bm25_weight=4
```

Changes take effect immediately and are persisted to the server's existing
configuration file. A server without a writable config path refuses a persistent
edit. Inside review, use `tune skill_limit=2` or another `NAME=VALUE` setting to
save and rerun. Set a fusion weight to `null` to restore its profile default.

The first save moves four tables, `[judge]`, `[search]`, `[retrieval]` and
`[forget]`, into a block at the end of the file marked `ferrosa-memory managed`.
From then on, edit those four tables inside that block and nowhere else in the
file: a table that appears twice stops the server from starting. Stop the server
before you edit them, or restart it right after, because a running server writes
its own values back on the next save. Blocks written by earlier releases are
marked `do not edit by hand`; you can edit those in the same way.

Default searches reserve one skill whose relevance is strictly above 60%, with
its description included. Both values are tunable; `skill_limit=0` disables the
reservation. Relevance is a bounded heuristic, not a calibrated probability:
an explicit whole-name match scores 100%, while other matches use the existing
skill signals capped at 100%. Skill reservation respects result limits, category
filters, and session-only scope. Explicit retrieval-leg/profile selections stay
isolated for comparison. Per-search `--skill-limit` and
`--skill-min-relevance 75%` overrides leave server defaults unchanged.

## Tools

The default `tools/list` is a smaller tier of the full catalog, for agent
token economy. Catalog discovery
is paginated at complete tool boundaries and every caller-visible result is
capped at 16,384 UTF-8 bytes. `include_all: true` remains a paginated
compatibility mode.

`all_tools` keeps its public name and defaults to compact entries. Search in
place with `{"query":"graph"}`, filter with `{"categories":["graph"]}`, or
fetch a full schema with `{"names":["search"]}`. When `has_more` is true, send
the returned `hint.next_arguments` unchanged; it includes the opaque,
catalog-versioned cursor. Final pages include a named-schema lookup hint, and a
stale cursor returns current version plus safe restart arguments.

| Group | Tools | Purpose |
|-------|-------|---------|
| Context and folds | `ingest_context_segments`, `search_context_segments`, `get_context_window`, `start_fold`, `append_to_fold`, `complete_fold`, `retrieve_fold_context` | Store raw context windows and fold long trajectories into retrievable summaries |
| Memo and plans | `check_memo_cache`, `store_memo_result`, `write_plan_node`, `get_plan_context`, `update_plan_node` | Cache sub-call results and maintain hierarchical plan state |
| Core memory | `smart_ingest`, `upsert_entity`, `batch_ingest`, `ingest_entities`, `retrieve_entities`, `list_entities`, `hybrid_search`, `count_entities_by_type` | Ingest, retrieve, and structured-filter entities; semantic + lexical + phonetic + graph search |
| Graph / edges | `create_edge`, `batch_create_edges`, `batch_update_edges`, `batch_delete_edges`, `explore_connections`, `find_memory_chain` | Build and traverse the knowledge graph |
| Temporal | `write_temporal_fact`, `get_temporal_chain`, `set_foresight` | Timestamped facts with supersession tracking; `set_foresight` declares time-bounded facts (`valid_from`/`valid_until`) surfaced only while valid |
| Skills | `ingest_skill`, `invoke_skill`, `verify_skill`, `retrieve_skills_for_context` | Skill lifecycle: ingest, invoke, verify, retrieve |
| Intentions | `set_intention`, `check_intentions`, `complete_intention`, `list_intentions`, `snooze_intention` | Prospective memory — deferred actions triggered by topic, file pattern, duration, or context |
| Batch ops | `batch_update_entities`, `batch_delete_entities`, `delete_session` | Bulk entity updates, deletions, and scoped cleanup |
| Knowledge plane | `run_consolidation`, `enrich_entities`, `importance_score`, `predict_needed`, `spread_activation`, `find_duplicates`, `recursive_explore`, `query_derived`, `evaluate`, `list_derived_cache` | Consolidation, scoring, associative recall, recursive search, derived-fact access, and read-only evaluation of caller-supplied Datalog rules |
| Governance | `manage_rules`, `manage_claims`, `manage_approvals`, `manage_aliases`, `explain_derived`, `get_effective_rule_set`, `promote_predicate`, `promote_memory`, `demote_memory` | Rule governance, claims, approvals, explanations, and memory promotion |
| Folders | `folders` | List the folders kept in memory with their state, counts and skipped files. Only `fmem monitor` can add one |
| Maintenance | `get_stats`, `migration_status`, `record_outcome`, `ensure_parent_tag` | Health stats, schema status, strategy feedback, and tag hierarchy |
| Management | `describe` | Read-only, management-safe self-description (contract `ferrosa-memory.system.describe.v1`): identity, runtime/store health, redacted config, live ferrosa cluster info, summary statistics, schema drift, capabilities, and management actions |
| Forgetting | `forget`, `restore_forgotten` | Candidate-confirmed forgetting: propose candidates (with blast radius) → confirm to retract (reversible, audited, restorable) or hard-delete; `restore_forgotten` reverses a retraction |

## MCP draft support

Shared HTTP deployments support the MCP draft per-request protocol version `2026-07-28` for modern clients. The supported surface includes `server/discover`, tools, prompts, task resources, and task-resource subscriptions over Server-Sent Events.

Use this when a client wants to discover capabilities without a legacy `initialize` session, read active task resources directly, or subscribe to workspace task updates for multi-agent coordination. See the [protocol guide](docs/mcp-draft-support.md), [compatibility matrix](docs/mcp-compatibility.md), and [demo runbook](docs/mcp-draft-demo.md) for the implemented claim boundary and reproducible evidence.
### Entity Scope Defaults

`list_entities`, `get_stats` (and its `stats` alias), and
`count_entities_by_type` are tenant-wide by default. Supply both
`scope: "session"` and `session_id` to scope a read to one session.
Passing `session_id` alone does not change the read scope.

## Recall quality

Beyond raw storage, ferrosa-memory actively improves what comes back from a search. Most
of this is automatic — a background **dream cycle** runs on a periodic tick (default every
~20 s when there is new data) and builds the structures below for free. See
[`docs/recall-quality.md`](docs/recall-quality.md) for the full guide.

**Time-bounded foresight** — declare a fact that only holds for a window; search filters
it out automatically once it expires (or before it starts):

```jsonc
set_foresight { "content": "Code freeze on main until the 0.17 cut",
                "valid_until": "2026-07-01T00:00:00Z" }
// A later hybrid_search for "freeze" surfaces it (result_type: "foresight") only
// while valid; set valid_until in the past and it is dropped before fusion.
```

**Consolidation scenes** — when 3+ related entities cluster, consolidation folds them into
a durable *scene* (a coherent unit with a member-centroid embedding). A search that matches
the scene returns it **and expands to its member entities** — including members that didn't
match the query on their own — so you recall the whole cluster, not loose fragments. Scenes
match both lexically and **semantically** (cosine vs. the centroid).

**Workspace profiles** — each consolidated session gets a compact profile (active entities,
repo/branch/task context) that `hybrid_search` injects as always-on context, so every query
starts with the session's frame.

**Retrieval traces** — every search durably records its query, candidate sources, and
results, enabling offline tuning of fusion weights and regression detection.

Measured impact of the recall-quality controller on the evaluation corpus: precision
**0.40 → 1.00**, context clutter **0.75 → 0.00**, accepted tokens **840 → 210** (≈4× leaner),
with recall held at **1.00**.

## Skills

The [`skills/`](skills/) directory ships portable agent **skills** (slash-command
playbooks). The installer does not install them; copy them into your agent skill
directory from a checkout (`~/.claude/skills/` for Claude Code), as
[`skills/README.md`](skills/README.md) describes:

```sh
cp -R skills/* ~/.claude/skills/
```

- `/memory-session-start` — restore context (`check_intentions` + `hybrid_search`) at session start
- `/set-foresight` — declare a time-bounded fact
- `/consolidate-wrapup` — force a consolidation pass at the end of a session
- `/defer`, `/whats-next`, `/roadmap`, `/forge` — capture, surface and work follow-up items on the [`forge`](https://github.com/ferrosadb/forge) companion task board

Set `FERROSA_MEMORY_CAPTURE=off` in the hook environment, or create a `NO_CAPTURE` file in
the hook directory (`~/.config/ferrosa-memory/hooks`), to stop the hooks from recording turns.

See [`skills/README.md`](skills/README.md).

## Install

This repository is the open-source Ferrosa Memory, and this is how to install
it: a prebuilt binary from this repository's releases, or a
[build from source](#build-and-run-from-source). Both give you the same code.

```sh
curl -fsSL https://raw.githubusercontent.com/ferrosadb/ferrosa-memory/main/scripts/install.sh | bash
```

That installs the open-source build — the `ferrosa-memory-mcp` server and the
`fmem` CLI, compiled from this repository at the release's tag — from a
checksum-verified release tarball into `~/.ferrosa-memory`, writes a config
template, and prints exactly which files to edit to connect your MCP services.
Nothing else is installed.

Supported: macOS (Apple silicon and Intel) and Linux (x86_64 and aarch64; the
binaries are static musl, so they run on glibc systems too). The tarballs are
this repository's [release assets](https://github.com/ferrosadb/ferrosa-memory/releases),
built and published by `.github/workflows/release.yml` from a commit on `main`
that passed CI. Pin a version or move the install root with `FERROSA_MEMORY_VERSION`
and `FERROSA_MEMORY_PREFIX`. Build from source instead? See
[Build and run from source](#build-and-run-from-source) below.

**You also need a Ferrosa database.** Ferrosa Memory stores everything in one,
and the config template points at `localhost:9042`. The installer does not
install it. To run one locally:

```sh
curl -fsSL https://www.ferrosa.ai/install.sh | bash -s -- --service --no-password
```

`--service` starts the database now and at every login. Without it the installer
asks, and pressing Enter leaves no database running. `--no-password` keeps the
default `ferrosa_admin` password, which the memory config also uses. To change it,
change both.

That installer has no Intel macOS build; on an Intel Mac, point
`contact_points` at a Ferrosa instance on another machine.

### Configure your MCP services

**1. Point the memory server at your database**, in
`~/.ferrosa-memory/config/ferrosa-memory.toml`:

```toml
[ferrosa]
contact_points = ["localhost:9042"]   # your Ferrosa instance
keyspace = "agent_memory"
```

**2. Connect your agents.** This adds memory to Claude Code and Codex. It shows
each change, asks first, and keeps a copy of every file it changes:

```sh
~/.ferrosa-memory/bin/fmem harness setup
```

Or add the server yourself. Your agent starts it, so there is nothing to run.

Claude Code (`.mcp.json` in the project, or `~/.claude.json`):

```json
{"mcpServers": {"ferrosa-memory": {
  "command": "/Users/you/.ferrosa-memory/bin/ferrosa-memory-mcp",
  "env": {"FERROSA_MEMORY_CONFIG": "/Users/you/.ferrosa-memory/config/ferrosa-memory.toml"}}}}
```

Codex (`~/.codex/config.toml`):

```toml
[mcp_servers.ferrosa-memory]
command = "/Users/you/.ferrosa-memory/bin/ferrosa-memory-mcp"
env = { FERROSA_MEMORY_CONFIG = "/Users/you/.ferrosa-memory/config/ferrosa-memory.toml" }
```

Any other MCP client: run the binary with `FERROSA_MEMORY_CONFIG` set and
speak MCP over stdio — or serve HTTP (see [Configuration](#configuration)).

**3. Check it**, with the database running:

```sh
~/.ferrosa-memory/bin/fmem doctor
```

`fmem doctor` starts the server the way your agent does and reads from it, so it
also catches a database that is down or misconfigured. Hooks and skills are
optional, and it says which are installed. It exits 0 when memory works, 1 when
something is broken, and 2 when it could not run.

**Your tenant.** Memories are stored under a tenant id. The server creates a
random one on its first start and saves it next to the config, as
`ferrosa-memory.tenant-id`. Back that file up with the config: without it a new
start begins with an empty memory. To choose the id yourself, set
`tenant_id` under `[server]`. A server that uses HTTP takes the tenant from
each user's entry in the auth file instead, so to keep existing memories when you
move to HTTP, use the saved id there.

**Models are optional.** The installer does not install one. Without a model,
search matches by words, sound and graph links. An embedding server adds search by
meaning, and a judge model reorders the results. The template expects both from
[Ollama](https://ollama.com) on this machine:

```sh
ollama pull nomic-embed-text-v2-moe    # search by meaning
ollama pull qwen2.5-coder:7b           # reordering
```

To use other servers, change `[embeddings]` and `[judge]` in the config. To turn
reordering off, set `enabled = false` under `[judge]`. If `fmem tune set` has
saved the file, `[judge]` is in the [managed block](#search-review-and-tuning) at
the end.

**Logs** go to `~/.ferrosa-memory/logs/`. Set `FERROSA_MEMORY_DEBUG_LOG_DIR` to
move them.

### Uninstall

1. Remove the `ferrosa-memory` entry from your agent: `mcpServers` in
   `~/.claude.json` or `.mcp.json`, and `[mcp_servers.ferrosa-memory]` in
   `~/.codex/config.toml`.
2. Delete `~/.ferrosa-memory`. If you may come back, keep
   `~/.ferrosa-memory/config/`: it holds the tenant id your memories are stored
   under.

Your memories stay in the database, in the `agent_memory` keyspace.

For an auth-protected shared HTTP deployment, the installer puts the published
templates in `~/.ferrosa-memory/share/`, so no source checkout is needed. It
does not generate an auth file. Copy `ferrosa-memory-http.toml` and
`http-auth.toml` into `~/.ferrosa-memory/config/`, set `server.auth_file` to the
copied `http-auth.toml`, and replace its seeded principals: their passwords are
published in the template.

## Configuration

See [`examples/ferrosa-memory.toml`](examples/ferrosa-memory.toml) for all options. Key sections:

| Section | Controls |
|---------|----------|
| `[server]` | Transport (stdio/http), port, log level |
| `[ferrosa]` | CQL contact points, keyspace, replication, consistency, seeded Ferrosa credentials |
| `[graph]` | Public graph endpoint location and Ferrosa graph credentials |
| `[datalog]` | Local ferrosa-memory Datalog engine limits and cache behavior |
| `[memory]` | TTL, compression threshold, confidence gate, memo limits |
| `[retrieval]` | Default result count for retrieval tools when `k`/`limit` is omitted |
| `[eval]` | Eval harness settings such as BRIGHT-Pro/MemoryBench `retrieval_k` |
| `[embeddings]` | Provider (Ollama/OpenAI), model, dimensions |
| `[monitor]` | Whether this server reads the folders added with `fmem monitor` |
| `[security]` | Audit log, anomaly detection, sigma threshold |
| `[routing]` | Guideline version, feedback export schedule |

After `fmem tune set` has saved settings, `[judge]`, `[search]`, `[retrieval]`
and `[forget]` are in the [managed block](#search-review-and-tuning) at the end
of the file. Edit them there, then restart the server.

Current local defaults:

- Live retrieval keeps `[retrieval].default_limit = 10` so ordinary agent turns do not overfill context. Agents or users can lower it at runtime with the `config` MCP tool when token use is too high.
- Semantic retrieval uses Ollama `nomic-embed-text-v2-moe` with 768-dimensional embeddings when Ollama is available. If the embedding provider is absent, the server logs a warning and continues with lexical, phonetic, graph, and exact lookup behavior.
- The live LLM judge/reranker is enabled by default with local Ollama `qwen2.5-coder:7b`. If that model or endpoint is unavailable, retrieval still returns the fused baseline results and reports the judge failure in rerank diagnostics; set `[judge].enabled = false` to opt out explicitly.

## 0.13 Long-Recall Evaluation Profile

The best-known BRIGHT-Pro support-doc-closed MCP slice profile as of the 0.13 preview is:

```text
retrieval_k=25
candidate_limit=50
fusion_profile=all
query_decomposition=llm
query_task=bright_pro
query_variant_limit=5
query_embed_variants=true
chunk_expansion=none
rerank=false
```

On the 200-document biology support-closed slice, that measured:

| Metric | Score |
|--------|-------|
| alpha_nDCG | 0.816 |
| NDCG | 0.799 |
| aspect_recall | 0.940 |
| recall | 0.796 |

Use the helper scripts to reproduce and extend the runs:

```sh
# Deterministic harness self-test
scripts/run-official-evals.sh --self-test

# Fusion/decomposition ablations against an already-ingested MCP slice
FMEM_EVAL_QUERY_DECOMPOSITION=llm \
FMEM_EVAL_QUERY_EMBED_VARIANTS=true \
scripts/run-fusion-ablations.sh

# Start a resumable full-corpus BRIGHT-Pro MCP ingest with heartbeat files
scripts/start-bright-pro-full-load.sh
```

Full-corpus BRIGHT-Pro currently contains hundreds of thousands of support documents. The loader writes `heartbeat.json`, `progress.json`, and `load.log` under `diagnostics/eval-runs/...` so overnight runs can be checked without attaching to the process.

For shared deployments, use:

- [`examples/ferrosa-memory-http.toml`](examples/ferrosa-memory-http.toml) for the HTTP server
- [`examples/http-auth.toml`](examples/http-auth.toml) for the shared multi-tenant principal mapping
- [`examples/http-auth-single-tenant.toml`](examples/http-auth-single-tenant.toml) to preserve source-checkout data when changing one local tenant from stdio to HTTP
- [`examples/http-auth-multi-tenant.toml`](examples/http-auth-multi-tenant.toml) for an alternate shared tenant mapping after each tenant is seeded or migrated

Shared HTTP mode requires:

- `server.require_tls = true`
- `server.cert_path` and `server.key_path`
- `server.auth_file`
- no `server.tenant_id` fallback

`http-auth.toml` currently stores lowercase SHA-256 password digests. `viz` is disabled by default for the shared HTTP template; if you enable it under HTTP mode, set `[viz].tenant_id` and keep it on the loopback-only listener.

## Project Structure

```
crates/
  ferrosa-memory-core/   Shared library, storage abstractions, tool handlers, HTTP/viz
  ferrosa-memory-mcp/    MCP server binary
  fmem-cli/              The `fmem` command-line client
  ferrosa-memory-batch/  Nightly routing guideline job
  ferrosa-memory-eval/   Evaluation runner and scenarios
model-servers/           Optional model servers that you build and run yourself
ddl/                     CQL schema definitions
examples/                Config file templates
skills/                  Portable agent skills (copy into your agent skill directory)
docs/                    Guides (folder-monitor.md, recall-quality.md), brand assets, operations
scripts/                 install.sh (the curl installer), its test, the release tarball stager
```

## Security

The design addresses threats identified by MCPShield, MemoryGraft, and the LLM Agent Memory privacy paper:

- **Tenant isolation** — all queries scoped by `tenant_id` from auth context, never client-supplied
- **Memory poisoning defense** — confidence gating, retrieval anomaly detection (>3σ), append-only audit log
- **Injection prevention** — all CQL/Cypher queries use parameterized prepared statements
- **Privacy** — raw trajectories compressed and archived to Glacier within 30 days; cascade delete per session
- **No agent approval** — an agent can submit a rule or a claim through the MCP tools, but a tool call can never approve one; only an approval recorded for a person authorizes it
- **Optional two-person rule** — with `enhanced_security_mode` on (`[security] enhanced_security_mode = true` in the config, or `FERROSA_MEMORY_ENHANCED_SECURITY_MODE=1`/`true` in the environment; either one turns it on), a rule or claim authorizes only after approvals by two different people of the same artifact kind, reference, and reviewed version, each with a required review note. The mode is read once at startup and logged with its source; changing it requires a restart, and disabling it does not cancel approvals recorded while it was on. The same person approving twice is refused with `duplicate_device_approval`, and artifacts waiting for their second approval stay unauthorized — fail closed. This build has no command to approve a rule or claim yet.

## Research Foundation

The design is grounded in recent work on recursive language models, agent memory architectures, and MCP security:

- **RLM / SRLM** — memoization requirement, program selection as primary performance driver
- **ReCAP** — structured plan re-injection with linear depth scaling
- **Context-Folding** — branch-and-collapse with 10x context reduction
- **Zep** — temporal knowledge graphs outperform static RAG by 18.5%
- **MIRIX** — six memory types needed for real-world agent workloads
- **ACON** — failure-pair datasets for guideline refinement
- **MCPShield / MemoryGraft** — MCP trust model, memory poisoning attacks

## Development

### Build and run from source

You need `rustup` (it installs the toolchain `rust-toolchain.toml` pins), a C
compiler, `cmake` and `perl` (OpenSSL and aws-lc are compiled from source), and
a Ferrosa database to point at (see [Install](#install)).

```sh
git clone https://github.com/ferrosadb/ferrosa-memory.git
cd ferrosa-memory
cargo build --release -p ferrosa-memory-mcp -p fmem-cli

# The server reads --config <path>, then FERROSA_MEMORY_CONFIG, then
# ./ferrosa-memory.toml, then ../config/ferrosa-memory.toml when it is installed
# in a bin/ directory, then ~/.ferrosa/config/ferrosa-memory.toml, then
# ~/.config/ferrosa/memory.toml.
mkdir -p ~/.config/ferrosa
install -m 600 config/ferrosa-memory.example.toml ~/.config/ferrosa/memory.toml   # it holds a password
$EDITOR ~/.config/ferrosa/memory.toml      # [ferrosa] contact_points

target/release/ferrosa-memory-mcp --version
target/release/ferrosa-memory-mcp          # serves MCP over stdio
target/release/fmem doctor
```

Point your agent's MCP config at `target/release/ferrosa-memory-mcp`, as in
[Configure your MCP services](#configure-your-mcp-services).

### Checks

```sh
# Format, lint, test
cargo fmt
cargo clippy --workspace -- -D warnings
cargo nextest run --workspace --all-features   # default profile; see CONTRIBUTING.md

# Coverage
cargo llvm-cov --workspace

# Docs
cargo doc --workspace --no-deps
```

CI runs on every PR: format, clippy, build, test + coverage (80% gate), complexity analysis, and doc generation.

## Contributing

Contributions welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for the development
workflow and what we accept. By contributing, you agree to the
[Code of Conduct](CODE_OF_CONDUCT.md).

Security issues should be reported privately — see [SECURITY.md](SECURITY.md).

## License

Ferrosa Memory is licensed under the Apache License, Version 2.0.
See [LICENSE](LICENSE) and [NOTICE](NOTICE) for details.

Copyright 2026 Ferrosa, Inc.
