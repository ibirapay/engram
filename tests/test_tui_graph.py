#!/usr/bin/env python3
"""bin/engram-tui.py graph views go through `engram-graph-query`, scoped by (owner, slug).

The Dashboard and Graph tabs used to read `index/graph.db` with stdlib sqlite3 and no
tenant filter (F1) and showed nothing on a graphiti box. They now ask the Rust binary
(through bin/engram_graph_query.py) for ONE store, `resolve_slug()`:

  * graph_stats(): `N memories, E entities, F facts (<addon> graph[, tenant-wide])`;
  * rows_graph(entity): the store's live edges, `rel -> other`, the fact as detail;
  * a graph that cannot answer is one explanatory row, never a traceback or a zero;
  * the call is short (`--timeout-ms 3000`: it runs inside the curses loop) and passes
    ENGRAM_TENANT as `--tenant=` only when it is set;
  * the TUI no longer opens any SQLite file, so a stray graph.db / ENGRAM_GRAPH_DB changes
    nothing.

The binary is a stub (ENGRAM_GRAPH_QUERY) that records argv and prints a golden document
from tests/fixtures/graph_query_docs.json, so nothing here needs Neo4j, the Rust binary or
a live install. The slug-resolution skew rules are in tests/test_engram_env_pin_readers.py.
"""
import importlib.util
import json
import os
import re
import sqlite3
import stat
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FIXTURE = json.loads((ROOT / "tests" / "fixtures" / "graph_query_docs.json").read_text())
CASES = {case["name"]: case["document"] for case in FIXTURE["cases"]}
FAILURES = []

STUB = """#!%(python)s
import json, os, sys
d = os.environ["STUB_DIR"]
with open(d + "/calls", "a") as f:
    f.write(json.dumps(sys.argv[1:]) + "\\n")
try:
    sys.stdout.write(open(d + "/stdout").read())
except OSError:
    pass
sys.exit(int(open(d + "/code").read()))
"""


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


