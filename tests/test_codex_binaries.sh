#!/usr/bin/env bash
# test_codex_binaries.sh — the Rust side of the Codex carry, run as the real
# binaries (the unit tests cover the pieces; this covers the flag wiring).
#
#   1. engram-mcp --nearest-store, launched in a project SUBDIRECTORY, serves the
#      tenant owning the enclosing store; without the flag it refuses to start.
#   2. engram-mcp tools/list annotates every recall tool readOnlyHint=true — Codex's
#      `writes` approval mode keys on it (see engram_codex.py) — and a tenant with a
#      vault also lists the wiki tools, of which only wiki_write is not read-only, unless
#      addons.wiki is false.
#   3. engram-recall-hook accepts --nearest-store and --interactive-only: the
#      first resolves the enclosing store's tenant from the payload cwd, the
#      second injects nothing into a `codex exec` transcript.
#
# Needs target/{debug,release}/engram-mcp and engram-recall-hook; SKIPs when they
# have not been built (`cargo build -p engram-app --bin engram-mcp --bin engram-recall-hook`).
set -uo pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
fails=0
ok()  { printf '  ✅ %s\n' "$1"; }
bad() { printf '  ❌ %s\n' "$1"; fails=$((fails + 1)); }

find_bin() {
  local name="$1" dir
  for dir in "${CARGO_TARGET_DIR:-$REPO/target}/debug" "${CARGO_TARGET_DIR:-$REPO/target}/release"; do
    [[ -x "$dir/$name" ]] && { printf '%s' "$dir/$name"; return 0; }
  done
  return 1
}
MCP="$(find_bin engram-mcp)" && HOOK="$(find_bin engram-recall-hook)" || {
  echo "skip — engram-mcp / engram-recall-hook not built"; exit 0; }
command -v jq >/dev/null || { echo "skip — jq not installed"; exit 0; }

T="$(cd -P "$(mktemp -d)" && pwd -P)"; trap 'rm -rf "$T"' EXIT
export HOME="$T/home" ENGRAM_CLAUDE_HOME="$T/home/.claude"
unset ENGRAM_TENANT ENGRAM_CONFIG
mkdir -p "$HOME" "$ENGRAM_CLAUDE_HOME"

# Two tenants; the project lives at $T/work/proj, so its store slug is the path
# with '/' -> '-'. $T/work/other is claimed by the OTHER tenant.
PROJ="$T/work/proj"; OTHER="$T/work/other"; SUB="$PROJ/api/src"
mkdir -p "$SUB" "$OTHER"
cat > "$T/engram.yaml" <<YAML
tenants:
  team-a:
    slugs: ['${PROJ//\//-}']
  team-b:
    slugs: ['${OTHER//\//-}']
YAML
CFG="$T/engram.yaml"

rpc='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"memory_recall","arguments":{"q":"anything","slug":"'"${OTHER//\//-}"'"}}}'

# 1. --nearest-store from a subdirectory.
out="$(cd "$SUB" && printf '%s\n' "$rpc" | timeout 20 "$MCP" --config "$CFG" --nearest-store 2>"$T/err")"
if [[ "$(printf '%s\n' "$out" | wc -l)" -eq 3 ]]; then ok "engram-mcp --nearest-store starts in a project subdirectory"
else bad "engram-mcp --nearest-store did not serve: $(cat "$T/err")"; fi

# The tenant is team-a: asking for team-b's store is refused, naming team-a.
refusal="$(printf '%s\n' "$out" | sed -n 3p | jq -r '.result.content[0].text // empty')"
if [[ "$refusal" == *"tenant 'team-a'"* && "$refusal" == *"another identity"* ]]; then ok "the enclosing store's tenant (team-a) was derived"
else bad "expected a team-a refusal, got: $refusal"; fi

(cd "$SUB" && printf '%s\n' "$rpc" | timeout 20 "$MCP" --config "$CFG" >/dev/null 2>"$T/err"); rc=$?
if [[ $rc -eq 2 ]]; then ok "without --nearest-store the same launch directory is refused (exit 2)"
else bad "expected exit 2 without --nearest-store, got $rc"; fi

# 2. readOnlyHint on every tool.
tools="$(printf '%s\n' "$out" | sed -n 2p)"
n="$(printf '%s' "$tools" | jq '.result.tools | length')"
ro="$(printf '%s' "$tools" | jq '[.result.tools[] | select(.annotations.readOnlyHint == true)] | length')"
if [[ "${n:-0}" -ge 1 && "$n" == "$ro" ]]; then ok "all $n advertised tools carry readOnlyHint=true"
else bad "tools/list: $ro of ${n:-?} tools are readOnlyHint"; fi

# 2b. A tenant with a vault adds the wiki tools: five tools, and wiki_write is the
# one that is not read-only (so Codex prompts before a note is written).
VAULT="$T/vault"; mkdir -p "$VAULT"
cat > "$T/engram-vault.yaml" <<YAML
vector_store:
  enabled: false
