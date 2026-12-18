#!/usr/bin/env python3
"""engram_addons.py: which add-on the config selects, for the code that has no Rust binary.

The daemon and Atlas read the graph selection with these pure functions. Atlas
answers a request without spawning a process, and the daemon must run on a box whose
Rust binaries are missing or stale, so neither can ask `engram-app addons list`.
Stdlib only.

The precedence rule and the two-entry alias table below are DUPLICATED from the Rust
side (crates/engram-addons, crates/engram-config `Config::graph_selection_from`) on
purpose. tests/fixtures/addon_aliases.json is the shared fixture: a Rust test and
tests/test_addons_config.py read the same rows, so the two copies cannot drift.

Selection precedence (first non-empty after trimming wins):

  ENGRAM_GRAPH_BACKEND  >  addons.graph  >  graph.backend  >  "sqlite"

Matching is exact after trimming: no case folding. `native` is the legacy spelling of
`neo4j` and `graphiti_compat` of `graphiti`, wherever they appear.

The vector store is a selection too, with no environment override and no legacy
spelling: `addons.vector` is `qdrant` (the default) or `sqlite` (the embedded store), the
file name of a SQLite store is `vector_db_name`, and the unknown-name hint is
`vector_refusal`; the fixture's `vector_*` rows pin all three. `vector_store.enabled`
still decides whether there is a vector leg at all.

The wiki is a mode, not a selection: `addons.wiki` is one install-wide switch
(`auto`, `true`, `false`) and a tenant is served when the mode is not off AND the tenant
declares a non-blank `vault:`. The word table, the problem texts and the per-tenant
result are the Rust side's (crates/engram-addons `WikiMode`, crates/engram-config
`Config::wiki_selection`), pinned by the fixture's `wiki_modes` and `wiki_cases`.

Store sync is a selection with an off word: `addons.sync` is `none` (the default) or `git`
(crates/engram-addons `SyncMode`, crates/engram-config `Config::sync_selection`, pinned by
the fixture's `sync_modes` and `sync_cases`). The `sync:` block itself (remote, branch, ...)
is read by bin/engram_sync.py, which this module does not know.
"""
from __future__ import annotations

GRAPH_ADDONS = ("sqlite", "neo4j", "graphiti")
GRAPH_ALIASES = {"native": "neo4j", "graphiti_compat": "graphiti"}

ENV_VAR = "ENGRAM_GRAPH_BACKEND"

# The vector add-ons, in the fixture's `vector_addons` order. `qdrant` is what an install
# that never wrote `addons.vector` runs, as before 2.1.
VECTOR_ADDONS = ("qdrant", "sqlite")
VECTOR_DEFAULT = "qdrant"

# The wiki modes, in the fixture's `wiki_modes.names` order. A mode is spelt by its
# canonical word and, for true/false, the YAML 1.1 boolean words: PyYAML reads an
# unquoted `yes` as a boolean and serde_yaml as a string, so both parsers accept the
# words either way and report the canonical one as `raw`.
WIKI_MODES = ("auto", "true", "false")
WIKI_DEFAULT = "auto"
WIKI_WORDS = {
    "auto": "auto",
    **{word: "true" for word in ("true", "True", "TRUE", "yes", "Yes", "YES", "on", "On", "ON")},
    **{word: "false" for word in ("false", "False", "FALSE", "no", "No", "NO", "off", "Off", "OFF")},
}

# Where wiki_source() says the mode came from. Same names as the shared fixture.
WIKI_SOURCE_ADDONS = "addons"
WIKI_SOURCE_DEFAULT = "default"

# The version of the reply `graph/memory_graph_recall.py --json-full` prints, which
# the Rust Graphiti recall leg checks before it parses anything: a script that
# predates the field, or a bare-array reply, is refused rather than guessed at.
# Mirrors GRAPH_CONTRACT_VERSION in crates/engram-addons; the shared fixture's
# `graph_contract_version` row pins the two. Bump both together, and only for a
# reply a previous reader cannot parse.
GRAPH_CONTRACT_VERSION = 1

