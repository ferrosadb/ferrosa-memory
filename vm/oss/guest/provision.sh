#!/usr/bin/env bash
# Provision the OSS eval VM: build Ferrosa and ferrosa-memory from the mounted
# sources, then run them as supervised systemd services.
#
# Runs INSIDE the guest, as the Lima user (it uses sudo for apt and systemd).
# vm/oss/up.sh runs it; re-running it converges: every step checks what is
# there, changes only what differs, and restarts only the services whose
# binary or config changed. Nothing is deleted.
#
# Inputs (environment, set by up.sh):
#   FERROSA_SRC      read-only Ferrosa source tree        (default /src/ferrosa)
#   MEMORY_SRC       read-only public ferrosa-memory tree (default /src/exports/current)
#   FERROSA_SHA      commit the Ferrosa tree was taken from
#   MEMORY_SHA       commit the ferrosa-memory tree was exported from
#   EMBEDDINGS       ollama (default) | synthetic
set -euo pipefail

FERROSA_SRC=${FERROSA_SRC:-/src/ferrosa}
MEMORY_SRC=${MEMORY_SRC:-/src/exports/current}
FERROSA_SHA=${FERROSA_SHA:?FERROSA_SHA is required (up.sh sets it)}
MEMORY_SHA=${MEMORY_SHA:?MEMORY_SHA is required (up.sh sets it)}
EMBEDDINGS=${EMBEDDINGS:-ollama}

STATE=/var/lib/ferrosa-oss-eval
ETC=/etc/ferrosa-oss-eval
BIN=/opt/ferrosa-oss-eval/bin
GUEST_DIR="$MEMORY_SRC/vm/oss/guest"
TEMPLATES="$GUEST_DIR/templates"

# The embedder is Ollama serving nomic-embed-text-v2-moe: the repo's default
# provider and model, so the evals measure what a default install does. Pinned:
# the release asset by its published SHA-256, the model by its manifest digest.
# (llama.cpp's llama-server was tried first and dropped: it rejects input over
# the model's 512-token context with HTTP 400 where Ollama truncates, and the
# ingest path chunks at the default 6000 chars whatever max_input_chars says,
# so 676 of 1000 BRIGHT-Pro documents failed to ingest. Forge t_5876f544.)
OLLAMA_VERSION=v0.40.12
OLLAMA_ASSET=ollama-linux-arm64.tar.zst
OLLAMA_SHA256=eab411c311611fe0fcddf5ba73c68ea94a9571007b520d8708112348b87c0bd6
OLLAMA_DIR=/opt/ferrosa-oss-eval/ollama-$OLLAMA_VERSION
EMBED_MODEL=nomic-embed-text-v2-moe
# Digest observed on the first pull, 2026-11-19; a re-tagged model fails the pull.
EMBED_MODEL_DIGEST=${EMBED_MODEL_DIGEST:-ff9c2f10ef5e3722623a1b396e1e04efc27a93112c83e9b7b7b9ca1d05620965}

ME=$(id -un)
CHANGED_UNITS=()

log() { printf '[provision] %s\n' "$*"; }
die() { printf '[provision] FAILED: %s\n' "$*" >&2; exit 1; }

# Replace DST with SRC only when they differ; record UNIT as needing a restart.
install_if_changed() {
    local src=$1 dst=$2 mode=$3 unit=${4:-}
    [[ -f "$src" ]] || die "install_if_changed: $src does not exist"
    if [[ -f "$dst" ]] && cmp -s "$src" "$dst"; then
        return 0
    fi
    install -m "$mode" "$src" "$dst" || die "installing $dst"
    log "updated $dst"
    if [[ -n "$unit" ]]; then CHANGED_UNITS+=("$unit"); fi
}

render() {  # render TEMPLATE OUT [NAME=value ...]
    python3 -I "$GUEST_DIR/render.py" "$@" || die "rendering $(basename "$1")"
}

check_inputs() {
    [[ -f "$FERROSA_SRC/Cargo.toml" && -d "$FERROSA_SRC/ferrosa" ]] \
        || die "$FERROSA_SRC is not a Ferrosa source tree (is the mount there?)"
    [[ -f "$MEMORY_SRC/Cargo.toml" && -d "$MEMORY_SRC/crates/ferrosa-memory-mcp" ]] \
        || die "$MEMORY_SRC is not a ferrosa-memory source tree"
    case "$EMBEDDINGS" in ollama|synthetic) ;; *) die "EMBEDDINGS must be ollama or synthetic" ;; esac
}

