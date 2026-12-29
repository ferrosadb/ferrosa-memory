#!/usr/bin/env bash
# The list of secret shapes is a copy. The canonical one is
# crates/secret-patterns/secret-patterns.json in ferrosadb/forge, and a change
# made only here would be lost with the next copy. To take over a new version,
# copy the file and put its digest below.
set -euo pipefail

copy=crates/ferrosa-memory-core/src/secret_patterns/secret-patterns.json
expected=9fdbbc2a8afe2d6140c99a6c0bf9f2a853a4bf33a27951329a331e32339ab0d1

cd "$(dirname "$0")/.."
if command -v sha256sum >/dev/null; then
  actual=$(sha256sum "$copy")
else
  actual=$(shasum -a 256 "$copy")
fi
actual=${actual%% *}
if [[ "$actual" != "$expected" ]]; then
  echo "check-secret-patterns: FAIL: $copy is not the canonical copy ($actual)" >&2
  exit 1
fi
echo "check-secret-patterns: ok"
