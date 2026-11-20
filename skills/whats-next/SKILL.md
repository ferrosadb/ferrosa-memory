---
name: whats-next
description: Answers "what's next?" from the Forge task board and project checklists, leading with waiting questions that need human help and then scored ready work. Use when asked what to work on next, what's outstanding, what tickets mean, or to resume work.
---

# What's Next — surface outstanding work for a repo

Read both Forge work surfaces—the deferred-work task board and project
checklists—and present what to do next. Companion to `/defer` (capture) and
`/roadmap` (synthesize). Task-board tagging contract:
`../defer/references/deferred-work-conventions.md`.

Invocation shape: `/whats-next [repo-path] [--all-status] [--global] [--limit N]`.
Supporting reference: `../defer/references/deferred-work-conventions.md`.

## Steps

1. **Resolve the repo.** Positional arg if given, else
   `git -C <cwd> rev-parse --show-toplevel`. `--global` = across all repos (skip filter).

2. **Fetch open board work.** `mcp__forge__task_board` (or `task_list`). Open = status in
   `triage`, `ready`, `in_progress`, `blocked` (exclude `complete`/`archived`). With
   `--all-status`, include everything.

3. **Fetch project checklists.** Discover `.forge/checklists/*.json` under the
   repo and query Forge for each active checklist's scored ready items and
   waiting gates. Do not infer readiness or scores from cached JSON when Forge
   can calculate them. Include `gate.kind`, question, effective score and score
   explanation, `critical`, goal summary, and what the item unblocks.

4. **Filter board tasks to the repo** (unless `--global`): keep tasks where
   `workspace_path == repo` **OR** the body's first line is `repo=<repo>` (the hook/CLI
   path). See the conventions' "belongs to repo" rule.

5. **Rank and group.** Produce these sections in order:
   - `Needs your help`: critical waiting items first, then high-priority waiting
     items by effective score. Show the typed gate, exact question, why it
     matters, and what the answer unblocks.
   - `Recommended work`: checklist ready items by descending Forge effective
     score, with concise score explanations. Then show board `in_progress`,
     `ready`, and `triage` items by priority and age when they are not duplicates.
     Compute age from `created_at` (see the conventions' "Age and staleness"); it
     breaks priority ties and is shown, but it never demotes a `>= 80` item.
   A critical waiting item remains the top human recommendation even while an
   agent can proceed with independent scored ready work.

6. **Present compactly, for decision-making.** Identify each source
   (`checklist:item` or `task:id`). Lead with a one-line count summary for
   waiting, scored ready, in-progress, and triage work (e.g. "2 waiting,
   3 ready, 12 triage"), and append a stale count when any row is stale
   (e.g. "2 waiting, 3 ready, 12 triage — 4 stale"). Then output a Markdown table
   with columns: `Ticket`, `Status`, `Priority`, `Age`, `Summary`.
   - `Ticket`: source id (`checklist:item` or `task:id`) plus the title.
   - `Priority`: effective score or numeric priority plus a short rationale
     inferred from severity, blocker status, dependencies, recency, or whether
     the ticket is only polish.
   - `Age`: whole days since `created_at`, as `12d`. Suffix `!` when the row is
     stale by the priority-scaled bands in the conventions (`<50` → 21d, `50-79`
     → 45d, `>=80` → never stale). Add `·untouched` when `updated_at ==
     created_at`, which is the stronger signal — a comment bumps `updated_at`, so
     it cannot carry staleness on its own.
     Age is an annotation only: **never** archive, close, or bulk-mutate a row
     because it is old, and never drop a stale row from the table. It is there to
     prompt "is this still real?", and the answer is always a human's, per row.
   - `Summary`: synthesize 2-4 short lines from the title, body, block reason,
     summary/result, metadata, and comments if available. Use `<br>` between lines
     inside the cell. State what the work is, why it matters, and any blocker,
     acceptance clue, or first concrete implementation step. Do not merely echo the
     title.
   - After the table, give a `Suggested pick` sentence naming the best 1-3 tickets
     to do next and why. Do not end with generic process advice like "promote a
     triage item" unless the user specifically asks for board-management commands.
   Never hide critical waiting work because retry penalties lowered its score.
   If a source is unavailable, report that partial failure instead of saying
   there is nothing next.

## Examples
```
/whats-next
/whats-next ~/src/ferrosa-suite/ferrosa --limit 10
/whats-next --global
```

## Notes
- Forge board paging pitfall: `frg task list` excludes `complete` by default and caps output (even `--limit 1500` returned one 1500-row page). Tasks linked under an epic may be absent from list results entirely — verify a specific id with `frg task get <id>` or the MCP `task_get` before declaring it missing; board-wide unions in Ferrosa run ~2,000+ tasks.
- `triage` items are the unreviewed deferred inbox — skim them first; promote real ones
  to `ready`, archive noise. Sort that skim by age: the oldest untouched rows are where
  both dead work and quietly-forgotten real work accumulate, and age alone does not tell
  you which one you are looking at.
- Forge owns checklist status, gates, and scoring. Ferrosa may inform Forge's
  score through normalized event history, but this skill does not reconstruct
  operational state from memory or persist raw output.
