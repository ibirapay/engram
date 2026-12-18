#!/usr/bin/env python3
"""Atlas graph coverage is per store, for every graph add-on (atlas/atlas_api.py).

Atlas used to read the SQLite graph itself and draw coverage for ONE store (the
engram.env pin, else "-root"). It now asks `engram-graph-query` (bin/engram_graph_query.py,
loaded from ENGRAM_BIN) for every store a tenant owns:

  * statuses per store: absent -> unindexed, partial -> incomplete, indexed + edited ->
    stale, indexed -> indexed; a store no tenant owns, or whose row failed, is unknown;
  * a store no tenant owns is never sent and never warns; an `unowned_store` row from the
    binary is the same; an untenanted install sends every store;
  * a failed row (backend, timeout, contract) or an unusable helper or binary is ONE
    warning per distinct reason, never an exception and never zeros;
  * shared-entity edges join memories of one store only, and the hub cap is per store;
  * Pending: one cached `synced-files` call (15 s), graphed / pending / stale /
    stale_unmeasured per store, `graph_scope: false` for an unowned store;
  * an installed engram_tenant WITHOUT pinned_slug changes nothing (Atlas no longer reads
    the pin).

The graph is a stub binary (ENGRAM_GRAPH_QUERY) that answers from a world file, so nothing
here needs Neo4j, the Rust binary or a live install. fastapi is stubbed: the routes are
plain functions in this harness.
"""
import hashlib
import importlib.util
import json
import os
import shutil
import stat
import sys
import tempfile
import types
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FAILURES = []

# The base API Atlas loads from ENGRAM_BIN, reduced to what Atlas touches.
STUB_API = '''
import json, re
from pathlib import Path

class _App:
    def __getattr__(self, name):
        return lambda *a, **k: (lambda fn: fn)
app = _App()
TOKEN = "t"
NAME_RE = re.compile(r"^[A-Za-z0-9._-]+\\.md$")

class memory_ai:
    CONFIG_PATH = Path(__file__).resolve().parent / "engram.yaml"
    @staticmethod
    def load():
        import yaml
        return yaml.safe_load(memory_ai.CONFIG_PATH.read_text()) or {}

def _frontmatter(raw):
    meta = {}
    if raw.startswith("---"):
        for line in raw.split("---")[1].splitlines():
            if ":" in line:
                k, v = line.split(":", 1)
                meta[k.strip()] = v.strip()
    return meta
'''

# A fake engram-graph-query. It answers from $STUB_DIR/world.json:
#   addon, granularity, owners {slug: tenant}, rows {verb: {slug: row-body}},
#   fail {slug: {kind, message}}, code (forces an exit code with an empty stdout)
STUB = """#!%(python)s
import json, os, sys
d = os.environ["STUB_DIR"]
argv = sys.argv[1:]
with open(d + "/calls", "a") as f:
    f.write(json.dumps({"argv": argv, "engram_bin": os.environ.get("ENGRAM_BIN")}) + "\\n")
world = json.load(open(d + "/world.json"))
if world.get("code"):
    sys.stderr.write(world.get("stderr", ""))
    sys.exit(world["code"])
verb = next(a for a in argv if a in ("stats", "neighbors", "synced-files", "evidence"))
slugs = [a.split("=", 1)[1] for a in argv if a.startswith("--slug=")]
rows, ok = [], True
for slug in slugs:
    if slug in world.get("fail", {}):
        rows.append({"slug": slug, "tenant": world["owners"].get(slug), "ok": False,
                     "error": world["fail"][slug]})
        ok = False
    elif slug not in world["owners"]:
        rows.append({"slug": slug, "tenant": None, "group": None, "ok": False,
                     "error": {"kind": "unowned_store", "message": "no tenant owns " + slug}})
        ok = False
    else:
        row = {"slug": slug, "tenant": world["owners"][slug], "group": world["owners"][slug],
               "ok": True}
        row.update(world["rows"].get(verb, {}).get(slug, {"files": []}))
        rows.append(row)
print(json.dumps({"contract": 1, "tool": "engram-graph-query", "verb": verb, "ok": ok,
                  "addon": world.get("addon", "graphiti"),
                  "granularity": world.get("granularity", "slug"), "rows": rows}))
sys.exit(0 if ok else 4)
"""


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


def sha(text):
    return hashlib.sha256(text.encode()).hexdigest()


