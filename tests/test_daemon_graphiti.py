#!/usr/bin/env python3
"""The daemon's graph task dispatches on addons.graph (and the graphiti-only export/reconcile).

graphiti selected:
  * `task_graph` runs graph/graph_sync.py with the ADD-ON venv's python as argv[0] (never
    sys.executable, never the Rust sync), per tenant, `--limit 25` unless
    daemon.graph_sync_limit says otherwise;
  * the "N changed memory" banner fires graph_maint.py --refresh-changed --apply and then a
    second sync; no banner, no refresh;
  * Neo4j down, or the footprint (venv python + graph_sync.py) missing, defers (False) and
    runs nothing; ENGRAM_GRAPH_PYTHON replaces the venv python and is not second-guessed;
  * `task_reconcile` runs graph_sync.py --reconcile the same way, per tenant; `task_export`
    runs --export --verify only when `daemon.graphiti_export` is true (off by default: a
    permanent stamped skip that spawns nothing).
Anything else:
  * sqlite is unchanged (the Rust sync only, graph_sync.py never run);
  * export/reconcile are a permanent skip (None, silent, nothing run), not a failure.

`_run`, `_neo4j_up` and `_rust` are faked: no child process, no socket, no Neo4j, no venv.
"""
import importlib.util
import json
import os
import sys
import tempfile
import types
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FIXTURE = json.loads((ROOT / "tests" / "fixtures" / "addon_aliases.json").read_text())
FAILURES = []

ENV_KEYS = ("ENGRAM_BIN", "ENGRAM_GRAPH", "ENGRAM_GRAPH_PYTHON", "ENGRAM_GRAPH_BACKEND",
            "ENGRAM_LOG_DIR", "ENGRAM_DAEMON_STATE", "ENGRAM_CONFIG", "CLAUDE_MEMORY_SLUG",
            "NEO4J_URI")


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


def executable(path, text="#!/bin/sh\n"):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)
    path.chmod(0o755)
    return path


class Env:
    """A throwaway engine dir with a daemon module loaded against it and every process faked.

    Each Env gets its own directory under `tmp`, so no Env sees another's footprint."""

    count = 0

    def __init__(self, tmp, conf, footprint=True):
        Env.count += 1
        self.tmp = Path(tmp) / f"env{Env.count}"
        for key in ENV_KEYS:
            os.environ.pop(key, None)
        os.environ["HOME"] = str(self.tmp / "home")
        self.bin = self.tmp / "claude"
        self.graph = self.bin / "graph"
        self.bin.mkdir(parents=True, exist_ok=True)
        os.environ["ENGRAM_BIN"] = str(self.bin)
        os.environ["ENGRAM_LOG_DIR"] = str(self.bin / "logs")
        os.environ["ENGRAM_DAEMON_STATE"] = str(self.bin / "logs" / "daemon_state.json")
        os.environ["CLAUDE_MEMORY_SLUG"] = "-store"
        self.conf = conf
        ai = types.ModuleType("memory_ai")
        ai.load = lambda: self.conf
        ai.local_enabled = lambda c: True
        ai.vector_enabled = lambda c: False
        sys.modules["memory_ai"] = ai
        sys.modules.pop("engram_llm", None)
        spec = importlib.util.spec_from_file_location(
            "engram_daemon_graphiti_test", ROOT / "daemon" / "engram-daemon.py")
        self.d = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.d)
        self.python = self.graph / "venv" / "bin" / "python"
        if footprint:
            executable(self.python)
            (self.graph / "graph_sync.py").write_text("# stub\n")
        self.ran, self.logged = [], []
        self.rc = lambda cmd: 0               # exit code per command
        self.stdout = lambda cmd: ""          # what a command "printed"
        self.neo4j = True
        self.probes = 0
        self.rust = None                      # path _rust() answers for engram-native-graph-sync

        def fake_run(cmd, timeout="task", output=None):
            cmd = [str(c) for c in cmd]
            self.ran.append(cmd)
            if output is not None:
                output.append(self.stdout(cmd))
            return self.rc(cmd)

        def fake_up():
            self.probes += 1
            return self.neo4j

        self.d._run = fake_run
        self.d._neo4j_up = fake_up
        self.d._rust = lambda name: self.rust
        self.d.log = self.logged.append

    def text(self):
        return "\n".join(self.logged)