# Where graph_source() says the selection came from. Same names as the shared fixture.
SOURCE_ENV = "env"
SOURCE_ADDONS = "addons"
SOURCE_GRAPH_BACKEND = "graph_backend"
SOURCE_DEFAULT = "default"


def _section(cfg, key):
    value = cfg.get(key) if isinstance(cfg, dict) else None
    return value if isinstance(value, dict) else {}


def _text(value) -> str:
    """A config value as trimmed text; anything but a string is 'not set'."""
    return value.strip() if isinstance(value, str) else ""


def _resolve(cfg, env=None):
    """(raw, source). `env` is a mapping (os.environ) or None for 'no override'."""
    if env is not None:
        value = _text(env.get(ENV_VAR))
        if value:
            return value, SOURCE_ENV
    value = _text(_section(cfg, "addons").get("graph"))
    if value:
        return value, SOURCE_ADDONS
    # graph.backend keeps its exact pre-2.0 reading (`... or "sqlite"`, then strip), so a
    # config that never mentions addons resolves as it always did.
    backend = _section(cfg, "graph").get("backend") or "sqlite"
    raw = str(backend).strip()
    # A graph.backend equal to the default cannot be told from an absent graph block.
    return raw, (SOURCE_DEFAULT if raw == "sqlite" else SOURCE_GRAPH_BACKEND)


GRAPH_BACKEND_VALUES = ("sqlite", "native", "graphiti_compat")


def config_error(cfg):
    """Why Rust would refuse to load this config's graph selection keys, or None.

    Rust types `addons:` strictly: it must be a mapping (or empty/null), and
    `addons.graph` a string (or null). `addons: sqlite` and `addons: {graph: 3}` do not
    load there, so nothing Rust runs would honour the file. `graph:` must be a mapping
    (or null) and, when present, `graph.backend` a string that `Config::validate` accepts: exactly
    one of sqlite, native, graphiti_compat (no trimming, no case folding; `neo4j` is
    valid only under `addons.graph`). Treating any of these as "unset" here would let the
    Python daemon sync a SQLite graph on a config the rest of engram rejects. The
    `unloadable_cases` rows of tests/fixtures/addon_aliases.json pin both sides to the
    same table.
    """
    if not isinstance(cfg, dict):
        return None
    if cfg.get("addons") is not None:
        addons = cfg["addons"]
        if not isinstance(addons, dict):
            return "addons must be a mapping such as `addons: {graph: sqlite}`, not %s" % (
                type(addons).__name__)
        if addons.get("graph") is not None and not isinstance(addons["graph"], str):
            return "addons.graph must be a string (a graph add-on name), not %s" % (
                type(addons["graph"]).__name__)
        if addons.get("vector") is not None and not isinstance(addons["vector"], str):
            return "addons.vector must be a string (a vector add-on name), not %s" % (
                type(addons["vector"]).__name__)
    if cfg.get("graph") is not None:
        graph = cfg["graph"]
        if not isinstance(graph, dict):
            return "graph must be a mapping such as `graph: {backend: sqlite}`, not %s" % (
                type(graph).__name__)
        if "backend" in graph:
            backend = graph["backend"]
            if not isinstance(backend, str):
                return "graph.backend must be a string (one of %s), not %s" % (
                    ", ".join(GRAPH_BACKEND_VALUES), type(backend).__name__)
            if backend not in GRAPH_BACKEND_VALUES:
                return "graph.backend must be one of %s, not '%s'" % (
                    ", ".join(GRAPH_BACKEND_VALUES), backend)
    return None


def graph_raw(cfg: dict, env=None) -> str:
    """The selected graph value as written, trimmed (aliases NOT resolved)."""
    return _resolve(cfg, env)[0]


def graph_source(cfg: dict, env=None) -> str:
    """Where graph_raw() read the selection: env | addons | graph_backend | default."""
    return _resolve(cfg, env)[1]


