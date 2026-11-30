#!/usr/bin/env bash
# test_install_rust_build.sh — install.sh builds the Rust binaries BEFORE it places any
# file, a failed build stops the install, and engram-embed is built only on request.
#
# Regressions covered:
#   1. `cargo build --bins` failed on boxes whose glibc cannot link onnxruntime (the
#      engram-embed bin), and the installer only warned: every Rust binary stayed old
#      while the Python side was replaced. A failed build is now an error, raised before
#      anything on disk changes.
#   2. engram-embed is built (feature embed-onnx) only for --embed-onnx /
#      ENGRAM_EMBED_ONNX=yes or when a copy is already installed; --no-embed-onnx wins.
#   3. a stale target/release/engram-embed is never installed, an installed copy is
#      never deleted.
#   4. the legacy graph-backend warning splits by value: a native graph is copied with
#      engram-graph-to-sqlite, a Graphiti graph is NEVER pointed at it (the tool copies
#      only native graphs and would leave an empty SQLite copy of a Graphiti one).
#
#   5. the graph selection is read from the freshly built `engram-app addons list --json`
#      (else bin/engram_addons.py), never by a shell parser; engram.yaml.example's addons:
#      block is never advised blindly to a config that lacks one.
#   6. a graphiti selection has three states (design §4.4): built into the binary (no
#      warning), not built (the not-built text with the rebuild tail), and unknown (the
#      engram_addons.py fallback, which cannot see the Rust features).
#
# claude, uv, docker and systemctl are stubs on PATH for every installer run and
# CLAUDE_CONFIG_DIR is dropped, so a graphiti selection can never reach the operator's real
# tools or MCP config.
#
# cargo is a stub on PATH and CARGO_TARGET_DIR is a temp dir, so nothing real is built and
# no target/ of this checkout is written (a built target/release/engram-app is only RUN,
# read-only, as one more reader of the selection table). HOME and ENGRAM_CLAUDE_HOME are sandboxed.
set -uo pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
fails=0
ok()   { printf '  ✅ %s\n' "$1"; }
bad()  { printf '  ❌ %s\n' "$1"; fails=$((fails + 1)); }

T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
BIN="$T/bin"; mkdir -p "$BIN"

# ── the cargo stub ────────────────────────────────────────────────────────────
# Appends its arguments to $CARGO_LOG. Exits $STUB_CARGO_RC (default 0). On success it
# "builds" the ten always-built binaries into $CARGO_TARGET_DIR/release, plus
# engram-embed only when --features embed-onnx was passed (as the real manifest does).
cat > "$BIN/cargo" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${CARGO_LOG:?}"
if [[ "${STUB_CARGO_RC:-0}" != 0 ]]; then
  echo "error[E0000]: stub build failure" >&2
  echo "error: could not compile engram-app" >&2
  exit "$STUB_CARGO_RC"
fi
out="${CARGO_TARGET_DIR:?}/release"; mkdir -p "$out"
for b in engram-app engram-graph-copy engram-graph-query engram-graph-to-sqlite engram-index engram-lifecycle engram-mcp \
         engram-native-graph-sync engram-recall engram-recall-hook engram-wiki-index; do
  printf 'BUILT\n' > "$out/$b"; chmod 755 "$out/$b"
done
case "$*" in *embed-onnx*) printf 'BUILT\n' > "$out/engram-embed"; chmod 755 "$out/engram-embed";; esac
exit 0
STUB
chmod 755 "$BIN/cargo"

# the tools a graphiti selection would reach: all stubs (see the header)
for tool in claude docker systemctl; do
  printf '#!/usr/bin/env bash\necho "%s $*" >> "${TOOL_LOG:-/dev/null}"\nexit 0\n' "$tool" > "$BIN/$tool"; chmod 755 "$BIN/$tool"
done
cat > "$BIN/uv" <<'STUB'
#!/usr/bin/env bash
echo "uv $*" >> "${TOOL_LOG:-/dev/null}"
if [[ "$1" == venv ]]; then
  d="${@: -1}"; mkdir -p "$d/bin"
  printf '#!/usr/bin/env bash\nexit 0\n' > "$d/bin/python"; chmod 755 "$d/bin/python"
fi
exit 0
STUB
chmod 755 "$BIN/uv"

# ── 1. helpers, extracted from install.sh ─────────────────────────────────────
say()  { :; }
warn() { printf 'warning: %s\n' "$*"; }
for fn in embed_wants_onnx rust_features build_rust read_graph_selection read_graph_row graph_selection_key \
          warn_legacy_graph_backend note_addons_block_absent warn_atlas_units; do
    eval "$(awk "/^$fn\\(\\)\\{/,/^\\}/" "$REPO/install.sh")"
    declare -F "$fn" >/dev/null || { bad "$fn not found in install.sh"; exit 1; }
done

H="$T/h"; mkdir -p "$H"
export CLAUDE="$H/.claude"; export REPO
export CARGO_LOG="$T/cargo.log" CARGO_TARGET_DIR="$T/helper-target"

# embed_wants_onnx / rust_features: the decision table
check_features() {   # check_features <label> <want> <installed 0|1> <expected features>
    local label="$1" want="$2" installed="$3" expect="$4" got
    rm -rf "$CLAUDE"; mkdir -p "$CLAUDE/rust"
    [[ "$installed" == 1 ]] && printf 'OLD\n' > "$CLAUDE/rust/engram-embed"
    WANT_EMBED_ONNX="$want"; got="$(rust_features)"
    [[ "$got" == "$expect" ]] && ok "$label -> features '${got}'" \
        || bad "$label: expected features '$expect', got '$got'"
}
check_features "no flag, nothing installed"           auto 0 ""
check_features "--embed-onnx / ENGRAM_EMBED_ONNX=yes" yes  0 "embed-onnx"
check_features "an installed engram-embed is kept"    auto 1 "embed-onnx"
check_features "--no-embed-onnx beats an installed copy" no 1 ""
check_features "--no-embed-onnx, nothing installed"   no   0 ""
check_features "yes with an installed copy"           yes  1 "embed-onnx"