class Box:
    """One sandboxed install: ~/.claude with bin/*.py, a stub API, stores, a stub binary."""

    def __init__(self, base, config, *, helper=True, tenant_without_pin=False):
        self.home = Path(base) / "home"
        self.claude = self.home / ".claude"
        self.claude.mkdir(parents=True)
        for f in (ROOT / "bin").glob("*.py"):
            shutil.copy(f, self.claude / f.name)
        if not helper:
            (self.claude / "engram_graph_query.py").unlink()
        if tenant_without_pin:
            with open(self.claude / "engram_tenant.py", "a") as handle:
                handle.write("\ndel pinned_slug\n")
        (self.claude / "engram_api.py").write_text(STUB_API)
        (self.claude / "engram.yaml").write_text(config)
        self.stub_dir = Path(base) / "stub"
        self.stub_dir.mkdir()
        self.stub = self.stub_dir / "engram-graph-query"
        self.stub.write_text(STUB % {"python": sys.executable})
        self.stub.chmod(self.stub.stat().st_mode | stat.S_IXUSR)
        os.environ.update(HOME=str(self.home), ENGRAM_BIN=str(self.claude),
                          STUB_DIR=str(self.stub_dir), ENGRAM_GRAPH_QUERY=str(self.stub))
        for var in ("ENGRAM_CONFIG", "ENGRAM_TENANT", "CLAUDE_MEMORY_SLUG"):
            os.environ.pop(var, None)
        self.atlas = self._load()

    def _load(self):
        fake = types.ModuleType("fastapi")
        fake.Body = fake.Query = lambda *a, **k: None
        fake.HTTPException = type("HTTPException", (Exception,), {})
        static = types.ModuleType("fastapi.staticfiles")
        static.StaticFiles = lambda **k: None
        saved = {k: sys.modules.get(k) for k in ("fastapi", "fastapi.staticfiles")}
        sys.modules["fastapi"], sys.modules["fastapi.staticfiles"] = fake, static
        try:
            name = "atlas_api_under_test_%d" % id(self)
            spec = importlib.util.spec_from_file_location(name, ROOT / "atlas" / "atlas_api.py")
            mod = importlib.util.module_from_spec(spec)
            sys.modules[name] = mod
            spec.loader.exec_module(mod)
            return mod
        finally:
            for k, v in saved.items():
                if v is None:
                    sys.modules.pop(k, None)
                else:
                    sys.modules[k] = v

    def store(self, slug, files):
        memory = self.claude / "projects" / slug / "memory"
        memory.mkdir(parents=True, exist_ok=True)
        for name, text in files.items():
            (memory / name).write_text(text)
        return memory

    def world(self, **world):
        for name in ("calls",):
            (self.stub_dir / name).unlink(missing_ok=True)
        (self.stub_dir / "world.json").write_text(json.dumps(world))

    def calls(self):
        path = self.stub_dir / "calls"
        if not path.exists():
            return []
        return [json.loads(line) for line in path.read_text().splitlines() if line]

    def snapshot(self, scope="all"):
        self.atlas._snapshot_cache.clear()
        return self.atlas.atlas_snapshot(scope)

    def pending(self):
        return self.atlas.atlas_pending()


def statuses(snapshot):
    return {node["id"]: node["indexStatus"] for node in snapshot["nodes"]}


def slugs_sent(call):
    return sorted(a.split("=", 1)[1] for a in call["argv"] if a.startswith("--slug="))


TENANTED = """\
local_enabled: true
tenants:
  homelab:
    slugs: ['-root', '-srv-a', '-ghost']
  bbhost:
    slugs: ['-srv-b']
"""


def memory(name):
    return "---\nname: %s\ndescription: d\ntype: reference\n---\nbody of %s\n" % (name, name)


def main():
    with tempfile.TemporaryDirectory() as tmp:
        scenario_coverage(Path(tmp) / "1")
        scenario_edges(Path(tmp) / "2")
        scenario_untenanted(Path(tmp) / "3")
        scenario_failures(Path(tmp) / "4")
        scenario_unavailable(Path(tmp) / "5")
        scenario_pending(Path(tmp) / "6")
        scenario_no_pinned_slug(Path(tmp) / "7")

    if FAILURES:
        print("FAIL test_atlas_graph_coverage")
        for line in FAILURES:
            print("  -", line)
        return 1
    print("PASS test_atlas_graph_coverage")
    return 0


