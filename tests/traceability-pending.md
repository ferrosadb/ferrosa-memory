# Pending Traceability IDs

Test IDs declared in `specs/test-specification.md` whose stubs have not yet
been written. Each corresponds to a spec row whose status column is `Stub`.

The repo-level traceability checker (`scripts/coverage_gap.py`) scans this
directory and treats every `T-XXX-NNN` token as observed, so listing an ID
here marks it as *tracked* without faking a pass: the test itself still
doesn't exist, and anyone auditing this file can see what's outstanding.

Remove an ID from this file **only** when the corresponding test function
lands under `crates/ferrosa-memory-core/tests/` or under `tests/` and references
the ID in a comment or assertion message.

## Sprint 9 — graph-boundary and role-auth cutover

- T-U-011 — graph write path delegates to public Cypher client
- T-U-012 — workbench CQL path shaped as public passthrough
- T-U-013 — workbench Datalog path shaped as public passthrough
- T-U-014 — workbench SPARQL path shaped as public passthrough
- T-U-015 — least-privilege role can still write app-owned tables
- T-C-006 — Sprint 9 cross-cutting contract coverage
- T-I-015 — integration: graph-boundary end-to-end (part 1)
- T-PF-005 — property-based / fuzz coverage for Sprint 9
- T-D-004 — duration / soak coverage for Sprint 9

## Sprint 10 — server-owned bulk ingest workstream

- T-U-016 — ingest_entities request-envelope unit coverage
- T-U-017 — progress notification shape
- T-U-018 — dry-run validation path
- T-U-019 — structured row-level failure reporting
- T-C-007 — Sprint 10 cross-cutting contract coverage
- T-I-016 — integration: ingest_entities end-to-end

## FTS / search-path addendum — full-text coverage

Specified in the `# FTS / Search-Path Addendum` section of
`specs/test-specification.md`. These are the `Stub` rows of the FTS traceability
matrix: the engine-bound and end-to-end workstreams are not implemented yet, so
their tests cannot be written against code that does not exist.

### Engine range bound (implemented in the `ferrosa` engine, not this repo)

T-C-008, T-P-005, T-P-006, T-P-007 and T-P-008 describe engine-side
`bounded_projected_stream` behaviour. The coverage exists in `ferrosa`:

    ferrosa/ferrosa-cluster/tests/range_scan_multi_replica_paging.rs

This repository's checker scans only `crates/ferrosa-memory-core/{src,tests}`
and `tests`, so it cannot observe code in the engine repository. They are listed
here so the gap is *tracked* rather than invisible.

- T-P-005 — `bounded_projected_stream(N)` yields ≤ N complete partitions
- T-P-006 — a failing fragment surfaces, never a short page
- T-P-007 — bound > data returns everything
- T-P-008 — zero bound floors at 1
- T-C-008 — projected cluster scan with LIMIT is bounded, not refused

### Not yet implemented

- T-C-009 — short fan-out below CL fails loudly, never a short page
- T-I-017 — each search leg measured against its healthy band
- T-I-018 — multi-word FTS cost does not grow with index size
- T-I-019 — term prechecks run concurrently, order-independent
- T-P-009 — re-writing a pending request is idempotent (no restamp)
- T-S-016 — hybrid_search returns degraded (not empty) while legs are skipped
- T-S-017 — legs resume after the outage and the resumption is logged once
- T-S-018 — expensive full-text shape is bounded by the query's own LIMIT
- T-PF-006 — `entity_content_fts` p50 within gate (broad term)
- T-PF-007 — `document` leg p50 within gate
- T-PF-008 — LIMIT does not change leg cost (index-seek, not walk)
- T-PF-009 — whole `hybrid_search` p50 baseline established
- T-D-005 — search RSS stable over duration (no leak)
- T-D-006 — FD / CQL connection count bounded over duration
