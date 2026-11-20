#!/usr/bin/env bash
# Run the evals that need no paid API against the VM's live memory server.
#
# Runs INSIDE the guest (vm/oss/run-evals.sh calls it). Writes every report
# under $STATE/evals/runs/<stamp>/ and a summary.md beside them.
#
# Knobs (environment):
#   BRIGHT_SPLITS     BRIGHT-Pro splits                    (default "biology economics")
#   BRIGHT_MAX_DOCS   corpus cap per split; only examples whose gold docs all
#                     fall inside it are scored             (default 1000)
#   BRIGHT_EXAMPLES   examples per split                    (default 25)
#   MEMORYBENCH_CASES MemoryBench (balanced) cases          (default 50)
#   FUSION_PROFILES   profiles to ablate on the first split (default: all eight)
#   MCP_BATCH         documents per ingest request          (default 2)
#   MEMORYBENCH_BATCH the same for MemoryBench              (default 1)
#   SKIP_DOWNLOAD=1   reuse corpora already downloaded
set -euo pipefail

STATE=/var/lib/ferrosa-oss-eval
BIN=/opt/ferrosa-oss-eval/bin
MEMORY_SRC=${MEMORY_SRC:-/src/exports/current}
MCP_URL=http://127.0.0.1:18765/mcp

BRIGHT_SPLITS=${BRIGHT_SPLITS:-biology economics}
BRIGHT_MAX_DOCS=${BRIGHT_MAX_DOCS:-1000}
BRIGHT_EXAMPLES=${BRIGHT_EXAMPLES:-25}
MEMORYBENCH_CASES=${MEMORYBENCH_CASES:-50}

STAMP=$(date -u +%Y%m%dT%H%M%SZ)
RUN="$STATE/evals/runs/$STAMP"
WORK="$STATE/evals"              # cwd: the scripts resolve .eval-corpus against it
export FERROSA_EVAL_CORPUS_VENV="$WORK/.venv"

log() { printf '[evals] %s\n' "$*"; }
die() { printf '[evals] FAILED: %s\n' "$*" >&2; exit 1; }

timed() {  # timed NAME CMD...: run, log the wall time to $RUN/timings.tsv
    local name=$1 start rc; shift
    start=$(date +%s)
    log "running $name"
    set +e; "$@" > "$RUN/$name.log" 2>&1; rc=$?; set -e
    printf '%s\t%s\t%s\n' "$name" "$(( $(date +%s) - start ))" "$rc" >> "$RUN/timings.tsv"
    (( rc == 0 )) || die "$name exited $rc; see $RUN/$name.log"
}

# Each MCP suite runs as its own principal with a fresh tenant
# (guest/eval-principal.py): the server owns the session over HTTP and ignores
# a caller's session_id (ferrosa-memory-core dispatch.rs resolve_session_id),
# so without this every suite, and every earlier run, would share one scope.
# The principals are removed when the run ends (a server restart); their data
# stays.
PRINCIPALS="eval-$STAMP"

use_principal() {  # use_principal SUITE: add eval-<stamp>-SUITE and export its credentials
    local user="$PRINCIPALS-$1" cred="$RUN/.cred-$1.env" i
    python3 -I "$MEMORY_SRC/vm/oss/guest/eval-principal.py" add "$user" "$cred" >> "$RUN/principals.log" \
        || die "adding principal $user"
    sudo systemctl reload ferrosa-oss-memory || die "reloading the memory server's auth file"
    load_client "$cred"
    for ((i = 0; i < 30; i++)); do
        [[ "$(mcp_status)" == 200 ]] && return 0
        sleep 1
    done
    die "principal $user was not accepted within 30 s of the reload"
}

mcp_status() {  # HTTP status of an initialize as the current principal; password via stdin
    printf 'user = "%s:%s"\n' "$FMEM_EVAL_MCP_USER" "$FMEM_EVAL_MCP_PASSWORD" \
        | curl -s -o /dev/null -w '%{http_code}' -K - -H 'Content-Type: application/json' \
            -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"oss-eval","version":"1"}}}' \
            "$MCP_URL"
}

