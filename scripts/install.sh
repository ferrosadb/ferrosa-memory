#!/usr/bin/env bash
# install.sh — Ferrosa Memory: the free, standalone memory service.
#
#   curl -fsSL https://downloads.ferrosa.ai/memory/install.sh | bash
#
# Installs the ferrosa-memory-mcp server and the fmem CLI from a published
# release tarball, writes a config template, and prints exactly which files
# to edit to connect your MCP services. It installs nothing else: no VMs, no
# product components, no private-repo artifacts. (The full product install is
# install-full.sh, not documented here.)
#
# Environment overrides (all optional):
#   FERROSA_MEMORY_VERSION   release tag to install (default: latest)
#   FERROSA_MEMORY_PREFIX    install root (default: $HOME/.ferrosa-memory)
#   FERROSA_MEMORY_BASE_URL  release base URL
#                            (default: https://downloads.ferrosa.ai/memory)
#
# Exit 0 on success. Every failure prints what to do next and exits non-zero.

set -euo pipefail

VERSION="${FERROSA_MEMORY_VERSION:-latest}"
PREFIX="${FERROSA_MEMORY_PREFIX:-$HOME/.ferrosa-memory}"
BASE_URL="${FERROSA_MEMORY_BASE_URL:-https://downloads.ferrosa.ai/memory}"

log()  { printf 'ferrosa-memory install: %s\n' "$*" >&2; }
die()  { log "$*"; exit 1; }

# --- platform detection -------------------------------------------------------
os=$(uname -s | tr '[:upper:]' '[:lower:]')
arch=$(uname -m)
case "$os" in
  darwin) os=darwin ;;
  linux)
    # glibc and musl builds are interchangeable for statically-shaped service
    # binaries; prefer a musl asset when the release publishes one, and fall
    # back to gnu. FERROSA_MEMORY_LINUX_LIBC pins the choice.
    libc="${FERROSA_MEMORY_LINUX_LIBC:-}"
    if [ -z "$libc" ]; then
      libc=musl
      curl -fsI "$BASE_URL/releases/ferrosa-memory-$VERSION-aarch64-unknown-linux-musl.tar.gz" >/dev/null 2>&1 \
        || curl -fsI "$BASE_URL/releases/ferrosa-memory-$VERSION-$(uname -m)-unknown-linux-musl.tar.gz" >/dev/null 2>&1 \
        || libc=gnu
    fi
    os="linux-$libc" ;;
  *) die "unsupported OS: $os (macOS and Linux are supported)" ;;
esac
case "$arch" in
  arm64|aarch64) arch=aarch64 ;;
  x86_64|amd64)  arch=x86_64 ;;
  *) die "unsupported architecture: $arch" ;;
esac
target="${arch}-unknown-${os}"

# --- resolve the version -------------------------------------------------------
if [ "$VERSION" = "latest" ]; then
  log "resolving the latest release"
  VERSION=$(curl -fsSL "$BASE_URL/latest-version" 2>/dev/null) \
    || die "cannot resolve the latest version from $BASE_URL; set FERROSA_MEMORY_VERSION explicitly"
fi
[ -n "$VERSION" ] || die "empty version"
log "installing ferrosa-memory $VERSION ($target)"

# --- download and verify --------------------------------------------------------
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
asset="ferrosa-memory-${VERSION}-${target}.tar.gz"
curl -fsSL -o "$tmp/$asset" "$BASE_URL/releases/$asset" \
  || die "download failed: $BASE_URL/releases/$asset"
curl -fsSL -o "$tmp/SHA256SUMS" "$BASE_URL/releases/SHA256SUMS" \
  || die "cannot fetch SHA256SUMS"

expected=$(awk -v f="$asset" '$2 == f || $2 == "*" f {print $1}' "$tmp/SHA256SUMS")
[ -n "$expected" ] || die "$asset is not in SHA256SUMS"
# Verify from inside $tmp with the bare asset name, so the checksum line's
# path matches however the producer wrote it. shasum (present on macOS and
# perl installations) is tried FIRST: a stray /sbin/sha256sum on some systems
# is NOT coreutils and rejects `-c` with a usage error, which would otherwise
# read as a checksum mismatch.
line="$expected  $asset"
ok=0
if command -v shasum >/dev/null 2>&1; then
  (cd "$tmp" && shasum -a 256 -c <<<"$line" 2>/dev/null) && ok=1
