# Ferrosa + Ferrosa Memory Onboarding Harness

This file is designed to be pasted or loaded into an LLM with an **"onboard me"** command. It gives Hermes, Claude, Codex, or another coding-agent harness a structured setup flow for a new user who wants to run Ferrosa Database and Ferrosa Memory locally, configure agent integrations, and verify that memory tools work.

## Onboard-me command

Use this prompt with an LLM agent:

```text
onboard me using ONBOARDING.md
```

The agent must read this file, ask the questions in Phase 0, then execute only the steps that match the user's machine, preferred runtime, and agent harness. The agent must not assume credentials, ports, or data paths.

---

## Agent rules for this onboarding

1. **Ask first, then act.** Ask the Phase 0 questions before running setup commands.
2. **Do not delete data.** Never run `rm -rf`, `git clean`, or any other data cleanup unless the user explicitly asks for destructive reset.
3. **Prefer public repos.** Clone from the public repositories unless the user gives alternate remotes.
4. **Keep secrets out of chat.** Ask users to set API keys and passwords in environment/config files; do not ask them to paste secrets into the conversation.
5. **Verify each layer.** Source checkout, build, database, HTTP health, MCP tools, and agent harness integration each need separate verification.
6. **Record decisions.** If the harness supports memory/notes, save only stable decisions: install directory, ports, and selected agent integrations.
7. **Check which database and tenant you are reading before diagnosing missing data.** Memories live in the database the config's `contact_points` name, under one tenant id. A different node, or a different tenant id, looks exactly like an empty memory. Confirm both before searching for or restoring data.
8. **Preserve schema migration order and data.** Follow `AGENTS.md`: every schema change needs an ordered version bump and an automatic migration. A database at version `N` must upgrade to version `M` by applying every migration in sequence, and migrations must preserve or transform old rows rather than dropping, damaging, or orphaning them.

---

## Phase 0 — Questions to ask the user

Ask these before setup:

1. **Operating system:** macOS, Linux, or WSL2?
2. **Install type:** the prebuilt release, or a source checkout?
3. **Transport:** stdio (each agent starts its own server) or HTTP (one server that several agents share, and what the hooks in Phase 12 need)?
4. **Source directory, for a source checkout:** where should the repos live? Default: `~/src`.
5. **Ferrosa database:** is one already running, and at what address? If not, Phase 3 installs one on this machine.
6. **Embedding layer:** should semantic/vector search use local Nomic embeddings via Ollama? If skipped, lexical/phonetic search still works but semantic recall will be degraded.
7. **Ports:** are these available?
   - MCP over HTTP: `18765`
   - Viz, if enabled: `18766`
   - Ferrosa CQL: `9042`
   - Ferrosa graph: `7474` (HTTP) and `7687` (Bolt)
8. **Agent harnesses to configure:** Hermes, Claude Desktop/Claude Code, Codex, or all three?
9. **Should the setup use local default credentials for a single-user dev stack?** If no, pause and ask the user to provide their preferred auth policy out-of-band.
10. **Should the agent build from source now, or only write setup commands for the user to run?**

If the user is unsure, recommend:

```text
The prebuilt release over HTTP with a local single-node database, Nomic embeddings enabled when semantic search quality matters, and hooks installed for the harness you use most first.
```

---

## Phase 1 — Quick install or source checkout

Choose one setup path. Do not mix the quick install with a source checkout unless the user explicitly wants both.

### Quick install

This file onboards the open-source Ferrosa Memory, installed from this repository's releases or built from its source.

Use the installer for the fastest single-user setup on a machine without an existing checkout. It installs the prebuilt open-source `ferrosa-memory-mcp` server and the `fmem` CLI from this repository's latest release into `~/.ferrosa-memory`, writes a config template at `~/.ferrosa-memory/config/ferrosa-memory.toml` (an existing one is kept), and prints the MCP configuration for Claude Code, Codex and any stdio client:

```bash
curl -fsSL https://raw.githubusercontent.com/ferrosadb/ferrosa-memory/main/scripts/install.sh | bash
```

That is all it installs. It takes no flags; `FERROSA_MEMORY_VERSION` pins a release and `FERROSA_MEMORY_PREFIX` moves the install root. It does **not** install:

- **the Ferrosa database** the config points at (`localhost:9042`). Install it first with `curl -fsSL https://www.ferrosa.ai/install.sh | bash`;
- **the LLM-harness hooks** (session-start / recall / turn-finalization) or the **skills**. Those come from a source checkout: see the next section;
- **the Nomic embedding model**. Pull it yourself when the user chose Nomic embeddings.

> Note: there are **two** scripts named `setup.sh`. The hosted `https://www.ferrosa.ai/setup.sh` installs only the **Ferrosa database** binary. The repo-local `./setup.sh` (below) is the **contributor** harness installer and exists only inside a source checkout.

### Source checkout setup

If the user already cloned `ferrosa-memory`, use the repo-local setup script from that checkout — the right path for contributors, local development, and anyone following instructions from inside the repository. It builds the MCP binary by default, installs/restarts the macOS LaunchAgent when available, writes Codex/Claude/Hermes/Pi hook wrappers, patches supported harness config files (or drops the Pi extension), and verifies the default MCP tool list includes `ingest`:

```bash
cd ~/src/ferrosa-memory
./setup.sh --harness auto
```

The compact tool list should also include `edge` and `turn_chain`; use `all_tools` when a harness needs the full catalog.

Common variants:

```bash
./setup.sh --harness all --skip-service
./setup.sh --harness codex --skip-build --skip-service
./setup.sh --harness auto --no-apply-config
```

**Linux source checkouts:** native service auto-install is macOS-only here, so
`setup.sh` does not start a server on Linux. Start `ferrosa-memory-mcp` yourself
(or install `systemd/ferrosa-memory.service` as a `--user` unit), then install
hooks without the health gate:

```bash
# start the server first (foreground example), then in another shell:
./setup.sh --harness auto --skip-service --no-verify
```

**Auth-protected HTTP endpoint:** pass credentials so hook installation isn't
refused (the installer fails loud, exit 3, when the endpoint needs auth and none
is supplied):

```bash
./setup.sh --harness auto --mcp-url https://host:18765/mcp \
  --mcp-user ferrosa_user --mcp-password "$FERROSA_MEMORY_MCP_PASSWORD"
```

Clone, or update an existing clone:

```bash
mkdir -p ~/src
git clone https://github.com/ferrosadb/ferrosa-memory.git ~/src/ferrosa-memory
# If it already exists:
git -C ~/src/ferrosa-memory fetch --all --prune
```

Verification:

```bash
git -C ~/src/ferrosa-memory remote -v
git -C ~/src/ferrosa-memory status --short --branch
```

---

## Phase 2 — Prerequisites

The quick install needs only `curl`. A source checkout needs the rest. Check tools:

```bash
rustc --version
cargo --version
git --version
curl --version
python3 --version
```

Install missing prerequisites with the OS package manager. Do not invent one-size-fits-all install commands; ask the user which package manager they use.

---

## Phase 3 — Install the binaries

Run Ferrosa Database and Ferrosa Memory directly from their prebuilt binaries. The database installer puts the database under `~/.ferrosa`, and `scripts/install.sh` puts Ferrosa Memory under `~/.ferrosa-memory`.

```bash
~/.ferrosa/bin/ferrosa --version
~/.ferrosa-memory/bin/ferrosa-memory-mcp --version
```

If they are not installed yet, install both:

```bash
curl -fsSL https://www.ferrosa.ai/install.sh | bash -s -- --service --no-password
curl -fsSL https://raw.githubusercontent.com/ferrosadb/ferrosa-memory/main/scripts/install.sh | bash
```

For a source checkout, run `cargo build --release -p ferrosa-memory-mcp -p fmem-cli` in it and use `target/release/` in place of `~/.ferrosa-memory/bin/` below.

---

## Phase 4 — Check the database

`--service` starts the database now and at every login, listening for CQL on `localhost:9042`. Confirm it accepts connections before going further:

```bash
nc -z -w 2 127.0.0.1 9042 && echo "cql: listening"
```

To use a Ferrosa node on another machine, skip the local install and put its address in `contact_points` in Phase 5.

---

## Phase 5 — Configure Ferrosa Memory

