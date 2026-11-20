# Deferred-work conventions (shared by /forge, /defer, /whats-next, /roadmap)

One shared contract so captured work is findable later. Backed by the **forge task
board** (CQL `agent_memory.tasks`) — the same DB `/whats-next` and `/roadmap` read.

## Where it goes
- **DB:** forge task board. Host resolves via `--cql-host` arg → `FORGE_CQL_HOST` env →
  `.forge/config.toml` `cql_host` → `127.0.0.1:9042`.
- **Deferred inbox = `status: triage`.** New, unreviewed work lands here. Promotion:
  `triage → ready → in_progress → complete` (or `archived` if dropped).

## Tagging contract
| Field | Value |
|---|---|
| `title` | Imperative, specific, ≤ ~80 chars. Doubles as the dedup key. |
| `body` | Why it was deferred + enough context to act. **Hook/CLI path** (no `workspace_path` flag) MUST start the body with a machine line: `repo=<abs repo root>` then `source=… session=…`. |
| `workspace_path` | **(agent/MCP path)** absolute repo root (`git rev-parse --show-toplevel`). The per-repo key. |
| `workspace_kind` | `repo` (agent/MCP path). |
| `created_by` | `deferred:manual` (/defer) · `deferred:hook` (Stop hook) · `deferred:roadmap`. |
| `priority` | 1–100, default 50. Blockers/prereqs higher. |
| `skills` | optional domain tags. |

> CLI: recent `frg task create` accepts `--workspace-path` and `--metadata`, so the CLI
> path can set the repo key natively too — check `frg task create --help` on the
> installed build. Where those flags are absent, the hook encodes the repo in the body
> `repo=` line; queries match **either** `workspace_path == repo` **or** body
> `repo=<repo>`.

## "Belongs to repo R" (used by queries)
A task belongs to repo `R` if `workspace_path == R` OR its body's first line is `repo=R`.

## Dedup rule
Before creating, list **every** open task (status not in {complete, archived}) — all of
`triage`/`ready`/`in_progress`/`blocked`, with no row cap — and skip if one already
covers the item. Prefer updating/commenting over duplicating.

Match on all three, not just the first:
1. normalized title (lowercased, whitespace collapsed, trailing punctuation stripped);
2. **token overlap ≥ 55%**, or a **shared ticket id** (`QA-0009`, `FG-003`, `T-35`) plus
   ≥ 25% overlap — a shared id is the strongest signal there is;
3. rows created earlier in the same batch, which a pool fetched once before the loop
   cannot see.

A **filename is a signal against merging**: when both titles name a file and the files
differ, they are different work ("remove copy from `tools.html`" ≠ "… from
`how-to-use.html`"). Suppressing real deferred work is the worse failure of the two.

> Why this is spelled out: the rule used to be normalized-title-only against
> `--status triage` with no `--limit`, i.e. the 50 highest-priority rows of ~2821. One
> decision (QA-0009) became 13 board rows, and a board-wide sweep found 99 such clusters.
> Fixed in `defer-capture.sh` (research PR #97).

## Age and staleness (surfacing only — never auto-pruned)

`created_at` and `updated_at` are stored on every task as epoch millis. `created_at` is
the age source of truth.

**Do not use `updated_at` as the staleness signal.** Any comment bumps it, so a row
someone merely annotated looks fresh while nothing about the work changed. Use age since
`created_at`, and report "never touched" separately as `updated_at == created_at`.

Staleness is **priority-scaled** — one threshold does not fit a board where p30 polish
and p95 data-loss sit in the same queue:

| Priority | Marked stale after | Notes |
|---|---|---|
| `< 50` | 21 days | Low-stakes polish goes cold fastest. |
| `50–79` | 45 days | The default band. |
| `>= 80` | never | High-priority work is **never** marked stale — but it is **always** surfaced regardless of age. Age never demotes it. |

**Surfacing only.** Marking a row stale changes nothing about it: no archiving, no status
change, no bulk close. It is a display annotation that says "this has sat a while — is it
still real?" Disposition is always a human call, made per row.

The reason for the hard line: two sweeps of this board showed that automated staleness
detection is wrong often enough to be dangerous. Of 30 rows whose titles matched a commit
that landed after they were filed, 12 were **not** done — the match was a blueprint for
the work, a docs commit for a code task, the predecessor the row was a follow-up to, or a
narrower sibling. Age is a weaker signal than that and must never drive a mutation.

## What counts as "deferred work"
Work the assistant *surfaced but did not do*: out-of-scope follow-ups, prerequisites,
"leave for later", "next step", "should also", "didn't get to", TODO-in-prose, known
gaps. NOT: completed work, speculative ideas with no decision, or trivia.

## Writing it down is not capturing it

The failure mode that survives a "did I capture it?" self-check: the work *was*
written down, somewhere no open-work query will ever return it. It feels captured
while you write it, and it is gone.

None of these are capture:

| Written into | Why it is invisible |
|---|---|
| the `result` of a task being marked **complete** | `/whats-next` and `/roadmap` query open statuses; a completed task is by definition not returned |
| a **code or config comment** (`# repin when promoted`) | nothing queries comments; it surfaces only if someone happens to read that line |
| a **PR/commit body** ("## Not covered", "addressed separately in #203") | not queryable, and it disappears from view once merged |
| a **chat message** to the user ("your call", "left to you") | scrolls out of context; the user is now the only record |

Only an **open task** counts. If you are about to close a task while naming a
better fix that remains undone, that better fix is a NEW task — the closing task
takes the credit for what was done, not for what was left.

Two disguised forms worth naming, because they read as conclusions rather than
as work:

- **The better fix not taken.** "Option 2 remains the better fix for every other
  consumer." A workaround shipped; the real fix is now undone work.
- **The handoff.** "This is a public release, so it's your call." Deciding is
  the user's; the step *after* the decision is still yours, and it needs a task
  that names the decision as its blocker.