def graphiti_world(box):
    """-root: a.md indexed (sha matches), b.md partial, c.md indexed but edited since the sync,
    d.md not in the graph. -srv-a: e.md indexed. -srv-b: f.md indexed. -free: owned by nobody."""
    root = box.store("-root", {n: memory(n) for n in ("a.md", "b.md", "c.md", "d.md")})
    box.store("-srv-a", {"e.md": memory("e.md")})
    box.store("-srv-b", {"f.md": memory("f.md")})
    box.store("-free", {"g.md": memory("g.md")})
    synced = {"a.md": sha((root / "a.md").read_text()),
              "b.md": sha((root / "b.md").read_text()),
              "c.md": sha("an older version of c"),
              "e.md": sha(memory("e.md")), "f.md": sha(memory("f.md"))}

    def entry(name, state, entities):
        return {"file": name, "state": state, "entities": entities, "synced_at": None,
                "content_sha256": synced[name]}

    return {
        "addon": "graphiti", "granularity": "slug",
        "owners": {"-root": "homelab", "-srv-a": "homelab", "-srv-b": "bbhost"},
        "rows": {
            "evidence": {
                "-root": {"files": [entry("a.md", "indexed", ["Traefik", "Unbound"]),
                                    entry("b.md", "partial", []),
                                    entry("c.md", "indexed", ["Traefik"])]},
                "-srv-a": {"files": [entry("e.md", "indexed", ["Traefik", "Unbound"])]},
                "-srv-b": {"files": [entry("f.md", "indexed", ["Traefik", "Unbound"])]},
            },
            "synced-files": {
                "-root": {"files": [{"file": n, "synced_at": None, "content_sha256": synced[n]}
                                    for n in ("a.md", "b.md", "c.md")]},
                "-srv-a": {"files": [{"file": "e.md", "synced_at": None,
                                      "content_sha256": synced["e.md"]}]},
                "-srv-b": {"files": [{"file": "f.md", "synced_at": None,
                                      "content_sha256": synced["f.md"]}]},
            },
        },
    }


def scenario_coverage(base):
    box = Box(base, TENANTED)
    box.world(**graphiti_world(box))
    snap = box.snapshot()
    check("statuses", statuses(snap), {
        "-root:a.md": "indexed", "-root:b.md": "incomplete", "-root:c.md": "stale",
        "-root:d.md": "unindexed", "-srv-a:e.md": "indexed", "-srv-b:f.md": "indexed",
        "-free:g.md": "unknown"})
    check("coverage counts", snap["coverage"], {
        "totalMemories": 7, "indexed": 3, "unindexed": 1, "stale": 1, "incomplete": 1,
        "unknown": 1})
    check("no warning (an unowned store is not a failure)", snap["warnings"], [])
    calls = box.calls()
    check("one evidence call", len(calls), 1)
    check("the unowned store is not sent", slugs_sent(calls[0]), ["-root", "-srv-a", "-srv-b"])
    check("evidence verb", "evidence" in calls[0]["argv"], True)
    check("no --tenant: atlas spans tenants", [a for a in calls[0]["argv"] if a.startswith("--tenant")], [])
    check("child gets ENGRAM_BIN", calls[0]["engram_bin"], str(box.claude))
    argv = calls[0]["argv"]
    check("config passed explicitly", argv[argv.index("--config") + 1], str(box.claude / "engram.yaml"))
    check("_graph_project is gone", hasattr(box.atlas, "_graph_project"), False)
    check("the SQLite reader is gone",
          [n for n in ("GRAPH_DB", "_graph_rows", "_graph_done", "_stale_count",
                       "_native_graph_evidence") if hasattr(box.atlas, n)], [])

    # the snapshot is cached for 15 s: a second request does not spawn
    box.atlas._snapshot_cache.clear()
    box.atlas.atlas_snapshot("all")
    box.atlas.atlas_snapshot("all")
    check("snapshot cache", len(box.calls()), 2)   # the clear() above, then the cached hit

    # a single project asks only for its own store
    box.world(**graphiti_world(box))
    single = box.snapshot("-srv-a")
    check("single project statuses", statuses(single), {"-srv-a:e.md": "indexed"})
    check("single project sends one slug", slugs_sent(box.calls()[0]), ["-srv-a"])

    # an unowned_store row from the binary (a slug the config claims but the binary does
    # not resolve) is unknown and never a warning
    world = graphiti_world(box)
    world["owners"].pop("-srv-b")
    box.world(**world)
    snap = box.snapshot()
    check("binary-unowned row: unknown", statuses(snap)["-srv-b:f.md"], "unknown")
    check("binary-unowned row: no warning", snap["warnings"], [])

    # sqlite: a markerless row is "incomplete" (it used to be drawn as "stale")
    world = graphiti_world(box)
    world["addon"] = "sqlite"
    for entries in world["rows"]["evidence"].values():
        for item in entries["files"]:
            item.pop("content_sha256", None)
    world["rows"]["evidence"]["-root"]["files"][2]["synced_at"] = 1   # mtime is newer: stale
    box.world(**world)
    snap = box.snapshot()
    check("sqlite statuses", statuses(snap)["-root:b.md"], "incomplete")
    check("sqlite edited file is stale by mtime", statuses(snap)["-root:c.md"], "stale")
    check("sqlite: no sha and no synced_at is never stale", statuses(snap)["-root:a.md"], "indexed")


