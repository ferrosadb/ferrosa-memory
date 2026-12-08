---
name: forge
description: Use the Forge task board from inside an agent harness — create, comment on, link, and complete tasks via the forge MCP tools, or the frg CLI when MCP is not wired. Use when work has to be put on the board, when a task's status or evidence must be updated, or when a hook files a task. Pairs with /defer, /whats-next and /roadmap.
---

# Forge — the task board, from inside a harness

Forge is the CQL-backed task board (`agent_memory.tasks`) that `/defer` writes to and
`/whats-next` and `/roadmap` read. Board state is the durable record of what is
outstanding; a task that only exists in a chat message is lost at the next session
start.

Read `../defer/references/deferred-work-conventions.md` for the shared tagging
contract (title as dedup key, body, `repo=` line, "belongs to repo" rule). This skill
is the *mechanics*; that file is the *conventions*.

## Two ways in, one board

| | Inside a harness | Anywhere a shell is |
|---|---|---|
| Path | forge MCP tools (`mcp__forge__task_*`) | `frg task <verb>` |
| Use when | the harness has the `forge` server registered | a hook or script files/reads tasks, or MCP is not wired |

Same DB, same fields. Prefer MCP: it sets `workspace_path` as a real field rather than
encoding the repo in prose.

Host resolution, both paths: `--cql-host` → `FORGE_CQL_HOST` → `.forge/config.toml`
`cql_host` → `127.0.0.1:9042`.

**A board you cannot reach is a failure to report, not an empty board.** Never answer
"nothing outstanding" from a connection error; say the board was unreachable and why.

## The verbs

| Intent | MCP tool | CLI |
|---|---|---|
| Create | `mcp__forge__task_create` | `frg task create --title … --body …` |
| Read one | `mcp__forge__task_get` | `frg task get <id>` |
| List / rank | `mcp__forge__task_list` (or `task_board`) | `frg task list` / `frg task board` |
| Comment | `mcp__forge__task_comment` | `frg task comment <id> --body …` |
| Change fields / status | `mcp__forge__task_update` | `frg task update <id> …` |
| Dependency | `mcp__forge__task_link` / `task_unlink` | `frg task link` / `unlink` |

Statuses: `triage` → `ready` → `in_progress` → `complete` (or `blocked`,
`archived`). New tasks land in `triage`, which is the unreviewed deferred inbox.

## Creating one

1. **Resolve the repo.** `git -C <cwd> rev-parse --show-toplevel`. The repo root — not
   the worktree — is the per-repo key.
2. **Dedup first.** List open tasks (status not `complete`/`archived`) for that repo and
   compare normalized titles (lowercase, collapse whitespace, strip trailing
   punctuation). A near-match means *comment on the existing task*, not a second one.
3. **Create** with fields the board will need later:
   - `title` — imperative, specific, ≤ ~80 chars. It is the dedup key.
   - `body` — why it was filed plus enough context to act on it later. Only the
     hook/CLI path with no `workspace-path` flag must start the body with
     `repo=<abs repo root>`.
   - `workspace_path` = repo root, `workspace_kind` = `repo`.
   - `created_by` — who filed it (`deferred:manual`, `deferred:hook`, an agent name).
   - `priority` 1–100 (default 50; blockers and prerequisites higher), `assignee`,
     `skills` for domain tags, `parents` for prerequisites.
   - **`origin`** — `agent` unless a *person* typed the request. The Work tab separates
     a person's own work from what agents file; claiming `human` for an agent's
     finding buries the person's own tasks.
4. **Confirm the id and title back in one line.** That id is how the work is found
   again; a task filed without its id reported is a task nobody can reference.

## Commenting and completing

- Comment the *evidence*: the commit, the failing command and its output, an
  absolute transcript path, a decision and its reason. One comment per event; do not
  rewrite the body to hide earlier guesses.
- A blocker gets `status = blocked` **and** `block_reason` — the reason is what a human
  reads on the board without opening the task.
- Completing sets `status = complete` with `summary` (human-readable, 1–3 sentences) and
  `result` (the log line), and names any follow-up task by id rather than describing it
  in prose.
- Link prerequisites with `parents`/`task_link` instead of "after X" in the body: a
  child stays in `todo` until its parents are `complete`, which is what makes the
  dependency real rather than remembered.

## Examples

```
mcp__forge__task_create(title="repair the quarantined system_schema.columns node",
                        body="Found while …; repro: `cqlsh -e 'DESCRIBE system_schema.columns'`",
                        workspace_path="/Users/me/src/ferrosa-suite/ferrosa-memory",
                        workspace_kind="repo", created_by="deferred:manual",
                        priority=70, origin="agent")

frg task create --title "add --workspace-path to the hook path" --body "repo=/Users/me/src/x …" \
                --created-by deferred:hook --priority 60
frg task comment t_1a2b3c4d --body "fixed in 3f9a1c2; cargo test -p ferrosa-memory-mcp passes"
frg task update t_1a2b3c4d --status complete --summary "Node repaired; 4 assets republished."
```

## Notes

- `task_list` is paged and ranked: highest priority first, with `next_page` giving the
  exact offset when more match. Page with `offset` rather than asking for a huge
  `limit`, and do not put `full=true` on a long board.
- `frg task list --limit` defaults to 50; `frg task create` accepts `--workspace-path`
  and `--metadata`, so the CLI path can carry the repo key natively when the installed
  `frg` accepts those flags. Check `frg task create --help` if you are on an older
  build; otherwise use the body `repo=` line.
- The board is shared with humans. A status change is a claim about reality — if the
  fix is not verified, the task is `in_progress` with the command you ran, not
  `complete`.
- `/defer` writes here; `/whats-next` reads here. If you file work from a hook, keep
  `created_by` distinguishable (`deferred:hook`) so a human can tell the automatic
  safety net from their own notes.
