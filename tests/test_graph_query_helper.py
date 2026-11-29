#!/usr/bin/env python3
"""bin/engram_graph_query.py against a stub binary (ENGRAM_GRAPH_QUERY).

The helper is the Python half of the engram-graph-query seam. The stub is a shell
script that records its argv and the ENGRAM_BIN it was given, then prints a canned
stdout/stderr and exits with a canned code, so every branch of the helper is covered
without the Rust binary. tests/test_graph_query_cli.sh runs the same helper against the
real binary when it is built.

Covers: the two-step binary lookup; argv (the `=` form, no --tenant unless asked, the
config resolved like Rust); ENGRAM_BIN in the child environment; the golden fixture
(tests/fixtures/graph_query_docs.json) parsed through every verb and exit code; the
skew and failure mapping; the contract number read from engram_addons; the timeout;
the three is_stale outcomes. Runs on Python 3.9.
"""
import hashlib
import importlib.util
import json
import os
import stat
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FIXTURE = json.loads((ROOT / "tests" / "fixtures" / "graph_query_docs.json").read_text())
FAILURES = []

STUB = """#!/bin/sh
# Test stub for engram-graph-query. $STUB_DIR holds the canned answer.
d="${STUB_DIR:?}"
: > "$d/argv"
for a in "$@"; do printf '%s\\n' "$a" >> "$d/argv"; done
printf '%s' "${ENGRAM_BIN-<unset>}" > "$d/engram_bin"
printf '%s' "${ENGRAM_TENANT-<unset>}" > "$d/engram_tenant"
[ -f "$d/sleep" ] && sleep "$(cat "$d/sleep")"
[ -f "$d/stderr" ] && cat "$d/stderr" >&2
[ -f "$d/stdout" ] && cat "$d/stdout"
[ -f "$d/kill" ] && kill -9 $$
exit "$(cat "$d/code" 2>/dev/null || echo 0)"
"""


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


def expect(label, exc, fn):
    """Run fn; record a failure unless it raises exactly `exc`. Returns the exception."""
    try:
        fn()
    except Exception as error:  # noqa: BLE001 - classified below
        if type(error) is not exc:
            FAILURES.append(f"{label}: raised {type(error).__name__}: {error}, want {exc.__name__}")
        return error
    FAILURES.append(f"{label}: no exception, want {exc.__name__}")
    return None


class Stub:
    """One stub binary and the directory it reads its canned answer from."""

    def __init__(self, base):
        self.dir = Path(tempfile.mkdtemp(dir=base))
        self.exe = self.dir / "engram-graph-query"
        self.exe.write_text(STUB)
        self.exe.chmod(self.exe.stat().st_mode | stat.S_IXUSR)

    def answer(self, stdout=None, code=0, stderr=None, sleep=None, kill=False):
        for name in ("stdout", "stderr", "sleep", "kill", "code"):
            (self.dir / name).unlink(missing_ok=True)
        if stdout is not None:
            (self.dir / "stdout").write_text(stdout if isinstance(stdout, str) else json.dumps(stdout))
        if stderr is not None:
            (self.dir / "stderr").write_text(stderr)
        if sleep is not None:
            (self.dir / "sleep").write_text(str(sleep))
        if kill:
            (self.dir / "kill").write_text("1")
        (self.dir / "code").write_text(str(code))

    def argv(self):
        return (self.dir / "argv").read_text().splitlines()

    def seen(self, name):
        return (self.dir / name).read_text()

    def env(self, **extra):
        env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "STUB_DIR": str(self.dir),
               "ENGRAM_GRAPH_QUERY": str(self.exe)}
        env.update(extra)
        return env


