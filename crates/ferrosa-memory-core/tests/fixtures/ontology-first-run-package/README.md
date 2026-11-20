# Vendored ontology package: `ferrosa.first-run` 0.4.0

A byte-for-byte copy of a real converted ontology package, so
`rule_palette::tests::the_real_converted_package_imports_end_to_end` runs in
the default test set instead of needing a checkout outside this repo.

## Provenance

- Source repository: `https://github.com/bkearns/ferrosa-ontology`, the
  `ferrosa-ontology-datalog-share` checkout
- Commit: `3061cccd9b718c72b0b92bee974b32a032de5289`
  (2026-10-17, "feat(ontology): the entity namespace is fai:, not ferrosa:")
- Vendored: 2026-10-30
- Files copied: `manifest.json`, `vocab/ferrosa/{core,composition,infrastructure}.jsonld`,
  `predicates/ferrosa-setup.json`, `rules/setup/{first-run,missing-health}.dl`,
  `help/ferrosa/setup-to-first-run.md`, `fixtures/setup-facts.json`.
  This README is the only file that is not upstream.

Every resource's SHA-256 is pinned in `manifest.json`, and the test runs the
real `validate_package`, so an edited copy fails the test with a digest
mismatch. Do not hand-edit these files.

## Refreshing

1. Check out the new upstream commit of the package.
2. Copy the files listed above over these, unchanged.
3. Check them: `shasum -a 256` each file and compare against the
   `sha256` values in the copied `manifest.json`.
4. Update the commit and date above, and the expected term ids in the test if
   the vocabulary changed.