def canonical_graph_addon(raw: str):
    """The canonical add-on name for a raw spelling, or None when it is unknown."""
    name = GRAPH_ALIASES.get(raw, raw)
    return name if name in GRAPH_ADDONS else None


def graph_addon(cfg: dict, env=None):
    """The canonical add-on name the config selects; None for a name not known here."""
    return canonical_graph_addon(graph_raw(cfg, env))


def _legacy_native_message(raw: str) -> str:
    # Byte-identical to engram_config::Graph::legacy_message, the 1.5.0 text.
    return ("graph.backend: %s was removed in 1.5.0. Copy the graph once with "
            "`engram-graph-to-sqlite`, then set graph.backend: sqlite" % raw)


def graph_refusal(cfg: dict, env=None):
    """Why the graph leg cannot run on this config, or None for sqlite.

    A config whose `addons:` block Rust refuses to load (config_error) is refused first.
    The Python side builds no add-on, so anything but sqlite is refused; the daemon
    does not call this for a neo4j selection either (the Rust sync it runs says whether
    its binary has the add-on). The daemon
    does not call this for a graphiti selection: it serves that add-on itself, with the
    Python writer in the add-on venv (daemon `task_graph`), and asks here only for
    every other selection. The graphiti text below is the Rust hint's twin, for a caller
    that wants to say what a binary built without the feature does. The wording
    mirrors crates/engram-graph `not_built` (the Rust hint) and is source-aware:

    * a Graphiti graph is never pointed at `engram-graph-to-sqlite`, which copies only
      native Engram* graphs and would leave an empty SQLite graph beside the Graphiti
      one; the hint says the add-on is not built in and the Graphiti graph is untouched;
    * the copy tool is advised for Neo4j only, and the legacy `native` spelling under
      `graph.backend` keeps the 1.5.0 text byte for byte;
    * under ENGRAM_GRAPH_BACKEND (which beats addons.graph) every hint says to unset
      the variable or set it to sqlite, never a config key the variable would override.
    """
    error = config_error(cfg)
    if error:
        # Rust cannot load this file at all, whatever ENGRAM_GRAPH_BACKEND says.
        return "engram.yaml does not load: %s. Fix it; the graph leg is off until then" % error
    raw, source = _resolve(cfg, env)
    addon = canonical_graph_addon(raw)
    if addon == "sqlite":
        return None
    if addon is None:
        return "unknown graph add-on '%s' (known: %s)" % (raw, ", ".join(GRAPH_ADDONS))
    named = ("graph add-on '%s'" % raw if raw == addon
             else "graph add-on '%s' (%s)" % (raw, addon))
    switch = ("unset ENGRAM_GRAPH_BACKEND or set it to sqlite" if source == SOURCE_ENV
              else "set addons.graph: sqlite")
    if addon == "graphiti":
        return ("%s is not built into this engram, so the graph leg is off. The existing "
                "Graphiti graph is not read, written or changed. To use the built-in SQLite "
                "graph instead (it starts empty), %s; to keep Graphiti, rebuild with the "
                "`graphiti` feature (install.sh does this when addons.graph selects it)"
                % (named, switch))
    if source == SOURCE_GRAPH_BACKEND and raw in GRAPH_ALIASES:
        return _legacy_native_message(raw)
    return ("%s is not built into this engram; to keep it, rebuild with the `neo4j` "
            "feature (install.sh builds it when neo4j is selected), or copy it once with "
            "`engram-graph-to-sqlite`, then %s" % (named, switch))


# ---- the vector add-on -------------------------------------------------------
def vector_raw(cfg) -> str:
    """The selected vector value as written, trimmed: `addons.vector` when it is a
    non-blank string, else the default (`qdrant`)."""
    value = _text(_section(cfg, "addons").get("vector"))
    return value or VECTOR_DEFAULT


def vector_source(cfg) -> str:
    """Where vector_raw() read the selection: addons | default."""
    return SOURCE_ADDONS if _text(_section(cfg, "addons").get("vector")) else SOURCE_DEFAULT


