#!/usr/bin/env python3
"""The add-on selection as the Python side reads it (bin/engram_addons.py).

The daemon and Atlas resolve the graph add-on without the Rust binary. The precedence
rule and the alias table are duplicated from crates/engram-config on purpose, and
tests/fixtures/addon_aliases.json is the shared table: the Rust tests read the same
rows (engram-addons names/aliases, engram-config Config::graph_selection_from).

Covers:
  * fixture parity of graph_raw / graph_addon / graph_source;
  * fixture parity of the wiki mode (`wiki_modes`, `wiki_cases`): the word table, the
    canonical `raw`, the source, the tenants the wiki is on for and the problem text;
  * fixture parity of the store-sync mode (`sync_modes`, `sync_cases`): the word table, the
    canonical `raw`, the source and the problem text;
  * the operator hint for a selection this install cannot run (graph_refusal), which
    is source-aware and never recommends engram-graph-to-sqlite for a Graphiti graph;
  * the daemon: graph_backend() honours addons.graph, task_graph() refuses a non-sqlite
    selection, runs nothing and logs the right advice;
  * Atlas: the editor shows the selection like the daemon reads it (canonical name when
    known). Its Python fallback (the Rust API is down) accepts only an UNCHANGED graph
    selection, writes no graph key, and refuses a change; the Rust editor's answer
    (`graph_addons`, `graph_switch`) reaches the page in camelCase, and a save's
    `confirm_graph_switch` is forwarded untouched.
"""
import importlib.util
import json
import os
import sys
import tempfile
import types
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parent.parent
FIXTURE = json.loads((ROOT / "tests" / "fixtures" / "addon_aliases.json").read_text())
FAILURES = []

STUB_API = '''
import memory_ai


class _App:
    def __getattr__(self, name):
        return lambda *a, **k: (lambda fn: fn)


app = _App()
'''


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


def install(home, with_addons=True):
    """bin/*.py copied into ~/.claude, as install.sh places them."""
    claude = Path(home) / ".claude"
    claude.mkdir(parents=True, exist_ok=True)
    for f in (ROOT / "bin").glob("*.py"):
        if f.name == "engram_addons.py" and not with_addons:
            continue
        (claude / f.name).write_bytes(f.read_bytes())
    if not with_addons and (claude / "engram_addons.py").exists():
        (claude / "engram_addons.py").unlink()
    os.environ["HOME"] = str(home)
    os.environ["ENGRAM_BIN"] = str(claude)
    os.environ["ENGRAM_CONFIG"] = str(claude / "engram.yaml")
    os.environ["ENGRAM_LOG_DIR"] = str(claude / "logs")  # never the real ~/.claude/logs
    os.environ.pop("ENGRAM_GRAPH_BACKEND", None)
    os.environ.pop("CLAUDE_MEMORY_SLUG", None)
    if str(claude) not in sys.path:
        sys.path.insert(0, str(claude))
    return claude


def write_config(claude, text):
    (claude / "engram.yaml").write_text(text)


addons = load("engram_addons_under_test", ROOT / "bin" / "engram_addons.py")


# ---- fixture parity --------------------------------------------------------
def test_tables_match_the_fixture():
    check("graph_addons", list(addons.GRAPH_ADDONS), FIXTURE["graph_addons"])
    check("graph_aliases", addons.GRAPH_ALIASES, FIXTURE["graph_aliases"])
    for alias, target in FIXTURE["graph_aliases"].items():
        check(f"alias {alias} resolves", addons.canonical_graph_addon(alias), target)
        if alias in FIXTURE["graph_addons"]:
            FAILURES.append(f"alias {alias} shadows a canonical name")
    for name in FIXTURE["graph_addons"]:
        check(f"canonical {name}", addons.canonical_graph_addon(name), name)
    for spelling in FIXTURE["rejected_spellings"]:
        check(f"rejected {spelling!r}", addons.canonical_graph_addon(spelling), None)
        # ... also when it is what the config selects.
        cfg = {"addons": {"graph": spelling}}
        stripped = spelling.strip()
        if stripped:
            check(f"rejected {spelling!r} selects nothing", addons.graph_addon(cfg), None)


def test_selection_cases_match_the_fixture():
    cases = FIXTURE["selection_cases"]
    assert len(cases) >= 25, len(cases)
    for case in cases:
        cfg = yaml.safe_load(case["yaml"]) or {}
        env = {} if case["env"] is None else {"ENGRAM_GRAPH_BACKEND": case["env"]}
        name = case["name"]
        check(f"{name}: raw", addons.graph_raw(cfg, env), case["expected_raw"])
        check(f"{name}: addon", addons.graph_addon(cfg, env), case["expected_addon"])
        check(f"{name}: source", addons.graph_source(cfg, env), case["expected_source"])
        # env=None means "no override": the environment is never read implicitly.
        check(f"{name}: no env mapping reads no override", addons.graph_source(cfg) == "env", False)


