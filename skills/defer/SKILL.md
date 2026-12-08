---
name: defer
description: Capture deferred/follow-up work to the forge task board so it isn't lost. Use when you surface work you won't do now — out-of-scope items, prerequisites, follow-ups, "leave for later", known gaps. Pairs with /whats-next and /roadmap.
---

# Defer — capture surfaced-but-not-done work

When you (or the user) surface work that won't be done in this turn, write it to the
forge task board immediately so it can be recovered later via `/whats-next` and
`/roadmap`. This closes the "agents surface work then forget it" leak.

Follow `references/deferred-work-conventions.md` for the exact tagging contract.

Invocation shape: `/defer <work description> [--priority N] [--skill name] [--repo path]`.
Supporting reference: `references/deferred-work-conventions.md`.

## When to use
- You said any of: "out of scope", "follow-up", "prerequisite", "leave for later",
  "next step", "should also", "didn't get to", "known gap", or wrote a TODO in prose.
- A user hands you a bug batch, observations list, pasted incident notes, or uploaded report and asks you to "do the same thing" / continue a PR train / fix the first slice. **Record every non-trivial item from the batch immediately** before or while implementing the first slice; do not rely on mental triage.
- Treat capturing deferred work as part of a task's definition of done.
- **A verdict you reached is itself a capture.** When you determine that something should — or
  should not — be done (bring a stale branch in vs abandon it, fix vs waive a defect, migrate vs
  keep), record the determination AND its measured evidence, not only the remaining work. The
  evidence (counts, heat tables, absent modules, live repro) is the expensive part; without it the
  next session re-derives the whole analysis to reach the same answer. Title it
  `DECISION (<ctx>) <one-line verdict>` so it reads as settled, put the evidence and a FORBIDDEN
  list in the body, and keep the remaining work in the body as the plan so the row stays actionable.

## CLI reality check (learned 2026-10)

`frg task create` supports `--title --body --priority --assignee --workspace <kind> --workspace-path
--created-by --metadata --cql-host` and **NOT `--skills`** (passing it errors `unexpected argument`); put
skill hints in the body instead. `frg task list` takes `--status --assignee --priority-gte
--priority-lte --limit` and **no `--offset`** — page by priority band, not offset. `frg task update` has
**no `--workspace-path`**, so a row created with the wrong path cannot have it corrected: pass the
primary checkout explicitly at create time (`git rev-parse --git-common-dir` gives it; a linked worktree
otherwise stores the WORKTREE path, and a repo-scoped query then misses the row).

**Partial board outage observed**: `frg task get` and therefore `frg task update` failed board-wide with
`get_task: fetch links ... Internal server error` on old and new rows alike, while `create`, `list` and
`comment` worked. Consequence for this procedure: dedup MUST use `task list` (not get), and an update to
an existing row must be posted as a `comment` instead. Verify the board's read path before assuming a
dedup scan or an update landed.

**Two invocation traps, one cycle each.** `--cql-host` is a PER-SUBCOMMAND flag: it goes AFTER the
subcommand (`frg task comment <id> --cql-host 127.0.0.1:19042`), never as a leading global —
`frg --cql-host … task comment` is rejected. And **never pick the row you are about to write to by a
substring keyword match**: filtering task titles by topic (`… if "elle" in title`) silently selects
an unrelated row, because `"elle"` matches "canc**elle**d", and the comment lands on a task you never
read. Match on word boundaries or an exact id, and echo the chosen row's title back before writing.
`comment` returns a `ts:…` id but the board exposes no comment delete, so a misfiled comment is
repaired by posting a pointer on the wrong row to the right one — not by silently dropping it.

