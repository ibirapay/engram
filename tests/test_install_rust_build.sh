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
# cargo is a stub on PATH and CARGO_TARGET_DIR is a temp dir, so nothing real is built and
# no target/ of this checkout is read or written. HOME and ENGRAM_CLAUDE_HOME are sandboxed.
set -uo pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
fails=0
ok()   { printf '  ✅ %s\n' "$1"; }
bad()  { printf '  ❌ %s\n' "$1"; fails=$((fails + 1)); }

T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
BIN="$T/bin"; mkdir -p "$BIN"

# ── the cargo stub ────────────────────────────────────────────────────────────
# Appends its arguments to $CARGO_LOG. Exits $STUB_CARGO_RC (default 0). On success it
# "builds" the nine always-built binaries into $CARGO_TARGET_DIR/release, plus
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
for b in engram-app engram-graph-to-sqlite engram-index engram-lifecycle engram-mcp \
         engram-native-graph-sync engram-recall engram-recall-hook engram-wiki-index; do
  printf 'BUILT\n' > "$out/$b"; chmod 755 "$out/$b"
done
case "$*" in *embed-onnx*) printf 'BUILT\n' > "$out/engram-embed"; chmod 755 "$out/engram-embed";; esac
exit 0
STUB
chmod 755 "$BIN/cargo"

# ── 1. helpers, extracted from install.sh ─────────────────────────────────────
say()  { :; }
warn() { printf 'warning: %s\n' "$*"; }
for fn in embed_wants_onnx rust_features build_rust warn_legacy_graph_backend; do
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
    env HOME="$d/home" ENGRAM_CLAUDE_HOME="$d/home/.claude" CODEX_HOME="$d/home/.codex" \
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

# 2f. default build: feature off; a stale target/release/engram-embed is NOT installed
mkdir -p "$T/def/target/release"; printf 'STALE\n' > "$T/def/target/release/engram-embed"; chmod 755 "$T/def/target/release/engram-embed"
if run_install def --; then ok "default build installs"; else bad "default install failed: $(tail -8 "$T/def/out")"; fi
[[ "$(log def)" == "build --release -q -p engram-app --bins --no-default-features" ]] \
    && ok "fresh install builds with --no-default-features and no --features" || bad "default args: $(log def)"
[[ -x "$(cl def)/rust/engram-app" ]] && ok "engram-app is installed from the build" || bad "engram-app not installed"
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

# 2i. --help documents the flag and the build mode
help="$("$REPO/install.sh" --help)"
[[ "$help" == *--embed-onnx* && "$help" == *--no-embed-onnx* && "$help" == *ENGRAM_RUST_BUILD* ]] \
    && ok "--help documents --embed-onnx, --no-embed-onnx and ENGRAM_RUST_BUILD" || bad "--help lacks the new options"

# ── 3. the legacy graph-backend warning splits by value (R-D9) ────────────────
CY="$T/cfg.yaml"
# The selection is read by the installed engram_addons.graph_refusal (placed in $CLAUDE
# before this warning runs); the awk fallback is exercised separately below.
mkdir -p "$CLAUDE"; cp "$REPO/bin/engram_addons.py" "$CLAUDE/engram_addons.py"
warn_for() {   # warn_for <yaml text> -> the warning output
    printf '%s\n' "$1" > "$CY"; warn_legacy_graph_backend "$CY"
}
out="$(warn_for $'backend: ollama\ngraph:\n  backend: native\n')"
[[ "$out" == *"graph.backend: native"* && "$out" == *"engram-graph-to-sqlite"* && "$out" == *"set graph.backend: sqlite"* ]] \
    && ok "native keeps the copy-tool advice" || bad "native warning: $out"
for v in graphiti_compat graphiti; do
    out="$(warn_for $'graph:\n  backend: '"$v"$'\n')"
    [[ "$out" == *"not built into this engram"* && "$out" == *"not read, written or changed"* && "$out" == *"set addons.graph: sqlite"* ]] \
        && ok "$v: says the add-on is not built and the graph is untouched" || bad "$v warning: $out"
    [[ "$out" != *engram-graph-to-sqlite* ]] && ok "$v: never recommends engram-graph-to-sqlite" || bad "$v warning recommends the copy tool: $out"
done
out="$(warn_for $'graph: {backend: graphiti_compat}\n')"
[[ "$out" == *"not built into this engram"* && "$out" != *engram-graph-to-sqlite* ]] \
    && ok "flow-style graph.backend is split the same way" || bad "flow-style warning: $out"
