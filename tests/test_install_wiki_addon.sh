#!/usr/bin/env bash
# test_install_wiki_addon.sh — install.sh and the wiki add-on (phase 5 design §4, D6/D7): the
# wiki footprint follows addons.wiki, and --silverbullet is refused while the wiki is off.
#
#   * the selection is read from the BUILT engram-app (its config.wiki block); only without a
#     binary does bin/engram_addons.py answer. Both are run over the shared fixture's
#     wiki_cases (the yes / on / off rows included) and print the same mode, raw, source,
#     tenants and problem. The stub engram-app computes its report with engram_addons.py, so
#     what the binary leg proves here is the installer's reading of the JSON shape; the real
#     binary is pinned to the same rows by crates/engram-app/tests/addons_list.rs.
#   * --silverbullet while the wiki is off exits 2 and places nothing;
#   * a fresh install with the wiki off places no engram-wiki-index; an existing copy is
#     refreshed and never deleted; with the wiki on it is installed;
#   * addons.wiki no longer trips the unknown-keys stop (a mistyped key still does);
#   * `true` without a vault warns; no request to a /collections endpoint is ever made.
#
# Everything the installer could reach is a stub on a HERMETIC PATH (docker, curl, cargo, uv,
# claude, hermes, systemctl all log their arguments); HOME, CLAUDE_CONFIG_DIR, HERMES_HOME and
# ENGRAM_CLAUDE_HOME are sandboxed per scenario. No vault is read or written, no port is
# opened, and nothing touches the live ~/.claude, Qdrant, Neo4j or a SilverBullet container.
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
# engram-app: what `cargo build` leaves in target/release/engram-app. It answers
# `addons list --json --config <cfg>` with the report shape of crates/engram-app/src/
# addons_cmd.rs (graph block, wiki block with the per-tenant map, unknown_keys), computed
# with engram_addons.py. Keys under addons: other than graph and wiki are "unknown".
cat > "$T/engram-app.py" <<'PY'
import json, os, sys
import yaml
sys.path.insert(0, os.environ["STUB_REPO"] + "/bin")
import engram_addons as a
argv = sys.argv[1:]
if argv[:3] != ["addons", "list", "--json"] or argv[3] != "--config":
    sys.exit(2)
path = argv[4]
rows = [{"kind": "graph", "name": "sqlite", "feature": None, "compiled": True},
        {"kind": "graph", "name": "neo4j", "feature": None, "compiled": False},
        {"kind": "graph", "name": "graphiti", "feature": "graphiti", "compiled": False},
        {"kind": "wiki", "name": "vault", "feature": None, "compiled": True}]
try:
    cfg = yaml.safe_load(open(path)) or {}
except OSError:
    print(json.dumps({"addons": rows, "config": {"path": path, "loaded": False,
        "error": "cannot read the config", "graph": None, "wiki": None, "unknown_keys": []}}))
    sys.exit(0)
err = a.config_error(cfg)
if err:
    print(json.dumps({"addons": rows, "config": {"path": path, "loaded": False, "error": err,
        "graph": None, "wiki": None, "unknown_keys": []}}))
    sys.exit(0)
on = a.wiki_tenants(cfg)
tenants = cfg.get("tenants") if isinstance(cfg.get("tenants"), dict) else {}
addons = cfg.get("addons") if isinstance(cfg.get("addons"), dict) else {}
unknown = sorted(k for k in addons if k not in ("graph", "wiki")) + os.environ.get("STUB_UNKNOWN_KEYS", "").split()
print(json.dumps({"addons": rows, "config": {"path": path, "loaded": True, "error": None,
    "graph": {"addon": a.graph_addon(cfg, {}), "raw": a.graph_raw(cfg, {}),
              "source": a.graph_source(cfg, {}), "ignored_graph_backend": None},
    "wiki": {"mode": a.wiki_mode(cfg), "raw": a.wiki_raw(cfg), "source": a.wiki_source(cfg),
             "effective": bool(on), "tenants": {str(n): str(n) in on for n in tenants},
             "problem": a.wiki_problem(cfg)},
    "unknown_keys": unknown}}))