The installer wrote `~/.ferrosa-memory/config/ferrosa-memory.toml`, which serves stdio against `localhost:9042`. If the user chose stdio, check its `contact_points`, connect the agents with `~/.ferrosa-memory/bin/fmem harness setup`, run `~/.ferrosa-memory/bin/fmem doctor`, and go to Phase 7. Phases 6 and 8 to 12 are for HTTP.

For HTTP, create an auth file. It maps each user to the tenant their memories are stored under:

```bash
cp ~/.ferrosa-memory/share/http-auth-single-tenant.toml ~/.ferrosa-memory/config/http-auth.toml
chmod 600 ~/.ferrosa-memory/config/http-auth.toml
```

Edit the copy. Replace `tenant_id`: use the id in `~/.ferrosa-memory/config/ferrosa-memory.tenant-id` if this memory already ran over stdio, or a new one from `uuidgen`. Replace the seeded `ferrosa_user` password, which is published in the template; the file explains how to make the digest. The examples below use the seeded user name and password, so substitute your own.

Then change the `[server]` section of `~/.ferrosa-memory/config/ferrosa-memory.toml`:

```toml
[server]
transport = "http"
bind_addr = "127.0.0.1"      # loopback only, so TLS is not required
http_port = 18765
auth_file = "/Users/you/.ferrosa-memory/config/http-auth.toml"
# no tenant_id here: with HTTP the tenant comes from the auth file
```

A server that other machines reach needs TLS: start from `~/.ferrosa-memory/share/ferrosa-memory-http.toml` instead.

The graph viewer is off by default. To turn it on, set `enabled = true`, `port = 18766` and `tenant_id` under `[viz]`. It has no authentication and binds to loopback only.

Do not commit the auth file or put its password in the conversation.

---

## Phase 6 — Start Ferrosa Memory

In the foreground:

```bash
~/.ferrosa-memory/bin/ferrosa-memory-mcp
```

To run it as a service on Linux, use `systemd/ferrosa-memory.service` from a source checkout as a `--user` unit. On macOS, `./setup.sh --config ~/.ferrosa-memory/config/ferrosa-memory.toml` in a source checkout installs a LaunchAgent.

Expected local endpoints:

```text
Ferrosa Memory MCP JSON-RPC: http://127.0.0.1:18765/mcp
Ferrosa Memory viz:          http://127.0.0.1:18766/viz   (only when enabled)
Ferrosa CQL:                 127.0.0.1:9042
```

Health checks:

```bash
curl -fsS http://127.0.0.1:18765/healthz/live && echo
curl -fsS http://127.0.0.1:18765/healthz/ready && echo
# only when viz is enabled:
curl -fsS http://127.0.0.1:18766/viz | head -c 64 && echo
```

---

## Phase 7 — Configure optional Nomic embeddings

Ferrosa Memory can still operate without an embedding model. Lexical content search, phonetic matching, direct ID lookup, and graph traversal remain available; semantic ANN ranking and context-segment semantic search are unavailable until an embedding provider can generate vectors.

Recommended local option:

```bash
ollama pull nomic-embed-text-v2-moe
ollama list | grep nomic-embed-text-v2-moe
```

Then configure Ferrosa Memory's embedding provider according to the repository config examples. Verify with a semantic query that should match paraphrased evidence, not only exact keywords.

If the user declines embeddings, record this clearly in the onboarding summary:

```text
Nomic embeddings disabled; lexical content retrieval verified; semantic ANN ranking unavailable. Use lexical/phonetic examples for initial verification.
```

---

## Phase 8 — Smoke-test MCP tools

Use HTTP JSON-RPC if the agent harness has no native MCP client yet:

```bash
curl -sS -u ferrosa_user:ferrosa_user \
  -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}' \
  http://127.0.0.1:18765/mcp
```

Then call a read-only tool such as stats if exposed:

```bash
curl -sS -u ferrosa_user:ferrosa_user \
  -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"get_stats","arguments":{}}}' \
  http://127.0.0.1:18765/mcp
```

Success criteria:

- `/healthz/live` returns `ok`.
- `/healthz/ready` returns `ready`.
- `/viz` returns HTML, when viz is enabled.
- `tools/list` includes memory tools.
- Compact `tools/list` includes `edge` for typed edge creation and `turn_chain` for captured-turn traversal.
- `get_stats` returns JSON, not a timeout.

