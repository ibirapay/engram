#!/usr/bin/env python3
"""graph/memory_graph_recall.py: the reply the Rust Graphiti leg parses.

The Rust leg refuses a reply that lacks `contract` (a script older than the binary
must fail closed, not be guessed at), and refuses one whose `group` echo is wrong
(this script ignores unknown flags, so the echo is the only proof `--group` was
understood). This pins both, plus the hand-rolled argv parser, with a STUB
`mg_config` (no graphiti_core, no Neo4j, no network): a fake Graphiti answers the
search and the two Cypher statements.

  * the contract value is engram_addons.GRAPH_CONTRACT_VERSION and equals the
    shared fixture's `graph_contract_version` (the Rust constant's twin);
  * `contract` is on the populated reply AND the empty one;
  * `--json-full` prints the whole reply, `--json` still prints the bare array
    (the older callers), and the markdown view is unchanged;
  * `--group` is scoped into the search and both statements, and never leaks
    into the query text;
  * `recall.graphiti_file_rank`: `count` (default) orders files by fact count, `best`
    by their best edge rank (ties by count), read from engram.yaml, unknown = count.
"""
import asyncio
import contextlib
import importlib.util
import io
import json
import os
import sys
import tempfile
import types
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FIXTURE = json.loads((ROOT / "tests" / "fixtures" / "addon_aliases.json").read_text())

FAILURES = []


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


class Edge:
    def __init__(self, fact, episodes):
        self.fact = fact
        self.episodes = episodes


class FakeDriver:
    def __init__(self, graph):
        self.graph = graph

    async def execute_query(self, query, **params):
        self.graph.statements.append((query, params))
        if "LINKS_TO" in query:
            return [{"name": n} for n in self.graph.neighbour_names], None, None
        return list(self.graph.episode_rows), None, None


class FakeGraphiti:
    """Records every call, so the tests can assert on scoping."""

    def __init__(self, edges=(), episode_rows=(), neighbour_names=()):
        self.edges = list(edges)
        self.episode_rows = list(episode_rows)
        self.neighbour_names = list(neighbour_names)
        self.searches = []
        self.statements = []
        self.closed = False
        self.driver = FakeDriver(self)

    async def search(self, query, num_results=10, group_ids=None):
        self.searches.append({"query": query, "num_results": num_results,
                              "group_ids": group_ids})
        return self.edges

    async def close(self):
        self.closed = True