def vector_addon(cfg):
    """The canonical vector add-on the config selects (matching trims and is exact);
    None for a name not known here."""
    raw = vector_raw(cfg)
    return raw if raw in VECTOR_ADDONS else None


def vector_refusal(cfg):
    """Why the vector leg cannot run on this config's `addons.vector`, or None. Only an
    unknown name is refused; the text is crates/engram-config
    `VectorSelection::refusal`'s, byte for byte (the fixture's `vector_unknown_hint`)."""
    if vector_addon(cfg) is not None:
        return None
    return ("unknown vector add-on '%s' (known: %s); set addons.vector: sqlite or "
            "addons.vector: qdrant. The vector leg is off until then"
            % (vector_raw(cfg), ", ".join(VECTOR_ADDONS)))


def vector_db_name(collection: str) -> str:
    """The file a SQLite vector store lives in, `index/<this>` next to the config: the
    collection percent-encoded byte by byte, as crates/engram-paths `vector_db_name`
    does (the fixture's `vector_db_names` pin both)."""
    from urllib.parse import quote
    return "vector-" + quote(collection, safe="") + ".db"


# ---- the wiki add-on --------------------------------------------------------
def _wiki_resolve(cfg):
    """(mode, raw, source): mode is "auto" | "true" | "false", or None for a value that
    is not a mode (raw is then its trimmed text, a number as text, `(a list)` or
    `(a mapping)`). Never raises: an unknown value loads with the wiki off."""
    value = _section(cfg, "addons").get("wiki")
    # bool before int: a Python bool is an int
    if value is None:
        return WIKI_DEFAULT, WIKI_DEFAULT, WIKI_SOURCE_DEFAULT
    if isinstance(value, bool):
        mode = "true" if value else "false"
        return mode, mode, WIKI_SOURCE_ADDONS
    if isinstance(value, str):
        text = value.strip()
        if not text:
            return WIKI_DEFAULT, WIKI_DEFAULT, WIKI_SOURCE_DEFAULT
        mode = WIKI_WORDS.get(text)
        return mode, (mode if mode else text), WIKI_SOURCE_ADDONS
    if isinstance(value, (list, tuple)):
        return None, "(a list)", WIKI_SOURCE_ADDONS
    if isinstance(value, dict):
        return None, "(a mapping)", WIKI_SOURCE_ADDONS
    return None, str(value), WIKI_SOURCE_ADDONS


def wiki_raw(cfg) -> str:
    """The `raw` column of the value grammar: the canonical word whenever the value is a
    mode, else its trimmed text. Whichever authority answers, it prints the same."""
    return _wiki_resolve(cfg)[1]


def wiki_mode(cfg):
    """"auto" | "true" | "false", or None for a value that is not a mode."""
    return _wiki_resolve(cfg)[0]


def wiki_source(cfg) -> str:
    """Where wiki_mode() read the mode: addons | default."""
    return _wiki_resolve(cfg)[2]


def _has_vault(tenant) -> bool:
    """A tenant's `vault` counts only when it is a non-blank string."""
    return isinstance(tenant, dict) and bool(_text(tenant.get("vault")))


def _tenants(cfg) -> dict:
    tenants = cfg.get("tenants") if isinstance(cfg, dict) else None
    return tenants if isinstance(tenants, dict) else {}


def wiki_vaults(cfg) -> list:
    """Sorted names of the tenants that declare a vault, whatever the mode says."""
    return sorted(str(name) for name, tenant in _tenants(cfg).items() if _has_vault(tenant))


def wiki_tenants(cfg) -> list:
    """Sorted names of the tenants the wiki is on for: the mode is not off AND the
    tenant has a vault. [] when the wiki is off, the mode is unknown, there are no
    tenants, or the config does not load (config_error)."""
    if config_error(cfg):
        return []
    mode = wiki_mode(cfg)
    if mode not in ("auto", "true"):
        return []
    return wiki_vaults(cfg)


def wiki_on(cfg, tenant) -> bool:
    """Whether the wiki is on for one tenant."""
    return tenant in wiki_tenants(cfg)


