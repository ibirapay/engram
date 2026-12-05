#!/usr/bin/env bash
# install.sh — install engram into ~/.claude. Idempotent + re-runnable.
#
# Interactive by default; non-interactive with flags:
#   --backend ollama|claude     --tier cpu|small|medium|large   --ollama-host URL
#   --storage local|github      --repo owner/name (implies github)
#   --daemon none|systemd|docker
#   --graph | --no-graph        (accepted and ignored: the graph is a SQLite file, nothing to build)
#   --graph-addon sqlite|neo4j|graphiti
#                               (FRESH install only: writes addons.graph into the new engram.yaml.
#                                An existing engram.yaml is never edited: if it selects another
#                                add-on this exits 2 and changes nothing. graphiti builds the
#                                binaries with the `graphiti` feature and installs the Python
#                                writer, its uv venv, Neo4j (docker compose) and the engram-graph
#                                MCP server. Same as ENGRAM_GRAPH_ADDON)
#   --vector | --no-vector      (turn the vector index on. With the Qdrant store (the default): build
#                                the vector venv + register the MCP server. With addons.vector:
#                                sqlite: build and register nothing, start no Qdrant, and seed the
#                                embedded store with engram-index. --no-vector never touches either)
#   --vector-addon qdrant|sqlite
#                               (FRESH install only, like --graph-addon: writes addons.vector into the
#                                new engram.yaml. sqlite is the embedded store (no Qdrant, no Docker).
#                                An existing engram.yaml is never edited: if it selects the other
#                                store this exits 2 and changes nothing. Same as ENGRAM_VECTOR_ADDON)
#   --silverbullet | --no-silverbullet
#                               (a SilverBullet editor per vault; needs the wiki add-on ON: a
#                                tenant with a `vault:` and addons.wiki auto or true. While it is
#                                off this exits 2 and places nothing. The installer never removes
#                                a vault, a wiki collection, a running editor, silverbullet.env, a
#                                Traefik route or an installed engram-wiki-index when the wiki is
#                                switched off; a fresh install with the wiki off does not install
#                                engram-wiki-index)
#   --hermes | --no-hermes      (also register the MCP servers with hermes; default: auto)
#   --opencode | --no-opencode  (recall plugin + MCP server for opencode; default: auto)
#   --codex | --no-codex        (also wire the Codex CLI: MCP, recall hook, AGENTS.md; default: auto)
#   --no-start-services         (do NOT `docker compose up` a dependency (Neo4j); just print how)
#   --embed-onnx | --no-embed-onnx
#                               (also build + install engram-embed, the local ONNX embedding
#                                server. Off on a fresh install: it needs a prebuilt onnxruntime
#                                that wants glibc 2.38. An installed ~/.claude/rust/engram-embed
#                                keeps it on, so an upgrade does not drop it; --no-embed-onnx
#                                overrides that. Same as ENGRAM_EMBED_ONNX=yes|no)
#   --yes                       (accept defaults, no prompts)
#
# Environment: ENGRAM_PYTHON=/path/to/python3   (default: python3 on PATH; must be 3.10+,
#   checked before anything is built or placed; also what the daemon unit runs)
# ENGRAM_RUST_BUILD=require|best-effort|skip   (default require)
#   The Rust binaries are built BEFORE any file is placed; require stops the install
#   (nothing changed on disk) when the build fails. best-effort warns and keeps the
#   installed binaries; skip never runs cargo (tests, emergencies). A missing cargo is
#   always only a warning.
#   The built engram-app picks the Cargo features: when the config selects an add-on whose
#   registry row names a feature that the first build lacks (graphiti, neo4j), it is built once
#   more with it. Hard stops of the graphiti footprint (venv, uv, .env, config home) are
#   raised before any file is placed; best-effort turns them into warnings.
#
# What it does: copies the engine into ~/.claude, writes engram.yaml, merges the
# Stop/SessionStart hooks into settings.json, optionally builds the graph venv +
# registers the recall MCP server, seeds synthetic examples (only if the store is
# empty), and sets up the chosen daemon. Apply-gates ship OFF (dry-run).
set -eo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CLAUDE="${ENGRAM_CLAUDE_HOME:-$HOME/.claude}"
SETTINGS="$CLAUDE/settings.json"

BACKEND=""; TIER="small"; OLLAMA_HOST="http://localhost:11434"
STORAGE="local"; REPO_REMOTE=""; DAEMON="none"; YES=0; WANT_GRAPH="auto"; WANT_VECTOR="auto"
WANT_HERMES="auto"   # auto = register only if the hermes CLI is on PATH
WANT_OPENCODE="auto" # auto = register only if the opencode CLI is on PATH
WANT_CODEX="auto"    # auto = wire Codex only if the codex CLI is on PATH
WANT_BACKUP="no"     # off unless asked: backups need an operator-provided bucket
WANT_SILVERBULLET="no"  # off unless asked: stands up a web editor per vault
WANT_WEB_AUTH="no"      # off unless asked: one web credential for atlas + SilverBullet
START_SERVICES="yes" # bring Qdrant UP (it was only ever printed as a hint)
# engram-embed (the local ONNX server) is built only on request; see embed_wants_onnx.
WANT_EMBED_ONNX="${ENGRAM_EMBED_ONNX:-auto}"   # yes | no | auto (auto = keep an installed copy)
RUST_BUILD_MODE="${ENGRAM_RUST_BUILD:-require}"  # require | best-effort | skip
GRAPH_ADDON_FLAG="${ENGRAM_GRAPH_ADDON:-}"       # sqlite | neo4j | graphiti (fresh installs only)
VECTOR_ADDON_FLAG="${ENGRAM_VECTOR_ADDON:-}"     # qdrant | sqlite (fresh installs only)
# The graphiti add-on's footprint, the same relative path in the repo and in the engram home.
# The installer cannot ask a binary for them (it must work with ENGRAM_RUST_BUILD=skip or no
# cargo), so they are constants, pinned to the registry row by tests/test_install_graph_addon.sh
# (tests/fixtures/addon_aliases.json: graphiti_footprint).
GRAPHITI_VENV_DIR="graph/venv"
GRAPHITI_REQUIREMENTS="graph/requirements.txt"
GRAPHITI_COMPOSE_FILE="graph/docker-compose.yml"

while [[ $# -gt 0 ]]; do case "$1" in
  --backend) BACKEND="$2"; shift 2;;
  --tier) TIER="$2"; shift 2;;
  --ollama-host) OLLAMA_HOST="$2"; shift 2;;
  --storage) STORAGE="$2"; shift 2;;
  --repo) REPO_REMOTE="$2"; STORAGE="github"; shift 2;;
  --daemon) DAEMON="$2"; shift 2;;
  --graph) WANT_GRAPH="yes"; shift;;
  --no-graph) WANT_GRAPH="no"; shift;;
  --graph-addon) GRAPH_ADDON_FLAG="$2"; shift 2;;
  --vector-addon) VECTOR_ADDON_FLAG="$2"; shift 2;;
  --vector) WANT_VECTOR="yes"; shift;;
  --no-vector) WANT_VECTOR="no"; shift;;
  --backup) WANT_BACKUP="yes"; shift;;
  --no-backup) WANT_BACKUP="no"; shift;;
  --silverbullet) WANT_SILVERBULLET="yes"; shift;;
  --no-silverbullet) WANT_SILVERBULLET="no"; shift;;
  --web-auth) WANT_WEB_AUTH="yes"; shift;;
  --no-web-auth) WANT_WEB_AUTH="no"; shift;;
  --hermes) WANT_HERMES="yes"; shift;;
  --no-hermes) WANT_HERMES="no"; shift;;
  --opencode) WANT_OPENCODE="yes"; shift;;
  --no-opencode) WANT_OPENCODE="no"; shift;;
  --codex) WANT_CODEX="yes"; shift;;
  --no-codex) WANT_CODEX="no"; shift;;
  --start-services) START_SERVICES="yes"; shift;;
  --no-start-services) START_SERVICES="no"; shift;;
  --embed-onnx) WANT_EMBED_ONNX="yes"; shift;;
  --no-embed-onnx) WANT_EMBED_ONNX="no"; shift;;
  --yes|-y) YES=1; shift;;
  # A reader that stops early (`--help | grep -q`) must not turn the help into exit 141.
  -h|--help) trap '' PIPE; sed -n '2,/^set -eo/{/^set -eo/!p;}' "$0" 2>/dev/null || true; exit 0;;
  *) echo "unknown arg: $1" >&2; exit 2;;
esac; done
case "$WANT_EMBED_ONNX" in
  yes|true|1) WANT_EMBED_ONNX=yes;;
  no|false|0) WANT_EMBED_ONNX=no;;
  auto|"") WANT_EMBED_ONNX=auto;;
  *) echo "ENGRAM_EMBED_ONNX must be yes, no or unset (got '$WANT_EMBED_ONNX')" >&2; exit 2;;
esac
case "$GRAPH_ADDON_FLAG" in
  ""|sqlite|neo4j|graphiti) ;;
  *) echo "--graph-addon / ENGRAM_GRAPH_ADDON must be sqlite, neo4j or graphiti (got '$GRAPH_ADDON_FLAG')" >&2; exit 2;;
esac
case "$VECTOR_ADDON_FLAG" in
  ""|qdrant|sqlite) ;;
  *) echo "--vector-addon / ENGRAM_VECTOR_ADDON must be qdrant or sqlite (got '$VECTOR_ADDON_FLAG')" >&2; exit 2;;
esac
case "$RUST_BUILD_MODE" in
  require|best-effort|skip) ;;
  *) echo "ENGRAM_RUST_BUILD must be require, best-effort or skip (got '$RUST_BUILD_MODE')" >&2; exit 2;;
esac

# ---- the Python interpreter (checked before anything is built or placed) ----
# The engine needs Python 3.10+ (3.12 recommended). ENGRAM_PYTHON names the interpreter
# (e.g. /usr/bin/python3.12 on a host whose python3 is older); otherwise python3 on PATH.
# It runs every Python step below (the bare `python3` calls go through the function) and
# is what the daemon unit's ExecStart is written with. update.sh passes the daemon unit's
# current interpreter here when ENGRAM_PYTHON is unset.
PY="${ENGRAM_PYTHON:-python3}"
PY_PATH="$(command -v -- "$PY" 2>/dev/null || true)"
if [[ -z "$PY_PATH" ]]; then
  echo "python3 required: '$PY' not found (set ENGRAM_PYTHON=/path/to/python3.12)" >&2; exit 1
fi
if ! "$PY_PATH" -c 'import sys; sys.exit(0 if sys.version_info >= (3, 10) else 1)' 2>/dev/null; then
  echo "Python 3.10 or newer required: $PY_PATH is $("$PY_PATH" -V 2>&1 || echo 'unusable'). Install python3.12 and re-run with ENGRAM_PYTHON=/path/to/python3.12" >&2
  exit 1
fi
PY="$PY_PATH"
python3() { "$PY" "$@"; }

say()  { printf '\033[1;36m[engram]\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m[engram] warning:\033[0m %s\n' "$*"; }
ask()  { local __v="$1" __p="$2" __d="$3" __a; if [[ "$YES" == 1 || ! -t 0 ]]; then printf -v "$__v" '%s' "${!__v:-$__d}"; return; fi; read -r -p "$__p [$__d]: " __a || true; printf -v "$__v" '%s' "${__a:-${!__v:-$__d}}"; }

# ---- Rust build (runs BEFORE any file is placed; see "build the Rust binaries" below) ----
# embed_wants_onnx — 0 when THIS install builds engram-embed (the local ONNX server).
# It needs a prebuilt onnxruntime that wants glibc 2.38, so it is built only on request
# (--embed-onnx / ENGRAM_EMBED_ONNX=yes) or when a copy is already installed, so an
# upgrade does not silently drop a server an operator may be running. --no-embed-onnx /
# ENGRAM_EMBED_ONNX=no forces it off. Nothing reads engram.yaml here: no config key says
# "uses the local ONNX server" (embed.provider: fastembed embeds in-process in Python).
embed_wants_onnx(){
  case "${WANT_EMBED_ONNX:-auto}" in
    yes) return 0;;
    no)  return 1;;
  esac
  [[ -e "$CLAUDE/rust/engram-embed" ]]
}

# rust_features — the Cargo feature list for this install, comma separated (empty = none).
# `--no-default-features` is always passed, so a feature is on only if it is named here.
# GRAPH_FEATURE is empty on the first build and is set by graph_preflight to the feature the
# selected graph add-on's registry row names (the built binary is the one authority).
rust_features(){
  local f=""
  embed_wants_onnx && f="embed-onnx"
  [[ -n "${GRAPH_FEATURE:-}" ]] && f="${f:+$f,}$GRAPH_FEATURE"
  printf '%s' "$f"
}

# build_rust — build every engram-app binary. The output goes to a log; on failure the
# tail is printed to stderr and the cargo exit status is returned.
build_rust(){
  local f args log rc=0
  f="$(rust_features)"
  args=(build --release -q -p engram-app --bins --no-default-features)
  [[ -n "$f" ]] && args+=(--features "$f")
  log="$(mktemp "${TMPDIR:-/tmp}/engram-rust-build.XXXXXX")"
  (cd "$REPO" && cargo "${args[@]}") >"$log" 2>&1 || rc=$?
  if [[ $rc -ne 0 ]]; then
    echo "---- last lines of the cargo output (cargo ${args[*]}) ----" >&2
    tail -n 40 "$log" >&2
  fi
  rm -f "$log"
  return "$rc"
}

# read_graph_selection <engram.yaml> — which graph add-on the config selects, as the engine
# itself resolves it (design §1.6/§9: there is NO shell parser for the selection). Sets
#   GSEL_STATE   loaded | error        (error: the engine refuses to load the file)
#   GSEL_ADDON   canonical add-on name, empty for a name this engram does not know
#   GSEL_RAW     the value as written, trimmed (aliases NOT resolved)
#   GSEL_SOURCE  addons | graph_backend | default   (env is never reported: see below)
#   GSEL_ERROR   why the file does not load (GSEL_STATE=error)
#   GSEL_VIA     what answered: engram-app | engram_addons.py
#   GSEL_FEATURE the Cargo feature the selected row names (empty: none, or unknown)
#   GSEL_COMPILED 1 | 0 = the row says this binary has the add-on; empty = nobody could say
#                 (the engram_addons.py fallback never can)
#   GSEL_UNKNOWN_KEYS  keys under `addons:` this binary does not know (engram-app only)
# and returns 1 when nothing could answer (the caller then says so; it never guesses).
#
# The installer builds Rust BEFORE placing files, so the answer comes from the freshly
# built binary: `engram-app addons list --json --config <cfg>`. Only when that binary is
# not available (cargo missing, ENGRAM_RUST_BUILD=skip, a failed best-effort build) does
# bin/engram_addons.py answer, the Python helper the daemon and Atlas use, which
# implements the same precedence, aliases and refusals (a shared fixture pins the two
# together). It needs PyYAML. ENGRAM_GRAPH_BACKEND is dropped from the environment on
# purpose: the installer's environment is not the service's.
read_graph_selection(){
  local cfg="$1" app="${RUST_OUT:-}/engram-app" out=""
  GSEL_STATE=""; GSEL_ADDON=""; GSEL_RAW=""; GSEL_SOURCE=""; GSEL_ERROR=""; GSEL_VIA=""
  GSEL_FEATURE=""; GSEL_COMPILED=""; GSEL_UNKNOWN_KEYS=""
  [[ -f "$cfg" ]] || return 1
  if [[ "${RUST_BUILT:-0}" == 1 && -x "$app" ]]; then
    if out="$(env -u ENGRAM_GRAPH_BACKEND "$app" addons list --json --config "$cfg" 2>/dev/null \
        | python3 -c 'import json, sys
doc = json.load(sys.stdin)
c = doc["config"]
g = c.get("graph") or {}
one = lambda v: " ".join(str(v or "").split())
rows = [r for r in (doc.get("addons") or [])
        if r.get("kind") == "graph" and g.get("addon") and r.get("name") == g.get("addon")]
print("loaded" if c["loaded"] else "error")
print(one(g.get("addon")))
print(one(g.get("raw")))
print(one(g.get("source")))
print(one(c.get("error")))
print(one(rows[0].get("feature")) if rows else "")
print(("1" if rows[0].get("compiled") else "0") if rows else "")
print(one(" ".join(str(k) for k in (c.get("unknown_keys") or []))))' 2>/dev/null)" && [[ -n "$out" ]]; then
      GSEL_VIA="engram-app"
    fi
  fi
  if [[ -z "$GSEL_VIA" ]]; then
    if out="$(python3 -c 'import sys, yaml; sys.path.insert(0, sys.argv[1]); import engram_addons as a
cfg = yaml.safe_load(open(sys.argv[2])) or {}
one = lambda v: " ".join(str(v or "").split())
err = a.config_error(cfg)
print("error" if err else "loaded")
print(one(a.graph_addon(cfg)))
print(one(a.graph_raw(cfg)))
print(one(a.graph_source(cfg)))
print(one(err))
print("")
print("")
print("")' "$REPO/bin" "$cfg" 2>/dev/null)" && [[ -n "$out" ]]; then
      GSEL_VIA="engram_addons.py"
    fi
  fi
  [[ -n "$GSEL_VIA" ]] || return 1
  {
    IFS= read -r GSEL_STATE; IFS= read -r GSEL_ADDON; IFS= read -r GSEL_RAW
    IFS= read -r GSEL_SOURCE; IFS= read -r GSEL_ERROR
    IFS= read -r GSEL_FEATURE; IFS= read -r GSEL_COMPILED; IFS= read -r GSEL_UNKNOWN_KEYS
  } <<<"$out"
  return 0
}

