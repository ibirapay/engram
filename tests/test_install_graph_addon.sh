#!/usr/bin/env bash
# test_install_graph_addon.sh — install.sh --graph-addon: the built binary picks the Cargo
# features; the graphiti footprint (scripts, uv venv, .env, Neo4j compose, MCP) and its hard
# stops (design §4, phase 3 commit 8).
#
# Everything the installer could reach is a stub on a HERMETIC PATH (a directory of symlinks
# plus the stubs; the real claude, docker, hermes, uv and systemctl are never on it):
#   cargo    "builds" an engram-app that is a script printing `addons list --json`; its graphiti
#            row is compiled only when the build was asked for --features ...graphiti
#   uv       logs; `uv venv` makes a fake venv; `uv pip install` marks the pins satisfied
#   claude / docker / hermes / systemctl   log their arguments (TOOL_LOG)
# The fake venv python answers the metadata probe from a marker file (.pins_ok), so no
# package is ever imported or downloaded. CLAUDE_CONFIG_DIR, HOME, HERMES_HOME and
# ENGRAM_CLAUDE_HOME are sandboxed per scenario. Nothing touches the live ~/.claude, its graph
# venv or Neo4j.
set -uo pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
fails=0
ok()  { printf '  ✅ %s\n' "$1"; }
bad() { printf '  ❌ %s\n' "$1"; fails=$((fails + 1)); }

T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
STUBS="$T/stubs"; mkdir -p "$STUBS"
FIX="$REPO/tests/fixtures/addon_aliases.json"
PYREAL="$(command -v python3)"

# ── the stubs ────────────────────────────────────────────────────────────────
# engram-app: what `cargo build` leaves in target/release/engram-app. @COMPILED@ is baked in.
cat > "$T/engram-app.tpl" <<'TPL'
#!/usr/bin/env bash
echo "$*" >> "${STUBAPP_LOG:-/dev/null}"
[[ "$1 $2 $3" == "addons list --json" && "$4" == --config ]] || exit 2
COMPILED=@COMPILED@
NEO4J=@NEO4J@
exec python3 -c 'import json, os, sys, yaml; sys.path.insert(0, sys.argv[1]); import engram_addons as a
env = os.environ
rows = [{"kind": "graph", "name": "sqlite", "feature": None, "compiled": True},
        {"kind": "graph", "name": "neo4j", "feature": "neo4j", "compiled": sys.argv[4] == "1"},
        {"kind": "graph", "name": "graphiti", "feature": "graphiti", "compiled": sys.argv[3] == "1"}]
unknown = env.get("STUB_UNKNOWN_KEYS", "").split()
try:
    cfg = yaml.safe_load(open(sys.argv[2])) or {}
except OSError:
    print(json.dumps({"addons": rows, "config": {"path": sys.argv[2], "loaded": False,
        "error": "cannot read the config", "graph": None, "unknown_keys": []}}))
    sys.exit(0)
err = a.config_error(cfg)
print(json.dumps({"addons": rows, "config": {"path": sys.argv[2], "loaded": not err, "error": err,
    "graph": None if err else {"addon": a.graph_addon(cfg, env), "raw": a.graph_raw(cfg, env),
                                "source": a.graph_source(cfg, env), "ignored_graph_backend": None},
    "unknown_keys": [] if err else unknown}}))' "$STUB_REPO/bin" "$5" "$COMPILED" "$NEO4J"
TPL
cat > "$STUBS/cargo" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${CARGO_LOG:?}"
# STUB_CARGO_FAIL_GRAPHITI=1: only the build that asks for the graphiti feature fails
if [[ "${STUB_CARGO_FAIL_GRAPHITI:-0}" == 1 && "$*" == *graphiti* ]]; then
  echo "error[E0000]: stub graphiti build failure" >&2; exit 101
fi
out="${CARGO_TARGET_DIR:?}/release"; mkdir -p "$out"
for b in engram-graph-copy engram-graph-query engram-graph-to-sqlite engram-index engram-lifecycle engram-mcp \
         engram-native-graph-sync engram-recall engram-recall-hook engram-wiki-index; do
  printf 'BUILT\n' > "$out/$b"; chmod 755 "$out/$b"
done
compiled=0
case "$*" in *graphiti*) [[ "${STUB_NEVER_COMPILE:-0}" == 1 ]] || compiled=1;; esac
[[ "${STUB_ALWAYS_COMPILED:-0}" == 1 ]] && compiled=1
neo4j=0
case "$*" in *neo4j*) [[ "${STUB_NEVER_COMPILE:-0}" == 1 ]] || neo4j=1;; esac
sed "s/@COMPILED@/$compiled/; s/@NEO4J@/$neo4j/" "$STUB_APP_TPL" > "$out/engram-app"; chmod 755 "$out/engram-app"
exit 0
STUB
cat > "$STUBS/uv" <<'STUB'
#!/usr/bin/env bash
echo "uv $*" >> "${TOOL_LOG:?}"
case "$1 $2" in
  "venv "*)
    d="${@: -1}"; mkdir -p "$d/bin"
    # the fake venv interpreter: only the metadata probe is ever run through it
    printf '#!/usr/bin/env bash\necho "venv-python $*" >> "${TOOL_LOG:-/dev/null}"\n[[ -f "$(dirname "$0")/../.pins_ok" ]]\n' > "$d/bin/python"
    chmod 755 "$d/bin/python"; exit 0;;
  "pip install")
    [[ "${STUB_UV_PIP_FAIL:-0}" == 1 ]] && { echo "uv: no network" >&2; exit 1; }
    py=""; prev=""; for a in "$@"; do [[ "$prev" == --python ]] && py="$a"; prev="$a"; done
    [[ "${STUB_UV_PIP_NOFIX:-0}" == 1 ]] || touch "$(dirname "$py")/../.pins_ok"
    exit 0;;
esac
exit 0
STUB
cat > "$STUBS/claude" <<'STUB'
#!/usr/bin/env bash
echo "claude $*" >> "${TOOL_LOG:?}"
case "$1 $2" in
  "mcp list") [[ -n "${CLAUDE_LIST:-}" ]] && printf '%s\n' "$CLAUDE_LIST";;
  "mcp get")  [[ -n "${CLAUDE_GET:-}" ]] && printf '%s\n' "$CLAUDE_GET";;
esac
exit 0
STUB
cat > "$STUBS/docker" <<'STUB'
#!/usr/bin/env bash
echo "docker $* (cwd=$(pwd))" >> "${TOOL_LOG:?}"
case "$1" in
  ps) [[ -n "${DOCKER_PS:-}" ]] && printf '%s\n' "$DOCKER_PS";;
  inspect) echo unless-stopped;;