def scenario_edges(base):
    box = Box(base, "local_enabled: true\ntenants:\n  t1: {slugs: ['-s1', '-s2', '-s3']}\n")
    # -s1 and -s2 each have 5 memories sharing "common" (10 overall: over the cap of 8 if the
    # cap were global, under it per store) and "shared" appears once in each store
    rows, files = {}, {}
    for slug in ("-s1", "-s2"):
        names = ["%s%d.md" % (slug.strip("-"), i) for i in range(5)]
        files[slug] = {n: memory(n) for n in names}
        box.store(slug, files[slug])
        rows[slug] = {"files": [
            {"file": n, "state": "indexed", "entities": ["common", "shared"] if i < 2 else ["common"],
             "synced_at": None, "content_sha256": sha(memory(n))} for i, n in enumerate(names)]}
    # a hub in a third store: 10 memories all sharing "hub" are over that store's cap of 8
    names = ["h%d.md" % i for i in range(10)]
    box.store("-s3", {n: memory(n) for n in names})
    rows["-s3"] = {"files": [{"file": n, "state": "indexed", "entities": ["hub"] + (["rare"] if i < 2 else []),
                              "synced_at": None, "content_sha256": sha(memory(n))}
                             for i, n in enumerate(names)]}
    box.world(addon="graphiti", owners={"-s1": "t1", "-s2": "t1", "-s3": "t1"},
              rows={"evidence": rows})
    snap = box.snapshot()
    check("edges: no warning", snap["warnings"], [])
    by_store = {}
    for edge in snap["edges"]:
        if edge["kind"] != "shared_entity":
            continue
        stores = {edge["source"].split(":")[0], edge["target"].split(":")[0]}
        check("edge stays inside one store", len(stores), 1)
        by_store.setdefault(stores.pop(), []).append(edge)
    check("-s1 draws its 5-clique (the cap is per store)", len(by_store.get("-s1", [])), 10)
    check("-s2 draws its 5-clique", len(by_store.get("-s2", [])), 10)
    check("-s1 edges carry the entities", by_store["-s1"][0]["entities"][0:2], ["common", "shared"])
    check("-s3: the hub draws nothing, the rare pair draws one",
          [e["entities"] for e in by_store.get("-s3", [])], [["rare"]])
    counts = {n["id"]: n["entityCount"] for n in snap["nodes"]}
    check("entityCount per node", (counts["-s1:s10.md"], counts["-s1:s14.md"], counts["-s3:h5.md"]),
          (2, 1, 1))
    check("episodeCount is gone", any("episodeCount" in n for n in snap["nodes"]), False)


def scenario_untenanted(base):
    box = Box(base, "local_enabled: true\n")
    box.store("-root", {"a.md": memory("a.md")})
    box.store("-other", {"b.md": memory("b.md")})
    box.world(addon="sqlite", owners={"-root": "canonical", "-other": "canonical"},
              rows={"evidence": {
                  "-root": {"files": [{"file": "a.md", "state": "indexed", "entities": [],
                                       "synced_at": None}]},
                  "-other": {"files": []}}})
    snap = box.snapshot()
    check("untenanted: every slug is sent", slugs_sent(box.calls()[0]), ["-other", "-root"])
    check("untenanted: statuses", statuses(snap), {"-root:a.md": "indexed", "-other:b.md": "unindexed"})
    check("untenanted: no warning", snap["warnings"], [])
    pending = box.pending()
    check("untenanted: every store has a graph scope",
          sorted(s["graph_scope"] for s in pending["stores"]), [True, True])