install_packages() {
    local pkgs=(build-essential pkg-config perl git curl ca-certificates capnproto cmake
                python3 python3-venv python3-pip jq zstd)
    local missing=()
    for p in "${pkgs[@]}"; do
        dpkg-query -W -f='${Status}' "$p" 2>/dev/null | grep -q 'install ok installed' || missing+=("$p")
    done
    if (( ${#missing[@]} )); then
        log "apt installing: ${missing[*]}"
        sudo DEBIAN_FRONTEND=noninteractive apt-get update -qq || die "apt-get update"
        sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends "${missing[@]}" \
            >/dev/null || die "apt-get install ${missing[*]}"
    fi
}

install_rustup() {
    if [[ ! -x "$HOME/.cargo/bin/rustup" ]]; then
        log "installing rustup (the toolchain itself comes from each repo's rust-toolchain.toml)"
        curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs \
            | sh -s -- -y --profile minimal --default-toolchain none --no-modify-path \
            || die "rustup install"
    fi
    export PATH="$HOME/.cargo/bin:$PATH"
}

make_dirs() {
    sudo install -d -o "$ME" -g "$ME" -m 0755 "$STATE" "$STATE/ferrosa" "$STATE/ferrosa/data" \
        "$STATE/ferrosa/logs" "$STATE/memory" "$STATE/ollama" "$STATE/target" "$STATE/models" "$STATE/evals" /opt/ferrosa-oss-eval "$BIN" "$ETC" \
        || die "creating state directories"
    sudo install -d -o "$ME" -g "$ME" -m 0700 "$ETC/secrets" || die "creating $ETC/secrets"
    printf 'FERROSA_SHA=%s\nMEMORY_SHA=%s\nEMBEDDINGS=%s\n' "$FERROSA_SHA" "$MEMORY_SHA" "$EMBEDDINGS" \
        > "$STATE/sources.env"
}

build_ferrosa() {
    log "building ferrosa at ${FERROSA_SHA:0:12} (release, -p ferrosa -p ferrosa-ctl)"
    (cd "$FERROSA_SRC" && FERROSA_BUILD_SHA="$FERROSA_SHA" CARGO_TARGET_DIR="$STATE/target/ferrosa" \
        cargo build --release --locked -p ferrosa -p ferrosa-ctl) || die "ferrosa build"
    install_if_changed "$STATE/target/ferrosa/release/ferrosa" "$BIN/ferrosa" 0755 ferrosa-oss-db
    install_if_changed "$STATE/target/ferrosa/release/ferrosa-ctl" "$BIN/ferrosa-ctl" 0755
}

build_memory() {
    log "building ferrosa-memory at ${MEMORY_SHA:0:12} (release: mcp server, fmem, eval)"
    (cd "$MEMORY_SRC" && CARGO_TARGET_DIR="$STATE/target/memory" \
        cargo build --release --locked -p ferrosa-memory-mcp -p fmem-cli -p ferrosa-memory-eval) \
        || die "ferrosa-memory build"
    local b
    for b in ferrosa-memory-mcp ferrosa-memory migrate fmem ferrosa-memory-eval; do
        install_if_changed "$STATE/target/memory/release/$b" "$BIN/$b" 0755 \
            "$([[ $b == ferrosa-memory-mcp ]] && echo ferrosa-oss-memory)"
    done
}

install_ollama() {
    if [[ ! -x "$OLLAMA_DIR/bin/ollama" ]]; then
        local tmp="$STATE/$OLLAMA_ASSET.part"
        log "downloading Ollama $OLLAMA_VERSION"
        curl -fsSL --retry 3 -o "$tmp" \
            "https://github.com/ollama/ollama/releases/download/$OLLAMA_VERSION/$OLLAMA_ASSET" \
            || die "downloading $OLLAMA_ASSET"
        echo "$OLLAMA_SHA256  $tmp" | sha256sum -c --quiet - || die "$OLLAMA_ASSET does not match its pinned SHA-256"
        sudo install -d -o "$ME" -g "$ME" "$OLLAMA_DIR.partial" || die "creating $OLLAMA_DIR"
        tar --zstd -xf "$tmp" -C "$OLLAMA_DIR.partial" || die "extracting $OLLAMA_ASSET"
        mv "$OLLAMA_DIR.partial" "$OLLAMA_DIR" && rm -f "$tmp"
    fi
    "$OLLAMA_DIR/bin/ollama" --version >/dev/null 2>&1 || die "$OLLAMA_DIR/bin/ollama does not run"
}

# Pull the model through the running server (idempotent), then hold it to the
# pinned manifest digest when one is set.
pull_model() {
    local digest
    if ! OLLAMA_HOST=127.0.0.1:11434 "$OLLAMA_DIR/bin/ollama" show "$EMBED_MODEL" >/dev/null 2>&1; then
        log "pulling $EMBED_MODEL"
        OLLAMA_HOST=127.0.0.1:11434 "$OLLAMA_DIR/bin/ollama" pull "$EMBED_MODEL" >/dev/null || die "ollama pull $EMBED_MODEL"
    fi
    digest=$(curl -fsS http://127.0.0.1:11434/api/tags \
        | python3 -c 'import json,sys; m=[x for x in json.load(sys.stdin)["models"] if x["name"].split(":")[0]==sys.argv[1]]; print(m[0]["digest"] if m else "")' "$EMBED_MODEL") \
        || die "reading the model digest from Ollama"
    [[ -n "$digest" ]] || die "$EMBED_MODEL is not listed by Ollama after the pull"
    if [[ -n "$EMBED_MODEL_DIGEST" && "$digest" != "$EMBED_MODEL_DIGEST" ]]; then
        die "$EMBED_MODEL digest $digest is not the pinned $EMBED_MODEL_DIGEST"
    fi
    printf 'EMBED_MODEL=%s\nEMBED_MODEL_DIGEST=%s\nOLLAMA_VERSION=%s\n' "$EMBED_MODEL" "$digest" "$OLLAMA_VERSION" \
        >> "$STATE/sources.env"
}

ensure_secret() {  # ensure_secret NAME: a random value in $ETC/secrets/NAME, made once
    local f="$ETC/secrets/$1"
    if [[ ! -s "$f" ]]; then
        (umask 077 && python3 -c 'import secrets; print(secrets.token_hex(24))' > "$f") \
            || die "generating $1"
        log "generated secret $1 (not shown)"
    fi
}

embeddings_section() {
    if [[ "$EMBEDDINGS" == synthetic ]]; then
        printf '[embeddings]\nprovider = "synthetic"\nmodel = "synthetic-ci"\ndimensions = 768\n'
    else
        # The repo defaults, spelled out: no task prefixes, default chunking.
        printf '[embeddings]\nprovider = "ollama"\nollama_base_url = "http://127.0.0.1:11434"\n'
        printf 'model = "%s"\ndimensions = 768\n' "$EMBED_MODEL"
    fi
}

write_configs() {
    local stage="$ETC/secrets/.stage" admin="@file:$ETC/secrets/ferrosa-admin-password"
    mkdir -p -m 0700 "$stage"
    render "$TEMPLATES/ferrosa.toml.in" "$stage/ferrosa.toml" STATE="$STATE"
    install_if_changed "$stage/ferrosa.toml" "$ETC/ferrosa.toml" 0644 ferrosa-oss-db
    render "$TEMPLATES/ferrosa.env.in" "$stage/ferrosa.env" ETC="$ETC" ADMIN_PASSWORD="$admin" \
        FERROSA_SHA="$FERROSA_SHA"
    install_if_changed "$stage/ferrosa.env" "$ETC/secrets/ferrosa.env" 0600 ferrosa-oss-db
    render "$TEMPLATES/ferrosa-memory.toml.in" "$stage/ferrosa-memory.toml" ETC="$ETC" \
        ADMIN_PASSWORD="$admin" EMBEDDINGS="$(embeddings_section)"
    provision_tenant "$stage/ferrosa-memory.toml"
    install_if_changed "$stage/ferrosa-memory.toml" "$ETC/secrets/ferrosa-memory.toml" 0600 ferrosa-oss-memory
}

# The repo's own tenant provisioning (setup.sh runs the same command). It
# reconciles the config and, on first run only, generates the HTTP principals;
# the one-time plaintext client password goes straight to an owner-only file.
provision_tenant() {
    local config=$1 out="$ETC/secrets/.provision-tenant.out" client="$ETC/secrets/mcp-client.env"
    local auth="$ETC/secrets/http-auth.toml"
    # provision-tenant sets EVERY principal's tenant to the install's, which
    # would merge an eval run's per-suite tenants into it.
    if [[ -f "$auth" ]] && grep -q '^username = "eval-' "$auth"; then
        die "$auth holds eval-* principals (an eval run is in progress, or one died): finish it, or remove them with guest/eval-principal.py remove-prefix eval- (as this user, not with sudo)"
    fi
    if [[ -f "$auth" && ! -s "$client" ]]; then
        die "$auth exists but $client does not: the client password is unrecoverable. Remove $auth to re-provision"
    fi
    (umask 077 && "$BIN/ferrosa-memory" provision-tenant --config "$config" --auth-file "$auth" > "$out") \
        || die "ferrosa-memory provision-tenant"
    grep -q '^FERROSA_MEMORY_TENANT_ID=' "$out" || die "provision-tenant printed no tenant id"
    # Its stdout also carries progress lines ("backup ...", "wrote ..."); keep
    # only the KEY=VALUE lines, so the file is safe to parse as an env file.
    local keys='^FERROSA_MEMORY_(TENANT_ID|MCP_USER|MCP_PASSWORD)='
    if grep -q '^FERROSA_MEMORY_MCP_PASSWORD=' "$out"; then
        (umask 077 && grep -E "$keys" "$out" > "$client") || die "writing $client"
        log "provisioned HTTP principals; client credentials in $client (not shown)"
    elif grep -vqE "$keys" "$client"; then
        (umask 077 && grep -E "$keys" "$client" > "$client.new" && mv "$client.new" "$client") \
            || die "repairing $client"
        log "removed non KEY=VALUE lines from $client"
    fi
    rm -f "$out"
}

write_units() {
    local u stage="$ETC/secrets/.stage"
    render "$TEMPLATES/ferrosa-oss-db.service.in" "$stage/ferrosa-oss-db.service" USER="$ME" ETC="$ETC" BIN="$BIN" STATE="$STATE"
    render "$TEMPLATES/ferrosa-oss-memory.service.in" "$stage/ferrosa-oss-memory.service" USER="$ME" ETC="$ETC" BIN="$BIN" STATE="$STATE"
    render "$TEMPLATES/ferrosa-oss-embed.service.in" "$stage/ferrosa-oss-embed.service" USER="$ME" OLLAMA_DIR="$OLLAMA_DIR" STATE="$STATE"
    for u in ferrosa-oss-db ferrosa-oss-memory ferrosa-oss-embed; do
        if ! cmp -s "$stage/$u.service" "/etc/systemd/system/$u.service"; then
            sudo install -m 0644 "$stage/$u.service" "/etc/systemd/system/$u.service" || die "installing $u.service"
            CHANGED_UNITS+=("$u")
            log "updated $u.service"
        fi
    done
    sudo systemctl daemon-reload || die "systemctl daemon-reload"
}

wait_http() {  # wait_http URL SECONDS WHAT
    local i
    for ((i = 0; i < $2; i++)); do
        curl -fsS -o /dev/null "$1" 2>/dev/null && return 0
        sleep 1
    done
    die "$3 not ready at $1 after $2 s (journalctl -u for the unit says why)"
}

start_unit() {  # start_unit UNIT: enable, then start or (if changed) restart
    local unit=$1
    sudo systemctl enable --quiet "$unit" || die "enabling $unit"
    if [[ " ${CHANGED_UNITS[*]} " == *" $unit "* ]] && systemctl is-active --quiet "$unit"; then
        log "restarting $unit (binary or config changed)"
        sudo systemctl restart "$unit" || die "restarting $unit"
    else
        sudo systemctl start "$unit" || die "starting $unit"
    fi
}

# `migrate` is the bootstrap: it re-applies every DDL file, every time. Run it
# only while the keyspace does not exist (so it is created with RF 1); after
# that the server's own startup migrations own the schema. Re-applying 003's
# `ALTER TABLE co_occurs_with WITH extensions` to a populated table is refused
# by Ferrosa 358fe49cd (sstable writer: "row.cells must be sorted by col_idx")
# and once left the node not ready until restart.
run_migrations() {
    local mlog="$STATE/migrate.log"
    if "$BIN/migrate" --config "$ETC/secrets/ferrosa-memory.toml" --probe-only > "$STATE/migrate-probe.log" 2>&1; then
        log "keyspace agent_memory exists; the server applies any newer migrations at startup"
        return 0
    fi
    grep -q 'not visible in system_schema.keyspaces' "$STATE/migrate-probe.log" \
        || die "migrate --probe-only failed for a reason other than a missing keyspace (log: $STATE/migrate-probe.log)"
    log "applying migrations to a new keyspace (replication factor 1)"
    "$BIN/migrate" --config "$ETC/secrets/ferrosa-memory.toml" --ddl-dir "$MEMORY_SRC/ddl" \
        --replication-factor 1 > "$mlog" 2>&1 \
        || { grep -E 'ERROR|WARN|panicked' "$mlog" | head -20 >&2; die "migrate (full log: $mlog)"; }
    log "migrations applied: $(grep -c 'applying DDL' "$mlog") files (log: $mlog)"
}

main() {
    check_inputs
    install_packages
    install_rustup
    make_dirs
    build_ferrosa
    build_memory
    if [[ "$EMBEDDINGS" == ollama ]]; then install_ollama; fi
    ensure_secret ferrosa-admin-password
    write_configs
    write_units

    start_unit ferrosa-oss-db
    wait_http http://127.0.0.1:9090/readyz 180 "ferrosa"
    if [[ "$EMBEDDINGS" == ollama ]]; then
        start_unit ferrosa-oss-embed
        wait_http http://127.0.0.1:11434/api/version 120 "Ollama"
        pull_model
    fi
    run_migrations
    start_unit ferrosa-oss-memory
    wait_http http://127.0.0.1:18765/healthz/ready 300 "ferrosa-memory-mcp"
    log "ready: ferrosa ${FERROSA_SHA:0:12}, ferrosa-memory ${MEMORY_SHA:0:12}, embeddings $EMBEDDINGS"
}

main "$@"