def test_unloadable_cases_match_the_fixture():
    """Rust refuses to load these (`addons: sqlite`, `addons: {graph: 3}`): Python must
    report the same as an error, not read them as unset. Same rows as the Rust test."""
    cases = FIXTURE["unloadable_cases"]
    assert len(cases) >= 20, len(cases)
    for case in cases:
        cfg = yaml.safe_load(case["yaml"]) or {}
        name = case["name"]
        error = addons.config_error(cfg)
        check(f"{name}: config_error is reported", bool(error), True)
        refusal = addons.graph_refusal(cfg, {})
        check(f"{name}: graph_refusal refuses", bool(refusal) and "does not load" in refusal, True)
        # ... even when the environment names sqlite: Rust cannot load the file anyway.
        check(f"{name}: env sqlite does not rescue it",
              bool(addons.graph_refusal(cfg, {"ENGRAM_GRAPH_BACKEND": "sqlite"})), True)
    # Every selection row loads in Rust, so none is an error here.
    for case in FIXTURE["selection_cases"]:
        cfg = yaml.safe_load(case["yaml"]) or {}
        check(f"{case['name']}: loads", addons.config_error(cfg), None)
    for cfg in ({}, None, {"addons": None}, {"addons": {}}, {"addons": {"graph": None}},
                {"addons": {"graph": "sqlite", "wiki": 3}}, {"addons": {"wiki": [1]}},
                {"addons": {"wiki": {"enabled": True}}}, {"graph": {}}, {"graph": None},
                {"graph": {"backend": "native"}}, {"graph": {"backend": "graphiti_compat"}},
                {"addons": {"graph": "neo4j"}, "graph": {"backend": "sqlite"}}):
        check(f"valid {cfg!r}", addons.config_error(cfg), None)


def test_wiki_word_table_matches_the_fixture():
    modes = FIXTURE["wiki_modes"]
    check("wiki modes", list(addons.WIKI_MODES), modes["names"])
    check("wiki default", addons.WIKI_DEFAULT, modes["default"])
    table = {}
    for canonical, words in modes["words"].items():
        for word in words:
            table[word] = canonical
    check("wiki words", addons.WIKI_WORDS, table)
    for word, canonical in table.items():
        for spelled in (word, "  " + word + "\t"):
            check(f"word {spelled!r}", addons.wiki_mode({"addons": {"wiki": spelled}}), canonical)
            check(f"word {spelled!r} raw", addons.wiki_raw({"addons": {"wiki": spelled}}), canonical)
    for word in modes["rejected"]:
        cfg = {"addons": {"wiki": word}}
        if word.strip():
            check(f"rejected {word!r}", addons.wiki_mode(cfg), None)
            check(f"rejected {word!r} raw", addons.wiki_raw(cfg), word.strip())
        else:
            # a blank value is nothing said, the default
            check(f"blank {word!r}", addons.wiki_mode(cfg), "auto")


def test_wiki_cases_match_the_fixture():
    cases = FIXTURE["wiki_cases"]
    assert len(cases) >= 30, len(cases)
    for case in cases:
        name = case["name"]
        cfg = yaml.safe_load(case["yaml"]) or {}
        check(f"{name}: loads", addons.config_error(cfg), None)
        check(f"{name}: raw", addons.wiki_raw(cfg), case["expected_raw"])
        check(f"{name}: mode", addons.wiki_mode(cfg), case["expected_mode"])
        check(f"{name}: source", addons.wiki_source(cfg), case["expected_source"])
        check(f"{name}: tenants", addons.wiki_tenants(cfg), case["expected_tenants"])
        check(f"{name}: problem", addons.wiki_problem(cfg), case["expected_problem"])
        for tenant in cfg.get("tenants") or {}:
            check(f"{name}: wiki_on {tenant}", addons.wiki_on(cfg, tenant),
                  tenant in case["expected_tenants"])
        check(f"{name}: an unknown tenant is off", addons.wiki_on(cfg, "no-such-tenant"), False)


def test_embed_providers_match_the_fixture():
    fixture = json.loads((ROOT / "tests" / "fixtures" / "embed_providers.json").read_text())
    check("embed providers", list(addons.EMBED_PROVIDERS), fixture["embed_providers"])
    check("embed aliases", addons.EMBED_ALIASES, fixture["embed_aliases"])
    for case in fixture["embed_cases"]:
        cfg = yaml.safe_load(case["yaml"]) or {}
        check(f"embed case {case['name']}", addons.embed_provider(cfg), case["expected_provider"])
    # degenerate configs never raise and fall back to the default
    for cfg in (None, {}, {"embed": None}, {"embed": "x"}, {"embed": {"provider": 3}},
                {"backend": None}, {"backend": ""}):
        check(f"embed degenerate {cfg!r}", addons.embed_provider(cfg), "ollama")
    check("embed degenerate with another backend",
          addons.embed_provider({"backend": "claude", "embed": {"provider": None}}), "fastembed")