def selects(addon):
    return {"addons": {"graph": addon}}


def sync_argv(env, slug="-store", tenant=None, limit="25"):
    argv = [str(env.python), str(env.graph / "graph_sync.py"), "--insert", "--slug", slug]
    if tenant:
        argv += ["--tenant", tenant]
    return argv + ["--limit", limit]


# ---- graphiti: the insert -----------------------------------------------------
def test_graphiti_runs_the_python_writer_in_the_add_on_venv(tmp):
    env = Env(tmp, selects("graphiti"))
    env.rust = Path("/never/run/engram-native-graph-sync")
    check("task_graph succeeds", env.d.task_graph(), True)
    check("one child: the sync", env.ran, [sync_argv(env)])
    check("argv[0] is the add-on venv python", env.ran[0][0], str(env.python))
    check("never sys.executable", any(c[0] == sys.executable for c in env.ran), False)
    check("the Rust sync is never run under graphiti",
          any("engram-native-graph-sync" in " ".join(c) for c in env.ran), False)
    check("Neo4j was probed", env.probes, 1)

    # The alias selects the same add-on, and so does the env override.
    for label, conf, backend in (("graph.backend graphiti_compat", {"graph": {"backend": "graphiti_compat"}}, None),
                                 ("env override", selects("sqlite"), "graphiti")):
        env = Env(tmp, conf)
        if backend:
            os.environ["ENGRAM_GRAPH_BACKEND"] = backend
        try:
            check(f"{label}: task_graph", env.d.task_graph(), True)
        finally:
            os.environ.pop("ENGRAM_GRAPH_BACKEND", None)
        check(f"{label}: runs the Python writer", env.ran, [sync_argv(env)])


def test_the_batch_is_25_unless_configured(tmp):
    env = Env(tmp, selects("graphiti"))
    check("default", env.d._graphiti_sync_limit(), 25)
    env.d.task_graph()
    check("--limit 25 by default", env.ran[0][-2:], ["--limit", "25"])
    for unset in (0, None, -3):
        env.conf = {**selects("graphiti"), "daemon": {"graph_sync_limit": unset}}
        check(f"graph_sync_limit {unset!r} is the default", env.d._graphiti_sync_limit(), 25)
    env.conf = {**selects("graphiti"), "daemon": {"graph_sync_limit": 7}}
    del env.ran[:]
    env.d.task_graph()
    check("a configured limit wins", env.ran[0][-2:], ["--limit", "7"])
    # The SQLite sync keeps its own default (every pending memory), untouched.
    env.conf = {}
    check("sqlite default is unbounded", env.d._graph_sync_limit() >= 1_000_000, True)


def test_the_changed_banner_refreshes_then_syncs_again(tmp):
    env = Env(tmp, selects("graphiti"))
    banner = "[sync] 2 changed memory(ies) — run `graph_maint.py --refresh-changed --apply`\n"
    env.stdout = lambda cmd: banner if "graph_sync.py" in cmd[1] else ""
    check("task_graph", env.d.task_graph(), True)
    refresh = [str(env.python), str(env.graph / "graph_maint.py"), "--refresh-changed", "--apply",
               "--slug", "-store"]
    check("sync, refresh, sync again", env.ran, [sync_argv(env), refresh, sync_argv(env)])

    # No banner: no refresh. A banner not at the start of a line is not the banner.
    for out in ("[sync] no new memories to insert\n", "  [sync] 2 changed memory(ies)\n", ""):
        env = Env(tmp, selects("graphiti"))
        env.stdout = lambda cmd, out=out: out
        env.d.task_graph()
        check(f"no refresh for {out!r}", env.ran, [sync_argv(env)])

    # A failing refresh stops the second sync; a failing first sync never refreshes.
    env = Env(tmp, selects("graphiti"))
    env.stdout = lambda cmd: banner
    env.rc = lambda cmd: 1 if "graph_maint.py" in cmd[1] else 0
    env.d.task_graph()
    check("a failed refresh skips the re-insert", [c[1].rsplit("/", 1)[-1] for c in env.ran],
          ["graph_sync.py", "graph_maint.py"])
    env = Env(tmp, selects("graphiti"))
    env.stdout = lambda cmd: banner
    env.rc = lambda cmd: 1
    check("a failing sync fails the task", env.d.task_graph(), False)
    check("...and never refreshes", len(env.ran), 1)