esac
exit 0
STUB
cat > "$STUBS/hermes" <<'STUB'
#!/usr/bin/env bash
echo "hermes $*" >> "${TOOL_LOG:?}"
# Stateful like the real thing: `mcp add <name> ...` appends a table row, `mcp list` prints the
# rows, so an installer that mis-detects an existing entry shows up as a missing `mcp add`.
state="${HERMES_HOME:?}/stub-mcp-list"
if [[ "$1 $2" == "mcp add" ]]; then
    mkdir -p "$HERMES_HOME"; printf '  %-14s stdio   %s\n' "$3" "${*:4}" >> "$state"
elif [[ "$1 $2" == "mcp list" ]]; then
    echo "  Name           Transport  Command"; [[ -f "$state" ]] && cat "$state"
fi
exit 0
STUB
cat > "$STUBS/systemctl" <<'STUB'
#!/usr/bin/env bash
echo "systemctl $*" >> "${TOOL_LOG:?}"
exit 0
STUB
chmod 755 "$STUBS"/*

# bin_for <name> [tool ...] — a hermetic PATH directory: the base tools the installer needs
# (symlinks) plus every stub except the named ones.
bin_for() {
    local name="$1"; shift
    local d="$T/bin-$name" skip=" $* " t p
    [[ -d "$d" ]] && { printf '%s' "$d"; return; }
    mkdir -p "$d"
    for t in bash env awk sed grep egrep install cmp mkdir cp mv rm cat tr head tail od openssl \
             date mktemp find sort uniq wc dirname basename ls chmod touch sleep readlink id \
             jq tee diff stat cut xargs sha256sum ln printf true false; do
        p="$(command -v "$t" 2>/dev/null)" && [[ -x "$p" ]] && ln -sf "$p" "$d/$t"
    done
    ln -sf "$PYREAL" "$d/python3"
    for t in "$STUBS"/*; do
        [[ "$skip" == *" $(basename "$t") "* ]] || ln -sf "$t" "$d/$(basename "$t")"
    done
    printf '%s' "$d"
}

export STUB_REPO="$REPO" STUB_APP_TPL="$T/engram-app.tpl"

# ── the runner ───────────────────────────────────────────────────────────────
# run_i <name> [ENV=VALUE ...] -- <install.sh args>   (PATH is hermetic unless NOPATH_SKIP names tools)
# Output: $T/<name>/{home,target,out,cargo.log,tools.log}.
run_i() {
    local name="$1"; shift
    local d="$T/$name"; mkdir -p "$d/home" "$d/target"
    local envs=()
    while [[ "$1" != -- ]]; do envs+=("${1//@D@/$d}"); shift; done; shift
    : > "$d/cargo.log"; : >> "$d/tools.log"
    env -i HOME="$d/home" ENGRAM_CLAUDE_HOME="$d/home/.claude" CODEX_HOME="$d/home/.codex" \
        HERMES_HOME="$d/home/.hermes" ENGRAM_SYSTEMD_SYSTEM_DIR="$d/systemd" \
        CARGO_LOG="$d/cargo.log" CARGO_TARGET_DIR="$d/target" TOOL_LOG="$d/tools.log" \
        STUBAPP_LOG="$d/stubapp.log" STUB_REPO="$REPO" STUB_APP_TPL="$T/engram-app.tpl" \
        TMPDIR="$T" PATH="$(bin_for "${PATHSET:-all}" ${PATHSKIP:-})" "${envs[@]}" \
        "$REPO/install.sh" --no-vector --no-codex --no-hermes --no-opencode \
        --daemon none --backend claude --storage local --yes "$@" >"$d/out" 2>&1
}
cl()    { printf '%s/%s/home/.claude' "$T" "$1"; }
tools() { cat "$T/$1/tools.log"; }
cargo_log() { cat "$T/$1/cargo.log"; }
builds()    { grep -c . "$T/$1/cargo.log" || true; }
cfg() {   # cfg <name> <yaml text>: a pre-existing engram.yaml
    mkdir -p "$(cl "$1")"; printf '%s\n' "$2" > "$(cl "$1")/engram.yaml"
}
selects_graphiti() { printf 'backend: claude\naddons:\n  graph: graphiti\n'; }
fake_venv() {   # fake_venv <name> ok|bad|nopython — a pre-existing venv in <name>'s home
    local v; v="$(cl "$1")/graph/venv"
    mkdir -p "$v/bin"
    if [[ "$2" != nopython ]]; then
        printf '#!/usr/bin/env bash\necho "venv-python $*" >> "${TOOL_LOG:-/dev/null}"\n[[ -f "$(dirname "$0")/../.pins_ok" ]]\n' > "$v/bin/python"
        chmod 755 "$v/bin/python"
    else
        printf 'not executable\n' > "$v/bin/python"; chmod 644 "$v/bin/python"
    fi
    [[ "$2" == ok ]] && : > "$v/.pins_ok"
    return 0
}
tree_sum() { (cd "$1" 2>/dev/null && find . -type f -o -type l | sort | xargs -r sha256sum) 2>/dev/null; }
count() { grep -c -- "$2" "$1" || true; }

# ── 0. the constants are the registry row's footprint ─────────────────────────
fx() { python3 -c 'import json, sys; d = json.load(open(sys.argv[1]))["graphiti_footprint"]; print(eval(sys.argv[2]))' "$FIX" "$1"; }
const() { grep -E "^$1=" "$REPO/install.sh" | head -1 | sed -E 's/^[A-Z_]+="(.*)"[[:space:]]*(#.*)?$/\1/'; }
[[ "$(const GRAPHITI_VENV_DIR)" == "$(fx 'd["venv_dir"]')" ]] \
    && ok "install.sh GRAPHITI_VENV_DIR equals the fixture's venv_dir" || bad "venv dir constant: '$(const GRAPHITI_VENV_DIR)'"
[[ "$(const GRAPHITI_REQUIREMENTS)" == "$(fx 'd["requirements"]')" ]] \
    && ok "install.sh GRAPHITI_REQUIREMENTS equals the fixture's requirements" || bad "requirements constant: '$(const GRAPHITI_REQUIREMENTS)'"
[[ "$(const GRAPHITI_COMPOSE_FILE)" == "$(fx 'd["compose_file"]')" ]] \
    && ok "install.sh GRAPHITI_COMPOSE_FILE equals the fixture's compose_file" || bad "compose constant: '$(const GRAPHITI_COMPOSE_FILE)'"
for k in requirements compose_file; do
    [[ -f "$REPO/$(fx "d[\"$k\"]")" ]] && ok "the fixture's $k exists in the repo" || bad "the fixture's $k is missing from the repo"
done
[[ "$(fx 'd["feature"]')" == graphiti ]] && ok "the fixture's feature is graphiti" || bad "fixture feature"
# the shipped example still selects sqlite (a fresh install without the flag relies on it)
[[ "$(python3 -c 'import sys, yaml; sys.path.insert(0, sys.argv[1]); import engram_addons as a
print(a.graph_addon(yaml.safe_load(open(sys.argv[2]))))' "$REPO/bin" "$REPO/engram.yaml.example")" == sqlite ]] \
    && ok "engram.yaml.example selects sqlite" || bad "engram.yaml.example does not select sqlite"

# ── 1. sqlite: one build, no graph footprint, the Graphiti MCP entry retired ──
cfg s1 $'backend: claude\naddons:\n  graph: sqlite'
run_i s1 CLAUDE_LIST="engram-graph: /x/python /x/mg_mcp_server.py" CLAUDE_GET="Args: mg_mcp_server.py" -- \
    && ok "sqlite install succeeds" || bad "sqlite install failed: $(tail -5 "$T/s1/out")"
[[ "$(builds s1)" == 1 && "$(cargo_log s1)" != *graphiti* ]] && ok "sqlite: one build, no --features graphiti" || bad "sqlite builds: $(cargo_log s1)"
[[ ! -e "$(cl s1)/graph/requirements.txt" && ! -e "$(cl s1)/graph/memory_graph_recall.py" && ! -e "$(cl s1)/graph/venv" ]] \
    && ok "sqlite: no graphiti footprint is placed" || bad "sqlite placed graphiti files"
[[ "$(count "$T/s1/tools.log" '^uv ')" == 0 && "$(count "$T/s1/tools.log" '^docker')" == 0 ]] \
    && ok "sqlite: uv and docker are never called" || bad "sqlite called uv/docker: $(tools s1)"
grep -q '^claude mcp remove --scope user engram-graph' "$T/s1/tools.log" \
    && ok "sqlite: a registered mg_mcp_server engram-graph entry is removed (main's retire block)" || bad "sqlite did not retire the Graphiti MCP: $(tools s1)"
cfg s1b $'backend: claude\naddons:\n  graph: sqlite'; run_i s1b CLAUDE_LIST="engram-graph: /x/other-server" CLAUDE_GET="Args: other-server" -- >/dev/null 2>&1
grep -q 'mcp remove' "$T/s1b/tools.log" && bad "sqlite removed an engram-graph entry that is not mg_mcp_server" || ok "sqlite: an engram-graph entry that is not mg_mcp_server is kept"

# ── 2. graphiti end to end: rebuild with the feature, footprint, uv, compose, MCP ──
cfg g1 "$(selects_graphiti)"
run_i g1 CLAUDE_LIST="engram-rust: x" -- --hermes --daemon systemd \
    && ok "graphiti install succeeds" || bad "graphiti install failed: $(tail -8 "$T/g1/out")"
[[ "$(builds g1)" == 2 ]] && ok "graphiti: the first build lacks the add-on, so there is a second build" || bad "graphiti build count: $(cargo_log g1)"
[[ "$(sed -n 1p "$T/g1/cargo.log")" != *graphiti* && "$(sed -n 2p "$T/g1/cargo.log")" == *"--no-default-features --features graphiti" ]] \
    && ok "graphiti: build 1 has no graphiti feature, build 2 adds --features graphiti" || bad "graphiti build args: $(cargo_log g1)"
grep -q 'COMPILED=1' "$(cl g1)/rust/engram-app" && ok "graphiti: the installed engram-app is the rebuilt one" || bad "installed engram-app is the first build"
for f in memory_graph_recall.py graph_sync.py mg_mcp_server.py memory_graph_insert.py mg_config.py extract_spec.md requirements.txt docker-compose.yml memory_graph_export.py memory_graph_reconcile.py; do
    cmp -s "$REPO/graph/$f" "$(cl g1)/graph/$f" || bad "graph/$f was not placed byte for byte"
done
[[ -f "$(cl g1)/graph/memory_graph_recall.py" ]] && ok "the graphiti scripts, prompt, pins and compose file are placed" || bad "graph scripts missing"
V="$(cl g1)/graph/venv"; REQ="$(cl g1)/graph/requirements.txt"
[[ "$(grep '^uv ' "$T/g1/tools.log" | sed -n 1p)" == "uv venv --python 3.12 $V" \
   && "$(grep '^uv ' "$T/g1/tools.log" | sed -n 2p)" == "uv pip install --python $V/bin/python -r $REQ" \
   && "$(count "$T/g1/tools.log" '^uv ')" == 2 ]] \
    && ok "absent venv: uv venv, then uv pip install -r requirements.txt, nothing else" || bad "uv calls: $(grep '^uv ' "$T/g1/tools.log")"
grep -qE '^pip |-m pip|--upgrade|--clear|pip sync' "$T/g1/tools.log" && bad "pip/--upgrade/--clear/sync was used" || ok "never pip, --upgrade, --clear or uv pip sync"
[[ -f "$(cl g1)/graph/.env" && "$(stat -c %a "$(cl g1)/graph/.env")" == 600 && "$(cat "$(cl g1)/graph/.env")" =~ ^NEO4J_PASSWORD=[0-9a-f]{20,}$ ]] \
    && ok ".env is created with a password, mode 600" || bad ".env: $(ls -l "$(cl g1)/graph/.env" 2>&1) $(cat "$(cl g1)/graph/.env" 2>&1 | sed 's/=.*/=<hidden>/')"