def test_wiki_degenerate_configs():
    # Nothing here raises, and nothing is on.
    for cfg in ({}, None, {"addons": None}, {"addons": "x"}, {"addons": {"wiki": None}},
                {"tenants": None}, {"tenants": "x"}, {"tenants": {"a": None}},
                {"tenants": {"a": {"vault": 3}}}, {"tenants": {"a": {"vault": "  "}}}):
        check(f"degenerate {cfg!r} raw", addons.wiki_raw(cfg), "auto")
        check(f"degenerate {cfg!r} mode", addons.wiki_mode(cfg), "auto")
        check(f"degenerate {cfg!r} tenants", addons.wiki_tenants(cfg), [])
        check(f"degenerate {cfg!r} problem", addons.wiki_problem(cfg), None)
    # a config Rust refuses to load has no wiki and no wiki problem: config_error says why
    broken = {"addons": {"graph": 3, "wiki": True}, "tenants": {"a": {"vault": "/v"}}}
    check("unloadable config: tenants", addons.wiki_tenants(broken), [])
    check("unloadable config: problem", addons.wiki_problem(broken), None)
    check("unloadable config: wiki_on", addons.wiki_on(broken, "a"), False)
    # sorted, whatever the file order
    cfg = {"tenants": {"b": {"vault": "/v/b"}, "a": {"vault": "/v/a"}, "c": {"slugs": ["x"]}}}
    check("sorted tenants", addons.wiki_tenants(cfg), ["a", "b"])
    # a boolean is its word; a mapping and a list are not modes
    check("bool true", addons.wiki_raw({"addons": {"wiki": True}}), "true")
    check("bool false", addons.wiki_raw({"addons": {"wiki": False}}), "false")
    check("mapping", addons.wiki_raw({"addons": {"wiki": {"a": 1}}}), "(a mapping)")
    check("list", addons.wiki_raw({"addons": {"wiki": [1]}}), "(a list)")


# ---- the vector add-on -------------------------------------------------------
def test_vector_cases_match_the_fixture():
    check("vector_addons", list(addons.VECTOR_ADDONS), FIXTURE["vector_addons"])
    check("vector default", addons.VECTOR_DEFAULT, FIXTURE["vector_default"])
    cases = FIXTURE["vector_selection_cases"]
    assert len(cases) >= 8, len(cases)
    for case in cases:
        cfg = yaml.safe_load(case["yaml"]) or {}
        name = case["name"]
        check(f"{name}: raw", addons.vector_raw(cfg), case["expected_raw"])
        check(f"{name}: addon", addons.vector_addon(cfg), case["expected_addon"])
        check(f"{name}: source", addons.vector_source(cfg), case["expected_source"])
        check(f"{name}: loads", addons.config_error(cfg), None)
        refusal = addons.vector_refusal(cfg)
        if case["expected_addon"] is None:
            want = FIXTURE["vector_unknown_hint"].replace("{raw}", case["expected_raw"])
            check(f"{name}: hint", refusal, want)
        else:
            check(f"{name}: no hint", refusal, None)
    for spelling in FIXTURE["vector_rejected_spellings"]:
        stripped = spelling.strip()
        if stripped:
            check(f"rejected {spelling!r}", addons.vector_addon({"addons": {"vector": spelling}}), None)
        else:
            # blank means "not written": the default
            check(f"blank {spelling!r}", addons.vector_addon({"addons": {"vector": spelling}}), "qdrant")
    for case in FIXTURE["vector_unloadable_cases"]:
        cfg = yaml.safe_load(case["yaml"]) or {}
        error = addons.config_error(cfg)
        check(f"{case['name']}: config_error", bool(error) and "addons.vector must be a string" in error, True)
    for cfg in ({}, None, {"addons": None}, {"addons": "x"}, {"addons": {"vector": 7}}):
        check(f"degenerate {cfg!r}", addons.vector_raw(cfg), "qdrant")
        check(f"degenerate {cfg!r} source", addons.vector_source(cfg), "default")


def test_vector_db_names_match_the_fixture():
    cases = FIXTURE["vector_db_names"]["cases"]
    assert len(cases) >= 6, len(cases)
    for collection, filename in cases:
        check(f"vector_db_name({collection!r})", addons.vector_db_name(collection), filename)
    # injective: an encoded name never equals a raw one
    check("injective", addons.vector_db_name("a b") != addons.vector_db_name("a%20b"), True)


def test_sync_word_table_matches_the_fixture():
    modes = FIXTURE["sync_modes"]
    check("sync modes", list(addons.SYNC_MODES), modes["names"])
    check("sync default", addons.SYNC_DEFAULT, modes["default"])
    table = {}
    for canonical, words in modes["words"].items():
        for word in words:
            table[word] = canonical
    check("sync words", addons.SYNC_WORDS, table)
    for word, canonical in table.items():
        for spelled in (word, "  " + word + "\t"):
            cfg = {"addons": {"sync": spelled}}
            check(f"sync word {spelled!r}", addons.sync_mode(cfg), canonical)
            check(f"sync word {spelled!r} raw", addons.sync_raw(cfg), canonical)
            check(f"sync word {spelled!r} enabled", addons.sync_enabled(cfg), canonical == "git")
    for word in modes["rejected"]:
        cfg = {"addons": {"sync": word}}
        if word.strip():
            check(f"sync rejected {word!r}", addons.sync_mode(cfg), None)
            check(f"sync rejected {word!r} enabled", addons.sync_enabled(cfg), False)
        else:
            check(f"sync blank {word!r}", addons.sync_mode(cfg), "none")


