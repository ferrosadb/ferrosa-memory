#!/usr/bin/env bash
# Print the HTTP Basic Authorization header value for the eval VM's MCP client
# principal, for a host-side client to read from a pipe:
#
#   limactl shell ferrosa-oss-eval -- bash /src/exports/current/vm/oss/guest/client-auth.sh | python3 smoke.py
#
# It writes the value to stdout only. Never run it where stdout is a terminal;
# it refuses to, so the credential cannot land in a scrollback or transcript.
set -euo pipefail
client=/etc/ferrosa-oss-eval/secrets/mcp-client.env
[[ -t 1 ]] && { echo "client-auth.sh: refusing to print a credential to a terminal; pipe it" >&2; exit 2; }
[[ -s "$client" ]] || { echo "client-auth.sh: $client is missing; run vm/oss/up.sh" >&2; exit 1; }
python3 -I - "$client" <<'PY'
import base64, sys
values = dict(line.split("=", 1) for line in open(sys.argv[1]).read().split() if "=" in line)
user, password = values.get("FERROSA_MEMORY_MCP_USER"), values.get("FERROSA_MEMORY_MCP_PASSWORD")
if not user or not password:
    sys.exit("client-auth.sh: mcp-client.env lacks the user or password line")
print("Basic " + base64.b64encode(f"{user}:{password}".encode()).decode())
PY