# Removing a tenant cannot be applied by SIGHUP: the server refuses it
# ("auth tenant set changed: a tenant was removed; restart required"), and then
# refuses every later reload too. So removal restarts the server.
remove_principals() {
    local i
    if python3 -I "$MEMORY_SRC/vm/oss/guest/eval-principal.py" remove-prefix "$PRINCIPALS" >> "$RUN/principals.log" 2>&1 \
        && sudo systemctl restart ferrosa-oss-memory; then
        for ((i = 0; i < 120; i++)); do
            curl -fsS -o /dev/null "${MCP_URL%/mcp}/healthz/ready" 2>/dev/null && break
            sleep 1
        done
        ((i < 120)) || printf '[evals] WARNING: memory server not ready 120 s after the cleanup restart\n' >&2
    else
        printf '[evals] WARNING: could not remove principals %s*; remove them with guest/eval-principal.py and restart ferrosa-oss-memory\n' "$PRINCIPALS" >&2
    fi
    rm -f "$RUN"/.cred-*.env
}

load_client() {  # load_client FILE: export FMEM_EVAL_MCP_* from a KEY=VALUE file
    local file=$1
    [[ -s "$file" ]] || die "$file missing"
    # Parsed, not sourced: a value is data, never shell.
    client_value() {
        local v
        v=$(grep -m1 "^$1=" "$file" | cut -d= -f2-) && [[ -n "$v" ]] || die "$file has no $1"
        printf '%s' "$v"
    }
    FMEM_EVAL_MCP_USER=$(client_value FERROSA_MEMORY_MCP_USER)
    FMEM_EVAL_MCP_PASSWORD=$(client_value FERROSA_MEMORY_MCP_PASSWORD)
    FMEM_EVAL_MCP_TENANT_ID=$(client_value FERROSA_MEMORY_TENANT_ID)
    export FMEM_EVAL_MCP_URL="$MCP_URL" FMEM_EVAL_MCP_USER FMEM_EVAL_MCP_PASSWORD FMEM_EVAL_MCP_TENANT_ID
}

official() { "$MEMORY_SRC/scripts/run-official-evals.sh" "$@"; }

fixture_smoke() {
    timed fixture-smoke-lexical "$BIN/ferrosa-memory-eval" fixture-smoke --backend lexical --suite all --json
    use_principal fixture
    # fixture-smoke takes the MCP password only as a flag; it is visible in
    # this guest's process table for the length of the run, and nowhere else.
    timed fixture-smoke-mcp "$BIN/ferrosa-memory-eval" fixture-smoke --backend mcp-http --suite all --json \
        --mcp-url "$MCP_URL" --mcp-user "$FMEM_EVAL_MCP_USER" --mcp-password "$FMEM_EVAL_MCP_PASSWORD"
}

download() {
    [[ "${SKIP_DOWNLOAD:-0}" == 1 ]] && return 0
    # Its own venv: download-eval-corpora.sh installs huggingface_hub only when
    # it creates the venv, so sharing run-official-evals.sh's (created first)
    # leaves the module missing.
    local dl=(env FERROSA_EVAL_CORPUS_VENV="$WORK/.venv-download" "$MEMORY_SRC/scripts/download-eval-corpora.sh")
    timed download-bright-pro "${dl[@]}" --corpus bright-pro --output-dir "$WORK/.eval-corpus"
    timed download-memorybench "${dl[@]}" --corpus memorybench --memorybench-variant balanced \
        --output-dir "$WORK/.eval-corpus"
}

# Ingest batches are kept small: with embed_missing the server embeds every
# chunk inside the request (sequentially, ~0.25 s each on this VM's CPU
# Ollama), and both 100- and 10-document batches overran the server's default
# 30 s request limit (HTTP 504). The limit is left at its default.
MCP_BATCH=${MCP_BATCH:-2}
MEMORYBENCH_BATCH=${MEMORYBENCH_BATCH:-1}   # its documents are longer
declare -A BRIGHT_SESSION BRIGHT_CRED