def test_sync_cases_match_the_fixture():
    cases = FIXTURE["sync_cases"]
    assert len(cases) >= 15, len(cases)
    for case in cases:
        name = case["name"]
        cfg = yaml.safe_load(case["yaml"]) or {}
        check(f"{name}: loads", addons.config_error(cfg), None)
        check(f"{name}: raw", addons.sync_raw(cfg), case["expected_raw"])
        check(f"{name}: mode", addons.sync_mode(cfg), case["expected_mode"])
        check(f"{name}: source", addons.sync_source(cfg), case["expected_source"])
        check(f"{name}: problem", addons.sync_problem(cfg), case["expected_problem"])
        check(f"{name}: enabled", addons.sync_enabled(cfg), case["expected_mode"] == "git")
    # Nothing here raises, and nothing is on.
    for cfg in ({}, None, {"addons": None}, {"addons": "x"}, {"addons": {"sync": None}}):
        check(f"sync degenerate {cfg!r}", (addons.sync_mode(cfg), addons.sync_enabled(cfg)), ("none", False))
    # a config Rust would refuse is never "on"
    check("sync on an unloadable config", addons.sync_enabled({"addons": {"graph": 3, "sync": "git"}}), False)


def test_degenerate_configs_resolve_to_the_default():
    for cfg in ({}, None, {"addons": None}, {"addons": "x"}, {"addons": {"graph": 7}},
                {"graph": None}, {"graph": "x"}, {"graph": {}}, {"graph": {"backend": None}}):
        check(f"degenerate {cfg!r}", addons.graph_raw(cfg), "sqlite")
        check(f"degenerate {cfg!r} source", addons.graph_source(cfg), "default")


def test_shipped_example_selects_sqlite():
    """install.sh writes a fresh engram.yaml from engram.yaml.example: it must select the
    built-in graph by name, with no legacy graph.backend (it used to say graphiti_compat)."""
    cfg = yaml.safe_load((ROOT / "engram.yaml.example").read_text())
    check("example addons.graph", (cfg.get("addons") or {}).get("graph"), "sqlite")
    check("example sets no graph.backend", "backend" in (cfg.get("graph") or {}), False)
    check("example raw", addons.graph_raw(cfg), "sqlite")
    check("example source", addons.graph_source(cfg), "addons")
    check("example addon", addons.graph_addon(cfg), "sqlite")
    check("example is not refused", addons.graph_refusal(cfg, {}), None)
    check("example addons keys", sorted(cfg["addons"]), ["graph", "wiki"])
    # the wiki switch ships as `auto`: on only where a tenant declares a vault
    check("example addons.wiki", cfg["addons"]["wiki"], "auto")
    check("example wiki mode", addons.wiki_mode(cfg), "auto")
    check("example wiki source", addons.wiki_source(cfg), "addons")
    check("example wiki problem", addons.wiki_problem(cfg), None)
    check("example serves no wiki without tenants", addons.wiki_tenants(cfg), [])