# read_graph_row <name> — a FRESH install has no engram.yaml yet, so --graph-addon <name>
# is asked about as a row: `engram-app addons list --json --config /nonexistent` still
# answers (the config failure is part of the report) and lists every registry row. Sets
# the same GSEL_* variables for that row (GSEL_SOURCE=flag). Without a usable built binary
# the row stays unknown (GSEL_VIA, GSEL_FEATURE and GSEL_COMPILED empty); the name itself
# was already validated by the flag parser. Returns 0 always.
read_graph_row(){
  local name="$1" app="${RUST_OUT:-}/engram-app" out=""
  GSEL_STATE="loaded"; GSEL_ADDON="$name"; GSEL_RAW="$name"; GSEL_SOURCE="flag"; GSEL_ERROR=""; GSEL_VIA=""
  GSEL_FEATURE=""; GSEL_COMPILED=""; GSEL_UNKNOWN_KEYS=""
  if [[ "${RUST_BUILT:-0}" == 1 && -x "$app" ]]; then
    if out="$(env -u ENGRAM_GRAPH_BACKEND "$app" addons list --json --config /nonexistent 2>/dev/null \
        | python3 -c 'import json, sys
rows = [r for r in (json.load(sys.stdin).get("addons") or [])
        if r.get("kind") == "graph" and r.get("name") == sys.argv[1]]
one = lambda v: " ".join(str(v or "").split())
print(one(rows[0].get("feature")) if rows else "")
print(("1" if rows[0].get("compiled") else "0") if rows else "")' "$name" 2>/dev/null)" && [[ -n "$out" ]]; then
      GSEL_VIA="engram-app"
      { IFS= read -r GSEL_FEATURE; IFS= read -r GSEL_COMPILED; } <<<"$out"
    fi
  fi
  return 0
}

# read_vector_selection <engram.yaml> — which vector add-on the config selects, from the same
# two authorities as read_graph_selection and in the same order (the built `engram-app addons
# list --json`, else bin/engram_addons.py); there is NO shell parser. Sets
#   VSEL_STATE   loaded | error     (error: the engine refuses to load the file)
#   VSEL_ADDON   qdrant | sqlite, empty for a name this engram does not know
#   VSEL_RAW     the value as written, trimmed (`qdrant` when nothing was written)
#   VSEL_ERROR   why the file does not load
#   VSEL_VIA     what answered: engram-app | engram_addons.py
# and returns 1 when nothing could answer. `vector_store.enabled` is not asked: this is the
# STORE, not whether there is a vector leg.
read_vector_selection(){
  local cfg="$1" app="${RUST_OUT:-}/engram-app" out=""
  VSEL_STATE=""; VSEL_ADDON=""; VSEL_RAW=""; VSEL_ERROR=""; VSEL_VIA=""
  [[ -f "$cfg" ]] || return 1
  if [[ "${RUST_BUILT:-0}" == 1 && -x "$app" ]]; then
    if out="$("$app" addons list --json --config "$cfg" 2>/dev/null \
        | python3 -c 'import json, sys
c = json.load(sys.stdin)["config"]
v = c.get("vector") or {}
one = lambda x: " ".join(str(x or "").split())
print("loaded" if c["loaded"] else "error")
print(one(v.get("addon")))
print(one(v.get("raw")))
print(one(c.get("error")))' 2>/dev/null)" && [[ -n "$out" ]]; then
      VSEL_VIA="engram-app"
    fi
  fi
  if [[ -z "$VSEL_VIA" ]]; then
    if out="$(python3 -c 'import sys, yaml; sys.path.insert(0, sys.argv[1]); import engram_addons as a
cfg = yaml.safe_load(open(sys.argv[2])) or {}
one = lambda x: " ".join(str(x or "").split())
err = a.config_error(cfg)
print("error" if err else "loaded")
print(one(a.vector_addon(cfg)))
print(one(a.vector_raw(cfg)))
print(one(err))' "$REPO/bin" "$cfg" 2>/dev/null)" && [[ -n "$out" ]]; then
      VSEL_VIA="engram_addons.py"
    fi
  fi
  [[ -n "$VSEL_VIA" ]] || return 1
  { IFS= read -r VSEL_STATE; IFS= read -r VSEL_ADDON; IFS= read -r VSEL_RAW; IFS= read -r VSEL_ERROR; } <<<"$out"
  return 0
}

# vector_preflight — which vector store this install uses, BEFORE any file is placed. Sets
# VECTOR_STORE to qdrant | sqlite, or empty for a name this engram does not know (every vector
# step then does nothing and says why). An existing engram.yaml is never edited: --vector-addon
# may only confirm what it selects (exit 2, nothing changed, otherwise). A fresh install takes
# the flag, else Qdrant, the default. When nobody can read an existing config (no built
# engram-app, no PyYAML) the store is taken to be Qdrant, which is what every install before
# 2.1 ran, and the run says so.
vector_preflight(){
  VECTOR_STORE=""; VECTOR_RAW=""
  if [[ ! -f "$CLAUDE/engram.yaml" ]]; then
    VECTOR_STORE="${VECTOR_ADDON_FLAG:-qdrant}"; VECTOR_RAW="$VECTOR_STORE"
    return 0
  fi
  if ! read_vector_selection "$CLAUDE/engram.yaml"; then
    warn "could not read addons.vector from $CLAUDE/engram.yaml (no usable engram-app build, and engram_addons.py needs PyYAML); taking the vector store to be qdrant"
    VECTOR_STORE=qdrant; VECTOR_RAW=qdrant
    return 0
  fi
  if [[ "$VSEL_STATE" == error ]]; then
    warn "engram.yaml does not load ($VSEL_ERROR): the vector store is not known, so no vector step runs"
    return 0
  fi
  VECTOR_STORE="$VSEL_ADDON"; VECTOR_RAW="$VSEL_RAW"
  if [[ -n "$VECTOR_ADDON_FLAG" && "$VECTOR_ADDON_FLAG" != "${VECTOR_STORE:-?}" ]]; then
    echo "[engram] error: --vector-addon $VECTOR_ADDON_FLAG, but $CLAUDE/engram.yaml selects '${VECTOR_RAW:-qdrant}'" >&2
    echo "  The installer never edits an existing engram.yaml and nothing was changed. Set addons.vector: $VECTOR_ADDON_FLAG" >&2
    echo "  in it yourself (or drop the flag) and re-run." >&2
    exit 2
  fi
  if [[ -z "$VECTOR_STORE" ]]; then
    warn "addons.vector: '$VECTOR_RAW' is not a vector add-on this engram knows (qdrant, sqlite); the vector leg is off until it is fixed, and no vector step runs"
  fi
  return 0
}

# read_wiki_selection <engram.yaml> — what `addons.wiki` says, from the same two authorities
# as read_graph_selection and in the same order: the built `engram-app addons list --json`
# (its `config.wiki` block), else bin/engram_addons.py (PyYAML). There is NO shell parser.
# A FRESH install has no config: the mode is `auto`, no tenant declares a vault, so the wiki
# is off. Sets
#   WSEL_STATE    loaded | error      (error: the engine refuses to load the file; wiki off)
#   WSEL_MODE     auto | true | false, empty for a value that is not a mode
#   WSEL_RAW      the canonical word when the value is a mode, else its trimmed text
#                 (the same text whichever authority answers; `yes` is reported as `true`)
#   WSEL_SOURCE   addons | default
#   WSEL_ON       1 when the wiki is on for at least one tenant, else 0
#   WSEL_TENANTS  the tenants it is on for, sorted, space separated
#   WSEL_PROBLEM  why the wiki cannot do what addons.wiki asks (a value that is not a mode,
#                 `true` with no vault), else empty
#   WSEL_ERROR    why the file does not load (WSEL_STATE=error)
#   WSEL_VIA      what answered: engram-app | engram_addons.py | none (a fresh install)
# and returns 1 when nothing could answer for an existing config (WSEL_VIA is then empty,
# WSEL_ON 0: the caller says so and never guesses).
read_wiki_selection(){
  local cfg="$1" app="${RUST_OUT:-}/engram-app" out=""
  WSEL_STATE="loaded"; WSEL_MODE="auto"; WSEL_RAW="auto"; WSEL_SOURCE="default"; WSEL_ON=0
  WSEL_TENANTS=""; WSEL_PROBLEM=""; WSEL_ERROR=""; WSEL_VIA=""
  if [[ ! -f "$cfg" ]]; then WSEL_VIA="none"; return 0; fi
  WSEL_MODE=""; WSEL_RAW=""; WSEL_SOURCE=""
  if [[ "${RUST_BUILT:-0}" == 1 && -x "$app" ]]; then
    if out="$(env -u ENGRAM_GRAPH_BACKEND "$app" addons list --json --config "$cfg" 2>/dev/null \
        | python3 -c 'import json, sys
c = json.load(sys.stdin)["config"]
w = c.get("wiki") or {}
one = lambda v: " ".join(str(v or "").split())
print("loaded" if c["loaded"] else "error")
print(one(w.get("mode")))
print(one(w.get("raw")))
print(one(w.get("source")))
print("1" if w.get("effective") else "0")
print(one(" ".join(sorted(n for n, on in (w.get("tenants") or {}).items() if on))))
print(one(w.get("problem")))
print(one(c.get("error")))' 2>/dev/null)" && [[ -n "$out" ]]; then
      WSEL_VIA="engram-app"
    fi
  fi
  if [[ -z "$WSEL_VIA" ]]; then
    if out="$(python3 -c 'import sys, yaml; sys.path.insert(0, sys.argv[1]); import engram_addons as a
cfg = yaml.safe_load(open(sys.argv[2])) or {}
one = lambda v: " ".join(str(v or "").split())
err = a.config_error(cfg)
tenants = a.wiki_tenants(cfg)
print("error" if err else "loaded")
print(one(a.wiki_mode(cfg)))
print(one(a.wiki_raw(cfg)))
print(one(a.wiki_source(cfg)))
print("1" if tenants else "0")
print(one(" ".join(tenants)))
print(one(a.wiki_problem(cfg)))
print(one(err))' "$REPO/bin" "$cfg" 2>/dev/null)" && [[ -n "$out" ]]; then
      WSEL_VIA="engram_addons.py"
    fi
  fi
  if [[ -z "$WSEL_VIA" ]]; then WSEL_STATE=""; return 1; fi
  {
    IFS= read -r WSEL_STATE; IFS= read -r WSEL_MODE; IFS= read -r WSEL_RAW
    IFS= read -r WSEL_SOURCE; IFS= read -r WSEL_ON; IFS= read -r WSEL_TENANTS
    IFS= read -r WSEL_PROBLEM; IFS= read -r WSEL_ERROR
  } <<<"$out"
  if [[ "$WSEL_STATE" == error ]]; then
    # a config that does not load serves no wiki, whatever the file says
    WSEL_MODE=""; WSEL_RAW=""; WSEL_SOURCE=""; WSEL_ON=0; WSEL_TENANTS=""; WSEL_PROBLEM=""
  fi
  return 0
}

# graph_selection_key — the config key the selection was read from, for a message.
graph_selection_key(){
  case "$GSEL_SOURCE" in
    addons) printf 'addons.graph';;
    *)      printf 'graph.backend';;
  esac
}

# warn_legacy_graph_backend <engram.yaml> — the graph is a SQLite file by default. An
# install that still selects `native` or `graphiti_compat` keeps loading, but its graph
# leg and its sync refuse to run. The advice depends on WHICH graph it holds:
#   * native (a Neo4j graph): `engram-graph-to-sqlite` copies it once;
#   * graphiti / graphiti_compat: that tool copies only native Engram* graphs and would
#     leave an EMPTY copy of a Graphiti graph, so it is never advised. When the add-on is
#     not built into this engram the Graphiti graph is left untouched; when it is, there is
#     nothing to warn about (the three states are GSEL_COMPILED 1, 0 and unknown).
# The selection comes from read_graph_selection (the built engram-app, else
# engram_addons.py), never from a shell parser. If neither can answer, say so.
warn_legacy_graph_backend(){
  local cfg="$1" key
  [[ -f "$cfg" ]] || return 0
  if ! read_graph_selection "$cfg"; then
    warn "could not read the graph selection from $cfg (no usable engram-app build, and engram_addons.py needs PyYAML)"
    warn "  -> check addons.graph / graph.backend by hand: anything but sqlite needs an engram build with that add-on"
    return 0
  fi
  if [[ "$GSEL_STATE" == error ]]; then
    warn "engram.yaml does not load: $GSEL_ERROR"
    warn "  -> fix it: until it loads the graph leg and the graph sync are off"
    return 0
  fi
  key="$(graph_selection_key)"
  if [[ -z "$GSEL_ADDON" ]]; then
    warn "engram.yaml: unknown graph add-on '$GSEL_RAW' ($key; known: sqlite, neo4j, graphiti)"
    return 0
  fi
  case "$GSEL_ADDON" in
    neo4j)
      if [[ "$GSEL_COMPILED" == 1 ]]; then
        # selected AND built: nothing to warn about
        say "graph add-on neo4j: built into this engram and selected by $key"
      elif [[ "$GSEL_SOURCE" == graph_backend ]]; then
        # the legacy graph.backend spelling: the 1.5.0 removal text
        warn "engram.yaml still has $key: $GSEL_RAW (removed in 1.5.0)"
        warn "  -> run: $CLAUDE/rust/engram-graph-to-sqlite   then set $key: sqlite"
      else
        # addons.graph is a 2.0 key; the neo4j add-on is not built in (a failed or skipped
        # feature build; same wording as the Rust hint / engram_addons.graph_refusal)
        local named="graph add-on '$GSEL_RAW'"
        [[ "$GSEL_RAW" == "$GSEL_ADDON" ]] || named="graph add-on '$GSEL_RAW' ($GSEL_ADDON)"
        warn "engram.yaml: $named is not built into this engram; to keep it, rebuild with the \`neo4j\` feature (install.sh builds it when neo4j is selected), or copy it once with \`engram-graph-to-sqlite\`, then set $key: sqlite"
        warn "  -> the tool is $CLAUDE/rust/engram-graph-to-sqlite"
      fi;;
    graphiti)
      case "$GSEL_COMPILED" in
        1)
          # selected AND built: a correct cutover, nothing to warn about
          say "graph add-on graphiti: built into this engram and selected by $key";;
        0)
          warn "engram.yaml has $key: $GSEL_RAW, but the graphiti graph add-on is not built into this engram,"
          warn "  so the graph leg and the graph sync are off. Your Graphiti graph is not read, written or changed."
          warn "  -> to use the built-in SQLite graph instead (it starts empty), set addons.graph: sqlite;"
          warn "     to keep Graphiti, rebuild with the \`graphiti\` feature (install.sh does this when addons.graph selects it)";;
        *)
          # the engram_addons.py fallback (no built binary): it cannot see the Rust features
          warn "engram.yaml has $key: $GSEL_RAW (graphiti): selected; this run did not verify that the Rust binaries include it"
          warn "  -> build with the \`graphiti\` feature (install.sh does this when it can run cargo), or the graph leg will refuse";;
      esac;;
  esac
  return 0
}

