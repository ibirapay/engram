#!/usr/bin/env bash
# test_install_vector_addon.sh — install.sh and addons.vector: with the embedded SQLite store the
# installer builds no vector venv, registers no engram-vector MCP server, starts no Qdrant and
# seeds the store with engram-index; with Qdrant (the default) it does what it always did.
#
# Everything the installer could reach is a stub on a HERMETIC PATH (a directory of symlinks plus
# the stubs; the real claude, docker, hermes, uv and systemctl are never on it):
#   cargo     "builds" the binaries; engram-index logs its argv, engram-app prints `addons list --json`
#             (the vector selection read through bin/engram_addons.py, the Python twin of the Rust one)
#   python3   a wrapper: `-m venv DIR` makes a fake venv whose pip only logs; everything else is the
#             real interpreter, so no package is ever downloaded
#   claude / docker / systemctl   log their arguments (TOOL_LOG)
# HOME and ENGRAM_CLAUDE_HOME are sandboxed per scenario. Nothing touches the live ~/.claude.
set -uo pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
fails=0
ok()  { printf '  ✅ %s\n' "$1"; }
bad() { printf '  ❌ %s\n' "$1"; fails=$((fails + 1)); }

T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
STUBS="$T/stubs"; mkdir -p "$STUBS"
PYREAL="$(command -v python3)"
python3 -c 'import yaml' 2>/dev/null || { echo "skip — PyYAML not installed"; exit 0; }

cat > "$T/engram-app.tpl" <<'TPL'
#!/usr/bin/env bash
echo "engram-app $*" >> "${TOOL_LOG:-/dev/null}"
[[ "$1 $2 $3" == "addons list --json" && "$4" == --config ]] || exit 2
exec python3 -c 'import json, sys, yaml; sys.path.insert(0, sys.argv[1]); import engram_addons as a
rows = [{"kind": "graph", "name": "sqlite", "feature": None, "compiled": True}]
try:
    cfg = yaml.safe_load(open(sys.argv[2])) or {}
except OSError:
    print(json.dumps({"addons": rows, "config": {"path": sys.argv[2], "loaded": False, "error": "cannot read", "graph": None, "vector": None, "unknown_keys": []}}))
    sys.exit(0)
err = a.config_error(cfg)
print(json.dumps({"addons": rows, "config": {"path": sys.argv[2], "loaded": not err, "error": err,
    "graph": None if err else {"addon": a.graph_addon(cfg, {}), "raw": a.graph_raw(cfg, {}), "source": a.graph_source(cfg, {}), "ignored_graph_backend": None},
    "vector": None if err else {"addon": a.vector_addon(cfg), "raw": a.vector_raw(cfg), "source": a.vector_source(cfg), "enabled": bool((cfg.get("vector_store") or {}).get("enabled"))},
    "unknown_keys": []}}))' "$STUB_REPO/bin" "$5"
TPL
cat > "$STUBS/cargo" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${CARGO_LOG:?}"
out="${CARGO_TARGET_DIR:?}/release"; mkdir -p "$out"
for b in engram-graph-copy engram-graph-query engram-graph-to-sqlite engram-lifecycle engram-mcp \
         engram-native-graph-sync engram-recall engram-recall-hook engram-wiki-index; do
  printf 'BUILT\n' > "$out/$b"; chmod 755 "$out/$b"
done
# engram-index logs its argv; STUB_INDEX_FAIL=1 makes it fail (no embedding endpoint)
cat > "$out/engram-index" <<'IDX'
#!/usr/bin/env bash
echo "engram-index $* (slug=${CLAUDE_MEMORY_SLUG:-})" >> "${TOOL_LOG:?}"
[[ "${STUB_INDEX_FAIL:-0}" == 1 ]] && { echo "engram-index: embedding endpoint down" >&2; exit 1; }
echo "indexed 3 memory(ies)"
IDX
chmod 755 "$out/engram-index"
cp "$STUB_APP_TPL" "$out/engram-app"; chmod 755 "$out/engram-app"
exit 0
STUB
cat > "$STUBS/python3" <<'STUB'
#!/usr/bin/env bash
if [[ "$1 $2" == "-m venv" ]]; then
  d="$3"; mkdir -p "$d/bin"
  printf '#!/usr/bin/env bash\necho "venv-pip $*" >> "${TOOL_LOG:-/dev/null}"\n' > "$d/bin/pip"
  printf '#!/usr/bin/env bash\necho "venv-python $*" >> "${TOOL_LOG:-/dev/null}"\necho "[vector] rebuilt collection — 3 memory(ies) indexed"\n' > "$d/bin/python"
  chmod 755 "$d/bin/pip" "$d/bin/python"; exit 0