# the graph add-on's feature (set by graph_preflight from the built binary) joins the list
for combo in "no|graphiti|graphiti" "yes|graphiti|embed-onnx,graphiti" "no||"; do
    IFS='|' read -r want gf expect <<<"$combo"
    rm -rf "$CLAUDE"; mkdir -p "$CLAUDE/rust"; WANT_EMBED_ONNX="$want"; GRAPH_FEATURE="$gf"
    got="$(rust_features)"
    [[ "$got" == "$expect" ]] && ok "embed=$want graph feature='$gf' -> features '$got'" || bad "embed=$want graph feature='$gf': expected '$expect', got '$got'"
done
GRAPH_FEATURE=""

# build_rust: the exact cargo invocation
WANT_EMBED_ONNX=auto; rm -rf "$CLAUDE"; : > "$CARGO_LOG"
PATH="$BIN:$PATH" build_rust >"$T/o" 2>&1 \
    && ok "build_rust succeeds on a succeeding cargo" || bad "build_rust failed: $(cat "$T/o")"
[[ "$(cat "$CARGO_LOG")" == "build --release -q -p engram-app --bins --no-default-features" ]] \
    && ok "default build: --no-default-features and no --features" \
    || bad "default build args: $(cat "$CARGO_LOG")"
WANT_EMBED_ONNX=yes; : > "$CARGO_LOG"
PATH="$BIN:$PATH" build_rust >"$T/o" 2>&1
[[ "$(cat "$CARGO_LOG")" == "build --release -q -p engram-app --bins --no-default-features --features embed-onnx" ]] \
    && ok "requested build adds --features embed-onnx" || bad "requested build args: $(cat "$CARGO_LOG")"
WANT_EMBED_ONNX=auto; : > "$CARGO_LOG"
if STUB_CARGO_RC=101 PATH="$BIN:$PATH" build_rust >"$T/o" 2>"$T/e"; then
    bad "build_rust must return non-zero when cargo fails"
else
    ok "build_rust returns non-zero when cargo fails"
fi
grep -q 'could not compile engram-app' "$T/e" \
    && ok "build_rust prints the tail of the cargo output on failure" \
    || bad "build_rust hid the cargo error: $(cat "$T/e")"

# ── 2. the whole installer, against the stub ──────────────────────────────────
# Outputs are separated per scenario: $T/<name>/{home,target,cargo.log,out}.
run_install() {   # run_install <name> <env assignments...> -- <install args...>
    local name="$1"; shift
    local d="$T/$name"; mkdir -p "$d/home" "$d/target"
    local envs=()
    while [[ "$1" != -- ]]; do envs+=("$1"); shift; done; shift
    : > "$d/cargo.log"
    env -u CLAUDE_CONFIG_DIR -u ENGRAM_GRAPH_ADDON TOOL_LOG="$d/tools.log" HOME="$d/home" ENGRAM_CLAUDE_HOME="$d/home/.claude" CODEX_HOME="$d/home/.codex" \
        ENGRAM_SYSTEMD_SYSTEM_DIR="$d/systemd" CARGO_LOG="$d/cargo.log" CARGO_TARGET_DIR="$d/target" \
        PATH="$BIN:$PATH" "${envs[@]}" \
        "$REPO/install.sh" --no-graph --no-vector --no-codex --no-hermes --no-opencode \
        --daemon none --backend claude --storage local --yes "$@" >"$d/out" 2>&1
}
cl()  { printf '%s/%s/home/.claude' "$T" "$1"; }
log() { cat "$T/$1/cargo.log"; }

# 2a. a failing build stops the install and leaves a fresh $CLAUDE absent
if run_install fail STUB_CARGO_RC=101 --; then bad "a failed Rust build must fail the install"
else ok "a failed Rust build exits non-zero"; fi
[[ ! -e "$(cl fail)" ]] && ok "failed build on a fresh box: nothing was created" \
    || bad "failed build created $(cl fail): $(find "$(cl fail)" | head -5)"
grep -q 'nothing was installed or changed' "$T/fail/out" \
    && ok "the failure says nothing was changed" || bad "no failure message: $(tail -5 "$T/fail/out")"
grep -q 'could not compile engram-app' "$T/fail/out" \
    && ok "the failure shows the cargo error" || bad "cargo error not shown"

# 2b. ...and leaves an EXISTING install byte for byte alone (new Python beside old binaries)
mkdir -p "$T/upg/home/.claude/rust"
printf 'OLD-APP\n' > "$T/upg/home/.claude/rust/engram-app"
printf 'OLD-DAEMON\n' > "$T/upg/home/.claude/engram-daemon.py"
printf 'backend: claude\n' > "$T/upg/home/.claude/engram.yaml"
before="$(cd "$T/upg/home/.claude" && find . -type f | sort | xargs sha256sum)"
run_install upg STUB_CARGO_RC=1 -- && bad "upgrade with a failing build should fail" || ok "upgrade with a failing build fails"
after="$(cd "$T/upg/home/.claude" && find . -type f | sort | xargs sha256sum)"
[[ "$before" == "$after" ]] && ok "a failed build leaves the installed files untouched" \
    || bad "a failed build changed the install: $(diff <(echo "$before") <(echo "$after"))"

# 2c. best-effort: warns, keeps going, installs the engine, no Rust binaries
if run_install be ENGRAM_RUST_BUILD=best-effort STUB_CARGO_RC=1 --; then ok "best-effort: a failed build does not fail the install"
else bad "best-effort should continue: $(tail -5 "$T/be/out")"; fi
grep -q 'Rust build failed' "$T/be/out" && ok "best-effort warns about the failed build" || bad "best-effort printed no warning"
[[ -f "$(cl be)/engram-daemon.py" ]] && ok "best-effort still places the engine" || bad "best-effort did not place the engine"
[[ ! -e "$(cl be)/rust/engram-app" ]] && ok "best-effort installs no Rust binary" || bad "best-effort installed a binary from a failed build"