---

## Phase 9 — Configure Hermes

If Hermes is selected, configure Ferrosa Memory as an MCP server. Prefer non-interactive config edits for repeatable onboarding; use `hermes mcp add` only when an interactive wizard is acceptable.

Ask the user where Hermes config lives if not default. Default:

```text
~/.hermes/config.yaml
```

MCP server shape:

```yaml
mcp_servers:
  ferrosa-memory:
    url: "http://127.0.0.1:18765/mcp"
    transport: "http"
    headers:
      Authorization: "Basic <base64 ferrosa_user:ferrosa_user>"
```

Safer approach: put credentials in the harness' secret store or environment and reference them according to the harness' supported config format.

Verify:

```bash
hermes mcp list
hermes mcp test ferrosa-memory
```

In a new Hermes session:

```text
/reload-mcp
Use the ferrosa-memory get_stats tool and tell me whether memory is healthy.
```

Recommended Hermes skills to install or load for this repo family:

```text
ferrosa-memory-ops
llm-context-evaluation
repo-workflow
test-driven-development
subagent-driven-development
systematic-debugging
```

If using fmem-backed skills, verify the skill list is non-empty after MCP is healthy. Do not cache an empty skill list during an outage.

---

## Phase 10 — Configure Claude

For Claude Desktop or Claude Code, use the harness' MCP configuration mechanism to add the same HTTP MCP endpoint:

```json
{
  "mcpServers": {
    "ferrosa-memory": {
      "type": "http",
      "url": "http://127.0.0.1:18765/mcp",
      "headers": {
        "Authorization": "Basic <base64 ferrosa_user:ferrosa_user>"
      }
    }
  }
}
```

If the Claude harness does not support HTTP MCP directly, run a local stdio bridge only if the repository provides one or the user approves installing one.

Verify in Claude:

```text
List available MCP tools for ferrosa-memory, then call get_stats.
```

---

## Phase 11 — Configure Codex

For Codex or Codex-like agent harnesses, add Ferrosa Memory as an MCP HTTP server using the harness-specific MCP config file.

Generic server entry:

```json
{
  "name": "ferrosa-memory",
  "transport": "http",
  "url": "http://127.0.0.1:18765/mcp",
  "headers": {
    "Authorization": "Basic <base64 ferrosa_user:ferrosa_user>"
  }
}
```

Verify in Codex:

```text
Use the ferrosa-memory MCP server to call get_stats, then retrieve entities for query "Ferrosa Memory".
```

If the harness cannot attach MCP servers, keep the HTTP JSON-RPC smoke commands as the fallback.

---

## Phase 12 — Install agent hooks

Run the hook installer after MCP health checks pass. A Claude or Hermes agent can run this step directly from the repository checkout:

```bash
python3 scripts/install-agent-hooks.py --harness auto --verify
```

For a full source-checkout setup, prefer the top-level wrapper:

```bash
./setup.sh --harness auto
```

The installer detects local Codex, Claude, and Hermes harnesses. It writes wrapper scripts and a manifest under:

```text
~/.config/ferrosa-memory/hooks/
```

Generated wrappers:

```text
<harness>-session-start.sh
<harness>-recall.sh
<harness>-ingest-turn.sh
```

The session-start wrapper calls `configure` once with harness session metadata so the MCP server creates and stores the active Ferrosa Memory `session_id`. Agents should not generate or remember Ferrosa Memory UUIDs in prompts. The recall wrapper calls `check_intentions` and `hybrid_search` with the current working directory. The ingest wrapper asks Ferrosa Memory for the active session and stores:

- a durable `turn` entity with `cwd`, `workspace`, and `working_directory` attributes;
- automatic temporal `next_turn` and `previous_turn` links between successive captured turns in the same session, queryable through `turn_chain`;
- deterministic context segments through `ctx_ingest`, including user, assistant, and tool artifacts when the harness payload exposes them;
- session, turn, harness, and cwd metadata so later retrieval and reranking can prefer knowledge learned in the same repo.

This is the intended session-memory loop:

1. Session-start hook establishes the active Ferrosa Memory session mechanically.
2. Pre-turn recall injects relevant memories for the active working directory.
3. Turn-end capture stores the trajectory and surrounding context.
4. Search/rerank uses cwd/workspace metadata and later `feedback`/`outcome` signals to adjust future rankings.
5. The agent should call `feedback` with `+1`/`-1` item feedback after retrieval, and call `outcome` for broader task success/failure when it can identify the relevant entity IDs.

Default endpoint:

```text
http://127.0.0.1:18765/mcp
```

Override it when needed:

```bash
python3 scripts/install-agent-hooks.py \
  --harness auto \
  --mcp-url http://127.0.0.1:18765/mcp \
  --verify
```

If the MCP endpoint requires auth, edit `~/.config/ferrosa-memory/hooks/env` or export one of these before the harness starts:

```bash
export FERROSA_MEMORY_MCP_USER='ferrosa_user'
export FERROSA_MEMORY_MCP_PASSWORD='ferrosa_user'
# or:
export FERROSA_MEMORY_AUTH_HEADER='Basic <base64 user:password>'
```

Harness config behavior:

- Claude Code: patches `~/.claude/settings.json` with `SessionStart`, `UserPromptSubmit`, `Stop`, `SubagentStop`, and `PreCompact` hooks, with a timestamped backup.
- Hermes: patches `~/.hermes/config.yaml` only when the existing `hooks` block is empty, adding session-start, recall, and turn-finalization hooks with a timestamped backup.
- Codex: patches `~/.codex/hooks.json` with `SessionStart`, `UserPromptSubmit`, `Stop`, `SubagentStop`, and `PreCompact` hooks when that file is available or can be created, with a timestamped backup when modifying an existing file.

For a config-only dry run that still refreshes wrapper scripts but does not patch harness config files:

```bash
python3 scripts/install-agent-hooks.py --harness auto --dry-run --no-apply-config --verify
```

Manual merge snippets are always written:

```text
~/.config/ferrosa-memory/hooks/claude-settings-snippet.json
~/.config/ferrosa-memory/hooks/hermes-hooks-snippet.yaml
~/.config/ferrosa-memory/hooks/codex-hooks-snippet.json
```

Hook environment knobs live in:

```text
~/.config/ferrosa-memory/hooks/env
```

Important defaults:

```bash
export FERROSA_MEMORY_HOOK_TIMEOUT=${FERROSA_MEMORY_HOOK_TIMEOUT:-8}
export FERROSA_MEMORY_HOOK_SEARCH_LIMIT=${FERROSA_MEMORY_HOOK_SEARCH_LIMIT:-5}
export FERROSA_MEMORY_HOOK_CAPTURE_SEGMENTS=${FERROSA_MEMORY_HOOK_CAPTURE_SEGMENTS:-true}
export FERROSA_MEMORY_HOOK_EMBED_MISSING=${FERROSA_MEMORY_HOOK_EMBED_MISSING:-false}
```

The hook installer configures supported harness hook timeouts at 10 seconds by default. The hook script remains best-effort and exits zero on recoverable failures, but a local override can still lower or raise `FERROSA_MEMORY_HOOK_TIMEOUT`.

Hook safety rules:

- Hooks are best-effort and exit zero after logging failures to stderr.
- Hooks must not block session shutdown on long consolidation jobs.
- Hooks must not ingest secrets or full environment dumps.
- Hooks must be idempotent and safe to retry.
- Keep `FERROSA_MEMORY_HOOK_EMBED_MISSING=false` until an embedding provider is configured. Set it to `true` for higher semantic recall once Nomic/Ollama or another provider is healthy.

---

## Phase 13 — First useful memory examples

Once the stack and MCP client work, run these examples.

### Create an entity

```json
{
  "tool": "ingest",
  "arguments": {
    "entity_name": "Ferrosa Memory onboarding",
    "entity_type": "concept",
    "content": "Ferrosa Memory is configured as a local MCP memory service for this agent harness. Content verification token: c7lexicalsentinel."
  }
}
```

### Retrieve it

```json
{
  "tool": "hybrid_search",
  "arguments": {
    "query": "c7lexicalsentinel"
  }
}
```

`c7lexicalsentinel` appears only in the entity content, not its name. A result
therefore proves content retrieval rather than entity-name matching. On an
install without an embedding provider, expect
`query_decomposition.queries[0].embedding_status` to be `unavailable`; an
enabled but unreachable provider reports `failed`. Both statuses mean lexical
retrieval is available but semantic ANN ranking is unavailable.