def test_each_tenant_is_synced_on_its_own(tmp):
    conf = {**selects("graphiti"),
            "tenants": {"a": {"slugs": ["-a1", "-a2"]}, "b": {"slugs": ["-b1"]}}}
    env = Env(tmp, conf)
    env.rc = lambda cmd: 1 if "-a1" in cmd else 0
    check("one tenant failing fails the task", env.d.task_graph(), False)
    check("...but the others still ran",
          env.ran, [sync_argv(env, "-a1", "a"), sync_argv(env, "-a2", "a"), sync_argv(env, "-b1", "b")])


# ---- graphiti: what defers ----------------------------------------------------
def test_neo4j_down_defers_and_runs_nothing(tmp):
    env = Env(tmp, selects("graphiti"))
    env.neo4j = False
    check("task_graph", env.d.task_graph(), False)
    check("nothing ran", env.ran, [])
    assert "Neo4j down" in env.text(), env.text()


def test_a_missing_footprint_defers_and_runs_nothing(tmp):
    for label, make in (
        ("no venv python", lambda e: e.python.unlink()),
        ("venv python not executable", lambda e: e.python.chmod(0o644)),
        ("no graph_sync.py", lambda e: (e.graph / "graph_sync.py").unlink()),
    ):
        env = Env(tmp, selects("graphiti"))
        make(env)
        check(f"{label}: task_graph", env.d.task_graph(), False)
        check(f"{label}: nothing ran", env.ran, [])
        check(f"{label}: Neo4j never probed", env.probes, 0)
        text = env.text()
        assert "addons.graph selects graphiti, but its Python footprint is not installed here" in text, text
        assert str(env.graph / "venv") in text and "graph_sync.py" in text and "run install.sh" in text, text
        assert "not built into this engram" not in text, text


def test_the_interpreter_override_is_used_and_never_second_guessed(tmp):
    env = Env(tmp, selects("graphiti"))
    other = executable(env.tmp / "elsewhere" / "python")
    os.environ["ENGRAM_GRAPH_PYTHON"] = str(other)
    check("the override resolves", env.d._graph_python(), str(other))
    check("task_graph", env.d.task_graph(), True)
    check("argv[0] is the override", env.ran[0][0], str(other))

    # An override that is not executable is not replaced by the venv beside it.
    other.chmod(0o644)
    del env.ran[:]
    check("a broken override is None", env.d._graph_python(), None)
    check("task_graph defers", env.d.task_graph(), False)
    check("nothing ran", env.ran, [])
    os.environ.pop("ENGRAM_GRAPH_PYTHON")


def test_a_bad_config_never_reaches_the_writer(tmp):
    # Rust refuses to load this file, so no selection can be read from it.
    env = Env(tmp, {"addons": {"graph": 3}})
    check("task_graph", env.d.task_graph(), False)
    check("nothing ran", env.ran, [])
    assert "engram.yaml does not load" in env.text(), env.text()
    for task in (env.d.task_export, env.d.task_reconcile):
        check(task.__name__ + " skips", task(), None)
    check("still nothing ran", env.ran, [])


# ---- every other selection ----------------------------------------------------
def test_sqlite_is_unchanged(tmp):
    env = Env(tmp, selects("sqlite"), footprint=False)
    env.rust = executable(env.tmp / "rust" / "engram-native-graph-sync")
    env.d.rust_native_sync_supported = lambda: True
    check("task_graph", env.d.task_graph(), True)
    check("the Rust sync, scoped, unbounded",
          env.ran, [[str(env.rust), "--config", str(env.d.ENGRAM_CONFIG), "--slug", "-store",
                     "--limit", str(env.d._graph_sync_limit())]])
    check("graph_sync.py never run under sqlite",
          any("graph_sync.py" in " ".join(c) for c in env.ran), False)
    check("Neo4j never probed under sqlite", env.probes, 0)

    # An installed graphiti footprint changes nothing for sqlite.
    check("footprint present", env.python.is_file(), False)
    executable(env.python)
    (env.graph / "graph_sync.py").write_text("# stub\n")
    del env.ran[:]
    env.d.task_graph()
    check("still only the Rust sync", len(env.ran), 1)
    check("...which is not the add-on python", env.ran[0][0], str(env.rust))