fi
exec "$PYREAL" "$@"
STUB
for tool in claude docker systemctl; do
  cat > "$STUBS/$tool" <<STUB
#!/usr/bin/env bash
echo "$tool \$*" >> "\${TOOL_LOG:?}"
exit 0
STUB
done
chmod 755 "$STUBS"/*

bin_for() {
    local name="$1" d="$T/bin-$1" t p
    [[ -d "$d" ]] && { printf '%s' "$d"; return; }
    mkdir -p "$d"
    for t in bash env awk sed grep egrep install cmp mkdir cp mv rm cat tr head tail od openssl \
             date mktemp find sort uniq wc dirname basename ls chmod touch sleep readlink id \
             jq tee diff stat cut xargs sha256sum ln printf true false; do
        p="$(command -v "$t" 2>/dev/null)" && [[ -x "$p" ]] && ln -sf "$p" "$d/$t"
    done
    for t in "$STUBS"/*; do ln -sf "$t" "$d/$(basename "$t")"; done
    printf '%s' "$d"
}

# run_i <name> [ENV=VALUE ...] -- <install.sh args>
run_i() {
    local name="$1"; shift
    local d="$T/$name"; mkdir -p "$d/home" "$d/target"
    local envs=()
    while [[ "$1" != -- ]]; do envs+=("${1//@D@/$d}"); shift; done; shift
    : > "$d/cargo.log"; : >> "$d/tools.log"
    env -i HOME="$d/home" ENGRAM_CLAUDE_HOME="$d/home/.claude" CODEX_HOME="$d/home/.codex" \
        HERMES_HOME="$d/home/.hermes" ENGRAM_SYSTEMD_SYSTEM_DIR="$d/systemd" \
        CARGO_LOG="$d/cargo.log" CARGO_TARGET_DIR="$d/target" TOOL_LOG="$d/tools.log" \
        STUB_REPO="$REPO" STUB_APP_TPL="$T/engram-app.tpl" PYREAL="$PYREAL" \
        CLAUDE_MEMORY_SLUG=-vec TMPDIR="$T" PATH="$(bin_for all)" "${envs[@]}" \
        "$REPO/install.sh" --no-codex --no-hermes --no-opencode \
        --daemon none --backend claude --storage local --yes "$@" >"$d/out" 2>&1
}
cl()    { printf '%s/%s/home/.claude' "$T" "$1"; }
tools() { cat "$T/$1/tools.log"; }
cfg() { mkdir -p "$(cl "$1")"; printf '%s\n' "$2" > "$(cl "$1")/engram.yaml"; }
count() { grep -c -- "$2" "$1" || true; }
vec_cfg() {   # what addons.vector the written config says, through the Python twin
    python3 -c 'import sys, yaml; sys.path.insert(0, sys.argv[1]); import engram_addons as a
c = yaml.safe_load(open(sys.argv[2])); print(a.vector_raw(c), a.vector_source(c), bool((c.get("vector_store") or {}).get("enabled")))' \
        "$REPO/bin" "$(cl "$1")/engram.yaml"
}
no_qdrant() {   # no_qdrant <name>: nothing of Qdrant's was built, registered or started
    [[ ! -e "$(cl "$1")/vector/venv" ]] && ! grep -q 'engram-vector' "$T/$1/tools.log" \
        && ! grep -q '^docker' "$T/$1/tools.log" && ! grep -q 'pip' "$T/$1/tools.log" \
        && ! grep -qi 'start Qdrant' "$T/$1/out"
}

# ── 0. the shipped example: a commented selection the installer can switch on ─────────
grep -Eq '^  # vector: qdrant( |$)' "$REPO/engram.yaml.example" \
    && ok "engram.yaml.example carries '# vector: qdrant' under addons:" || bad "the example has no commented vector line"
[[ "$(python3 -c 'import sys, yaml; sys.path.insert(0, sys.argv[1]); import engram_addons as a
print(a.vector_addon(yaml.safe_load(open(sys.argv[2]))))' "$REPO/bin" "$REPO/engram.yaml.example")" == qdrant ]] \
    && ok "engram.yaml.example selects qdrant (the default) by saying nothing" || bad "the example does not select qdrant"

# ── 1. fresh install, --vector --vector-addon sqlite ──────────────────────────────────
run_i f1 -- --vector --vector-addon sqlite \
    && ok "fresh sqlite install succeeds" || bad "fresh sqlite install failed: $(tail -8 "$T/f1/out")"
[[ "$(vec_cfg f1)" == "sqlite addons True" ]] \
    && ok "engram.yaml: addons.vector: sqlite and vector_store.enabled: true" || bad "engram.yaml: $(vec_cfg f1)"
no_qdrant f1 && ok "sqlite: no vector venv, no engram-vector MCP, no docker, no pip, no 'start Qdrant'" \
    || bad "sqlite touched Qdrant's footprint: $(tools f1); $(grep -i qdrant "$T/f1/out")"
grep -q 'the embedded SQLite store' "$T/f1/out" && ok "sqlite: the installer says what it is doing" || bad "no sqlite line: $(grep -i vector "$T/f1/out")"
grep -q "^engram-index --config $(cl f1)/engram.yaml --rebuild (slug=-vec)" "$T/f1/tools.log" \
    && ok "sqlite: the store is seeded with engram-index --rebuild for the installer's slug" || bad "no seed: $(tools f1)"
[[ -x "$(cl f1)/rust/engram-index" ]] && ok "sqlite: engram-index is installed" || bad "engram-index not installed"
grep -q 'vector rebuild: indexed 3 memory' "$T/f1/out" && ok "sqlite: the seed's result is reported" || bad "seed output: $(grep -i rebuild "$T/f1/out")"

# a seed that fails (no embedding endpoint) is a warning, not a failed install
run_i f1b STUB_INDEX_FAIL=1 -- --vector --vector-addon sqlite \
    && grep -q 'vector rebuild failed' "$T/f1b/out" \
    && ok "sqlite: a failed seed warns and the install still succeeds" || bad "a failed seed: rc/out $(tail -5 "$T/f1b/out")"

# ── 2. fresh install, the default stays Qdrant ────────────────────────────────────────
run_i f2 -- --vector && ok "fresh qdrant install succeeds" || bad "fresh qdrant install failed: $(tail -8 "$T/f2/out")"
[[ "$(vec_cfg f2)" == "qdrant default True" ]] && ok "engram.yaml: no addons.vector line, vector_store.enabled: true" || bad "engram.yaml: $(vec_cfg f2)"
[[ -x "$(cl f2)/vector/venv/bin/python" ]] && grep -q '^venv-pip install -q mcp\[cli\] qdrant-client' "$T/f2/tools.log" \
    && ok "qdrant: the vector venv is built from qdrant-client" || bad "qdrant venv: $(tools f2)"
grep -q '^claude mcp add --scope user engram-vector' "$T/f2/tools.log" \
    && ok "qdrant: the engram-vector MCP server is registered" || bad "qdrant MCP: $(tools f2)"
grep -q 'start Qdrant: cd' "$T/f2/out" && ok "qdrant: the start hint is printed" || bad "no start hint"
grep -q '^docker' "$T/f2/tools.log" && bad "qdrant: docker was called (it only prints the hint)" || ok "qdrant: docker is never called either"
grep -q '^engram-index' "$T/f2/tools.log" && bad "qdrant: the Rust indexer seeded (the Python vector_sync does)" || ok "qdrant: seeded by vector_sync.py, not engram-index"

run_i f2b --  --vector --vector-addon qdrant && [[ "$(vec_cfg f2b)" == "qdrant default True" ]] \
    && ok "--vector-addon qdrant writes nothing (it is the default)" || bad "--vector-addon qdrant: $(vec_cfg f2b)"

# ── 3. --no-vector keeps its meaning, for both stores ─────────────────────────────────
run_i n1 -- --no-vector --vector-addon sqlite && [[ "$(vec_cfg n1)" == "sqlite addons False" ]] && no_qdrant n1 \
    && ! grep -q '^engram-index' "$T/n1/tools.log" && ! grep -q 'embedded SQLite store' "$T/n1/out" \
    && ok "--no-vector --vector-addon sqlite: the selection is written, the index stays off, nothing runs" \
    || bad "--no-vector sqlite: $(vec_cfg n1); $(tools n1)"
cfg n2 $'backend: claude\naddons:\n  vector: sqlite\nvector_store:\n  enabled: true'
run_i n2 -- --no-vector && no_qdrant n2 && ! grep -q '^engram-index' "$T/n2/tools.log" \
    && ok "--no-vector on a sqlite config: no vector step" || bad "--no-vector, existing sqlite: $(tools n2)"

# ── 4. an existing config is never edited ─────────────────────────────────────────────
cfg e1 $'backend: claude\naddons:\n  graph: sqlite\n  vector: sqlite\nvector_store:\n  enabled: true'
before="$(cat "$(cl e1)/engram.yaml")"
run_i e1 -- --vector && ok "existing sqlite config: install succeeds" || bad "existing sqlite: $(tail -6 "$T/e1/out")"
[[ "$(cat "$(cl e1)/engram.yaml")" == "$before" ]] && ok "existing sqlite config: engram.yaml is byte for byte unchanged" || bad "engram.yaml was edited"
no_qdrant e1 && grep -q '^engram-index .*--rebuild' "$T/e1/tools.log" \
    && ok "existing sqlite config: no Qdrant footprint, the store is seeded" || bad "existing sqlite: $(tools e1)"

cfg e2 $'backend: claude\nvector_store:\n  enabled: true'
run_i e2 -- --vector-addon sqlite; rc=$?
[[ $rc == 2 ]] && grep -q "selects 'qdrant'" "$T/e2/out" && grep -q 'nothing was changed' "$T/e2/out" \
    && ok "--vector-addon sqlite on a config that selects qdrant: exit 2, nothing changed" || bad "conflicting flag: rc=$rc $(tail -5 "$T/e2/out")"
[[ ! -e "$(cl e2)/rust" && ! -e "$(cl e2)/hooks" ]] && ok "...and nothing was placed" || bad "files were placed before the refusal"
cfg e3 $'backend: claude\naddons:\n  vector: sqlite\nvector_store:\n  enabled: true'
run_i e3 -- --vector-addon sqlite && ok "--vector-addon confirming the config's own selection is fine" || bad "confirming flag refused: $(tail -4 "$T/e3/out")"

cfg u1 $'backend: claude\naddons:\n  vector: pgvector\nvector_store:\n  enabled: true'
run_i u1 -- --vector && no_qdrant u1 && ! grep -q '^engram-index' "$T/u1/tools.log" \
    && grep -q "addons.vector: 'pgvector' is not a vector add-on this engram knows" "$T/u1/out" \
    && ok "an unknown add-on: warned, nothing vector is built, registered or seeded" || bad "unknown add-on: $(grep -i vector "$T/u1/out"); $(tools u1)"

# ── 5. the flag is validated before anything happens ──────────────────────────────────
run_i b1 -- --vector-addon pgvector; rc=$?
[[ $rc == 2 ]] && grep -q 'must be qdrant or sqlite' "$T/b1/out" && [[ ! -e "$(cl b1)" || -z "$(ls -A "$(cl b1)" 2>/dev/null)" ]] \
    && ok "--vector-addon pgvector: exit 2, nothing placed" || bad "bad flag: rc=$rc $(tail -3 "$T/b1/out")"
run_i b2 ENGRAM_VECTOR_ADDON=sqlite -- --vector && [[ "$(vec_cfg b2)" == "sqlite addons True" ]] \
    && ok "ENGRAM_VECTOR_ADDON is the flag's twin" || bad "env twin: $(vec_cfg b2)"

((fails == 0)) && echo "install vector add-on: all checks passed" || { echo "install vector add-on: $fails check(s) failed"; exit 1; }
