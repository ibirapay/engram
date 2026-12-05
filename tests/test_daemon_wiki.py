#!/usr/bin/env python3
"""The daemon's wiki task follows addons.wiki (design section 3, one check per table row).

  1. a config that does not load           -> False, the error logged (as task_graph)
  2. an unknown value                      -> None, the problem logged once, nothing spawned
  3. false                                 -> None, logged only when a tenant has a vault
  4. no tenant on                          -> None; the problem logged under `true`, silent under auto
  5. vectors off / provider unsupported    -> None, silent
  6. wiki on, engram-wiki-index missing    -> False, "run install.sh"
  7. Qdrant down                           -> False
  8. one child per wiki-on tenant, sorted, failures isolated -> all(...); child exit 4 is False
     with the parity line (never a skip); an empty-vault tenant still gets one child.
Also: task_health reports `wiki` and `wiki_problem`, and the tick stamps a None and not a False.

`_run`, `_rust`, `_qdrant_up`, `_vector_enabled` and `rust_embedding_supported` are faked: no
child process, no socket, no Qdrant, no vault read.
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
            "ENGRAM_LOG_DIR", "ENGRAM_DAEMON_STATE", "ENGRAM_CONFIG", "CLAUDE_MEMORY_SLUG")
INDEXER = "/fake/rust/engram-wiki-index"


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


class Env:
    count = 0

    def __init__(self, tmp, conf, vectors=True, qdrant=True, indexer=True, supported=True):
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
            "engram_daemon_wiki_test", ROOT / "daemon" / "engram-daemon.py")
        self.d = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.d)
        self.ran, self.logged = [], []
        self.rc = lambda cmd: 0
        self.stderr = lambda cmd: ""
        self.probes = 0
        self.qdrant = qdrant

        def fake_run(cmd, timeout="task", output=None, errors=None):
            cmd = [str(c) for c in cmd]
            self.ran.append(cmd)
            if errors is not None:
                errors.append(self.stderr(cmd))
            return self.rc(cmd)

        def fake_up():
            self.probes += 1
            return self.qdrant

        self.d._run = fake_run
        self.d._qdrant_up = fake_up
        self.d._rust = lambda name: Path(INDEXER) if indexer and name == "engram-wiki-index" else None
        self.d.rust_embedding_supported = lambda: supported
        self.d.log = self.logged.append

    def text(self):
        return "\n".join(self.logged)

    def tenants_run(self):
        return [c[c.index("--tenant") + 1] for c in self.ran]


def conf(wiki="__absent__", **tenants):
    """A config with `addons.wiki` (omitted when absent) and tenants given as name=vault
    (None for a tenant with no vault)."""
    out = {"tenants": {name: ({"slugs": ["-" + name], "vault": vault} if vault
                              else {"slugs": ["-" + name]})
                       for name, vault in tenants.items()}}
    if wiki != "__absent__":
        out["addons"] = {"wiki": wiki}
    return out


# ---- table row 1: a config that does not load -----------------------------------
def test_row1_a_config_that_does_not_load_is_false(tmp):
    for bad in ({"addons": "x"}, {"addons": {"graph": 3, "wiki": True}},
                {"graph": {"backend": "nope"}}):
        bad = {**bad, "tenants": {"a": {"slugs": ["-a"], "vault": "/v"}}}
        env = Env(tmp, bad)
        check(f"{bad}: False", env.d.task_wiki(), False)
        check(f"{bad}: nothing ran", env.ran, [])
        check(f"{bad}: one line", len(env.logged), 1)
        assert env.text().startswith("wiki: "), env.text()
        check(f"{bad}: Qdrant not probed", env.probes, 0)


# ---- rows 2-4: permanent-off states return None ----------------------------------
def test_row2_an_unknown_value_is_none_and_spawns_nothing(tmp):
    for value in ("maybe", "Auto", "y", 3, [1], {"a": 1}):
        env = Env(tmp, conf(value, a="/v/a"))
        check(f"{value!r}: None", env.d.task_wiki(), None)
        check(f"{value!r}: nothing ran", env.ran, [])
        check(f"{value!r}: Qdrant not probed", env.probes, 0)
        check(f"{value!r}: one log line", len(env.logged), 1)
        assert "addons.wiki: unrecognised value" in env.text(), env.text()


def test_row3_false_is_none_and_logs_only_where_a_vault_is_left(tmp):
    for off in (False, "false", "no", "OFF"):
        env = Env(tmp, conf(off, a="/v/a", b="/v/b", c=None))
        check(f"{off!r}: None", env.d.task_wiki(), None)
        check(f"{off!r}: nothing ran", env.ran, [])
        check(f"{off!r}: the line", env.logged,
              ["wiki: off by addons.wiki: false; 2 vault(s) are not indexed"])
    env = Env(tmp, conf(False, a=None))
    check("no vault, off: None", env.d.task_wiki(), None)
    check("no vault, off: silent", env.logged, [])
    env = Env(tmp, conf(False))
    check("no tenants, off: silent", (env.d.task_wiki(), env.logged), (None, []))


def test_row4_no_tenant_on_is_none(tmp):
    env = Env(tmp, conf(True, a=None))
    check("true, no vault: None", env.d.task_wiki(), None)
    check("true, no vault: the problem",
          env.logged, ["wiki: addons.wiki is true but no tenant declares a vault, "
                       "so the wiki has nothing to serve"])
    check("nothing ran", env.ran, [])
    for wiki in ("auto", "__absent__", None, ""):
        env = Env(tmp, conf(wiki, a=None))
        check(f"{wiki!r}: None", env.d.task_wiki(), None)
        check(f"{wiki!r}: silent", env.logged, [])
    env = Env(tmp, {})
    check("no tenants at all: None, silent", (env.d.task_wiki(), env.logged), (None, []))
    check("blank vault is no vault", Env(tmp, conf(True, a="  ")).d.task_wiki(), None)


# ---- row 5: vectors off, provider unsupported ---------------------------------------
def test_row5_vectors_off_or_unsupported_provider_is_silent_none(tmp):
    for label, kwargs in (("vectors off", {"vectors": False}), ("unsupported", {"supported": False})):
        env = Env(tmp, conf("auto", a="/v/a"), **kwargs)
        check(f"{label}: None", env.d.task_wiki(), None)
        check(f"{label}: silent", env.logged, [])
        check(f"{label}: nothing ran", env.ran, [])
        check(f"{label}: Qdrant not probed", env.probes, 0)


# ---- row 6: wiki on, indexer missing -------------------------------------------------
def test_row6_a_missing_indexer_with_the_wiki_on_is_false_and_says_install(tmp):
    env = Env(tmp, conf("auto", a="/v/a"), indexer=False)
    check("False", env.d.task_wiki(), False)
    check("one line", len(env.logged), 1)
    assert "engram-wiki-index is not installed" in env.text() and "run install.sh" in env.text(), env.text()
    check("nothing ran", env.ran, [])
    # With the wiki off the same missing indexer is not a problem at all.
    env = Env(tmp, conf(False, a="/v/a"), indexer=False)
    check("off: None", env.d.task_wiki(), None)


# ---- row 7: Qdrant down ----------------------------------------------------------------
def test_row7_qdrant_down_is_false(tmp):
    env = Env(tmp, conf(True, a="/v/a"), qdrant=False)
    check("False", env.d.task_wiki(), False)
    check("probed once", env.probes, 1)
    check("nothing ran", env.ran, [])
    check("line", env.logged, ["wiki: Qdrant down — skipping"])


# ---- row 8: one child per wiki-on tenant -------------------------------------------------
def test_row8_one_child_per_wiki_on_tenant_sorted(tmp):
    for wiki in ("__absent__", "auto", True, "yes"):
        env = Env(tmp, conf(wiki, zed="/v/z", amy="/v/a", bare=None, mid="/v/m"))
        check(f"{wiki!r}: True", env.d.task_wiki(), True)
        check(f"{wiki!r}: sorted, vaulted only", env.tenants_run(), ["amy", "mid", "zed"])
        check(f"{wiki!r}: argv", env.ran[0],
              [INDEXER, "--config", str(env.d.ENGRAM_CONFIG), "--tenant", "amy"])
        check(f"{wiki!r}: silent", env.logged, [])


def test_row8_an_empty_vault_tenant_still_gets_one_child(tmp):
    # "Has a vault" is a config fact: the daemon never reads the directory.
    env = Env(tmp, conf("auto", clinic="/vaults/clinic-empty-and-not-even-present"))
    check("True", env.d.task_wiki(), True)
    check("exactly one child", env.tenants_run(), ["clinic"])


def test_row8_failures_are_isolated(tmp):
    env = Env(tmp, conf("auto", a="/v/a", b="/v/b", c="/v/c"))
    env.rc = lambda cmd: 1 if "b" in cmd else 0
    check("one failing tenant fails the task", env.d.task_wiki(), False)
    check("the others still ran", env.tenants_run(), ["a", "b", "c"])

    env = Env(tmp, conf("auto", a="/v/a", b="/v/b"))

    def boom(cmd, timeout="task", output=None, errors=None):
        env.ran.append([str(c) for c in cmd])
        if "a" in cmd:
            raise OSError("spawn failed")
        return 0

    env.d._run = boom
    check("an exception is a failure", env.d.task_wiki(), False)
    check("...and does not stop the next", env.tenants_run(), ["a", "b"])
    assert "wiki: a failed: spawn failed" in env.text(), env.text()


def test_row8_child_exit_4_is_false_with_the_parity_line(tmp):
    env = Env(tmp, conf("auto", a="/v/a", b="/v/b"))
    reason = "the wiki is switched off (addons.wiki: false in engram.yaml)"
    env.rc = lambda cmd: 4 if "a" in cmd else 0
    env.stderr = lambda cmd: "engram-wiki-index: %s\n" % reason
    check("exit 4 is a failure, not a skip", env.d.task_wiki(), False)
    check("the next tenant still ran", env.tenants_run(), ["a", "b"])
    check("the parity line", env.logged,
          ["wiki: engram-wiki-index refused a, which the daemon read as on: "
           "engram-wiki-index: " + reason])
    # Other non-zero exits are failures without the parity line.
    env = Env(tmp, conf("auto", a="/v/a"))
    env.rc = lambda cmd: 3
    check("exit 3 is False", env.d.task_wiki(), False)
    check("exit 3 has no parity line", env.logged, [])


# ---- scheduling and health ------------------------------------------------------------
def test_a_permanent_off_is_stamped_and_a_failure_is_not(tmp):
    env = Env(tmp, conf(False, a="/v/a"))
    env.d.STATE = env.bin / "daemon_state.json"
    env.d.ORDER = ["wiki"]
    check("off: no failed tasks", env.d.tick(), [])
    check("off: stamped", sorted(json.loads(env.d.STATE.read_text())), ["wiki"])
    env = Env(tmp, conf("auto", a="/v/a"), indexer=False)
    env.d.STATE = env.bin / "daemon_state.json"
    env.d.ORDER = ["wiki"]
    check("missing indexer: failed tick", env.d.tick(), ["wiki"])
    check("...not stamped", json.loads(env.d.STATE.read_text()), {})


def test_health_reports_the_wiki(tmp):
    def health(conf_):
        env = Env(tmp, conf_)
        env.d._graphiti_selected = lambda: False
        env.d._vector_enabled = lambda: False
        # Stub the LLM health probe: the real one would reach localhost:11434.
        sys.modules["engram_llm"] = types.SimpleNamespace(health=lambda cfg: {})
        try:
            env.d.task_health()
        finally:
            sys.modules.pop("engram_llm", None)
        return json.loads(env.logged[-1][len("health: "):])

    h = health(conf("auto", a="/v/a", b=None, c="/v/c"))
    check("on", h["wiki"], {"mode": "auto", "tenants": 2})
    check("no problem", "wiki_problem" in h, False)
    h = health(conf(False, a="/v/a"))
    check("off", h["wiki"], {"mode": "false", "tenants": 0})
    check("off is not a problem", "wiki_problem" in h, False)
    h = health(conf("maybe", a="/v/a"))
    check("unknown", h["wiki"], {"mode": "maybe", "tenants": 0})
    assert "unrecognised value 'maybe'" in h["wiki_problem"], h
    h = health(conf(True, a=None))
    check("true, no vault", h["wiki"], {"mode": "true", "tenants": 0})
    assert "no tenant declares a vault" in h["wiki_problem"], h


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
    print(f"ok — the daemon's wiki task follows addons.wiki ({len(tests)} checks)")


if __name__ == "__main__":
    main()