# note_addons_block_absent <engram.yaml> — engram.yaml.example now has a top-level
# `addons:` block (addons.graph: sqlite). That block must NEVER be copied blindly: when
# the operator's file has none, their graph selection comes from graph.backend, and an
# `addons.graph` they add overrides it. Copying `addons.graph: sqlite` onto a box whose
# graph.backend is native/graphiti_compat would silently switch it to the empty built-in
# SQLite graph. So say where the selection comes from and what adding the key does.
note_addons_block_absent(){
  local cfg="$1" now resolved=0
  # The caller's "no addons: block" is a line match; the resolved source is the
  # authority. A config that selects through addons in another YAML spelling
  # ("addons": {...}, `addons :`) already has the block, so say nothing.
  if read_graph_selection "$cfg" && [[ "$GSEL_STATE" == loaded ]]; then
    [[ "$GSEL_SOURCE" == addons ]] && return 0
    resolved=1
  fi
  warn "engram.yaml has no addons: block (the shipped example has one) — do not copy it blindly."
  if [[ "$resolved" == 1 ]]; then
    case "$GSEL_SOURCE" in
      graph_backend) now="your graph selection comes from graph.backend: $GSEL_RAW";;
      *)             now="you select no graph, so the built-in default applies: $GSEL_RAW";;
    esac
    warn "  $now (resolved by $GSEL_VIA)."
  else
    warn "  your graph selection comes from graph.backend (or the sqlite default); it could not be resolved here."
  fi
  warn "  -> addons.graph overrides graph.backend. Add it only with the value you want, e.g. addons: {graph: <value>};"
  warn "     do not add addons.graph: sqlite on a box whose graph.backend is native or graphiti_compat unless you"
  warn "     mean to switch to the (empty) built-in SQLite graph. Leaving the block out changes nothing."
}

# compose_up <dir> <container> <label> — actually START a dependency instead of just
# printing the command. Both compose files already declare `restart: unless-stopped`,
# so once up they survive reboots — PROVIDED the docker daemon starts at boot. Both
# conditions are verified rather than assumed: a Neo4j that is merely down does not
# error loudly, it silently pauses every graph insert (7 nights of that, 2026-08).
# `docker compose` picks up the sibling .env for ${NEO4J_PASSWORD} on its own.
compose_up() {
  local dir="$1" cname="$2" label="$3" pol
  if [[ "$START_SERVICES" != yes ]]; then
    say "not starting $label (--no-start-services); run: cd $dir && docker compose up -d"; return
  fi
  if ! command -v docker >/dev/null; then
    warn "docker not found — start $label yourself: cd $dir && docker compose up -d"; return
  fi
  if docker ps --format '{{.Names}}' 2>/dev/null | grep -qx "$cname"; then
    say "$label already running ($cname)"
  elif ( cd "$dir" && docker compose up -d ) >/dev/null 2>&1; then
    say "$label started ($cname)"
  else
    warn "could not start $label — run manually: cd $dir && docker compose up -d"; return
  fi
  pol="$(docker inspect -f '{{.HostConfig.RestartPolicy.Name}}' "$cname" 2>/dev/null || true)"
  case "$pol" in
    unless-stopped|always) ;;
    *) warn "$cname restart policy is '${pol:-unknown}' — it will NOT return after a reboot."
       warn "  fix: docker update --restart unless-stopped $cname";;
  esac
  systemctl is-enabled docker >/dev/null 2>&1 \
    || warn "docker is not enabled at boot — $label will not auto-start (sudo systemctl enable docker)"
}

# hermes_register <server-name> <command> [args...] — also expose an engram MCP
# server to hermes, an MCP client that drives a LOCAL Ollama model, so the local
# LLM gets the same recall tools Claude Code has. No-op when hermes isn't installed.
# Two non-obvious constraints, both load-bearing:
#   * hermes sanitizes the child env down to PATH/HOME/USER/LANG/LC_ALL/TERM/SHELL/
#     TMPDIR/XDG_*, so CLAUDE_MEMORY_SLUG must travel in the entry's OWN env map —
#     exporting it here would NOT reach the server, and a wrong slug silently
#     recalls from the wrong store.
#   * `hermes mcp add --args` is argparse.REMAINDER: it must be the LAST flag.
hermes_register() {
  [[ "$WANT_HERMES" == no ]] && return 0
  if ! command -v hermes >/dev/null; then
    [[ "$WANT_HERMES" == yes ]] && warn "hermes not found on PATH — skipping $1"
    return 0
  fi
  [[ -x "$2" ]] || return 0
  # Whole-name match: a bare substring grep made "engram" match an existing "engram-graph"
  # (or "engram-vector") entry and silently skip registering the Rust recall server.
  if hermes mcp list 2>/dev/null | grep -Eq "(^|[^[:alnum:]_./-])$1([^[:alnum:]_./-]|\$)"; then say "$1 already registered with hermes"; return 0; fi
  if hermes mcp add "$1" --env "CLAUDE_MEMORY_SLUG=$SLUG" --env "ENGRAM_BIN=$CLAUDE" \
       --env "ENGRAM_CONFIG=$CLAUDE/engram.yaml" --command "$2" --args "${@:3}" >/dev/null 2>&1; then
    say "registered $1 with hermes (local LLM gets recall too)"
  else
    warn "hermes mcp add $1 failed — add it under mcp_servers: in ~/.hermes/config.yaml manually"
  fi
}

# opencode_register — recall for opencode: the MCP server (so the model can ask) plus the
# prompt plugin (so recall happens on its own, like the Claude Code hook). No-op when the
# opencode CLI is missing. Both are idempotent: this script is also the updater.
opencode_register() {
  [[ "$WANT_OPENCODE" == no ]] && return 0
  if ! command -v opencode >/dev/null; then
    [[ "$WANT_OPENCODE" == yes ]] && warn "opencode not found on PATH — skipping"
    return 0
  fi
  [[ -x "$CLAUDE/rust/engram-mcp" ]] || return 0
  local cfg="${XDG_CONFIG_HOME:-$HOME/.config}/opencode"
  if grep -qsE '"engram[a-z-]*"[[:space:]]*:' "$cfg"/opencode.json* 2>/dev/null; then say "an engram MCP server is already registered with opencode"
  elif opencode mcp add --global --env "ENGRAM_BIN=$CLAUDE" --env "ENGRAM_CONFIG=$CLAUDE/engram.yaml" \
         engram -- "$CLAUDE/rust/engram-mcp" >/dev/null 2>&1; then
    say "registered engram MCP with opencode"
  else
    warn "opencode mcp add failed — add an 'engram' local server running $CLAUDE/rust/engram-mcp to opencode.json"
  fi
  # recall on every prompt: our plugin, unless another plugin already runs engram-recall-hook (two
  # would inject the memories twice)
  mkdir -p "$cfg/plugins"
  if grep -lqs "engram-recall-hook" "$cfg"/plugins/*.ts 2>/dev/null && [[ ! -f "$cfg/plugins/engram-recall.ts" ]]; then
    say "an opencode plugin already runs engram-recall-hook — not adding a second one"
  else
    install -m 0644 "$REPO/integrations/opencode/engram-recall.ts" "$cfg/plugins/engram-recall.ts" \
      && say "installed the opencode recall plugin (restart opencode to load it)"
  fi
  # the same skills and commands as Claude Code (links, so an update reaches both)
  local sk cmd
  for sk in "$CLAUDE"/skills/memory-*/; do
    [[ -d "$sk" ]] || continue
    mkdir -p "$cfg/skills"; ln -sfn "${sk%/}" "$cfg/skills/$(basename "$sk")"
  done
  for cmd in "$CLAUDE"/commands/memory-*.md; do
    [[ -f "$cmd" ]] || continue
    mkdir -p "$cfg/command"; ln -sfn "$cmd" "$cfg/command/$(basename "$cmd")"
  done
  # how to use (and write to) the shared memory
  local rc=0
  managed_block "$cfg/AGENTS.md" "$REPO/integrations/opencode/AGENTS.engram.md" || rc=$?
  case $rc in
    0) say "opencode AGENTS.md: engram memory instructions up to date" ;;
    2) say "opencode AGENTS.md already has a hand-written engram section — left as is" ;;
  esac
}

# hermes_soul — teach Hermes how to use the shared memory. Managed block between markers, so
# a re-run updates it in place; an existing hand-written engram section is left alone.
# managed_block <file> <snippet> — keep <snippet> in <file> between engram markers, so a re-run
# updates it in place. A file that already has a hand-written "Shared memory (engram)" section is
# left alone (the owner wrote it; the installer does not fight it).
managed_block() {
  local file="$1" snippet="$2"
  [[ -f "$snippet" ]] || return 1
  mkdir -p "$(dirname "$file")"; touch "$file"
  if ! grep -q '<!-- engram:begin -->' "$file" && grep -q 'Shared memory (engram)' "$file"; then
    return 2
  fi
  python3 - "$file" "$snippet" <<'PY'
import re, sys
path, snip = sys.argv[1], sys.argv[2]
block = "<!-- engram:begin -->\n" + open(snip).read().rstrip() + "\n<!-- engram:end -->\n"
s = open(path).read()
pat = re.compile(r"<!-- engram:begin -->.*?<!-- engram:end -->\n?", re.S)
s = pat.sub(lambda _: block, s) if pat.search(s) else (s.rstrip("\n") + ("\n\n" if s.strip() else "") + block)
open(path, "w").write(s)
PY
}

# hermes_soul — teach Hermes how to use the shared memory (SOUL.md managed block).
hermes_soul() {
  [[ "$WANT_HERMES" == no ]] && return 0
  command -v hermes >/dev/null || return 0
  local rc=0
  managed_block "${HERMES_HOME:-$HOME/.hermes}/SOUL.md" "$REPO/integrations/hermes/SOUL.engram.md" || rc=$?
  case $rc in
    0) say "SOUL.md: engram memory instructions up to date" ;;
    2) say "SOUL.md already has a hand-written engram section — left as is" ;;
  esac
}

# hermes_recall_hook — automatic recall for Hermes, like Claude Code's UserPromptSubmit hook: a
# `pre_llm_call` shell hook whose output Hermes appends to the user message. Registered once in
# ~/.hermes/config.yaml (validated as YAML before and after; nothing is written on a doubt). Hermes
# asks for a one-time consent before running a new hook; `hermes --accept-hooks` gives it.
hermes_recall_hook() {
  [[ "$WANT_HERMES" == no ]] && return 0
  command -v hermes >/dev/null || return 0
  local conf="${HERMES_HOME:-$HOME/.hermes}/config.yaml" hook="$CLAUDE/hermes-recall-hook.py"
  install -m 0755 "$REPO/integrations/hermes/engram-recall-hook.py" "$hook" || return 0
  [[ -f "$conf" ]] || { mkdir -p "$(dirname "$conf")"; : > "$conf"; }
  local out
  out=$(python3 - "$conf" "$hook --slug $SLUG" <<'PY'
import re, sys, yaml
path, command = sys.argv[1], sys.argv[2]
text = open(path).read()
before = yaml.safe_load(text) or {}
hooks = (before.get("hooks") or {}) if isinstance(before, dict) else {}
if any(isinstance(h, dict) and str(h.get("command", "")).split()[:1] == command.split()[:1]
       for h in (hooks.get("pre_llm_call") or [])):
    print("present"); sys.exit(0)
item = f"    - command: {command}\n      timeout: 20\n"
lines = text.splitlines(keepends=True)
top = next((i for i, l in enumerate(lines) if re.match(r"hooks:\s*(#.*)?$", l)), None)
if top is None:
    new = text.rstrip("\n") + ("\n" if text.strip() else "") + "hooks:\n  pre_llm_call:\n" + item
else:
    sub = next((i for i in range(top + 1, len(lines)) if re.match(r"  pre_llm_call:\s*(#.*)?$", lines[i])), None)
    end = next((i for i in range(top + 1, len(lines)) if lines[i].strip() and not lines[i].startswith((" ", "#"))), len(lines))
    if sub is not None and sub < end:
        lines.insert(sub + 1, item)
    else:
        lines.insert(top + 1, "  pre_llm_call:\n" + item)
    new = "".join(lines)
after = yaml.safe_load(new) or {}
got = ((after.get("hooks") or {}).get("pre_llm_call") or [])
assert any(h.get("command") == command for h in got), "registration did not land"
assert {k: v for k, v in after.items() if k != "hooks"} == {k: v for k, v in before.items() if k != "hooks"}, "other keys changed"
open(path, "w").write(new)
print("added")
PY
) || { warn "could not register the Hermes recall hook — add a pre_llm_call hook running '$hook --slug $SLUG' to $conf"; return 0; }
  case "$out" in
    added) say "registered the Hermes recall hook (pre_llm_call); approve it once: hermes --accept-hooks" ;;
    present) say "the Hermes recall hook is already registered" ;;
  esac
}

# codex_register — make the Codex CLI an engram client too, via engram_codex.py:
# the engram-rust MCP server, the prompt recall hook, an AGENTS.md block. No-op
# when codex isn't installed. Runs AFTER the Rust binaries are in place, since
# both the MCP entry and the hook point at them. Two things only Codex itself can
# do are done through it rather than by editing config.toml here: trusting the
# hook (Codex silently SKIPS an untrusted one, and trust is pinned to a hash of
# Codex's choosing) and the MCP approval mode (Codex otherwise asks before every
# recall, and refuses outright under `codex exec`).
codex_register() {
  [[ "$WANT_CODEX" == no ]] && return 0
  if ! command -v codex >/dev/null; then
    [[ "$WANT_CODEX" == yes ]] && warn "codex not found on PATH — skipping the Codex integration"
    return 0
  fi
  if python3 "$CLAUDE/engram_codex.py" install --engram-home "$CLAUDE"; then
    say "Codex wired to engram (check: python3 $CLAUDE/engram_codex.py status)"
  else
    warn "Codex integration incomplete (see above) — re-run: python3 $CLAUDE/engram_codex.py install"
  fi
}

# ---- the graph add-on: preflight, footprint, apply (design §4) ----------------------------
# GRAPH_SELECTED is the canonical add-on name the config selects (or, on a fresh install, the
# --graph-addon flag, else the example's sqlite), as the BUILT engram-app reports it. It is
# empty when the selection is unreadable or unknown, and every later graph step keys on it:
# an empty value touches nothing.