def load(fake_holder):
    """Import memory_graph_recall from THIS checkout with a stub mg_config."""
    stub = types.ModuleType("mg_config")
    stub.build_graphiti = lambda: fake_holder["g"]
    sys.modules["mg_config"] = stub
    sys.modules.pop("memory_graph_recall", None)
    sys.path.insert(0, str(ROOT / "bin"))
    spec = importlib.util.spec_from_file_location(
        "memory_graph_recall", ROOT / "graph" / "memory_graph_recall.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def run(coro):
    return asyncio.run(coro)


def main():
    with tempfile.TemporaryDirectory() as home:
        os.environ["HOME"] = home
        for var in ("ENGRAM_TENANT", "CLAUDE_MEMORY_SLUG", "ENGRAM_CONFIG"):
            os.environ.pop(var, None)
        holder = {"g": None}
        mod = load(holder)
        import engram_addons

        # 0. the version is one number in three places
        want = FIXTURE["graph_contract_version"]
        check("fixture pins the python constant", engram_addons.GRAPH_CONTRACT_VERSION, want)
        check("the script reads the shared constant", mod.engram_addons.GRAPH_CONTRACT_VERSION, want)
        check("the contract is an int", type(want), int)

        # 1. populated reply: the --json-full shape
        holder["g"] = FakeGraphiti(
            edges=[Edge("api-1 talks to postgres", ["ep1", "ep2"]),
                   Edge("api-1 owns the cache", ["ep1"]),
                   Edge("orphan fact", ["ep-unknown"])],
            episode_rows=[
                {"uuid": "ep1", "file": "a.md", "name": "A", "desc": " about a ", "type": "project"},
                {"uuid": "ep2", "file": "a.md", "name": "A", "desc": "about a", "type": "project"},
            ],
            neighbour_names=["B", "A", None, "B"])
        data = run(mod.recall_records("db", 8, "homelab"))
        check("keys", sorted(data), ["contract", "group", "neighbours", "records"])
        check("contract on a populated reply", data["contract"], want)
        check("group echo", data["group"], "homelab")
        check("neighbours are sorted, unique and non-empty", data["neighbours"], ["A", "B"])
        files = [r["file"] for r in data["records"]]
        check("duplicate files collapse and the unmatched episode keeps its uuid as file",
              files, ["a.md", "ep-unknown"])
        check("the best-ranked record keeps its own facts, in order",
              data["records"][0]["facts"], ["api-1 talks to postgres", "api-1 owns the cache"])
        check("a record carries the five fields",
              sorted(data["records"][0]), ["desc", "facts", "file", "name", "type"])
        check("desc is stripped", data["records"][0]["desc"], "about a")
        g = holder["g"]
        check("the search is scoped to the group", g.searches[0]["group_ids"], ["homelab"])
        check("the search over-fetches 3x k", g.searches[0]["num_results"], 24)
        check("both statements are scoped by group", [p["g"] for _, p in g.statements],
              ["homelab", "homelab"])
        check("the episode statement filters by group", "e.group_id = $g" in g.statements[0][0], True)
        check("the neighbour statement scopes BOTH ends",
              "e.group_id = $g AND n.group_id = $g" in g.statements[1][0], True)
        check("the graph is closed", g.closed, True)

        # 2. the empty reply carries the contract too
        holder["g"] = FakeGraphiti()
        data = run(mod.recall_records("nothing", 8, "homelab"))
        check("empty reply", data, {"records": [], "neighbours": [], "group": "homelab",
                                    "contract": want})
        check("empty reply still closes the graph", holder["g"].closed, True)

        # 3. no group: the legacy group, like a pre-tenancy install
        holder["g"] = FakeGraphiti()
        data = run(mod.recall_records("nothing"))
        check("legacy group default", data["group"], mod.engram_tenant.LEGACY_GRAPH_GROUP)
        check("legacy default searches the legacy group",
              holder["g"].searches[0]["group_ids"], [mod.engram_tenant.LEGACY_GRAPH_GROUP])

        # 4. _parse: values of value flags never reach the query; unknown flags are ignored
        check("plain query", mod._parse(["hello", "world"]), ("hello world", {}))
        check("--group's value is not part of the query",
              mod._parse(["hello", "--group", "work", "world"]),
              ("hello world", {"--group": "work"}))
        check("--k's value is not part of the query",
              mod._parse(["--k", "3", "hello"]), ("hello", {"--k": "3"}))
        check("an unknown flag is ignored, not fatal",
              mod._parse(["hello", "--from-the-future", "--json-full"]),
              ("hello", {"--from-the-future": True, "--json-full": True}))
        check("a trailing value flag has no value",
              mod._parse(["hello", "--group"]), ("hello", {"--group": None}))

        # 5. the CLI: --json-full is the whole reply, --json the bare array
        def cli(argv):
            holder["g"] = FakeGraphiti(
                edges=[Edge("f", ["ep1"])],
                episode_rows=[{"uuid": "ep1", "file": "a.md", "name": "A", "desc": "d", "type": "t"}],
                neighbour_names=["N"])
            old = sys.argv
            sys.argv = ["memory_graph_recall.py"] + argv
            buf = io.StringIO()
            try:
                with contextlib.redirect_stdout(buf):
                    run(mod._main())
            finally:
                sys.argv = old
            return buf.getvalue()

        full = json.loads(cli(["q", "--group", "homelab", "--json-full"]))
        check("--json-full is the whole reply", full["contract"], want)
        check("--json-full echoes the group", full["group"], "homelab")
        check("--json-full carries the neighbours", full["neighbours"], ["N"])
        check("--json-full searched the right group",
              holder["g"].searches[0]["group_ids"], ["homelab"])
        check("--group did not leak into the query text", holder["g"].searches[0]["query"], "q")
        bare = json.loads(cli(["q", "--json"]))
        check("--json stays a bare array", isinstance(bare, list), True)
        check("--json records", [r["file"] for r in bare], ["a.md"])
        markdown = cli(["q"])
        check("the markdown view is unchanged", markdown.startswith("## Recalled memories (top 1 for: q)"), True)
        check("the markdown view has no contract field", "contract" in markdown, False)
        check("no arguments prints usage", "usage:" in cli([]), True)

        # 6. recall.graphiti_file_rank. Edges arrive best first: the single best edge
        # names only z.md, the next three each name a.md (so a.md has the most facts),
        # and m.md is named by edges 2 and 3.
        edges = [Edge("best fact about z", ["epz"]),
                 Edge("a1", ["epa", "epm"]),
                 Edge("a2", ["epa", "epm"]),
                 Edge("a3", ["epa"])]
        rows = [{"uuid": u, "file": f, "name": f, "desc": "", "type": ""}
                for u, f in (("epz", "z.md"), ("epa", "a.md"), ("epm", "m.md"))]

        def files_for(mode, k=8):
            holder["g"] = FakeGraphiti(edges=edges, episode_rows=rows)
            return [r["file"] for r in run(mod.recall_records("q", k, None, file_rank=mode))["records"]]

        check("count: the file with the most facts leads, ties keep first-seen order",
              files_for("count"), ["a.md", "m.md", "z.md"])
        check("best: the file of the best edge leads", files_for("best"),
              ["z.md", "a.md", "m.md"])
        check("best: k still cuts the ordered list", files_for("best", 2), ["z.md", "a.md"])
        check("an unknown mode is count", files_for("worst"), files_for("count"))
        # a tie on best rank (one edge names both) falls back to the fact count
        tie_edges = [Edge("t1", ["epm", "epa"]), Edge("t2", ["epa"])]
        check("best: equal best ranks order by fact count",
              [u for u in mod.rank_episodes(
                  tie_edges, {"epm": ["t1"], "epa": ["t1", "t2"]}, "best")], ["epa", "epm"])
        check("count and best differ only in the order", sorted(files_for("best")),
              sorted(files_for("count")))
        # facts per record are the same under both modes
        holder["g"] = FakeGraphiti(edges=edges, episode_rows=rows)
        by_best = {r["file"]: r["facts"]
                   for r in run(mod.recall_records("q", 8, None, file_rank="best"))["records"]}
        check("best: facts keep their order", by_best["a.md"], ["a1", "a2", "a3"])

        # the mode comes from engram.yaml; anything but `best` is count
        import memory_ai
        cfg_path = Path(home) / "engram.yaml"
        old_path = memory_ai.CONFIG_PATH
        memory_ai.CONFIG_PATH = cfg_path
        try:
            for text, want in (("recall:\n  graphiti_file_rank: best\n", "best"),
                               ("recall:\n  graphiti_file_rank: ' best '\n", "best"),
                               ("recall:\n  graphiti_file_rank: count\n", "count"),
                               ("recall:\n  graphiti_file_rank: Best\n", "count"),
                               ("recall:\n  graphiti_file_rank: 3\n", "count"),
                               ("recall: {}\n", "count"),
                               ("graph: {}\n", "count")):
                cfg_path.write_text(text)
                check("file_rank_mode for %r" % text, mod.file_rank_mode(), want)
            cfg_path.unlink()
            check("no config is count", mod.file_rank_mode(), "count")
            # end to end: no explicit mode, so recall_records reads the config
            cfg_path.write_text("recall:\n  graphiti_file_rank: best\n")
            holder["g"] = FakeGraphiti(edges=edges, episode_rows=rows)
            check("recall_records follows the config",
                  [r["file"] for r in run(mod.recall_records("q", 8))["records"]],
                  ["z.md", "a.md", "m.md"])
        finally:
            memory_ai.CONFIG_PATH = old_path

    if FAILURES:
        print("\n".join(FAILURES))
        sys.exit(1)
    print("ok — memory_graph_recall echoes the contract on both paths, and keeps its scoping")


if __name__ == "__main__":
    main()