# 2d. skip: cargo is never called, no binaries
if run_install sk ENGRAM_RUST_BUILD=skip --; then ok "skip: the install succeeds"; else bad "skip failed: $(tail -5 "$T/sk/out")"; fi
[[ ! -s "$T/sk/cargo.log" ]] && ok "skip never calls cargo" || bad "skip called cargo: $(log sk)"
[[ ! -e "$(cl sk)/rust" ]] && ok "skip installs no Rust binary" || bad "skip installed binaries"
[[ -f "$(cl sk)/engram-daemon.py" ]] && ok "skip still installs the engine" || bad "skip did not install the engine"

# 2e. an unknown mode is refused up front
run_install bad1 ENGRAM_RUST_BUILD=maybe -- && bad "an unknown ENGRAM_RUST_BUILD must be refused" || ok "an unknown ENGRAM_RUST_BUILD is refused"

# 2e'. the interpreter: ENGRAM_PYTHON must name a Python 3.10+, checked before anything
#      is built or placed; the daemon unit is written with it.
printf '#!/usr/bin/env bash\ncase "$*" in -V) echo "Python 3.9.18";; *) exit 1;; esac\n' > "$T/python3.9"
chmod +x "$T/python3.9"
if run_install py39 ENGRAM_PYTHON="$T/python3.9" --; then bad "a Python 3.9 must be refused"
else ok "ENGRAM_PYTHON naming Python 3.9 is refused"; fi
grep -q "Python 3.10 or newer required: $T/python3.9 is Python 3.9.18" "$T/py39/out" \
    && ok "the refusal names the interpreter and its version" || bad "py39 message: $(tail -3 "$T/py39/out")"
[[ ! -e "$(cl py39)" && ! -s "$T/py39/cargo.log" ]] \
    && ok "an old Python stops the install before the build and before any file" || bad "py39 built or placed something"
run_install pyno ENGRAM_PYTHON=/nonexistent/python3 -- && bad "a missing ENGRAM_PYTHON must be refused" \
    || { grep -q "'/nonexistent/python3' not found" "$T/pyno/out" && ok "a missing ENGRAM_PYTHON is refused by name" \
         || bad "pyno message: $(tail -3 "$T/pyno/out")"; }
GOODPY="$(command -v python3)"
if "$GOODPY" -c 'import sys; sys.exit(0 if sys.version_info >= (3, 10) else 1)'; then
  run_install pyok ENGRAM_PYTHON="$GOODPY" -- --daemon systemd \
      || bad "install with ENGRAM_PYTHON failed: $(tail -5 "$T/pyok/out")"
  grep -qx "ExecStart=$GOODPY $(cl pyok)/engram-daemon.py --once" "$T/pyok/home/.config/systemd/user/engram.service" 2>/dev/null \
      && ok "the daemon unit runs ENGRAM_PYTHON" \
      || bad "engram.service ExecStart: $(grep ExecStart "$T/pyok/home/.config/systemd/user/engram.service" 2>/dev/null)"
else
  echo "  note: python3 on PATH is older than 3.10; the ENGRAM_PYTHON unit check needs a newer one"
fi

# 2f. default build: feature off; a stale target/release/engram-embed is NOT installed
mkdir -p "$T/def/target/release"; printf 'STALE\n' > "$T/def/target/release/engram-embed"; chmod 755 "$T/def/target/release/engram-embed"
if run_install def --; then ok "default build installs"; else bad "default install failed: $(tail -8 "$T/def/out")"; fi
[[ "$(log def)" == "build --release -q -p engram-app --bins --no-default-features" ]] \
    && ok "fresh install builds with --no-default-features and no --features" || bad "default args: $(log def)"
[[ -x "$(cl def)/rust/engram-app" ]] && ok "engram-app is installed from the build" || bad "engram-app not installed"
[[ -x "$(cl def)/rust/engram-graph-query" ]] && ok "engram-graph-query is installed from the build" || bad "engram-graph-query not installed"
[[ ! -e "$(cl def)/rust/engram-embed" ]] && ok "a stale target/release/engram-embed is not installed" \
    || bad "installed a stale engram-embed"

# 2g. --embed-onnx and ENGRAM_EMBED_ONNX=yes build and install engram-embed
for how in flag env; do
    if [[ $how == flag ]]; then run_install "emb_$how" -- --embed-onnx; else run_install "emb_$how" ENGRAM_EMBED_ONNX=yes --; fi
    [[ "$(log "emb_$how")" == *"--no-default-features --features embed-onnx" ]] \
        && ok "$how: builds with --features embed-onnx" || bad "$how args: $(log "emb_$how")"
    [[ -x "$(cl "emb_$how")/rust/engram-embed" ]] && ok "$how: engram-embed is installed" || bad "$how: engram-embed missing"
done
# the flag beats the environment, in both directions
run_install emb_no ENGRAM_EMBED_ONNX=yes -- --no-embed-onnx
[[ "$(log emb_no)" != *embed-onnx* ]] && ok "--no-embed-onnx beats ENGRAM_EMBED_ONNX=yes" || bad "flag lost to env: $(log emb_no)"

