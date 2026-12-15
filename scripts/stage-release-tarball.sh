#!/usr/bin/env bash
# stage-release-tarball.sh — build one release tarball for one target triple.
#
#   scripts/stage-release-tarball.sh <target> <bin-dir> <version> <out-dir>
#
# Writes <out-dir>/ferrosa-memory-<version>-<target>.tar.gz and prints its path.
# This is the only place the tarball's layout is decided: the release workflow
# and scripts/test-install.sh both call it, so the installer is always tested
# against the layout a release ships.
#
# Layout inside the tarball (no wrapper directory), which is what
# scripts/install.sh reads:
#   bin/ferrosa-memory-mcp               the MCP server
#   bin/fmem                             the CLI
#   examples/ferrosa-memory.example.toml the config template install.sh seeds
#   examples/<name>.toml                 the other config templates
#   LICENSE, NOTICE
#
# A missing binary or template is an error, never a smaller tarball: a release
# that ships less than the last one must fail here, not on a user's machine.

set -euo pipefail

die() { echo "stage-release-tarball: $*" >&2; exit 1; }

[ $# -eq 4 ] || die "usage: $0 <target> <bin-dir> <version> <out-dir>"
TARGET="$1"
BIN_DIR="$2"
VERSION="$3"
OUT_DIR="$4"
REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"

[ -n "$TARGET" ] || die "empty target"
[ -n "$VERSION" ] || die "empty version"
[ -d "$BIN_DIR" ] || die "no such bin dir: $BIN_DIR"

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
mkdir -p "$STAGE/bin" "$STAGE/examples" "$OUT_DIR"

for bin in ferrosa-memory-mcp fmem; do
  [ -x "$BIN_DIR/$bin" ] || die "missing binary: $BIN_DIR/$bin"
  install -m 755 "$BIN_DIR/$bin" "$STAGE/bin/$bin"
done

TEMPLATE="$REPO_ROOT/config/ferrosa-memory.example.toml"
[ -f "$TEMPLATE" ] || die "missing config template: $TEMPLATE"
install -m 644 "$TEMPLATE" "$STAGE/examples/"

examples=0
for example in "$REPO_ROOT"/examples/*.toml; do
  [ -f "$example" ] || continue
  install -m 644 "$example" "$STAGE/examples/"
  examples=$((examples + 1))
done
[ "$examples" -gt 0 ] || die "no config templates under $REPO_ROOT/examples"

for doc in LICENSE NOTICE; do
  [ -f "$REPO_ROOT/$doc" ] || die "missing $doc"
  install -m 644 "$REPO_ROOT/$doc" "$STAGE/$doc"
done

ASSET="ferrosa-memory-${VERSION}-${TARGET}.tar.gz"
tar -czf "$OUT_DIR/$ASSET" -C "$STAGE" bin examples LICENSE NOTICE
[ -s "$OUT_DIR/$ASSET" ] || die "tar wrote an empty $OUT_DIR/$ASSET"
echo "$OUT_DIR/$ASSET"
