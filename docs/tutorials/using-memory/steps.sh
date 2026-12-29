#!/usr/bin/env bash
# The commands of using-memory.adoc, in page order. CI runs them as written.

# tag::start[]
~/.ferrosa-memory/bin/ferrosa-memory-mcp --config ~/.ferrosa-memory/config/http.toml
# end::start[]

# tag::ready[]
export PATH="$HOME/.ferrosa-memory/bin:$PATH"
curl -fs --retry 60 --retry-delay 1 --retry-connrefused -o /dev/null http://127.0.0.1:8765/healthz/ready
fmem set default local
# end::ready[]

# tag::store[]
fmem call ingest \
  --arg entity_type=project \
  --arg entity_name="checkout service" \
  --arg content="The checkout service takes card payments. It is written in Go."
# end::store[]

# tag::store-rule[]
fmem call ingest \
  --arg entity_type=rule \
  --arg entity_name="refund limit" \
  --arg content="Refunds above 200 euros need a second person."
# end::store-rule[]

# tag::replace[]
fmem call ingest \
  --arg entity_type=rule \
  --arg entity_name="refund limit" \
  --arg content="Refunds above 500 euros need a second person."
# end::replace[]

# tag::search[]
fmem search "who approves refunds"
# end::search[]

# tag::search-typo[]
fmem search "chekout servise payments"
# end::search-typo[]

# tag::ids[]
id_of() { fmem search "$1" --json | python3 -c 'import json, sys; print(json.load(sys.stdin)["results"][0]["id"])'; }
SERVICE=$(id_of "checkout service")
LIMIT=$(id_of "refund limit")
# end::ids[]

# tag::get[]
fmem get "$LIMIT"
# end::get[]

# tag::list[]
fmem call list --arg entity_type=project
# end::list[]

# tag::edge[]
fmem call edge --arg src_entity_id="$SERVICE" --arg dst_entity_id="$LIMIT" --arg edge_type=depends_on
# end::edge[]

# tag::follow[]
fmem search "card payments" --fts --dl
# end::follow[]

# tag::update[]
fmem call entities_update --arg entities:="[{\"entity_id\": \"$SERVICE\", \"tags\": [\"payments\", \"go\"]}]"
# end::update[]

# tag::feedback[]
fmem search "refund limit"
fmem call feedback --arg scores:='[1]' --arg reason="this is the rule I needed"
# end::feedback[]

# tag::foresight-on[]
fmem tune set fusion.foresight_weight=1.6
# end::foresight-on[]

# tag::foresight[]
fmem call set_foresight --arg content="Code freeze on main" --arg valid_until=2099-01-01T00:00:00Z
fmem call set_foresight --arg content="Code freeze for the spring release" --arg valid_until=2020-01-01T00:00:00Z
# end::foresight[]

# tag::foresight-search[]
fmem search "code freeze"
# end::foresight-search[]

# tag::task-put[]
fmem call task_put \
  --arg title="Raise the refund limit in the checkout service" \
  --arg status=in_progress > task.json
python3 -c 'import json; task = json.load(open("task.json"))["task"]; print(task["title"], "|", task["status"])'
# end::task-put[]

# tag::task-current[]
fmem call task_current --json | python3 -c 'import json, sys; [print(t["title"], "|", t["status"]) for t in json.load(sys.stdin)["active_tasks"]]'
# end::task-current[]

# tag::task-done[]
TASK=$(python3 -c 'import json; print(json.load(open("task.json"))["task"]["task_id"])')
fmem call task_done --arg task_id="$TASK" --arg outcome_summary="Limit is 500 euros" | grep '"action"'
# end::task-done[]

# tag::intend[]
fmem call intend \
  --arg description="Ask the platform team before you change the signing keys" \
  --arg trigger:='{"type": "Topic", "keywords": ["signing keys"]}' \
  --arg repo=checkout
# end::intend[]

# tag::check[]
fmem call check --arg context="I am about to rotate the signing keys" --arg repo=checkout
# end::check[]

# tag::intend-done[]
REMINDER=$(fmem call check --arg context="signing keys" --arg repo=checkout --json | python3 -c 'import json, sys; print(json.load(sys.stdin)["triggered"][0]["id"])')
fmem call done --arg intention_id="$REMINDER"
# end::intend-done[]

# tag::conversation[]
fmem call ctx_ingest --arg conversation_id=planning --arg messages:='[
  {"turn_index": 0, "role": "user", "content": "When do we rotate the signing keys?"},
  {"turn_index": 1, "role": "assistant", "content": "Every ninety days. The next rotation is in March."},
  {"turn_index": 2, "role": "user", "content": "Who does it?"},
  {"turn_index": 3, "role": "assistant", "content": "The platform team does, on a Monday."}]'
# end::conversation[]

# tag::conversation-search[]
fmem search "rotate signing keys"
# end::conversation-search[]

# tag::context[]
PART=$(fmem search "rotate signing keys" --json | python3 -c 'import json, sys; print(json.load(sys.stdin)["results"][0]["id"])')
fmem call context --arg id="$PART" --arg prev:=1 --arg next:=1
# end::context[]

# tag::forget-propose[]
fmem call forget --arg query="refund limit" --json > forget.json
python3 -c 'import json; [print(c["object_id"], c["name"]) for c in json.load(open("forget.json"))["candidates"]]'
# end::forget-propose[]

# tag::forget-confirm[]
TOKEN=$(python3 -c 'import json; print(json.load(open("forget.json"))["forget_token"])')
fmem call forget --arg forget_token="$TOKEN" --arg confirm:=true --arg selected_ids:="[\"$LIMIT\"]"
# end::forget-confirm[]

# tag::forgotten[]
fmem search "refund limit"
# end::forgotten[]

# tag::restore[]
fmem call restore --arg entity_id="$LIMIT"
fmem get "$LIMIT"
# end::restore[]

# tag::stats[]
fmem call stats
# end::stats[]

# tag::all-tools[]
fmem call all_tools --arg query=skill --json | python3 -c 'import json, sys; [print(t["name"], "-", t["summary"]) for t in json.load(sys.stdin)["tools"]]'
# end::all-tools[]

# tag::stopped[]
curl -s http://127.0.0.1:8765/healthz/ready
# end::stopped[]