# 2h. an installed engram-embed keeps the feature on and is refreshed; --no-embed-onnx
#     leaves the old copy in place (never deleted)
mkdir -p "$T/keep/home/.claude/rust"; printf 'OLD-EMBED\n' > "$T/keep/home/.claude/rust/engram-embed"
run_install keep --
[[ "$(log keep)" == *"--features embed-onnx" ]] && ok "an installed engram-embed keeps the feature on" || bad "keep args: $(log keep)"
[[ "$(cat "$(cl keep)/rust/engram-embed")" == BUILT ]] && ok "the installed engram-embed is refreshed" || bad "installed engram-embed not refreshed"
mkdir -p "$T/off/home/.claude/rust"; printf 'OLD-EMBED\n' > "$T/off/home/.claude/rust/engram-embed"
run_install off -- --no-embed-onnx
[[ "$(log off)" != *embed-onnx* ]] && ok "--no-embed-onnx builds without the feature" || bad "off args: $(log off)"
[[ "$(cat "$(cl off)/rust/engram-embed")" == OLD-EMBED ]] && ok "an installed engram-embed is never deleted nor replaced by a stale one" \
    || bad "--no-embed-onnx touched the installed engram-embed"

# 2h2. Atlas units this install does not serve: warn only, naming the unit and the fix. Atlas
#      serves the bundle of ITS OWN checkout and the installer never builds, places or
#      restarts it. The function runs against a fake checkout and a sandboxed unit dir...
AT="$T/atlas-warn"; mkdir -p "$AT/repo/atlas" "$AT/sys" "$AT/home/.config/systemd/user" "$AT/elsewhere/atlas"
at_run() {   # at_run <repo> -> the function's output
    ( REPO="$1"; HOME="$AT/home"; export ENGRAM_SYSTEMD_SYSTEM_DIR="$AT/sys"; warn_atlas_units 2>&1 )
}
[[ -z "$(at_run "$AT/repo")" ]] && ok "no Atlas unit: no warning" || bad "warned with no Atlas unit: $(at_run "$AT/repo")"
printf '[Service]\nExecStart=/usr/local/bin/engram-app --config x\n' > "$AT/sys/engram-api.service"
[[ -z "$(at_run "$AT/repo")" ]] && ok "a unit that is not Atlas: no warning" || bad "warned for a non-Atlas unit"
printf '[Service]\nExecStart=/usr/bin/python3 %s/atlas/atlas_api.py\n' "$AT/elsewhere" > "$AT/sys/engram-ui.service"
out="$(at_run "$AT/repo")"
[[ "$out" == *"engram-ui.service runs $AT/elsewhere/atlas/atlas_api.py, which is outside $AT/repo/atlas/"* ]] \
    && ok "a unit running another checkout's atlas_api.py is named" || bad "outside warning: $out"
[[ "$out" == *"npm ci && npm run build"* && "$out" == *"systemctl restart engram-ui.service"* ]] \
    && ok "the warning names the fix (repoint, build, restart)" || bad "no fix in: $out"
[[ "$out" == *"atlas/dist/index.html is missing"* ]] \
    && ok "a missing bundle is reported while such a unit exists" || bad "no bundle warning: $out"
printf '[Service]\nExecStart=/usr/bin/python3 %s/atlas/atlas_api.py\n' "$AT/repo" > "$AT/sys/engram-ui.service"
out="$(at_run "$AT/repo")"
[[ "$out" != *"outside"* && "$out" == *"atlas/dist/index.html is missing"* && "$out" == *"engram-ui.service"* ]] \
    && ok "a unit inside the checkout: only the missing bundle is reported" || bad "inside, no bundle: $out"
mkdir -p "$AT/repo/atlas/dist"; : > "$AT/repo/atlas/dist/index.html"
[[ -z "$(at_run "$AT/repo")" ]] && ok "a unit inside the checkout with a built bundle: no warning" || bad "warned: $(at_run "$AT/repo")"
printf '[Service]\nExecStart=/root/.claude/atlas/venv/bin/python /root/.claude/atlas/atlas_api.py\n' > "$AT/home/.config/systemd/user/engram-atlas.service"
[[ "$(at_run "$AT/repo")" == *"engram-atlas.service runs /root/.claude/atlas/atlas_api.py, which is outside"* ]] \
    && ok "a user unit is checked too" || bad "user unit: $(at_run "$AT/repo")"
[[ ! -e "$AT/elsewhere/atlas/dist" && ! -e "$AT/repo/atlas/node_modules" ]] \
    && ok "the warning builds and places nothing" || bad "created files"
# ...and the whole installer prints it (sandboxed through ENGRAM_SYSTEMD_SYSTEM_DIR)
mkdir -p "$T/atl/systemd"
printf '[Service]\nExecStart=/opt/other-checkout/atlas/atlas_api.py\n' > "$T/atl/systemd/engram-ui.service"
if run_install atl --; then ok "an Atlas unit elsewhere does not fail the install"; else bad "install failed: $(tail -5 "$T/atl/out")"; fi
grep -q 'engram-ui.service runs /opt/other-checkout/atlas/atlas_api.py, which is outside' "$T/atl/out" \
    && ok "install.sh warns about an Atlas unit outside the checkout" || bad "no Atlas warning in install output: $(grep -i warn "$T/atl/out")"
[[ "$(cat "$T/atl/systemd/engram-ui.service")" == *"/opt/other-checkout/atlas/atlas_api.py" ]] \
    && ok "the unit file is left alone" || bad "install.sh edited the Atlas unit"

# 2i. --help documents the flag and the build mode
help="$("$REPO/install.sh" --help)"
[[ "$help" == *--embed-onnx* && "$help" == *--no-embed-onnx* && "$help" == *ENGRAM_RUST_BUILD* ]] \
    && ok "--help documents --embed-onnx, --no-embed-onnx and ENGRAM_RUST_BUILD" || bad "--help lacks the new options"

# ── 3. the legacy graph-backend warning splits by value (R-D9) ────────────────
# The selection is NEVER parsed in shell (design §1.6/§9). install.sh reads it from the
# freshly built `engram-app addons list --json`, and only without that binary from
# bin/engram_addons.py. The same table runs against both readers (and the real binary
# when this checkout has one built; that is read-only, nothing is built here).
! grep -q 'blk == "graph"\|blk == "addons"' "$REPO/install.sh" \
    && ok "install.sh carries no awk/shell parser of addons.graph / graph.backend" \
    || bad "install.sh still parses the graph selection in awk"

