#!/usr/bin/env python3
"""`addons.vector: sqlite` on the Python side: Qdrant-only tooling reports it and skips.

The embedded vector store is written by the Rust indexers (engram-index,
engram-wiki-index) and read by engram-rust recall. The Python vector tooling talks to
Qdrant through qdrant-client and has no reader for the SQLite file (its search would have
to re-embed the query through a Python embedder that can differ from the Rust one, and
duplicate the file layout), so under `addons.vector: sqlite` it must not start, must not
probe a Qdrant nobody selected, and must say why. Covered:

  * the daemon: task_vector runs the Rust indexer WITHOUT probing Qdrant (and refuses the
    Python fallback), task_wiki likewise, task_curate skips with a reason, task_health
    reports the add-on instead of `qdrant: false`, an unknown add-on is a logged,
    permanent skip, and the default (no addons.vector) is the unchanged Qdrant behaviour;
  * vector/vector_config.py: build_client raises VectorUnavailable with the "Qdrant-only"
    explanation (every Python consumer already degrades on that exception: the MCP
    server, vector_sync, the duplicate finder, the API);
  * bin/engram_api.py: /api/vector/stats and /api/status say "embedded", not "down", and
    /api/vector/sync is refused with 409.

Nothing here touches a socket, a Qdrant or a real install.
"""
import importlib.util
import json
import os
import sys
import tempfile
import types
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FAILURES = []

ENV_KEYS = ("ENGRAM_BIN", "ENGRAM_GRAPH", "ENGRAM_GRAPH_PYTHON", "ENGRAM_GRAPH_BACKEND",
            "ENGRAM_LOG_DIR", "ENGRAM_DAEMON_STATE", "ENGRAM_CONFIG", "CLAUDE_MEMORY_SLUG",
            "ENGRAM_VECTOR_PYTHON", "ENGRAM_QDRANT_URL")
INDEX = "/fake/rust/engram-index"
WIKI = "/fake/rust/engram-wiki-index"
SQLITE = {"addons": {"vector": "sqlite"}}


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


def ok(label, condition, detail=""):
    if not condition:
        FAILURES.append(f"{label}: {detail}")


class Env:
    count = 0

    def __init__(self, tmp, conf, vectors=True, qdrant=True, binaries=("engram-index", "engram-wiki-index"),
                 supported=True):
        Env.count += 1
        self.tmp = Path(tmp) / f"env{Env.count}"
        for key in ENV_KEYS:
            os.environ.pop(key, None)
        os.environ["HOME"] = str(self.tmp / "home")
        self.bin = self.tmp / "claude"
        self.bin.mkdir(parents=True, exist_ok=True)
        os.environ["ENGRAM_BIN"] = str(self.bin)
        os.environ["ENGRAM_LOG_DIR"] = str(self.bin / "logs")
        os.environ["ENGRAM_DAEMON_STATE"] = str(self.bin / "logs" / "daemon_state.json")
        os.environ["CLAUDE_MEMORY_SLUG"] = "-store"
        self.conf = conf
        ai = types.ModuleType("memory_ai")
        ai.load = lambda: self.conf
        ai.local_enabled = lambda c: True
        ai.vector_enabled = lambda c: vectors
        sys.modules["memory_ai"] = ai
        sys.modules.pop("engram_llm", None)
        spec = importlib.util.spec_from_file_location(
            "engram_daemon_vector_test", ROOT / "daemon" / "engram-daemon.py")
        self.d = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.d)
        self.ran, self.logged = [], []
        self.probes = 0

        def fake_run(cmd, timeout="task", output=None, errors=None):
            self.ran.append([str(c) for c in cmd])
            return 0

        def fake_up():
            self.probes += 1
            return qdrant

        paths = {"engram-index": INDEX, "engram-wiki-index": WIKI}
        self.d._run = fake_run
        self.d._qdrant_up = fake_up
        self.d._rust = lambda name: Path(paths[name]) if name in binaries and name in paths else None
        self.d.rust_embedding_supported = lambda: supported
        self.d._generate_available = lambda: True
        self.d.log = self.logged.append

    def text(self):
        return "\n".join(self.logged)


def conf(addon="__absent__", **extra):
    out = {"tenants": {"a": {"slugs": ["-a"], "vault": "/v/a"}}, **extra}
    if addon != "__absent__":
        out["addons"] = {"vector": addon}
    return out


