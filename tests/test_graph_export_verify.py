#!/usr/bin/env python3
"""graph/memory_graph_export.py --verify judges the tenant's WHOLE group against ALL its stores.

The export fetches every episode of the tenant's Graphiti group, but --verify compared
them with only the running store's live directory, so every sibling store's memory showed as
"live-missing" (homelab owns -root and -root-ASCP). The union of the stores the tenant owns
is the same rule graph_maint.group_files() uses (tenancy on: the tenant's `slugs`; tenancy off:
every store under projects/), and verify reuses it.

No graphiti, no Neo4j: `mg_config` and `memory_ai` are stubbed, the Graphiti client is a fake.
"""
import asyncio
import contextlib
import importlib.util
import io
import os
import sys
import tempfile
import types
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FAILURES = []


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


class FakeGraphiti:
    def __init__(self, rows):
        self.rows = rows
        self.driver = self
        self.closed = False

    async def execute_query(self, query, g=None):
        self.group = g
        return [{"file": f, "md": md} for f, md in self.rows], None, None

    async def close(self):
        self.closed = True


def write(home, slug, name, text):
    p = home / ".claude" / "projects" / slug / "memory" / name
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(text)


def load(home, conf, rows, argv):
    """The export module, loaded by name with `graph_maint` importable beside it."""
    os.environ["HOME"] = str(home)
    os.environ.pop("CLAUDE_MEMORY_SLUG", None)
    os.environ.pop("ENGRAM_TENANT", None)
    for name in ("memory_graph_export", "graph_maint", "mg_state", "engram_tenant"):
        sys.modules.pop(name, None)
    tenant = argv[argv.index("--tenant") + 1] if "--tenant" in argv else "canonical"
    stub = types.ModuleType("mg_config")
    stub.group_from_argv = lambda argv=None: tenant
    stub.build_graphiti = lambda: FakeGraphiti(rows)
    sys.modules["mg_config"] = stub
    ai = types.ModuleType("memory_ai")
    ai.load = lambda: conf
    sys.modules["memory_ai"] = ai
    for p in (str(ROOT / "graph"), str(ROOT / "bin")):
        if p not in sys.path:
            sys.path.insert(0, p)
    sys.argv = ["memory_graph_export.py"] + argv
    spec = importlib.util.spec_from_file_location("memory_graph_export", ROOT / "graph" / "memory_graph_export.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def run_verify(mod, out_dir):
    buf = io.StringIO()
    sys.argv = ["memory_graph_export.py"] + sys.argv[1:] + ["--dir", str(out_dir), "--verify", "--no-git"]
    with contextlib.redirect_stdout(buf):
        asyncio.run(mod.main())
    return buf.getvalue()


def test_tenant_with_two_stores(tmp):
    home = tmp / "home"
    write(home, "-root", "a.md", "A\n")
    write(home, "-root-ASCP", "b.md", "B\n")
    write(home, "-root-ASCP", "c.md", "C-live\n")
    write(home, "-root", "MEMORY.md", "index\n")                 # never a memory
    write(home, "-other", "e.md", "E\n")                          # a store the tenant does not own
    conf = {"tenants": {"homelab": {"slugs": ["-root", "-root-ASCP"]}, "other": {"slugs": ["-other"]}}}
    rows = [("a.md", "A\n"), ("b.md", "B\n"), ("c.md", "C-graph\n"), ("d.md", "D\n"), ("e.md", "E\n")]
    argv = ["--slug", "-root", "--tenant", "homelab"]
    mod = load(home, conf, rows, argv)
    out = run_verify(mod, tmp / "out1")
    # a (-root) and b (-root-ASCP, the sibling) match, c differs, d and e are in no store of homelab
    check("tenant-wide verify", "[verify] identical=2  differ=1  live-missing=2  (of 5)" in out, True)
    check("the differing file is named", "DIFF round-trip: c.md" in out, True)
    check("no false 'missing' for the sibling store", mod.verify_rows(rows[:2], mod.graph_maint.group_store_dirs())[:3], (2, 0, 0))
    # the old rule, one store's directory, is what produced the false missing
    check("one store only (the old rule)", mod.verify_rows(rows[:2], [home / ".claude/projects/-root/memory"])[:3], (1, 0, 1))
    check("it still exports every row of the group", sorted(p.name for p in (tmp / "out1").iterdir()),
          ["a.md", "b.md", "c.md", "d.md", "e.md"])

    # the same call from the sibling store gives the same answer: the slug does not narrow it
    mod = load(home, conf, rows, ["--slug", "-root-ASCP", "--tenant", "homelab"])
    check("slug does not matter", "[verify] identical=2  differ=1  live-missing=2  (of 5)" in run_verify(mod, tmp / "out2"), True)


def test_tenancy_off_uses_every_store(tmp):
    home = tmp / "home2"
    write(home, "-root", "a.md", "A\n")
    write(home, "-root-ASCP", "b.md", "B\n")
    (home / ".claude" / "projects" / "-no-memory-dir").mkdir(parents=True)
    rows = [("a.md", "A\n"), ("b.md", "B\n"), ("z.md", "Z\n")]
    mod = load(home, {}, rows, ["--slug", "-root"])
    out = run_verify(mod, tmp / "out3")
    check("tenancy off: the union of all stores", "[verify] identical=2  differ=0  live-missing=1  (of 3)" in out, True)


def test_same_name_in_two_stores(tmp):
    home = tmp / "home3"
    write(home, "-root", "dup.md", "old\n")
    write(home, "-root-ASCP", "dup.md", "new\n")
    conf = {"tenants": {"t": {"slugs": ["-root", "-root-ASCP"]}}}
    mod = load(home, conf, [("dup.md", "new\n")], ["--slug", "-root", "--tenant", "t"])
    check("identical when ANY copy matches", mod.verify_rows([("dup.md", "new\n")], mod.graph_maint.group_store_dirs())[:3], (1, 0, 0))
    check("differs when none does", mod.verify_rows([("dup.md", "x\n")], mod.graph_maint.group_store_dirs())[:3], (0, 1, 0))
    check("group_files agrees (names only)", mod.graph_maint.group_files(), {"dup.md"})


def main():
    saved = {k: os.environ.get(k) for k in ("HOME", "CLAUDE_MEMORY_SLUG", "ENGRAM_TENANT")}
    saved_argv = list(sys.argv)
    try:
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp).resolve()
            for test in (test_tenant_with_two_stores, test_tenancy_off_uses_every_store, test_same_name_in_two_stores):
                try:
                    test(tmp)
                except Exception as error:
                    FAILURES.append(f"{test.__name__}: raised {error!r}")
    finally:
        sys.argv = saved_argv
        for k, v in saved.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v
    if FAILURES:
        print("FAIL")
        for f in FAILURES:
            print("  - " + f)
        sys.exit(1)
    print("ok — export --verify compares the group with every store the tenant owns")


if __name__ == "__main__":
    main()