bright_pro() {
    local split session
    for split in $BRIGHT_SPLITS; do
        timed "bright-pro-bm25-local-$split" official bright-pro --backend bm25-local --split "$split" \
            --limit-examples "$BRIGHT_EXAMPLES" --mcp-max-docs "$BRIGHT_MAX_DOCS" --include-cases \
            --output-dir "$RUN/bright-pro-bm25-local-$split"
        session=$(python3 -c 'import uuid; print(uuid.uuid4())')
        BRIGHT_SESSION[$split]=$session
        use_principal "bright-$split"
        BRIGHT_CRED[$split]="$RUN/.cred-bright-$split.env"
        timed "bright-pro-mcp-$split" official bright-pro --backend mcp-http --split "$split" \
            --limit-examples "$BRIGHT_EXAMPLES" --mcp-max-docs "$BRIGHT_MAX_DOCS" --mcp-session-id "$session" \
            --mcp-batch-size "$MCP_BATCH" --mcp-embed-missing --mcp-no-rerank --mcp-query-decomposition none --include-cases \
            --output-dir "$RUN/bright-pro-mcp-$split"
    done
}

memorybench() {
    local session
    session=$(python3 -c 'import uuid; print(uuid.uuid4())')
    use_principal memorybench
    timed memorybench-mcp official memorybench --backend mcp-http --memorybench-variant balanced \
        --limit-cases "$MEMORYBENCH_CASES" --mcp-session-id "$session" --mcp-batch-size "$MEMORYBENCH_BATCH" --mcp-embed-missing \
        --mcp-no-rerank --mcp-query-decomposition none --include-cases --output-dir "$RUN/memorybench-mcp"
}

# Reuses the first split's ingest (same tenant and session, so the same deterministic
# entity ids, and the same corpus cap and examples), so the rows differ only in
# fusion weights. The ablation script also fixes candidate_limit=50, which the
# main run leaves at the server default, so its `default` row need not match.
fusion_ablations() {
    local split=${BRIGHT_SPLITS%% *}
    [[ -n "${BRIGHT_SESSION[$split]:-}" ]] || die "no BRIGHT-Pro session for $split to ablate"
    load_client "${BRIGHT_CRED[$split]}"
    timed fusion-ablations env FMEM_EVAL_OUTPUT_DIR="$RUN/fusion-ablations" \
        FMEM_EVAL_BRIGHT_SESSION_ID="${BRIGHT_SESSION[$split]}" FMEM_EVAL_BRIGHT_SPLIT="$split" \
        FMEM_EVAL_LIMIT_EXAMPLES="$BRIGHT_EXAMPLES" FMEM_EVAL_MCP_MAX_DOCS="$BRIGHT_MAX_DOCS" \
        FMEM_EVAL_FUSION_PROFILES="${FUSION_PROFILES:-default bm25-only semantic-only bm25-semantic bm25-semantic-workspace bm25-semantic-phonetic bm25-semantic-phonetic-workspace all}" \
        "$MEMORY_SRC/scripts/run-fusion-ablations.sh"
}

main() {
    mkdir -p "$RUN"
    cd "$WORK"
    cp "$STATE/sources.env" "$RUN/sources.env"
    trap remove_principals EXIT
    curl -fsS -o /dev/null "${MCP_URL%/mcp}/healthz/ready" || die "memory server is not ready"
    timed official-self-test official --self-test
    fixture_smoke
    download
    bright_pro
    memorybench
    fusion_ablations
    python3 -I "$MEMORY_SRC/vm/oss/guest/summarize.py" "$RUN" > "$RUN/summary.md" || die "summarizing $RUN"
    log "done: $RUN/summary.md"
    echo "$RUN"
}

main "$@"
