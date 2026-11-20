#!/usr/bin/env bash
# check-control-path-budget.sh -- fail when a control-carrying SettingEngine is
# built or sized outside the one place that owns the budget.
#
# The packet budget's NUMBER lives once, in `path::budget::SCTP_PACKET_BYTES`,
# and its APPLICATION lives once, in `path::settings::ControlSettingEngine`. What
# used to hold the second half together was a doc comment:
#
#     "Every `SettingEngine` that builds a peer connection carrying the control
#      channel must pass through here"
#
# ... and a site was missed anyway. The listener was budgeted and the app was
# not, so a session was admitted, showed no workers, and then dropped. A comment
# is a convention, not an enforcement. This guard is the enforcement.
#
# It scans the Rust sources of one tree and fails on
#
#   * `SettingEngine::default()` / `SettingEngineBuilder::new()` -- a raw
#     engine, the bypass, in webrtc 0.17's form and 0.21's. A type cannot
#     revoke it: both are public API of the WebRTC crate, so any caller may
#     build one. This guard is what notices the one that did.
#   * `.set_sctp_mtu(` / `.with_sctp_mtu(` -- a bare packet size set outside
#     the module that owns the number.
#
# Both library forms stay in the patterns while any consumer of this script may
# still be on either: a guard that only knew the old form passed every site
# written for the new one.
#
# ... except inside the shared crate that DEFINES the one way, which is this
# script's own crate. There the raw engine and the one `set_sctp_mtu` ARE the
# budget's single application point, not a bypass.
#
# A deliberate exception carries `control-budget-ok: <reason>` on the same line.
# Every allowlisted line is printed on each run, so the exceptions stay visible
# rather than silently skipped.
#
# This script lives in ferrosa-peer-path, the crate that owns the budget, on
# purpose: every repository that builds on the crate runs this same script in
# its CI, so "budgeted" has one definition as well as one number, and there is
# one command to run locally and in CI.
#
# Usage:  check-control-path-budget.sh [TREE_DIR]
#         TREE_DIR defaults to the git work tree this crate is checked out in.
# Exit 0 clean, 1 on a violation, 2 on misuse.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
crate_dir="$(cd "$here/.." && pwd)"

tree="${1:-}"
if [ -z "$tree" ]; then
  tree="$(git -C "$crate_dir" rev-parse --show-toplevel 2>/dev/null || true)"
  [ -n "$tree" ] || tree="$(pwd)"
fi
if [ ! -d "$tree" ]; then
  echo "check-control-path-budget: '$tree' is not a directory" >&2
  exit 2
fi
tree="$(cd "$tree" && pwd -P)"
shared_src="$(cd "$crate_dir/src" && pwd -P)"

raw_re='SettingEngine::default[[:space:]]*\(|SettingEngineBuilder::new[[:space:]]*\('
mtu_re='\.(set|with)_sctp_mtu[[:space:]]*\('
marker_re='control-budget-ok:[[:space:]]*[^[:space:]]'

files_list="$(mktemp)"
trap 'rm -f "$files_list"' EXIT

if git -C "$tree" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  # Tracked files only, which is what CI checks out and what the repo is.
  git -C "$tree" ls-files -z -- '*.rs' > "$files_list"
else
  find "$tree" -type f -name '*.rs' -not -path '*/.git/*' -not -path '*/target/*' \
    -print0 > "$files_list"
fi

scanned=0
violations=0
allowed=0

while IFS= read -r -d '' rel; do
  case "$rel" in
    /*) abs="$rel" ;;
    *)  abs="$tree/$rel" ;;
  esac
  # The one place the budget is applied is not a bypass.
  case "$abs/" in
    "$shared_src/"*) continue ;;
  esac
  [ -f "$abs" ] || continue
  scanned=$((scanned + 1))
  lineno=0
  while IFS= read -r line || [ -n "$line" ]; do
    lineno=$((lineno + 1))
    # A line that is only a comment names the pattern, it does not use it.
    trimmed="${line#"${line%%[![:space:]]*}"}"
    case "$trimmed" in '//'*) continue ;; esac
    problem=""
    if [[ "$line" =~ $raw_re ]]; then
      problem="builds a raw settings engine instead of the shared factory"
    elif [[ "$line" =~ $mtu_re ]]; then
      problem="sets SCTP_PACKET_BYTES outside the shared crate that owns it"
    fi
    [ -n "$problem" ] || continue
    if [[ "$line" =~ $marker_re ]]; then
      allowed=$((allowed + 1))
      echo "allowlisted: $rel:$lineno: ${trimmed}"
      continue
    fi
    violations=$((violations + 1))
    echo "::error file=$rel,line=$lineno::$problem"
    echo "  $rel:$lineno: ${trimmed}"
  done < "$abs"
done < "$files_list"

if [ "$scanned" -eq 0 ]; then
  echo "check-control-path-budget: no Rust sources under '$tree' -- refusing to pass on nothing" >&2
  exit 2
fi

if [ "$violations" -gt 0 ]; then
  echo
  echo "check-control-path-budget: $violations unbudgeted construction(s)."
  echo "Build control-carrying settings through the one factory:"
  echo "    ferrosa_peer_path::settings::ControlSettingEngine::new()"
  echo "If a site is deliberate (a test that must build the raw size), end its line"
  echo "with 'control-budget-ok: <reason>'."
  exit 1
fi
echo "check-control-path-budget: $scanned Rust source(s) clean, $allowed allowlisted line(s)."
