#!/bin/bash
set -euo pipefail

BASE_URL="${FERROSA_MEMORY_BASE_URL:-http://127.0.0.1:18765}"
# Viz is unauthenticated and loopback-only; it stays plaintext HTTP by design
# (see VizConfig: no TLS fields, comment in config.rs).
VIZ_URL="${FERROSA_MEMORY_VIZ_URL:-http://127.0.0.1:18766/viz}"
GRAPH_URL="${FERROSA_MEMORY_GRAPH_URL:-http://127.0.0.1:17474}"
USERNAME="${FERROSA_MEMORY_USER:-ferrosa_user}"
PASSWORD="${FERROSA_MEMORY_PASSWORD:-ferrosa_user}"
ADMIN_USER="${FERROSA_MEMORY_ADMIN_USER:-ferrosa_admin}"
ADMIN_PASSWORD="${FERROSA_MEMORY_ADMIN_PASSWORD:-ferrosa_admin}"

# TLS: the default BASE_URL is plaintext HTTP on loopback. When the server
# terminates TLS, set FERROSA_MEMORY_BASE_URL=https://... and point
# FERROSA_MEMORY_TLS_CACERT at its certificate (default: .runtime/tls/mcp.crt).
# FERROSA_MEMORY_TLS_CACERT=insecure skips verification for ad-hoc debugging.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
FERROSA_MEMORY_TLS_CACERT="${FERROSA_MEMORY_TLS_CACERT:-${REPO_ROOT}/.runtime/tls/mcp.crt}"

CURL_TLS_OPTS=()
if [[ "${BASE_URL}" == https://* ]]; then
  if [[ "${FERROSA_MEMORY_TLS_CACERT}" == "insecure" ]]; then
    CURL_TLS_OPTS=(-k)
  else
    [[ -r "${FERROSA_MEMORY_TLS_CACERT}" ]] || {
      printf 'FAIL: TLS cert not readable: %s\n' "${FERROSA_MEMORY_TLS_CACERT}" >&2
      exit 1
    }
    CURL_TLS_OPTS=(--cacert "${FERROSA_MEMORY_TLS_CACERT}")
  fi
fi
# Viz is plaintext by design — never apply TLS opts to it.

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT

say() {
  printf '%s\n' "$*"
}

fail() {
  printf 'FAIL: %s\n' "$*" >&2
  exit 1
}

auth_curl() {
  if [[ ${#CURL_TLS_OPTS[@]} -gt 0 ]]; then
    curl -sS "${CURL_TLS_OPTS[@]}" -u "${USERNAME}:${PASSWORD}" "$@"
  else
    curl -sS -u "${USERNAME}:${PASSWORD}" "$@"
  fi
}

admin_curl() {
  if [[ ${#CURL_TLS_OPTS[@]} -gt 0 ]]; then
    curl -sS "${CURL_TLS_OPTS[@]}" -u "${ADMIN_USER}:${ADMIN_PASSWORD}" "$@"
  else
    curl -sS -u "${ADMIN_USER}:${ADMIN_PASSWORD}" "$@"
  fi
}

health_curl() {
  if [[ ${#CURL_TLS_OPTS[@]} -gt 0 ]]; then
    curl -sS "${CURL_TLS_OPTS[@]}" "$@"
  else
    curl -sS "$@"
  fi
}

say "== Ferrosa Memory smoke on ${BASE_URL} =="

LIVE="$(health_curl "${BASE_URL}/healthz/live" || true)"
[[ "${LIVE}" == "ok" ]] || fail "live probe failed: ${LIVE}"
say "live: ok"

READY="$(health_curl "${BASE_URL}/healthz/ready" || true)"
[[ "${READY}" == "ready" ]] || fail "ready probe failed: ${READY}"
say "ready: ready"

VIZ_HEAD="$(curl -sS "${VIZ_URL}" || true)"
VIZ_HEAD="${VIZ_HEAD:0:64}"
[[ "${VIZ_HEAD}" == *"<!DOCTYPE html>"* ]] || fail "viz did not return HTML"
say "viz: html"

auth_curl -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}' \
  "${BASE_URL}/mcp" > "${TMP_DIR}/tools.json"
python3 - "${TMP_DIR}/tools.json" <<'PY'
import json, sys
data = json.load(open(sys.argv[1], "r", encoding="utf-8"))
tools = data["result"]["tools"]
assert any(tool["name"] == "edge" for tool in tools), "edge missing from compact tools/list"
assert any(tool["name"] == "turn_chain" for tool in tools), "turn_chain missing from tools/list"
print(f"tools/list: {len(tools)} tools")
PY

auth_curl -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"metrics","arguments":{}}}' \
  "${BASE_URL}/mcp" > "${TMP_DIR}/metrics.json"
TENANT_ID="$(python3 - "${TMP_DIR}/metrics.json" <<'PY'
import json
import sys

data = json.load(open(sys.argv[1], "r", encoding="utf-8"))
if "error" in data:
    raise SystemExit(data["error"])
payload = json.loads(data["result"]["content"][0]["text"])
print(payload["tenant_id"])
PY
)"
say "metrics: tenant ${TENANT_ID}"

SMOKE_RUN_ID="$(python3 - <<'PY'
import uuid
print(uuid.uuid4())
PY
)"
SESSION_ID="$(python3 - <<'PY'
import uuid
print(uuid.uuid4())
PY
)"

cat > "${TMP_DIR}/upsert-source.json" <<EOF
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"upsert_entity","arguments":{"session_id":"${SESSION_ID}","entity_name":"smoke-${SMOKE_RUN_ID}-source","entity_type":"concept","context_snippet":"Isolated smoke source entity for run ${SMOKE_RUN_ID}","confidence":1.0}}}
EOF
auth_curl -H 'content-type: application/json' \
  --data @"${TMP_DIR}/upsert-source.json" \
  "${BASE_URL}/mcp" > "${TMP_DIR}/upsert-source-result.json"
SRC_ID="$(python3 - "${TMP_DIR}/upsert-source-result.json" <<'PY'
import json
import sys

data = json.load(open(sys.argv[1], "r", encoding="utf-8"))
payload = json.loads(data["result"]["content"][0]["text"])
print(payload["entity_id"])
PY
)"

cat > "${TMP_DIR}/upsert-destination.json" <<EOF
{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"upsert_entity","arguments":{"session_id":"${SESSION_ID}","entity_name":"smoke-${SMOKE_RUN_ID}-destination","entity_type":"concept","context_snippet":"Isolated smoke destination entity for run ${SMOKE_RUN_ID}","confidence":1.0}}}
EOF
auth_curl -H 'content-type: application/json' \
  --data @"${TMP_DIR}/upsert-destination.json" \
  "${BASE_URL}/mcp" > "${TMP_DIR}/upsert-destination-result.json"
DST_ID="$(python3 - "${TMP_DIR}/upsert-destination-result.json" <<'PY'
import json
import sys

data = json.load(open(sys.argv[1], "r", encoding="utf-8"))
payload = json.loads(data["result"]["content"][0]["text"])
print(payload["entity_id"])
PY
)"
say "upsert_entity smoke fixture: pass"