# graph_stop <message> — a hard stop of the graph preflight/apply. require (the default)
# exits 1; best-effort turns it into a warning and returns 1 so the caller can skip what the
# stop protects.
graph_stop(){
  if [[ "$RUST_BUILD_MODE" == best-effort ]]; then
    warn "$* (ENGRAM_RUST_BUILD=best-effort: continuing without it)"
    return 1
  fi
  echo "[engram] error: $*" >&2
  exit 1
}

# graph_venv_ok <venv> <requirements> — 0 when the venv's interpreter exists and every
# `name==version` line of the requirements file is the installed version. METADATA ONLY
# (importlib.metadata): nothing is imported, installed or changed, so it is safe to run
# against an existing, in-use venv. Lines that are not exact pins are not judged.
graph_venv_ok(){
  local venv="$1" req="$2"
  [[ -x "$venv/bin/python" && -f "$req" ]] || return 1
  "$venv/bin/python" -c 'import importlib.metadata as m, re, sys
for raw in open(sys.argv[1]):
    line = raw.split("#", 1)[0].strip()
    hit = re.match(r"^([A-Za-z0-9._-]+)(?:\[[^]]*\])?==([^\s;]+)$", line)
    if not hit:
        continue
    try:
        if m.version(hit.group(1)) != hit.group(2):
            sys.exit(1)
    except m.PackageNotFoundError:
        sys.exit(1)' "$req" >/dev/null 2>&1
}

# graph_resolve_selection — sets GSEL_* for THIS run: the existing engram.yaml, else the
# --graph-addon row of a fresh install, else the sqlite the shipped example selects.
graph_resolve_selection(){
  if [[ -f "$CLAUDE/engram.yaml" ]]; then
    read_graph_selection "$CLAUDE/engram.yaml"
  elif [[ -n "$GRAPH_ADDON_FLAG" ]]; then
    read_graph_row "$GRAPH_ADDON_FLAG"
  else
    GSEL_STATE="loaded"; GSEL_ADDON="sqlite"; GSEL_RAW="sqlite"; GSEL_SOURCE="default"; GSEL_ERROR=""
    GSEL_VIA=""; GSEL_FEATURE=""; GSEL_COMPILED=""; GSEL_UNKNOWN_KEYS=""
  fi
}

# graphiti_preflight — the footprint hard stops of a graphiti selection, all raised before a
# file is placed. A relaxed stop (best-effort) clears GRAPHITI_APPLY, which skips the venv /
# Neo4j / MCP steps; the scripts are still placed (they are harmless and old binaries ignore
# them).
graphiti_preflight(){
  local venv="$CLAUDE/$GRAPHITI_VENV_DIR" gdir="$CLAUDE/graph"
  # D9: the Python scripts resolve ~/.claude themselves (MEM_DIR, sys.path)
  if [[ "${CLAUDE%/}" != "$HOME/.claude" ]]; then
    graph_stop "graphiti needs the engram home to be \$HOME/.claude ($HOME/.claude); this run uses $CLAUDE. The graph scripts resolve ~/.claude themselves." || GRAPHITI_APPLY=0
  fi
  # the venv is the daemon's and the UI's own interpreter: never recreated
  if [[ -e "$venv" && ! -x "$venv/bin/python" ]]; then
    graph_stop "$venv exists but $venv/bin/python is not executable; the installer never recreates a venv. Repair it or move it aside, then re-run." || GRAPHITI_APPLY=0
  elif ! graph_venv_ok "$venv" "$REPO/$GRAPHITI_REQUIREMENTS" && ! command -v uv >/dev/null; then
    graph_stop "graphiti needs uv to build or repair $venv (pins in graph/requirements.txt), and uv is not on PATH. Install uv (https://docs.astral.sh/uv/) and re-run." || GRAPHITI_APPLY=0
  fi
  # NEO4J_AUTH applies only when Neo4j initialises an empty /data: a new password over
  # existing data would lock every client out
  if [[ ! -f "$gdir/.env" && -e "$gdir/neo4j/data" ]]; then
    graph_stop "$gdir/neo4j/data exists but $gdir/.env does not: put the existing Neo4j password in $gdir/.env (NEO4J_PASSWORD=..., mode 600) and re-run; a new one would lock out the data." || GRAPHITI_APPLY=0
  fi
  return 0
}

# graph_preflight — runs after the first Rust build and before any file is placed.
#   1. ask the built binary which graph add-on is selected and whether it has it;
#   2. a selected row that names a feature the build lacks is built once more with it;
#   3. hard stops (see graph_stop), then GRAPH_SELECTED.
# Sets GRAPH_SELECTED, GRAPH_FEATURE and GRAPHITI_APPLY; may lower RUST_BUILT (best-effort).
graph_preflight(){
  local resolved=0
  GRAPH_SELECTED=""; GRAPHITI_APPLY=1
  graph_resolve_selection && resolved=1
  if [[ -n "$GRAPH_ADDON_FLAG" && -f "$CLAUDE/engram.yaml" ]]; then
    # an existing config is never edited: the flag may only confirm what it selects
    if (( ! resolved )) || [[ "$GSEL_STATE" != loaded || "$GSEL_ADDON" != "$GRAPH_ADDON_FLAG" ]]; then
      echo "[engram] error: --graph-addon $GRAPH_ADDON_FLAG, but $CLAUDE/engram.yaml selects '${GSEL_RAW:-unknown}'" >&2
      echo "  The installer never edits an existing engram.yaml and nothing was changed. Set addons.graph: $GRAPH_ADDON_FLAG" >&2
      echo "  in it yourself (or drop the flag) and re-run." >&2
      exit 2
    fi
  elif [[ -n "$GRAPH_ADDON_FLAG" ]] && (( resolved )) && [[ "$GSEL_VIA" == engram-app && -z "$GSEL_FEATURE" && "$GSEL_COMPILED" == 0 ]]; then
    # D15: a fresh install cannot start on an add-on this engram cannot build
    echo "[engram] error: the $GRAPH_ADDON_FLAG graph add-on cannot be built from this engram yet; nothing was installed or changed." >&2
    exit 2
  fi
  if (( resolved )) && [[ "$RUST_BUILT" == 1 && -n "$GSEL_FEATURE" && "$GSEL_COMPILED" == 0 ]]; then
    GRAPH_FEATURE="$GSEL_FEATURE"
    say "the $GSEL_ADDON graph add-on is selected but not built in: building again with --features $GRAPH_FEATURE"
    if build_rust; then
      graph_resolve_selection && resolved=1 || resolved=0
      if (( resolved )) && [[ -n "$GSEL_FEATURE" && "$GSEL_COMPILED" == 0 ]]; then
        if graph_stop "the $GSEL_ADDON add-on is still not built into engram-app after building with --features $GRAPH_FEATURE; nothing was installed or changed."; then :; else
          warn "  -> the graph leg will refuse until a build with the $GRAPH_FEATURE feature succeeds; retaining the installed Rust binaries"
          RUST_BUILT=0; EMBED_BUILT=0
        fi
      fi
    elif [[ "$RUST_BUILD_MODE" == best-effort ]]; then
      warn "Rust build with --features $GRAPH_FEATURE failed (ENGRAM_RUST_BUILD=best-effort) — retaining the installed Rust binaries; the graph leg will refuse until a build with the $GRAPH_FEATURE feature succeeds"
      RUST_BUILT=0; EMBED_BUILT=0; GRAPH_FEATURE=""
      graph_resolve_selection && resolved=1 || resolved=0
    else
      echo "[engram] error: the Rust build with --features $GRAPH_FEATURE failed; nothing was installed or changed." >&2
      echo "  Fix the build above and re-run, or set ENGRAM_RUST_BUILD=best-effort to install the rest anyway." >&2
      exit 1
    fi
  fi
  if (( resolved )) && [[ -n "$GSEL_UNKNOWN_KEYS" ]]; then
    graph_stop "engram.yaml has keys under addons: that this engram does not know ($GSEL_UNKNOWN_KEYS); it is older than the config, or a key is mistyped. Nothing was installed or changed." || true
  fi
  if (( resolved )) && [[ "$GSEL_STATE" == loaded && -n "$GSEL_ADDON" ]]; then
    GRAPH_SELECTED="$GSEL_ADDON"
  fi
  if [[ "$GRAPH_SELECTED" == graphiti ]]; then
    graphiti_preflight
    if [[ -z "$GSEL_COMPILED" && ! -f "$CLAUDE/engram.yaml" ]]; then
      # (an existing config gets the same message from warn_legacy_graph_backend)
      warn "graph add-on graphiti: this run did not verify that the Rust binaries include it (no built engram-app to ask)"
    fi
  fi
  return 0
}

# wiki_why_off — one phrase for why the wiki is off, for a message (WSEL_* must be read).
wiki_why_off(){
  if [[ "$WSEL_VIA" == none ]]; then
    printf 'there is no engram.yaml yet, so no tenant declares a vault'
  elif [[ "$WSEL_STATE" == error ]]; then
    printf 'engram.yaml does not load: %s' "$WSEL_ERROR"
  elif [[ -n "$WSEL_PROBLEM" ]]; then
    printf '%s' "$WSEL_PROBLEM"
  elif [[ "$WSEL_MODE" == false ]]; then
    printf 'addons.wiki is false'
  else
    printf 'no tenant declares a vault'
  fi
}

# wiki_preflight — runs after graph_preflight and before any file is placed. Reads
# addons.wiki (read_wiki_selection) and:
#   * --silverbullet with the wiki off exits 2: nothing was placed (a SilverBullet editor
#     for a wiki the engine will not serve is the footprint of a switched-off add-on);
#   * a problem (an unknown value, `true` with no vault) is a warning, never a stop;
#   * an existing config nobody could read is a warning; --silverbullet then goes on (it
#     is not known to be off) and the wiki is treated as unknown by the copy step.
# Nothing here, or anywhere the wiki is concerned, deletes a vault, a collection, a running
# editor, silverbullet.env, a Traefik route file or an installed engram-wiki-index.
wiki_preflight(){
  if ! read_wiki_selection "$CLAUDE/engram.yaml"; then
    warn "could not read addons.wiki from $CLAUDE/engram.yaml (no usable engram-app build, and engram_addons.py needs PyYAML)"
    warn "  -> the wiki is not known to be on or off; an installed engram-wiki-index is refreshed, a missing one is installed"
    return 0
  fi
  [[ -n "$WSEL_PROBLEM" ]] && warn "engram.yaml: $WSEL_PROBLEM"
  if [[ "$WANT_SILVERBULLET" == yes && "$WSEL_ON" != 1 ]]; then
    echo "[engram] error: --silverbullet, but the wiki add-on is off ($(wiki_why_off)). Nothing was installed or changed." >&2
    echo "  Give a tenant a \`vault:\` and leave addons.wiki at auto or true, or drop the flag." >&2
    exit 2
  fi
  return 0
}

# wiki_binary_wanted — 0 when engram-wiki-index should be copied into $CLAUDE/rust: the wiki
# is on for a tenant, or a copy is already installed (refreshed so it never lags the other
# binaries; never deleted), or nobody could say whether the wiki is on. A fresh install with
# the wiki off does not get it: the binary refuses while off (exit 4), so it would only be
# dead weight, and the daemon's wiki task needs it only when the wiki is on.
wiki_binary_wanted(){
  [[ "$WSEL_ON" == 1 || -z "$WSEL_VIA" || -e "$CLAUDE/rust/engram-wiki-index" ]]
}