PY
printf '#!/usr/bin/env bash\necho "$*" >> "${STUBAPP_LOG:-/dev/null}"\nexec python3 "%s" "$@"\n' "$T/engram-app.py" > "$T/engram-app.sh"
cat > "$STUBS/cargo" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${CARGO_LOG:?}"
out="${CARGO_TARGET_DIR:?}/release"; mkdir -p "$out"
for b in engram-graph-copy engram-graph-query engram-graph-to-sqlite engram-index engram-lifecycle engram-mcp \
         engram-native-graph-sync engram-recall engram-recall-hook engram-wiki-index; do
  printf 'BUILT\n' > "$out/$b"; chmod 755 "$out/$b"
done
cp "$STUB_APP_SH" "$out/engram-app"; chmod 755 "$out/engram-app"
exit 0
STUB
cat > "$STUBS/docker" <<'STUB'
#!/usr/bin/env bash
echo "docker $*" >> "${TOOL_LOG:?}"
case "$1" in inspect) echo unless-stopped;; esac
exit 0
STUB
cat > "$STUBS/curl" <<'STUB'
#!/usr/bin/env bash
echo "curl $*" >> "${CURL_LOG:?}"
exit 22
STUB
for t in uv claude hermes systemctl; do
    printf '#!/usr/bin/env bash\necho "%s $*" >> "${TOOL_LOG:?}"\nexit 0\n' "$t" > "$STUBS/$t"