CY="$T/cfg.yaml"
mkdir -p "$CLAUDE"
RUST_BUILT=0; RUST_OUT="$T/no-such-release"
warn_for() {   # warn_for <yaml text> -> the warning output (a clean ENGRAM_GRAPH_BACKEND is ignored)
    printf '%s\n' "$1" > "$CY"; ENGRAM_GRAPH_BACKEND="${WARN_ENV:-}" warn_legacy_graph_backend "$CY"
}

# The stub engram-app prints the JSON shape of `addons list --json` (`addons[]` rows,
# `config.loaded`, `.error`, `.graph.{addon,raw,source}`, `.unknown_keys`), resolved by
# engram_addons from --config; a missing config is reported, not an error, like the real
# binary. The graphiti row's `compiled` follows STUB_GRAPHITI_COMPILED (default 0). It
# records its own use and, like the real binary, ignores nothing about the environment: a
# ENGRAM_GRAPH_BACKEND that reached it would show up as source "env" and fail the table.
STUBAPP="$T/stubapp"; mkdir -p "$STUBAPP"
cat > "$STUBAPP/engram-app" <<'STUB'
#!/usr/bin/env bash
echo "$*" >> "${STUBAPP_LOG:?}"
[[ "$1 $2 $3" == "addons list --json" && "$4" == --config ]] || exit 2
exec python3 -c 'import json, os, sys, yaml; sys.path.insert(0, sys.argv[1]); import engram_addons as a
env = os.environ
rows = [{"kind": "graph", "name": "sqlite", "feature": None, "compiled": True},
        {"kind": "graph", "name": "neo4j", "feature": "neo4j",
         "compiled": env.get("STUB_NEO4J_COMPILED", "0") == "1"},
        {"kind": "graph", "name": "graphiti", "feature": "graphiti",
         "compiled": env.get("STUB_GRAPHITI_COMPILED", "0") == "1"}]
unknown = env.get("STUB_UNKNOWN_KEYS", "").split()
try:
    cfg = yaml.safe_load(open(sys.argv[2])) or {}
except OSError:
    print(json.dumps({"addons": rows, "config": {"path": sys.argv[2], "loaded": False,
        "error": "cannot read the config", "graph": None, "unknown_keys": []}}))
    sys.exit(0)
err = a.config_error(cfg)
addon = a.graph_addon(cfg, env)
print(json.dumps({"addons": rows, "config": {"path": sys.argv[2], "loaded": not err, "error": err,
    "graph": None if err else {"addon": addon, "raw": a.graph_raw(cfg, env),
                                "source": a.graph_source(cfg, env), "ignored_graph_backend": None},
    "unknown_keys": [] if err else unknown}}))' \
  "$STUB_REPO/bin" "$5"
STUB
chmod 755 "$STUBAPP/engram-app"
export STUB_REPO="$REPO" STUBAPP_LOG="$T/stubapp.log"

