# Memory Guide — How to Build Knowledge

You have a semantic memory system. Use it BEFORE grep, find, or reading files. It should be your first source of context, not a fallback.

## Session Start

1. Call `check` with the current branch/context — act on any triggered intentions
2. Call `search` with what you're working on — recall prior knowledge
3. Tell the user what you remember
4. Do this BEFORE reading files or grepping

## Searching (Memory First)

- **`search`** — your primary search. Fuses many signals (phonetic, vector, fold, **scene**, **profile**, **foresight**, document BM25, warmth, pagerank, Datalog frontier). If it returns what you need, you're done — no grep/find/read needed.
- If results are insufficient, the response suggests deeper tools
- Only fall back to file-system tools if memory genuinely doesn't have what you need

## Storing Knowledge

- **`ingest`** — Prefer this for durable knowledge. It automatically decides CREATE/UPDATE/SUPERSEDE/SKIP. To change an entry, ingest under its exact name and type; under another no entry's text is overwritten.
- **`upsert`** — Valid low-level write path when you already know the exact entity shape and do not want smart conflict handling.
- Store insights, decisions, relationships, and facts — not raw file contents
- The system learns what's worth keeping

## Creating Connections

- **`edge`** — Link related entities. After learning 2+ related facts, connect them
- Edge types: `depends_on`, `contains`, `part_of`, `related_to`, `calls`, `implements`, `uses`, `references`
- Connected facts are knowledge. Isolated facts are just data.
- **`edges_add`** — When you discover multiple relationships at once

## Intentions (Prospective Memory)

- **`intend`** — "Remember to do X when Y happens"
- **`check`** — At session start and when context changes
- **`done`** — Mark done when acted on
- Trigger types: Topic (keyword match), FilePattern (file glob), Duration (time delay), Context (condition)

## Time-Bounded Facts (Foresight)

- **`set_foresight`** — "X holds until Y" / "plan Z starts on D". Records a fact with a
  validity window (`valid_from` / `valid_until`, optional RFC3339 timestamps).
- Search surfaces it **only while valid at now** — expired deadlines and not-yet-active
  plans are filtered out automatically, so stale facts never pollute context.
- Use for code freezes, deprecations, deadlines, temporary constraints.
- Retrieve via normal `search` (active facts appear as `result_type: "foresight"`).
- See [`docs/recall-quality.md`](docs/recall-quality.md#time-bounded-foresight).

## What Happens Automatically

You don't have to manage these — a background **dream cycle** runs periodically and builds
them for free shortly after you ingest related entities:

- **Scenes** — clusters of 3+ related entities folded into a coherent, retrievable unit. A
  search that matches a scene returns it *and expands to its members*. Scenes match both
  lexically and semantically (centroid embedding).
- **Profiles** — a per-session gist injected into every search as always-on context.
- **Edges** — `CO_OCCURS` connections discovered between co-occurring entities.

Force a pass at wrap-up with `consolidate` (or the `/consolidate-wrapup` skill). See
[`docs/recall-quality.md`](docs/recall-quality.md#automatic-consolidation).

## Going Deeper

The core tools above cover 90% of cases. When you hit limits, responses suggest what to try:

| Situation | Tool suggested |
|-----------|---------------|
| Need nearby raw context | `ctx_search`, then `ctx_window` |
| Reusing sub-call output | `memo`, then `memo_store` after a miss |
| `search` returns few results | `recurse` (multi-pass decomposed search) |
| `explore` finds few edges | `spread` (broader associative recall) |
| "How does X relate to Y?" | `chain` (shortest path) |
| Need transitive/inferred relationships | `derive` (Datalog inference) |
| Have your own rules to run over the graph | `evaluate` (read-only; your rules only, full-arity tuples) |
| Need scoring or next-context prediction | `importance`, `predict` |
| Need cleanup or quality checks | `duplicates`, `consolidate` |
| Need governance / operator state | `rules`, `claims`, `approvals`, `aliases`, `explain`, `ruleset` |
| Need derived facts promoted or listed | `pred_promote`, `derived_cache` |
| 10+ new entities, no edges discovered | `consolidate` (discover CO_OCCURS patterns) |

## Feedback: When Memory Falls Short

**If you had to use grep, find, or read files to get context that SHOULD have been in memory, call `outcome` with:**

```json
{
  "program_type": "retrieval_miss",
  "task_complexity": "description of what you were looking for",
  "success": false,
  "latency_ms": 0
}
```

Every retrieval miss trains the system to store that kind of information in the future. This feedback loop is how the memory system improves.

## What NOT to Do

- Don't grep/find/read files before checking memory
- Don't default to `upsert` when `ingest` can handle conflict semantics for you
- Don't store every sentence — store the insight worth remembering
- Don't skip edge creation — unconnected entities are wasted knowledge
- Don't ignore `check` — that's where your future self left you notes
- Don't call `consolidate` after every entity — it already runs automatically on a periodic tick; only *force* it (or `/consolidate-wrapup`) at the end of significant learning