def test_neo4j_is_written_by_the_rust_sync(tmp):
    # The same argv as sqlite: the Rust sync writes whichever native graph is selected,
    # and the binary (not Python) says whether it has the add-on.
    for spelling in ("neo4j", "native"):
        env = Env(tmp, selects(spelling), footprint=True)
        env.rust = executable(env.tmp / "rust" / "engram-native-graph-sync")
        env.d.rust_native_sync_supported = lambda: True
        check(f"{spelling}: task_graph", env.d.task_graph(), True)
        check(f"{spelling}: the Rust sync, scoped",
              env.ran, [[str(env.rust), "--config", str(env.d.ENGRAM_CONFIG), "--slug", "-store",
                         "--limit", str(env.d._graph_sync_limit())]])
        check(f"{spelling}: graph_sync.py never run",
              any("graph_sync.py" in " ".join(c) for c in env.ran), False)
        check(f"{spelling}: no Graphiti probe", env.probes, 0)
    # A binary without the add-on refuses (exit non-zero): a failed task, not a skip.
    env = Env(tmp, selects("neo4j"), footprint=False)
    env.rust = executable(env.tmp / "rust" / "engram-native-graph-sync")
    env.d.rust_native_sync_supported = lambda: True
    env.rc = lambda cmd: 1
    check("an unbuilt neo4j fails the task", env.d.task_graph(), False)
    # A config Rust cannot load is still refused before anything runs.
    env = Env(tmp, {"addons": {"graph": "neo4j", "bogus": [1]}, "graph": {"backend": "nope"}},
              footprint=False)
    env.rust = executable(env.tmp / "rust" / "engram-native-graph-sync")
    env.d.rust_native_sync_supported = lambda: True
    if env.d.engram_addons.config_error(env.conf):
        check("a bad config runs nothing", (env.d.task_graph(), env.ran), (False, []))


def test_the_neo4j_probe_reads_the_footprints_config_key(tmp):
    key = FIXTURE["graphiti_footprint"]["service"]["config_key"]
    check("the fixture's key", key, "graph.neo4j_uri")
    section, name = key.split(".")
    env = Env(tmp, {section: {name: "bolt://neo.example:7777"}})
    check("config key read", env.d._neo4j_uri(), "bolt://neo.example:7777")
    os.environ["NEO4J_URI"] = "bolt://from-env:1"
    check("NEO4J_URI beats the config", env.d._neo4j_uri(), "bolt://from-env:1")
    os.environ.pop("NEO4J_URI")
    env.conf = {}
    check("default", env.d._neo4j_uri(), "bolt://127.0.0.1:7687")


def test_the_real_probe_is_a_tcp_connect_to_that_uri(tmp):
    env = Env(tmp, {"graph": {"neo4j_uri": "bolt://neo.example:7777"}})
    import socket
    seen = []

    class Sock:
        def __enter__(self):
            return self

        def __exit__(self, *a):
            return False

    def connect(addr, timeout=None):
        seen.append((addr, timeout))
        return Sock()

    real = socket.create_connection
    socket.create_connection = connect
    try:
        probe = importlib.util.spec_from_file_location(
            "engram_daemon_probe_test", ROOT / "daemon" / "engram-daemon.py")
        mod = importlib.util.module_from_spec(probe)
        probe.loader.exec_module(mod)
        check("up", mod._neo4j_up(), True)
        socket.create_connection = lambda *a, **k: (_ for _ in ()).throw(OSError("refused"))
        check("down", mod._neo4j_up(), False)
    finally:
        socket.create_connection = real
    check("connected to the configured host and port", seen[0][0], ("neo.example", 7777))


# ---- health ---------------------------------------------------------------------
def test_health_reports_neo4j_only_under_graphiti(tmp):
    for conf, want in ((selects("graphiti"), True), (selects("sqlite"), None)):
        env = Env(tmp, conf)
        sys.modules["engram_llm"] = types.SimpleNamespace(health=lambda cfg: {})
        try:
            env.d.task_health()
        finally:
            sys.modules.pop("engram_llm", None)
        line = json.loads(env.logged[-1].split("health: ", 1)[1])
        check(f"{conf}: neo4j key", line.get("neo4j"), want)
        check(f"{conf}: probed", env.probes, 1 if want else 0)