out="$(warn_for $'graph:\n  backend: "native"  # old\n')"
[[ "$out" == *engram-graph-to-sqlite* ]] && ok "a quoted value with a comment is read" || bad "quoted/comment: $out"
out="$(warn_for $'graph:\n  backend: sqlite\n')"; [[ -z "$out" ]] && ok "sqlite: no warning" || bad "sqlite warned: $out"
out="$(warn_for $'backend: ollama\n')";          [[ -z "$out" ]] && ok "no graph block: no warning" || bad "no graph block warned: $out"
out="$(warn_for $'graph:\n  backend: graphiti_compat\naddons:\n  graph: sqlite\n')"
[[ -z "$out" ]] && ok "addons.graph: sqlite beats a legacy graph.backend (no warning)" || bad "addons.graph sqlite still warned: $out"
out="$(warn_for $'graph:\n  backend: native\naddons:\n  graph: graphiti\n')"
[[ "$out" == *"graph add-on 'graphiti'"* && "$out" == *"set addons.graph: sqlite"* && "$out" != *engram-graph-to-sqlite* ]] \
    && ok "addons.graph: graphiti beats graph.backend and names addons.graph" || bad "addons.graph graphiti: $out"
out="$(warn_for $'addons:\n  graph: neo4j\n')"
[[ "$out" == *engram-graph-to-sqlite* && "$out" == *"set addons.graph: sqlite"* ]] \
    && ok "addons.graph: neo4j keeps the copy-tool advice" || bad "addons.graph neo4j: $out"

# a quoted flow-style addons.graph over a legacy native graph.backend: the Graphiti
# selection wins, so the copy tool must NOT be advised (the D9 hazard)
out="$(warn_for $'graph:\n  backend: native\naddons: {graph: "graphiti"}\n')"
[[ "$out" == *"not built into this engram"* && "$out" != *engram-graph-to-sqlite* ]] \
    && ok "quoted flow-style addons.graph: graphiti over graph.backend: native" || bad "quoted flow addons.graph: $out"
out="$(warn_for $'graph: {backend: "native"}\n')"
[[ "$out" == *engram-graph-to-sqlite* ]] && ok "quoted flow-style graph.backend: native is warned" || bad "quoted flow graph.backend: $out"
out="$(warn_for $'graph:\n  backend: native\naddons: {graph: sqlite}\n')"
[[ -z "$out" ]] && ok "flow-style addons.graph: sqlite beats native (no warning)" || bad "flow sqlite warned: $out"
out="$(warn_for $'graph:\n  backend: bogus\n')"
[[ "$out" == *"unknown graph add-on 'bogus'"* ]] && ok "an unknown graph value is reported by the shared selection code" || bad "unknown value: $out"

# awk fallback (no engram_addons / PyYAML): same split, including quoted flow-style values
SAVE_CLAUDE="$CLAUDE"; export CLAUDE="$T/no-engine"; mkdir -p "$CLAUDE"
out="$(warn_for $'graph:\n  backend: native\naddons: {graph: "graphiti"}\n')"
[[ "$out" == *"not built into this engram"* && "$out" != *engram-graph-to-sqlite* ]] \
    && ok "fallback: quoted flow-style addons.graph: graphiti wins" || bad "fallback quoted flow: $out"
out="$(warn_for $'graph: {backend: "native"}\n')"
[[ "$out" == *engram-graph-to-sqlite* ]] && ok "fallback: quoted flow-style graph.backend: native" || bad "fallback quoted native: $out"
out="$(warn_for $'graph:\n  backend: graphiti_compat\n')"
[[ "$out" == *"not built into this engram"* && "$out" != *engram-graph-to-sqlite* ]] \
    && ok "fallback: graphiti_compat never gets the copy tool" || bad "fallback graphiti_compat: $out"
export CLAUDE="$SAVE_CLAUDE"

# the same warning, end to end through the installer's engram.yaml-exists branch
mkdir -p "$T/leg/home/.claude"; printf 'backend: claude\ngraph:\n  backend: graphiti_compat\n' > "$T/leg/home/.claude/engram.yaml"
run_install leg ENGRAM_RUST_BUILD=skip --
grep -q 'not built into this engram' "$T/leg/out" && ok "install.sh warns that the graphiti add-on is not built" || bad "no graphiti warning: $(grep -i warn "$T/leg/out")"
grep -q 'engram-graph-to-sqlite' "$T/leg/out" && bad "install.sh recommends engram-graph-to-sqlite for a Graphiti graph" || ok "install.sh does not recommend engram-graph-to-sqlite for a Graphiti graph"
mkdir -p "$T/nat/home/.claude"; printf 'backend: claude\ngraph:\n  backend: native\n' > "$T/nat/home/.claude/engram.yaml"
run_install nat ENGRAM_RUST_BUILD=skip --
grep -q 'engram-graph-to-sqlite' "$T/nat/out" && ok "install.sh keeps the copy-tool advice for a native graph" || bad "no native advice: $(grep -i warn "$T/nat/out")"

echo "── test_install_rust_build: $([[ $fails -eq 0 ]] && echo PASS || echo "FAIL ($fails)") ──"
exit $((fails > 0))