def main():
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        home = tmp / "home"
        home.mkdir()
        os.environ["HOME"] = str(home)
        for name in ("ENGRAM_BIN", "ENGRAM_CONFIG", "ENGRAM_GRAPH_QUERY", "ENGRAM_TENANT"):
            os.environ.pop(name, None)

        # The helper as installed: next to engram_addons.py.
        bindir = tmp / "bin"
        bindir.mkdir()
        for name in ("engram_graph_query.py", "engram_addons.py"):
            (bindir / name).write_bytes((ROOT / "bin" / name).read_bytes())
        gq = load("engram_graph_query_under_test", bindir / "engram_graph_query.py")
        addons = load("engram_addons_for_test", ROOT / "bin" / "engram_addons.py")
        gq.GRACE_S = 0.3

        stub = Stub(tmp)
        ok_doc = {"contract": addons.GRAPH_CONTRACT_VERSION, "tool": "engram-graph-query",
                  "verb": "stats", "ok": True, "addon": "sqlite", "granularity": "slug",
                  "rows": [{"slug": "-root", "tenant": "homelab", "group": "homelab", "ok": True,
                            "stats": {"episodes": 1, "entities": 2, "facts": 3}}],
                  "totals": {"episodes": 1, "entities": 2, "facts": 3}}

        # --- the contract number is the one engram_addons mirrors ---------------------
        check("contract", gq.contract_version(), addons.GRAPH_CONTRACT_VERSION)
        check("fixture contract", FIXTURE["contract"], gq.contract_version())

        # --- binary lookup: ENGRAM_GRAPH_QUERY, then <ENGRAM_BIN or ~/.claude>/rust -----
        engram_bin = tmp / "engram-home"
        (engram_bin / "rust").mkdir(parents=True)
        installed = engram_bin / "rust" / "engram-graph-query"
        installed.write_text("#!/bin/sh\nexit 0\n")
        installed.chmod(0o755)
        check("lookup: nothing set, no ~/.claude", gq.find_binary(env={}), None)
        check("lookup: engram_bin argument", gq.find_binary(engram_bin, env={}), installed)
        check("lookup: ENGRAM_BIN", gq.find_binary(env={"ENGRAM_BIN": str(engram_bin)}), installed)
        check("lookup: ENGRAM_GRAPH_QUERY wins",
              gq.find_binary(engram_bin, env={"ENGRAM_GRAPH_QUERY": str(stub.exe)}), stub.exe)
        check("lookup: an override that does not exist does not fall through",
              gq.find_binary(engram_bin, env={"ENGRAM_GRAPH_QUERY": str(tmp / "nope")}), None)
        check("lookup: empty override is unset",
              gq.find_binary(engram_bin, env={"ENGRAM_GRAPH_QUERY": "  "}), installed)
        (home / ".claude" / "rust").mkdir(parents=True)
        home_bin = home / ".claude" / "rust" / "engram-graph-query"
        home_bin.write_text("#!/bin/sh\nexit 0\n")
        home_bin.chmod(0o755)
        check("lookup: ~/.claude default", gq.find_binary(env={}), home_bin)
        home_bin.chmod(0o644)
        check("lookup: not executable is not found", gq.find_binary(env={}), None)

        error = expect("no binary", gq.GraphQueryUnavailable,
                       lambda: gq.stats(["-root"], env={}, engram_bin=tmp / "empty"))
        check("no binary: message", error is not None and "is not installed" in str(error)
              and str(tmp / "empty" / "rust" / "engram-graph-query") in str(error)
              and "run install.sh" in str(error), True)
        check("no binary: kind", error.kind if error else None, "not_installed")

        # --- argv -----------------------------------------------------------------------
        stub.answer(ok_doc)
        env = stub.env(ENGRAM_BIN=str(engram_bin))
        doc = gq.stats(["-root", "-srv-a"], env=env, timeout_ms=3000)
        check("stats returns the document", doc, ok_doc)
        cfg = str(engram_bin / "engram.yaml")
        check("argv: stats", stub.argv(),
              ["--config", cfg, "--timeout-ms", "3000", "stats", "--slug=-root", "--slug=-srv-a"])
        gq.stats(["-root"], env=env, config=tmp / "other.yaml")
        check("argv: explicit config", stub.argv()[:2], ["--config", str(tmp / "other.yaml")])
        gq.stats(["-root"], env=stub.env(ENGRAM_BIN=str(engram_bin), ENGRAM_CONFIG=str(tmp / "env.yaml")))
        check("argv: ENGRAM_CONFIG", stub.argv()[:2], ["--config", str(tmp / "env.yaml")])
        check("argv: the default timeout", stub.argv()[2:4], ["--timeout-ms", "10000"])
        gq.stats(["-root"], env=env, tenant="homelab")
        check("argv: --tenant only when asked", stub.argv()[-2:], ["--slug=-root", "--tenant=homelab"])
        gq.stats(["-root"], env=env)
        check("argv: no --tenant by default", [a for a in stub.argv() if a.startswith("--tenant")], [])

        nb = dict(ok_doc, verb="neighbors", rows=[{"slug": "-root", "tenant": "homelab", "group": "homelab",
                                                    "ok": True, "entity": "-odd", "edges": []}])
        stub.answer(nb)
        row = gq.neighbors("-root", "-odd", 7, env=env)
        check("neighbors returns the row", row, nb["rows"][0])
        check("argv: neighbors, equals form for a hyphen-leading entity", stub.argv()[4:],
              ["neighbors", "--slug=-root", "--entity=-odd", "--limit=7"])
        gq.neighbors("-root", "x", env=env)
        check("argv: neighbors default limit", stub.argv()[-1], "--limit=50")
        expect("neighbors without entity", gq.GraphQueryUsage,
               lambda: gq.query("neighbors", ["-root"], env=env))
        expect("neighbors, slug missing from the document", gq.GraphQueryUnavailable,
               lambda: gq.neighbors("-other", "x", env=env))

        sf = dict(ok_doc, verb="synced-files", rows=[{"slug": "-root", "ok": True, "files": []},
                                                      {"slug": "-srv-a", "ok": True, "files": []}])
        stub.answer(sf)
        check("synced_files keys rows by slug", sorted(gq.synced_files(["-root", "-srv-a"], env=env)),
              ["-root", "-srv-a"])
        check("argv: synced-files verb", stub.argv()[4], "synced-files")
        stub.answer(dict(sf, verb="evidence"))
        check("evidence keys rows by slug", sorted(gq.evidence(["-root", "-srv-a"], env=env)),
              ["-root", "-srv-a"])
        check("argv: evidence verb", stub.argv()[4], "evidence")
        check("rows_by_slug", gq.rows_by_slug({"rows": [{"slug": "a"}, {"slug": "b"}]}),
              {"a": {"slug": "a"}, "b": {"slug": "b"}})

        # --- bad calls never spawn ------------------------------------------------------
        before = stub.argv()
        expect("unknown verb", gq.GraphQueryUsage, lambda: gq.query("pending-count", ["-root"], env=env))
        expect("no slugs", gq.GraphQueryUsage, lambda: gq.query("stats", [], env=env))
        expect("a bare string is not a slug list", gq.GraphQueryUsage, lambda: gq.query("stats", "-root", env=env))
        expect("an empty slug", gq.GraphQueryUsage, lambda: gq.query("stats", [""], env=env))
        for bad in (-1, 1.5, "7", True):
            expect("bad limit %r" % (bad,), gq.GraphQueryUsage,
                   lambda bad=bad: gq.neighbors("-root", "x", bad, env=env))
        expect("bad timeout", gq.GraphQueryUsage, lambda: gq.query("stats", ["-root"], env=env, timeout_ms=0))
        expect("NUL in a slug", gq.GraphQueryUsage, lambda: gq.query("stats", ["a\0b"], env=env))
        check("no spawn for a bad call", stub.argv(), before)

        # --- the child environment ------------------------------------------------------
        stub.answer(ok_doc)
        gq.stats(["-root"], env=stub.env(ENGRAM_BIN=str(engram_bin)))
        check("child ENGRAM_BIN: the caller's", stub.seen("engram_bin"), str(engram_bin))
        gq.stats(["-root"], env=stub.env())
        check("child ENGRAM_BIN: set to ~/.claude when the parent has none", stub.seen("engram_bin"),
              str(home / ".claude"))
        gq.stats(["-root"], env=stub.env(), engram_bin=engram_bin)
        check("child ENGRAM_BIN: the engram_bin argument", stub.seen("engram_bin"), str(engram_bin))
        gq.stats(["-root"], env=stub.env(ENGRAM_BIN="  "))
        check("child ENGRAM_BIN: blank counts as unset", stub.seen("engram_bin"), str(home / ".claude"))
        gq.stats(["-root"], env=stub.env(ENGRAM_TENANT="homelab"))
        check("child env is inherited (ENGRAM_TENANT passes through, the binary ignores it)",
              stub.seen("engram_tenant"), "homelab")
        os.environ["ENGRAM_GRAPH_QUERY"] = str(stub.exe)
        os.environ["STUB_DIR"] = str(stub.dir)
        gq.stats(["-root"])
        check("env defaults to os.environ", stub.argv()[4], "stats")
        del os.environ["ENGRAM_GRAPH_QUERY"], os.environ["STUB_DIR"]

        # --- the golden fixture, through every verb and exit code ------------------------
        seen_exits = set()
        for case in FIXTURE["cases"]:
            name, want_doc, code = case["name"], case["document"], case["exit"]
            argv = case.get("argv") or ["stats", "--slug=-root"]
            verb = argv[0] if case.get("argv") else (want_doc.get("verb") or "stats")
            slugs = [a.split("=", 1)[1] for a in argv if a.startswith("--slug=")] or ["-root"]
            entity = next((a.split("=", 1)[1] for a in argv if a.startswith("--entity=")), None)
            stub.answer(json.dumps(want_doc), code=code, stderr=json.dumps(want_doc.get("error", "")))
            seen_exits.add(code)
            call = lambda: gq.query(verb, slugs, entity=entity, env=env)  # noqa: E731
            label = "fixture '%s'" % name
            if code in (0, 4):
                check(label, call(), want_doc)
            elif code == 3:
                error = expect(label, gq.GraphQueryRefused, call)
                check(label + ": hint", str(error), want_doc["error"]["message"])
                check(label + ": kind", error.kind, want_doc["error"]["kind"])
            elif code == 2 and want_doc.get("verb") is None:
                # clap's own refusal (verb null): the helper never sends what clap rejects,
                # so it is a binary that predates the request
                error = expect(label, gq.GraphQueryUnavailable, call)
                check(label + ": kind", error.kind if error else None, "skew")
                check(label + ": message", error is not None and all(part in str(error) for part in (
                    want_doc["error"]["message"], "predates this engram", "re-run install.sh")), True)
            elif code == 2:
                error = expect(label, gq.GraphQueryUsage, call)
                check(label + ": message", str(error), want_doc["error"]["message"])
                check(label + ": kind", error.kind, want_doc["error"]["kind"])
        check("fixture exercises exits 0, 2, 3, 4", sorted(seen_exits), [0, 2, 3, 4])
        for verb in ("stats", "neighbors", "synced-files", "evidence"):
            for addon in ("sqlite", "graphiti"):
                check("fixture has %s %s" % (addon, verb), any(
                    c["addon"] == addon and c["document"].get("verb") == verb for c in FIXTURE["cases"]), True)

        # exit 4 keeps its rows, failed ones included
        failed = next(c for c in FIXTURE["cases"] if c["name"] == "rows that failed")
        stub.answer(json.dumps(failed["document"]), code=4)
        rows = gq.rows_by_slug(gq.stats(["-root", "-nobody", "a/b"], env=env))
        check("exit 4: ok row", rows["-root"]["ok"], True)
        check("exit 4: failed row", (rows["-nobody"]["ok"], rows["-nobody"]["error"]["kind"]),
              (False, "unowned_store"))

        # --- skew and failure mapping ---------------------------------------------------
        stub.answer(stdout="", code=2, stderr="error: unrecognized subcommand 'evidence'\n\nUsage: x")
        error = expect("old binary: exit 2, no document", gq.GraphQueryUnavailable,
                       lambda: gq.evidence(["-root"], env=env))
        text = str(error)
        check("old binary: message", all(part in text for part in (
            "did not answer 'evidence' (exit 2)", "unrecognized subcommand", "predates this engram",
            "re-run install.sh")), True)
        check("old binary: kind", error.kind, "skew")

        # clap's refusal, as the real binary prints it: a usage document with verb null.
        stub.answer(stdout=json.dumps({"contract": 1, "tool": "engram-graph-query", "verb": None, "ok": False,
                                       "error": {"kind": "usage",
                                                 "message": "error: unexpected argument '--newflag'"}}), code=2)
        error = expect("old binary: exit 2, parse-level usage document", gq.GraphQueryUnavailable,
                       lambda: gq.stats(["-root"], env=env))
        check("old binary: parse-level document is skew", error.kind if error else None, "skew")
        check("old binary: parse-level message", all(part in str(error) for part in (
            "did not answer 'stats' (exit 2): error: unexpected argument", "predates this engram",
            "re-run install.sh")), True)
        # a usage document that names its verb got past parsing: the caller's problem
        stub.answer(stdout=json.dumps({"contract": 1, "tool": "engram-graph-query", "verb": "stats", "ok": False,
                                       "error": {"kind": "usage", "message": "bad run"}}), code=2)
        error = expect("exit 2, usage document with a verb", gq.GraphQueryUsage, lambda: gq.stats(["-root"], env=env))
        check("exit 2, usage document with a verb: kind", error.kind if error else None, "usage")

        stub.answer(stdout="not json at all", code=2)
        expect("exit 2 with garbage", gq.GraphQueryUnavailable, lambda: gq.stats(["-root"], env=env))
        stub.answer(stdout=json.dumps({"hello": "world"}), code=2)
        expect("exit 2 with a foreign JSON object", gq.GraphQueryUnavailable, lambda: gq.stats(["-root"], env=env))
        stub.answer(stdout=json.dumps({"contract": 1, "tool": "engram-graph-query", "verb": "stats", "ok": False,
                                       "error": {"kind": "backend", "message": "x"}}), code=2)
        expect("exit 2 with a non-usage error kind", gq.GraphQueryUnavailable, lambda: gq.stats(["-root"], env=env))

        stub.answer(stdout="", code=3, stderr="the add-on is not built")
        error = expect("exit 3 without a document", gq.GraphQueryRefused, lambda: gq.stats(["-root"], env=env))
        check("exit 3 without a document: stderr is the hint", str(error), "the add-on is not built")

        stub.answer(stdout=json.dumps(dict(ok_doc, contract=2)), code=0)
        error = expect("contract mismatch", gq.GraphQueryUnavailable, lambda: gq.stats(["-root"], env=env))
        check("contract mismatch: kind", error.kind if error else None, "contract")
        stub.answer(stdout=json.dumps({k: v for k, v in ok_doc.items() if k != "contract"}), code=0)
        expect("contract absent", gq.GraphQueryUnavailable, lambda: gq.stats(["-root"], env=env))
        stub.answer(stdout=json.dumps(dict(ok_doc, contract=2, ok=False, error={"kind": "unsupported", "message": "m"})),
                    code=3)
        expect("contract mismatch beats the exit-3 hint", gq.GraphQueryUnavailable,
               lambda: gq.stats(["-root"], env=env))
        stub.answer(stdout=json.dumps(dict(ok_doc, verb="evidence")), code=0)
        expect("document for another verb", gq.GraphQueryUnavailable, lambda: gq.stats(["-root"], env=env))

        stub.answer(stdout="<html>", code=0)
        error = expect("exit 0, not JSON", gq.GraphQueryUnavailable, lambda: gq.stats(["-root"], env=env))
        check("exit 0, not JSON: kind", error.kind if error else None, "output")
        stub.answer(stdout=json.dumps(dict(ok_doc, rows="nope")), code=0)
        expect("rows not a list", gq.GraphQueryUnavailable, lambda: gq.stats(["-root"], env=env))
        stub.answer(stdout=json.dumps(dict(ok_doc, ok=False)), code=0)
        expect("exit 0 with ok=false", gq.GraphQueryUnavailable, lambda: gq.stats(["-root"], env=env))
        stub.answer(stdout=json.dumps(ok_doc), code=4)
        expect("exit 4 with ok=true", gq.GraphQueryUnavailable, lambda: gq.stats(["-root"], env=env))

        stub.answer(stdout="", code=1, stderr="panicked at src/main.rs")
        error = expect("exit 1", gq.GraphQueryUnavailable, lambda: gq.stats(["-root"], env=env))
        check("exit 1: message", error is not None and "exit 1" in str(error) and "panicked" in str(error), True)
        stub.answer(stdout="", code=0, kill=True)
        error = expect("killed by a signal", gq.GraphQueryUnavailable, lambda: gq.stats(["-root"], env=env))
        check("killed by a signal: message", error is not None and "signal 9" in str(error), True)
        stub.answer(stdout="", code=137)
        expect("an unlisted exit code", gq.GraphQueryUnavailable, lambda: gq.stats(["-root"], env=env))

        notexec = Stub(tmp)
        notexec.exe.write_text("not a program\n")
        error = expect("cannot exec", gq.GraphQueryUnavailable,
                       lambda: gq.stats(["-root"], env=notexec.env()))
        check("cannot exec: kind", error.kind if error else None, "spawn")

        # --- the timeout ----------------------------------------------------------------
        stub.answer(ok_doc, sleep=5)
        started = time.monotonic()
        error = expect("hung binary", gq.GraphQueryUnavailable,
                       lambda: gq.stats(["-root"], env=env, timeout_ms=200))
        elapsed = time.monotonic() - started
        check("hung binary: stopped at budget + grace", 0.4 < elapsed < 3.0, True)
        check("hung binary: kind", error.kind if error else None, "timeout")
        check("hung binary: the budget was handed to the binary", stub.argv()[2:4], ["--timeout-ms", "200"])

        # --- the contract number comes from engram_addons, next to the helper ----------
        lonely = tmp / "lonely"
        lonely.mkdir()
        (lonely / "engram_graph_query.py").write_bytes((ROOT / "bin" / "engram_graph_query.py").read_bytes())
        gq2 = load("engram_graph_query_lonely", lonely / "engram_graph_query.py")
        stub.answer(ok_doc)
        error = expect("engram_addons missing", gq2.GraphQueryUnavailable,
                       lambda: gq2.stats(["-root"], env=env))
        check("engram_addons missing: message", error is not None and "engram_addons" in str(error), True)
        check("engram_addons missing: kind", error.kind if error else None, "helper")
        (lonely / "engram_addons.py").write_text("GRAPH_CONTRACT_VERSION = 7\n")
        gq3 = load("engram_graph_query_seven", lonely / "engram_graph_query.py")
        check("contract read from the neighbouring engram_addons", gq3.contract_version(), 7)
        expect("a document at contract 1 against a helper at 7", gq3.GraphQueryUnavailable,
               lambda: gq3.stats(["-root"], env=env))
        stub.answer(stdout=json.dumps(dict(ok_doc, contract=7)))
        check("a document at contract 7 against a helper at 7", gq3.stats(["-root"], env=env)["contract"], 7)

        # --- is_stale -------------------------------------------------------------------
        memory = tmp / "a.md"
        memory.write_bytes(b"hello\n")
        sha = hashlib.sha256(b"hello\n").hexdigest()
        old, new = 1_600_000_000, 2_000_000_000
        os.utime(memory, (new, new))
        check("stale: sha matches", gq.is_stale(memory, {"content_sha256": sha, "synced_at": old}), False)
        check("stale: sha differs", gq.is_stale(memory, {"content_sha256": "0" * 64}), True)
        check("stale: sha beats synced_at (mtime newer, sha same)",
              gq.is_stale(memory, {"content_sha256": sha, "synced_at": old}), False)
        check("stale: sha compares case-insensitively",
              gq.is_stale(memory, {"content_sha256": sha.upper()}), False)
        check("stale: no sha, mtime after synced_at", gq.is_stale(memory, {"synced_at": old}), True)
        check("stale: no sha, mtime before synced_at", gq.is_stale(memory, {"synced_at": new + 5}), False)
        check("stale: no sha, mtime equal", gq.is_stale(memory, {"synced_at": new}), False)
        check("stale: null sha falls back to synced_at",
              gq.is_stale(memory, {"content_sha256": None, "synced_at": old}), True)
        check("stale: neither is None", gq.is_stale(memory, {"synced_at": None}), None)
        check("stale: neither, keys absent is None", gq.is_stale(memory, {"file": "a.md"}), None)
        check("stale: a missing file is None", gq.is_stale(tmp / "gone.md", {"content_sha256": sha}), None)
        check("stale: a missing file is None (synced_at)", gq.is_stale(tmp / "gone.md", {"synced_at": old}), None)
        check("stale: not a mapping", gq.is_stale(memory, None), None)

    if FAILURES:
        print("FAIL: test_graph_query_helper")
        for line in FAILURES:
            print("  - " + line)
        return 1
    print("ok: test_graph_query_helper")
    return 0


if __name__ == "__main__":
    sys.exit(main())