# ---- the operator hint -------------------------------------------------------
def test_refusal_wording_is_source_aware():
    def hint(yaml_text, env=None):
        return addons.graph_refusal(yaml.safe_load(yaml_text) or {},
                                    {} if env is None else {"ENGRAM_GRAPH_BACKEND": env})

    check("sqlite is not refused", hint("graph: {backend: sqlite}\n"), None)
    check("no config is not refused", hint("backend: ollama\n"), None)
    check("addons sqlite is not refused", hint("addons: {graph: sqlite}\n"), None)

    # The legacy `native` spelling under graph.backend keeps the 1.5.0 text, byte for byte.
    check("graph.backend native", hint("graph: {backend: native}\n"),
          "graph.backend: native was removed in 1.5.0. Copy the graph once with "
          "`engram-graph-to-sqlite`, then set graph.backend: sqlite")

    # Graphiti, from any source: the Graphiti graph is untouched and the copy tool,
    # which copies only native Engram* graphs, is never recommended.
    graphiti_untouched = (
        "%s is not built into this engram, so the graph leg is off. The existing "
        "Graphiti graph is not read, written or changed. To use the built-in SQLite "
        "graph instead (it starts empty), %s; to keep Graphiti, rebuild with the "
        "`graphiti` feature (install.sh does this when addons.graph selects it)")
    plain, compat = "graph add-on 'graphiti'", "graph add-on 'graphiti_compat' (graphiti)"
    config_key, env_var = "set addons.graph: sqlite", "unset ENGRAM_GRAPH_BACKEND or set it to sqlite"
    for label, text, env, named, switch in [
        ("graph.backend graphiti_compat", "graph: {backend: graphiti_compat}\n", None,
         compat, config_key),
        ("addons.graph graphiti", "addons: {graph: graphiti}\n", None, plain, config_key),
        ("addons.graph graphiti_compat", "addons: {graph: graphiti_compat}\n", None,
         compat, config_key),
        ("env graphiti", "graph: {backend: sqlite}\n", "graphiti", plain, env_var),
        ("env graphiti_compat over addons.graph", "addons: {graph: sqlite}\n",
         "graphiti_compat", compat, env_var),
    ]:
        got = hint(text, env)
        check(label, got, graphiti_untouched % (named, switch))
        check(f"{label}: never the copy tool", "engram-graph-to-sqlite" in (got or ""), False)

    # Neo4j: the copy tool is right, and the switch names the key that works.
    check("addons.graph native", hint("addons: {graph: native}\n"),
          "graph add-on 'native' (neo4j) is not built into this engram; to keep it, rebuild "
          "with the `neo4j` feature (install.sh builds it when neo4j is selected), or copy "
          "it once with `engram-graph-to-sqlite`, then set addons.graph: sqlite")
    check("addons.graph neo4j", hint("addons: {graph: neo4j}\n"),
          "graph add-on 'neo4j' is not built into this engram; to keep it, rebuild with the "
          "`neo4j` feature (install.sh builds it when neo4j is selected), or copy it once "
          "with `engram-graph-to-sqlite`, then set addons.graph: sqlite")
    # Under the env var every arm says to unset it, never a key the variable overrides.
    for env in ("native", "neo4j", "graphiti", "graphiti_compat"):
        got = hint("addons: {graph: sqlite}\ngraph: {backend: sqlite}\n", env)
        assert "unset ENGRAM_GRAPH_BACKEND or set it to sqlite" in got, (env, got)
        # The Graphiti tail says how to GET the add-on (a build with the feature, which
        # install.sh does for addons.graph), not how to switch away from it.
        switch_part = got.split("; to keep Graphiti, ")[0].split("; to keep it, ")[0]
        assert "graph.backend" not in switch_part and "addons.graph" not in switch_part, (env, got)
        assert "graph.backend" not in got, (env, got)
    check("env native", hint("backend: ollama\n", "native"),
          "graph add-on 'native' (neo4j) is not built into this engram; to keep it, rebuild "
          "with the `neo4j` feature (install.sh builds it when neo4j is selected), or copy "
          "it once with `engram-graph-to-sqlite`, then unset ENGRAM_GRAPH_BACKEND or set it "
          "to sqlite")

    # An unknown name names the known add-ons.
    check("unknown", hint("addons: {graph: kuzu}\n"),
          "unknown graph add-on 'kuzu' (known: sqlite, neo4j, graphiti)")
    check("unknown case", hint("addons: {graph: Graphiti}\n"),
          "unknown graph add-on 'Graphiti' (known: sqlite, neo4j, graphiti)")


# ---- the daemon --------------------------------------------------------------
def load_daemon(claude):
    return load("engram_daemon_under_test", ROOT / "daemon" / "engram-daemon.py")


def test_daemon_honours_addons_graph(claude):
    mod = load_daemon(claude)

    write_config(claude, "backend: ollama\n")
    check("daemon default", mod.graph_backend(), "sqlite")
    write_config(claude, "backend: ollama\ngraph: {backend: native}\n")
    check("daemon graph.backend", mod.graph_backend(), "native")
    write_config(claude, "backend: ollama\naddons: {graph: graphiti}\n")
    check("daemon addons.graph", mod.graph_backend(), "graphiti")
    write_config(claude, "backend: ollama\naddons: {graph: sqlite}\ngraph: {backend: native}\n")
    check("addons.graph wins over graph.backend", mod.graph_backend(), "sqlite")
    try:
        os.environ["ENGRAM_GRAPH_BACKEND"] = "neo4j"
        check("env wins over addons.graph", mod.graph_backend(), "neo4j")
        os.environ["ENGRAM_GRAPH_BACKEND"] = "  "
        check("a blank env is not a choice", mod.graph_backend(), "sqlite")
    finally:
        os.environ.pop("ENGRAM_GRAPH_BACKEND", None)

    # health still reports the raw selection.
    write_config(claude, "backend: ollama\naddons: {graph: graphiti_compat}\n")
    check("raw value kept", mod.graph_backend(), "graphiti_compat")