# ---- export / reconcile -----------------------------------------------------------
def maintenance_argv(env, flags, slug="-store", tenant=None):
    argv = [str(env.python), str(env.graph / "graph_sync.py"), "--slug", slug]
    if tenant:
        argv += ["--tenant", tenant]
    return argv + flags


def exporting(conf):
    """`conf` with the opt-in `daemon.graphiti_export: true`."""
    return {**conf, "daemon": {**conf.get("daemon", {}), "graphiti_export": True}}


def test_export_and_reconcile_run_under_graphiti(tmp):
    env = Env(tmp, exporting(selects("graphiti")))
    env.rust = Path("/never/run/engram-graph-sync")
    check("task_export", env.d.task_export(), True)
    check("task_reconcile", env.d.task_reconcile(), True)
    check("argv", env.ran, [maintenance_argv(env, ["--export", "--verify"]),
                            maintenance_argv(env, ["--reconcile"])])
    check("add-on python, never sys.executable", any(c[0] == sys.executable for c in env.ran), False)

    conf = {**exporting(selects("graphiti")), "tenants": {"a": {"slugs": ["-a1"]}, "b": {"slugs": ["-b1"]}}}
    env = Env(tmp, conf)
    check("tenanted export", env.d.task_export(), True)
    check("one pass per tenant", env.ran, [maintenance_argv(env, ["--export", "--verify"], "-a1", "a"),
                                           maintenance_argv(env, ["--export", "--verify"], "-b1", "b")])
    env.rc = lambda cmd: 1
    check("a failing pass is a failure", env.d.task_reconcile(), False)

    # A tenant with several stores is exported and reconciled ONCE: both children act on
    # the tenant's whole group, so a pass per slug would re-export it N times.
    conf = {**exporting(selects("graphiti")), "tenants": {"a": {"slugs": ["-a1", "-a2"]}, "b": {"slugs": ["-b1"]}}}
    env = Env(tmp, conf)
    check("multi-store tenant export", env.d.task_export(), True)
    check("one export per tenant, not per slug", env.ran,
          [maintenance_argv(env, ["--export", "--verify"], "-a1", "a"),
           maintenance_argv(env, ["--export", "--verify"], "-b1", "b")])
    env = Env(tmp, conf)
    check("multi-store tenant reconcile", env.d.task_reconcile(), True)
    check("one reconcile per tenant, not per slug", env.ran,
          [maintenance_argv(env, ["--reconcile"], "-a1", "a"),
           maintenance_argv(env, ["--reconcile"], "-b1", "b")])


def test_export_is_off_by_default_and_runs_nothing(tmp):
    base = {**selects("graphiti"), "tenants": {"a": {"slugs": ["-a1"]}, "b": {"slugs": ["-b1"]}}}
    for label, conf in (("unset", selects("graphiti")), ("tenanted, unset", base),
                        ("false", {**selects("graphiti"), "daemon": {"graphiti_export": False}}),
                        ("empty daemon block", {**selects("graphiti"), "daemon": None}),
                        ("null", {**selects("graphiti"), "daemon": {"graphiti_export": None}}),
                        ("quoted true", {**selects("graphiti"), "daemon": {"graphiti_export": "true"}}),
                        ("1", {**selects("graphiti"), "daemon": {"graphiti_export": 1}})):
        env = Env(tmp, conf)
        check(f"{label}: a skip (None), not a failure", env.d.task_export(), None)
        check(f"{label}: no child spawned", env.ran, [])
        check(f"{label}: Neo4j not probed", env.probes, 0)
        check(f"{label}: the reason is logged", env.logged,
              ["export: graphiti export is off; set daemon.graphiti_export: true to enable"])
        check(f"{label}: no export dir", (env.graph / "export").exists(), False)
        # reconcile is unaffected by the key
        check(f"{label}: reconcile still runs", env.d.task_reconcile() is not None, True)
        check(f"{label}: ...and spawns its child", [c[-1] for c in env.ran][:1], ["--reconcile"])

    # The skip is stamped: off is permanent, so the tick neither fails nor retries it, and
    # a missing footprint or a down Neo4j does not turn it into a deferral.
    env = Env(tmp, selects("graphiti"), footprint=False)
    env.neo4j = False
    env.d.STATE = env.bin / "daemon_state.json"
    env.d.ORDER = ["export"]
    check("off + no footprint + Neo4j down: the tick has no failures", env.d.tick(), [])
    check("...and export is stamped", sorted(json.loads(env.d.STATE.read_text())), ["export"])
    check("...with nothing run", env.ran, [])

    # On: today's behaviour, and the child is given the per-tenant directory.
    conf = exporting({**selects("graphiti"), "tenants": {"a": {"slugs": ["-a1"]}}})
    env = Env(tmp, conf)
    check("on: task_export", env.d.task_export(), True)
    check("on: one child, graph_sync --export --verify for the tenant", env.ran,
          [maintenance_argv(env, ["--export", "--verify"], "-a1", "a")])
    check("on: the reason is not logged", any("graphiti export is off" in l for l in env.logged), False)