# ---- the daemon ---------------------------------------------------------------------
def test_sqlite_runs_the_rust_indexer_without_probing_qdrant(tmp):
    env = Env(tmp, conf("sqlite"), qdrant=False)   # Qdrant "down": irrelevant
    check("task_vector", env.d.task_vector(), True)
    check("Qdrant never probed", env.probes, 0)
    check("one indexer run per tenant store", len(env.ran), 1)
    check("the Rust indexer", env.ran[0][0], INDEX)
    check("silent", env.logged, [])


def test_sqlite_has_no_python_fallback(tmp):
    env = Env(tmp, conf("sqlite"), binaries=())
    check("no indexer: False", env.d.task_vector(), False)
    ok("says install", "engram-index is not installed" in env.text() and "install.sh" in env.text(), env.text())
    check("nothing ran (vector_sync.py is Qdrant-only)", env.ran, [])
    check("no probe", env.probes, 0)

    env = Env(tmp, conf("sqlite"), supported=False)
    check("unsupported provider: None", env.d.task_vector(), None)
    ok("says why", "OpenAI-compatible" in env.text() and "Qdrant-only" in env.text(), env.text())
    check("nothing ran", env.ran, [])


def test_the_default_is_the_unchanged_qdrant_behaviour(tmp):
    for addon in ("__absent__", "qdrant"):
        env = Env(tmp, conf(addon), qdrant=False)
        check(f"{addon}: Qdrant down is False", env.d.task_vector(), False)
        check(f"{addon}: probed", env.probes, 1)
        check(f"{addon}: the line", env.logged, ["vector: Qdrant down — skipping insert"])
        check(f"{addon}: nothing ran", env.ran, [])
        env = Env(tmp, conf(addon))
        check(f"{addon}: Qdrant up is True", env.d.task_vector(), True)
        check(f"{addon}: the Rust indexer", env.ran[0][0], INDEX)
        # no Rust indexer: the Python one, as before
        env = Env(tmp, conf(addon), binaries=())
        check(f"{addon}: python fallback", env.d.task_vector(), True)
        ok(f"{addon}: vector_sync.py", env.ran and env.ran[0][1].endswith("vector_sync.py"), env.ran)


def test_an_unknown_add_on_is_a_logged_permanent_skip(tmp):
    for value in ("pgvector", "SQLite", "sqlite3"):
        env = Env(tmp, conf(value))
        check(f"{value}: None", env.d.task_vector(), None)
        ok(f"{value}: the hint", env.text().startswith(f"vector: unknown vector add-on '{value}'"), env.text())
        check(f"{value}: nothing ran", env.ran, [])
        check(f"{value}: no probe", env.probes, 0)
        env = Env(tmp, conf(value))
        check(f"{value}: wiki None", env.d.task_wiki(), None)
        check(f"{value}: wiki ran nothing", env.ran, [])
    # a config Rust cannot load is never read as "qdrant"
    env = Env(tmp, {"addons": {"vector": 3}})
    check("a non-string add-on: None", env.d.task_vector(), None)
    ok("says it does not load", "does not load" in env.text(), env.text())


def test_vector_off_is_silent_for_every_add_on(tmp):
    for addon in ("sqlite", "qdrant", "pgvector"):
        env = Env(tmp, conf(addon), vectors=False)
        check(f"{addon}: None", env.d.task_vector(), None)
        check(f"{addon}: silent", (env.logged, env.ran, env.probes), ([], [], 0))


def test_the_wiki_task_needs_no_qdrant_under_sqlite(tmp):
    env = Env(tmp, conf("sqlite", **{}), qdrant=False)
    check("wiki task", env.d.task_wiki(), True)
    check("one child", [c[0] for c in env.ran], [WIKI])
    check("no probe", env.probes, 0)
    env = Env(tmp, conf("qdrant"), qdrant=False)
    check("qdrant: down is False", env.d.task_wiki(), False)
    check("qdrant: probed", env.probes, 1)