# install_graphiti_files — the add-on's scripts, prompt and pins into $CLAUDE/graph. Runs
# BEFORE the Rust binaries are copied: a new binary refuses a recall reply that lacks the
# `contract` key, while an old binary ignores it, so an install aborted after this point
# leaves "new scripts, old binaries", which works. docker-compose.yml is only replaced when
# it differs (cmp), so an unchanged file keeps its mtime for compose.
install_graphiti_files(){
  local f gdir="$CLAUDE/graph"
  mkdir -p "$gdir"
  for f in "$REPO"/graph/*.py "$REPO"/graph/extract_spec.md "$REPO/$GRAPHITI_REQUIREMENTS"; do
    [[ -e "$f" ]] && install -m 0644 "$f" "$gdir/"
  done
  f="$REPO/$GRAPHITI_COMPOSE_FILE"
  if [[ -f "$f" ]] && ! cmp -s "$f" "$CLAUDE/$GRAPHITI_COMPOSE_FILE"; then
    install -m 0644 "$f" "$gdir/"
  fi
  return 0
}

# claude_config_note — `claude mcp ...` follows CLAUDE_CONFIG_DIR (a ccg shell sets it), not
# $HOME/.claude.json. Said once, before the first claude mcp call.
claude_config_note(){
  [[ -n "${CLAUDE_CONFIG_DIR:-}" && -z "${CLAUDE_CONFIG_NOTED:-}" ]] || return 0
  CLAUDE_CONFIG_NOTED=1
  say "MCP servers are registered in $CLAUDE_CONFIG_DIR (CLAUDE_CONFIG_DIR is set)"
}

# graph_mcp_config_warn — the engram-graph entry this run would add or remove lives in
# CLAUDE_CONFIG_DIR's config; one in $HOME/.claude.json is a different file. Called only
# immediately before an add or a remove (design §4.7), never on a run that changes nothing.
graph_mcp_config_warn(){
  [[ -n "${CLAUDE_CONFIG_DIR:-}" && "${CLAUDE_CONFIG_DIR%/}" != "${HOME%/}" ]] || return 0
  warn "an engram-graph entry in $HOME/.claude.json is not seen by this run (CLAUDE_CONFIG_DIR=$CLAUDE_CONFIG_DIR); re-run without CLAUDE_CONFIG_DIR to change it"
}

# graphiti_remote_neo4j_note — Rust reads Neo4j over HTTP (graph.neo4j_http_url), the Python
# scripts over Bolt (graph.neo4j_uri): a remote Neo4j needs both.
graphiti_remote_neo4j_note(){
  local host
  [[ -f "$CLAUDE/engram.yaml" ]] || return 0
  host="$(python3 - "$CLAUDE/engram.yaml" <<'PY' 2>/dev/null || true
import sys, urllib.parse
try:
    import yaml
    g = (yaml.safe_load(open(sys.argv[1])) or {}).get("graph") or {}
except Exception:
    sys.exit(0)
uri = str(g.get("neo4j_uri") or "").strip()
http = str(g.get("neo4j_http_url") or "").strip()
host = urllib.parse.urlparse(uri).hostname if uri else None
if host and host not in ("127.0.0.1", "localhost", "::1") and not http:
    print(host)
PY
)"
  [[ -z "$host" ]] || warn "graph.neo4j_uri points at $host (not loopback) and graph.neo4j_http_url is empty: the Rust read side needs an explicit https graph.neo4j_http_url as well as the Bolt URI"
  return 0
}

# install_graphiti_addon — .env, venv (via uv), Neo4j, MCP, in that order. The venv rule:
# an existing venv is never recreated (`uv venv` is only ever run on an ABSENT directory);
# a present one that fails the metadata probe gets `uv pip install -r` only (never pip,
# `uv pip sync`, --upgrade or --clear); one that still fails is a stop with the repair
# command. $CLAUDE/graph/{neo4j,state,venv,.env} are never deleted.
install_graphiti_addon(){
  local gdir="$CLAUDE/graph" venv="$CLAUDE/$GRAPHITI_VENV_DIR" req="$CLAUDE/$GRAPHITI_REQUIREMENTS" repair
  if [[ "${GRAPHITI_APPLY:-1}" != 1 ]]; then
    warn "graphiti: skipping the venv, Neo4j and MCP steps (a stop above was relaxed)"
    return 0
  fi
  repair="uv pip install --python \"$venv/bin/python\" -r \"$req\""
  # 1. .env: only when it is absent AND Neo4j has no data yet
  if [[ ! -f "$gdir/.env" && ! -e "$gdir/neo4j/data" ]]; then
    ( umask 077
      printf 'NEO4J_PASSWORD=%s\n' "$(openssl rand -hex 24 2>/dev/null || head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n')" > "$gdir/.env" )
    chmod 600 "$gdir/.env"
    say "generated $gdir/.env (Neo4j password)"
  fi
  # 2. the venv
  if [[ ! -e "$venv" ]]; then
    command -v uv >/dev/null || { graph_stop "uv is not on PATH; cannot build $venv" || return 0; }
    say "building the graph venv with uv (graphiti-core, neo4j, fastembed)... this can take a few minutes"
    if ! uv venv --python 3.12 "$venv" || ! uv pip install --python "$venv/bin/python" -r "$req"; then
      graph_stop "the graph venv build failed; repair with: $repair" || return 0
    fi
  elif ! graph_venv_ok "$venv" "$req"; then
    command -v uv >/dev/null || { graph_stop "uv is not on PATH; cannot repair $venv" || return 0; }
    say "the graph venv does not match graph/requirements.txt: installing the pinned versions with uv pip"
    uv pip install --python "$venv/bin/python" -r "$req" \
      || { graph_stop "uv pip install failed in $venv; repair with: $repair" || return 0; }
  else
    say "graph venv already satisfies graph/requirements.txt"
  fi
  if ! graph_venv_ok "$venv" "$req"; then
    graph_stop "$venv still does not satisfy graph/requirements.txt; nothing was recreated. Repair with: $repair" || return 0
  fi
  # 3. Neo4j (a no-op when it is already running)
  graphiti_remote_neo4j_note
  if [[ -f "$gdir/.env" ]]; then
    compose_up "$gdir" memgraph-neo4j "Neo4j (graph)"
  else
    warn "no $gdir/.env: not starting Neo4j"
  fi
  # 4. the engram-graph MCP server (the tools: memory_search_facts, memory_neighbors, memory_stats)
  if command -v claude >/dev/null; then
    claude_config_note
    if claude mcp list 2>/dev/null | grep -q '^engram-graph'; then
      say "engram-graph MCP already registered"
    else
      graph_mcp_config_warn   # only when this run actually adds the entry
      claude mcp add --scope user engram-graph \
        -e "ENGRAM_BIN=$CLAUDE" -e "ENGRAM_CONFIG=$CLAUDE/engram.yaml" -e "ENGRAM_GRAPH=$gdir" \
        -- "$venv/bin/python" "$gdir/mg_mcp_server.py" \
        && say "registered the engram-graph MCP server" \
        || warn "could not register the engram-graph MCP server (claude mcp add engram-graph)"
    fi
  else
    warn "claude CLI missing — skipping engram-graph MCP registration (run 'claude mcp add' later)"
  fi
  # 5. Hermes: only checks `hermes mcp list` for the main config; never rewrites an entry or a profile
  hermes_register engram-graph "$venv/bin/python" "$gdir/mg_mcp_server.py"
  return 0
}

# retire_graphiti_mcp — main's retire block: the Python engram-graph MCP server belongs to
# the Graphiti add-on and is removed for a selection that does not use it.
retire_graphiti_mcp(){
  command -v claude >/dev/null || return 0
  claude_config_note
  if claude mcp list 2>/dev/null | grep -q '^engram-graph'; then
    if claude mcp get engram-graph 2>/dev/null | grep -q 'mg_mcp_server'; then
      graph_mcp_config_warn   # only when this run actually removes the entry
      claude mcp remove --scope user engram-graph >/dev/null 2>&1 \
        && say "removed the old engram-graph (Graphiti) MCP server" \
        || warn "could not remove the old engram-graph MCP server (claude mcp remove engram-graph)"
    fi
  fi
  return 0
}

# graph_addon_apply — keyed on GRAPH_SELECTED: graphiti installs its footprint; another known
# add-on retires the Graphiti MCP entry (main's behaviour); an empty selection touches nothing.
graph_addon_apply(){
  case "$GRAPH_SELECTED" in
    graphiti) install_graphiti_addon;;
    "")       say "graph add-on selection unknown: leaving the engram-graph MCP entry and the graph venv alone";;
    *)        retire_graphiti_mcp;;
  esac
}

# ---- prereqs ----
# python3 was checked (3.10+, or ENGRAM_PYTHON) before the build; see the top.
command -v jq >/dev/null || warn "jq not found — settings.json hook merge will be skipped (install jq + re-run)"

# ---- choices ----
[[ -z "$BACKEND" ]] && ask BACKEND "LLM backend (ollama=GPU / claude=no-GPU)" "ollama"
if [[ "$BACKEND" == ollama ]]; then
  ask TIER "Ollama hardware tier (cpu/small/medium/large)" "$TIER"
  ask OLLAMA_HOST "Ollama host URL" "$OLLAMA_HOST"
fi
ask STORAGE "Storage (local / github)" "$STORAGE"
[[ "$STORAGE" == github && -z "$REPO_REMOTE" ]] && ask REPO_REMOTE "GitHub memory repo (owner/name)" ""
# engram.env is read by strict parsers (CONFIG.md, "engram.env grammar"): %q would emit
# backslashes or $'..' for an unusual value and a refused file loses the pins in it too.
if [[ "$STORAGE" == github && -n "$REPO_REMOTE" && ! "$REPO_REMOTE" =~ ^[A-Za-z0-9._/:@+-]+$ ]]; then
  echo "unsupported characters in repo '$REPO_REMOTE' (allowed: letters, digits and . _ / : @ + -)" >&2; exit 2
fi
ask DAEMON "24h daemon (none / systemd / docker)" "$DAEMON"
if [[ "$WANT_VECTOR" == auto ]]; then WANT_VECTOR="no"; ask WANT_VECTOR "Build the Qdrant vector index (yes/no)" "no"; fi
say "backend=$BACKEND tier=$TIER storage=$STORAGE daemon=$DAEMON vector=$WANT_VECTOR hermes=$WANT_HERMES codex=$WANT_CODEX"

# ---- build the Rust binaries (BEFORE any file is placed) ----
# update.sh is `set -euo pipefail` and re-applies local overrides only after this script
# returns, so a build that failed AFTER the files were placed would leave new Python
# beside old binaries. Build first: on failure nothing on disk has changed. cargo is
# built into CARGO_TARGET_DIR when the operator sets one (relative to $REPO, where cargo
# runs); the copy step below reads the binaries from there.
RUST_OUT="${CARGO_TARGET_DIR:-$REPO/target}"
[[ "$RUST_OUT" == /* ]] || RUST_OUT="$REPO/$RUST_OUT"
RUST_OUT="$RUST_OUT/release"
RUST_BUILT=0; EMBED_BUILT=0
GRAPH_FEATURE=""   # set by graph_preflight to the selected add-on's Cargo feature (a second build)
if [[ "$RUST_BUILD_MODE" == skip ]]; then
  say "ENGRAM_RUST_BUILD=skip — not building the Rust binaries; none will be installed"
elif command -v cargo >/dev/null; then
  embed_wants_onnx && EMBED_BUILT=1
  say "building Rust API and recall tools (engram-embed: $( ((EMBED_BUILT)) && echo yes || echo 'no — pass --embed-onnx to build it'))"
  if build_rust; then
    RUST_BUILT=1
  else
    EMBED_BUILT=0
    if [[ "$RUST_BUILD_MODE" == best-effort ]]; then
      warn "Rust build failed (ENGRAM_RUST_BUILD=best-effort) — retaining the installed Rust binaries and Python services"
    else
      echo "[engram] error: the Rust build failed; nothing was installed or changed." >&2
      echo "  Fix the build above and re-run, or set ENGRAM_RUST_BUILD=best-effort to install the rest anyway." >&2
      exit 1
    fi
  fi
else
  warn "cargo not found — Rust API not installed; install Rust and re-run this installer"
fi

# ---- graph add-on preflight (still BEFORE any file is placed) ----
# Ask the binary just built which graph add-on is selected; when its registry row names a
# Cargo feature the build lacks (graphiti), build once more with it; then the hard stops of
# the add-on's Python footprint. Exits here leave the disk untouched.
GRAPH_SELECTED=""; GRAPHITI_APPLY=1
graph_preflight

# ---- wiki add-on preflight (still BEFORE any file is placed) ----
# --silverbullet with the wiki off is refused here (exit 2, nothing placed).
WSEL_VIA=""; WSEL_ON=0
wiki_preflight
vector_preflight

# ---- engram.env preflight (still BEFORE any file is placed) ----
# The installer sources an existing engram.env further down (under `set -e`), and
# memory_lib.sh sources it on every save. An assignment to a name bash owns (UID, EUID, PPID,
# SHELLOPTS, BASHOPTS, BASH_VERSINFO abort a `set -e` shell; POSIXLY_CORRECT silently turns on
# POSIX mode) would die mid-install with a bare bash error, so refuse it here, naming the line.
# The check is engram_tenant.parse_env_pin (the same grammar every other reader applies); any
# other problem it reports stays the readers' business (no pin, one warning), as before.
env_preflight(){
  local envf="$CLAUDE/engram.env" found
  [[ -f "$envf" ]] || return 0
  found="$(python3 - "$envf" "$REPO/bin" <<'PY' 2>/dev/null || true
import sys
sys.path.insert(0, sys.argv[2])
import engram_tenant as t
try:
    text = open(sys.argv[1], encoding="utf-8").read()
except (OSError, UnicodeDecodeError):
    sys.exit(0)
problem = t.parse_env_pin(text)[1]
if problem and problem.endswith(t.RESERVED_WHY):
    number = int(problem.split(":", 1)[0].split()[1])
    print(f"{number}\t{text.split(chr(10))[number - 1]}")
PY
)"
  [[ -n "$found" ]] || return 0
  echo "[engram] error: $envf line ${found%%$'\t'*}: assignment to a shell-reserved variable: ${found#*$'\t'}" >&2
  echo "  UID, EUID, PPID, SHELLOPTS, BASHOPTS and BASH_VERSINFO are read-only in bash, and POSIXLY_CORRECT" >&2
  echo "  switches it to POSIX mode; sourcing the file would abort the install or change how every engram" >&2
  echo "  script runs. Remove that line (a bare 'export NAME' is fine). Nothing was installed or changed." >&2
  exit 1
}
env_preflight

# ---- place files ----
mkdir -p "$CLAUDE/commands" "$CLAUDE/graph" "$CLAUDE/vector" "$CLAUDE/logs"
install -m 0755 "$REPO"/bin/*.sh "$CLAUDE"/ 2>/dev/null || true
install -m 0755 "$REPO"/bin/*.py "$CLAUDE"/ 2>/dev/null || true
# The graphiti add-on's scripts go in BEFORE the Rust binaries are copied (further down): a new
# binary refuses a recall reply without the `contract` key, an old one ignores it.
if [[ "$GRAPH_SELECTED" == graphiti ]]; then install_graphiti_files; fi
install -m 0644 "$REPO"/commands/*.md "$CLAUDE"/commands/ 2>/dev/null || true
# natural-language skills (memory-tidy / memory-promote) — the zero-command entry points
for skdir in "$REPO"/skills/*/; do
  [[ -f "$skdir/SKILL.md" ]] || continue
  sk="$(basename "$skdir")"; mkdir -p "$CLAUDE/skills/$sk"
  install -m 0644 "$skdir/SKILL.md" "$CLAUDE/skills/$sk/"
done
for f in "$REPO"/vector/*.py "$REPO"/vector/docker-compose.yml; do [[ -e "$f" ]] && install -m 0644 "$f" "$CLAUDE/vector/"; done
install -m 0755 "$REPO"/daemon/engram-daemon.py "$CLAUDE"/ 2>/dev/null || true
mkdir -p "$CLAUDE/hooks"; install -m 0755 "$REPO"/bin/hooks/*.py "$CLAUDE/hooks/" 2>/dev/null || true
# Remove the legacy SPA; the optional Atlas imports the installed API module.
rm -rf "$CLAUDE/ui" "$CLAUDE/engram-ui.sh" 2>/dev/null || true
say "engine installed into $CLAUDE (console: run $CLAUDE/engram-tui.py)"

# Keep a copy of engram-app that a systemd unit runs, but that this installer does
# not own, in step with the one it just built.
#
# On an SELinux-enforcing host, systemd cannot exec out of /root/.claude
# (admin_home_t is not an entrypoint), so those deployments run the API from a
# bin_t path such as /usr/local/bin and the unit's ExecStart points there. This
# script only ever wrote $CLAUDE/rust, so every install produced a new binary that
# the service never ran: `systemctl restart` succeeded, the API kept serving the
# old code, and nothing said so. That is the worst shape for this failure — the
# deploy looks clean.
#
# Only refresh a path that ALREADY exists. Creating one would quietly add a
# system-wide install on hosts that never asked for it.
# Provision encrypted off-host backups (restic). Called only under --backup.
# Writes the three secrets into daemon.env (mode 600, never into engram.yaml),
# flips backup.enabled, and inits the repo. Secrets already present (preserved
# across a re-install) are not re-prompted. Non-interactive runs (--yes, or no
# TTY) write commented placeholders and print instructions rather than blocking.
provision_backup(){
  local envf="$HOME/.config/engram/daemon.env"
  say "provisioning encrypted backups (restic)"
  if ! command -v restic >/dev/null 2>&1; then
    if command -v dnf >/dev/null 2>&1; then sudo dnf install -y restic >/dev/null 2>&1 || true
    elif command -v apt-get >/dev/null 2>&1; then sudo apt-get install -y restic >/dev/null 2>&1 || true; fi
  fi
  command -v restic >/dev/null 2>&1 || warn "restic not installed — install it, then set backup secrets in $envf"
  mkdir -p "$(dirname "$envf")"; touch "$envf"; chmod 600 "$envf"

  local have_pw have_bucket
  have_pw="$(grep -c '^ENGRAM_BACKUP_PASSWORD=' "$envf" 2>/dev/null || echo 0)"
  local endpoint bucket key_id key pw
  if [[ -t 0 && "$YES" != "1" ]]; then
    read -r -p "  B2/S3 endpoint [s3.us-west-004.backblazeb2.com]: " endpoint
    read -r -p "  bucket name: " bucket
    read -r -p "  application key id: " key_id
    read -r -s -p "  application key: " key; echo
    if [[ "$have_pw" == "0" ]]; then
      read -r -s -p "  restic password (blank = generate a strong one): " pw; echo
    fi
  fi
  endpoint="${endpoint:-s3.us-west-004.backblazeb2.com}"
  # Generate a password only when none exists AND none was typed. Print it ONCE.
  if [[ "$have_pw" == "0" && -z "${pw:-}" ]]; then
    pw="$(openssl rand -base64 33 2>/dev/null || head -c 33 /dev/urandom | base64)"
    warn "GENERATED restic password — store it NOW, it is the ONLY key to your backups:"
    printf '      %s\n' "$pw"
  fi
  {
    [[ "$have_pw" == "0" && -n "${pw:-}" ]] && echo "ENGRAM_BACKUP_PASSWORD=$pw"
    [[ -n "${key_id:-}" ]] && echo "ENGRAM_BACKUP_S3_KEY_ID=$key_id"
    [[ -n "${key:-}" ]] && echo "ENGRAM_BACKUP_S3_KEY=$key"
  } >> "$envf"
  chmod 600 "$envf"

  # Non-secret knobs into engram.yaml: enable, and the endpoint/bucket if given.
  if command -v python3 >/dev/null 2>&1; then
    python3 - "$CLAUDE/engram.yaml" "$endpoint" "${bucket:-}" <<'PYB' 2>/dev/null || warn "could not update engram.yaml backup block"
import sys
try:
    import yaml
except Exception:
    sys.exit(0)
path, endpoint, bucket = sys.argv[1], sys.argv[2], sys.argv[3]
try:
    cfg = yaml.safe_load(open(path)) or {}
except Exception:
    cfg = {}
b = cfg.get("backup") or {}
b["enabled"] = True
b.setdefault("provider", "b2")
b["endpoint"] = endpoint
if bucket:
    b["bucket"] = bucket
b.setdefault("prefix", "engram")
b.setdefault("retention", {"daily": 7, "weekly": 4, "monthly": 6})
b.setdefault("check_every_days", 7)
cfg["backup"] = b
yaml.safe_dump(cfg, open(path, "w"), default_flow_style=False, sort_keys=False)
PYB
  fi

  # Initialise the repo when we have enough to reach it.
  if command -v restic >/dev/null 2>&1 && grep -q '^ENGRAM_BACKUP_PASSWORD=' "$envf" && [[ -n "${bucket:-}" || -n "$(grep '^ENGRAM_BACKUP_REPO=' "$envf" 2>/dev/null)" ]]; then
    ( set -a; . "$envf"; set +a; ENGRAM_CONFIG="$CLAUDE/engram.yaml" python3 "$CLAUDE/engram_backup.py" init ) \
      && say "backup repository ready — the daemon will snapshot daily" \
      || warn "backup repo init did not complete; check the bucket + keys, then run: engram_backup.py init"
  else
    say "backup secrets recorded in $envf; set the bucket and run: engram_backup.py init"
  fi
}

# Stand up a SilverBullet browser editor per vault. Called only under
# --silverbullet. One container per tenant that has a vault, each mounting ONLY
# its own vault (isolation at the mount layer), bound to loopback and fronted by
# the Traefik gateway over the LAN/tailnet. Secrets (per-tenant SB_USER) live in
# ~/.config/engram/silverbullet.env (mode 600), NOT in the repo. The work tenants
# are read-only by default (set in the compose file).
provision_silverbullet(){
  local compose="$REPO/silverbullet/docker-compose.yml"
  local envf="$HOME/.config/engram/silverbullet.env"
  local suffix="${SB_HOST_SUFFIX:-home.arpa}"
  local dyn="${TRAEFIK_DYNAMIC_DIR:-/opt/gateway-stack/traefik/dynamic}"
  say "provisioning SilverBullet vault editors"
  if ! command -v docker >/dev/null 2>&1; then warn "docker not found — cannot run SilverBullet"; return; fi
  [[ -f "$compose" ]] || { warn "missing $compose"; return; }
  mkdir -p "$(dirname "$envf")"; touch "$envf"; chmod 600 "$envf"

  # Which tenants does the wiki serve? The preflight already asked the engine (the built
  # engram-app, else engram_addons.py): a tenant with a vault while addons.wiki is not
  # false. If that could not be read then (PyYAML was not installed yet), ask once more.
  local tenants
  [[ -n "$WSEL_VIA" ]] || read_wiki_selection "$CLAUDE/engram.yaml" || true
  tenants="$WSEL_TENANTS"
  [[ -n "$tenants" ]] || { warn "the wiki is on for no tenant (no 'vault:' configured, or it is unreadable) — nothing to serve"; return; }

  # One SB_USER per tenant, generated once and preserved. Service name wiki-<t>.
  #
  # The compose file ships a fixed set of services (the known tenants). A tenant
  # the compose has no service for is SKIPPED with a warning rather than silently
  # breaking `docker compose up` — and without this guard an all-unknown set would
  # leave `services` empty, which makes `up -d` start EVERY service. To add a new
  # tenant: add its block to silverbullet/docker-compose.yml and a port here.
  local services=() t var pw known
  for t in $tenants; do
    case "$t" in homelab|mjsv|bbhost|dseclab) known=1;; *) known=0;; esac
    if [[ "$known" == 0 ]]; then
      warn "tenant '$t' has no service in silverbullet/docker-compose.yml — skipping (add one to serve it)"
      continue
    fi
    var="SB_USER_$(printf '%s' "$t" | tr '[:lower:]-' '[:upper:]_')"
    if ! grep -q "^${var}=" "$envf" 2>/dev/null; then
      # Generate and STORE the password; do NOT echo it. Printing it would land
      # the secret in terminal scrollback, CI logs and transcript capture. The
      # operator retrieves it deliberately from the 0600 file.
      pw="$(openssl rand -base64 18 2>/dev/null || head -c 18 /dev/urandom | base64)"
      echo "${var}=admin:${pw}" >> "$envf"
      say "SilverBullet '$t': generated a login (user 'admin') — read it with: grep '^${var}=' $envf"
    fi
    services+=("wiki-${t}")
  done
  chmod 600 "$envf"
  if [[ ${#services[@]} -eq 0 ]]; then
    warn "no servable tenant (none match a compose service) — not starting SilverBullet"
    return 1
  fi

  # Order matters (codex #8): bring the backends UP first, then publish routes —
  # otherwise a failed `up` leaves live Traefik routes pointing at dead backends.
  docker compose --env-file "$envf" -f "$compose" pull "${services[@]}" >/dev/null 2>&1 || true
  if ! docker compose --env-file "$envf" -f "$compose" up -d "${services[@]}"; then
    warn "docker compose up did not complete for SilverBullet; routes NOT published. Check 'docker compose -f $compose logs'"
    return 1
  fi

  # Publish the Traefik routes only now, and ATOMICALLY (write + rename) so the
  # gateway's file-watcher never reads a half-written config.
  if [[ -d "$dyn" && -w "$dyn" ]]; then
    local tmp="$dyn/.silverbullet.yml.$$"
    { echo "http:"; echo "  services:"
      for t in $tenants; do
        local port; case "$t" in homelab) port=3011;; mjsv) port=3012;; bbhost) port=3013;; dseclab) port=3014;; *) port=0;; esac
        [[ "$port" == 0 ]] && continue
        echo "    sb-${t}: {loadBalancer: {servers: [{url: \"http://127.0.0.1:${port}\"}]}}"
      done
      echo "  routers:"
      for t in $tenants; do
        case "$t" in homelab|mjsv|bbhost|dseclab) ;; *) continue;; esac
        echo "    sb-${t}: {rule: \"Host(\`wiki-${t}.${suffix}\`)\", entryPoints: [websecure, websecure-v6], tls: {}, service: sb-${t}}"
      done
    } > "$tmp" && mv -f "$tmp" "$dyn/silverbullet.yml"
    say "published Traefik routes to $dyn/silverbullet.yml (wiki-<tenant>.${suffix})"
  else
    warn "gateway dynamic dir $dyn not writable — wire routes by hand from silverbullet/traefik-silverbullet.example.yml"
  fi

  for t in $tenants; do
    case "$t" in homelab|mjsv|bbhost|dseclab) say "  SilverBullet [$t] -> https://wiki-${t}.${suffix}";; esac
  done
  say "SilverBullet is tailnet-only (loopback + gateway). Edits are indexed on the daemon's next wiki pass."
}

# One web credential for the whole engram web surface. Called under --web-auth.
#
# The model (see silverbullet/engram-web-auth.example.yml): ONE user:password,
# enforced at the gateway for engram's atlas dashboard (whose config editor is
# otherwise open on the LAN) and as SilverBullet's own SB_USER for the editors —
# so a single credential logs into both, with no double prompt. It lives ONLY at
# the web layer: the loopback API, CLI, MCP and daemon never cross it.
provision_web_auth(){
  local dyn="${TRAEFIK_DYNAMIC_DIR:-/opt/gateway-stack/traefik/dynamic}"
  local sbenv="$HOME/.config/engram/silverbullet.env"
  local failed=0
  say "provisioning shared web auth (atlas + SilverBullet)"

  local user pw
  if [[ -t 0 && "$YES" != "1" ]]; then
    read -r -p "  web username [admin]: " user
    read -r -s -p "  web password (blank = generate): " pw; echo
  fi
  user="${user:-admin}"
  if [[ -z "${pw:-}" ]]; then
    pw="$(openssl rand -base64 15 2>/dev/null | tr -d '/+=' || head -c 15 /dev/urandom | base64 | tr -d '/+=')"
    say "generated the web password — read it with: grep '^ENGRAM_WEB_PASSWORD=' $sbenv"
  fi

  # Record the plaintext ONCE in the 0600 env file (not printed), so the operator
  # can retrieve it; it is also what SilverBullet's SB_USER needs (user:pass).
  # umask 077 so the temp never exists even briefly world-readable (it holds the
  # plaintext password).
  mkdir -p "$(dirname "$sbenv")"
  local old_umask; old_umask="$(umask)"; umask 077
  touch "$sbenv"; chmod 600 "$sbenv"
  local tmp; tmp="$(mktemp "$(dirname "$sbenv")/.sbenv.XXXXXX")"
  { echo "ENGRAM_WEB_USER=$user"; echo "ENGRAM_WEB_PASSWORD=$pw"
    grep -v '^ENGRAM_WEB_USER=\|^ENGRAM_WEB_PASSWORD=\|^SB_USER_' "$sbenv" 2>/dev/null || true
    # Sink 2: SilverBullet's SB_USER for every known tenant = the SAME credential.
    local T; for T in HOMELAB MJSV BBHOST DSECLAB; do echo "SB_USER_${T}=${user}:${pw}"; done
  } > "$tmp"
  mv -f "$tmp" "$sbenv"; chmod 600 "$sbenv"; umask "$old_umask"
  say "SilverBullet logins synced to the same credential (in $sbenv)"

  # Sink 1: the gateway. The middleware carries the bcrypt hash INLINE (like the
  # gateway's hermes.yml), NOT via usersFile — the gateway mounts individual
  # files, so a separate htpasswd would not be visible inside the traefik
  # container. Inline users in a file already under the mounted dynamic/ dir
  # needs no new mount. The '$' in a bcrypt hash is literal in a file-provider
  # config (unlike docker labels), so it is embedded verbatim.
  local hashline
  if command -v htpasswd >/dev/null 2>&1; then
    hashline="$(htpasswd -nbB "$user" "$pw")"
  else
    hashline="${user}:$(openssl passwd -apr1 "$pw")"
  fi
  if [[ -d "$dyn" && -w "$dyn" ]]; then
    # Atomic publish: write a temp in the SAME dir, then rename, so Traefik's
    # watcher never reads a half-written middleware.
    local mwtmp; mwtmp="$(mktemp "$dyn/.engram-web-auth.XXXXXX")"
    cat > "$mwtmp" <<EOF
# Generated by install.sh --web-auth. Inline bcrypt (no usersFile: the gateway
# mounts individual files, so a separate htpasswd would be invisible here).
http:
  middlewares:
    engram-auth:
      basicAuth:
        users:
          - "${hashline}"
        removeHeader: true
EOF
    mv -f "$mwtmp" "$dyn/engram-web-auth.yml"
    # Attach it to the EXISTING engram router in tls.yml (idempotent, backed up,
    # written atomically; a backup that cannot be taken aborts the patch).
    local tls="$dyn/tls.yml"
    if [[ -f "$tls" ]] && command -v python3 >/dev/null; then
      if cp -a "$tls" "$tls.engram-bak.$(date +%s)"; then
      python3 - "$tls" <<'PY' && say "attached engram-auth to the engram router" || { warn "did NOT secure the atlas router at $tls — add 'engram-auth' to its middlewares by hand (see message above)"; failed=1; }
import sys
p = sys.argv[1]
raw = open(p).read()

def apply(load, dump):
    d = load(raw)
    r = ((d.get("http") or {}).get("routers") or {}).get("engram")
    if r is None:
        print(f"no 'engram' router in {p}; nothing to patch", file=sys.stderr)
        return None
    mw = r.setdefault("middlewares", [])
    if "engram-auth" in mw:
        return raw  # idempotent: already attached, leave the file byte-for-byte
    mw.append("engram-auth")
    return dump(d)

# Prefer ruamel (round-trip: preserves comments, quoting and key order). This is
# a shared GATEWAY file that may carry operator comments, so a lossy rewrite is
# not acceptable.
out = None
try:
    from ruamel.yaml import YAML
    import io
    y = YAML()
    def _load(s):
        return y.load(s)
    def _dump(d):
        buf = io.StringIO(); y.dump(d, buf); return buf.getvalue()
    out = apply(_load, _dump)
except Exception:
    import yaml
    # pyyaml strips comments. Only safe when the file has none — otherwise refuse
    # and tell the operator exactly what to add, rather than silently mangling it.
    if any(line.lstrip().startswith("#") for line in raw.splitlines()):
        print("tls.yml has comments and ruamel.yaml is not installed; refusing a lossy\n"
              "rewrite. Add these two lines under the 'engram' router:\n"
              "      middlewares:\n        - engram-auth", file=sys.stderr)
        sys.exit(1)
    out = apply(yaml.safe_load, lambda d: yaml.safe_dump(d, default_flow_style=False, sort_keys=False))

if out is None:
    sys.exit(1)
# Atomic: write a sibling temp then rename, so Traefik's watcher never reads a
# partial router config.
import os, tempfile
fd, t = tempfile.mkstemp(dir=os.path.dirname(p) or ".", prefix=".tls.")
with os.fdopen(fd, "w") as f:
    f.write(out)
os.replace(t, p)
PY
      else
        warn "could not back up $tls — NOT patching it (atlas left unsecured). Add 'engram-auth' to the engram router by hand."; failed=1
      fi
    else
      warn "no $tls to patch — attach the engram-auth middleware to your engram router manually"; failed=1
    fi
  else
    warn "gateway dir $dyn not writable — atlas NOT secured. See silverbullet/engram-web-auth.example.yml to wire it by hand."; failed=1
  fi

  if [[ "$failed" == 0 ]]; then
    say "atlas dashboard now requires login at https://engram.${SB_HOST_SUFFIX:-home.arpa}"
  else
    warn "WEB AUTH INCOMPLETE: the atlas dashboard is NOT protected yet — act on the message(s) above."
  fi

  # If SilverBullet instances are already running, their SB_USER is baked into the
  # live container env; rotating the file does nothing until they are recreated.
  if command -v docker >/dev/null 2>&1 && [[ -f "$REPO/silverbullet/docker-compose.yml" ]]; then
    local running; running="$(docker compose --env-file "$sbenv" -f "$REPO/silverbullet/docker-compose.yml" ps --services --status running 2>/dev/null || true)"
    if [[ -n "$running" ]]; then
      say "recreating running SilverBullet instances so the new login takes effect"
      # shellcheck disable=SC2086
      docker compose --env-file "$sbenv" -f "$REPO/silverbullet/docker-compose.yml" up -d --force-recreate $running >/dev/null 2>&1 \
        || warn "could not recreate SilverBullet — restart it so the new SB_USER applies"
    fi
  fi

  say "web auth is gateway + web-app only — the loopback API, CLI, MCP and daemon are unaffected"
  return "$failed"
}

sync_service_binaries(){
  local unit path updated=0
  # The system-unit dir is overridable ONLY so the test can sandbox it. Without
  # this it was hardcoded, and the glob below scanned the live /etc/systemd/system
  # even under test — so running the suite copied the test's placeholder binary
  # over whatever real engram-app a unit here pointed at (e.g. /usr/local/bin).
  local sysdir="${ENGRAM_SYSTEMD_SYSTEM_DIR:-/etc/systemd/system}"
  for unit in "$sysdir"/engram-*.service "$HOME/.config/systemd/user"/engram-*.service; do
    [[ -f "$unit" ]] || continue
    while read -r path; do
      [[ -n "$path" ]] || continue
      # Already the installer-managed copy, or not ours to touch.
      [[ "$path" == "$CLAUDE/rust/engram-app" ]] && continue
      [[ -f "$path" ]] || continue
      install -m 0755 "${RUST_OUT:-$REPO/target/release}/engram-app" "$path" || continue
      command -v restorecon >/dev/null && restorecon "$path" 2>/dev/null
      say "refreshed $path (run by $(basename "$unit"))"
      updated=1
    done < <(grep -hoE '^ExecStart=[^ ]*/engram-app' "$unit" 2>/dev/null | sed 's/^ExecStart=//')
  done
  [[ "$updated" == 1 ]] && say "restart the API to pick it up: systemctl restart engram-api"
  return 0
}