def wiki_problem(cfg):
    """Why the wiki cannot do what `addons.wiki` asks, or None: a value that is not a
    mode, or `true` while no tenant declares a vault (`auto` with none is silent). The
    texts are crates/engram-config `Config::wiki_problem`'s, byte for byte. None as well
    for a config that does not load: that is reported by config_error, not by this."""
    if config_error(cfg):
        return None
    mode, raw, _ = _wiki_resolve(cfg)
    if mode is None:
        return ("addons.wiki: unrecognised value '%s' (use auto, true or false); "
                "the wiki is off until it is fixed" % raw)
    if mode == "true" and not any(_has_vault(t) for t in _tenants(cfg).values()):
        return "addons.wiki is true but no tenant declares a vault, so the wiki has nothing to serve"
    return None


# ---- the embed providers ----------------------------------------------------
# The embed rows of the registry besides `onnx` (the engram-embed server, which no
# config key selects): one per `embed.provider` value. Mirrors crates/engram-addons
# `embed` and `Config::embed_provider`; tests/fixtures/embed_providers.json pins both.
EMBED_PROVIDERS = ("llama_cpp", "ollama", "fastembed")
EMBED_ALIASES = {"openai": "llama_cpp"}


def embed_provider(cfg) -> str:
    """The effective embedding provider: an explicit `embed.provider` (trimmed, case
    folded, `openai` an alias of `llama_cpp`), else `ollama` while the generation
    `backend` is ollama (the default), else `fastembed`. A value that names no
    provider counts as none. Same rule as `engram_llm._embed_provider`."""
    embed = _section(cfg, "embed")
    value = embed.get("provider")
    name = value.strip().lower() if isinstance(value, str) else ""
    name = EMBED_ALIASES.get(name, name)
    if name in EMBED_PROVIDERS:
        return name
    backend = cfg.get("backend") if isinstance(cfg, dict) else None
    backend = (str(backend).strip().lower() if backend else "") or "ollama"
    return "ollama" if backend == "ollama" else "fastembed"


# ---- the rerank add-on ------------------------------------------------------
# `addons.rerank` selects a cross-encoder that re-scores the fused recall candidates:
# `none` (the default) or `llama_cpp`. Like the wiki, any YAML value loads; a value that
# names no add-on leaves reranking off and is reported. The words and the problem texts
# are crates/engram-config `Config::rerank_selection` / `rerank_problem`'s, pinned by
# tests/fixtures/addon_rerank.json (read by tests/test_addons_rerank.py). Reranking
# itself runs only in the Rust binaries; nothing in Python calls the server.
RERANK_ADDONS = ("none", "llama_cpp")
RERANK_DEFAULT = "none"
RERANK_SOURCE_ADDONS = "addons"
RERANK_SOURCE_DEFAULT = "default"


def _rerank_resolve(cfg):
    """(addon, raw, source): addon is a canonical name, or None for a value that names
    no add-on (raw is then its trimmed text, a number as text, `(a list)` or
    `(a mapping)`). Never raises."""
    value = _section(cfg, "addons").get("rerank")
    if value is None:
        return RERANK_DEFAULT, RERANK_DEFAULT, RERANK_SOURCE_DEFAULT
    # bool before int: a Python bool is an int
    if isinstance(value, bool):
        if value:
            return None, "true", RERANK_SOURCE_ADDONS
        return "none", "none", RERANK_SOURCE_ADDONS
    if isinstance(value, str):
        text = value.strip()
        if not text:
            return RERANK_DEFAULT, RERANK_DEFAULT, RERANK_SOURCE_DEFAULT
        if text in RERANK_ADDONS:
            return text, text, RERANK_SOURCE_ADDONS
        return None, text, RERANK_SOURCE_ADDONS
    if isinstance(value, (list, tuple)):
        return None, "(a list)", RERANK_SOURCE_ADDONS
    if isinstance(value, dict):
        return None, "(a mapping)", RERANK_SOURCE_ADDONS
    return None, str(value), RERANK_SOURCE_ADDONS


