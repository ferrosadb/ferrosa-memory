#!/bin/sh
# The ferrosa-memory plugin's launchers must fail loud, never hang, and never
# write to stdout before the server does. Drives each launcher with a fake
# binary and a throwaway HOME; touches nothing of the real install.
#
#   scripts/plugins/test-launchers.sh            (crates/fmem-cli/tests/plugin.rs runs it)
set -u

repo=$(cd "$(dirname "$0")/../.." && pwd -P)
plugin="$repo/plugin/ferrosa-memory"
work=$(mktemp -d "${TMPDIR:-/tmp}/fmem-plugin-launchers.XXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/bin" "$work/home" "$work/data/bin"

printf '#!/bin/sh\necho "fake ferrosa-memory-mcp $* harness=${FERROSA_MEMORY_HARNESS_ID:-}" >&2\nexit 0\n' >"$work/bin/ferrosa-memory-mcp"
printf '#!/bin/sh\nif [ "$1 $2" = "remote credential" ]; then\n  if [ "${FAKE_UPSTREAM:-}" = ready ]; then echo "fake upstream $3 ready"; exit 0; fi\n  echo "fake: $3 is not the default; run fmem set default $3" >&2; exit 1\nfi\necho "fake fmem $* url=${FERROSA_MEMORY_MCP_URL:-} auth=${FERROSA_MEMORY_AUTH_HEADER%%%% *} tenant=${FERROSA_MEMORY_TENANT_ID:-}" >&2\nexit 0\n' >"$work/bin/fmem"
chmod +x "$work/bin/ferrosa-memory-mcp" "$work/bin/fmem"

# The PATH every launcher runs under: the system utilities, and none of
# Ferrosa's binaries. Case "a hook with no fmem" asserts what a launcher does
# when `fmem` is absent, so a PATH holding the developer's own install
# (/usr/bin/fmem, ~/.ferrosa/bin/fmem) would test the opposite: resolve.sh's
# last resort is `NAME on PATH`. Shadowing the Ferrosa names keeps the run
# hermetic on a machine that has the plugin installed.
path=$work/path
mkdir -p "$path"
for dir in /usr/bin /bin; do
  [ -d "$dir" ] || continue
  for f in "$dir"/*; do
    name=${f##*/}
    case $name in fmem | ferrosa*) continue ;; esac
    [ -e "$path/$name" ] || ln -s "$f" "$path/$name" 2>/dev/null || true
  done