# Warn (never fix) about an Atlas unit this install does not serve. The installer does not
# build, place or restart Atlas: it is a hand-deployed service, and atlas_api.py serves only
# the bundle of ITS OWN checkout (atlas/dist, whatever the unit's ENGRAM_UI_DIR says) and
# loads the helpers it needs from $CLAUDE. A unit that runs an atlas_api.py from another
# checkout keeps running that code; a checkout with no built bundle answers "UI not found".
warn_atlas_units(){
  local unit script real repo_atlas units=""
  local sysdir="${ENGRAM_SYSTEMD_SYSTEM_DIR:-/etc/systemd/system}"
  repo_atlas="$(readlink -f -- "$REPO/atlas" 2>/dev/null || printf '%s' "$REPO/atlas")"
  for unit in "$sysdir"/engram-*.service "$HOME/.config/systemd/user"/engram-*.service; do
    [[ -f "$unit" ]] || continue
    script="$(grep -h '^ExecStart=' "$unit" 2>/dev/null | grep -oE '[^[:space:]=]*atlas_api\.py' | head -n1 || true)"
    [[ -n "$script" ]] || continue
    units="$units $(basename "$unit")"
    real="$(readlink -f -- "$script" 2>/dev/null || printf '%s' "$script")"
    if [[ "$real" != "$repo_atlas"/* ]]; then
      warn "$(basename "$unit") runs $script, which is outside $REPO/atlas/. Atlas keeps running that checkout's code and bundle, not this one's. To serve this install: repoint ExecStart at $REPO/atlas/atlas_api.py (keep its ENGRAM_BIN and ENGRAM_GRAPH lines), build the bundle (cd $REPO/atlas && npm ci && npm run build), then systemctl daemon-reload && systemctl restart $(basename "$unit"). The installer does not do this for you."
    fi
  done
  if [[ -n "$units" && ! -f "$REPO/atlas/dist/index.html" ]]; then
    warn "$REPO/atlas/dist/index.html is missing, so an Atlas run from this checkout answers 'UI not found' (unit:${units}). Build it: cd $REPO/atlas && npm ci && npm run build, then restart the unit."
  fi
  return 0
}

# Install the Rust API and command-line migration tools built above. A failed build
# stopped the install (or, under best-effort, left the installed binaries alone), and a
# missing cargo is only a warning: the Python services stay installed during the staged
# cutover, so a missing Rust toolchain never turns an update into an outage.
if [[ "$RUST_BUILT" == 1 ]]; then
  mkdir -p "$CLAUDE/rust"
  for rust_bin in engram-app engram-embed engram-graph-copy engram-graph-query engram-graph-to-sqlite engram-index engram-lifecycle engram-mcp engram-native-graph-sync engram-recall engram-recall-hook engram-wiki-index; do
    # engram-embed only when THIS run built it: a target/release/engram-embed left by an
    # earlier default-feature build is stale. An already-installed copy is never deleted.
    [[ "$rust_bin" == engram-embed && "$EMBED_BUILT" != 1 ]] && continue
    # engram-wiki-index only where the wiki is on, or a copy is already there (see wiki_binary_wanted)
    [[ "$rust_bin" == engram-wiki-index ]] && ! wiki_binary_wanted && continue
    [[ -x "$RUST_OUT/$rust_bin" ]] && install -m 0755 "$RUST_OUT/$rust_bin" "$CLAUDE/rust/$rust_bin"
  done
  # Binaries retired with the Graphiti graph (1.5.0): drop copies left by older installs.
  rm -f "$CLAUDE/rust/engram-graph-compat" "$CLAUDE/rust/engram-graph-sync" \
        "$CLAUDE/rust/engram-graph-recall-eval" "$CLAUDE/rust/engram-tenant-migrate" \
        "$CLAUDE/rust/engram-graph-facts" "$CLAUDE/rust/graph_recall_eval.json"
  say "Rust executables installed into $CLAUDE/rust"
  sync_service_binaries
fi
warn_atlas_units

# ---- engram.yaml ----
if [[ -f "$CLAUDE/engram.yaml" ]]; then
  say "engram.yaml exists — preserving it (edit by hand to change backend/tier)"
  # UPDATE aid: surface top-level config keys that exist in the shipped example but
  # NOT in the user's config, so they can opt into new features after an update.
  # (Non-destructive — we never edit their file; missing keys fall back to code defaults.)
  # `addons` is deliberately NOT in the generic "copy the blocks you want" list: copying
  # the example's addons.graph would override the operator's graph.backend (see
  # note_addons_block_absent).
  NEWKEYS=""; ADDONS_ABSENT=0
  for k in $(grep -oE '^[a-z_]+:' "$REPO/engram.yaml.example" | tr -d ':' | sort -u); do
    grep -qE "^${k}:" "$CLAUDE/engram.yaml" && continue
    if [[ "$k" == addons ]]; then ADDONS_ABSENT=1; else NEWKEYS="$NEWKEYS $k"; fi
  done
  if [[ -n "$NEWKEYS" ]]; then
    warn "new config keys available since your engram.yaml was written:${NEWKEYS}"
    warn "  -> compare $REPO/engram.yaml.example and add the blocks you want (e.g. auto_curate, telegram)."
  fi
  [[ "$ADDONS_ABSENT" == 1 ]] && note_addons_block_absent "$CLAUDE/engram.yaml"
  # The graph is a SQLite file (the default). An install that still selects `native` or
  # `graphiti_compat` keeps loading, but its graph leg and its sync refuse to run; what to
  # do about it depends on which graph it holds (see warn_legacy_graph_backend).
  warn_legacy_graph_backend "$CLAUDE/engram.yaml"
else
  sed -e "s|^backend: .*|backend: $BACKEND|" \
      -e "s|^tier: .*|tier: $TIER|" \
      -e "s|host: \"http://localhost:11434\"|host: \"$OLLAMA_HOST\"|" \
      "$REPO/engram.yaml.example" > "$CLAUDE/engram.yaml"
  # --graph-addon on a fresh install: rewrite the example's `addons:` / `graph: sqlite` line
  # (the only place the installer ever writes the selection; an existing file is never edited).
  if [[ -n "$GRAPH_ADDON_FLAG" && "$GRAPH_ADDON_FLAG" != sqlite ]]; then
    if awk -v name="$GRAPH_ADDON_FLAG" '/^addons:/{ina=1; print; next} ina && /^[^[:space:]#]/{ina=0}
         ina && !done && /^[[:space:]]+graph:[[:space:]]*sqlite[[:space:]]*(#.*)?$/{print "  graph: " name; done=1; next} {print}
         END{exit done ? 0 : 1}' "$CLAUDE/engram.yaml" > "$CLAUDE/engram.yaml.tmp"; then
      mv "$CLAUDE/engram.yaml.tmp" "$CLAUDE/engram.yaml"
      say "engram.yaml: addons.graph: $GRAPH_ADDON_FLAG (--graph-addon)"
    else
      rm -f "$CLAUDE/engram.yaml.tmp" "$CLAUDE/engram.yaml"
      echo "[engram] error: engram.yaml.example has no 'addons: / graph: sqlite' line to rewrite for --graph-addon" >&2; exit 1
    fi
  fi
  # --vector-addon sqlite on a fresh install: the example carries the key as a comment in the
  # addons block (`# vector: qdrant`); the flag turns it into the selection. qdrant is the
  # default and needs no line.
  if [[ -n "$VECTOR_ADDON_FLAG" && "$VECTOR_ADDON_FLAG" != qdrant ]]; then
    if awk -v name="$VECTOR_ADDON_FLAG" '/^addons:/{ina=1; print; next} ina && /^[^[:space:]#]/{ina=0}
         ina && !done && /^[[:space:]]+#[[:space:]]*vector:[[:space:]]*qdrant([[:space:]]|$)/{print "  vector: " name; done=1; next} {print}
         END{exit done ? 0 : 1}' "$CLAUDE/engram.yaml" > "$CLAUDE/engram.yaml.tmp"; then
      mv "$CLAUDE/engram.yaml.tmp" "$CLAUDE/engram.yaml"
      say "engram.yaml: addons.vector: $VECTOR_ADDON_FLAG (--vector-addon)"
    else
      rm -f "$CLAUDE/engram.yaml.tmp" "$CLAUDE/engram.yaml"
      echo "[engram] error: engram.yaml.example has no commented '# vector: qdrant' line under addons: to rewrite for --vector-addon" >&2; exit 1
    fi
  fi
  # Flip the optional vector store on only when --vector was chosen: rewrite the
  # FIRST `enabled:` line inside the vector_store: block (robust to spacing).
  if [[ "$WANT_VECTOR" == yes ]]; then
    awk '/^vector_store:/{inv=1} inv && /^[[:space:]]+enabled:/{sub(/enabled:[[:space:]]*false/,"enabled: true"); inv=0} {print}' \
        "$CLAUDE/engram.yaml" > "$CLAUDE/engram.yaml.tmp" && mv "$CLAUDE/engram.yaml.tmp" "$CLAUDE/engram.yaml"
  fi
  say "wrote $CLAUDE/engram.yaml"
fi

# ---- storage env (opt-in GitHub sync) ----
# engram.env is sourced by memory_lib.sh, so it's where operators put pins —
# notably CLAUDE_MEMORY_SLUG (canonical store) and CLAUDE_MEMORY_USERNAME. We own
# only the CLAUDE_MEMORY_REPO line: PRESERVE every other line, because a re-install
# used to truncate the file (`>`) or delete it outright, silently dropping pins.
# The only lines this installer writes are blank/comment lines it preserves and ONE
# `export CLAUDE_MEMORY_REPO=<word>` assignment: the file stays inside the grammar the
# Python/Rust pin parsers accept (CONFIG.md, "engram.env grammar"). --repo is checked
# up front (see the storage prompts) so %q below never emits backslashes.
ENVF="$CLAUDE/engram.env"
PRESERVED_ENV="$(grep -vE '^[[:space:]]*export[[:space:]]+CLAUDE_MEMORY_REPO=' "$ENVF" 2>/dev/null || true)"
if [[ "$STORAGE" == github && -n "$REPO_REMOTE" ]]; then
  { printf 'export CLAUDE_MEMORY_REPO=%q\n' "$REPO_REMOTE"
    [[ -n "$PRESERVED_ENV" ]] && printf '%s\n' "$PRESERVED_ENV"; } > "$ENVF"
  say "GitHub sync -> $REPO_REMOTE (wrote $CLAUDE/engram.env; add the same export to your shell profile for interactive use)"
  command -v gh >/dev/null || warn "gh CLI not found — needed for GitHub sync"
elif [[ -n "$PRESERVED_ENV" ]]; then
  printf '%s\n' "$PRESERVED_ENV" > "$ENVF"      # drop only the remote, keep the pins
  say "storage: local-only (no remote sync; kept your other engram.env pins)"
else
  rm -f "$ENVF" 2>/dev/null || true
  say "storage: local-only (no remote sync)"
fi

# ---- canonical store slug ----
# Resolve ONCE, up here, so every later step targets the SAME store. This used to
# be computed far below (just before seeding), which meant the vector rebuild
# ran against whatever slug the child process defaulted to — on any install whose
# memories don't live under the $HOME-derived slug, that silently built a
# near-empty index and reported success.
# Precedence matches memory_lib.sh: operator pin (engram.env, sourced above via
# PRESERVED_ENV) > $CLAUDE_MEMORY_SLUG > $HOME-derived default.
[[ -f "$ENVF" ]] && source "$ENVF"
SLUG="${CLAUDE_MEMORY_SLUG:-$(printf '%s' "$HOME" | sed 's|/|-|g')}"
STORE="$CLAUDE/projects/$SLUG/memory"; mkdir -p "$STORE"
export CLAUDE_MEMORY_SLUG="$SLUG"   # child processes (vector_sync) must agree
say "memory store: $STORE"

# ---- python deps (engine) ----
if ! python3 -c "import yaml" 2>/dev/null; then
  say "installing pyyaml (engine dep)..."; python3 -m pip install --user -q pyyaml || warn "pip install pyyaml failed"
fi

# ---- the graph add-on: footprint (graphiti) or retire the Graphiti MCP (everything else) ----
# graphiti: .env, venv (uv), Neo4j (compose), the engram-graph MCP server. Another known
# add-on: the Python MCP server is gone (main's behaviour). Unknown selection: nothing.
graph_addon_apply

# Register Rust hybrid recall.
# The INSTALLATION paths are pinned into the entry (this install's config, which the
# server cannot otherwise know); the memory slug deliberately is NOT,
# because it is per-project and the server resolves it from the session's directory.
if command -v claude >/dev/null && [[ -x "$CLAUDE/rust/engram-mcp" ]]; then
  claude_config_note
  if ! claude mcp list 2>/dev/null | grep -q '^engram-rust'; then
    claude mcp add --scope user engram-rust \
      -e "ENGRAM_BIN=$CLAUDE" -e "ENGRAM_CONFIG=$CLAUDE/engram.yaml" \
      -- "$CLAUDE/rust/engram-mcp" \
      && say "registered Rust hybrid recall MCP server" \
      || warn "could not register engram-rust MCP server"
  else say "engram-rust MCP already registered"; fi
fi

# Other agents: opencode and Hermes get the same recall (and their sessions are harvested).
hermes_register engram "$CLAUDE/rust/engram-mcp" --slug "$SLUG"
hermes_soul
hermes_recall_hook
opencode_register

# ---- the vector index (optional) ----
# Which store serves it is addons.vector (vector_preflight): the Qdrant steps below run for
# Qdrant only. The embedded SQLite store has nothing to build, register or start: it is a file
# the Rust indexer writes. An unknown add-on name runs no vector step at all.
if [[ "$WANT_VECTOR" == yes && "$VECTOR_STORE" == sqlite ]]; then
  say "vector index: the embedded SQLite store (addons.vector: sqlite) — no Qdrant, no vector venv, no MCP server to register"
  # Seed it from the memories already on disk, best-effort: it needs the Rust indexer and a
  # reachable embedding endpoint, and the daemon's vector task indexes on its next pass anyway.
  if [[ -x "$CLAUDE/rust/engram-index" ]]; then
    if VOUT="$(CLAUDE_MEMORY_SLUG="$SLUG" "$CLAUDE/rust/engram-index" --config "$CLAUDE/engram.yaml" --rebuild 2>&1)"; then
      say "vector rebuild: ${VOUT##*$'\n'}"
    else
      warn "vector rebuild failed (is the embedding endpoint up? a tenanted install needs --tenant) — later: CLAUDE_MEMORY_SLUG=$SLUG $CLAUDE/rust/engram-index --config $CLAUDE/engram.yaml --rebuild"
    fi
  else
    warn "engram-index is not installed (no Rust build): the vector store stays empty until it is (re-run install.sh)"
  fi
elif [[ "$WANT_VECTOR" == yes && -z "$VECTOR_STORE" ]]; then
  say "vector index: addons.vector selects no known add-on — nothing built or registered"
elif [[ "$WANT_VECTOR" == yes ]]; then
  VVENV="$CLAUDE/vector/venv"
  if [[ ! -x "$VVENV/bin/python" ]]; then
    say "building vector venv (mcp, qdrant-client, fastembed)... this can take a few minutes"
    if python3 -m venv "$VVENV" && "$VVENV/bin/pip" install -q --upgrade pip && \
       "$VVENV/bin/pip" install -q "mcp[cli]" qdrant-client fastembed pyyaml; then
      say "vector venv ready"
    else
      warn "vector venv build failed — install mcp/qdrant-client/fastembed manually into $VVENV"
    fi
  fi
  if command -v claude >/dev/null && [[ -x "$VVENV/bin/python" ]]; then
    if ! claude mcp list 2>/dev/null | grep -q engram-vector; then
      claude mcp add --scope user engram-vector "$VVENV/bin/python" "$CLAUDE/vector/vector_mcp_server.py" \
        && say "registered engram-vector MCP server" || warn "claude mcp add failed (register manually later)"
    else say "engram-vector MCP already registered"; fi
  else warn "claude CLI or vector venv missing — skipping MCP registration (run 'claude mcp add' later)"; fi
  hermes_register engram-vector "$VVENV/bin/python" "$CLAUDE/vector/vector_mcp_server.py"
  # Hybrid recall (graph+vector+keyword) now lives in the engram-rust server, which
  # embeds the query once; the engram-vector server no longer runs its own recall leg.
  say "start Qdrant: cd $CLAUDE/vector && docker compose up -d"
  # Seed the index from any memories already on disk (best-effort; no-op if Qdrant
  # is down). Output is REPORTED, not swallowed: `2>/dev/null || true` hid both a
  # dead Qdrant and an empty-store rebuild, so a broken index looked like success.
  if [[ -x "$VVENV/bin/python" ]]; then
    if VOUT="$("$VVENV/bin/python" "$CLAUDE/vector/vector_sync.py" --rebuild 2>&1)"; then
      say "vector rebuild: ${VOUT##*$'\n'}"
      ONDISK="$(find "$STORE" -maxdepth 1 -name '*.md' ! -name 'MEMORY.md' 2>/dev/null | wc -l)"
      [[ "$ONDISK" -gt 0 && "$VOUT" != *"$ONDISK memory"* ]] && \
        warn "store has $ONDISK memories but the rebuild indexed a different count — check CLAUDE_MEMORY_SLUG (currently $SLUG)"
    else
      warn "vector rebuild failed (Qdrant not up yet?) — start it, then: CLAUDE_MEMORY_SLUG=$SLUG $VVENV/bin/python $CLAUDE/vector/vector_sync.py --rebuild"
    fi
  fi
fi

# ---- hooks ----
[[ -f "$SETTINGS" ]] || echo '{}' > "$SETTINGS"
if command -v jq >/dev/null; then
  merge_hook(){ jq --arg e "$1" --arg c "$2" '.hooks //= {} | .hooks[$e] //= [] |
      if ([.hooks[$e][]?|.hooks[]?|.command]|index($c))==null then .hooks[$e] += [{"hooks":[{"type":"command","command":$c}]}] else . end' \
      "$SETTINGS" > "$SETTINGS.tmp" && mv "$SETTINGS.tmp" "$SETTINGS"; }
  # replace_hook EVENT WANTED OBSOLETE...: add WANTED and remove the named
  # alternatives in ONE atomic rewrite.
  #
  # merge_hook only ever appends. An install that registered the Python recall hook
  # and later gained the Rust binary ended up running BOTH, each with its own
  # dedup state — duplicate work and duplicate injection on every prompt.
  replace_hook(){
    local event="$1" wanted="$2"; shift 2
    local drop; drop="$(printf '%s\n' "$@" | jq -R . | jq -s .)"
    jq --arg e "$event" --arg c "$wanted" --argjson drop "$drop" '
      .hooks //= {} | .hooks[$e] //= []
      # drop the obsolete commands wherever they sit in the nested shape
      | .hooks[$e] = [ .hooks[$e][]
          | if type == "object" and has("hooks")
            then .hooks = [ .hooks[] | select(.command as $cmd | ($drop | index($cmd)) == null) ]
            else . end
          | select((type == "object" and has("hooks") and (.hooks | length) == 0) | not) ]
      | if ([.hooks[$e][]?|.hooks[]?|.command]|index($c))==null
        then .hooks[$e] += [{"hooks":[{"type":"command","command":$c}]}] else . end' \
      "$SETTINGS" > "$SETTINGS.tmp" && mv "$SETTINGS.tmp" "$SETTINGS"
  }
  merge_hook SessionStart "$CLAUDE/memory_curate_check.sh"
  merge_hook SessionStart "$CLAUDE/codex-availability-warn.sh"
  merge_hook Stop "$CLAUDE/memory_agent.sh"
  merge_hook Stop "$CLAUDE/memory_session_curate.sh"
  # auto-recall: inject the memories relevant to each prompt (deduped per session).
  # Turn off with `recall.inject.enabled: false` in engram.yaml — no need to unmerge.
  # Exactly ONE recall hook must be registered. Whichever implementation is
  # chosen, the other is removed in the same rewrite.
  # The Rust hook is the only one: the Python recall hook was removed with the Graphiti
  # graph, so an install that registered it is migrated to the Rust one here.
  if [[ -x "$CLAUDE/rust/engram-recall-hook" ]]; then
    replace_hook UserPromptSubmit "$CLAUDE/rust/engram-recall-hook" \
      "$CLAUDE/hooks/memory-recall-inject.py"
  else
    warn "engram-recall-hook was not built (cargo missing?): no per-prompt recall hook registered"
  fi
  say "hooks merged into settings.json"
fi
codex_register

# ---- seed synthetic examples (only if store empty) ----
# SLUG/STORE resolved above, before the vector rebuild that depends on them.
if ! ls "$STORE"/*.md >/dev/null 2>&1; then
  if ls "$REPO"/examples/memory/*.md >/dev/null 2>&1; then
    cp "$REPO"/examples/memory/*.md "$STORE"/; say "seeded ${STORE} with synthetic examples"
  fi
fi

# ---- daemon ----
case "$DAEMON" in
  systemd)
    mkdir -p "$HOME/.config/systemd/user" "$HOME/.config/engram"
    DAEMON_ENV="$HOME/.config/engram/daemon.env"
    # PRESERVE operator secrets across re-installs (do NOT clobber them): the ccg key
    # and the Telegram approval-gate token/chat id live here and must survive.
    PRESERVED="$(grep -E '^(ENGRAM_CCG_KEY|ANTHROPIC_BASE_URL|TELEGRAM_BOT_TOKEN|TELEGRAM_CHAT_ID|ENGRAM_BACKUP_PASSWORD|ENGRAM_BACKUP_S3_KEY_ID|ENGRAM_BACKUP_S3_KEY|ENGRAM_BACKUP_REPO)=' "$DAEMON_ENV" 2>/dev/null || true)"
    # CLAUDE_MEMORY_SLUG must be here too: without it the daemon re-derives the
    # slug from $HOME and ignores an operator pin, so scheduled jobs index a
    # different store than the one interactive recall searches.
    # ENGRAM_TENANT, when the config declares tenants and one of them owns $SLUG.
    #
    # The API serves ONE identity per process and has no project directory to
    # derive it from — a service's working directory, and even its $HOME, say
    # nothing about which agent it belongs to. (The live engram-api unit sets no
    # HOME at all, so the derived slug there was "-", the slugification of "/".)
    # Naming it here keeps that explicit and visible to anyone reading the unit.
    # Store-scoped callers do not need it: the identity follows the slug.
    API_TENANT=""
    if [[ -f "$CLAUDE/engram.yaml" ]] && command -v python3 >/dev/null; then
      API_TENANT="$(python3 - "$CLAUDE/engram.yaml" "$SLUG" <<'PYT' 2>/dev/null || true
import sys
try:
    import yaml
except Exception:
    sys.exit(0)
try:
    cfg = yaml.safe_load(open(sys.argv[1])) or {}
except Exception:
    sys.exit(0)
for name, entry in (cfg.get("tenants") or {}).items():
    if sys.argv[2] in [str(s).strip() for s in ((entry or {}).get("slugs") or [])]:
        print(name)
        break
PYT
)"
    fi
    { echo "ENGRAM_BIN=$CLAUDE"; echo "ENGRAM_CONFIG=$CLAUDE/engram.yaml"; echo "ENGRAM_LOG_DIR=$CLAUDE/logs"; echo "CLAUDE_MEMORY_SLUG=$SLUG";
      [[ -n "$API_TENANT" ]] && echo "ENGRAM_TENANT=$API_TENANT";
      if [[ "$GRAPH_SELECTED" == graphiti ]]; then
        echo "ENGRAM_GRAPH=$CLAUDE/graph"; echo "ENGRAM_GRAPH_PYTHON=$CLAUDE/graph/venv/bin/python"
      fi
      [[ -x "$CLAUDE/vector/venv/bin/python" ]] && echo "ENGRAM_VECTOR_PYTHON=$CLAUDE/vector/venv/bin/python"; } > "$DAEMON_ENV"
    if [[ -n "$PRESERVED" ]]; then
      printf '%s\n' "$PRESERVED" >> "$DAEMON_ENV"
    else
      cat >> "$DAEMON_ENV" <<'DENV'

# ── Async approval gate (Telegram) — for the RISKY autonomous ops (skill installs,
#    Codex-deferred / lossy merges, purges). Optional but recommended.
#    1) Telegram: message @BotFather -> /newbot -> copy the token.
#    2) Uncomment + set below (message your bot once so it can learn your chat id;
#       engram_telegram_gate.py --poll will pick up the first message's chat id, or
#       set TELEGRAM_CHAT_ID explicitly). Keep this file mode 600.
# TELEGRAM_BOT_TOKEN=123456:AA...
# TELEGRAM_CHAT_ID=123456789
#
# ── cc-gateway backend key (only if engram.yaml has `backend: ccg`) ──
# ENGRAM_CCG_KEY=...
DENV
    fi
    chmod 600 "$DAEMON_ENV"
    sed "s|^ExecStart=.*|ExecStart=$PY $CLAUDE/engram-daemon.py --once|" "$REPO/daemon/engram.service" > "$HOME/.config/systemd/user/engram.service"
    sed "s|%h/.claude|$CLAUDE|g" "$REPO/daemon/engram-api.service" > "$HOME/.config/systemd/user/engram-api.service"
    cp "$REPO/daemon/engram.timer" "$HOME/.config/systemd/user/engram.timer"
    # Optional nightly Codex-gated curate+fixate APPLY (headless Claude). ExecStart is
    # templated to the real $CLAUDE path (honours ENGRAM_CLAUDE_HOME). Enabled (NOT
    # started) only when MEMORY_NIGHTLY_APPLY=1 — it moves memory unattended; opt in
    # once you trust the Codex gate + DRYRUN output.
    # Plain copy — the unit reads ENGRAM_BIN at runtime (no path templated into it).
    # daemon.env (written above) carries ENGRAM_BIN=$CLAUDE for alternate homes.
    if [[ -f "$REPO/daemon/memory-nightly-apply.timer" && -f "$REPO/daemon/memory-nightly-apply.service" ]]; then
      cp "$REPO/daemon/memory-nightly-apply.service" "$HOME/.config/systemd/user/memory-nightly-apply.service"
      cp "$REPO/daemon/memory-nightly-apply.timer" "$HOME/.config/systemd/user/memory-nightly-apply.timer"
    elif [[ "${MEMORY_NIGHTLY_APPLY:-0}" == "1" ]]; then
      warn "MEMORY_NIGHTLY_APPLY=1 but nightly units missing from repo — NOT enabling"
    fi
    # A host already running engram system-wide (engram-daemon.service --loop, plus
    # its own engram-api) must not ALSO get the per-user timer and API: the timer's
    # --once runs only ever lost the singleton lock (log noise every 30 min) and the
    # user API competed for 127.0.0.1:8787. Leave them off, and switch off any a
    # previous install enabled.
    USER_UNITS=1
    if systemctl is-enabled engram-daemon.service >/dev/null 2>&1; then
      USER_UNITS=0
      systemctl --user disable --now engram.timer engram-api.service >/dev/null 2>&1 || true
      say "system-level engram-daemon.service is enabled — per-user engram.timer + engram-api left off"
    fi
    if systemctl --user daemon-reload 2>/dev/null \
        && { (( USER_UNITS == 0 )) || systemctl --user enable --now engram.timer 2>/dev/null; }; then
      (( USER_UNITS )) && say "systemd timer enabled (engram.timer); 'sudo loginctl enable-linger $USER' to run when logged out"
      if (( USER_UNITS )) && [[ -x "$CLAUDE/rust/engram-app" ]]; then
        systemctl --user enable --now engram-api.service 2>/dev/null \
          && say "Rust API enabled on 127.0.0.1:8787" \
          || warn "could not enable engram-api.service"
      fi
      if [[ "${MEMORY_NIGHTLY_APPLY:-0}" == "1" ]]; then
        # enable --now is safe here: the timer is Persistent=false with a future
        # OnCalendar, so --now starts it ticking toward the next 03:37 and never
        # catch-up-runs an APPLY during install.
        if [[ -x "$CLAUDE/memory_nightly_apply.sh" && -f "$HOME/.config/systemd/user/memory-nightly-apply.timer" ]]; then
          systemctl --user enable --now memory-nightly-apply.timer 2>/dev/null \
            && say "nightly Codex-gated apply ENABLED (active; fires nightly at 03:37)" \
            || warn "could not enable memory-nightly-apply.timer"
        else warn "MEMORY_NIGHTLY_APPLY=1 but runner/timer artifacts missing — NOT enabled"; fi
      elif systemctl --user is-enabled memory-nightly-apply.timer >/dev/null 2>&1; then
        # Reinstall without opt-in must not silently leave a previously-enabled timer running.
        systemctl --user disable --now memory-nightly-apply.timer >/dev/null 2>&1 || true
        say "nightly apply timer DISABLED (MEMORY_NIGHTLY_APPLY not set this run)"
      else
        say "nightly apply installed but NOT enabled — set MEMORY_NIGHTLY_APPLY=1 to turn on"
      fi
    else warn "systemd --user unavailable here — units written; enable on the target host"; fi;;
  docker)
    say "docker daemon: cd $REPO/daemon && cp .env.example .env && \$EDITOR .env && docker compose up -d";;
  none) say "no daemon (run /memory-* commands manually, or set one up later)";;
esac

# Optional add-ons, gated ONLY on their own flags — NOT on the daemon mode. They
# were previously inside the systemd arm above, so `--backup`/`--silverbullet`
# silently did nothing under the default `--daemon none`. Each provision function
# creates and 0600s its own env file, so neither depends on daemon.env existing.
[[ "$WANT_BACKUP" == "yes" ]] && provision_backup
# Web auth BEFORE SilverBullet: it writes the shared SB_USER_* into
# silverbullet.env, which provision_silverbullet then honours (it only generates
# a password when one is absent), so a single credential logs into both.
[[ "$WANT_WEB_AUTH" == "yes" ]] && provision_web_auth
[[ "$WANT_SILVERBULLET" == "yes" ]] && provision_silverbullet

# The wiki add-on, as the preflight read it (nothing was placed or removed on its account).
if [[ -z "$WSEL_VIA" ]]; then say "wiki: not read (see the warning above)"
elif [[ "$WSEL_ON" == 1 ]]; then say "wiki: on for $(wc -w <<<"$WSEL_TENANTS" | tr -d ' ') tenant(s): $WSEL_TENANTS"
else say "wiki: off ($(wiki_why_off))"; fi
say "done. Restart Claude Code so it loads the new commands + MCP server."
say "To run engram AUTONOMOUSLY (unattended harvest/graduate/curate + Telegram approvals),"
say "see AUTONOMY.md — set the backend, the auto_* flags in engram.yaml, and the Telegram token in $HOME/.config/engram/daemon.env."