Retrieval tools use `[retrieval] default_limit` when `limit`/`k` is omitted.
To reduce token usage at runtime, call:

```json
{
  "tool": "config",
  "arguments": {
    "retrieval_limit": 5
  }
}
```

### Record an evolving fact

```json
{
  "tool": "write_temporal_fact",
  "arguments": {
    "entity_id": "<entity UUID from ingest>",
    "fact_text": "Initial local onboarding completed successfully."
  }
}
```

### Check health/statistics

```json
{
  "tool": "get_stats",
  "arguments": {}
}
```

### Connect graph entities

The compact `edge` tool is the default way to insert typed graph edges from an agent. It writes through Ferrosa's graph API in the serving path and is readable through CQL-backed typed-edge APIs, graph queries, `explore_connections`, and `find_memory_chain`.

```json
{
  "tool": "edge",
  "arguments": {
    "session_id": "<session UUID>",
    "src_entity_id": "<source entity UUID>",
    "dst_entity_id": "<destination entity UUID>",
    "edge_type": "references",
    "weight": 0.75
  }
}
```

To verify graph and MCP traversal in one command against the default local stack:

```bash
bash scripts/smoke-18765.sh
```

### Declare a time-bounded fact (foresight)

```json
{
  "tool": "set_foresight",
  "arguments": {
    "content": "Use the staging cluster for onboarding tests until next Monday",
    "valid_until": "2026-07-06T00:00:00Z"
  }
}
```