def test_daemon_task_graph_refuses_a_non_sqlite_selection(claude):
    mod = load_daemon(claude)
    ran, logged = [], []
    mod._run = lambda cmd, **kw: ran.append(cmd) or 0
    mod.log = logged.append

    def task(text, env=None):
        write_config(claude, text)
        del logged[:]
        try:
            if env is not None:
                os.environ["ENGRAM_GRAPH_BACKEND"] = env
            result = mod.task_graph()
        finally:
            os.environ.pop("ENGRAM_GRAPH_BACKEND", None)
        return result, "\n".join(logged)

    # graphiti is served by the daemon itself (the Python writer in the add-on venv), not
    # refused as "not built". With no venv or graph_sync.py in this throwaway home the
    # task defers with the footprint text and runs nothing.
    footprint = "addons.graph selects graphiti, but its Python footprint is not installed here"
    os.environ.pop("ENGRAM_GRAPH_PYTHON", None)
    mod._neo4j_up = lambda: (_ for _ in ()).throw(AssertionError("probed Neo4j without a footprint"))
    result, text = task("backend: ollama\naddons:\n  graph: graphiti\n")
    check("addons graphiti returns False", result, False)
    assert footprint in text and "run install.sh" in text, text
    assert "not built into this engram" not in text and "engram-graph-to-sqlite" not in text, text

    # graph.backend graphiti_compat is the same selection.
    result, text = task("backend: ollama\ngraph:\n  backend: graphiti_compat\n")
    check("graph.backend graphiti_compat returns False", result, False)
    assert footprint in text and "engram-graph-to-sqlite" not in text, text

    # neo4j (either spelling) goes to the Rust sync, like sqlite: whether the binary has
    # the add-on is the binary's to say (a build without it prints the not-built hint,
    # with the copy-tool advice). Python never refuses it. Here the throwaway config has
    # no usable models, so the Rust sync's own gate defers.
    for text_cfg in ("backend: ollama\ngraph:\n  backend: native\n",
                     "backend: ollama\naddons: {graph: neo4j}\n"):
        result, text = task(text_cfg)
        check(f"{text_cfg!r} returns False", result, False)
        assert "the Rust sync cannot serve this config" in text, text
        assert "not built into this engram" not in text and "removed in 1.5.0" not in text, text

    # The env override selects graphiti too (and beats addons.graph: sqlite).
    result, text = task("backend: ollama\naddons: {graph: sqlite}\n", env="graphiti")
    check("env graphiti returns False", result, False)
    assert footprint in text and "not built into this engram" not in text, text

    result, text = task("backend: ollama\naddons: {graph: kuzu}\n")
    check("unknown returns False", result, False)
    assert "unknown graph add-on 'kuzu'" in text, text

    # A config Rust refuses to load (addons: sqlite, addons: {graph: 3}) is an error, not
    # "unset": the sqlite sync must not run.
    for body in ("addons: sqlite\n", "addons:\n  graph: 3\n", "addons: [graph]\n"):
        result, text = task("backend: ollama\n" + body)
        check(f"{body.strip()!r} returns False", result, False)
        assert "engram.yaml does not load" in text and "addons" in text, text
    result, text = task("backend: ollama\naddons: sqlite\n", env="sqlite")
    check("malformed addons is not rescued by env sqlite", result, False)

    check("nothing was run", ran, [])


# ---- Atlas -------------------------------------------------------------------
def load_atlas(claude, name):
    (claude / "engram_api.py").write_text(STUB_API)   # the real one needs fastapi
    fake = types.ModuleType("fastapi")
    fake.Body = fake.Query = lambda *a, **k: None
    fake.HTTPException = Exception
    static = types.ModuleType("fastapi.staticfiles")
    static.StaticFiles = lambda **k: None
    saved = {k: sys.modules.get(k) for k in ("fastapi", "fastapi.staticfiles")}
    sys.modules["fastapi"], sys.modules["fastapi.staticfiles"] = fake, static
    try:
        return load(name, ROOT / "atlas" / "atlas_api.py")
    finally:
        for k, v in saved.items():
            if v is None:
                sys.modules.pop(k, None)
            else:
                sys.modules[k] = v


def saved_config(claude):
    return yaml.safe_load((claude / "engram.yaml").read_text())


