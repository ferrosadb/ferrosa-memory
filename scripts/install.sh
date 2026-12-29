#!/usr/bin/env bash
# install.sh — installs the open-source Ferrosa Memory.
#
#   curl -fsSL https://raw.githubusercontent.com/ferrosadb/ferrosa-memory/main/scripts/install.sh | bash
#
# Installs the ferrosa-memory-mcp server and the fmem CLI from a published
# release tarball, writes a config template, and prints exactly which files
# to edit to connect your MCP services. It installs nothing else. The binaries
# are built from this repository at the release's tag, so they are the same
# code a source build gives you.
#
# The tarballs are this repository's GitHub release assets, published by
# .github/workflows/release.yml when a version tag is pushed:
#   $BASE_URL/latest                      redirects to the newest release's tag
#   $BASE_URL/download/<tag>/<asset>      one tarball per target
#   $BASE_URL/download/<tag>/SHA256SUMS   the checksums of that tag's tarballs
#
# Environment overrides (all optional):
#   FERROSA_MEMORY_VERSION     release tag to install (default: latest)
#   FERROSA_MEMORY_PREFIX      install root (default: $HOME/.ferrosa-memory)
#   FERROSA_MEMORY_BASE_URL    release base URL, laid out as above (default:
#                              https://github.com/ferrosadb/ferrosa-memory/releases)
#   FERROSA_MEMORY_LINUX_LIBC  musl (default; the only libc a release ships)
#
# Exit 0 on success. Every failure prints what to do next and exits non-zero.

set -euo pipefail

VERSION="${FERROSA_MEMORY_VERSION:-latest}"
PREFIX="${FERROSA_MEMORY_PREFIX:-$HOME/.ferrosa-memory}"
BASE_URL="${FERROSA_MEMORY_BASE_URL:-https://github.com/ferrosadb/ferrosa-memory/releases}"
BASE_URL="${BASE_URL%/}"

log()  { printf 'ferrosa-memory install: %s\n' "$*" >&2; }
die()  { log "$*"; exit 1; }

# --- platform detection -------------------------------------------------------
os=$(uname -s | tr '[:upper:]' '[:lower:]')
arch=$(uname -m)
case "$os" in
  # Rust target triples: <arch>-apple-darwin, <arch>-unknown-linux-<libc>.
  darwin) os=apple-darwin ;;
  linux)
    # A release ships static musl binaries, which run on glibc and musl
    # systems alike. FERROSA_MEMORY_LINUX_LIBC names another libc for a feed
    # that publishes one; a release without that asset fails at the download.
    os="unknown-linux-${FERROSA_MEMORY_LINUX_LIBC:-musl}" ;;
  *) die "unsupported OS: $os (macOS and Linux are supported)" ;;
esac
case "$arch" in
  arm64|aarch64) arch=aarch64 ;;
  x86_64|amd64)  arch=x86_64 ;;
  *) die "unsupported architecture: $arch" ;;
esac
target="${arch}-${os}"

# --- resolve the version -------------------------------------------------------
if [ "$VERSION" = "latest" ]; then
  log "resolving the latest release"
  # $BASE_URL/latest redirects to .../tag/<tag>; the tag is the last segment
  # of where the redirects end. No API call, so no API rate limit.
  effective=$(curl -fsSL -o /dev/null -w '%{url_effective}' "$BASE_URL/latest" 2>/dev/null) \
    || die "cannot resolve the latest release from $BASE_URL/latest; set FERROSA_MEMORY_VERSION explicitly"
  VERSION="${effective##*/}"
  # With no release published the redirect ends at the release list, not a tag.
  case "$VERSION" in
    v[0-9]*) ;;
    *) die "no published release at $BASE_URL/latest (it led to $effective); set FERROSA_MEMORY_VERSION explicitly" ;;
  esac
fi
[ -n "$VERSION" ] || die "empty version"
log "installing ferrosa-memory $VERSION ($target)"

# --- download and verify --------------------------------------------------------
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
asset="ferrosa-memory-${VERSION}-${target}.tar.gz"
feed="$BASE_URL/download/$VERSION"
curl -fsSL -o "$tmp/$asset" "$feed/$asset" \
  || die "download failed: $feed/$asset (release $VERSION may not exist, or may have no build for $target)"
curl -fsSL -o "$tmp/SHA256SUMS" "$feed/SHA256SUMS" \
  || die "cannot fetch $feed/SHA256SUMS"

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
    || die "fmem missing from the tarball"
  for example in "$dir"/examples/*.toml "$dir"/config/*.toml; do
    [ -f "$example" ] && install -m 644 "$example" "$PREFIX/share/"
  done
  found=1
  break
done
[ "$found" = "1" ] || die "the $VERSION tarball has no bin/ directory: that release predates this installer; install a newer one"

# Config template: never overwrite an existing config. It holds the database
# password, so only its owner may read it. Earlier installers left it open to
# every user, and so are the backups made of it since.
config="$PREFIX/config/ferrosa-memory.toml"
if [ -f "$config" ]; then
  log "keeping the existing $config"
  for file in "$config" "$config".*.bak; do
    [ -f "$file" ] || continue
    [ -n "$(find -L "$file" \( -perm -040 -o -perm -020 -o -perm -004 -o -perm -002 \))" ] || continue
    if chmod 600 "$file"; then
      log "$file was readable by other users and can hold your database password; it is now readable by you only (mode 600)"
    else
      log "WARNING: $file is readable by other users and can hold your database password. Its mode could not be changed; run: chmod 600 $file"
    fi
  done
else
  # Named, not globbed: share/ also holds ferrosa-memory-http.toml and the
  # cluster example, and a glob seeds the config from whichever sorts first.
  template="$PREFIX/share/ferrosa-memory.example.toml"
  [ -f "$template" ] || die "ferrosa-memory.example.toml missing from the tarball; cannot seed $config"
  install -m 600 "$template" "$config"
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
Ferrosa Memory $VERSION (open source) installed to $PREFIX

NEXT: point memory at your database, then connect your agents.

1. The memory server — $config
   Edit contact_points to your Ferrosa instance:

       [ferrosa]
       contact_points = ["localhost:9042"]
       keyspace = "agent_memory"

   No Ferrosa instance yet? This installer does not install one. Get it with:

       curl -fsSL https://www.ferrosa.ai/install.sh | bash -s -- --service --no-password

2. Your agents. This connects Claude Code and Codex, after asking:

       $PREFIX/bin/fmem harness setup

   Or add the server yourself. Your agent starts it; you do not run it.

   Claude Code   ~/.claude.json or .mcp.json in the project:
       {"mcpServers": {"ferrosa-memory": {
         "command": "$PREFIX/bin/ferrosa-memory-mcp",
         "env": {"FERROSA_MEMORY_CONFIG": "$config"}}}}

   Codex         ~/.codex/config.toml:
       [mcp_servers.ferrosa-memory]
       command = "$PREFIX/bin/ferrosa-memory-mcp"
       env = { FERROSA_MEMORY_CONFIG = "$config" }

   Any MCP client: run the binary with FERROSA_MEMORY_CONFIG=$config
   and speak MCP over stdio (or serve HTTP — see $PREFIX/share/).

Verify, with the database running:
    $PREFIX/bin/fmem doctor

Docs: https://github.com/ferrosadb/ferrosa-memory
────────────────────────────────────────────────────────────────────────────
EOF