#!/usr/bin/env bash
# test_install_codex.sh — engram_codex.py wires the Codex CLI to engram, and can
# take it out again, without disturbing anything else in ~/.codex.
#
# Regressions covered:
#   1. The MCP entry runs engram-mcp with --nearest-store and carries its own
#      ENGRAM_BIN/ENGRAM_CONFIG (Codex does not pass the daemon's env through).
#   2. The prompt hook is merged into hooks.json beside the operator's own hooks,
#      exactly once, and TRUSTED — Codex silently skips an untrusted hook — using
#      the hash Codex reports, not one computed here.
#   3. The MCP approval mode is set to "writes", or Codex refuses every recall
#      under `codex exec` and prompts for each one interactively.
#   4. Reinstall is a no-op (install.sh is also the updater): no re-add, no
#      hooks.json rewrite (which would move the hook and void its trust).
#   5. status notices drift; install repairs it and re-trusts.
#   6. uninstall restores hooks.json and AGENTS.md to the operator's content.
#   7. No codex on PATH: exit 3, nothing written.
set -uo pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
fails=0
ok()  { printf '  ✅ %s\n' "$1"; }
bad() { printf '  ❌ %s\n' "$1"; fails=$((fails + 1)); }

T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
export HOME="$T/home" CODEX_HOME="$T/home/.codex" FAKE_CODEX_LOG="$T/calls"
mkdir -p "$CODEX_HOME" "$T/engram/rust" "$T/bin"
: > "$FAKE_CODEX_LOG"
for b in engram-mcp engram-recall-hook; do printf '#!/bin/sh\n' > "$T/engram/rust/$b"; chmod +x "$T/engram/rust/$b"; done
printf 'local_enabled: true\n' > "$T/engram/engram.yaml"

# The operator's own content, which must survive install + uninstall untouched.
cat > "$CODEX_HOME/hooks.json" <<'EOF'
{
  "hooks": {
    "UserPromptSubmit": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "/usr/local/bin/my-own-hook"
          }
        ]
      }
    ]
  }
}
EOF
printf '@/home/me/RTK.md\n' > "$CODEX_HOME/AGENTS.md"
cp "$CODEX_HOME/hooks.json" "$T/hooks.orig"; cp "$CODEX_HOME/AGENTS.md" "$T/agents.orig"

# Fake codex: `mcp get/add/remove` over a JSON state file, and an `app-server`
# speaking just enough JSON-RPC (hooks/list, config/batchWrite) for trust.
cat > "$T/bin/codex" <<'EOF'
#!/usr/bin/env python3
import hashlib, json, os, re, sys
home = os.environ["CODEX_HOME"]; log = os.environ["FAKE_CODEX_LOG"]
mcp_path, trust_path = f"{home}/fake_mcp.json", f"{home}/fake_trust.json"
load = lambda p: json.load(open(p)) if os.path.exists(p) else {}
def record(*a):
    open(log, "a").write(" ".join(a) + "\n")
args = sys.argv[1:]
if args[:2] == ["mcp", "get"]:
    entry = load(mcp_path).get(args[2])
    if not entry: sys.exit(1)
    print(json.dumps({"name": args[2], "transport": {"type": "stdio", **entry}})); sys.exit(0)
if args[:2] == ["mcp", "add"]:
    record("mcp-add", *args[2:])
    name, rest = args[2], args[3:]
    env = {}
    while rest and rest[0] == "--env":
        k, v = rest[1].split("=", 1); env[k] = v; rest = rest[2:]
    assert rest[0] == "--"
    state = load(mcp_path); state[name] = {"command": rest[1], "args": rest[2:], "env": env}
    json.dump(state, open(mcp_path, "w")); sys.exit(0)
if args[:2] == ["mcp", "remove"]:
    record("mcp-remove", args[2]); state = load(mcp_path); state.pop(args[2], None)
    json.dump(state, open(mcp_path, "w")); sys.exit(0)
if args[:1] == ["app-server"]:
    for line in sys.stdin:
        msg = json.loads(line)
        if "id" not in msg: continue
        method, params, result = msg["method"], msg.get("params") or {}, {}
        if method == "hooks/list":
            hooks_json = f"{home}/hooks.json"
            data = load(hooks_json); trust = load(trust_path); hooks = []
            for gi, group in enumerate((data.get("hooks") or {}).get("UserPromptSubmit") or []):
                for hi, h in enumerate(group.get("hooks") or []):
                    key = f"{hooks_json}:user_prompt_submit:{gi}:{hi}"
                    digest = "sha256:" + hashlib.sha256(json.dumps(h, sort_keys=True).encode()).hexdigest()
                    hooks.append({"key": key, "command": h.get("command"), "sourcePath": hooks_json,
                                  "currentHash": digest,
                                  "trustStatus": "trusted" if trust.get(key) == digest else "untrusted"})
            result = {"data": [{"cwd": params["cwds"][0], "hooks": hooks}]}
        elif method == "config/batchWrite":
            for edit in params["edits"]:
                record("batchWrite", edit["keyPath"])
                m = re.match(r'hooks\.state\."(.+)"\.trusted_hash$', edit["keyPath"])
                if m:
                    trust = load(trust_path); trust[m.group(1)] = edit["value"]
                    json.dump(trust, open(trust_path, "w"))
                else:
                    table, key = edit["keyPath"].rsplit(".", 1)
                    with open(f"{home}/config.toml", "a") as fh:
                        fh.write(f'\n[{table}]\n{key} = "{edit["value"]}"\n')
            result = {"status": "ok"}
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
    sys.exit(0)
