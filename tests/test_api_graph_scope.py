#!/usr/bin/env python3
"""Regression (F1): bin/engram_api.py graph routes are scoped by (tenant, slug).

`/api/graph/stats` and `/api/graph/neighbors` used to read the whole SQLite file: every
store of every tenant, with no filter. They now ask `engram-graph-query` (through
bin/engram_graph_query.py) for ONE store, the owner of the store this API serves:

  * `GET /api/graph/stats` (default `scope=store`) answers {episodes, entities, facts,
    addon, scope: {tenant, slug, granularity}}; `ENGRAM_TENANT` is passed as a
    cross-check, never invented;
  * `scope=all` passes every store on disk (never a tenant), returns `totals`, the ok
    rows as `stores` and the unowned or invalid ones as `skipped`; any backend, timeout
    or contract row is a 503, never a partial sum; no store on disk answers zeros
    without a spawn;
  * `/api/graph/neighbors` uses the active store's scope and keeps `{entity, edges}`;
  * `/api/health` reports `graph` as the selected add-on.

The graph is a stub binary (ENGRAM_GRAPH_QUERY) that records its argv and prints a
golden document from tests/fixtures/graph_query_docs.json (or one built from it), so
nothing here needs Neo4j, the Rust binary or a live install. Skips (exit 0) without
fastapi, an optional dependency.
"""
import copy
import importlib.util
import json
import os
import shutil
import stat
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

try:
    import fastapi  # noqa: F401
    from fastapi.testclient import TestClient
except ImportError:
    print("skip — fastapi not installed")
    sys.exit(0)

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


def rows_of(doc, *slugs):
    """A copy of a fixture document with only the rows for `slugs`."""
    doc = copy.deepcopy(doc)
    doc["rows"] = [row for row in doc["rows"] if row["slug"] in slugs]
    return doc


class Harness:
    def __init__(self, base: Path):
        self.home = base / "home"
        self.claude = self.home / ".claude"
        self.claude.mkdir(parents=True)
        for f in (ROOT / "bin").glob("*.py"):
            shutil.copy(f, self.claude / f.name)
        self.config = self.claude / "engram.yaml"
        self.write_config("graph: {backend: graphiti_compat}\n")
        self.stub_dir = base / "stub"
        self.stub_dir.mkdir()
        self.stub = self.stub_dir / "engram-graph-query"
        self.stub.write_text(STUB % {"python": sys.executable})
        self.stub.chmod(self.stub.stat().st_mode | stat.S_IXUSR)
        os.environ.update(HOME=str(self.home), ENGRAM_BIN=str(self.claude),
                          ENGRAM_CONFIG=str(self.config), STUB_DIR=str(self.stub_dir),
                          ENGRAM_GRAPH_QUERY=str(self.stub))
        for var in ("ENGRAM_TENANT", "CLAUDE_MEMORY_SLUG", "ENGRAM_GRAPH_BACKEND",
                    "ENGRAM_API_TOKEN_FILE", "ENGRAM_GRAPH_DB"):
            os.environ.pop(var, None)
        sys.path.insert(0, str(self.claude))
        spec = importlib.util.spec_from_file_location("engram_api_under_test", self.claude / "engram_api.py")
        self.api = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.api)
        self.client = TestClient(self.api.app)
        self.auth = {"Authorization": "Bearer " + self.api.TOKEN}

    def write_config(self, extra: str):
        self.config.write_text(
            "backend: llama_cpp\n"
            "llama_cpp: {url: 'http://127.0.0.1:9/v1/', model: q, timeout_seconds: 1}\n"
            "embed: {provider: llama_cpp, url: 'http://127.0.0.1:9/v1', model: m, dim: 8}\n" + extra)

    def stores(self, *slugs):
        projects = self.claude / "projects"
        shutil.rmtree(projects, ignore_errors=True)
        for slug in slugs:
            (projects / slug / "memory").mkdir(parents=True)

    def answer(self, doc=None, code=0, raw=None):
        for name in ("calls", "stdout", "code"):
            (self.stub_dir / name).unlink(missing_ok=True)
        if raw is not None:
            (self.stub_dir / "stdout").write_text(raw)
        elif doc is not None:
            (self.stub_dir / "stdout").write_text(json.dumps(doc))
        (self.stub_dir / "code").write_text(str(code))

    def calls(self):
        path = self.stub_dir / "calls"
        if not path.exists():
            return []
        return [json.loads(line) for line in path.read_text().splitlines() if line]

    def get(self, url):
        return self.client.get(url, headers=self.auth)


