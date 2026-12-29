# Plugins for coding agents

*You do not need a plugin to use Ferrosa Memory.*
[`fmem harness setup`](../docs/tutorials/getting-started/getting-started.adoc) connects Claude
Code and Codex to the memory server, and that is enough. A plugin adds two things:

- hooks, which store the conversation and look up memory at each prompt without being asked
- [skills](../skills/README.md), which are slash commands such as `/memory-session-start`

This folder holds the source of the plugins, for people who work on them. The plugins do not
contain the programs: install Ferrosa Memory first. Then use either `fmem harness setup` or a
plugin, not both, because each of them adds a memory server to the agent.

Our tests do not run the commands on this page.

The plugin `ferrosa-memory` needs two settings after a normal installation:

- its option `config_file` must be the full path of
  `~/.ferrosa-memory/config/ferrosa-memory.toml`
- that file must contain `tenant_id` under `[server]`. Use the id in
  `~/.ferrosa-memory/config/ferrosa-memory.tenant-id`, so that you keep your memories.

## What is in this folder

```
plugin/
├── ferrosa-memory/                 the plugin, with the MCP server run locally
│   ├── .claude-plugin/plugin.json  Claude Code manifest (userConfig: config_file, tenant, server_url, authorization)
│   ├── .mcp.json                   Claude Code: the ferrosa-memory MCP server (stdio, bin/ferrosa-memory-mcp-launch)
│   ├── plugin.json                 Agent Plugins 1.0.0 manifest (Codex: extensions["com.openai"])
│   ├── mcp.json                    Agent Plugins 1.0.0 MCP config
│   ├── hooks/hooks.json            Claude Code: SessionStart, UserPromptSubmit, Stop, SubagentStop, PreCompact -> fmem hook
│   ├── hooks/codex-hooks.json      Codex: the same events, through ${PLUGIN_ROOT}
│   ├── bin/                        launchers; on the Bash tool's PATH while enabled
│   ├── libexec/                    resolve.sh (binary resolution) and plugin.sh (this plugin's settings)
│   ├── releases.lock               checksums of the programs that /ferrosa-memory:setup may download; none yet
│   └── skills/                     memory-session-start, set-foresight, consolidate-wrapup, setup
├── ferrosa-memory-remote/          the same plugin, with the MCP server reached over HTTP
│   ├── .claude-plugin/plugin.json  userConfig: server_url (required), authorization (required, sensitive), tenant
│   ├── .mcp.json                   type http, url ${user_config.server_url}, Authorization ${user_config.authorization}
│   ├── plugin.json                 Agent Plugins manifest; no mcp.json (it cannot carry a per-user URL)
│   ├── libexec/plugin.sh           PLUGIN_VARIANT=remote
│   └── ...                         every other file byte-identical to ferrosa-memory's
└── marketplace/                    the public `ferrosa` marketplace: ferrosa-memory, ferrosa-memory-remote, forge
```

## Local or remote: two plugins, one tree

Install `ferrosa-memory` to run the memory MCP server on this machine (stdio,
against a Ferrosa node), or `ferrosa-memory-remote` to reach a server over HTTP.
Never both: every hook would run twice.

They are two plugins because Claude Code cannot make an MCP entry depend on an
option. One plugin carrying both entries always shows a failed server for the
mode not in use, and two `ferrosa-memory` tool sets when both connect. Claude
Code connects to an HTTP server natively, so the remote plugin needs no bridge
and no binary for the MCP half; its hooks still run `fmem`, pointed at the same
`server_url` with the same `authorization` header.

`server_url` and `authorization` are required. Installed without them, Claude
Code says so ("2 required" options unset) and registers no MCP server until they
are set, and every hook exits 1 naming the missing `server_url` rather than
letting fmem fall back to its own default server, which would be some other
memory. A wrong value shows as a failed `ferrosa-memory` server in `/mcp`. `authorization` is the whole header value (`Basic ...` or
`Bearer ...`): an HTTP MCP entry sends it as written, so the hooks take the same
value and refuse one without a scheme rather than guess.

`crates/fmem-cli/tests/plugin.rs` keeps the shared files identical: edit
`ferrosa-memory/` and copy to `ferrosa-memory-remote/`.

## The launchers

The plugin ships no binary. Each launcher resolves one, first match wins:
`$FERROSA_MEMORY_BIN_DIR` (a set override that is missing is an error), the
plugin data dir's `bin/`, `$FERROSA_HOME/bin` (`~/.ferrosa/bin`), Homebrew, then
`PATH` without the plugin's own `bin/`. Nothing found is an exit with the reason
and how to fix it.

- `ferrosa-memory-mcp-launch` refuses a config that is not stdio, has no
  `tenant_id` (the server would invent a fresh tenant every launch), or serves a
  tenant other than the `tenant` option. It waits at most
  `FERROSA_MEMORY_READY_TIMEOUT` seconds (15) for the config's first contact
  point, then fails visibly. It never writes to stdout.
- `ferrosa-memory-hook` runs `fmem hook <event> --harness <h>`, passing the
  `server_url`, `authorization` and `tenant` options as `FERROSA_MEMORY_MCP_URL`,
  `FERROSA_MEMORY_AUTH_HEADER` and `FERROSA_MEMORY_TENANT_ID`. A missing fmem
  exits 1, never 2, so a hook can neither eat a prompt nor stop a session from
  ending. `prompt-submit` injects recalled memory within
  `FERROSA_MEMORY_HOOK_RECALL_DEADLINE_MS` (3000) or nothing, `session-start`
  registers the session, and the `NO_CAPTURE` switch is honoured
  (`crates/fmem-cli/src/hook/recall.rs`, `consent.rs`).
- `ferrosa-memory-setup --check` shows which programs the plugin found and where.
  Without `--check` it would install the programs that `releases.lock` lists with a
  checksum. The file lists none yet, so it downloads nothing and says so. Use the
  installer of Ferrosa Memory.

## One source per skill

`skills/<name>` at the repository root stays the source of the three memory
skills, because `fmem doctor` reads it. The plugin needs real files (a harness installs the plugin directory alone,
and refuses a symlinked source), so `plugin/ferrosa-memory/skills/<name>` is a
copy, and `crates/fmem-cli/tests/plugin.rs` fails if any file differs.

`skills/forge`, `defer`, `whats-next` and `roadmap` are not in this plugin; see
[`skills/README.md`](../skills/README.md) for how to load them.

## Checks

- `cargo test -p fmem-cli --test plugin`: skill copies, versions, portable MCP
  command, executables, and `scripts/plugins/test-launchers.sh` (the launchers'
  failure paths).
- `claude plugin validate --strict plugin/ferrosa-memory` and
  `plugin/marketplace`.
