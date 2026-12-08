#!/usr/bin/env bash
# test-install.sh — the install test for install.sh.
#
# Runs the installer the way a user would (curl-equivalent: BASE_URL pointed at
# a local file server over a locally built tarball) and asserts the effect:
# the binaries land, run, the config template is written without clobbering an
# existing one, and the configuration instructions name real files.
#
# Usage:
#   scripts/test-install.sh                       # build + test locally
#   FERROSA_INSTALL_TARBALL=path scripts/test-install.sh   # use a given tarball
#   FERROSA_INSTALL_VM=tart|linux scripts/test-install.sh  # run inside a VM
#
# Inside a VM (the release gate), the same script runs with no arguments:
# it expects the tarball and install.sh already copied in, or a BASE_URL.
#
# Exit 0 when every assertion holds.

set -euo pipefail
REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

fail() { echo "test-install: FAIL — $*" >&2; exit 1; }
pass() { echo "test-install: ok — $*"; }

# --- 1. produce the artifact under test ----------------------------------------
TARBALL="${FERROSA_INSTALL_TARBALL:-}"
if [ -z "$TARBALL" ]; then
  echo "test-install: building the release tarball (this is the CI path)"
  (cd "$REPO_ROOT" && cargo build --release -p ferrosa-memory-mcp -p fmem-cli) \
    || fail "release build"
  target="$(uname -m | sed 's/arm64/aarch64/;s/x86_64/x86_64/')-unknown-$(uname -s | tr '[:upper:]' '[:lower:]' | sed 's/darwin/darwin/;s/linux/linux-musl/')"
  stage="$WORK/stage"
  mkdir -p "$stage/bin" "$stage/examples"
  install -m 755 "$REPO_ROOT/target/release/ferrosa-memory-mcp" "$stage/bin/"
  install -m 755 "$REPO_ROOT/target/release/fmem" "$stage/bin/" 2>/dev/null || true
  cp "$REPO_ROOT"/config/*.toml "$stage/examples/" 2>/dev/null || true
  version="vtest.$(date +%s)"
  asset="ferrosa-memory-${version}-${target}.tar.gz"
  tar -czf "$WORK/$asset" -C "$stage" bin examples
  (cd "$WORK" && shasum -a 256 "$asset" > SHA256SUMS 2>/dev/null || sha256sum "$asset" > SHA256SUMS)
  echo "$version" > "$WORK/latest-version"
  # The installer fetches $BASE_URL/releases/<asset>; lay the work dir out that way.
  mkdir -p "$WORK/releases"
  mv "$WORK/$asset" "$WORK/releases/"
  mv "$WORK/SHA256SUMS" "$WORK/releases/"
  TARBALL="$WORK"
else
  version="${FERROSA_INSTALL_VERSION:?FERROSA_INSTALL_VERSION required with FERROSA_INSTALL_TARBALL}"
  target="${FERROSA_INSTALL_TARGET:?FERROSA_INSTALL_TARGET required with FERROSA_INSTALL_TARBALL}"
  asset="ferrosa-memory-${version}-${target}.tar.gz"
  # FERROSA_INSTALL_TARBALL is a directory laid out like the release feed:
  # releases/<asset> + releases/SHA256SUMS (the layout the installer fetches).
  mkdir -p "$WORK/releases"
  [ -f "$TARBALL/releases/$asset" ] && cp "$TARBALL/releases/$asset" "$WORK/releases/" \
    || fail "no $asset under $TARBALL/releases/"
  [ -f "$TARBALL/releases/SHA256SUMS" ] && cp "$TARBALL/releases/SHA256SUMS" "$WORK/releases/" \
    || fail "no SHA256SUMS under $TARBALL/releases/"
  echo "$version" > "$WORK/latest-version"
fi
pass "artifact ready: $asset"

# --- 2. run the installer against it --------------------------------------------
prefix="$WORK/prefix"
FERROSA_MEMORY_BASE_URL="file://$WORK" \
FERROSA_MEMORY_PREFIX="$prefix" \
FERROSA_MEMORY_VERSION="$version" \
  bash "$REPO_ROOT/scripts/install.sh" > "$WORK/install.out" 2> "$WORK/install.err" \
  || { cat "$WORK/install.err" >&2; fail "installer exited non-zero"; }
pass "installer exited 0"

# file:// URLs need curl's file support; if the environment lacks it the test
# itself is the finding.
if ! grep -q "installed to" "$WORK/install.err"; then
  fail "installer printed no completion banner (curl file:// unsupported?)"
fi
pass "completion banner printed"

# --- 3. the effect: binaries run -------------------------------------------------
[ -x "$prefix/bin/ferrosa-memory-mcp" ] || fail "ferrosa-memory-mcp not installed"
"$prefix/bin/ferrosa-memory-mcp" --version > "$WORK/version.out" 2>&1 \
  || fail "ferrosa-memory-mcp --version failed: $(cat "$WORK/version.out")"
pass "ferrosa-memory-mcp runs: $(head -1 "$WORK/version.out")"

if [ -x "$prefix/bin/fmem" ]; then
  "$prefix/bin/fmem" --help > /dev/null 2>&1 || fail "fmem --help failed"
  pass "fmem CLI runs"
fi

# --- 4. the config template: written, and never clobbering -----------------------
config="$prefix/config/ferrosa-memory.toml"
[ -f "$config" ] || fail "no config template written"
pass "config template written"

echo "# my own config, do not touch" > "$config"
FERROSA_MEMORY_BASE_URL="file://$WORK" \
FERROSA_MEMORY_PREFIX="$prefix" \
FERROSA_MEMORY_VERSION="$version" \
  bash "$REPO_ROOT/scripts/install.sh" > /dev/null 2>&1 \
  || fail "second install (idempotent path) exited non-zero"
grep -q "my own config" "$config" || fail "the second install clobbered an existing config"
pass "re-install keeps an existing config"

# --- 5. the instructions name real paths ------------------------------------------
for needle in "$config" "ferrosa-memory-mcp" "contact_points"; do
  grep -q -- "$needle" "$WORK/install.err" || fail "instructions do not mention $needle"
done
pass "configuration instructions name the config, the binary, and contact_points"

# The instructions must NOT promise private-repo things.
if grep -qiE "ferrosa-memory-private|trust_zone|cohort|connector" "$WORK/install.err"; then
  fail "instructions leak private-repo concepts"
fi
pass "instructions are free-tier only"

echo "test-install: ALL CHECKS PASSED"