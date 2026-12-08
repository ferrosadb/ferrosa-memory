#!/bin/bash
# Start the isolated ferrosa-memory TEST cluster (+500 port offset).
#
# Runs alongside the dev cluster — separate data dir
# (~/data/ferrosa-memory-test/), separate container names, separate
# keyspace (agent_memory_test). Safe to start and stop without touching
# any dev state.
#
# Usage:
#   scripts/start-test-cluster.sh
#   export $(scripts/start-test-cluster.sh --env)  # print env vars to stdout
#
# After cluster is healthy, apply DDLs and export env for live tests:
#   export $(scripts/start-test-cluster.sh --env)
#   cargo nextest run --workspace --all-features --profile needs_cluster

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

# --- container engine detection ---
PODMAN="${PODMAN:-$(command -v podman 2>/dev/null || true)}"
if [[ -z "${PODMAN}" ]]; then
    PODMAN="${PODMAN:-$(command -v docker 2>/dev/null || true)}"
fi
if [[ -z "${PODMAN}" ]]; then
    echo "ERROR: no container engine found (tried podman, docker)" >&2
    exit 1
fi

# --- compose provider detection ---
if command -v podman-compose &>/dev/null; then
    COMPOSE_CMD=(podman-compose)
elif command -v docker &>/dev/null; then
    COMPOSE_CMD=(docker compose)
else
    COMPOSE_CMD=("${PODMAN}" compose)
fi

# The in-tree test-cluster compose definitions were removed with the public
# tree's container surface. The needs_cluster tests still need a Ferrosa
# cluster: start one out-of-tree (ferrosa's own scripts, or a dev cluster on
# the +500 offset) and point FERROSA_TEST_CQL_HOST/PORT at it.
COMPOSE_FILE="${REPO_ROOT}/docker-compose.test.yml"
if [ ! -f "$COMPOSE_FILE" ]; then
  echo "start-test-cluster: docker-compose.test.yml is not in the public tree." >&2
  echo "  Start a Ferrosa cluster out-of-tree and set FERROSA_TEST_CQL_HOST/PORT," >&2
  echo "  or run the needs_cluster profile against a dev cluster." >&2
  exit 1
fi

if [[ "${1:-}" == "--env" ]]; then
    cat <<'EOF'
FERROSA_TEST_CQL_HOST=localhost
FERROSA_TEST_CQL_PORT=19542
FERROSA_TEST_GRAPH_URL=http://localhost:17974
FERROSA_TEST_KEYSPACE=agent_memory_test
FERROSA_TEST_S3_ENDPOINT=http://localhost:19500
EOF
    exit 0
fi

echo "starting test cluster via ${COMPOSE_FILE}"
cd "${REPO_ROOT}"
"${COMPOSE_CMD[@]}" -f docker-compose.test.yml up -d

echo "waiting for CQL on localhost:19542 ..."
for _ in $(seq 1 60); do
    if bash -c '</dev/tcp/localhost/19542' 2>/dev/null; then
        echo "CQL port 19542 is up"
        break
    fi
    sleep 2
done

if ! bash -c '</dev/tcp/localhost/19542' 2>/dev/null; then
    echo "CQL port 19542 did not come up in 120s — check container logs" >&2
    exit 1
fi

echo
echo "Test cluster running. Env for tests:"
"${SCRIPT_DIR}/start-test-cluster.sh" --env
echo
echo "Apply DDLs against the test keyspace with:"
echo "  FERROSA_KEYSPACE=agent_memory_test scripts/apply-ddls.sh 19542"
echo "  (or the fmem binary will auto-migrate on first connect)"
