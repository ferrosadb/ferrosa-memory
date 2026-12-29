#!/usr/bin/env bash
# test-release-version.sh — checks for release-version.sh. No network, no build.

set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
sha=0123456789abcdef0123456789abcdef01234567

manifest() { # <version>
  printf '[package]\nversion = "9.9.9"\n[workspace.package]\nversion = "%s"\n[workspace.dependencies]\nversion = "8.8.8"\n' "$1" > "$work/Cargo.toml"
}
run() { bash "$here/release-version.sh" "$1" "$2" "$sha" "$work/Cargo.toml" 2>&1; }

accepts() { # <event> <ref> <version> <release>
  local out
  out="$(run "$1" "$2")" || { echo "FAIL: $1 $2 refused: $out"; exit 1; }
  if ! grep -qx "version=$3" <<<"$out" || ! grep -qx "release=$4" <<<"$out"; then
    echo "FAIL: $1 $2 gave: $out"; exit 1
  fi
  echo "ok: $1 $2 is $3 (release=$4)"
}
refuses() { # <event> <ref> <text>
  local out
  if out="$(run "$1" "$2")"; then echo "FAIL: $1 $2 accepted: $out"; exit 1; fi
  grep -qF "$3" <<<"$out" || { echo "FAIL: $1 $2 refused for another reason: $out"; exit 1; }
  echo "ok: $1 $2 refused"
}

manifest 1.2.3
accepts workflow_dispatch refs/heads/main v1.2.3 true
accepts push refs/tags/v1.2.3 v1.2.3 true
accepts pull_request refs/pull/7/merge v0.0.0-pr.0123456789ab false
refuses workflow_dispatch refs/heads/topic "run this workflow on main"
refuses push refs/tags/v1.2.4 "does not match Cargo.toml"
refuses push refs/tags/1.2.3 "does not match Cargo.toml"
refuses schedule refs/heads/main "unexpected event"
manifest 1.3.0-rc.1
accepts workflow_dispatch refs/heads/main v1.3.0-rc.1 true
manifest '1.2.3; touch x'
refuses workflow_dispatch refs/heads/main "is not a release version"
manifest ''
refuses workflow_dispatch refs/heads/main "is not a release version"
