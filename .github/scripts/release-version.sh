#!/usr/bin/env bash
# release-version.sh — decide what a run of release.yml is called.
#
#   release-version.sh <event> <ref> <sha> [cargo-toml]
#
# Prints `crate=<version in Cargo.toml>`, `version=<tag>` and
# `release=<true|false>`, one per line, for $GITHUB_OUTPUT.
#
#   workflow_dispatch on refs/heads/main   releases v<crate version>
#   push of refs/tags/v<crate version>     releases that tag
#   pull_request                           rehearses; never a release
#
# A release is always named after the version in Cargo.toml, because that is
# what the binaries report. Anything else is an error, before anything builds.

set -euo pipefail

die() { echo "::error::$*" >&2; exit 1; }

[ $# -ge 3 ] || die "usage: $0 <event> <ref> <sha> [cargo-toml]"
event="$1" ref="$2" sha="$3" manifest="${4:-Cargo.toml}"

crate="$(awk '
  /^\[/ { inside = ($0 == "[workspace.package]") }
  inside && /^version[[:space:]]*=/ { split($0, part, "\""); print part[2]; exit }
' "$manifest")"
# The version becomes a tag, a file name and a URL.
[[ "$crate" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]] \
  || die "$manifest: [workspace.package] version '$crate' is not a release version"

case "$event" in
  pull_request)
    version="v0.0.0-pr.${sha:0:12}" release=false ;;
  workflow_dispatch)
    [ "$ref" = "refs/heads/main" ] || die "run this workflow on main, not on $ref"
    version="v$crate" release=true ;;
  push)
    [ "$ref" = "refs/tags/v$crate" ] \
      || die "$ref does not match Cargo.toml, which says $crate. Set the version in a pull request first."
    version="v$crate" release=true ;;
  *) die "unexpected event $event" ;;
esac

printf 'crate=%s\nversion=%s\nrelease=%s\n' "$crate" "$version" "$release"
