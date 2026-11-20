# Plugins

Ferrosa Memory as an agent-harness plugin, replacing the per-harness
installers (ferrosa-suite `specs/harness-plugins/decisions.md` D10–D15).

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
│   ├── releases.lock               sha256 pins for /ferrosa-memory:setup (UNPINNED until a public release exists)
│   └── skills/                     memory-session-start, set-foresight, consolidate-wrapup, setup
├── ferrosa-memory-remote/          the same plugin, with the MCP server reached over HTTP
│   ├── .claude-plugin/plugin.json  userConfig: server_url (required), authorization (required, sensitive), tenant
│   ├── .mcp.json                   type http, url ${user_config.server_url}, Authorization ${user_config.authorization}
│   ├── plugin.json                 Agent Plugins manifest; no mcp.json (it cannot carry a per-user URL)
│   ├── libexec/plugin.sh           PLUGIN_VARIANT=remote
│   └── ...                         every other file byte-identical to ferrosa-memory's
└── marketplace/                    the public `ferrosa` marketplace: ferrosa-memory, ferrosa-memory-remote, forge, ferrosa-workflow
```

## A remote memory: two ways, and which to use

| | `ferrosa-memory` with `upstream_remote` (mux mode) | `ferrosa-memory-remote` |
|---|---|---|
| MCP entry | stdio: the local `ferrosa-memory-mcp`, its mux forwarding memory calls to the remote | Claude Code's native `type: http` to the remote |
| Brokered local tools (the `ferrosa-pro` listener's `listener_status`) | yes: served here beside the remote's memory tools | no: only the remote's public tools |
| Needs locally | `fmem` and `ferrosa-memory-mcp`, a stdio config (no node: consolidation off) | `fmem`, for the hooks |
| Credential | `fmem remote credential <remote>`: a 0600 file the mux and the hooks read | the `authorization` option, in the keychain |
| Harnesses | any that runs a stdio server | Claude Code only (Agent Plugins `mcp.json` has no per-user URL) |

Use mux mode when private, brokered tools must work against the remote, which
is the case with `ferrosa-pro`. Use `ferrosa-memory-remote` for the public
memory tools alone, with nothing to run locally but `fmem`.

Mux mode, set up once per host (`scripts/plugins/try-locally.sh --vm-upstream`
does all of it inside its isolated `FERROSA_HOME`):

```
fmem remote add http://<host>:<port>/mcp --name vm      # include the MCP path
fmem remote credential vm < <0600 file: username line, password line>
fmem set default vm                                     # the mux forwards to the default
# stdio config: [server] transport = "stdio", a tenant_id,
#               [consolidation] enabled = false, a contact point that is not a live node
```

Then set the plugin's `upstream_remote` option to `vm`. The launcher runs
`fmem remote credential vm --check-upstream` (registered, the default, a safe
credential), requires consolidation off, skips the local-node probe and sets
`FERROSA_MEMORY_HARNESS_ID`, which turns the mux on. Each failure is one line
in `/mcp`. The config's `tenant_id` does not choose the remote's tenant; the
remote's credential does.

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
- `ferrosa-memory-hook` runs `fmem hook <event> --harness <h>` (D14), passing the
  `server_url`, `authorization` and `tenant` options as `FERROSA_MEMORY_MCP_URL`,
  `FERROSA_MEMORY_AUTH_HEADER` and `FERROSA_MEMORY_TENANT_ID`. A missing fmem
  exits 1, never 2, so a hook can neither eat a prompt nor stop a session from
  ending. `prompt-submit` injects recalled memory within
  `FERROSA_MEMORY_HOOK_RECALL_DEADLINE_MS` (3000) or nothing, `session-start`
  registers the session, and the `NO_CAPTURE` switch is honoured
  (`crates/fmem-cli/src/hook/recall.rs`, `consent.rs`).
- `ferrosa-memory-setup` installs the binaries `releases.lock` pins, verifying
  each sha256. Every row is UNPINNED until the public build publishes a
  release, so today it refuses and downloads nothing.

## One source per skill

`skills/<name>` at the repository root stays the source of the three memory
skills, because the release tarball, `install-memory.sh` and `fmem doctor` read
it. The plugin needs real files (a harness installs the plugin directory alone,
and refuses a symlinked source), so `plugin/ferrosa-memory/skills/<name>` is a
copy, and `crates/fmem-cli/tests/plugin.rs` fails if any file differs. When D15
retires those readers, move the skills here and delete the copies.

`skills/forge`, `defer`, `whats-next` and `roadmap` are not in this plugin: they
ship in the `forge` and `ferrosa-workflow` plugins.

## Checks

- `cargo test -p fmem-cli --test plugin`: skill copies, versions, portable MCP
  command, executables, and `scripts/plugins/test-launchers.sh` (the launchers'
  failure paths).
- `claude plugin validate --strict plugin/ferrosa-memory` and
  `plugin/marketplace`.
