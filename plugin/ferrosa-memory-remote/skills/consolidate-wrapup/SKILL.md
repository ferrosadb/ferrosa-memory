---
name: consolidate-wrapup
description: Force a Ferrosa Memory consolidation pass at the end of a productive session so its background work (edges, scenes, profiles) runs now instead of on the timer. Use at wrap-up, when the user says "that's it for now", or before a long break.
---

# Consolidate Wrap-up — run the background work now

Ferrosa Memory consolidates automatically: a background worker looks at regular
intervals for sessions with new entries and, for each one, it:

- discovers connections and creates `CO_OCCURS` graph edges,
- folds clusters of 3+ related entities into durable, retrievable **scenes** (with a
  member-centroid embedding for semantic matching),
- builds/refreshes a per-session **profile** (the workspace gist), and
- decays stale edge weights.

You usually don't need to do anything — it's free and automatic. Use this skill to
**force** a pass now (e.g. at the end of a session) so the next session starts with
fresh scenes and a current profile.

## Steps

1. **Wrap up writes first.** Make sure the session's new knowledge is ingested
   (`ingest`) and any known relationships are linked (`edge`).

2. **Request consolidation.** Call `consolidate` (optionally with `session_id`).
   The request path only *queues* the work; the background worker performs it shortly
   after — so the call returns immediately.

3. **Confirm (optional).** If the server gives scenes and profiles a weight
   (`fusion.scene_weight`, `fusion.profile_weight`), the next `search` returns results with
   `result_type: "scene"` and `source: "profile"`.

## Why

A scene is found as a unit and brings its members with it, and a profile summarizes the
session. Forcing a pass at wrap-up means that the *next* session can use them at once.

## Notes

- Consolidation is idempotent (stable scene ids) — running it repeatedly upserts rather
  than duplicating.
- It needs at least 3 related entities in a session to form a scene; smaller sessions
  still build edges and refresh nothing-to-do quietly.
- Pairs with [`memory-session-start`](../memory-session-start/SKILL.md), which consumes
  the scenes and profile this produces.