grep -q "^docker compose up -d (cwd=$(cl g1)/graph)" "$T/g1/tools.log" && ok "compose is brought up in the graph dir" || bad "no compose up: $(grep docker "$T/g1/tools.log")"
ADD="$(grep '^claude mcp add' "$T/g1/tools.log")"
[[ "$ADD" == "claude mcp add --scope user engram-graph -e ENGRAM_BIN=$(cl g1) -e ENGRAM_CONFIG=$(cl g1)/engram.yaml -e ENGRAM_GRAPH=$(cl g1)/graph -- $V/bin/python $(cl g1)/graph/mg_mcp_server.py" ]] \
    && ok "claude mcp add engram-graph: KEY=value pairs, the venv python and mg_mcp_server.py (no slug pinned)" || bad "claude mcp add: $ADD"
grep -q 'mcp remove' "$T/g1/tools.log" && bad "claude mcp remove was called under graphiti" || ok "claude mcp remove is never called under graphiti"
grep -q '^hermes mcp add engram-graph .*--command '"$V"'/bin/python' "$T/g1/tools.log" \
    && ok "hermes: engram-graph is registered (main config only)" || bad "hermes calls: $(grep hermes "$T/g1/tools.log")"
# engram-graph is registered before the Rust engram server: the already-registered check must
# match whole names, or "engram" is taken for the "engram-graph" row and never added.
grep -q '^hermes mcp add engram --env .*--command '"$(cl g1)"'/rust/engram-mcp' "$T/g1/tools.log" \
    && ok "hermes: the Rust engram server is registered too, next to engram-graph" || bad "hermes calls: $(grep hermes "$T/g1/tools.log")"
