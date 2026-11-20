#!/bin/bash
# Tests for scripts/backup_manifest_status.py, the retention classifier in
# scripts/backup-memory.sh (t_35925d6d). The local backup log said
# "10 good" while the status file said "last clean backup: never": all ten
# were 2026-08 dumps written before manifests carried a `degraded` flag, and a
# missing flag read as clean. Only an explicit `"degraded": false` is good.
set -u
STATUS="$(cd "$(dirname "$0")/.." && pwd)/scripts/backup_manifest_status.py"
fail=0
expect() { # name want manifest-content (or __none__ / __unreadable__)
  local d out
  d=$(mktemp -d)
  case "$3" in
    __none__) ;;
    __unreadable__) printf '{"degraded": fal' > "$d/_manifest.json" ;;
    *) printf '%s' "$3" > "$d/_manifest.json" ;;
  esac
  out=$(python3 -I "$STATUS" "$d" 2>"$d.err")
  if [ "$out" != "$2" ]; then
    echo "FAIL $1: got '$out', want '$2'"; fail=1
  elif [ "$2" = unverified ] && [ ! -s "$d.err" ]; then
    echo "FAIL $1: unverified with no reason on stderr"; fail=1
  else
    echo "ok   $1"
  fi
  rm -rf "$d" "$d.err"
}
expect "an explicit clean manifest is good"                 good       '{"degraded": false, "tables": {}}'
expect "a degraded manifest is degraded"                    degraded   '{"degraded": true, "tables": {}}'
expect "a manifest with no degraded flag is unverified"     unverified '{"tables": {}}'
expect "a non-boolean degraded flag is unverified"          unverified '{"degraded": "no"}'
expect "an unreadable manifest is unverified"               unverified __unreadable__
expect "a directory with no manifest is unverified"         unverified __none__
exit $fail
