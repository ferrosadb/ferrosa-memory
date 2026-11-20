#!/usr/bin/env bash
# Health + MCP smoke of the ferrosa-oss-eval VM, from the host. The client
# credential is piped from the guest into smoke.py and never printed.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
limactl shell --workdir / ferrosa-oss-eval -- bash /src/exports/current/vm/oss/guest/client-auth.sh \
    | python3 -I "$HERE/smoke.py"