def test_atlas_reads_and_writes_the_selection_where_the_config_keeps_it(claude):
    atlas = load_atlas(claude, "atlas_api_addons_test")
    assert atlas._addons is not None, "the installed engram_addons.py was not picked up"
    base_cfg = "backend: llama_cpp\nllama_cpp: {url: 'http://ai/v1', model: q}\n"

    def editable_graph(text):
        return atlas._editable_config(yaml.safe_load(text))["graph"]["backend"]

    check("editor: default", editable_graph("backend: ollama\n"), "sqlite")
    check("editor: graph.backend", editable_graph("graph: {backend: native}\n"), "neo4j")
    check("editor: legacy graphiti_compat shows canonical",
          editable_graph("graph: {backend: graphiti_compat}\n"), "graphiti")
    check("editor: an unknown value is shown as written",
          editable_graph("addons: {graph: Weird}\n"), "Weird")
    check("editor: addons.graph", editable_graph("addons: {graph: graphiti}\n"), "graphiti")
    check("editor: addons.graph beats graph.backend",
          editable_graph("addons: {graph: sqlite}\ngraph: {backend: native}\n"), "sqlite")
    # The editor edits the file: the environment override is not shown as the file's value.
    os.environ["ENGRAM_GRAPH_BACKEND"] = "graphiti"
    try:
        check("editor: ignores the env override", editable_graph("backend: ollama\n"), "sqlite")
    finally:
        os.environ.pop("ENGRAM_GRAPH_BACKEND", None)

    def edit(backend):
        return {"backend": "llama_cpp",
                "llama_cpp": {"url": "http://ai/v1", "model": "q", "timeout_seconds": 600},
                "embed": {"provider": "", "url": "", "model": "", "dim": 8},
                "graph": {"backend": backend}}

    def save_unchanged(text, backend):
        """Validate then write as the fallback save does, with no Rust API."""
        write_config(claude, text)
        editable, _ = atlas._validate_config_patch(edit(backend), yaml.safe_load(text))
        atlas._write_config(editable)
        return saved_config(claude)

    # Unchanged, in any spelling that resolves to the same add-on: other fields save and
    # NO graph key is written (neither addons.graph nor the graph.backend beside it).
    both = base_cfg + "addons: {graph: graphiti, wiki: auto}\ngraph: {backend: graphiti_compat}\n"
    for spelling in ("graphiti", "graphiti_compat"):
        saved = save_unchanged(both, spelling)
        check(f"unchanged {spelling}: addons.graph kept", saved["addons"]["graph"], "graphiti")
        check(f"unchanged {spelling}: addons siblings kept", saved["addons"]["wiki"], "auto")
        check(f"unchanged {spelling}: graph.backend kept", saved["graph"]["backend"], "graphiti_compat")
    saved = save_unchanged(base_cfg + "graph: {backend: native}\n", "neo4j")
    check("unchanged legacy spelling stays", saved["graph"]["backend"], "native")
    check("unchanged legacy: no addons block appears", "addons" in saved, False)
    saved = save_unchanged(base_cfg, "sqlite")
    check("no graph keys: none created", "graph" in saved or "addons" in saved, False)
    saved = save_unchanged(base_cfg + "addons: {graph: Weird}\n", "Weird")
    check("an unknown value sent back as shown is unchanged", saved["addons"]["graph"], "Weird")
    # An empty or non-string addons.graph is not what the readers use: still no graph key.
    for body in ("addons: {graph: ''}\n", "addons: {graph: null}\n", "addons: {}\n"):
        saved = save_unchanged(base_cfg + body, "sqlite")
        check(f"{body.strip()}: graph.backend not written", "graph" in saved, False)

    # A change is refused with the pointer to the Rust API, whatever the target, and the
    # file is not touched. Nothing spawns a process.
    write_config(claude, both)
    before = (claude / "engram.yaml").read_text()
    for target in ("sqlite", "neo4j", "native", "nonsense", "", "Graphiti"):
        try:
            atlas._validate_config_patch(edit(target), yaml.safe_load(both))
        except Exception as error:   # HTTPException is a plain Exception in the stub
            check(f"change to {target!r}: message",
                  "needs the Rust API, which is unreachable" in str(error), True)
        else:
            FAILURES.append(f"change to {target!r} was accepted by the fallback")
    check("a refused change leaves the file alone", (claude / "engram.yaml").read_text(), before)


def test_atlas_forwards_the_rust_editor_answer_and_the_confirmation(claude):
    atlas = load_atlas(claude, "atlas_api_forward_test")
    sent = []
    answer = {"path": "/x", "revision": "r", "editable": {"graph": {"backend": "sqlite"}},
              "graph_addons": [{"name": "sqlite", "summary": "s", "compiled": True,
                                "selected": True, "feature": None},
                               {"name": "graphiti", "summary": "g", "compiled": False,
                                "selected": False, "feature": "graphiti"}],
              "read_only": False}

    def rust(path, body=None, method="GET"):
        sent.append((path, body, method))
        return json.loads(json.dumps(answer))
    atlas._rust_json = rust
    shown = atlas.atlas_config()
    check("graph_addons reach the page as graphAddons", [r["name"] for r in shown["graphAddons"]],
          ["sqlite", "graphiti"])
    check("graph_addons is renamed, not duplicated", "graph_addons" in shown, False)
    check("the unbuilt row keeps its feature", shown["graphAddons"][1]["feature"], "graphiti")
    answer.update({"valid": True, "graph_switch": {"from": "sqlite", "to": "graphiti"},
                   "warnings": ["w"], "requires_reindex": False})
    payload = {"config": {"graph": {"backend": "graphiti"}}}
    checked = atlas.atlas_config_validate(payload)
    check("graph_switch reaches the page as graphSwitch", checked["graphSwitch"],
          {"from": "sqlite", "to": "graphiti"})
    check("warnings pass through", checked["warnings"], ["w"])
    save = {"revision": "r", "confirm_graph_switch": "graphiti",
            "config": {"graph": {"backend": "graphiti"}}}
    atlas.atlas_config_save(save)
    check("the confirmation is forwarded to the Rust API untouched", sent[-1],
          ("/api/v1/config/editor", save, "PUT"))