selection_table() {   # selection_table <label> <expected GSEL_VIA>
    local label="$1" via="$2" stub="${3:-}" v
    : > "$STUBAPP_LOG"
    local out
    # a graphiti selection: the binary says "not built" (engram-app), or nobody can say (fallback)
    unbuilt_ok() {
        if [[ "$via" == engram_addons.py ]]; then [[ "$1" == *"did not verify that the Rust binaries include it"* ]]
        else [[ "$1" == *"not built into this engram"* && "$1" == *"set addons.graph: sqlite"* && "$1" == *"rebuild with the \`graphiti\` feature"* ]]; fi
    }
    out="$(warn_for $'backend: ollama\ngraph:\n  backend: native\n')"
    [[ "$out" == *"graph.backend: native"* && "$out" == *"engram-graph-to-sqlite"* && "$out" == *"set graph.backend: sqlite"* ]] \
        && ok "$label: native keeps the copy-tool advice" || bad "$label: native warning: $out"
    # graphiti_compat is the one Graphiti spelling graph.backend still accepts; `graphiti`
    # is an addons.graph name (under graph.backend the engine refuses to load the file)
    for v in $'graph:\n  backend: graphiti_compat\n' $'addons:\n  graph: graphiti\n' $'addons:\n  graph: graphiti_compat\n'; do
        out="$(warn_for "$v")"
        unbuilt_ok "$out" && { [[ "$via" == engram_addons.py || "$out" == *"not read, written or changed"* ]]; } \
            && ok "$label: ${v//$'\n'/ } says the add-on is not built (or unverified) and the graph is untouched" || bad "$label: ${v//$'\n'/ } warning: $out"
        [[ "$out" != *engram-graph-to-sqlite* ]] && ok "$label: ${v//$'\n'/ } never recommends engram-graph-to-sqlite" || bad "$label: ${v//$'\n'/ } recommends the copy tool: $out"
    done
    out="$(warn_for $'graph: {backend: graphiti_compat}\n')"
    unbuilt_ok "$out" && [[ "$out" != *engram-graph-to-sqlite* ]] \
        && ok "$label: flow-style graph.backend is split the same way" || bad "$label: flow-style warning: $out"
    out="$(warn_for $'graph:\n  backend: native  # old\n')"
    [[ "$out" == *engram-graph-to-sqlite* ]] && ok "$label: a trailing comment is read" || bad "$label: comment: $out"
    out="$(warn_for $'graph:\n  backend: sqlite\n')"; [[ -z "$out" ]] && ok "$label: sqlite: no warning" || bad "$label: sqlite warned: $out"
    out="$(warn_for $'backend: ollama\n')";          [[ -z "$out" ]] && ok "$label: no graph block: no warning" || bad "$label: no graph block warned: $out"
    # graph.backend-only, and the env override is the SERVICE's, not the installer's
    out="$(WARN_ENV=graphiti warn_for $'graph:\n  backend: sqlite\n')"
    [[ -z "$out" ]] && ok "$label: the installer's ENGRAM_GRAPH_BACKEND is ignored (sqlite config, no warning)" || bad "$label: env leaked in: $out"
    out="$(WARN_ENV=sqlite warn_for $'graph:\n  backend: native\n')"
    [[ "$out" == *"graph.backend: native"* && "$out" == *engram-graph-to-sqlite* ]] \
        && ok "$label: the installer's ENGRAM_GRAPH_BACKEND does not hide a native config" || bad "$label: env hid the config: $out"
    out="$(WARN_ENV=neo4j warn_for $'addons: {graph: graphiti}\n')"
    [[ "$out" == *"graph add-on"* || "$out" == *"addons.graph: graphiti"* ]] && [[ "$out" != *engram-graph-to-sqlite* && "$out" != *ENGRAM_GRAPH_BACKEND* ]] \
        && ok "$label: env neo4j does not turn a graphiti config into a copy-tool hint" || bad "$label: env override: $out"
    # addons.graph: block, quoted flow, over a legacy graph.backend
    out="$(warn_for $'graph:\n  backend: graphiti_compat\naddons:\n  graph: sqlite\n')"
    [[ -z "$out" ]] && ok "$label: block addons.graph: sqlite beats a legacy graph.backend (no warning)" || bad "$label: addons.graph sqlite still warned: $out"
    out="$(warn_for $'graph:\n  backend: native\naddons:\n  graph: graphiti\n')"
    unbuilt_ok "$out" && [[ "$out" == *"addons.graph: graphiti"* && "$out" != *engram-graph-to-sqlite* ]] \
        && ok "$label: block addons.graph: graphiti beats graph.backend and names addons.graph" || bad "$label: addons.graph graphiti: $out"
    out="$(warn_for $'addons:\n  graph: neo4j\n')"
    [[ "$out" == *"graph add-on 'neo4j'"* && "$out" == *engram-graph-to-sqlite* && "$out" == *"set addons.graph: sqlite"* ]] \
        && ok "$label: addons.graph: neo4j keeps the copy-tool advice" || bad "$label: addons.graph neo4j: $out"
    [[ "$out" == *"graph add-on 'neo4j' is not built into this engram; to keep it, rebuild with the \`neo4j\` feature (install.sh builds it when neo4j is selected), or copy it once with \`engram-graph-to-sqlite\`, then set addons.graph: sqlite"* \
        && "$out" != *"removed in 1.5.0"* && "$out" != *"still has"* ]] \
        && ok "$label: addons.graph: neo4j uses the exact not-built wording (not the 1.5.0 text)" || bad "$label: addons.graph neo4j wording: $out"
    out="$(warn_for $'graph:\n  backend: native\naddons: {graph: "graphiti"}\n')"
    unbuilt_ok "$out" && [[ "$out" == *"addons.graph: graphiti"* && "$out" != *engram-graph-to-sqlite* ]] \
        && ok "$label: quoted flow-style addons: {graph: \"graphiti\"} over graph.backend: native (the D9 hazard)" || bad "$label: quoted flow addons.graph: $out"
    out="$(warn_for $'addons: {graph: "native"}\n')"
    [[ "$out" == *"graph add-on 'native' (neo4j)"* && "$out" == *engram-graph-to-sqlite* ]] \
        && ok "$label: quoted flow-style addons.graph: native is warned" || bad "$label: quoted flow native: $out"
    [[ "$out" == *"graph add-on 'native' (neo4j) is not built into this engram; to keep it, rebuild with the \`neo4j\` feature (install.sh builds it when neo4j is selected), or copy it once with \`engram-graph-to-sqlite\`, then set addons.graph: sqlite"* \
        && "$out" != *"removed in 1.5.0"* && "$out" != *"graph.backend"* ]] \
        && ok "$label: addons.graph: native uses the exact not-built wording" || bad "$label: addons.graph native wording: $out"
    out="$(warn_for $'graph:\n  backend: native\naddons: {graph: sqlite}\n')"
    [[ -z "$out" ]] && ok "$label: flow-style addons.graph: sqlite beats native (no warning)" || bad "$label: flow sqlite warned: $out"
    out="$(warn_for $'addons: {graph: kuzu}\n')"
    [[ "$out" == *"unknown graph add-on 'kuzu'"* && "$out" == *"addons.graph"* ]] \
        && ok "$label: an unknown addons.graph value is reported" || bad "$label: unknown value: $out"
    out="$(warn_for $'graph: {backend: bogus}\n')"
    [[ -n "$out" && "$out" != *engram-graph-to-sqlite* ]] \
        && ok "$label: an unusable graph.backend is reported, not advised away" || bad "$label: bogus value: $out"
    # a malformed addons block does not load (Rust refuses it): an error, never "sqlite"
    for y in $'addons: sqlite\n' $'addons: {graph: 3}\n'; do
        out="$(warn_for "$y")"
        [[ "$out" == *"engram.yaml does not load"* && "$out" == *addons* ]] \
            && ok "$label: ${y%$'\n'} is reported as an unloadable config" || bad "$label: malformed addons ${y%$'\n'}: $out"
    done
    # which reader answered
    printf '%s\n' $'graph: {backend: native}' > "$CY"; read_graph_selection "$CY"
    [[ "$GSEL_VIA" == "$via" ]] && ok "$label: answered by $via" || bad "$label: answered by '$GSEL_VIA', expected $via"
    if [[ "$stub" == stub ]]; then
        [[ -s "${STUBAPP_LOG}" ]] && ok "$label: the built binary was asked (addons list --json --config)" || bad "$label: the binary was never called"
        grep -q -- '^addons list --json --config ' "$STUBAPP_LOG" && ok "$label: exact invocation" || bad "$label: invocation: $(head -1 "$STUBAPP_LOG")"
    fi
}