def rerank_raw(cfg) -> str:
    """The canonical word whenever the value names an add-on, else its trimmed text."""
    return _rerank_resolve(cfg)[1]


def rerank_addon(cfg):
    """"none" | "llama_cpp", or None for a value that names no add-on."""
    return _rerank_resolve(cfg)[0]


def rerank_source(cfg) -> str:
    """Where rerank_addon() read the selection: addons | default."""
    return _rerank_resolve(cfg)[2]


def rerank_problem(cfg):
    """Why `addons.rerank` cannot do what it asks, or None: a name no add-on has, or
    `llama_cpp` with no `rerank.url`. The texts are `Config::rerank_problem`'s, byte
    for byte. None as well for a config that does not load (see config_error)."""
    if config_error(cfg):
        return None
    addon, raw, _ = _rerank_resolve(cfg)
    if addon is None:
        return ("addons.rerank: unknown rerank add-on '%s' (known: %s); "
                "reranking is off until it is fixed" % (raw, ", ".join(RERANK_ADDONS)))
    if addon == "llama_cpp" and not _text(_section(cfg, "rerank").get("url")):
        return ("addons.rerank is llama_cpp but rerank.url is not set; reranking is off "
                "until it is")
    return None


# ---- the observe add-ons ----------------------------------------------------
# `addons.observe` is a SET of add-on names (a list, or one comma-separated string);
# the default is the empty set. Twin of crates/engram-config `Config::observe_selection`
# and `observe_problem`, pinned by tests/fixtures/observe_cases.json.
OBSERVE_ADDONS = ("log", "prometheus")
OBSERVE_NONE_WORD = "none"
OBSERVE_SOURCE_ADDONS = "addons"
OBSERVE_SOURCE_DEFAULT = "default"
# PyYAML reads these as booleans and serde_yaml as strings; both sides map them alike.
_YAML11_TRUE = ("true", "True", "TRUE", "yes", "Yes", "YES", "on", "On", "ON")
_YAML11_FALSE = ("false", "False", "FALSE", "no", "No", "NO", "off", "Off", "OFF")


def _observe_describe(value) -> str:
    """One `addons.observe` entry as the text a problem names it by."""
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, str):
        text = value.strip()
        if text in _YAML11_TRUE:
            return "true"
        if text in _YAML11_FALSE:
            return "false"
        return text
    if value is None:
        return "null"
    if isinstance(value, (list, tuple)):
        return "(a list)"
    if isinstance(value, dict):
        return "(a mapping)"
    return str(value)


def observe_selection(cfg):
    """(enabled, unknown, source): the observe add-ons that are on (registry order, no
    duplicates), the entries that are not observe add-ons (ignored), and where the answer
    came from (`addons` | `default`). Never raises."""
    value = _section(cfg, "addons").get("observe")
    entries = []
    if value is None:
        return [], [], OBSERVE_SOURCE_DEFAULT
    if isinstance(value, bool):
        if value:
            entries = ["true"]
    elif isinstance(value, str):
        text = value.strip()
        if not text:
            return [], [], OBSERVE_SOURCE_DEFAULT
        if text != OBSERVE_NONE_WORD and text not in _YAML11_FALSE:
            entries = [_observe_describe(part) for part in text.split(",") if part.strip()]
    elif isinstance(value, (list, tuple)):
        entries = [_observe_describe(item) for item in value]
    else:
        entries = [_observe_describe(value)]
    enabled, unknown = set(), []
    for entry in entries:
        if entry in OBSERVE_ADDONS:
            enabled.add(entry)
        elif entry not in unknown:
            unknown.append(entry)
    return [name for name in OBSERVE_ADDONS if name in enabled], unknown, OBSERVE_SOURCE_ADDONS


def observe_enabled(cfg, name: str) -> bool:
    """Whether one observe add-on (`log`, `prometheus`) is on."""
    return name in observe_selection(cfg)[0]