sys.exit(2)
EOF
chmod +x "$T/bin/codex"
export ENGRAM_CODEX_BIN="$T/bin/codex"
E=(python3 "$REPO/bin/engram_codex.py" --engram-home "$T/engram" --codex-home "$CODEX_HOME")

# ── 1-3. install ──────────────────────────────────────────────────────────────
"${E[@]}" install > "$T/out" 2>&1; rc=$?
[[ $rc -eq 0 ]] && ok "install exits 0" || { bad "install exited $rc"; cat "$T/out"; }
ADD="$(grep '^mcp-add' "$FAKE_CODEX_LOG")"
[[ "$ADD" == *"-- $T/engram/rust/engram-mcp --nearest-store"* ]] \
  && ok "MCP runs engram-mcp --nearest-store" || bad "MCP command wrong: $ADD"
[[ "$ADD" == *"--env ENGRAM_BIN=$T/engram"* && "$ADD" == *"--env ENGRAM_CONFIG=$T/engram/engram.yaml"* ]] \
  && ok "MCP entry carries ENGRAM_BIN + ENGRAM_CONFIG" || bad "MCP env missing: $ADD"
ENGRAM_HOOKS="$(jq '[.hooks.UserPromptSubmit[].hooks[] | select(.command | test("engram-recall-hook"))] | length' "$CODEX_HOME/hooks.json")"
[[ "$ENGRAM_HOOKS" == 1 ]] && ok "exactly one engram prompt hook" || bad "$ENGRAM_HOOKS engram hooks registered"
jq -e '[.hooks.UserPromptSubmit[].hooks[].command] | index("/usr/local/bin/my-own-hook") != null' "$CODEX_HOME/hooks.json" >/dev/null \
  && ok "operator's own hook kept" || bad "operator's hook was dropped"
jq -e '.hooks.UserPromptSubmit[].hooks[] | select(.command | test("engram-recall-hook")) | .command | test("--nearest-store --interactive-only")' "$CODEX_HOME/hooks.json" >/dev/null \
  && ok "hook runs --nearest-store --interactive-only" || bad "hook flags missing"
grep -q 'batchWrite hooks.state."'"$CODEX_HOME"'/hooks.json:user_prompt_submit:1:0".trusted_hash' "$FAKE_CODEX_LOG" \
  && ok "hook trusted under the key Codex reported" || bad "no trust write for the engram hook: $(cat "$FAKE_CODEX_LOG")"
grep -q 'default_tools_approval_mode = "writes"' "$CODEX_HOME/config.toml" \
  && ok "MCP approval mode set to writes" || bad "approval mode not written"
grep -q '^@/home/me/RTK.md' "$CODEX_HOME/AGENTS.md" && grep -q 'engram:begin' "$CODEX_HOME/AGENTS.md" \
  && ok "AGENTS.md: engram block appended, operator content kept" || bad "AGENTS.md wrong"