def test_export_and_reconcile_defer_without_neo4j_or_footprint(tmp):
    env = Env(tmp, exporting(selects("graphiti")))
    env.neo4j = False
    check("export, Neo4j down", env.d.task_export(), False)
    check("reconcile, Neo4j down", env.d.task_reconcile(), False)
    check("nothing ran", env.ran, [])

    env = Env(tmp, exporting(selects("graphiti")), footprint=False)
    check("export, no footprint", env.d.task_export(), False)
    check("reconcile, no footprint", env.d.task_reconcile(), False)
    check("nothing ran", env.ran, [])
    check("Neo4j not probed without a footprint", env.probes, 0)
    assert "Python footprint is not installed" in env.text(), env.text()


def test_export_and_reconcile_are_a_permanent_skip_otherwise(tmp):
    for conf in ({}, selects("sqlite"), selects("neo4j"), selects("kuzu"),
                 {"graph": {"backend": "native"}}):
        env = Env(tmp, conf)
        env.neo4j = False
        for task in (env.d.task_export, env.d.task_reconcile):
            check(f"{conf}: {task.__name__} is None, not False", task(), None)
        check(f"{conf}: nothing ran", env.ran, [])
        check(f"{conf}: silent", env.logged, [])
        check(f"{conf}: Neo4j not probed", env.probes, 0)

    # A skip is stamped (it never retries every tick); a deferral is not.
    env = Env(tmp, selects("sqlite"))
    env.d.STATE = env.bin / "daemon_state.json"
    env.d.ORDER = ["export", "reconcile"]
    check("the tick has no failures under sqlite", env.d.tick(), [])
    stamped = json.loads(env.d.STATE.read_text())
    check("both stamped", sorted(stamped), ["export", "reconcile"])
    env = Env(tmp, exporting(selects("graphiti")))
    env.neo4j = False
    env.d.STATE = env.bin / "daemon_state.json"
    env.d.ORDER = ["export", "reconcile"]
    check("a deferral is a failed tick", env.d.tick(), ["export", "reconcile"])
    check("...and is not stamped", json.loads(env.d.STATE.read_text()), {})


def test_the_new_tasks_are_scheduled(tmp):
    env = Env(tmp, {})
    for name in ("export", "reconcile"):
        assert name in env.d.ORDER and name in env.d.TASKS, name
        check(f"{name} interval", env.d.DEFAULT_INTERVALS[name], 79200)
    check("ORDER and TASKS list the same tasks", set(env.d.ORDER), set(env.d.TASKS))
    check("a configured interval wins", Env(tmp, {"daemon": {"intervals": {"export": 5}}}).d.intervals()["export"], 5)


def main():
    tests = [v for k, v in sorted(globals().items()) if k.startswith("test_") and callable(v)]
    saved = {k: os.environ.get(k) for k in ENV_KEYS + ("HOME",)}
    saved_ai = sys.modules.get("memory_ai")
    try:
        for test in tests:
            with tempfile.TemporaryDirectory() as tmp:
                try:
                    test(tmp)
                except Exception as error:   # report every failing test, not the first
                    FAILURES.append(f"{test.__name__}: {type(error).__name__}: {error}")
    finally:
        for key, value in saved.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value
        if saved_ai is None:
            sys.modules.pop("memory_ai", None)
        else:
            sys.modules["memory_ai"] = saved_ai
    if FAILURES:
        print("\n".join(FAILURES))
        sys.exit(1)
    print(f"ok — the daemon's graph task dispatches on addons.graph ({len(tests)} checks)")


if __name__ == "__main__":
    main()