def test_atlas_shows_a_malformed_addons_block_as_an_error(claude):
    """The Rust API is down (the Python fallback answers) and the file has an addons block
    Rust refuses to load: the editor response carries the error and saving is refused."""
    atlas = load_atlas(claude, "atlas_api_malformed_test")

    def rust_down(*a, **k):
        raise OSError("rust api down")
    atlas._rust_json = rust_down
    base_cfg = "backend: llama_cpp\nllama_cpp: {url: 'http://ai/v1', model: q}\n"
    patch = {"config": {"backend": "llama_cpp",
                        "llama_cpp": {"url": "http://ai/v1", "model": "q", "timeout_seconds": 600},
                        "embed": {"provider": "", "url": "", "model": "", "dim": 8},
                        "graph": {"backend": "sqlite"}}}
    for body in ("addons: sqlite\n", "addons: {graph: 3}\n"):
        write_config(claude, base_cfg + body)
        shown = atlas.atlas_config()
        assert shown.get("error") and "addons" in shown["error"], (body, shown.get("error"))
        before = (claude / "engram.yaml").read_text()
        for call, args in ((atlas.atlas_config_validate, (patch,)),
                           (atlas.atlas_config_save, (dict(patch, revision=shown["revision"]),))):
            try:
                call(*args)
            except Exception as error:   # HTTPException is a plain Exception in the stub
                assert "does not load" in str(error), error
            else:
                FAILURES.append(f"{body.strip()!r}: {call.__name__} accepted a config Rust cannot load")
        check(f"{body.strip()!r}: the file was not rewritten", (claude / "engram.yaml").read_text(), before)
    write_config(claude, base_cfg + "addons: {graph: sqlite}\n")
    check("a valid config shows no error", "error" in atlas.atlas_config(), False)


def test_atlas_falls_back_when_the_installed_bin_predates_the_module(home):
    claude = install(home, with_addons=False)
    sys.modules.pop("engram_addons", None)
    sys.modules.pop("engram_addons_atlas", None)
    atlas = load_atlas(claude, "atlas_api_no_addons_test")
    check("module absent", atlas._addons, None)
    check("fallback reads graph.backend",
          atlas._editable_config({"graph": {"backend": "native"}})["graph"]["backend"], "native")
    check("fallback default",
          atlas._editable_config({})["graph"]["backend"], "sqlite")
    write_config(claude, "backend: llama_cpp\naddons: {graph: graphiti}\n")
    atlas._write_config({"backend": "llama_cpp", "llama_cpp": {}, "embed": {},
                         "graph": {"backend": "graphiti"}})
    # No graph key is written, with or without the helper.
    saved = saved_config(claude)
    check("fallback leaves addons.graph alone", saved["addons"]["graph"], "graphiti")
    check("fallback adds no graph block", "graph" in saved, False)
    # Without the helper only the exact same value is unchanged; a change is refused.
    cfg = {"embed": {"dim": 8}, "llama_cpp": {"timeout_seconds": 600}, "graph": {"backend": "native"}}
    patch = {"backend": "llama_cpp", "graph": {"backend": "native"}}
    atlas._validate_config_patch(patch, cfg)
    try:
        atlas._validate_config_patch({"backend": "llama_cpp", "graph": {"backend": "sqlite"}}, cfg)
    except Exception as error:
        check("fallback without the helper refuses a change",
              "needs the Rust API" in str(error), True)
    else:
        FAILURES.append("fallback without the helper accepted a change")


def main():
    test_tables_match_the_fixture()
    test_selection_cases_match_the_fixture()
    test_unloadable_cases_match_the_fixture()
    test_wiki_word_table_matches_the_fixture()
    test_wiki_cases_match_the_fixture()
    test_wiki_degenerate_configs()
    test_embed_providers_match_the_fixture()
    test_vector_cases_match_the_fixture()
    test_vector_db_names_match_the_fixture()
    test_sync_word_table_matches_the_fixture()
    test_sync_cases_match_the_fixture()
    test_degenerate_configs_resolve_to_the_default()
    test_shipped_example_selects_sqlite()
    test_refusal_wording_is_source_aware()
    with tempfile.TemporaryDirectory() as home:
        claude = install(home)
        write_config(claude, "backend: ollama\n")
        test_daemon_honours_addons_graph(claude)
        test_daemon_task_graph_refuses_a_non_sqlite_selection(claude)
        test_atlas_reads_and_writes_the_selection_where_the_config_keeps_it(claude)
        test_atlas_forwards_the_rust_editor_answer_and_the_confirmation(claude)
        test_atlas_shows_a_malformed_addons_block_as_an_error(claude)
        # Last: it removes engram_addons.py from the installed copy.
        test_atlas_falls_back_when_the_installed_bin_predates_the_module(home)
    if FAILURES:
        print("FAIL")
        for line in FAILURES:
            print("  " + line)
        sys.exit(1)
    print("ok — engram_addons parity with the shared fixture (graph, wiki and sync); the daemon and Atlas honour addons.graph")


if __name__ == "__main__":
    main()