# The wiki clause is static (design D11): the block is a pure function of Paths, so it is
# byte-identical whether or not any tenant has a vault, and it is already in the installed file.
render_block() { python3 -I - "$REPO/bin" "$T/engram" "$CODEX_HOME" <<'PY'
import sys
sys.path.insert(0, sys.argv[1])
import engram_codex as c
print(c.agents_block(c.Paths(sys.argv[2], sys.argv[3])))
PY
}
cp "$T/engram/engram.yaml" "$T/engram.yaml.keep"
render_block > "$T/block.novault"
mkdir -p "$T/vault"
printf 'local_enabled: true\ntenants:\n  acme:\n    slugs: [-acme]\n    vault: %s\n' "$T/vault" > "$T/engram/engram.yaml"
# prove the fixture really has the wiki on, or the cmp below could not catch a config-dependent block.
# No PyYAML here (it is not importable under -I on every box): the same tenant shape goes in as a dict.
grep -q "^    vault: $T/vault\$" "$T/engram/engram.yaml" \
  && [[ "$(python3 -I -c 'import sys; sys.path.insert(0, sys.argv[1]); import engram_addons as a
cfg = {"tenants": {"acme": {"slugs": ["-acme"], "vault": sys.argv[2]}}}
print(",".join(a.wiki_tenants(cfg)))' "$REPO/bin" "$T/vault" 2>&1)" == acme ]] \
  && ok "fixture config has a wiki tenant" || bad "fixture config has no wiki tenant"
render_block > "$T/block.vault"
cp "$T/engram.yaml.keep" "$T/engram/engram.yaml"
cmp -s "$T/block.novault" "$T/block.vault" \
  && ok "AGENTS.md block identical with and without a tenant vault" || bad "AGENTS.md block depends on the config"
grep -q 'where the server$' "$T/block.novault" && grep -q 'also lists `wiki_search` and `wiki_fetch`, `wiki_search` then `wiki_fetch` for' "$T/block.novault" \
  && ok "AGENTS.md names wiki_search/wiki_fetch where the server lists them" || bad "AGENTS.md wiki clause missing"
grep -q 'wiki_write\|approval' "$T/block.novault" \
  && bad "AGENTS.md mentions wiki_write or approval" || ok "AGENTS.md: no wiki_write, no approval clause"
grep -q 'wiki' "$REPO/integrations/opencode/AGENTS.engram.md" "$REPO/integrations/hermes/SOUL.engram.md" \
  && bad "opencode/Hermes blocks must stay wiki-free" || ok "opencode and Hermes blocks stay wiki-free"
sed -n '/engram:begin/,/engram:end/p' "$CODEX_HOME/AGENTS.md" | cmp -s - "$T/block.novault" \
  && ok "installed AGENTS.md block is the rendered block" || bad "installed block differs from agents_block"

# ── 4. reinstall is a no-op ──────────────────────────────────────────────────
cp "$CODEX_HOME/hooks.json" "$T/hooks.after1"; CALLS="$(wc -l < "$FAKE_CODEX_LOG")"
"${E[@]}" install > "$T/out" 2>&1
cmp -s "$CODEX_HOME/hooks.json" "$T/hooks.after1" && ok "reinstall leaves hooks.json untouched" || bad "reinstall rewrote hooks.json"
[[ "$(wc -l < "$FAKE_CODEX_LOG")" == "$CALLS" ]] \
  && ok "reinstall: no re-add, no re-trust" || bad "reinstall made calls: $(tail -n +$((CALLS + 1)) "$FAKE_CODEX_LOG")"
[[ "$(grep -c 'engram:begin' "$CODEX_HOME/AGENTS.md")" == 1 ]] && ok "AGENTS.md block not duplicated" || bad "AGENTS.md block duplicated"

# ── 5. drift: status notices, install repairs + re-trusts ───────────────────
"${E[@]}" status > "$T/out" 2>&1 && ok "status: all wired" || { bad "status failed on a clean install"; cat "$T/out"; }
jq '(.hooks.UserPromptSubmit[].hooks[] | select(.command | test("engram-recall-hook")) | .timeout) = 99' \
  "$CODEX_HOME/hooks.json" > "$T/h" && mv "$T/h" "$CODEX_HOME/hooks.json"
"${E[@]}" status > "$T/out" 2>&1 && bad "status missed an edited hook" || ok "status: edited hook detected"
"${E[@]}" install > "$T/out" 2>&1
"${E[@]}" status > "$T/out" 2>&1 && ok "install repaired + re-trusted the hook" || { bad "still broken after reinstall"; cat "$T/out"; }

# ── 6. uninstall restores the operator's files ──────────────────────────────
"${E[@]}" uninstall > "$T/out" 2>&1
jq -S . "$CODEX_HOME/hooks.json" > "$T/h1"; jq -S . "$T/hooks.orig" > "$T/h2"
cmp -s "$T/h1" "$T/h2" && ok "uninstall: hooks.json back to the operator's" || bad "hooks.json not restored: $(cat "$CODEX_HOME/hooks.json")"
cmp -s "$CODEX_HOME/AGENTS.md" "$T/agents.orig" && ok "uninstall: AGENTS.md back to the operator's" || bad "AGENTS.md not restored: $(cat "$CODEX_HOME/AGENTS.md")"
grep -q '^mcp-remove engram-rust' "$FAKE_CODEX_LOG" && ok "uninstall: MCP entry removed" || bad "MCP entry not removed"

# ── 7. no codex: exit 3, nothing written ─────────────────────────────────────
rm -rf "$CODEX_HOME"; mkdir -p "$CODEX_HOME"
ENGRAM_CODEX_BIN="" PATH="/usr/bin:/bin" "${E[@]}" install > "$T/out" 2>&1; rc=$?
[[ $rc -eq 3 && -z "$(ls -A "$CODEX_HOME")" ]] && ok "no codex: exit 3, nothing written" || bad "no codex: rc=$rc, wrote $(ls -A "$CODEX_HOME")"

[[ $fails -eq 0 ]] && echo "PASS test_install_codex" || { echo "FAIL test_install_codex ($fails)"; exit 1; }
