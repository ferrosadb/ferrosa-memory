#!/usr/bin/env bash
# Create (or start) the `ferrosa-oss-eval` Lima VM and provision it from source.
#
#   vm/oss/up.sh [--ferrosa-src DIR] [--rev REV] [--embeddings ollama|synthetic]
#                [--no-provision]
#
# Runs on the macOS host. Re-running converges: the VM is created once, the
# memory tree is exported once per commit, and guest/provision.sh rebuilds and
# restarts only what changed. It touches no other Lima instance.
#
# --ferrosa-src  Ferrosa checkout (default: ../ferrosa beside this repository).
#                Mounted read-only at create time; a different path later needs
#                `limactl delete ferrosa-oss-eval` first.
# --rev          ferrosa-memory commit to build (default HEAD). The tree comes
#                from `git archive`, so uncommitted changes are NOT built. In a
#                checkout that carries the public exporter, the tree is the
#                public export of REV; otherwise this checkout is the public
#                tree and REV is archived as is.
set -euo pipefail

VM=ferrosa-oss-eval
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
CACHE="${FERROSA_OSS_EVAL_CACHE:-$HOME/.cache/ferrosa-oss-eval}"
HOST_PORTS=(29042 29090 53971)

ferrosa_src="$(cd "$REPO/.." && pwd)/ferrosa"
rev=HEAD
embeddings=ollama
provision=true

log() { printf '[up] %s\n' "$*" >&2; }  # stderr: stdout carries function results
die() { printf '[up] FAILED: %s\n' "$*" >&2; exit 1; }

while [[ $# -gt 0 ]]; do
    case "$1" in
        --ferrosa-src) ferrosa_src="${2:?--ferrosa-src needs a value}"; shift 2 ;;
        --rev) rev="${2:?--rev needs a value}"; shift 2 ;;
        --embeddings) embeddings="${2:?--embeddings needs a value}"; shift 2 ;;
        --no-provision) provision=false; shift ;;
        -h|--help) sed -n '2,18p' "$0"; exit 0 ;;
        *) die "unknown option $1" ;;
    esac
done

command -v limactl >/dev/null || die "limactl is not installed"
[[ -f "$ferrosa_src/Cargo.toml" ]] || die "$ferrosa_src is not a Ferrosa checkout (use --ferrosa-src)"
ferrosa_src="$(cd "$ferrosa_src" && pwd)"

vm_status() { limactl list --format '{{.Status}}' "$VM" 2>/dev/null || true; }

# Export the memory tree for REV into $CACHE/memory-<sha12>, once per commit,
# and point $CACHE/current at it (relative, so it resolves inside the guest).
export_memory() {
    local sha out
    sha="$(git -C "$REPO" rev-parse --verify "$rev^{commit}")" || die "cannot resolve --rev $rev"
    out="$CACHE/memory-${sha:0:12}"
    mkdir -p "$CACHE"
    if [[ ! -f "$out/.complete" ]]; then
        rm -rf "$out.partial"
        if [[ -f "$REPO/scripts/public-export.py" ]]; then
            log "exporting the public tree of ${sha:0:12} with scripts/public-export.py"
            python3 "$REPO/scripts/public-export.py" --rev "$sha" --out "$out.partial" >&2 \
                || die "public export of $sha"
        else
            log "archiving ${sha:0:12} (this checkout is the public tree)"
            mkdir -p "$out.partial"
            git -C "$REPO" archive "$sha" | tar -x -C "$out.partial" || die "git archive $sha"
        fi
        echo "$sha" > "$out.partial/.complete"
        rm -rf "$out" && mv "$out.partial" "$out"
    fi
    ln -sfn "memory-${sha:0:12}" "$CACHE/current.tmp" && mv -fh "$CACHE/current.tmp" "$CACHE/current"
    echo "$sha"
}

ferrosa_sha() {
    local sha
    sha="$(git -C "$ferrosa_src" rev-parse HEAD)" || die "cannot read the Ferrosa commit in $ferrosa_src"
    if [[ -n "$(git -C "$ferrosa_src" status --porcelain --untracked-files=no)" ]]; then
        log "WARNING: $ferrosa_src has uncommitted changes; the build includes them, recorded as $sha-dirty"
        sha="$sha-dirty"
    fi
    echo "$sha"
}

create_vm() {
    local p
    for p in "${HOST_PORTS[@]}"; do
        if lsof -nP -iTCP:"$p" -sTCP:LISTEN >/dev/null 2>&1; then
            die "host port $p is already in use; free it or change lima.yaml"
        fi
    done
    log "creating $VM (Ubuntu 24.04 arm64, vz)"
    limactl create --name "$VM" --tty=false \
        --set ".mounts = [{\"location\": \"$ferrosa_src\", \"mountPoint\": \"/src/ferrosa\", \"writable\": false},
                          {\"location\": \"$CACHE\", \"mountPoint\": \"/src/exports\", \"writable\": false}]" \
        "$HERE/lima.yaml" || die "limactl create"
}

main() {
    local memory_sha fsha status
    memory_sha="$(export_memory)"
    fsha="$(ferrosa_sha)"
    status="$(vm_status)"
    if [[ -z "$status" ]]; then create_vm; status=Stopped; fi
    if [[ "$status" != Running ]]; then
        log "starting $VM"
        limactl start --tty=false "$VM" || die "limactl start $VM"
    fi
    if [[ "$provision" == false ]]; then log "VM up; provisioning skipped"; return; fi
    log "provisioning (ferrosa ${fsha:0:12}, ferrosa-memory ${memory_sha:0:12}, embeddings $embeddings)"
    limactl shell --workdir / "$VM" -- env FERROSA_SHA="$fsha" MEMORY_SHA="$memory_sha" \
        EMBEDDINGS="$embeddings" bash /src/exports/current/vm/oss/guest/provision.sh \
        || die "guest provisioning (see output above)"
    log "up: CQL 127.0.0.1:29042, Ferrosa web 127.0.0.1:29090, memory MCP http://127.0.0.1:53971/mcp"
}

main
