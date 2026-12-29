#!/usr/bin/env bash
# The commands of getting-started.adoc, in page order. CI runs them as written.

# tag::database[]
curl -fsSL https://www.ferrosa.ai/install.sh | bash -s -- --service --no-password
# end::database[]

# tag::database-ready[]
curl -fs --retry 60 --retry-delay 1 --retry-connrefused -w '\n' http://127.0.0.1:9090/readyz
# end::database-ready[]

# tag::install[]
curl -fsSL https://raw.githubusercontent.com/ferrosadb/ferrosa-memory/main/scripts/install.sh | bash
# end::install[]

# tag::path[]
export PATH="$HOME/.ferrosa-memory/bin:$PATH"
fmem --version
# end::path[]

# tag::doctor[]
fmem doctor
# end::doctor[]

# tag::claude-code[]
fmem harness setup --harness claude-code --yes
# end::claude-code[]

# tag::codex[]
fmem harness setup --harness codex --yes
# end::codex[]

# tag::doctor-agents[]
fmem doctor
# end::doctor-agents[]

# tag::client[]
cat > ask-memory.py <<'EOF'
"""Call one memory tool the way Claude Code does: start the server named in
~/.claude.json and speak MCP to it over standard input and output."""
import json, os, subprocess, sys, time

with open(os.path.expanduser("~/.claude.json")) as settings:
    entry = json.load(settings)["mcpServers"]["ferrosa-memory"]
server = subprocess.Popen(
    [entry["command"], *entry["args"]], env={**os.environ, **entry["env"]},
    stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)

def send(method, params, number=None):
    message = {"jsonrpc": "2.0", "method": method, "params": params}
    if number is not None:
        message["id"] = number
    server.stdin.write(json.dumps(message) + "\n")
    server.stdin.flush()
    while number is not None:
        line = server.stdout.readline()
        if not line:
            sys.exit("the server stopped; see ~/.ferrosa-memory/logs/memory-mcp.log")
        reply = json.loads(line)
        if reply.get("id") == number:
            return reply

send("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                    "clientInfo": {"name": "ask-memory", "version": "1"}}, 1)
send("notifications/initialized", {})

call = {"name": sys.argv[1], "arguments": dict(a.split("=", 1) for a in sys.argv[2:])}
for number in range(2, 32):          # the server needs a moment to reach the database
    reply = send("tools/call", call, number)
    if "not yet established" not in json.dumps(reply):
        break
    time.sleep(1)
server.stdin.close()
server.wait()

result = reply.get("result", {}).get("structuredContent")
if result is None or result.get("is_error"):
    sys.exit("memory answered with an error: " + json.dumps(reply))
for item in result.get("results") or result.get("entities") or [result]:
    print(item.get("id") or item.get("entity_id"), "|",
          item.get("action") or item.get("content") or item.get("entity_name"))
EOF
# end::client[]

# tag::store[]
python3 ask-memory.py ingest \
  entity_type=fact \
  entity_name="staging database port" \
  content="The staging database listens on port 6543."
# end::store[]

# tag::find[]
python3 ask-memory.py search query="Which port does the staging database use?"
# end::find[]

# tag::other-client[]
mkdir -p ~/my-project
cd ~/my-project
cat > .mcp.json <<EOF
{
  "mcpServers": {
    "ferrosa-memory": {
      "command": "$HOME/.ferrosa-memory/bin/ferrosa-memory-mcp",
      "env": { "FERROSA_MEMORY_CONFIG": "$HOME/.ferrosa-memory/config/ferrosa-memory.toml" }
    }
  }
}
EOF
fmem doctor --harness claude-code
# end::other-client[]

# tag::files[]
ls ~/.ferrosa-memory ~/.ferrosa-memory/config
# end::files[]