grep -q 'engram already registered with hermes' "$T/g1/out" && bad "engram was taken for the engram-graph hermes row" || ok "hermes: engram is not mistaken for engram-graph"
DE="$T/g1/home/.config/engram/daemon.env"
grep -qx "ENGRAM_GRAPH=$(cl g1)/graph" "$DE" && grep -qx "ENGRAM_GRAPH_PYTHON=$V/bin/python" "$DE" \
    && ok "daemon.env carries ENGRAM_GRAPH and ENGRAM_GRAPH_PYTHON under graphiti" || bad "daemon.env: $(cat "$DE" 2>&1)"
grep -q 'built into this engram and selected' "$T/g1/out" && ok "a built, selected graphiti add-on is reported, not warned" || bad "no built-in message: $(grep -i graphiti "$T/g1/out")"
grep -qi 'not built into this engram' "$T/g1/out" && bad "a correct graphiti cutover printed the not-built warning" || ok "no not-built warning on a correct graphiti cutover"
# daemon.env under sqlite has neither
run_i s1c -- --daemon systemd >/dev/null 2>&1
grep -q '^ENGRAM_GRAPH' "$T/s1c/home/.config/engram/daemon.env" && bad "daemon.env names the graph add-on under sqlite" || ok "daemon.env has no ENGRAM_GRAPH* under sqlite"

# ── 3. no rebuild when the build already has the add-on ───────────────────────
cfg g2 "$(selects_graphiti)"; fake_venv g2 ok; mkdir -p "$(cl g2)/graph"; echo 'NEO4J_PASSWORD=keep' > "$(cl g2)/graph/.env"
run_i g2 STUB_ALWAYS_COMPILED=1 -- && ok "graphiti with an already-built add-on installs" || bad "g2 failed: $(tail -5 "$T/g2/out")"
[[ "$(builds g2)" == 1 ]] && ok "an add-on already built in: no second build" || bad "g2 builds: $(cargo_log g2)"
# venv present and satisfied: uv is not called at all; .env preserved; existing MCP kept
[[ "$(count "$T/g2/tools.log" '^uv ')" == 0 ]] && ok "venv present and satisfied: uv is never called" || bad "g2 uv calls: $(grep '^uv ' "$T/g2/tools.log")"
[[ "$(cat "$(cl g2)/graph/.env")" == NEO4J_PASSWORD=keep ]] && ok ".env present: preserved byte for byte" || bad ".env was rewritten"
grep -q 'venv-python' "$T/g2/tools.log" && ok "the probe ran through the venv interpreter (metadata only)" || bad "the probe did not run"
cfg g2c "$(selects_graphiti)"; fake_venv g2c ok; mkdir -p "$(cl g2c)/graph"; echo 'NEO4J_PASSWORD=keep' > "$(cl g2c)/graph/.env"
run_i g2c STUB_ALWAYS_COMPILED=1 CLAUDE_LIST="engram-graph: already registered" -- >/dev/null 2>&1
grep -q '^claude mcp add --scope user engram-graph' "$T/g2c/tools.log" \
    && bad "engram-graph was added although it is registered" || ok "an already registered engram-graph is not added again"

# ── 4. venv rule ──────────────────────────────────────────────────────────────
# present, probe fails: uv pip install only; uv venv is never called
cfg v1 "$(selects_graphiti)"; fake_venv v1 bad
run_i v1 STUB_ALWAYS_COMPILED=1 -- && ok "venv present with a failing probe: install succeeds" || bad "v1 failed: $(tail -5 "$T/v1/out")"
[[ "$(grep '^uv ' "$T/v1/tools.log")" == "uv pip install --python $(cl v1)/graph/venv/bin/python -r $(cl v1)/graph/requirements.txt" ]] \
    && ok "failing probe: only uv pip install -r (uv venv is not called)" || bad "v1 uv calls: $(grep '^uv ' "$T/v1/tools.log")"
# still failing after the install: stop with the exact repair command, venv untouched
cfg v2 "$(selects_graphiti)"; fake_venv v2 bad; before="$(tree_sum "$(cl v2)/graph/venv")"
if run_i v2 STUB_ALWAYS_COMPILED=1 STUB_UV_PIP_NOFIX=1 --; then bad "a venv that still fails must stop the install"; else ok "a venv that still fails the probe stops the install"; fi
grep -q 'still does not satisfy' "$T/v2/out" && grep -q "uv pip install --python \"$(cl v2)/graph/venv/bin/python\" -r \"$(cl v2)/graph/requirements.txt\"" "$T/v2/out" \
    && ok "the stop prints the exact repair command" || bad "v2 message: $(grep -i error -A2 "$T/v2/out")"
[[ "$before" == "$(tree_sum "$(cl v2)/graph/venv")" ]] && ok "the failing venv is left exactly as it was" || bad "the venv changed"
grep -q '^uv venv' "$T/v2/tools.log" && bad "uv venv was called on an existing venv" || ok "uv venv is never called on an existing venv"
# best-effort turns the same stop into a warning and finishes the install
cfg v3 "$(selects_graphiti)"; fake_venv v3 bad
run_i v3 STUB_ALWAYS_COMPILED=1 STUB_UV_PIP_NOFIX=1 ENGRAM_RUST_BUILD=best-effort -- && ok "best-effort: a venv that still fails only warns" || bad "v3 failed: $(tail -5 "$T/v3/out")"
grep -q 'warning.*still does not satisfy' "$T/v3/out" && ok "best-effort: the stop is a warning" || bad "v3 warning: $(grep -i still "$T/v3/out")"
grep -q '^claude mcp add .*engram-graph' "$T/v3/tools.log" && bad "best-effort registered the MCP server over a broken venv" || ok "best-effort: no MCP registration over a broken venv"
# uv install failing (no network) is a stop too
cfg v4 "$(selects_graphiti)"; fake_venv v4 bad
run_i v4 STUB_ALWAYS_COMPILED=1 STUB_UV_PIP_FAIL=1 -- && bad "a failing uv pip install must stop" || ok "a failing uv pip install stops the install"

