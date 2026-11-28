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
"""
from __future__ import annotations

GRAPH_ADDONS = ("sqlite", "neo4j", "graphiti")
GRAPH_ALIASES = {"native": "neo4j", "graphiti_compat": "graphiti"}

ENV_VAR = "ENGRAM_GRAPH_BACKEND"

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
    """Why the graph leg cannot run on this selection, or None for sqlite.

    The Python side builds no add-on, so anything but sqlite is refused. The wording
    mirrors crates/engram-graph `not_built` (the Rust hint) and is source-aware:

    * a Graphiti graph is never pointed at `engram-graph-to-sqlite`, which copies only
      native Engram* graphs and would leave an empty SQLite graph beside the Graphiti
      one; the hint says the add-on is not built in and the Graphiti graph is untouched;
    * the copy tool is advised for Neo4j only, and the legacy `native` spelling under
      `graph.backend` keeps the 1.5.0 text byte for byte;
    * under ENGRAM_GRAPH_BACKEND (which beats addons.graph) every hint says to unset
      the variable or set it to sqlite, never a config key the variable would override.
    """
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
                "graph instead (it starts empty), %s; to keep Graphiti, run an engram "
                "build that includes the graphiti add-on" % (named, switch))
    if source == SOURCE_GRAPH_BACKEND and raw in GRAPH_ALIASES:
        return _legacy_native_message(raw)
    return ("%s is not built into this engram; copy it once with "
            "`engram-graph-to-sqlite`, then %s" % (named, switch))
