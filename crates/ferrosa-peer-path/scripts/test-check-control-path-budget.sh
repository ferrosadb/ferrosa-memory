#!/usr/bin/env bash
# Contract tests for check-control-path-budget.sh. Each case lays a tiny Rust
# tree in a fresh directory and asserts the guard's exit code -- including the
# deliberately reverted fixture the guard exists to catch. A check that quietly
# stopped testing what it names would be worse than no check at all.
#
# The final case runs the guard against the tree it ships in: the guard must
# pass on this repo, or it is wrong about its own home.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
guard="$here/check-control-path-budget.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
failures=0
cases=0

# Each case is one .rs file with the given body, in its own directory so the
# guard has a tree to scan that is not a git checkout.
expect() {
  local want="$1" name="$2" body="$3"
  local d="$work/$cases"
  cases=$((cases + 1))
  mkdir -p "$d/src"
  printf '%s\n' "$body" > "$d/src/site.rs"
  local got=0
  bash "$guard" "$d" > "$d/out" 2>&1 || got=$?
  if [ "$got" -ne "$want" ]; then
    failures=$((failures + 1))
    echo "FAIL: $name: exit $got, want $want"
    sed 's/^/    /' "$d/out"
  else
    echo "ok:   $name"
  fi
}

expect 1 "the reverted apply_control_path_budget, verbatim" \
'pub fn apply_control_path_budget(settings: &mut SettingEngine) -> Result<(), String> {
    settings
        .set_sctp_mtu(SCTP_PACKET_BYTES)
        .map_err(|error| format!("SCTP packet budget {SCTP_PACKET_BYTES}: {error}"))
}'
expect 1 "the reverted build_rtc_api line, verbatim" \
'    let mut settings = SettingEngine::default();'
expect 0 "the shared factory is the one way" \
  'let mut se = ControlSettingEngine::new().expect("budget");'
expect 0 "a doc comment that names the bypass does not use it" \
  '/// never write `SettingEngine::default()` outside the crate that owns it'
expect 0 "an allowlisted raw engine stays visible and passes" \
  'let mut e = SettingEngine::default(); // control-budget-ok: the unbudgeted baseline a test must fail on'
expect 1 "an allowlist marker with no reason is not an exception" \
  'let mut e = SettingEngine::default(); // control-budget-ok:'
expect 1 "a bare set_sctp_mtu in a test helper is still a second owner" \
  'fn helper() { let mut s = SettingEngine::default(); s.set_sctp_mtu(1191); }'
expect 1 "a raw 0.21 builder is the same bypass" \
  '    let settings = SettingEngineBuilder::new().with_multicast_dns_mode(mode);'
expect 1 "a bare 0.21 with_sctp_mtu is still a second owner" \
  'fn apply(settings: SettingEngineBuilder) -> SettingEngineBuilder { settings.with_sctp_mtu(1104) }'
expect 0 "an allowlisted raw 0.21 builder stays visible and passes" \
  'let e = SettingEngineBuilder::new(); // control-budget-ok: the unbudgeted baseline a test must fail on'
expect 0 "unrelated SCTP use is untouched" \
  'let size = budget.packet_bytes();'

# Misuse: a tree with no Rust sources must not read as a pass.
empty="$work/empty"
mkdir -p "$empty"
got=0
bash "$guard" "$empty" > /dev/null 2>&1 || got=$?
cases=$((cases + 1))
if [ "$got" -ne 2 ]; then
  failures=$((failures + 1))
  echo "FAIL: a tree with no Rust sources: exit $got, want 2"
else
  echo "ok:   a tree with no Rust sources is misuse, not a pass"
fi

# The shipped tree: the guard must pass here, or it does not describe this repo.
got=0
bash "$guard" > "$work/tree.out" 2>&1 || got=$?
cases=$((cases + 1))
if [ "$got" -ne 0 ]; then
  failures=$((failures + 1))
  echo "FAIL: the shipped tree: exit $got, want 0"
  sed 's/^/    /' "$work/tree.out"
else
  echo "ok:   the shipped tree passes"
fi

echo "$cases cases, $failures failure(s)"
[ "$failures" -eq 0 ]