# a) no built binary (cargo missing / ENGRAM_RUST_BUILD=skip): bin/engram_addons.py answers
RUST_BUILT=0; RUST_OUT="$STUBAPP"
selection_table "python fallback" engram_addons.py
# b) the freshly built binary answers; the python helper is not consulted
RUST_BUILT=1; RUST_OUT="$STUBAPP"
selection_table "built binary" engram-app stub
# b2) design §4.4: a graphiti selection has three states. Built into the binary: said, never
#     warned (a correct cutover). Not built: the not-built text (the table above). Unknown
#     (the engram_addons.py fallback): "did not verify".
RUST_BUILT=1; RUST_OUT="$STUBAPP"
say() { printf 'say: %s\n' "$*"; }
for v in $'addons:\n  graph: graphiti\n' $'graph:\n  backend: graphiti_compat\n'; do
    out="$(STUB_GRAPHITI_COMPILED=1 warn_for "$v")"
    [[ "$out" == *"graph add-on graphiti: built into this engram and selected by"* && "$out" != *"not built"* \
       && "$out" != *"warning:"* && "$out" != *"graph leg"* && "$out" != *engram-graph-to-sqlite* ]] \
        && ok "a built graphiti add-on is said, not warned (${v//$'\n'/ })" || bad "built graphiti warned or silent: $out"
done
out="$(STUB_GRAPHITI_COMPILED=1 warn_for $'addons:\n  graph: sqlite\n')"
[[ -z "$out" ]] && ok "a built graphiti row does not speak for a sqlite selection" || bad "sqlite with graphiti built: $out"
say() { :; }
# the selected row's feature / compiled / unknown_keys come from the same JSON document
printf 'addons:\n  graph: graphiti\n' > "$CY"
STUB_GRAPHITI_COMPILED=1 STUB_UNKNOWN_KEYS="wiki foo" read_graph_selection "$CY"
[[ "$GSEL_FEATURE|$GSEL_COMPILED|$GSEL_UNKNOWN_KEYS" == "graphiti|1|wiki foo" ]] \
    && ok "read_graph_selection reports the row's feature, compiled flag and the unknown addons keys" \
    || bad "GSEL extras: $GSEL_FEATURE|$GSEL_COMPILED|$GSEL_UNKNOWN_KEYS"
read_graph_selection "$CY"
[[ "$GSEL_FEATURE|$GSEL_COMPILED|$GSEL_UNKNOWN_KEYS" == "graphiti|0|" ]] \
    && ok "a not-compiled row reports compiled=0" || bad "GSEL extras (not built): $GSEL_FEATURE|$GSEL_COMPILED|$GSEL_UNKNOWN_KEYS"
printf 'addons:\n  graph: sqlite\n' > "$CY"; read_graph_selection "$CY"
[[ "$GSEL_FEATURE|$GSEL_COMPILED" == "|1" ]] && ok "the sqlite row has no feature and is compiled" || bad "sqlite row: $GSEL_FEATURE|$GSEL_COMPILED"
# a fresh install has no config: --graph-addon <name> asks for the row with --config /nonexistent
: > "$STUBAPP_LOG"
read_graph_row graphiti
[[ "$GSEL_ADDON|$GSEL_FEATURE|$GSEL_COMPILED|$GSEL_VIA" == "graphiti|graphiti|0|engram-app" ]] \
    && ok "read_graph_row asks the built binary for the named row" || bad "read_graph_row: $GSEL_ADDON|$GSEL_FEATURE|$GSEL_COMPILED|$GSEL_VIA"
grep -q -- '^addons list --json --config /nonexistent$' "$STUBAPP_LOG" && ok "read_graph_row uses --config /nonexistent" || bad "read_graph_row invocation: $(cat "$STUBAPP_LOG")"
read_graph_row neo4j
[[ "$GSEL_FEATURE|$GSEL_COMPILED" == "neo4j|0" ]] && ok "the neo4j row names its feature and is not compiled in this stub" || bad "neo4j row: $GSEL_FEATURE|$GSEL_COMPILED"
RUST_BUILT=0; read_graph_row graphiti
[[ "$GSEL_ADDON|$GSEL_VIA|$GSEL_FEATURE|$GSEL_COMPILED" == "graphiti|||" ]] \
    && ok "without a built binary a fresh --graph-addon row stays unknown" || bad "read_graph_row (no binary): $GSEL_ADDON|$GSEL_VIA|$GSEL_FEATURE|$GSEL_COMPILED"
RUST_BUILT=1
printf 'graph:\n  backend: graphiti_compat\n' > "$CY"; RUST_BUILT=0; read_graph_selection "$CY"
[[ "$GSEL_VIA|$GSEL_FEATURE|$GSEL_COMPILED|$GSEL_UNKNOWN_KEYS" == "engram_addons.py|||" ]] \
    && ok "the engram_addons.py fallback leaves feature/compiled/unknown_keys empty (unknown)" || bad "fallback extras: $GSEL_VIA|$GSEL_FEATURE|$GSEL_COMPILED|$GSEL_UNKNOWN_KEYS"
RUST_BUILT=1

# c) the real binary of this checkout, when one is built (read-only; never built here)
REALAPP="$REPO/target/release/engram-app"
if [[ -x "$REALAPP" ]] && "$REALAPP" addons list --json --config "$CY" >/dev/null 2>&1; then
    mkdir -p "$T/realapp"; cp "$REALAPP" "$T/realapp/engram-app"
    RUST_BUILT=1; RUST_OUT="$T/realapp"
    selection_table "real engram-app" engram-app
else
    ok "real engram-app not built in this checkout (skipped)"
fi