def test_curate_skips_with_a_reason_under_sqlite(tmp):
    env = Env(tmp, conf("sqlite", auto_curate={"enabled": True}))
    check("None", env.d.task_curate(), None)
    ok("says why", "needs the Qdrant index" in env.text() and "addons.vector is sqlite" in env.text(), env.text())
    check("nothing ran", env.ran, [])
    # Qdrant (the default) and vectors-off take the existing path
    env = Env(tmp, conf("qdrant", auto_curate={"enabled": True}))
    (env.bin / "memory_auto_curate.py").write_text("")
    env.d.task_curate()
    ok("qdrant: curate ran", len(env.ran) == 1 and env.ran[0][-2:] == [str(env.bin / "memory_auto_curate.py"), "--apply"][-2:],
       (env.ran, env.logged))
    env = Env(tmp, conf("sqlite"))
    check("auto_curate off stays a no-op", (env.d.task_curate(), env.ran, env.logged), (None, [], []))


def test_health_reports_the_add_on_not_a_qdrant_outage(tmp):
    def health(conf_, **kwargs):
        env = Env(tmp, conf_, **kwargs)
        env.d._graphiti_selected = lambda: False
        sys.modules["engram_llm"] = types.SimpleNamespace(health=lambda cfg: {})
        try:
            env.d.task_health()
        finally:
            sys.modules.pop("engram_llm", None)
        return json.loads(env.logged[-1][len("health: "):]), env

    h, env = health(conf("sqlite"), qdrant=False)
    check("sqlite: no qdrant key", "qdrant" in h, False)
    check("sqlite: the add-on", h.get("vector"), "sqlite")
    check("sqlite: no probe", env.probes, 0)
    check("sqlite: no problem", "vector_problem" in h, False)
    h, env = health(conf("qdrant"), qdrant=False)
    check("qdrant: false is reported", h.get("qdrant"), False)
    check("qdrant: no vector key", "vector" in h, False)
    h, _ = health(conf(), qdrant=True)
    check("default: qdrant up", h.get("qdrant"), True)
    h, _ = health(conf("pgvector"))
    ok("unknown: problem reported", "unknown vector add-on 'pgvector'" in h.get("vector_problem", ""), h)
    h, _ = health(conf("sqlite"), vectors=False)
    check("vectors off: neither key", ("qdrant" in h, "vector" in h), (False, False))