tenants:
  team-a:
    slugs: ['${PROJ//\//-}']
    vault: $VAULT
YAML
wtools="$(printf '%s\n' '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
  | (cd "$SUB" && timeout 20 "$MCP" --config "$T/engram-vault.yaml" --nearest-store 2>"$T/err") | jq -c .)"
wn="$(printf '%s' "$wtools" | jq '.result.tools | length')"
wro="$(printf '%s' "$wtools" | jq '[.result.tools[] | select(.annotations.readOnlyHint == true)] | length')"
wnot="$(printf '%s' "$wtools" | jq -r '[.result.tools[] | select(.annotations.readOnlyHint != true) | .name] | join(",")')"
if [[ "$wn" == 5 && "$wro" == 4 && "$wnot" == wiki_write ]]; then ok "a vaulted tenant lists five tools; only wiki_write is not read-only"
else bad "vaulted tenant tools/list: $wn tools, $wro read-only, not read-only: $wnot ($(cat "$T/err"))"; fi

# 2c. The same vaulted tenant with `addons.wiki: false` lists only the recall tools: the wiki
# tools exist where the wiki is on, and `true` with a vault lists all five.
for mode in false true; do
  cat > "$T/engram-vault-$mode.yaml" <<YAML
vector_store:
  enabled: false
addons:
  wiki: $mode
tenants:
  team-a:
    slugs: ['${PROJ//\//-}']
    vault: $VAULT
YAML
  mtools="$(printf '%s\n' '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
    | (cd "$SUB" && timeout 20 "$MCP" --config "$T/engram-vault-$mode.yaml" --nearest-store 2>"$T/err") | jq -c .)"
  mn="$(printf '%s' "$mtools" | jq '.result.tools | length')"
  mw="$(printf '%s' "$mtools" | jq '[.result.tools[] | select(.name | startswith("wiki_"))] | length')"
  if [[ "$mode" == false && "$mn" == "$n" && "$mw" == 0 ]]; then ok "addons.wiki: false with a vault lists no wiki tool ($mn tools)"
  elif [[ "$mode" == true && "$mn" == 5 && "$mw" == 3 ]]; then ok "addons.wiki: true with a vault lists the three wiki tools"
  else bad "addons.wiki: $mode with a vault: $mn tools, $mw wiki tools ($(cat "$T/err"))"; fi
done

# 3. recall hook.
prompt='what do you remember about the deployment pipeline please'
payload() { jq -nc --arg cwd "$SUB" --arg t "${1:-}" --arg p "$prompt" \
  '{prompt:$p, session_id:"s1", cwd:$cwd} + (if $t == "" then {} else {transcript_path:$t} end)'; }

payload | timeout 20 "$HOOK" --config "$CFG" >/dev/null 2>"$T/err"
if grep -q "not injecting" "$T/err"; then ok "hook without --nearest-store does not resolve a subdirectory"
else bad "hook without --nearest-store should refuse the subdirectory: $(cat "$T/err")"; fi

payload | timeout 20 "$HOOK" --config "$CFG" --nearest-store >/dev/null 2>"$T/err"; rc=$?
# Not refusing is not enough: a panic or an error would also skip "not injecting".
if [[ $rc -eq 0 ]] && ! grep -qiE "not injecting|panic|error" "$T/err"; then
  ok "hook --nearest-store resolves the enclosing store's tenant (exit 0, clean stderr)"
else bad "hook --nearest-store: rc=$rc stderr=$(cat "$T/err")"; fi

# --interactive-only: a `codex exec` transcript short-circuits before identity
# resolution, so the refusal above (which this cwd would otherwise hit) is absent.
printf '{"type":"session_meta","payload":{"source":"exec"}}\n' > "$T/exec.jsonl"
payload "$T/exec.jsonl" | timeout 20 "$HOOK" --config "$CFG" --interactive-only >"$T/out" 2>"$T/err"; rc=$?
if [[ $rc -eq 0 && ! -s "$T/out" && ! -s "$T/err" ]]; then ok "hook --interactive-only skips an exec session"
else bad "hook --interactive-only on exec: rc=$rc out=$(cat "$T/out") err=$(cat "$T/err")"; fi

printf '{"type":"session_meta","payload":{"source":"cli"}}\n' > "$T/cli.jsonl"
payload "$T/cli.jsonl" | timeout 20 "$HOOK" --config "$CFG" --interactive-only >/dev/null 2>"$T/err"
if grep -q "not injecting" "$T/err"; then ok "hook --interactive-only still handles an interactive session"
else bad "hook --interactive-only skipped an interactive session: $(cat "$T/err")"; fi

[[ $fails -eq 0 ]] && echo "all codex binary checks passed" || { echo "$fails check(s) failed"; exit 1; }