done
# macOS assesses a file the first time it is exec'd, one file at a time for the
# whole machine; under load that alone takes seconds. Exec everything once now,
# untimed, so the bound checked below measures the launcher, not that queue
# (crates/fmem-cli/tests/doctor_command.rs::warm_up has the measurements).
# Their exit status here is irrelevant: every path is asserted below.
for exe in "$work/bin/ferrosa-memory-mcp" "$work/bin/fmem" "$plugin"/bin/* "$repo"/plugin/ferrosa-memory-remote/bin/*; do
  env -i PATH="$path" HOME="$work/home" FERROSA_HOME="$work/home/.ferrosa" "$exe" </dev/null >/dev/null 2>&1 || true
done

tenant=9a5f8fbf-d842-4d30-8ea5-1aa931e618a8
config() { # config <file> <transport> <tenant-line> <contact>
  {
    printf '[server]\ntransport = "%s"\n' "$2"
    [ -n "$3" ] && printf 'tenant_id = "%s"\n' "$3"
    printf '\n[ferrosa]\ncontact_points = ["%s"]\nkeyspace = "agent_memory"\n' "$4"
  } >"$1"
}
# A port with a listener the test owns, for the reachable case.
listen_port=
if command -v python3 >/dev/null 2>&1; then
  python3 -c 'import socket,sys,time
s=socket.socket(); s.bind(("127.0.0.1",0)); s.listen(8)
print(s.getsockname()[1], flush=True); time.sleep(30)' >"$work/port" &
  listener=$!
  trap 'kill $listener 2>/dev/null; wait $listener 2>/dev/null; rm -rf "$work"' EXIT
  for _ in 1 2 3 4 5 6 7 8 9 10; do [ -s "$work/port" ] && break; sleep 0.2; done
  listen_port=$(cat "$work/port")
fi

config "$work/stdio.toml" stdio "$tenant" 127.0.0.1:1
config "$work/http.toml" http "$tenant" 127.0.0.1:1
config "$work/no-tenant.toml" stdio "" 127.0.0.1:1
cp "$work/stdio.toml" "$work/mux.toml"
printf '\n[consolidation]\nenabled = false\n' >>"$work/mux.toml"
[ -n "$listen_port" ] && config "$work/up.toml" stdio "$tenant" "127.0.0.1:$listen_port"

pass=0
fail=0
# expect <name> <want-exit> <stderr-substring> <launcher> [VAR=value...] [-- launcher args...]
expect() {
  name=$1 want=$2 needle=$3 launcher=$4
  shift 4
  envs=
  while [ $# -gt 0 ] && [ "$1" != -- ]; do
    envs="$envs $(printf '%s' "$1" | sed "s/'/'\\\\''/g; s/^/'/; s/\$/'/")"
    shift
  done
  [ $# -gt 0 ] && shift
  start=$(date +%s)
  eval "env -i PATH=\"\$path\" HOME=\"\$work/home\" FERROSA_HOME=\"\$work/home/.ferrosa\" $envs \
    \"\$plugin/bin/\$launcher\" \"\$@\"" </dev/null >"$work/out" 2>"$work/err"
  got=$?
  took=$(($(date +%s) - start))
  if [ "$got" = "$want" ] && grep -qF -- "$needle" "$work/err" && [ ! -s "$work/out" ]; then
    echo "ok   $name (exit $got, ${took}s)"
    pass=$((pass + 1))
  else
    echo "FAIL $name: exit $got (want $want), stdout $(wc -c <"$work/out") bytes, stderr:"
    sed 's/^/       /' "$work/err"
    fail=$((fail + 1))
  fi
}

L=ferrosa-memory-mcp-launch
expect "an override naming a missing build is an error" 1 "has no executable ferrosa-memory-mcp" $L FERROSA_MEMORY_BIN_DIR="$work/nope"
expect "no binary anywhere refuses and names setup" 1 "/ferrosa-memory:setup" $L
expect "no config refuses and names setup" 1 "no memory config at" $L FERROSA_MEMORY_BIN_DIR="$work/bin"
expect "an unsubstituted option reads as unset" 1 "(the default location)" $L FERROSA_MEMORY_BIN_DIR="$work/bin" 'FERROSA_MEMORY_PLUGIN_CONFIG=${user_config.config_file}'
expect "an http config is refused for the stdio entry" 1 'transport = "http"' $L FERROSA_MEMORY_BIN_DIR="$work/bin" FERROSA_MEMORY_PLUGIN_CONFIG="$work/http.toml"
expect "a config with no tenant is refused" 1 "invents a new tenant" $L FERROSA_MEMORY_BIN_DIR="$work/bin" FERROSA_MEMORY_PLUGIN_CONFIG="$work/no-tenant.toml"
expect "a tenant option that disagrees is refused" 1 "serves tenant $tenant" $L FERROSA_MEMORY_BIN_DIR="$work/bin" FERROSA_MEMORY_PLUGIN_CONFIG="$work/stdio.toml" FERROSA_MEMORY_PLUGIN_TENANT=00000000-0000-0000-0000-000000000000
expect "an unreachable node fails after the bound" 1 "not accepting connections at 127.0.0.1:1" $L FERROSA_MEMORY_BIN_DIR="$work/bin" FERROSA_MEMORY_PLUGIN_CONFIG="$work/stdio.toml" FERROSA_MEMORY_READY_TIMEOUT=2
if [ "$took" -gt 6 ]; then
  echo "FAIL the unreachable case took ${took}s against a 2s bound"
  fail=$((fail + 1))
fi
if [ -n "$listen_port" ]; then
  expect "a reachable node starts the server with the config" 0 "fake ferrosa-memory-mcp --config $work/up.toml" $L FERROSA_MEMORY_BIN_DIR="$work/bin" FERROSA_MEMORY_PLUGIN_CONFIG="$work/up.toml"
fi
cp "$work/bin/ferrosa-memory-mcp" "$work/data/bin/"
expect "the plugin data dir is used when there is no override" 1 "ferrosa-memory-mcp is $work/data/bin/ferrosa-memory-mcp" $L FERROSA_PLUGIN_DATA="$work/data" FERROSA_MEMORY_PLUGIN_CONFIG="$work/stdio.toml" FERROSA_MEMORY_READY_TIMEOUT=0

expect "remote upstream: a failed upstream check is refused with fmem's reason" 1 "is not the default; run fmem set default" $L FERROSA_MEMORY_BIN_DIR="$work/bin" FERROSA_MEMORY_PLUGIN_CONFIG="$work/mux.toml" FERROSA_MEMORY_PLUGIN_UPSTREAM=vm
expect "remote upstream: consolidation must be off in the config" 1 "[consolidation] enabled = false" $L FERROSA_MEMORY_BIN_DIR="$work/bin" FERROSA_MEMORY_PLUGIN_CONFIG="$work/stdio.toml" FERROSA_MEMORY_PLUGIN_UPSTREAM=vm FAKE_UPSTREAM=ready
expect "remote upstream: starts the mux with no local node and no probe" 0 "fake ferrosa-memory-mcp --config $work/mux.toml harness=claude-code" $L FERROSA_MEMORY_BIN_DIR="$work/bin" FERROSA_MEMORY_PLUGIN_CONFIG="$work/mux.toml" FERROSA_MEMORY_PLUGIN_UPSTREAM=vm FAKE_UPSTREAM=ready
if [ "$took" -gt 3 ]; then
  echo "FAIL the remote-upstream start took ${took}s: it must not wait for the absent local node"
  fail=$((fail + 1))
fi
expect "remote upstream: the agent names the harness" 0 "harness=codex" $L FERROSA_MEMORY_BIN_DIR="$work/bin" FERROSA_MEMORY_PLUGIN_CONFIG="$work/mux.toml" FERROSA_MEMORY_PLUGIN_UPSTREAM=vm FAKE_UPSTREAM=ready FERROSA_MEMORY_AGENT=codex

H=ferrosa-memory-hook
expect "a hook with no fmem exits 1, never 2" 1 "memory hook not run" $H -- turn-end --harness claude-code
expect "a hook runs fmem hook with its arguments" 0 "fake fmem hook turn-end --harness claude-code" $H FERROSA_MEMORY_BIN_DIR="$work/bin" -- turn-end --harness claude-code
expect "the hook passes the server_url option to fmem" 0 "url=http://127.0.0.1:1/mcp" $H FERROSA_MEMORY_BIN_DIR="$work/bin" CLAUDE_PLUGIN_OPTION_SERVER_URL=http://127.0.0.1:1/mcp -- session-start --harness claude-code
expect "an authorization without a scheme is refused, never guessed" 1 "whole header value" $H FERROSA_MEMORY_BIN_DIR="$work/bin" CLAUDE_PLUGIN_OPTION_AUTHORIZATION=not-a-real-token -- session-start --harness claude-code
expect "an authorization header value is passed as given" 0 "auth=Basic" $H FERROSA_MEMORY_BIN_DIR="$work/bin" "CLAUDE_PLUGIN_OPTION_AUTHORIZATION=Basic bm90OnJlYWw=" -- session-start --harness claude-code
expect "the tenant option reaches fmem" 0 "tenant=$tenant" $H FERROSA_MEMORY_BIN_DIR="$work/bin" CLAUDE_PLUGIN_OPTION_TENANT="$tenant" -- session-start --harness claude-code

S=ferrosa-memory-setup
expect "setup refuses an unpinned release and downloads nothing" 1 "no verified release is pinned" $S FERROSA_PLUGIN_DATA="$work/data2"
if [ -e "$work/data2/bin" ]; then
  echo "FAIL setup created $work/data2/bin while refusing"
  fail=$((fail + 1))
fi
expect "local setup --check names the stdio config it lacks" 3 "config: missing" $S FERROSA_MEMORY_BIN_DIR="$work/bin" -- --check

# The remote variant shares the hook and setup launchers; it needs only fmem.
plugin="$repo/plugin/ferrosa-memory-remote"
expect "remote setup --check needs only fmem" 0 "fmem: $work/bin/fmem" $S FERROSA_MEMORY_BIN_DIR="$work/bin" -- --check
expect "the remote hook refuses without a server_url instead of using fmem's default" 1 "has no server_url" $H FERROSA_MEMORY_BIN_DIR="$work/bin" -- turn-end --harness claude-code
expect "the remote hook runs fmem hook against its server_url" 0 "url=http://127.0.0.1:1/mcp" $H FERROSA_MEMORY_BIN_DIR="$work/bin" CLAUDE_PLUGIN_OPTION_SERVER_URL=http://127.0.0.1:1/mcp -- turn-end --harness claude-code

echo "passed $pass, failed $fail"
[ "$fail" = 0 ]