**Reading a write BACK: `task get` puts the comments BESIDE the task, not inside it.** The response is
`{task, parents, children, recent_comments}` — `recent_comments` is a top-level SIBLING of `task`. Parsing
inside `task` for a comments key finds nothing and reads as "my comment never posted", which sends you
re-posting a duplicate. Verify by `frg task get <id>` and read `recent_comments` at the TOP level. A
`comment` call that returned `{"comment_id":"ts:…"}` already confirms storage — that id IS the read-back;
an id you cannot find this way means you looked in the wrong place, not that the write failed.

**`task list` is a limited, priority-ordered PAGE, so absence from it proves nothing.** A `grep -c <id>`
over `task list` output returning 0 is not evidence a row or comment is missing: the page is bounded, and
which rows it holds shifts as other work is added and closed. Ask for the row by id (`task get`) instead —
and keep a CONTROL: grep for an id you KNOW is on the board. A zero that matches the control's zero is a
broken query, not a missing write.

**A comment whose body trips the CLI parser comes back as a usage error, not JSON — that is a NON-write.**
`For more information, try '--help'.` with no `comment_id` means nothing landed (a status update in the
same call can still have). Keep `--body` a plain single-line ASCII string: a long multi-line body carrying
backticks, `|`, leading `- ` or backslash escapes can trip the parser, and the plainer body posts on the
first try. Treat the returned `ts:…` id as the confirmation, not the absence of an error message.

## Steps

0. **Explode batch reports before moving on.** For each discrete issue in an uploaded/pasted report:
   - create or update one Forge task per shippable fix,
   - preserve the source filename/message and reproduction clues in the body,
   - mark any item already fixed in this session complete with commit/verification evidence,
   - call out duplicates by commenting/updating the existing task rather than silently skipping them.

1. **Resolve the repo.** `--repo` if given, else `git -C <cwd> rev-parse --show-toplevel`.
   If not in a git repo, set repo to the cwd and note it.

2. **Dedup.** Call `mcp__forge__task_list` (or `frg task list`) and check open tasks
   (status not complete/archived) for this repo. If a near-identical title exists,
   **comment on it** (`mcp__forge__task_comment`) instead of creating a duplicate; stop.

3. **Create the task** via `mcp__forge__task_create` (or `frg task create` — see the CLI reality check above
   for which flags actually exist).
   - `title`: imperative, specific (this is the dedup key).
   - `body`: why deferred, the EXACT repro command and the output you observed, and any workaround
     that is explicitly FORBIDDEN (a gate that must not be widened, a bound that must not be raised,
     a cache that must not be cleared). The next agent reaches for the obvious workaround first, so
     naming it as forbidden is part of the capture — as is the one command that reproduces the
     symptom, since that is the whole cost of re-entering the problem later.
   - `workspace_path`: the repo root. `workspace_kind`: `repo`.
   - `created_by`: `deferred:manual`. `priority`: `--priority` or 50. `skills`: `--skill`.
   Prefer MCP so `workspace_path` is set natively. If only the CLI is available, follow
   the conventions' body `repo=` line.

4. **Confirm** the task id and title back to the user in one line.

## Examples
```
/defer add a --workspace-path flag to `frg task create` so the hook can tag repo natively --priority 60 --skill rust
/defer repair the quarantined system_schema.columns node on the ferrosa-memory cluster --priority 70
```

## Notes
- This is the *explicit* capture path. `/forge` is the same board worked by hand;
  when a deferral is surfaced by a hook instead of by you, it is filed on the same
  board with `created_by` distinguishing the two.
- Keep one task per discrete unit of work; link prerequisites with `parents`, so a deferred OUTCOME
  that awaits a deferred FIX becomes its CHILD and the board's own gating preserves the order, rather
  than a reader having to notice the blocker in prose.
- On a board with thousands of tasks, `task_list` returns only the highest-priority page, so a full
  dedup scan is not practical: dedup against the titles you can see plus the ids already known from
  this session, and put the distinguishing SYMPTOM in the title so a future duplicate is obvious.
  Never let a dedup scan block the capture — an unlogged deferral is the leak this skill exists to
  close.