fi
if [ "$ok" != "1" ] && command -v sha256sum >/dev/null 2>&1; then
  (cd "$tmp" && sha256sum -c <<<"$line" 2>/dev/null) && ok=1
fi
if [ "$ok" != "1" ] && ! command -v shasum >/dev/null 2>&1 && ! command -v sha256sum >/dev/null 2>&1; then
  die "no sha256sum or shasum on this system; refusing to install unverified"
fi
[ "$ok" = "1" ] || die "checksum mismatch for $asset"
log "checksum verified"

# --- install --------------------------------------------------------------------
mkdir -p "$PREFIX/bin" "$PREFIX/config" "$PREFIX/share"
tar -xzf "$tmp/$asset" -C "$tmp"
# The tarball holds bin/ferrosa-memory-mcp, bin/fmem and the example configs.
found=0
for dir in "$tmp" "$tmp"/*; do
  [ -d "$dir/bin" ] || continue
  install -m 755 "$dir/bin/ferrosa-memory-mcp" "$PREFIX/bin/" 2>/dev/null \
    || die "ferrosa-memory-mcp missing from the tarball"
  install -m 755 "$dir/bin/fmem" "$PREFIX/bin/" 2>/dev/null \
    || log "warning: fmem CLI not in the tarball; skipping"
  for example in "$dir"/examples/*.toml "$dir"/config/*.toml; do
    [ -f "$example" ] && install -m 644 "$example" "$PREFIX/share/"
  done
  found=1
  break
done
[ "$found" = "1" ] || die "the tarball has no bin/ directory"

# Config template: never overwrite an existing config.
config="$PREFIX/config/ferrosa-memory.toml"
if [ -f "$config" ]; then
  log "keeping the existing $config"
else
  template=$(ls "$PREFIX/share/"ferrosa-memory*.toml 2>/dev/null | head -1)
  [ -n "$template" ] && cp "$template" "$config" \
    || die "no example config in the tarball to seed $config"
  log "wrote $config (EDIT IT — see below)"
fi

# --- PATH note -------------------------------------------------------------------
case ":$PATH:" in
  *":$PREFIX/bin:"*) ;;
  *) log "add this to your shell profile:"
     log "    export PATH=\"$PREFIX/bin:\$PATH\"" ;;
esac

# --- the configuration instructions (the point of the whole script) --------------
cat >&2 <<EOF

────────────────────────────────────────────────────────────────────────────
Ferrosa Memory $VERSION installed to $PREFIX

NEXT: configure your MCP services. Two files.

1. The memory server — $config
   Edit contact_points to your Ferrosa instance:

       [ferrosa]
       contact_points = ["localhost:9042"]
       keyspace = "agent_memory"

   Then start it:

       $PREFIX/bin/ferrosa-memory-mcp        # stdio, or
       FERROSA_MEMORY_CONFIG=$config $PREFIX/bin/ferrosa-memory-mcp

2. Your agent's MCP config — the file your harness reads:

   Claude Code   ~/.claude.json or .mcp.json in the project:
       {"mcpServers": {"ferrosa-memory": {
         "command": "$PREFIX/bin/ferrosa-memory-mcp",
         "env": {"FERROSA_MEMORY_CONFIG": "$config"}}}}

   Codex         ~/.codex/config.toml:
       [mcp_servers.ferrosa-memory]
       command = "$PREFIX/bin/ferrosa-memory-mcp"

   Any MCP client: run the binary with FERROSA_MEMORY_CONFIG=$config
   and speak MCP over stdio (or serve HTTP — see $PREFIX/share/).

Verify:
    $PREFIX/bin/ferrosa-memory-mcp --version
    $PREFIX/bin/fmem doctor

Docs: https://github.com/ferrosadb/ferrosa-memory
────────────────────────────────────────────────────────────────────────────
EOF