cat > "${TMP_DIR}/create-edge.json" <<EOF
{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"edge","arguments":{"session_id":"${SESSION_ID}","src_entity_id":"${SRC_ID}","dst_entity_id":"${DST_ID}","edge_type":"references","weight":0.75}}}
EOF
auth_curl -H 'content-type: application/json' \
  --data @"${TMP_DIR}/create-edge.json" \
  "${BASE_URL}/mcp" > "${TMP_DIR}/create-edge-result.json"
python3 - "${TMP_DIR}/create-edge-result.json" <<'PY'
import json, sys
data = json.load(open(sys.argv[1], "r", encoding="utf-8"))
text = data["result"]["content"][0]["text"]
payload = json.loads(text)
assert payload["created"] is True, "create_edge did not return created=true"
print("create_edge: pass")
PY

cat > "${TMP_DIR}/graph-readback.json" <<EOF
{"query":"MATCH (a:Entity {tenant_id: '${TENANT_ID}', session_id: '${SESSION_ID}', entity_id: '${SRC_ID}'})-[r:TYPED_EDGE {tenant_id: '${TENANT_ID}', session_id: '${SESSION_ID}', edge_type: 'references'}]->(b:Entity {tenant_id: '${TENANT_ID}', session_id: '${SESSION_ID}', entity_id: '${DST_ID}'}) RETURN r.edge_type, r.weight","keyspace":"agent_memory"}
EOF
admin_curl -H 'content-type: application/json' \
  --data @"${TMP_DIR}/graph-readback.json" \
  "${GRAPH_URL}/graph/query" > "${TMP_DIR}/graph-readback-result.json"
python3 - "${TMP_DIR}/graph-readback-result.json" <<'PY'
import json, sys
data = json.load(open(sys.argv[1], "r", encoding="utf-8"))
rows = data.get("rows", [])
assert rows, f"graph readback returned no rows: {data}"
print("graph readback: pass")
PY