# an engram-app that cannot answer (a stale or broken file) falls back to the helper,
# and is not used when this run did not build it
mkdir -p "$T/badapp"; printf 'BUILT\n' > "$T/badapp/engram-app"; chmod 755 "$T/badapp/engram-app"
RUST_BUILT=1; RUST_OUT="$T/badapp"
out="$(warn_for $'graph:\n  backend: graphiti_compat\n')"
[[ "$out" == *"did not verify that the Rust binaries include it"* && "$out" != *engram-graph-to-sqlite* ]] \
    && ok "an engram-app that cannot answer falls back to engram_addons.py" || bad "broken engram-app fallback: $out"
RUST_BUILT=0; RUST_OUT="$STUBAPP"; : > "$STUBAPP_LOG"
warn_for $'graph:\n  backend: native\n' >/dev/null
[[ ! -s "$STUBAPP_LOG" ]] && ok "an engram-app this run did not build (RUST_BUILT=0) is never run" || bad "ran a stale engram-app"

# no reader at all: say so, never guess
SAVE_REPO="$REPO"; REPO="$T/no-repo"; mkdir -p "$REPO"; RUST_BUILT=0
out="$(warn_for $'graph:\n  backend: native\n')"
[[ "$out" == *"could not read the graph selection"* && "$out" != *engram-graph-to-sqlite* ]] \
    && ok "no binary and no helper: says it could not read the selection" || bad "no reader: $out"
REPO="$SAVE_REPO"; RUST_BUILT=0; RUST_OUT="$T/no-such-release"

# ── 3b. engram.yaml.example's addons: block is never advised blindly (NEWKEYS) ──
addons_note() { printf '%s\n' "$1" > "$CY"; note_addons_block_absent "$CY"; }
out="$(addons_note $'backend: ollama\ngraph:\n  backend: native\n')"
[[ "$out" == *"no addons: block"* && "$out" == *"comes from graph.backend: native"* && "$out" == *"addons.graph overrides graph.backend"* \
   && "$out" == *"do not add addons.graph: sqlite"* ]] \
    && ok "no addons block, native: names graph.backend: native and warns that addons.graph overrides it" || bad "addons note (native): $out"
out="$(addons_note $'graph: {backend: graphiti_compat}\n')"
[[ "$out" == *"comes from graph.backend: graphiti_compat"* && "$out" == *"native or graphiti_compat"* ]] \
    && ok "no addons block, graphiti_compat: states the resolved value" || bad "addons note (graphiti_compat): $out"
out="$(addons_note $'backend: ollama\n')"
[[ "$out" == *"built-in default applies: sqlite"* ]] \
    && ok "no addons block, no graph key: says the sqlite default applies" || bad "addons note (default): $out"
[[ "$out" == *"Leaving the block out changes nothing"* ]] && ok "the note says leaving the block out is safe" || bad "no safe-to-skip line: $out"
# the caller's line match misses other YAML spellings of the key; the resolved source decides
for spelled in $'"addons": {graph: graphiti}\ngraph: {backend: native}\n' $'addons : {graph: graphiti}\ngraph: {backend: native}\n'; do
  out="$(addons_note "$spelled")"
  [[ -z "$out" ]] && ok "addons selected via another key spelling: no absent note" || bad "absent note for a config that selects via addons ($(head -c 30 <<<"$spelled")): $out"
done

# the same warning, end to end through the installer's engram.yaml-exists branch
mkdir -p "$T/leg/home/.claude"; printf 'backend: claude\ngraph:\n  backend: graphiti_compat\n' > "$T/leg/home/.claude/engram.yaml"
run_install leg ENGRAM_RUST_BUILD=skip --
grep -q 'did not verify that the Rust binaries include it' "$T/leg/out" && ok "install.sh (no build) says it could not verify the graphiti add-on is built" || bad "no graphiti warning: $(grep -i warn "$T/leg/out")"
grep -q 'engram-graph-to-sqlite' "$T/leg/out" && bad "install.sh recommends engram-graph-to-sqlite for a Graphiti graph" || ok "install.sh does not recommend engram-graph-to-sqlite for a Graphiti graph"
mkdir -p "$T/nat/home/.claude"; printf 'backend: claude\ngraph:\n  backend: native\n' > "$T/nat/home/.claude/engram.yaml"
run_install nat ENGRAM_RUST_BUILD=skip --
grep -q 'engram-graph-to-sqlite' "$T/nat/out" && ok "install.sh keeps the copy-tool advice for a native graph" || bad "no native advice: $(grep -i warn "$T/nat/out")"

# end to end: an engram.yaml without addons: gets the specific note, and `addons` is not
# in the generic "copy the blocks you want" key list
mkdir -p "$T/nk/home/.claude"; printf 'backend: claude\ngraph:\n  backend: native\n' > "$T/nk/home/.claude/engram.yaml"
run_install nk ENGRAM_RUST_BUILD=skip --
grep -q 'no addons: block' "$T/nk/out" && ok "install.sh prints the addons-absent note" || bad "no addons note: $(grep -i warn "$T/nk/out")"
grep -q 'comes from graph.backend: native' "$T/nk/out" && ok "install.sh states the resolved graph.backend" || bad "no resolved value: $(grep -i warn "$T/nk/out")"
keys="$(grep 'new config keys available' "$T/nk/out")"
[[ -n "$keys" && "$keys" != *addons* ]] && ok "addons is excluded from the generic new-keys list" || bad "new-keys line: $keys"
mkdir -p "$T/nk2/home/.claude"; printf 'backend: claude\naddons: {graph: sqlite}\n' > "$T/nk2/home/.claude/engram.yaml"
run_install nk2 ENGRAM_RUST_BUILD=skip --
grep -q 'no addons: block' "$T/nk2/out" && bad "a config that has addons: still got the absent note" || ok "a config with an addons: block gets no absent note"

echo "── test_install_rust_build: $([[ $fails -eq 0 ]] && echo PASS || echo "FAIL ($fails)") ──"
exit $((fails > 0))
