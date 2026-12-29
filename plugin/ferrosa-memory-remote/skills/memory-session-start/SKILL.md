---
name: memory-session-start
description: Restore working context from Ferrosa Memory at the start of a session (or after /clear) before doing anything else. Use at session start, after compaction, or when resuming work on a repo.
---

# Memory Session Start — restore context before acting

Ferrosa Memory is a semantic memory the agent should consult **first**, not as a
fallback. At the start of every session (including after `/clear` or compaction),
restore context before reading files or asking the user to re-explain.

Do this automatically — don't wait to be asked.

## Steps

1. **Gather cheap signals.** Current git branch (`git rev-parse --abbrev-ref HEAD`)
   and the last few commit subjects (`git log --oneline -5`).

2. **Check prospective memory.** Call `check` with a short description of
   what you're about to do (branch + recent commits as context). Act on anything it
   returns — these are "remember to do X when Y" notes left in earlier sessions.

3. **Search for active work.** Call `search` with the branch name plus
   keywords from the recent commits. Read what comes back instead of grepping. For
   `document_chunk` hits, call `chunk_ctx` to read the chunks before and after.

4. **Summarize out loud.** Tell the user, in 2–3 lines, what you remember about the
   current work so they know you have context (e.g. "Last session you were wiring the
   foresight retrieval filter; PR #121 is open; its tests
   still fail."). If memory returns nothing useful, say so plainly.

## Why

Agents lose all working context across sessions and compaction. The memory server
persists entities, relationships, scenes, profiles, and intentions across sessions —
so the user does not have to explain everything again.

## Notes

- If the server gives them a weight (`fusion.profile_weight`, `fusion.scene_weight`),
  `search` also returns a **session profile** (the workspace gist) and **scenes**
  (groups of related entries). Background consolidation builds both.
- Pairs with [`consolidate-wrapup`](../consolidate-wrapup/SKILL.md) (run at the end of a
  session) and [`set-foresight`](../set-foresight/SKILL.md) (declare time-bounded facts).