# ── 5. hard stops: exit 1, nothing placed; each relaxed under best-effort ──────
# stop_case <name> <label> <expected message> [ENV...] — require stops, best-effort warns
stop_case() {
    local name="$1" label="$2" msg="$3"; shift 3
    local r="$name-req" b="$name-be" before after
    SETUP "$r"; before="$(tree_sum "$T/$r/${CSUF:-home/.claude}")"
    if run_i "$r" "$@" --; then bad "$label: require must stop"; else ok "$label: require stops (exit 1)"; fi
    grep -q -- "$msg" "$T/$r/out" && ok "$label: the message says so" || bad "$label: message '$msg' not in: $(tail -4 "$T/$r/out")"
    after="$(tree_sum "$T/$r/${CSUF:-home/.claude}")"
    [[ "$before" == "$after" ]] && ok "$label: nothing was placed or changed" || bad "$label: the disk changed: $(diff <(echo "$before") <(echo "$after") | head -4)"
    SETUP "$b"
    if run_i "$b" ENGRAM_RUST_BUILD=best-effort "$@" --; then ok "$label: best-effort continues"; else bad "$label: best-effort stopped: $(tail -4 "$T/$b/out")"; fi
    grep -q 'warning.*'"$msg" "$T/$b/out" && ok "$label: best-effort warns instead" || bad "$label: best-effort did not warn: $(grep -i warn "$T/$b/out" | head -3)"
}
# not compiled even after the rebuild
SETUP() { cfg "$1" "$(selects_graphiti)"; fake_venv "$1" ok; mkdir -p "$(cl "$1")/graph"; echo 'NEO4J_PASSWORD=k' > "$(cl "$1")/graph/.env"; }
stop_case h1 "still not compiled after the rebuild" "still not built into engram-app" STUB_NEVER_COMPILE=1
[[ -x "$(cl h1-be)/rust/engram-app" ]] && bad "best-effort installed a binary without the add-on" || ok "best-effort: binaries without the add-on are not installed"
# unknown addons keys (any selection)
SETUP() { cfg "$1" $'backend: claude\naddons:\n  graph: sqlite'; }
stop_case h2 "unknown keys under addons:" "keys under addons: that this engram does not know" STUB_UNKNOWN_KEYS="wiki"
# the engram home is not $HOME/.claude
cfg_other() { mkdir -p "$T/$1/other/.claude"; printf '%s\n' "$(selects_graphiti)" > "$T/$1/other/.claude/engram.yaml"; }
SETUP() { cfg_other "$1"; }
CSUF=other/.claude stop_case h3 "engram home is not \$HOME/.claude" "needs the engram home to be" ENGRAM_CLAUDE_HOME=@D@/other/.claude
SETUP() { cfg "$1" "$(selects_graphiti)"; fake_venv "$1" nopython; }
stop_case h4 "a venv without an executable python" "is not executable; the installer never recreates a venv"
[[ -e "$(cl h4-be)/graph/venv/bin/python" && "$(cat "$(cl h4-be)/graph/venv/bin/python")" == "not executable" ]] \
    && ok "the broken venv is not recreated" || bad "the broken venv was touched"
SETUP() { cfg "$1" "$(selects_graphiti)"; }
PATHSKIP="uv" PATHSET=nouv stop_case h5 "venv absent and no uv" "needs uv to build or repair"
SETUP() { cfg "$1" "$(selects_graphiti)"; fake_venv "$1" bad; }
PATHSKIP="uv" PATHSET=nouv stop_case h6 "venv failing its probe and no uv" "needs uv to build or repair"
SETUP() { cfg "$1" "$(selects_graphiti)"; fake_venv "$1" ok; mkdir -p "$(cl "$1")/graph/neo4j/data"; }
stop_case h7 ".env absent and neo4j/data present" "put the existing Neo4j password in"
[[ ! -e "$(cl h7-be)/graph/.env" ]] && ok "a new .env is never generated over existing Neo4j data" || bad ".env was generated over existing data"
grep -q '^docker compose up' "$T/h7-be/tools.log" && bad "best-effort started Neo4j with no .env" || ok "best-effort: Neo4j is not started without the .env"
# D9 relaxed under best-effort still never runs uv or registers the MCP
grep -q '^uv \|^claude mcp add .*engram-graph' "$T/h3-be/tools.log" && bad "best-effort ran uv/claude although the engram home is wrong" || ok "best-effort: a wrong engram home skips the venv, Neo4j and MCP steps"

# ── 6. .env: created only when both .env and neo4j/data are absent ─────────────
cfg e1 "$(selects_graphiti)"; fake_venv e1 ok; mkdir -p "$(cl e1)/graph/neo4j/data"; echo 'NEO4J_PASSWORD=old' > "$(cl e1)/graph/.env"
run_i e1 STUB_ALWAYS_COMPILED=1 -- >/dev/null 2>&1
[[ "$(cat "$(cl e1)/graph/.env")" == NEO4J_PASSWORD=old && -d "$(cl e1)/graph/neo4j/data" ]] \
    && ok ".env + neo4j/data present: both left alone" || bad "e1 changed .env or data"

# ── 7. neo4j / native are built with their feature; an unknown name warns and continues ──
for case_ in "n1|addons: {graph: neo4j}" "n2|graph: {backend: native}"; do
    IFS='|' read -r nn y <<<"$case_"
    cfg "$nn" $'backend: claude\n'"$y"
    if run_i "$nn" CLAUDE_LIST="engram-graph: /x/mg_mcp_server.py" CLAUDE_GET="Args: mg_mcp_server.py" --; then ok "$nn ($y): the install succeeds"; else bad "$nn failed: $(tail -5 "$T/$nn/out")"; fi
    [[ "$(builds "$nn")" == 2 ]] && grep -q -- '--features neo4j' "$T/$nn/cargo.log" && ok "$nn: built again with --features neo4j" || bad "$nn builds: $(cargo_log "$nn")"
    grep -q "graph add-on neo4j: built into this engram and selected" "$T/$nn/out" && ok "$nn: says the add-on is built and selected" || bad "$nn: $(grep -i 'graph add-on\|warn' "$T/$nn/out" | head -3)"
    grep -q "removed in 1.5.0\|not built into this engram" "$T/$nn/out" && bad "$nn: still warns it is not built" || ok "$nn: no not-built warning"
    [[ -x "$(cl "$nn")/rust/engram-graph-to-sqlite" ]] && ok "$nn: engram-graph-to-sqlite is still installed" || bad "$nn: engram-graph-to-sqlite missing"
    [[ ! -e "$(cl "$nn")/graph/venv" && "$(count "$T/$nn/tools.log" '^uv ')" == 0 ]] && ok "$nn: no graph venv" || bad "$nn built a venv"
done
for case_ in "n3|addons: {graph: kuzu}|unknown graph add-on"; do
    IFS='|' read -r nn y w <<<"$case_"
    cfg "$nn" $'backend: claude\n'"$y"
    if run_i "$nn" CLAUDE_LIST="engram-graph: /x/mg_mcp_server.py" CLAUDE_GET="Args: mg_mcp_server.py" --; then ok "$nn ($y): the install continues"; else bad "$nn failed: $(tail -5 "$T/$nn/out")"; fi
    grep -q "warning.*$w" "$T/$nn/out" && ok "$nn: warns '$w'" || bad "$nn warning: $(grep -i warn "$T/$nn/out" | head -3)"
    [[ -x "$(cl "$nn")/rust/engram-graph-to-sqlite" ]] && ok "$nn: engram-graph-to-sqlite is still installed" || bad "$nn: engram-graph-to-sqlite missing"
    [[ "$(builds "$nn")" == 1 ]] && ok "$nn: no second build" || bad "$nn builds: $(cargo_log "$nn")"
    [[ ! -e "$(cl "$nn")/graph/venv" && "$(count "$T/$nn/tools.log" '^uv ')" == 0 ]] && ok "$nn: no graph venv" || bad "$nn built a venv"