def failed_row(doc, slug, kind, message="boom"):
    """`doc` with the row for `slug` replaced by a failed one of `kind` (exit 4 shape)."""
    doc = copy.deepcopy(doc)
    for row in doc["rows"]:
        if row["slug"] == slug:
            row.pop("stats", None)
            row.pop("edges", None)
            row.update(ok=False, error={"kind": kind, "message": message})
    doc["ok"] = False
    doc["error"] = {"kind": kind, "message": message}
    return doc


def main():
    with tempfile.TemporaryDirectory() as d:
        h = Harness(Path(d))
        sqlite_stats = CASES["sqlite stats"]
        graphiti_stats = CASES["graphiti stats"]

        # --- scope=store is the default, for the owner of the active store --------------
        h.stores("-root", "-srv-a", "-srv-b")
        os.environ["CLAUDE_MEMORY_SLUG"] = "-root"
        h.answer(rows_of(sqlite_stats, "-root"))
        r = h.get("/api/graph/stats")
        check("store: status", r.status_code, 200)
        check("store: body", r.json(), {
            "episodes": 2, "entities": 3, "facts": 2, "addon": "sqlite",
            "scope": {"tenant": "homelab", "slug": "-root", "granularity": "slug"}})
        calls = h.calls()
        check("store: one spawn", len(calls), 1)
        argv = calls[0]
        check("store: verb and one slug", [a for a in argv if a.startswith("--slug") or a == "stats"],
              ["stats", "--slug=-root"])
        check("store: no --tenant unless ENGRAM_TENANT is set",
              [a for a in argv if a.startswith("--tenant")], [])
        check("store: config passed like memory_ai resolves it", argv[argv.index("--config") + 1],
              str(h.config))
        explicit = h.get("/api/graph/stats?scope=store")
        check("store: explicit scope equals the default", explicit.json(), r.json())

        # ENGRAM_TENANT is a cross-check for one-store reads
        os.environ["ENGRAM_TENANT"] = "homelab"
        h.answer(rows_of(sqlite_stats, "-root"))
        h.get("/api/graph/stats")
        check("store: --tenant from ENGRAM_TENANT",
              [a for a in h.calls()[0] if a.startswith("--tenant")], ["--tenant=homelab"])
        os.environ.pop("ENGRAM_TENANT")

        # a tenant-wide add-on says so
        h.answer(rows_of(graphiti_stats, "-srv-b"))
        os.environ["CLAUDE_MEMORY_SLUG"] = "-srv-b"
        r = h.get("/api/graph/stats")
        check("graphiti store: body", r.json(), {
            "episodes": 1, "entities": 2, "facts": 1, "addon": "graphiti",
            "scope": {"tenant": "bbhost", "slug": "-srv-b", "granularity": "tenant"}})
        os.environ["CLAUDE_MEMORY_SLUG"] = "-root"

        # store scope: an unowned or foreign store is the caller's mistake (400), a backend
        # failure is the graph's (503)
        for kind, status in (("unowned_store", 400), ("foreign_slug", 400), ("invalid_slug", 400),
                             ("backend", 503), ("timeout", 503), ("contract", 503)):
            h.answer(failed_row(rows_of(sqlite_stats, "-root"), "-root", kind, "why-" + kind), code=4)
            r = h.get("/api/graph/stats")
            check("store row %s: status" % kind, r.status_code, status)
            check("store row %s: says why" % kind, "why-" + kind in r.text, True)
            if status == 503:
                check("store row %s: 503 text" % kind, r.json()["detail"].startswith("graph unavailable: "), True)

        # malformed counts are a broken contract, not a zero
        broken = rows_of(sqlite_stats, "-root")
        broken["rows"][0]["stats"] = {"episodes": "2"}
        h.answer(broken)
        check("store: malformed counts", h.get("/api/graph/stats").status_code, 503)

        # --- scope=all: every store on disk, never a tenant, totals counted once ---------
        os.environ["ENGRAM_TENANT"] = "homelab"       # must NOT narrow a cross-tenant call
        h.answer(sqlite_stats)
        r = h.get("/api/graph/stats?scope=all")
        check("all: status", r.status_code, 200)
        body = r.json()
        check("all: totals", body["totals"], sqlite_stats["totals"])
        check("all: addon / scope", (body["addon"], body["scope"]), ("sqlite", "all"))
        check("all: stores", [s["slug"] for s in body["stores"]], ["-root", "-srv-a", "-srv-b"])
        check("all: skipped", body["skipped"], [])
        check("all: no flat count keys", [k for k in ("episodes", "entities", "facts") if k in body], [])
        argv = h.calls()[0]
        check("all: every on-disk store, sorted", [a for a in argv if a.startswith("--slug")],
              ["--slug=-root", "--slug=-srv-a", "--slug=-srv-b"])
        check("all: never --tenant, even with ENGRAM_TENANT set",
              [a for a in argv if a.startswith("--tenant")], [])
        os.environ.pop("ENGRAM_TENANT")

        # a tenant-granular add-on: totals come from the binary (once per tenant)
        h.answer(graphiti_stats)
        body = h.get("/api/graph/stats?scope=all").json()
        check("all graphiti: totals are the binary's (once per tenant)", body["totals"],
              graphiti_stats["totals"])
        check("all graphiti: granularity", body["granularity"], "tenant")

        # unowned and invalid stores are skipped, not failed
        h.stores("-root", "-nobody")
        doc = CASES["rows that failed"]
        h.answer(doc, code=4)
        r = h.get("/api/graph/stats?scope=all")
        check("all skipped: status", r.status_code, 200)
        body = r.json()
        check("all skipped: totals are the ok rows'", body["totals"], doc["totals"])
        check("all skipped: stores", [s["slug"] for s in body["stores"]], ["-root"])
        check("all skipped: skipped list", [(s["slug"], s["kind"]) for s in body["skipped"]],
              [("-nobody", "unowned_store"), ("a/b", "invalid_slug")])

        # every store unowned: zeros plus the list
        only_unowned = copy.deepcopy(doc)
        only_unowned["rows"] = [row for row in only_unowned["rows"] if row["slug"] == "-nobody"]
        only_unowned["totals"] = {"episodes": 0, "entities": 0, "facts": 0}
        h.stores("-nobody")
        h.answer(only_unowned, code=4)
        body = h.get("/api/graph/stats?scope=all").json()
        check("all unowned: zeros", body["totals"], {"episodes": 0, "entities": 0, "facts": 0})
        check("all unowned: listed", [s["slug"] for s in body["skipped"]], ["-nobody"])
        only_unowned.pop("totals")
        h.answer(only_unowned, code=4)
        body = h.get("/api/graph/stats?scope=all").json()
        check("all unowned, no totals key: zeros", body["totals"], {"episodes": 0, "entities": 0, "facts": 0})

        # any other failed row is a 503, and a partial sum is never returned
        h.stores("-root", "-srv-a", "-srv-b")
        for kind in ("backend", "timeout", "contract", "foreign_slug"):
            h.answer(failed_row(sqlite_stats, "-srv-a", kind, "why-" + kind), code=4)
            r = h.get("/api/graph/stats?scope=all")
            check("all %s row: status" % kind, r.status_code, 503)
            check("all %s row: names the cause" % kind,
                  r.json()["detail"].startswith("graph unavailable: ") and "why-" + kind in r.json()["detail"],
                  True)
            check("all %s row: no totals leak" % kind, "totals" in r.json(), False)
        mixed = failed_row(CASES["rows that failed"], "-root", "backend", "neo4j down")
        h.stores("-root", "-nobody")
        h.answer(mixed, code=4)
        check("all: a backend row beats unowned rows", h.get("/api/graph/stats?scope=all").status_code, 503)

        # no store on disk: a truthful zero, and no process spawned
        shutil.rmtree(h.claude / "projects")
        h.answer(sqlite_stats)
        r = h.get("/api/graph/stats?scope=all")
        check("all empty: status", r.status_code, 200)
        check("all empty: body", r.json(), {
            "totals": {"episodes": 0, "entities": 0, "facts": 0}, "addon": "graphiti",
            "scope": "all", "stores": [], "skipped": []})
        check("all empty: no spawn", h.calls(), [])

        # a symlinked alias of a store is the same memories: listed once
        h.stores("-root")
        (h.claude / "projects" / "-alias").mkdir()
        os.symlink(h.claude / "projects" / "-root" / "memory", h.claude / "projects" / "-alias" / "memory")
        h.answer(rows_of(sqlite_stats, "-root"))
        h.get("/api/graph/stats?scope=all")
        check("all: symlinked store listed once",
              [a for a in h.calls()[0] if a.startswith("--slug")], ["--slug=-root"])

        check("bad scope", h.get("/api/graph/stats?scope=everything").status_code, 400)

        # --- error mapping ---------------------------------------------------------------
        h.stores("-root")
        refused = {"contract": 1, "tool": "engram-graph-query", "verb": "stats", "ok": False,
                   "error": {"kind": "addon_unavailable", "message": "graph add-on 'neo4j' is not built; do X"}}
        h.answer(refused, code=3)
        r = h.get("/api/graph/stats")
        check("refused: 501", (r.status_code, "do X" in r.text), (501, True))
        usage = {"contract": 1, "tool": "engram-graph-query", "verb": "stats", "ok": False,
                 "error": {"kind": "config", "message": "engram.yaml does not load"}}
        h.answer(usage, code=2)
        r = h.get("/api/graph/stats")
        check("usage: 400", (r.status_code, "does not load" in r.text), (400, True))
        h.answer(None, code=1, raw="not json")
        r = h.get("/api/graph/stats")
        check("crash: 503", (r.status_code, r.json()["detail"].startswith("graph unavailable: ")), (503, True))
        h.answer({"contract": 99, "tool": "engram-graph-query", "verb": "stats", "ok": True, "rows": []})
        check("contract mismatch: 503", h.get("/api/graph/stats").status_code, 503)
        os.environ["ENGRAM_GRAPH_QUERY"] = str(h.stub_dir / "missing")
        r = h.get("/api/graph/stats")
        check("no binary: 503 and says run install.sh", (r.status_code, "install.sh" in r.text), (503, True))
        os.environ["ENGRAM_GRAPH_QUERY"] = str(h.stub)
        saved = h.api._gq
        h.api._gq = None                       # the helper module is absent
        h.api._GQ_IMPORT_ERROR = "No module named 'engram_graph_query'"
        for url in ("/api/graph/stats", "/api/graph/stats?scope=all", "/api/graph/neighbors?entity=x"):
            r = h.get(url)
            check("no helper module %s: 503" % url, (r.status_code, "not installed" in r.text), (503, True))
        h.api._gq = saved

        # --- neighbors: the active store's scope, shape unchanged ------------------------
        neighbors = CASES["sqlite neighbors"]
        h.answer(rows_of(neighbors, "-root"))
        r = h.get("/api/graph/neighbors?entity=traefik")
        check("neighbors: status", r.status_code, 200)
        check("neighbors: body", r.json(), {"entity": "traefik", "edges": [
            {"rel": "hosts", "other": "a.md", "fact": "Traefik hosts a.md"},
            {"rel": "hosts", "other": "b.md", "fact": "Traefik hosts b.md"}]})
        argv = h.calls()[0]
        check("neighbors: scope and limit", [a for a in argv if a.startswith("--slug") or a.startswith("--entity")
                                              or a.startswith("--limit")],
              ["--slug=-root", "--entity=traefik", "--limit=50"])
        check("neighbors: verb", "neighbors" in argv, True)
        os.environ["ENGRAM_TENANT"] = "homelab"
        h.get("/api/graph/neighbors?entity=Traefik")
        check("neighbors: --tenant from ENGRAM_TENANT, entity as sent",
              [a for a in h.calls()[-1] if a.startswith("--tenant") or a.startswith("--entity")],
              ["--tenant=homelab", "--entity=Traefik"])
        os.environ.pop("ENGRAM_TENANT")
        h.answer(failed_row(rows_of(neighbors, "-root"), "-root", "unowned_store", "no owner"), code=4)
        check("neighbors: unowned store is 400", h.get("/api/graph/neighbors?entity=x").status_code, 400)
        h.answer(failed_row(rows_of(neighbors, "-root"), "-root", "backend", "neo4j down"), code=4)
        r = h.get("/api/graph/neighbors?entity=x")
        check("neighbors: backend failure is 503", (r.status_code, "neo4j down" in r.text), (503, True))
        h.answer(rows_of(neighbors, "-root"))
        check("neighbors: blank entity is 400", h.get("/api/graph/neighbors?entity=%20").status_code, 400)

        # --- health.graph is the selected add-on ----------------------------------------
        h.answer(None)
        r = h.get("/api/health")
        check("health: 200", r.status_code, 200)
        check("health: graph (graph.backend graphiti_compat)", r.json()["graph"], "graphiti")
        check("health: no neo4j key added", "neo4j" in r.json(), False)
        h.write_config("addons: {graph: neo4j}\n")
        check("health: graph (addons.graph)", h.get("/api/health").json()["graph"], "neo4j")
        h.write_config("")
        check("health: graph (default)", h.get("/api/health").json()["graph"], "sqlite")
        os.environ["ENGRAM_GRAPH_BACKEND"] = "graphiti_compat"
        check("health: graph (env override, alias resolved)", h.get("/api/health").json()["graph"], "graphiti")
        os.environ["ENGRAM_GRAPH_BACKEND"] = "mystery"
        check("health: graph (unknown raw value kept)", h.get("/api/health").json()["graph"], "mystery")
        os.environ.pop("ENGRAM_GRAPH_BACKEND")

        # --- the API no longer reads the SQLite file itself ------------------------------
        check("no _graph_sql left", hasattr(h.api, "_graph_sql"), False)
        check("graph.db never created", (h.claude / "index" / "graph.db").exists(), False)

    if FAILURES:
        print("FAIL: test_api_graph_scope")
        for failure in FAILURES:
            print("  " + failure)
        sys.exit(1)
    print("ok: test_api_graph_scope")


if __name__ == "__main__":
    main()
