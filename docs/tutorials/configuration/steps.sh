#!/usr/bin/env bash
# The commands of configuration.adoc, in page order. CI runs them as written.

# tag::start[]
~/.ferrosa-memory/bin/ferrosa-memory-mcp --config ~/.ferrosa-memory/config/http.toml
# end::start[]

# tag::ready[]
export PATH="$HOME/.ferrosa-memory/bin:$PATH"
curl -fs --retry 60 --retry-delay 1 --retry-connrefused -o /dev/null http://127.0.0.1:8765/healthz/ready
fmem set default local
# end::ready[]

# tag::which[]
cat > show-config.py <<'EOF'
"""Print the file and the settings that the running server uses."""
import json, sys

answer = json.load(sys.stdin)
print("file:", answer["identity"]["configPath"])
for name, value in sorted(answer["configuration"]["effectiveConfig"].items()):
    print(name, "=", json.dumps(value))
EOF
fmem call describe --json | python3 show-config.py
# end::which[]

# tag::tune[]
fmem tune show
# end::tune[]

# tag::words-only[]
fmem search "release on Tuesdays"
# end::words-only[]

# tag::by-meaning-before[]
fmem search "shipping schedule"
# end::by-meaning-before[]

# tag::ollama-linux[]
curl -fsSL https://ollama.com/install.sh | sh
# end::ollama-linux[]

# tag::ollama-pull[]
curl -fs --retry 60 --retry-delay 1 --retry-connrefused -o /dev/null http://127.0.0.1:11434/api/tags
ollama pull nomic-embed-text-v2-moe
# end::ollama-pull[]

# tag::embeddings[]
cat >> ~/.ferrosa-memory/config/http.toml <<'EOF'

[embeddings]
provider = "ollama"
base_url = "http://127.0.0.1:11434"
model = "nomic-embed-text-v2-moe"
dimensions = 768
document_prefix = "search_document: "
query_prefix = "search_query: "
EOF
# end::embeddings[]

# tag::start-again[]
~/.ferrosa-memory/bin/ferrosa-memory-mcp --config ~/.ferrosa-memory/config/http.toml
# end::start-again[]

# tag::store-again[]
curl -fs --retry 60 --retry-delay 1 --retry-connrefused -o /dev/null http://127.0.0.1:8765/healthz/ready
fmem call ingest \
  --arg entity_type=decision \
  --arg entity_name="release day" \
  --arg content="We release on Tuesdays, never on Fridays."
# end::store-again[]

# tag::by-meaning[]
fmem search "shipping schedule"
# end::by-meaning[]

# tag::embedding-status[]
fmem search "shipping schedule" --json | grep embedding_status
# end::embedding-status[]

# tag::judge[]
fmem search "shipping schedule" --json | python3 -c 'import json, sys; judge = json.load(sys.stdin)["reranker"]; print("judge:", judge["mode"], judge["error"] or "")'
# end::judge[]

# tag::stopped[]
curl -s http://127.0.0.1:8765/healthz/ready
# end::stopped[]