done
grep -q '^claude mcp remove' "$T/n1/tools.log" && grep -q '^claude mcp remove' "$T/n2/tools.log" \
    && ok "neo4j / native: the Graphiti MCP entry is retired (it serves only graphiti)" || bad "neo4j/native did not retire the MCP entry"
# an unknown selection is not a known add-on: touch nothing
grep -q '^claude mcp \(remove\|add .*engram-graph\)' "$T/n3/tools.log" && bad "an unknown graph add-on name changed the MCP config: $(grep 'claude mcp' "$T/n3/tools.log")" \
    || ok "an unknown graph add-on name: the engram-graph MCP entry is not touched"
# a config that does not load: the selection is unknown, so nothing graph-related is touched
cfg n4 $'backend: claude\naddons: sqlite'
run_i n4 CLAUDE_LIST="engram-graph: /x/mg_mcp_server.py" CLAUDE_GET="Args: mg_mcp_server.py" -- >/dev/null 2>&1
grep -q '^claude mcp remove' "$T/n4/tools.log" && bad "an unloadable config retired the MCP entry" || ok "an unloadable config: the MCP entry is not touched"

# ── 8. order: scripts before binaries ─────────────────────────────────────────
# an `install` that fails on the first Rust binary (a read-only dest, a full disk ...)
# NEVER write through a symlink of the PATH dir (that would overwrite the real tool): the
# wrapper is created as a fresh file after the link is removed, and delegates to the real path.
REAL_INSTALL="$(readlink -f "$(command -v install)")"
mkdir -p "$T/bin-failinstall"
for f in "$T"/bin-all/*; do [[ "$(basename "$f")" == install ]] || ln -sf "$(readlink -f "$f")" "$T/bin-failinstall/$(basename "$f")"; done
rm -f "$T/bin-failinstall/install"
cat > "$T/bin-failinstall/install" <<STUB
#!/usr/bin/env bash
for a in "\$@"; do [[ "\$a" == */rust/* || "\$a" == */rust ]] && { echo "install: cannot write \$a" >&2; exit 1; }; done
exec $REAL_INSTALL "\$@"
STUB
chmod 755 "$T/bin-failinstall/install"
cfg o1 "$(selects_graphiti)"; fake_venv o1 ok; mkdir -p "$(cl o1)/graph"; echo 'NEO4J_PASSWORD=k' > "$(cl o1)/graph/.env"
printf 'OLD-SCRIPT\n' > "$(cl o1)/graph/memory_graph_recall.py"; mkdir -p "$(cl o1)/rust"; printf 'OLD-APP\n' > "$(cl o1)/rust/engram-app"
PATHSET=failinstall run_i o1 STUB_ALWAYS_COMPILED=1 -- && bad "the install should abort at the first Rust binary" || ok "the install aborts when the first Rust binary cannot be copied"
cmp -s "$REPO/graph/memory_graph_recall.py" "$(cl o1)/graph/memory_graph_recall.py" \
    && ok "the new memory_graph_recall.py is already in place (new scripts, old binaries)" || bad "the recall script was not placed before the binaries"
[[ "$(cat "$(cl o1)/rust/engram-app")" == OLD-APP ]] && ok "the installed binary is still the old one" || bad "engram-app changed"

# ── 9. CLAUDE_CONFIG_DIR visibility (D14) ──────────────────────────────────────
cfg c1 "$(selects_graphiti)"; fake_venv c1 ok; mkdir -p "$(cl c1)/graph"; echo 'NEO4J_PASSWORD=k' > "$(cl c1)/graph/.env"
run_i c1 STUB_ALWAYS_COMPILED=1 CLAUDE_CONFIG_DIR="$T/c1/ccg" -- >/dev/null 2>&1
grep -q "MCP servers are registered in $T/c1/ccg (CLAUDE_CONFIG_DIR is set)" "$T/c1/out" && ok "CLAUDE_CONFIG_DIR set: says where MCP servers are registered" || bad "no config-dir note: $(grep -i 'mcp servers' "$T/c1/out")"
grep -q "an engram-graph entry in $T/c1/home/.claude.json is not seen by this run" "$T/c1/out" && ok "CLAUDE_CONFIG_DIR set: warns that \$HOME/.claude.json is not seen" || bad "no .claude.json warning: $(grep -i warn "$T/c1/out" | head -3)"
[[ "$(grep -c 'MCP servers are registered in' "$T/c1/out")" == 1 ]] && ok "the config-dir note is printed once" || bad "the note is repeated"
grep -q 'MCP servers are registered in\|not seen by this run' "$T/g1/out" && bad "the notes are printed with CLAUDE_CONFIG_DIR unset" || ok "no config-dir notes when CLAUDE_CONFIG_DIR is unset"
# The .claude.json warning is for a run that actually adds or removes the entry (design 4.7),
# not for every run that has CLAUDE_CONFIG_DIR set.
cfg c1b "$(selects_graphiti)"; fake_venv c1b ok; mkdir -p "$(cl c1b)/graph"; echo 'NEO4J_PASSWORD=k' > "$(cl c1b)/graph/.env"
run_i c1b STUB_ALWAYS_COMPILED=1 CLAUDE_CONFIG_DIR="$T/c1b/ccg" CLAUDE_LIST="engram-graph: already registered" -- >/dev/null 2>&1
grep -q 'engram-graph MCP already registered' "$T/c1b/out" && ! grep -q '^claude mcp add .*engram-graph' "$T/c1b/tools.log" \
    && ok "entry already registered: nothing is added" || bad "c1b added or missed the entry: $(grep -i 'engram-graph' "$T/c1b/out")"
grep -q 'not seen by this run' "$T/c1b/out" && bad "registered entry, no change: the .claude.json warning is printed" || ok "no .claude.json warning when the run adds nothing"
grep -q 'MCP servers are registered in' "$T/c1b/out" && ok "...but the config-dir note still says where servers are registered" || bad "c1b: no config-dir note"
grep -q '^claude mcp add .*engram-graph' "$T/c1/tools.log" && ok "the adding run did register the entry" || bad "c1 did not add the entry"
cfg c2 $'backend: claude\naddons:\n  graph: sqlite'
run_i c2 CLAUDE_CONFIG_DIR="$T/c2/ccg" CLAUDE_LIST="engram-graph: /x/mg_mcp_server.py" CLAUDE_GET="Args: mg_mcp_server.py" -- >/dev/null 2>&1
grep -q '^claude mcp remove .*engram-graph' "$T/c2/tools.log" && ok "the retire path removes the Graphiti entry" || bad "c2 did not remove: $(grep claude "$T/c2/tools.log")"
grep -q "an engram-graph entry in $T/c2/home/.claude.json is not seen by this run" "$T/c2/out" && ok "the retire path warns when it removes" || bad "retire path: no warning"
cfg c3 $'backend: claude\naddons:\n  graph: sqlite'
run_i c3 CLAUDE_CONFIG_DIR="$T/c3/ccg" -- >/dev/null 2>&1
grep -q '^claude mcp remove' "$T/c3/tools.log" && bad "c3 removed an entry that is not there" || ok "retire with no entry: nothing is removed"
grep -q 'not seen by this run' "$T/c3/out" && bad "retire with nothing to remove: the warning is printed" || ok "retire with nothing to remove: no .claude.json warning"
cfg c4 $'backend: claude\naddons:\n  graph: sqlite'
run_i c4 CLAUDE_CONFIG_DIR="$T/c4/ccg" CLAUDE_LIST="engram-graph: /x/other-server" CLAUDE_GET="Args: other-server" -- >/dev/null 2>&1
grep -q 'not seen by this run' "$T/c4/out" && bad "retire leaving a foreign engram-graph alone: the warning is printed" || ok "retire leaving a foreign entry alone: no .claude.json warning"