cat > "${TMP_DIR}/graph-traversal.json" <<EOF
{"query":"MATCH (start:Entity {tenant_id: '${TENANT_ID}', session_id: '${SESSION_ID}', entity_id: '${SRC_ID}'})-[r:TYPED_EDGE {tenant_id: '${TENANT_ID}', session_id: '${SESSION_ID}'}]->(related:Entity {tenant_id: '${TENANT_ID}', session_id: '${SESSION_ID}'}) RETURN DISTINCT related.entity_id AS related_id","keyspace":"agent_memory"}
EOF
admin_curl -H 'content-type: application/json' \
  --data @"${TMP_DIR}/graph-traversal.json" \
  "${GRAPH_URL}/graph/query" > "${TMP_DIR}/graph-traversal-result.json"
python3 - "${TMP_DIR}/graph-traversal-result.json" "${DST_ID}" <<'PY'
import json, sys
data = json.load(open(sys.argv[1], "r", encoding="utf-8"))
dst = sys.argv[2]
rows = data.get("rows", [])
assert any(row and row[0] == dst for row in rows), f"graph traversal missing destination {dst}: {data}"
print("graph typed-edge one-hop traversal: pass")
PY

cat > "${TMP_DIR}/chain-readback.json" <<EOF
{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"chain","arguments":{"session_id":"${SESSION_ID}","source":"${SRC_ID}","destination":"${DST_ID}","max_hops":2}}}
EOF
auth_curl -H 'content-type: application/json' \
  --data @"${TMP_DIR}/chain-readback.json" \
  "${BASE_URL}/mcp" > "${TMP_DIR}/chain-readback-result.json"
python3 - "${TMP_DIR}/chain-readback-result.json" <<'PY'
import json, sys
data = json.load(open(sys.argv[1], "r", encoding="utf-8"))
payload = json.loads(data["result"]["content"][0]["text"])
assert payload.get("hop_count") == 1, payload
assert payload["steps"][0]["edge_type"] == "references", payload
print("find_memory_chain typed edge readback: pass")
PY

cat > "${TMP_DIR}/graph-mutation.json" <<EOF
{"query":"MERGE (a:Entity {tenant_id: '${TENANT_ID}', session_id: '${SESSION_ID}', entity_id: '${SRC_ID}'}) MERGE (b:Entity {tenant_id: '${TENANT_ID}', session_id: '${SESSION_ID}', entity_id: '${DST_ID}'}) MERGE (a)-[r:TYPED_EDGE {tenant_id: '${TENANT_ID}', session_id: '${SESSION_ID}', edge_type: 'graph_api_smoke'}]->(b) SET r.weight = 0.33, r.metadata = 'smoke', r.created_at = '$(date -u +"%Y-%m-%dT%H:%M:%SZ")' RETURN r.edge_type","keyspace":"agent_memory"}
EOF
admin_curl -H 'content-type: application/json' \
  --data @"${TMP_DIR}/graph-mutation.json" \
  "${GRAPH_URL}/graph/query" > "${TMP_DIR}/graph-mutation-result.json"
python3 - "${TMP_DIR}/graph-mutation-result.json" <<'PY'
import json, sys
data = json.load(open(sys.argv[1], "r", encoding="utf-8"))
assert not data.get("error"), data
assert data.get("rows"), data
print("graph API mutation: pass")
PY

cat > "${TMP_DIR}/graph-mutation-readback.json" <<EOF
{"query":"MATCH (a:Entity {tenant_id: '${TENANT_ID}', session_id: '${SESSION_ID}', entity_id: '${SRC_ID}'})-[r:TYPED_EDGE {tenant_id: '${TENANT_ID}', session_id: '${SESSION_ID}', edge_type: 'graph_api_smoke'}]->(b:Entity {tenant_id: '${TENANT_ID}', session_id: '${SESSION_ID}', entity_id: '${DST_ID}'}) RETURN r.edge_type, r.weight","keyspace":"agent_memory"}
EOF
admin_curl -H 'content-type: application/json' \
  --data @"${TMP_DIR}/graph-mutation-readback.json" \
  "${GRAPH_URL}/graph/query" > "${TMP_DIR}/graph-mutation-readback-result.json"
python3 - "${TMP_DIR}/graph-mutation-readback-result.json" <<'PY'
import json, sys
data = json.load(open(sys.argv[1], "r", encoding="utf-8"))
rows = data.get("rows", [])
assert rows, f"graph mutation readback returned no rows: {data}"
print("graph API mutation readback: pass")
PY

say "== smoke complete =="