def observe_problem(cfg):
    """Why `addons.observe` does not do what it asks, or None. Byte-identical to
    crates/engram-config `Config::observe_problem`. None as well for a config that does
    not load: that is reported by config_error."""
    if config_error(cfg):
        return None
    enabled, unknown, _ = observe_selection(cfg)
    if unknown:
        names = ", ".join("'%s'" % name for name in unknown)
        return ("addons.observe: unrecognised %s (use log, prometheus, or none); %s ignored"
                % (names, "it is" if len(unknown) == 1 else "they are"))
    if "prometheus" in enabled and "log" not in enabled:
        return ("addons.observe has prometheus without log: /metrics is derived from the "
                "recall log, so it has nothing to report")
    return None


# ---- the store-sync add-on --------------------------------------------------
SYNC_MODES = ("none", "git")
SYNC_DEFAULT = "none"
# `none` also takes the YAML 1.1 false words: PyYAML reads an unquoted `off` as a boolean
# and serde_yaml as a string, so both parsers accept them either way.
SYNC_WORDS = {
    "git": "git",
    **{word: "none" for word in ("none", "false", "False", "FALSE", "no", "No", "NO",
                                  "off", "Off", "OFF")},
}
_YAML_TRUE_WORDS = ("true", "True", "TRUE", "yes", "Yes", "YES", "on", "On", "ON")

# Where sync_source() says the mode came from. Same names as the shared fixture.
SYNC_SOURCE_ADDONS = "addons"
SYNC_SOURCE_DEFAULT = "default"


def _sync_resolve(cfg):
    """(mode, raw, source): mode is "none" | "git", or None for a value that is not a
    mode (raw is then its trimmed text, a number as text, `true` for a boolean true or
    one of the YAML 1.1 true words, `(a list)` or `(a mapping)`). Never raises: an
    unknown value loads with sync off."""
    value = _section(cfg, "addons").get("sync")
    default = (SYNC_DEFAULT, SYNC_DEFAULT, SYNC_SOURCE_DEFAULT)
    if value is None:
        return default
    if isinstance(value, bool):  # before int: a Python bool is an int
        return ("none", "none", SYNC_SOURCE_ADDONS) if not value else (None, "true", SYNC_SOURCE_ADDONS)
    if isinstance(value, str):
        text = value.strip()
        if not text:
            return default
        mode = SYNC_WORDS.get(text)
        if mode:
            return mode, mode, SYNC_SOURCE_ADDONS
        return None, ("true" if text in _YAML_TRUE_WORDS else text), SYNC_SOURCE_ADDONS
    if isinstance(value, (list, tuple)):
        return None, "(a list)", SYNC_SOURCE_ADDONS
    if isinstance(value, dict):
        return None, "(a mapping)", SYNC_SOURCE_ADDONS
    return None, str(value), SYNC_SOURCE_ADDONS


def sync_raw(cfg) -> str:
    """The `raw` column of the value grammar: the canonical word whenever the value is a
    mode, else its trimmed text."""
    return _sync_resolve(cfg)[1]


def sync_mode(cfg):
    """"none" | "git", or None for a value that is not a mode."""
    return _sync_resolve(cfg)[0]


def sync_source(cfg) -> str:
    """Where sync_mode() read the mode: addons | default."""
    return _sync_resolve(cfg)[2]


def sync_enabled(cfg) -> bool:
    """Whether the daemon's `sync` task has work: `addons.sync: git` on a config that
    loads. An unknown value is off, never a guess."""
    return not config_error(cfg) and sync_mode(cfg) == "git"


def sync_problem(cfg):
    """Why sync cannot do what `addons.sync` asks, or None: a value that is not a mode.
    The text is crates/engram-config `Config::sync_problem`'s, byte for byte. None as
    well for a config that does not load: that is reported by config_error."""
    if config_error(cfg):
        return None
    mode, raw, _ = _sync_resolve(cfg)
    if mode is None:
        return ("addons.sync: unrecognised value '%s' (use none or git); "
                "sync is off until it is fixed" % raw)
    return None