# ── 10. --graph-addon ─────────────────────────────────────────────────────────
sel() { python3 -c 'import sys, yaml; sys.path.insert(0, sys.argv[1]); import engram_addons as a
c = yaml.safe_load(open(sys.argv[2])); print(a.graph_addon(c), a.graph_source(c))' "$REPO/bin" "$1/engram.yaml"; }
run_i f1 -- --graph-addon graphiti && ok "fresh install --graph-addon graphiti succeeds" || bad "f1 failed: $(tail -6 "$T/f1/out")"
[[ "$(sel "$(cl f1)")" == "graphiti addons" ]] && ok "fresh: addons.graph: graphiti is written into the new engram.yaml" || bad "f1 selection: $(sel "$(cl f1)")"
[[ "$(builds f1)" == 2 && -d "$(cl f1)/graph/venv" && -f "$(cl f1)/graph/.env" ]] && ok "fresh graphiti: second build, venv and .env" || bad "f1 builds/venv: $(cargo_log f1)"
run_i f2 ENGRAM_GRAPH_ADDON=graphiti -- && [[ "$(sel "$(cl f2)")" == "graphiti addons" ]] && ok "ENGRAM_GRAPH_ADDON=graphiti is the same as the flag" || bad "f2: $(sel "$(cl f2)" 2>&1)"
run_i f3 ENGRAM_GRAPH_ADDON=graphiti -- --graph-addon sqlite && [[ "$(sel "$(cl f3)")" == "sqlite addons" ]] \
    && ok "the flag beats the environment" || bad "f3: $(sel "$(cl f3)" 2>&1)"
run_i f4 -- && [[ "$(sel "$(cl f4)")" == "sqlite addons" ]] && [[ "$(count "$T/f4/tools.log" '^uv ')" == 0 && "$(builds f4)" == 1 ]] \
    && ok "fresh without the flag: the example's sqlite, one build, no uv" || bad "f4: $(sel "$(cl f4)" 2>&1)"
# an existing config is never edited: a different selection exits 2 and changes nothing
cfg x1 $'backend: claude\naddons:\n  graph: sqlite'; mkdir -p "$(cl x1)/rust"; echo OLD > "$(cl x1)/rust/engram-app"; before="$(tree_sum "$(cl x1)")"
run_i x1 -- --graph-addon graphiti; rc=$?
[[ $rc == 2 ]] && ok "an existing sqlite config + --graph-addon graphiti exits 2" || bad "x1 rc=$rc: $(tail -4 "$T/x1/out")"
[[ "$before" == "$(tree_sum "$(cl x1)")" ]] && ok "...and changes nothing" || bad "x1 changed the disk"
grep -q 'never edits an existing engram.yaml' "$T/x1/out" && ok "the message says the installer never edits engram.yaml" || bad "x1 message: $(tail -4 "$T/x1/out")"
cfg x2 "$(selects_graphiti)"; fake_venv x2 ok; mkdir -p "$(cl x2)/graph"; echo 'NEO4J_PASSWORD=k' > "$(cl x2)/graph/.env"
run_i x2 STUB_ALWAYS_COMPILED=1 -- --graph-addon graphiti && ok "an existing graphiti config + --graph-addon graphiti: the flag only confirms" || bad "x2 failed: $(tail -4 "$T/x2/out")"
cmp -s <(selects_graphiti) "$(cl x2)/engram.yaml" && ok "...and the config is untouched" || bad "x2 edited the config"
cfg x3 $'backend: claude\naddons: sqlite'
run_i x3 -- --graph-addon sqlite; [[ $? == 2 ]] && ok "a config that does not load cannot be confirmed: exit 2" || bad "x3 did not exit 2"
# a fresh install of the neo4j add-on: built once more with its feature, and nothing of the
# graphiti footprint (no uv, no venv, no compose, no engram-graph MCP server)
run_i x4 -- --graph-addon neo4j && ok "fresh install --graph-addon neo4j succeeds" || bad "x4 failed: $(tail -6 "$T/x4/out")"
[[ "$(sel "$(cl x4)")" == "neo4j addons" ]] && ok "fresh: addons.graph: neo4j is written into the new engram.yaml" || bad "x4 selection: $(sel "$(cl x4)")"
[[ "$(builds x4)" == 2 ]] && grep -q -- '--features neo4j' "$T/x4/cargo.log" && ok "fresh neo4j: a second build with --features neo4j" || bad "x4 builds: $(cargo_log x4)"
[[ "$(count "$T/x4/tools.log" '^uv ')" == 0 && ! -e "$(cl x4)/graph/venv" ]] && ok "fresh neo4j: no uv, no venv" || bad "x4 graphiti footprint: $(cat "$T/x4/tools.log")"
grep -q '^claude mcp add.*engram-graph' "$T/x4/tools.log" && bad "x4 registered the Graphiti MCP server" || ok "fresh neo4j: no engram-graph MCP server"
run_i x5 -- --graph-addon kuzu; [[ $? == 2 ]] && ok "an unknown --graph-addon name exits 2" || bad "x5 did not exit 2"
run_i x6 ENGRAM_GRAPH_ADDON=Graphiti -- ; [[ $? == 2 ]] && ok "names are exact (Graphiti is refused)" || bad "x6 did not exit 2"
# a failing second build: require stops with nothing placed; best-effort keeps the old binaries
cfg b1 "$(selects_graphiti)"; mkdir -p "$(cl b1)/rust"; echo OLD-APP > "$(cl b1)/rust/engram-app"; before="$(tree_sum "$(cl b1)")"
run_i b1 STUB_CARGO_FAIL_GRAPHITI=1 -- && bad "a failing graphiti build must stop (require)" || ok "require: a failing second build stops the install"
[[ "$before" == "$(tree_sum "$(cl b1)")" ]] && ok "...and leaves the disk untouched" || bad "b1 changed the disk"
cfg b2 "$(selects_graphiti)"; mkdir -p "$(cl b2)/rust"; echo OLD-APP > "$(cl b2)/rust/engram-app"; fake_venv b2 ok; mkdir -p "$(cl b2)/graph"; echo 'NEO4J_PASSWORD=k' > "$(cl b2)/graph/.env"
run_i b2 STUB_CARGO_FAIL_GRAPHITI=1 ENGRAM_RUST_BUILD=best-effort -- && ok "best-effort: a failing second build continues" || bad "b2 failed: $(tail -4 "$T/b2/out")"
[[ "$(cat "$(cl b2)/rust/engram-app")" == OLD-APP ]] && ok "best-effort: the installed binaries stay" || bad "b2 replaced the binary"
grep -q 'graph leg will refuse until a build with the graphiti feature succeeds' "$T/b2/out" && ok "best-effort: the warning says the graph leg refuses until a graphiti build succeeds" || bad "b2 warning: $(grep -i warn "$T/b2/out" | head -3)"
[[ -f "$(cl b2)/graph/memory_graph_recall.py" ]] && ok "best-effort: the scripts are still placed" || bad "b2 did not place the scripts"

# ── 11. ENGRAM_RUST_BUILD=skip: no authority, the footprint is still installed ──
cfg k1 "$(selects_graphiti)"
run_i k1 ENGRAM_RUST_BUILD=skip -- && ok "skip + graphiti installs" || bad "k1 failed: $(tail -5 "$T/k1/out")"
[[ ! -s "$T/k1/cargo.log" ]] && ok "skip: cargo is never called" || bad "skip called cargo"
[[ -f "$(cl k1)/graph/memory_graph_recall.py" && -d "$(cl k1)/graph/venv" ]] && ok "skip: the Python footprint is installed" || bad "skip did not install the footprint"
grep -q 'did not verify that the Rust binaries include it' "$T/k1/out" && ok "skip: warns that the binaries were not verified" || bad "skip did not warn: $(grep -i warn "$T/k1/out" | head -3)"
run_i k2 ENGRAM_RUST_BUILD=skip -- --graph-addon graphiti && ok "skip + fresh --graph-addon graphiti installs" || bad "k2 failed: $(tail -5 "$T/k2/out")"
grep -q 'did not verify that the Rust binaries include it' "$T/k2/out" && ok "skip + fresh flag: warns as well" || bad "k2 did not warn"

# ── 12. compose is compared byte for byte; a re-run changes nothing it need not ──
# rerun <name> [ENV=..] — install again over the SAME sandbox home (state kept)
rerun() {
    local name="$1"; shift
    env -i HOME="$T/$name/home" ENGRAM_CLAUDE_HOME="$(cl "$name")" HERMES_HOME="$T/$name/home/.hermes" \
        ENGRAM_SYSTEMD_SYSTEM_DIR="$T/$name/systemd" CARGO_LOG="$T/$name/cargo.log" CARGO_TARGET_DIR="$T/$name/target" \
        TOOL_LOG="$T/$name/tools.log" STUB_REPO="$REPO" STUB_APP_TPL="$T/engram-app.tpl" TMPDIR="$T" \
        PATH="$(bin_for all)" "$@" "$REPO/install.sh" --no-vector --no-codex --no-hermes --no-opencode \
        --daemon none --backend claude --storage local --yes >"$T/$name/out.rerun" 2>&1
}
C="$(cl g1)/graph/docker-compose.yml"
touch -d '2001-01-01 00:00:00' "$C"; m1="$(stat -c %Y "$C")"; uv_before="$(count "$T/g1/tools.log" '^uv ')"
rerun g1 STUB_ALWAYS_COMPILED=1 && ok "a re-run over an installed graphiti add-on succeeds" || bad "re-run failed: $(tail -4 "$T/g1/out.rerun")"
[[ "$(stat -c %Y "$C")" == "$m1" ]] && ok "an unchanged compose file is not replaced (cmp)" || bad "an identical compose file was rewritten"
[[ "$(count "$T/g1/tools.log" '^uv ')" == "$uv_before" ]] && ok "re-running over a satisfied venv calls uv no more" || bad "re-run uv calls: $(grep '^uv ' "$T/g1/tools.log")"
printf 'services: {}\n' > "$C"
rerun g1 STUB_ALWAYS_COMPILED=1
cmp -s "$REPO/graph/docker-compose.yml" "$C" && ok "a compose file that differs is replaced" || bad "a differing compose file was kept"

# ── 13. Docker and a remote Neo4j are warnings, never stops ─────────────────────
cfg d1 "$(selects_graphiti)"; fake_venv d1 ok; mkdir -p "$(cl d1)/graph"; echo 'NEO4J_PASSWORD=k' > "$(cl d1)/graph/.env"
PATHSKIP="docker" PATHSET=nodocker run_i d1 STUB_ALWAYS_COMPILED=1 -- && ok "docker missing: the install continues" || bad "d1 failed: $(tail -4 "$T/d1/out")"
grep -q 'warning.*docker not found' "$T/d1/out" && ok "docker missing: a warning" || bad "d1 warning: $(grep -i warn "$T/d1/out" | head -3)"
cfg d2 $'backend: claude\naddons:\n  graph: graphiti\ngraph:\n  neo4j_uri: "bolt://db.example:7687"\n  neo4j_http_url: ""'
fake_venv d2 ok; mkdir -p "$(cl d2)/graph"; echo 'NEO4J_PASSWORD=k' > "$(cl d2)/graph/.env"
run_i d2 STUB_ALWAYS_COMPILED=1 -- >/dev/null 2>&1
grep -q 'warning.*db.example.*graph.neo4j_http_url is empty' "$T/d2/out" && ok "a non-loopback neo4j_uri with no neo4j_http_url warns" || bad "d2: $(grep -i warn "$T/d2/out" | head -3)"
cfg d3 "$(selects_graphiti)"; fake_venv d3 ok; mkdir -p "$(cl d3)/graph"; echo 'NEO4J_PASSWORD=k' > "$(cl d3)/graph/.env"
run_i d3 STUB_ALWAYS_COMPILED=1 -- --no-start-services >/dev/null 2>&1
grep -q '^docker compose' "$T/d3/tools.log" && bad "--no-start-services still ran docker compose" || ok "--no-start-services: Neo4j is not started"

# ── 14. the safety net of this test itself ─────────────────────────────────────
[[ "$(readlink -f "$T/bin-all/claude")" == "$STUBS/claude" && "$(readlink -f "$T/bin-all/uv")" == "$STUBS/uv" \
   && "$(readlink -f "$T/bin-all/docker")" == "$STUBS/docker" ]] \
    && ok "the hermetic PATH holds the claude, uv and docker stubs, never the real tools" || bad "a real tool is on the test PATH"
[[ -z "$(ls "$T/bin-all" | grep -xE 'codex|opencode')" ]] && ok "no codex/opencode on the test PATH" || bad "codex/opencode on the test PATH"

echo "── test_install_graph_addon: $([[ $fails -eq 0 ]] && echo PASS || echo "FAIL ($fails)") ──"
exit $((fails > 0))