done
chmod 755 "$STUBS"/*

bin_for() {
    local d="$T/bin-all" t p
    [[ -d "$d" ]] && { printf '%s' "$d"; return; }
    mkdir -p "$d"
    for t in bash env awk sed grep egrep install cmp mkdir cp mv rm cat tr head tail od openssl \
             date mktemp find sort uniq wc dirname basename ls chmod touch sleep readlink id \
             jq tee diff stat cut xargs sha256sum ln printf true false; do
        p="$(command -v "$t" 2>/dev/null)" && [[ -x "$p" ]] && ln -sf "$p" "$d/$t"
    done
    ln -sf "$PYREAL" "$d/python3"
    for t in "$STUBS"/*; do ln -sf "$t" "$d/$(basename "$t")"; done
    printf '%s' "$d"
}
export STUB_REPO="$REPO" STUB_APP_SH="$T/engram-app.sh"

# ── the runner ───────────────────────────────────────────────────────────────
# run_i <name> [ENV=VALUE ...] -- <install.sh args>
# Output: $T/<name>/{home,target,out,cargo.log,tools.log,curl.log,rc}.
run_i() {
    local name="$1"; shift
    local d="$T/$name"; mkdir -p "$d/home" "$d/target" "$d/traefik"
    local envs=()
    while [[ "$1" != -- ]]; do envs+=("${1//@D@/$d}"); shift; done; shift
    : > "$d/cargo.log"; : >> "$d/tools.log"; : >> "$d/curl.log"
    env -i HOME="$d/home" ENGRAM_CLAUDE_HOME="$d/home/.claude" CODEX_HOME="$d/home/.codex" \
        HERMES_HOME="$d/home/.hermes" ENGRAM_SYSTEMD_SYSTEM_DIR="$d/systemd" \
        CARGO_LOG="$d/cargo.log" CARGO_TARGET_DIR="$d/target" TOOL_LOG="$d/tools.log" \
        CURL_LOG="$d/curl.log" STUBAPP_LOG="$d/stubapp.log" TRAEFIK_DYNAMIC_DIR="$d/traefik" \
        STUB_REPO="$REPO" STUB_APP_SH="$T/engram-app.sh" \
        TMPDIR="$T" PATH="$(bin_for)" "${envs[@]}" \
        "$REPO/install.sh" --no-vector --no-codex --no-hermes --no-opencode \
        --daemon none --backend claude --storage local --yes "$@" >"$d/out" 2>&1
    echo $? > "$d/rc"
    return "$(cat "$d/rc")"
}
rc()    { cat "$T/$1/rc"; }
cl()    { printf '%s/%s/home/.claude' "$T" "$1"; }
out()   { cat "$T/$1/out"; }
cfg() {   # cfg <name> <yaml text>: a pre-existing engram.yaml
    mkdir -p "$(cl "$1")"; printf '%s\n' "$2" > "$(cl "$1")/engram.yaml"
}
tree_sum() { (cd "$1" 2>/dev/null && find . -type f -o -type l | sort | xargs -r sha256sum) 2>/dev/null; }
VAULT_CFG=$'backend: claude\ntenants:\n  homelab:\n    slugs: [h]\n    vault: /vaults/homelab'
no_collections() { ! grep -q '/collections' "$T/$1/curl.log" "$T/$1/tools.log" 2>/dev/null; }

# ── 0. the selection, both authorities, every fixture row ────────────────────
# Source read_wiki_selection (and nothing else) out of install.sh, then run it over the
# fixture's wiki_cases with the engram_addons.py fallback (RUST_BUILT=0) and with the stub
# binary (RUST_BUILT=1). Both must print what the fixture expects, `raw` included.
eval "$(sed -n '/^read_wiki_selection(){/,/^}/p' "$REPO/install.sh")"
mkdir -p "$T/rel"; cp "$T/engram-app.sh" "$T/rel/engram-app"; chmod 755 "$T/rel/engram-app"
mkdir -p "$T/cases"
python3 - "$FIX" "$T/cases" <<'PY'
import json, sys
cases = json.load(open(sys.argv[1]))["wiki_cases"]
index = []
for i, c in enumerate(cases):
    open("%s/%02d.yaml" % (sys.argv[2], i), "w").write(c["yaml"])
    index.append("\x1f".join([
        "%02d" % i, c["name"], c["expected_raw"], c["expected_mode"] or "", c["expected_source"],
        " ".join(c["expected_tenants"]), c["expected_problem"] or ""]))
open(sys.argv[2] + "/index.tsv", "w").write("\n".join(index) + "\n")
PY
n_rows=0; bad_rows=0
while IFS=$'\x1f' read -r id name e_raw e_mode e_source e_tenants e_problem; do
    n_rows=$((n_rows + 1))
    for leg in python binary; do
        if [[ "$leg" == python ]]; then RUST_BUILT=0; else RUST_BUILT=1; fi
        RUST_OUT="$T/rel"
        read_wiki_selection "$T/cases/$id.yaml" || { bad "[$leg] $name: no authority answered"; bad_rows=$((bad_rows + 1)); continue; }
        want_via=engram_addons.py; [[ "$leg" == binary ]] && want_via=engram-app
        e_on=0; [[ -n "$e_tenants" ]] && e_on=1
        got="$WSEL_STATE|$WSEL_MODE|$WSEL_RAW|$WSEL_SOURCE|$WSEL_ON|$WSEL_TENANTS|$WSEL_PROBLEM|$WSEL_VIA"
        want="loaded|$e_mode|$e_raw|$e_source|$e_on|$e_tenants|$e_problem|$want_via"
        if [[ "$got" != "$want" ]]; then
            bad "[$leg] $name: got '$got', want '$want'"; bad_rows=$((bad_rows + 1))
        fi
    done
done < "$T/cases/index.tsv"
(( bad_rows == 0 )) && ok "all $n_rows wiki_cases rows read identically through engram-app and engram_addons.py (yes/on/off rows give true/true/false)"
for word in yes on off; do
    grep -q "wiki: $word}" "$FIX" && ok "the fixture has an unquoted '$word' row" || bad "the fixture lost its '$word' row"
done
# a fresh install: no config -> auto, no tenants, off, answered by nobody
RUST_BUILT=0
read_wiki_selection "$T/no-such.yaml"
[[ "$WSEL_VIA|$WSEL_MODE|$WSEL_RAW|$WSEL_ON|$WSEL_TENANTS" == "none|auto|auto|0|" ]] \
    && ok "no engram.yaml reads as auto, no tenant, off" || bad "fresh read: $WSEL_VIA|$WSEL_MODE|$WSEL_RAW|$WSEL_ON|$WSEL_TENANTS"
# a config that does not load: the wiki is off whatever else it says
printf 'addons: sqlite\ntenants:\n  h:\n    slugs: [h]\n    vault: /v/h\n' > "$T/unload.yaml"
RUST_BUILT=1; read_wiki_selection "$T/unload.yaml"; b="$WSEL_STATE|$WSEL_ON|$WSEL_TENANTS|$WSEL_VIA"
RUST_BUILT=0; read_wiki_selection "$T/unload.yaml"; p="$WSEL_STATE|$WSEL_ON|$WSEL_TENANTS|$WSEL_VIA"
[[ "$b" == "error|0||engram-app" && "$p" == "error|0||engram_addons.py" && -n "$WSEL_ERROR" ]] \
    && ok "an unloadable config serves no wiki through either authority" || bad "unloadable: '$b' '$p'"

# ── 1. a fresh install with the wiki off ──────────────────────────────────────
run_i f1 -- && ok "fresh install succeeds" || bad "fresh install failed: $(tail -5 "$T/f1/out")"
[[ -x "$(cl f1)/rust/engram-mcp" && -x "$(cl f1)/rust/engram-app" ]] \
    && ok "fresh: the other Rust binaries are installed" || bad "fresh install placed no Rust binaries"
[[ ! -e "$(cl f1)/rust/engram-wiki-index" ]] \
    && ok "fresh, wiki off: no engram-wiki-index is installed" || bad "fresh off install placed engram-wiki-index"
grep -q 'wiki: off' "$T/f1/out" && ok "the summary says: wiki: off" || bad "no 'wiki: off' summary: $(grep wiki "$T/f1/out")"
no_collections f1 && ok "fresh: no /collections request is made" || bad "fresh install called a /collections endpoint"
[[ ! -s "$T/f1/curl.log" ]] && ok "fresh: curl is never called" || bad "curl called: $(cat "$T/f1/curl.log")"

# ── 2. --silverbullet while the wiki is off: exit 2, nothing placed ───────────
run_i s1 -- --silverbullet
[[ "$(rc s1)" == 2 ]] && ok "fresh --silverbullet exits 2" || bad "fresh --silverbullet exit: $(rc s1)"
grep -q -- '--silverbullet, but the wiki add-on is off' "$T/s1/out" && grep -q 'Nothing was installed or changed' "$T/s1/out" \
    && ok "the refusal says what is off and that nothing changed" || bad "refusal text: $(tail -4 "$T/s1/out")"
grep -q 'Give a tenant a `vault:`' "$T/s1/out" && ok "the refusal says how to turn the wiki on" || bad "refusal lacks the remedy"
[[ ! -e "$(cl s1)" && ! -e "$T/s1/home/.config" ]] \
    && ok "fresh refusal: no engram home, no SilverBullet env file" || bad "refusal placed files: $(find "$T/s1/home" | head)"
[[ ! -s "$T/s1/tools.log" ]] && ok "fresh refusal: docker is not called" || bad "refusal ran tools: $(cat "$T/s1/tools.log")"

cfg s2 $'backend: claude\naddons:\n  wiki: false\ntenants:\n  homelab:\n    slugs: [h]\n    vault: /vaults/homelab'
mkdir -p "$(cl s2)/rust" "$T/s2/home/.config/engram"
printf 'OLD\n' > "$(cl s2)/rust/engram-wiki-index"; printf 'SB_USER_HOMELAB=admin:x\n' > "$T/s2/home/.config/engram/silverbullet.env"
before="$(tree_sum "$T/s2/home")"
run_i s2 -- --silverbullet
[[ "$(rc s2)" == 2 ]] && ok "addons.wiki: false with a vault: --silverbullet exits 2" || bad "false --silverbullet exit: $(rc s2)"
grep -q 'addons.wiki is false' "$T/s2/out" && ok "the refusal names addons.wiki: false" || bad "refusal reason: $(tail -3 "$T/s2/out")"
[[ "$(tree_sum "$T/s2/home")" == "$before" ]] \
    && ok "the refused install leaves the tree byte-identical (copy, config and env file untouched)" || bad "the refused install changed files"
[[ ! -s "$T/s2/tools.log" ]] && ok "the refused install runs no docker" || bad "refusal ran tools: $(cat "$T/s2/tools.log")"

cfg s3 $'backend: claude\naddons:\n  wiki: auto\ntenants:\n  smoke:\n    slugs: [s]'
run_i s3 -- --silverbullet
[[ "$(rc s3)" == 2 ]] && grep -q 'no tenant declares a vault' "$T/s3/out" \
    && ok "auto with no vault: --silverbullet exits 2, no tenant declares a vault" || bad "auto/no vault: rc=$(rc s3) $(tail -3 "$T/s3/out")"
cfg s4 $'backend: claude\naddons:\n  wiki: maybe\ntenants:\n  homelab:\n    slugs: [h]\n    vault: /vaults/homelab'
run_i s4 -- --silverbullet
[[ "$(rc s4)" == 2 ]] && grep -q "unrecognised value 'maybe'" "$T/s4/out" \
    && ok "an unknown value: --silverbullet exits 2 with the problem text" || bad "unknown value: rc=$(rc s4) $(tail -3 "$T/s4/out")"
cfg s5 $'addons: sqlite\ntenants:\n  homelab:\n    slugs: [h]\n    vault: /vaults/homelab'
run_i s5 -- --silverbullet
[[ "$(rc s5)" == 2 ]] && grep -q 'does not load' "$T/s5/out" \
    && ok "a config that does not load: --silverbullet exits 2, naming the load error" || bad "unloadable: rc=$(rc s5) $(tail -3 "$T/s5/out")"
run_i s6 ENGRAM_RUST_BUILD=skip -- --silverbullet
[[ "$(rc s6)" == 2 && ! -e "$(cl s6)" ]] \
    && ok "without a binary (engram_addons.py answers) the fresh refusal is the same" || bad "skip-build refusal: rc=$(rc s6)"

# ── 3. engram-wiki-index: fresh off none, existing refreshed, on installed ────
cfg w1 $'backend: claude\naddons:\n  wiki: false\ntenants:\n  homelab:\n    slugs: [h]\n    vault: /vaults/homelab'
run_i w1 -- && ok "off config installs" || bad "off install failed: $(tail -4 "$T/w1/out")"
[[ ! -e "$(cl w1)/rust/engram-wiki-index" ]] && ok "wiki off, no copy before: none is installed" || bad "off install placed engram-wiki-index"
grep -q 'wiki: off (addons.wiki is false)' "$T/w1/out" && ok "the summary names why it is off" || bad "summary: $(grep 'wiki:' "$T/w1/out")"
no_collections w1 && ok "off: no /collections request" || bad "off install called /collections"
[[ -z "$(grep -E '^docker' "$T/w1/tools.log")" ]] && ok "off: docker is not called" || bad "off install called docker: $(cat "$T/w1/tools.log")"

cfg w2 $'backend: claude\naddons:\n  wiki: false\ntenants:\n  homelab:\n    slugs: [h]\n    vault: /vaults/homelab'
mkdir -p "$(cl w2)/rust"; printf 'OLD\n' > "$(cl w2)/rust/engram-wiki-index"; chmod 755 "$(cl w2)/rust/engram-wiki-index"
run_i w2 -- && ok "off install over an existing copy succeeds" || bad "install failed: $(tail -4 "$T/w2/out")"
[[ "$(cat "$(cl w2)/rust/engram-wiki-index" 2>/dev/null)" == BUILT ]] \
    && ok "wiki off, existing copy: refreshed, not deleted" || bad "existing copy: $(cat "$(cl w2)/rust/engram-wiki-index" 2>&1)"

cfg w3 "$VAULT_CFG"
run_i w3 -- && ok "auto with a vault installs" || bad "on install failed: $(tail -4 "$T/w3/out")"
[[ "$(cat "$(cl w3)/rust/engram-wiki-index" 2>/dev/null)" == BUILT ]] && ok "wiki on: engram-wiki-index is installed" || bad "on install lacks engram-wiki-index"
grep -q 'wiki: on for 1 tenant(s): homelab' "$T/w3/out" && ok "the summary says: wiki: on for 1 tenant(s)" || bad "summary: $(grep 'wiki:' "$T/w3/out")"
no_collections w3 && ok "on: the installer still makes no /collections request (only the daemon indexes)" || bad "on install called /collections"
[[ -z "$(grep -E '^docker' "$T/w3/tools.log")" ]] && ok "on without --silverbullet: docker is not called" || bad "docker called: $(cat "$T/w3/tools.log")"

cfg w4 $'backend: claude\naddons: {wiki: yes}\ntenants:\n  homelab:\n    slugs: [h]\n    vault: /vaults/homelab'
run_i w4 -- && [[ -x "$(cl w4)/rust/engram-wiki-index" ]] \
    && ok "an unquoted yes is on: engram-wiki-index is installed" || bad "yes row: rc=$(rc w4)"
cfg w5 $'backend: claude\naddons: {wiki: off}\ntenants:\n  homelab:\n    slugs: [h]\n    vault: /vaults/homelab'
run_i w5 -- && [[ ! -e "$(cl w5)/rust/engram-wiki-index" ]] \
    && ok "an unquoted off is off: no engram-wiki-index" || bad "off row: rc=$(rc w5)"
cfg w6 $'backend: claude\naddons: {wiki: on}\ntenants:\n  homelab:\n    slugs: [h]\n    vault: /vaults/homelab'
run_i w6 ENGRAM_RUST_BUILD=skip -- && grep -q 'wiki: on for 1 tenant(s): homelab' "$T/w6/out" \
    && ok "an unquoted on is on through the engram_addons.py fallback (no build)" || bad "on row, no build: rc=$(rc w6) $(grep 'wiki:' "$T/w6/out")"
[[ ! -e "$(cl w6)/rust" ]] && ok "no build: no Rust binary is placed or removed" || bad "no-build install touched rust/"

# ── 4. addons.wiki is a known key; a mistyped one still stops the install ─────
cfg k1 $'backend: claude\naddons:\n  graph: sqlite\n  wiki: auto'
run_i k1 -- && ok "addons.wiki does not trip the unknown-keys stop" || bad "known key refused: $(tail -4 "$T/k1/out")"
cfg k2 $'backend: claude\naddons:\n  graph: sqlite\n  wikk: auto'
run_i k2 -- ; [[ "$(rc k2)" == 1 ]] && grep -q 'keys under addons: that this engram does not know (wikk)' "$T/k2/out" \
    && ok "a mistyped addons key (wikk) still stops the install, naming it" || bad "unknown key control: rc=$(rc k2) $(tail -3 "$T/k2/out")"

# ── 5. true without a vault warns, never stops ────────────────────────────────
cfg p1 $'backend: claude\naddons:\n  wiki: true\ntenants:\n  smoke:\n    slugs: [s]'
run_i p1 -- && ok "true without a vault installs" || bad "install failed: $(tail -4 "$T/p1/out")"
grep -q 'addons.wiki is true but no tenant declares a vault' "$T/p1/out" && ok "true without a vault warns" || bad "no warning: $(grep -i wiki "$T/p1/out")"
[[ ! -e "$(cl p1)/rust/engram-wiki-index" ]] && ok "true without a vault: nothing is on, so no engram-wiki-index on a fresh copy" || bad "placed engram-wiki-index"
cfg p2 $'backend: claude\naddons:\n  wiki: maybe'
run_i p2 -- && grep -q "unrecognised value 'maybe'" "$T/p2/out" && ok "an unknown value warns and the install continues, wiki off" || bad "unknown value: rc=$(rc p2) $(grep -i wiki "$T/p2/out")"

# ── 6. --silverbullet with the wiki on: the tenants come from the selection ───
cfg v1 $'backend: claude\ntenants:\n  homelab:\n    slugs: [h]\n    vault: /vaults/homelab\n  clinic:\n    slugs: [m]\n    vault: /vaults/clinic\n  smoke:\n    slugs: [s]'
run_i v1 -- --silverbullet && ok "--silverbullet with the wiki on succeeds" || bad "on --silverbullet failed: $(tail -6 "$T/v1/out")"
grep -qE '^docker compose .* up -d wiki-homelab$' "$T/v1/tools.log" \
    && ok "SilverBullet is brought up for the tenant with a vault the compose file serves" || bad "no compose up for wiki-homelab: $(cat "$T/v1/tools.log")"
grep -q "tenant 'clinic' has no service" "$T/v1/out" && ok "a vaulted tenant the compose file lacks is skipped with a warning" || bad "clinic not skipped: $(grep -i clinic "$T/v1/out")"
grep -q 'wiki-smoke\|wiki-clinic' "$T/v1/tools.log" && bad "a tenant without a service (or vault) was started: $(cat "$T/v1/tools.log")" || ok "no service for the tenant without a vault"
[[ -f "$T/v1/traefik/silverbullet.yml" ]] && grep -q 'sb-homelab' "$T/v1/traefik/silverbullet.yml" \
    && ok "the Traefik route file is written for homelab only" || bad "no route file"
no_collections v1 && ok "--silverbullet makes no /collections request" || bad "--silverbullet called /collections"
cfg v2 $'backend: claude\naddons:\n  wiki: true\ntenants:\n  homelab:\n    slugs: [h]\n    vault: /vaults/homelab'
run_i v2 ENGRAM_RUST_BUILD=skip -- --silverbullet && grep -qE '^docker compose .* up -d wiki-homelab$' "$T/v2/tools.log" \
    && ok "--silverbullet with the wiki on works through the engram_addons.py fallback" || bad "fallback silverbullet: rc=$(rc v2)"

# ── 7. switching the wiki off deletes nothing ─────────────────────────────────
cfg d1 $'backend: claude\naddons:\n  wiki: false\ntenants:\n  homelab:\n    slugs: [h]\n    vault: /vaults/homelab'
mkdir -p "$T/d1/home/.config/engram" "$T/d1/traefik"
printf 'SB_USER_HOMELAB=admin:keep\n' > "$T/d1/home/.config/engram/silverbullet.env"
printf 'http: {}\n' > "$T/d1/traefik/silverbullet.yml"
run_i d1 -- && ok "an off install over an existing SilverBullet footprint succeeds" || bad "d1 failed: $(tail -4 "$T/d1/out")"
[[ "$(cat "$T/d1/home/.config/engram/silverbullet.env")" == 'SB_USER_HOMELAB=admin:keep' && -f "$T/d1/traefik/silverbullet.yml" ]] \
    && ok "off: silverbullet.env and the Traefik route file are kept" || bad "off install removed a SilverBullet file"
! grep -E '^docker .*(down|stop|rm )' "$T/d1/tools.log" >/dev/null && ok "off: no container is stopped or removed" || bad "docker stop/down: $(cat "$T/d1/tools.log")"

# ── 8. --help documents the refusal ───────────────────────────────────────────
help="$("$REPO/install.sh" --help 2>&1)"
[[ "$help" == *"--silverbullet"* && "$help" == *"exits 2"* && "$help" == *"engram-wiki-index"* ]] \
    && ok "--help documents the --silverbullet refusal" || bad "--help lacks the refusal"

[[ $fails -eq 0 ]] && echo "all wiki install checks passed" || { echo "$fails check(s) failed"; exit 1; }