def scenario_failures(base):
    box = Box(base, TENANTED)
    world = graphiti_world(box)
    box.store("-root", {})
    # two stores of one tenant fail with the same reason: ONE warning
    world["fail"] = {"-root": {"kind": "backend", "message": "neo4j is down"},
                     "-srv-a": {"kind": "backend", "message": "neo4j is down"},
                     "-srv-b": {"kind": "timeout", "message": "no answer in 10 s"}}
    box.world(**world)
    snap = box.snapshot()
    st = statuses(snap)
    check("failed rows keep unknown", [st[k] for k in ("-root:a.md", "-srv-a:e.md", "-srv-b:f.md")],
          ["unknown"] * 3)
    check("failed rows: no edges", snap["edges"], [])
    check("one warning per distinct reason", len(snap["warnings"]), 2)
    check("warning says why (backend, 2 stores)",
          any("2 stores" in w and "neo4j is down" in w for w in snap["warnings"]), True)
    check("warning says why (timeout)",
          any("1 store:" in w and "timeout" in w for w in snap["warnings"]), True)
    check("a failure leaves the other statuses alone", st["-free:g.md"], "unknown")

    # one store fails, the others keep their statuses
    world = graphiti_world(box)
    world["fail"] = {"-srv-b": {"kind": "contract", "message": "bad document"}}
    box.world(**world)
    snap = box.snapshot()
    check("partial failure: ok stores keep their coverage", statuses(snap)["-srv-a:e.md"], "indexed")
    check("partial failure: failed store is unknown", statuses(snap)["-srv-b:f.md"], "unknown")
    check("partial failure: one warning", len(snap["warnings"]), 1)

    # an exit the helper turns into an exception: a warning and unknown, never an exception
    box.world(addon="graphiti", owners={}, rows={}, code=3, stderr="")
    snap = box.snapshot()
    check("unusable call: all unknown", set(statuses(snap).values()), {"unknown"})
    check("unusable call: one warning", len(snap["warnings"]), 1)


def scenario_unavailable(base):
    # the helper module is not installed
    box = Box(Path(base) / "a", TENANTED, helper=False)
    graphiti_world(box)
    snap = box.snapshot()
    check("no helper: all unknown", set(statuses(snap).values()), {"unknown"})
    check("no helper: one warning that says to re-run install.sh",
          [("install.sh" in w) for w in snap["warnings"]], [True])
    check("no helper: nothing spawned", box.calls(), [])
    pending = box.pending()
    check("no helper: pending has a warning", len(pending["warnings"]), 1)
    check("no helper: pending numbers are zero, not 'everything pending'",
          {st["slug"]: (st["graph_pending"], st["stale"]) for st in pending["stores"]},
          {"-root": (0, 0), "-srv-a": (0, 0), "-srv-b": (0, 0), "-free": (1, 0)})
    check("no helper: owned stores are flagged unmeasured, the unowned one is not",
          {st["slug"]: st["graph_known"] for st in pending["stores"]},
          {"-root": False, "-srv-a": False, "-srv-b": False, "-free": True})
    check("no helper: totals count the unmeasured stores",
          pending["totals"]["graph_unknown_stores"], 3)

    # the binary is not installed
    box = Box(Path(base) / "b", TENANTED)
    graphiti_world(box)
    os.environ["ENGRAM_GRAPH_QUERY"] = str(box.stub_dir / "missing")
    snap = box.snapshot()
    check("no binary: all unknown", set(statuses(snap).values()), {"unknown"})
    check("no binary: warning names install.sh", [("install.sh" in w) for w in snap["warnings"]], [True])
    os.environ["ENGRAM_GRAPH_QUERY"] = str(box.stub)


