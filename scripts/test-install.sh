#!/usr/bin/env bash
# test-install.sh — the install test for install.sh.
#
# Runs the installer the way a user would (curl-equivalent: BASE_URL pointed at
# a file:// feed over a tarball staged by stage-release-tarball.sh) and asserts
# the effect: the binaries land, run, the config template is written without
# clobbering an existing one, and the configuration instructions name real
# files.
#
# Usage:
#   scripts/test-install.sh                       # build + test locally
#   FERROSA_INSTALL_TARBALL=dir FERROSA_INSTALL_VERSION=v FERROSA_INSTALL_TARGET=t \
#     scripts/test-install.sh                     # test a feed already staged
#
# The second form is what .github/workflows/release.yml runs on every target
# before anything is published. Neither form covers resolving "latest", which
# needs a real redirect; the release workflow checks that against the published
# release.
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
  # The name the installer will ask for on this machine: it always asks for
  # musl on Linux, whatever libc this local build happens to link.
  case "$(uname -s)" in
    Darwin) target="$(uname -m | sed 's/arm64/aarch64/')-apple-darwin" ;;
    Linux)  target="$(uname -m | sed 's/arm64/aarch64/')-unknown-linux-musl" ;;
    *) fail "unsupported OS: $(uname -s)" ;;
  esac
  version="vtest.$(date +%s)"
  asset="ferrosa-memory-${version}-${target}.tar.gz"
  # The installer fetches $BASE_URL/download/<version>/<asset>; stage it there.
  feed="$WORK/download/$version"
  bash "$REPO_ROOT/scripts/stage-release-tarball.sh" \
    "$target" "$REPO_ROOT/target/release" "$version" "$feed" > /dev/null \
    || fail "staging the tarball"
  (cd "$feed" && { shasum -a 256 "$asset" > SHA256SUMS 2>/dev/null || sha256sum "$asset" > SHA256SUMS; }) \
    || fail "writing SHA256SUMS"
else
  version="${FERROSA_INSTALL_VERSION:?FERROSA_INSTALL_VERSION required with FERROSA_INSTALL_TARBALL}"
  target="${FERROSA_INSTALL_TARGET:?FERROSA_INSTALL_TARGET required with FERROSA_INSTALL_TARBALL}"
  asset="ferrosa-memory-${version}-${target}.tar.gz"
  # FERROSA_INSTALL_TARBALL is a directory laid out like the release feed:
  # download/<version>/<asset> + download/<version>/SHA256SUMS.
  feed="$WORK/download/$version"
  mkdir -p "$feed"
  [ -f "$TARBALL/download/$version/$asset" ] \
    || fail "no $asset under $TARBALL/download/$version/"
  cp "$TARBALL/download/$version/$asset" "$feed/"
  [ -f "$TARBALL/download/$version/SHA256SUMS" ] \
    || fail "no SHA256SUMS under $TARBALL/download/$version/"
  cp "$TARBALL/download/$version/SHA256SUMS" "$feed/"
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

[ -x "$prefix/bin/fmem" ] || fail "fmem not installed"
"$prefix/bin/fmem" --help > /dev/null 2>&1 || fail "fmem --help failed"
pass "fmem CLI runs"

# --- 4. the config template: written, and never clobbering -----------------------
config="$prefix/config/ferrosa-memory.toml"
[ -f "$config" ] || fail "no config template written"
cmp -s "$config" "$REPO_ROOT/config/ferrosa-memory.example.toml" \
  || fail "the config was not seeded from config/ferrosa-memory.example.toml"
pass "config template written from ferrosa-memory.example.toml"

# It holds the database password.
owner_only() { [ -n "$(find "$1" -perm 600)" ]; }
owner_only "$config" || fail "the config is open to other users: $(ls -l "$config")"
pass "the config is readable by its owner only"

echo "# my own config, do not touch" > "$config"
# As earlier installers left it, with a backup made since.
cp "$config" "$config.20250101-000000.bak"
chmod 644 "$config" "$config.20250101-000000.bak"
FERROSA_MEMORY_BASE_URL="file://$WORK" \
FERROSA_MEMORY_PREFIX="$prefix" \
FERROSA_MEMORY_VERSION="$version" \
  bash "$REPO_ROOT/scripts/install.sh" > /dev/null 2> "$WORK/upgrade.err" \
  || { cat "$WORK/upgrade.err" >&2; fail "second install (idempotent path) exited non-zero"; }
grep -q "my own config" "$config" || fail "the second install clobbered an existing config"
pass "re-install keeps an existing config"
for file in "$config" "$config.20250101-000000.bak"; do
  owner_only "$file" || fail "re-install left $file open to other users: $(ls -l "$file")"
  grep -qF "$file was readable by other users" "$WORK/upgrade.err" \
    || fail "re-install did not say that it restricted $file"
done
pass "re-install restricts an open config and its backups, and says so"

# --- 5. the instructions name real paths ------------------------------------------
for needle in "$config" "ferrosa-memory-mcp" "contact_points"; do
  grep -q -- "$needle" "$WORK/install.err" || fail "instructions do not mention $needle"
done
pass "configuration instructions name the config, the binary, and contact_points"

# Every server entry they print carries the config: one that does not is a server
# that cannot find its database.
entries=$(grep -cE 'command"?[:=] *"|command = ' "$WORK/install.err")
configured=$(grep -cE '"FERROSA_MEMORY_CONFIG": "|FERROSA_MEMORY_CONFIG = "' "$WORK/install.err")
[ "$entries" -ge 2 ] && [ "$entries" = "$configured" ] \
  || fail "$entries server entries are printed and $configured name the config"
pass "every printed server entry names the config"

# --- 6. the printed command connects an agent ---------------------------------------
home="$WORK/home"
mkdir -p "$home/.codex"
"$prefix/bin/fmem" harness setup --yes --home "$home" > "$WORK/setup.out" 2>&1 \
  || fail "fmem harness setup failed: $(cat "$WORK/setup.out")"
for needle in "$prefix/bin/ferrosa-memory-mcp" "$config"; do
  grep -qF -- "$needle" "$home/.codex/config.toml" || fail "the Codex entry does not name $needle"
done
pass "fmem harness setup connects Codex to the installed server and config"

# Every ferrosadb repository the instructions name is this one.
other=$(grep -oE 'github\.com/ferrosadb/[A-Za-z0-9._-]+' "$WORK/install.err" | sort -u \
  | grep -vx 'github.com/ferrosadb/ferrosa-memory' || true)
[ -z "$other" ] || fail "instructions name another repository: $other"
pass "instructions name this repository only"

echo "test-install: ALL CHECKS PASSED"