# ---- vector_config.py -----------------------------------------------------------------
def load_vector_config(cfg):
    ai = types.ModuleType("memory_ai")
    ai.load = lambda: cfg
    ai.local_enabled = lambda c: True
    ai.vector_enabled = lambda c: bool((c.get("vector_store") or {}).get("enabled"))
    sys.modules["memory_ai"] = ai
    llm = types.ModuleType("engram_llm")
    llm.embed_dim = lambda c=None: 4
    sys.modules["engram_llm"] = llm
    sys.modules.pop("engram_addons", None)
    sys.path.insert(0, str(ROOT / "bin"))
    spec = importlib.util.spec_from_file_location("vector_config_under_test", ROOT / "vector" / "vector_config.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def test_vector_config_refuses_a_non_qdrant_add_on_with_the_reason(tmp):
    os.environ["HOME"] = str(Path(tmp) / "home")
    on = {"vector_store": {"enabled": True}}
    vc = load_vector_config({**on, **SQLITE})
    try:
        vc.build_client({**on, **SQLITE})
        FAILURES.append("build_client opened a client under addons.vector: sqlite")
    except vc.VectorUnavailable as error:
        text = str(error)
        ok("sqlite: Qdrant-only", "Qdrant-only" in text and "'sqlite'" in text, text)
        ok("sqlite: names the Rust side", "engram-index" in text and "recall" in text, text)
    check("addon()", vc.addon({**on, **SQLITE}), "sqlite")
    check("qdrant_only_reason (qdrant)", vc.qdrant_only_reason(on), None)
    check("qdrant_only_reason (explicit)", vc.qdrant_only_reason({**on, "addons": {"vector": "qdrant"}}), None)
    ok("unknown add-on: the shared hint", (vc.qdrant_only_reason({**on, "addons": {"vector": "x"}}) or "")
       .startswith("unknown vector add-on 'x'"))
    # vector off: the existing gate answers first, whatever the add-on
    try:
        vc.build_client({"vector_store": {"enabled": False}, **SQLITE})
        FAILURES.append("a disabled vector store built a client")
    except vc.VectorUnavailable as error:
        ok("disabled first", "enabled is false" in str(error), str(error))
    # qdrant selected: the existing path is taken (qdrant-client is probably absent here;
    # either way it is not the add-on refusal)
    try:
        vc.build_client(on)
    except vc.VectorUnavailable as error:
        ok("qdrant: not the add-on refusal", "Qdrant-only" not in str(error), str(error))
    except Exception:
        pass


# ---- the API -----------------------------------------------------------------------------
def load_api(tmp, cfg):
    claude = Path(tmp) / "home" / ".claude"
    claude.mkdir(parents=True, exist_ok=True)
    os.environ["HOME"] = str(Path(tmp) / "home")
    os.environ["ENGRAM_BIN"] = str(claude)
    for f in (ROOT / "bin").glob("*.py"):
        (claude / f.name).write_bytes(f.read_bytes())
    ai = types.ModuleType("memory_ai")
    ai.load = lambda: cfg
    ai.vector_enabled = lambda c: bool((c.get("vector_store") or {}).get("enabled"))
    ai.scope_to_slug = lambda c: True
    ai.local_enabled = lambda c: True
    sys.modules["memory_ai"] = ai
    fastapi = types.ModuleType("fastapi")

    class HTTPException(Exception):
        def __init__(self, status_code, detail=""):
            self.status_code, self.detail = status_code, detail

    class _App:
        def __getattr__(self, name):
            return lambda *a, **k: (lambda fn: fn)

    fastapi.__getattr__ = lambda name: type(name, (), {})   # any other name engram_api imports
    fastapi.FastAPI = lambda *a, **k: _App()
    fastapi.HTTPException = HTTPException
    fastapi.Body = lambda *a, **k: None
    responses = types.ModuleType("fastapi.responses")
    responses.__getattr__ = lambda name: type(name, (), {})
    fastapi.responses = responses
    sys.modules["fastapi"] = fastapi
    sys.modules["fastapi.responses"] = responses
    sys.modules.pop("engram_addons", None)
    sys.path.insert(0, str(claude))
    spec = importlib.util.spec_from_file_location("engram_api_vector_test", claude / "engram_api.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod, HTTPException


def test_the_api_says_embedded_not_down(tmp):
    cfg = {"vector_store": {"enabled": True}, **SQLITE}
    api, HTTPException = load_api(tmp, cfg)
    stats = api.vector_stats()
    check("stats: enabled", stats.get("enabled"), True)
    check("stats: the add-on", stats.get("addon"), "sqlite")
    check("stats: not reachable-false", stats.get("reachable"), None)
    ok("stats: the note", "Qdrant-only" in stats.get("note", ""), stats)
    try:
        api.vector_sync({"mode": "insert"})
        FAILURES.append("/api/vector/sync ran under addons.vector: sqlite")
    except HTTPException as error:
        check("sync: 409", error.status_code, 409)
    # off stays off; an unknown name is explained
    api.memory_ai.load = lambda: {"vector_store": {"enabled": False}, **SQLITE}
    check("disabled", api.vector_stats(), {"enabled": False})
    api.memory_ai.load = lambda: {"vector_store": {"enabled": True}, "addons": {"vector": "x"}}
    ok("unknown: the hint", "unknown vector add-on 'x'" in api.vector_stats().get("note", ""), api.vector_stats())


def main():
    tests = [v for k, v in sorted(globals().items()) if k.startswith("test_") and callable(v)]
    saved_env = {k: os.environ.get(k) for k in ENV_KEYS + ("HOME",)}
    saved_modules = {m: sys.modules.get(m) for m in ("memory_ai", "engram_llm", "engram_addons", "fastapi",
                                                     "fastapi.responses")}
    saved_path = list(sys.path)
    try:
        for test in tests:
            with tempfile.TemporaryDirectory() as tmp:
                try:
                    test(tmp)
                except Exception as error:   # report every failing test, not the first
                    FAILURES.append(f"{test.__name__}: {type(error).__name__}: {error}")
    finally:
        for key, value in saved_env.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value
        for name, module in saved_modules.items():
            if module is None:
                sys.modules.pop(name, None)
            else:
                sys.modules[name] = module
        sys.path[:] = saved_path
    if FAILURES:
        print("\n".join(FAILURES))
        sys.exit(1)
    print(f"ok — addons.vector: sqlite on the Python side: Qdrant-only tooling reports it and skips ({len(tests)} checks)")


if __name__ == "__main__":
    main()