def scenario_pending(base):
    box = Box(base, TENANTED)
    world = graphiti_world(box)
    # -srv-a also holds an edited file the graph knows with neither sha nor synced_at
    box.store("-srv-a", {"h.md": memory("h.md")})
    world["rows"]["synced-files"]["-srv-a"]["files"].append(
        {"file": "h.md", "synced_at": None})
    box.world(**world)
    p = box.pending()
    stores = {s["slug"]: s for s in p["stores"]}
    check("pending: -root", {k: stores["-root"][k] for k in
                             ("graphed", "on_disk", "graph_pending", "stale", "stale_unmeasured", "graph_scope")},
          {"graphed": 3, "on_disk": 4, "graph_pending": 1, "stale": 1, "stale_unmeasured": 0,
           "graph_scope": True})
    check("pending: -srv-a", {k: stores["-srv-a"][k] for k in
                              ("graphed", "on_disk", "graph_pending", "stale", "stale_unmeasured")},
          {"graphed": 2, "on_disk": 2, "graph_pending": 0, "stale": 0, "stale_unmeasured": 1})
    check("pending: an unowned store keeps today's numbers and is flagged",
          {k: stores["-free"][k] for k in ("graphed", "on_disk", "graph_pending", "stale", "graph_scope")},
          {"graphed": 0, "on_disk": 1, "graph_pending": 1, "stale": 0, "graph_scope": False})
    check("pending: totals", {k: p["totals"][k] for k in ("graph", "stale", "stale_unmeasured")},
          {"graph": 2, "stale": 1, "stale_unmeasured": 1})
    check("pending: tenant rollup has stale_unmeasured",
          {t["label"]: t["stale_unmeasured"] for t in p["tenants"]},
          {"homelab": 1, "bbhost": 0, "Untenanted": 0})
    check("pending: no warning", p["warnings"], [])
    check("pending: every store measured",
          (p["totals"]["graph_unknown_stores"], all(s["graph_known"] for s in p["stores"])), (0, True))
    calls = box.calls()
    check("pending: one synced-files call", len(calls), 1)
    check("pending: synced-files verb", "synced-files" in calls[0]["argv"], True)
    check("pending: owned stores only", slugs_sent(calls[0]), ["-root", "-srv-a", "-srv-b"])
    argv = calls[0]["argv"]
    check("pending: 4 s budget", argv[argv.index("--timeout-ms") + 1], "4000")

    # the 5 s poll spawns at most once per 15 s
    clock = [1000.0]
    real_time = box.atlas.time
    box.atlas.time = types.SimpleNamespace(monotonic=lambda: clock[0], time=real_time.time)
    try:
        box.atlas._pending_cache = None
        box.world(**world)
        box.pending()
        clock[0] += 5
        box.pending()
        clock[0] += 5
        box.pending()
        check("pending cache: three polls inside 15 s, one spawn", len(box.calls()), 1)
        clock[0] += 6
        box.pending()
        check("pending cache: expired after 15 s", len(box.calls()), 2)
        # a failed answer is cached too: a down graph is not asked on every poll
        world_down = dict(world, fail={"-root": {"kind": "backend", "message": "neo4j is down"}})
        box.world(**world_down)
        clock[0] += 16
        down = box.pending()
        box.pending()
        check("pending cache: a failure is cached", len(box.calls()), 1)
        check("pending: failed row warns once", len(down["warnings"]), 1)
        check("pending: failed store is zero, not everything-pending",
              {s["slug"]: (s["graph_pending"], s["stale"], s["graphed"])
               for s in down["stores"]}["-root"], (0, 0, 0))
        check("pending: failed store is flagged unmeasured, counted in totals and rollup",
              ({s["slug"]: s["graph_known"] for s in down["stores"]}["-root"],
               {s["slug"]: s["graph_known"] for s in down["stores"]}["-srv-a"],
               down["totals"]["graph_unknown_stores"],
               sum(t["graph_unknown_stores"] for t in down["tenants"])),
              (False, True, 1, 1))
        check("pending: the other stores still answer",
              {s["slug"]: s["graphed"] for s in down["stores"]}["-srv-a"], 2)
    finally:
        box.atlas.time = real_time

    # the whole helper call failing is cached and warned once
    box.atlas._pending_cache = None
    box.world(addon="graphiti", owners={}, rows={}, code=3)
    down = box.pending()
    box.pending()
    check("pending: unusable call cached", len(box.calls()), 1)
    check("pending: unusable call warns once", len(down["warnings"]), 1)


def scenario_no_pinned_slug(base):
    # the same answers whether or not the installed engram_tenant can read engram.env
    with_pin = Box(Path(base) / "a", TENANTED)
    with_pin.world(**graphiti_world(with_pin))
    without = Box(Path(base) / "b", TENANTED, tenant_without_pin=True)
    check("fixture: engram_tenant really lacks pinned_slug",
          hasattr(without.atlas._tenant, "pinned_slug"), False)
    without.world(**graphiti_world(without))
    # a pin in engram.env must not matter either
    (without.claude / "engram.env").write_text("CLAUDE_MEMORY_SLUG=-nowhere\n")
    a, b = with_pin.snapshot(), without.snapshot()
    check("no pinned_slug: same statuses", statuses(b), statuses(a))
    check("no pinned_slug: same warnings", b["warnings"], a["warnings"])
    check("no pinned_slug: statuses are the full set", len(statuses(b)), 7)


if __name__ == "__main__":
    sys.exit(main())
