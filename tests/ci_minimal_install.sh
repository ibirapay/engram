#!/usr/bin/env bash
# ci_minimal_install.sh — a fresh, service-free install: the core plus the sqlite graph.
#
# Runs the real install.sh (it builds the Rust binaries with cargo) into a throwaway HOME
# on a box with no Docker, Neo4j, Qdrant, uv, LLM or agent CLIs, as a minimal container
# is, then checks that:
#   1. the core binaries are installed, and nothing an add-on brings: no engram-embed, no
#      engram-wiki-index (no tenant has a vault), no Graphiti venv/compose/.env, no vector
#      venv, no SilverBullet files;
#   2. engram.yaml selects sqlite, and `engram-app addons list --json` agrees (sqlite
#      selected and built, neo4j and graphiti not built, the wiki off);
#   3. it starts and recalls: a memory written into a store is found by engram-recall
#      (keyword leg), and engram-mcp lists exactly the two core recall tools.
#
# Not part of tests/run_all.sh (it builds release binaries and needs cargo); CI runs it in
# a container (.github/workflows/ci.yml, job minimal-install). Locally:
#   docker run --rm -v "$PWD:/src:ro" rust:1-bookworm bash -c \
#     'apt-get update -qq && apt-get install -y -qq python3 python3-yaml jq >/dev/null &&
#      cp -r /src /work && /work/tests/ci_minimal_install.sh'
set -euo pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
fails=0
ok()  { printf '  ✅ %s\n' "$1"; }
bad() { printf '  ❌ %s\n' "$1"; fails=$((fails + 1)); }

H="$(mktemp -d)"
export HOME="$H"
unset CLAUDE_CONFIG_DIR ENGRAM_CLAUDE_HOME ENGRAM_CONFIG ENGRAM_GRAPH_BACKEND ENGRAM_GRAPH_ADDON
CLAUDE="$H/.claude"
for tool in docker neo4j uv claude codex hermes opencode; do
  command -v "$tool" >/dev/null && echo "note: $tool is on PATH; this check is meant for a bare box"
done

echo "── install (core + sqlite) into $H"
(cd "$H" && "$REPO/install.sh" --yes --daemon none --backend claude --storage local \
   --no-vector --no-codex --no-hermes --no-opencode --no-start-services) >"$H/install.log" 2>&1 \
  || { tail -40 "$H/install.log"; echo "install.sh failed"; exit 1; }
ok "install.sh succeeded"

# ── 1. what is installed, and what is not ────────────────────────────────────
for b in engram-app engram-graph-copy engram-graph-query engram-graph-to-sqlite engram-index \
         engram-lifecycle engram-mcp engram-native-graph-sync engram-recall engram-recall-hook; do
  [[ -x "$CLAUDE/rust/$b" ]] || bad "core binary $b not installed"
done
ok "core binaries installed"
[[ ! -e "$CLAUDE/rust/engram-embed" ]] && ok "no engram-embed" || bad "engram-embed installed"
[[ ! -e "$CLAUDE/rust/engram-wiki-index" ]] && ok "no engram-wiki-index (wiki off)" || bad "engram-wiki-index installed"
for path in graph/venv graph/docker-compose.yml graph/.env vector/venv; do
  [[ ! -e "$CLAUDE/$path" ]] || bad "$CLAUDE/$path exists"
done
ok "no Graphiti venv, compose or .env; no vector venv"
if find "$H" -iname '*silverbullet*' | grep -q .; then bad "SilverBullet files: $(find "$H" -iname '*silverbullet*')"
else ok "no SilverBullet files"; fi

# ── 2. the selection ─────────────────────────────────────────────────────────
grep -Eq '^  graph: sqlite' "$CLAUDE/engram.yaml" && ok "engram.yaml selects sqlite" || bad "engram.yaml: $(grep -n graph "$CLAUDE/engram.yaml" | head -3)"
"$CLAUDE/rust/engram-app" --config "$CLAUDE/engram.yaml" addons list --json > "$H/addons.json"
python3 - "$H/addons.json" <<'PY' && ok "addons list: sqlite selected and built, neo4j/graphiti not built, wiki off" || bad "addons list: $(head -c 600 "$H/addons.json")"
import json, sys
doc = json.load(open(sys.argv[1]))
rows = {(r["kind"], r["name"]): r for r in doc["addons"]}
assert doc["config"]["loaded"] is True, doc["config"]
assert doc["config"]["graph"]["addon"] == "sqlite", doc["config"]["graph"]
assert rows[("graph", "sqlite")]["selected"] is True and rows[("graph", "sqlite")]["compiled"] is True
assert rows[("graph", "neo4j")]["compiled"] is False
assert rows[("graph", "graphiti")]["compiled"] is False
assert doc["config"]["wiki"]["effective"] is False, doc["config"]["wiki"]
assert rows[("vector", "qdrant")]["selected"] is False
PY

# ── 3. it starts and recalls ─────────────────────────────────────────────────
mkdir -p "$CLAUDE/projects/-ci/memory"
printf -- '---\nname: gateway dns\ndescription: the gateway resolves through unbound\ntype: reference\n---\nThe gateway host runs unbound as its DNS resolver.\n' \
  > "$CLAUDE/projects/-ci/memory/gateway.md"
"$CLAUDE/rust/engram-recall" --config "$CLAUDE/engram.yaml" --slug -ci "which dns resolver does the gateway use" > "$H/recall.json" 2>"$H/recall.err" \
  || bad "engram-recall failed: $(cat "$H/recall.err")"
python3 - "$H/recall.json" <<'PY' && ok "engram-recall finds the memory (keyword leg)" || bad "recall: $(cat "$H/recall.json")"
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["legs"]["keyword"] == "ok", doc["legs"]
assert any(r["file"] == "gateway.md" for r in doc["results"]), doc["results"]
PY
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"ci","version":"1"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
  | ENGRAM_CONFIG="$CLAUDE/engram.yaml" CLAUDE_MEMORY_SLUG=-ci timeout 20 "$CLAUDE/rust/engram-mcp" > "$H/mcp.out" 2>/dev/null || true
python3 - "$H/mcp.out" <<'PY' && ok "engram-mcp lists the two core recall tools only" || bad "tools/list: $(head -c 600 "$H/mcp.out")"
import json, sys
tools = None
for line in open(sys.argv[1]):
    try:
        message = json.loads(line)
    except ValueError:
        continue
    if message.get("id") == 2:
        tools = sorted(tool["name"] for tool in message["result"]["tools"])
assert tools == ["memory_recall", "memory_recall_hybrid"], tools
PY

((fails == 0)) && echo "minimal install: all checks passed" || { echo "minimal install: $fails check(s) failed"; exit 1; }
