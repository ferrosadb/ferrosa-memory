#!/usr/bin/env bash
# The commands of http-and-tenants.adoc, in page order. CI runs them as written.

# tag::path[]
export PATH="$HOME/.ferrosa-memory/bin:$PATH"
cd ~/.ferrosa-memory/config
umask 077
# end::path[]

# tag::password[]
openssl rand -hex 16 > my-password
# end::password[]

# tag::auth-file[]
cat > http-auth.toml <<EOF
[[principal]]
username = "me"
password_sha256 = "$(tr -d '\n' < my-password | openssl dgst -sha256 -r | cut -d ' ' -f 1)"
tenant_id = "$(tr -d '\n' < ferrosa-memory.tenant-id)"
EOF
# end::auth-file[]

# tag::config[]
cat > http.toml <<EOF
[server]
transport = "http"
bind_addr = "127.0.0.1"
http_port = 8765
auth_file = "$HOME/.ferrosa-memory/config/http-auth.toml"

[ferrosa]
contact_points = ["localhost:9042"]
keyspace = "agent_memory"
username = "ferrosa_admin"
password = "ferrosa_admin"
admin_username = "ferrosa_admin"
admin_password = "ferrosa_admin"

[graph]
http_url = "http://localhost:7474"
bolt_uri = "bolt://localhost:7687"
username = "ferrosa_admin"
password = "ferrosa_admin"

[judge]
enabled = false

[viz]
enabled = false
EOF
# end::config[]

# tag::start[]
~/.ferrosa-memory/bin/ferrosa-memory-mcp --config ~/.ferrosa-memory/config/http.toml
# end::start[]

# tag::ready[]
curl -fs --retry 60 --retry-delay 1 --retry-connrefused -o /dev/null -w '%{http_code}\n' http://127.0.0.1:8765/healthz/ready
# end::ready[]

# tag::remote-add[]
fmem remote add http://127.0.0.1:8765/mcp --name local
# end::remote-add[]

# tag::credential[]
printf 'me\n%s\n' "$(cat my-password)" | fmem remote credential local
# end::credential[]

# tag::default[]
fmem set default local
fmem list
# end::default[]

# tag::search[]
fmem search "staging database port"
# end::search[]

# tag::get[]
ID=$(fmem search "staging database port" --json | python3 -c 'import json, sys; print(json.load(sys.stdin)["results"][0]["id"])')
fmem get "$ID"
# end::get[]

# tag::call[]
fmem call ingest \
  --arg entity_type=decision \
  --arg entity_name="release day" \
  --arg content="We release on Tuesdays, never on Fridays."
# end::call[]

# tag::tools[]
fmem tools --filter forget
# end::tools[]

# tag::tune[]
fmem tune set skill_limit=2
# end::tune[]

# tag::add-user[]
openssl rand -hex 16 > sam-password
cat >> http-auth.toml <<EOF

[[principal]]
username = "sam"
password_sha256 = "$(tr -d '\n' < sam-password | openssl dgst -sha256 -r | cut -d ' ' -f 1)"
tenant_id = "$(python3 -c 'import uuid; print(uuid.uuid4())')"
EOF
# end::add-user[]

# tag::reload[]
pkill -HUP -f 'ferrosa-memory-mcp --config'
# end::reload[]

# tag::sam-search[]
export FERROSA_MEMORY_MCP_USER=sam
export FERROSA_MEMORY_MCP_PASSWORD="$(cat sam-password)"
fmem search "release day" --endpoint http://127.0.0.1:8765/mcp
# end::sam-search[]

# tag::me-search[]
unset FERROSA_MEMORY_MCP_USER FERROSA_MEMORY_MCP_PASSWORD
fmem search "release day"
# end::me-search[]

# tag::no-credentials[]
curl -s -o /dev/null -w '%{http_code}\n' -X POST http://127.0.0.1:8765/mcp
# end::no-credentials[]

# tag::basic[]
export FMEM_BASIC=$(printf 'me:%s' "$(cat my-password)" | base64)
# end::basic[]

# tag::project-entry[]
mkdir -p ~/team
cd ~/team
cat > .mcp.json <<'EOF'
{
  "mcpServers": {
    "ferrosa-memory": {
      "type": "http",
      "url": "http://127.0.0.1:8765/mcp",
      "headers": { "Authorization": "Basic ${FMEM_BASIC}" }
    }
  }
}
EOF
fmem doctor --harness claude-code
# end::project-entry[]

# tag::agent-call[]
cat > call.json <<'EOF'
{"jsonrpc": "2.0", "id": 1, "method": "tools/call",
 "params": {"name": "search", "arguments": {"query": "release day"}}}
EOF
curl -s http://127.0.0.1:8765/mcp \
  -H "Authorization: Basic $FMEM_BASIC" \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -d @call.json |
  python3 -c 'import json, sys; print(json.load(sys.stdin)["result"]["structuredContent"]["results"][0]["content"])'
# end::agent-call[]

# tag::stopped[]
curl -s http://127.0.0.1:8765/healthz/ready
# end::stopped[]

# tag::service-file[]
mkdir -p ~/.config/systemd/user
cat > ~/.config/systemd/user/ferrosa-memory-http.service <<'EOF'
[Unit]
Description=Ferrosa Memory over HTTP
After=ferrosa.service

[Service]
ExecStart=%h/.ferrosa-memory/bin/ferrosa-memory-mcp --config %h/.ferrosa-memory/config/http.toml
Restart=on-failure
RestartSec=5

[Install]
WantedBy=default.target
EOF
systemctl --user daemon-reload
systemctl --user enable --now ferrosa-memory-http.service
curl -fs --retry 60 --retry-delay 1 --retry-connrefused -o /dev/null -w '%{http_code}\n' http://127.0.0.1:8765/healthz/ready
# end::service-file[]

# tag::service-off[]
systemctl --user disable --now ferrosa-memory-http.service
# end::service-off[]

# tag::certificate[]
cd ~/.ferrosa-memory/config
openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj /CN=localhost \
  -addext subjectAltName=IP:127.0.0.1 -keyout tls.key -out tls.crt 2> /dev/null
ls tls.*
# end::certificate[]

# tag::https-config[]
cat > https.toml <<EOF
[server]
transport = "http"
bind_addr = "0.0.0.0"
http_port = 8443
require_tls = true
auth_file = "$HOME/.ferrosa-memory/config/http-auth.toml"
cert_path = "$HOME/.ferrosa-memory/config/tls.crt"
key_path = "$HOME/.ferrosa-memory/config/tls.key"

EOF
sed -n '/^\[ferrosa\]/,$p' http.toml >> https.toml
# end::https-config[]

# tag::https-start[]
~/.ferrosa-memory/bin/ferrosa-memory-mcp --config ~/.ferrosa-memory/config/https.toml
# end::https-start[]

# tag::https-ready[]
curl -fs --retry 60 --retry-delay 1 --retry-connrefused -o /dev/null -w '%{http_code}\n' \
  --cacert tls.crt https://127.0.0.1:8443/healthz/ready
# end::https-ready[]

# tag::office-add[]
fmem remote add https://memory.example.com/mcp --name office
fmem list
# end::office-add[]

# tag::office-remove[]
fmem remote remove office
fmem list
# end::office-remove[]

# tag::https-stopped[]
curl -s http://127.0.0.1:8443/healthz/ready
# end::https-stopped[]