A later `hybrid_search` for "staging cluster" surfaces it (as `result_type: "foresight"`)
only while valid; once `valid_until` passes it is filtered out automatically. See
[`docs/recall-quality.md`](docs/recall-quality.md#time-bounded-foresight).

### Build scenes and a profile (consolidation)

Ingest a few related entities, then force a consolidation pass (it also runs automatically
on a periodic tick):

```json
{ "tool": "run_consolidation", "arguments": {} }
```

Afterward, `hybrid_search` results include a session **profile** (`source: "profile"`) and,
once you have 3+ related entities, retrievable **scenes** (`result_type: "scene"`) that
expand to their member entities. See
[`docs/recall-quality.md`](docs/recall-quality.md#automatic-consolidation).

### Install the agent skills

The installer does not install the bundled skills. Copy them from a source checkout:

```bash
cp -R skills/* ~/.claude/skills/
```

Then invoke them in your agent: `/memory-session-start`, `/set-foresight`,
`/consolidate-wrapup` (and `/forge`, `/defer`, `/whats-next`, `/roadmap` with the
[`forge`](https://github.com/ferrosadb/forge) task board).
See [`skills/README.md`](skills/README.md).

---

## Phase 14 — Long-recall defaults and eval profile

For local 0.13 preview installs, verify the runtime config uses:

```toml
[retrieval]
default_limit = 10

[embeddings]
provider = "ollama"
model = "nomic-embed-text-v2-moe"
dimensions = 768

[eval]
retrieval_k = 25
```

`default_limit = 10` is the live agent default. It keeps normal memory turns compact. If a user reports token churn, lower it with the `config` MCP tool; if a benchmark needs wider recall, set the eval runner's candidate parameters instead of raising the live default.

The current best-known BRIGHT-Pro support-doc-closed MCP slice settings are:

```text
candidate_limit=50
fusion_profile=all
query_decomposition=llm
query_task=bright_pro
query_variant_limit=5
query_embed_variants=true
chunk_expansion=none
rerank=false
```

That profile measured alpha_nDCG `0.816`, NDCG `0.799`, aspect_recall `0.940`, and recall `0.796` on the 200-document biology support-closed slice. Treat these as preview slice numbers, not a full-corpus paper comparison.

Local judge/reranker settings:

```toml
[judge]
enabled = true
provider = "ollama"
base_url = "http://127.0.0.1:11434"
model = "qwen2.5-coder:7b"
timeout_seconds = 60
```

After `fmem tune set` has saved settings, `[judge]`, `[search]`, `[retrieval]` and `[forget]` are in a block marked `ferrosa-memory managed` at the end of the config. Edit them there and nowhere else (a repeated table stops the server from starting), with the server stopped or restarted right after.

Live judge reranking is on by default when the configured local or remote model endpoint is available. If the model is absent or cold, retrieval still succeeds with fused baseline ranking and reports the failure in rerank diagnostics; set `enabled = false` on hosts where live judge calls are not desired. Judge failures or no-decisions should be recorded as abstentions (`"-"`), while agent/user feedback should use `+1` and `-1` scores so the reranker can learn by workspace and retrieval channel.

Useful eval commands:

```bash
scripts/run-official-evals.sh --self-test

FMEM_EVAL_QUERY_DECOMPOSITION=llm \
FMEM_EVAL_QUERY_EMBED_VARIANTS=true \
scripts/run-fusion-ablations.sh

scripts/start-bright-pro-full-load.sh
```

The full-corpus loader writes `heartbeat.json`, `progress.json`, and `load.log` under `diagnostics/eval-runs/...`. It is intentionally resumable and observable because full BRIGHT-Pro ingestion is large.

---

## Phase 15 — Troubleshooting checklist

| Symptom | First checks |
|---|---|
| `curl :18765` fails | Is `ferrosa-memory-mcp` running with `transport = "http"`? Is `http_port` 18765? Is the config HTTP or HTTPS? |
| `ready` fails but `live` works | Check CQL contact points, auth, and node health. |
| `get_stats` times out | Check every Ferrosa node, recent replay/OOM logs, and CQL read timeouts. |
| All tools return 504 immediately after restart | ANN index cold-load: Ferrosa rebuilds its vector index in memory before serving queries. With a large entity store this takes several minutes. Wait and retry. |
| `ingest` reports success but entities are missing on retrieval | `ferrosa_user` is missing `MODIFY` on `agent_memory.entity_store` (or another write-path table) — writes are silently dropped. Restore grants by re-applying the role DDL as a superuser (`ferrosa_admin`): `cqlsh -u ferrosa_admin -f ddl/100_roles.cql`, or the minimal fix `GRANT MODIFY ON agent_memory.entity_store TO ferrosa_user;`. The startup runner re-asserts all grants automatically **only when `FERROSA_AUTH_ENABLED=true`** and an admin credential is configured — set both and restart so the idempotent grant pass converges. Prefer re-running `ddl/100_roles.cql` over the blunt `GRANT ALL PERMISSIONS ON KEYSPACE … `, which also grants the deliberately-ungranted graph-owned tables. See BUG-M-002 / BUG-F-002 in BUGS.md. |
| `/health` fails | `/health` is an alias of `/healthz/live`; check whether the server speaks HTTP or HTTPS, and whether a proxy/tunnel is intercepting the host/port. Prefer `127.0.0.1` for bind-specific local stacks. |
| Claude/Codex cannot see tools | Verify the harness MCP config path and restart the harness. |
| Hermes tools list is stale | Run `/reload-mcp` in a new session after fmem health is green. |
| A server in a container cannot reach `localhost:9042` | Use host networking, or change the CQL contact points to names the container can route to. |
| Viz blank or unhelpful | Open `http://127.0.0.1:18766/viz`, wait for the query to finish, then use the detail view. |

Memory logs are in `~/.ferrosa-memory/logs/`, or in `FERROSA_MEMORY_DEBUG_LOG_DIR` when it is set.

Never run destructive cleanup as part of troubleshooting unless the user explicitly asks for a reset.

---

## Completion criteria

Onboarding is complete when:

- The Ferrosa database accepts CQL connections.
- For stdio, `fmem doctor` exits 0.
- For HTTP, `/healthz/live` and `/healthz/ready` work, and `/viz` does when it is enabled.
- At least one selected harness can list Ferrosa Memory MCP tools.
- `get_stats` succeeds.
- A small ingest + content-only retrieval example succeeds. Without embeddings,
  its query diagnostics report `embedding_status` as `unavailable` or `failed`
  and semantic ANN ranking is treated as unavailable.
- The user knows where data is persisted and how to stop and start the server without deleting it.

Stopping `ferrosa-memory-mcp` is always safe: memories live in the database. Back up `~/.ferrosa-memory/config/`, which holds the tenant id they are stored under.

Do **not** delete the database's data directory unless intentionally deleting data.