def main():
    with tempfile.TemporaryDirectory() as home:
        home = Path(home)
        claude = home / ".claude"
        claude.mkdir()
        for f in (ROOT / "bin").glob("*.py"):
            (claude / f.name).write_bytes(f.read_bytes())
        stub_dir = home / "stub"
        stub_dir.mkdir()
        stub = home / "engram-graph-query"
        stub.write_text(STUB % {"python": sys.executable})
        stub.chmod(stub.stat().st_mode | stat.S_IXUSR)
        os.environ.update(HOME=str(home), ENGRAM_BIN=str(claude), ENGRAM_GRAPH_QUERY=str(stub),
                          STUB_DIR=str(stub_dir), CLAUDE_MEMORY_SLUG="-root")
        for name in ("ENGRAM_TENANT", "ENGRAM_CONFIG", "ENGRAM_GRAPH_DB"):
            os.environ.pop(name, None)
        sys.path.insert(0, str(claude))
        spec = importlib.util.spec_from_file_location("engram_tui_graph_under_test",
                                                      ROOT / "bin" / "engram-tui.py")
        tui = importlib.util.module_from_spec(spec)
        sys.modules[spec.name] = tui
        spec.loader.exec_module(tui)

        def answer(doc, code=0, verb=None):
            if verb and doc.get("verb") is not None:      # the fixture names one verb; the binary echoes the asked one
                doc = dict(doc, verb=verb)
            (stub_dir / "stdout").write_text(json.dumps(doc))
            (stub_dir / "code").write_text(str(code))
            (stub_dir / "calls").unlink(missing_ok=True)

        def argv():
            return [json.loads(line) for line in (stub_dir / "calls").read_text().splitlines()]

        # --- no sqlite in the TUI any more
        source = (ROOT / "bin" / "engram-tui.py").read_text()
        check("tui: no sqlite3 anywhere", re.search(r"\bsqlite3\b", source) is None, True)
        check("tui: no _graph_rows reader", hasattr(tui, "_graph_rows"), False)
        con = sqlite3.connect(claude / "index.db")   # a decoy graph file: must never be read
        con.close()
        os.environ["ENGRAM_GRAPH_DB"] = str(claude / "index.db")

        # --- stats: sqlite is scoped to the store, graphiti says tenant-wide
        answer(CASES["sqlite stats"])
        check("stats sqlite", tui.graph_stats(), "2 memories, 3 entities, 2 facts (sqlite graph)")
        calls = argv()
        check("stats: one spawn", len(calls), 1)
        a = calls[0]
        check("stats argv: config", a[a.index("--config") + 1], str(tui.memory_ai.CONFIG_PATH))
        check("stats argv: short budget", a[a.index("--timeout-ms") + 1], "3000")
        check("stats argv: verb and one slug, no tenant",
              [x for x in a[a.index("stats"):]], ["stats", "--slug=-root"])

        answer(CASES["graphiti stats"])
        check("stats graphiti", tui.graph_stats(),
              "3 memories, 7 entities, 5 facts (graphiti graph, tenant-wide)")

        os.environ["ENGRAM_TENANT"] = "homelab"
        answer(CASES["sqlite stats"])
        tui.graph_stats()
        check("stats argv: ENGRAM_TENANT is the cross-check", argv()[0][-2:], ["--slug=-root", "--tenant=homelab"])
        os.environ.pop("ENGRAM_TENANT")

        # the store is the resolved one
        os.environ["CLAUDE_MEMORY_SLUG"] = "-srv-a"
        answer(CASES["sqlite stats"])
        check("stats follows the resolved slug", tui.graph_stats(),
              "1 memories, 2 entities, 1 facts (sqlite graph)")
        check("stats asks for that slug", argv()[0][-1], "--slug=-srv-a")
        os.environ["CLAUDE_MEMORY_SLUG"] = "-root"

        # --- the Graph tab
        answer(CASES["sqlite stats"])
        rows = tui.rows_graph()
        check("graph tab, no query", [r["label"] for r in rows][0],
              "2 memories, 3 entities, 2 facts (sqlite graph)")
        check("graph tab, no query: hint", "entity name" in rows[1]["label"], True)

        answer(CASES["sqlite neighbors"])
        rows = tui.rows_graph("Traefik")
        check("neighbors rows", [(r["label"], r["detail"]) for r in rows],
              [("hosts -> a.md", "Traefik hosts a.md"), ("hosts -> b.md", "Traefik hosts b.md")])
        a = argv()[0]
        check("neighbors argv", a[a.index("neighbors"):],
              ["neighbors", "--slug=-root", "--entity=Traefik", "--limit=50"])
        check("neighbors budget", a[a.index("--timeout-ms") + 1], "3000")

        answer(CASES["graphiti neighbors"])
        check("neighbors graphiti", [r["label"] for r in tui.rows_graph("traefik")], ["hosts -> gateway"])

        empty = json.loads(json.dumps(CASES["sqlite neighbors"]))
        for row in empty["rows"]:
            row["edges"] = []
        answer(empty)
        check("neighbors: nothing found", [r["label"] for r in tui.rows_graph("Nope")],
              ["(no entity named Nope)"])

        # --- a graph that cannot answer is one row that says why
        def label_stats():
            return tui.graph_stats()

        def label_rows():
            return [r["label"] for r in tui.rows_graph("Traefik")]

        answer(CASES["backend rows"], 4, "stats")
        check("stats: backend row", label_stats(),
              "unavailable (no Neo4j password (set NEO4J_PASSWORD or <graph dir>/.env))")
        answer(CASES["backend rows"], 4, "neighbors")
        check("neighbors: backend row", label_rows(),
              ["graph unavailable: no Neo4j password (set NEO4J_PASSWORD or <graph dir>/.env)"])

        os.environ["CLAUDE_MEMORY_SLUG"] = "-srv-b"
        answer(CASES["foreign slug"], 4)
        check("stats: foreign slug", "does not own memory store" in label_stats(), True)
        os.environ["CLAUDE_MEMORY_SLUG"] = "-nobody"
        answer(CASES["sqlite stats"])
        check("stats: no row for the slug", "no row for '-nobody'" in label_stats(), True)
        os.environ["CLAUDE_MEMORY_SLUG"] = "-root"

        answer(CASES["add-on not built"], 3, "stats")
        check("stats: refused shows the operator hint", "engram-graph-to-sqlite" in label_stats(), True)
        answer(CASES["add-on not built"], 3, "neighbors")
        check("neighbors: refused", label_rows()[0].startswith("graph unavailable: graph add-on 'neo4j'"), True)

        answer(CASES["unknown tenant"], 2)
        check("stats: usage", "unknown tenant 'nobody'" in label_stats(), True)

        answer(CASES["usage error"], 2)
        lbl = label_stats()
        check("stats: a binary older than the helper", ("predates this engram" in lbl, "\n" in lbl, len(lbl) <= 175),
              (True, False, True))

        answer({"contract": 99, "tool": "engram-graph-query", "verb": "stats", "ok": True, "rows": []})
        check("stats: contract mismatch", "contract" in label_stats(), True)

        malformed = json.loads(json.dumps(CASES["sqlite stats"]))
        malformed["rows"][0]["stats"] = {"episodes": "2", "entities": 3, "facts": 2}
        answer(malformed)
        check("stats: malformed counts", "malformed counts" in label_stats(), True)

        (stub_dir / "code").write_text("0")
        (stub_dir / "stdout").write_text("not json")
        check("stats: garbage output", label_stats().startswith("unavailable ("), True)

        os.environ["ENGRAM_GRAPH_QUERY"] = str(home / "missing-binary")
        check("stats: no binary", "is not installed" in label_stats() and "install.sh" in label_stats(), True)
        check("neighbors: no binary", label_rows()[0].startswith("graph unavailable: engram-graph-query is not installed"),
              True)
        os.environ["ENGRAM_GRAPH_QUERY"] = str(stub)

        check("oneline: short messages are untouched", tui._oneline("a  b\nc"), "a b c")
        long = tui._oneline("x" * 500 + " re-run install.sh")
        check("oneline: long messages keep their tail", (len(long) <= 160, long.endswith("re-run install.sh")),
              (True, True))

        # the helper module itself missing: the other views still work, the graph says why
        saved = tui._gq
        tui._gq, tui._GQ_IMPORT_ERROR = None, "No module named 'engram_graph_query'"
        check("stats: helper missing", "engram_graph_query.py is not installed" in label_stats(), True)
        check("neighbors: helper missing", label_rows()[0].startswith("graph unavailable: engram_graph_query.py"), True)
        tui._gq = saved

    if FAILURES:
        print("FAIL test_tui_graph")
        for line in FAILURES:
            print("  -", line)
        return 1
    print("PASS test_tui_graph")
    return 0


if __name__ == "__main__":
    sys.exit(main())
