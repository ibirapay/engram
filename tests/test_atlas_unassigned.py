#!/usr/bin/env python3
"""The Atlas "unassigned stores" list: GET /api/atlas/unassigned-stores (atlas/atlas_api.py).

Memory stores under ~/.claude/projects/*/memory that no tenant in engram.yaml claims are
refused by recall, the indexer and the graph on a tenanted install, and used to be
invisible in Atlas. The endpoint lists them (slug, label, memory count, last modified,
newest first) and says how to assign one. Covers:
  * a store a tenant owns is not listed, an unowned one is, with its count and mtime;
  * MEMORY.md does not count, an empty store has `modified: null` and sorts last;
  * an untenanted install lists nothing (`enabled: false`): the legacy tenant owns all;
  * a symlinked alias of a store is not listed twice;
  * the answer is read-only: the stores are byte-for-byte what they were;
  * the hint points at CONFIG.md and names the commands.
"""
import importlib.util
import os
import sys
import tempfile
import types
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FAILURES = []

STUB_API = '''
import memory_ai


class _App:
    def __getattr__(self, name):
        return lambda *a, **k: (lambda fn: fn)


app = _App()
'''

TENANTED = """\
tenants:
  homelab:
    slugs: ['-root', '-root-ASCP']
  work:
    slugs: ['-root-work']
"""


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


def load_atlas(claude):
    for f in (ROOT / "bin").glob("*.py"):
        (claude / f.name).write_bytes(f.read_bytes())
    (claude / "engram_api.py").write_text(STUB_API)
    sys.path.insert(0, str(claude))
    fake = types.ModuleType("fastapi")
    fake.Body = fake.Query = lambda *a, **k: None
    fake.HTTPException = Exception
    static = types.ModuleType("fastapi.staticfiles")
    static.StaticFiles = lambda **k: None
    saved = {k: sys.modules.get(k) for k in ("fastapi", "fastapi.staticfiles")}
    sys.modules["fastapi"], sys.modules["fastapi.staticfiles"] = fake, static
    try:
        spec = importlib.util.spec_from_file_location("atlas_api_unassigned_test",
                                                      ROOT / "atlas" / "atlas_api.py")
        mod = importlib.util.module_from_spec(spec)
        sys.modules[spec.name] = mod
        spec.loader.exec_module(mod)
        return mod
    finally:
        for k, v in saved.items():
            if v is None:
                sys.modules.pop(k, None)
            else:
                sys.modules[k] = v


def make_store(claude, slug, files, mtime=None):
    store = claude / "projects" / slug / "memory"
    store.mkdir(parents=True)
    for name in files:
        path = store / name
        path.write_text(f"---\nname: {name}\n---\nbody\n")
        if mtime is not None and name != "MEMORY.md":
            os.utime(path, (mtime, mtime))
    return store


def snapshot(root):
    return sorted((str(p.relative_to(root)), p.read_bytes(), p.stat().st_mtime)
                  for p in root.rglob("*") if p.is_file())


def main():
    with tempfile.TemporaryDirectory() as home:
        os.environ["HOME"] = home
        os.environ.pop("ENGRAM_TENANT", None)
        claude = Path(home) / ".claude"
        claude.mkdir()
        os.environ["ENGRAM_BIN"] = str(claude)
        os.environ["ENGRAM_CONFIG"] = str(claude / "engram.yaml")
        os.environ["ENGRAM_LOG_DIR"] = str(claude / "logs")
        (claude / "engram.yaml").write_text("backend: ollama\n" + TENANTED)

        make_store(claude, "-root", ["a.md", "b.md"], mtime=1_700_000_000)           # owned
        make_store(claude, "-root-work", ["c.md"], mtime=1_700_000_000)              # owned
        make_store(claude, "-root-old", ["x.md", "y.md", "MEMORY.md"], mtime=1_600_000_000)
        make_store(claude, "-root-new-thing", ["z.md"], mtime=1_750_000_000)
        make_store(claude, "-root-empty", ["MEMORY.md"])
        (claude / "projects" / "-root-alias").mkdir()
        (claude / "projects" / "-root-alias" / "memory").symlink_to(
            claude / "projects" / "-root-old" / "memory")
        (claude / "projects" / "-no-memory-dir").mkdir()

        atlas = load_atlas(claude)
        before = snapshot(claude / "projects")
        got = atlas.atlas_unassigned_stores()
        check("tenanted: enabled", got["enabled"], True)
        check("order: newest first, empty last",
              [row["slug"] for row in got["stores"]], ["-root-new-thing", "-root-old", "-root-empty"])
        by_slug = {row["slug"]: row for row in got["stores"]}
        check("count ignores MEMORY.md", by_slug["-root-old"]["count"], 2)
        check("modified is the newest memory", by_slug["-root-old"]["modified"], 1_600_000_000)
        check("new store", (by_slug["-root-new-thing"]["count"], by_slug["-root-new-thing"]["modified"]),
              (1, 1_750_000_000))
        check("an empty store has no mtime", (by_slug["-root-empty"]["count"],
                                              by_slug["-root-empty"]["modified"]), (0, None))
        check("label", by_slug["-root-new-thing"]["label"], "root / new / thing")
        check("row fields", sorted(got["stores"][0]), ["count", "label", "modified", "slug"])
        check("owned stores are absent", {"-root", "-root-work"} & set(by_slug), set())
        check("the alias is not listed twice", "-root-alias" in by_slug, False)
        check("totals", (got["count"], got["memories"]), (3, 3))
        check("hint names the doc", "Tenants: agent identities" in got["hint"], True)
        check("hint names the slugs key", "`slugs:`" in got["hint"], True)
        check("hint names the reindex", "engram-index" in got["hint"], True)
        check("read-only: the stores are untouched", snapshot(claude / "projects"), before)

        # claiming a store removes it from the list, no restart
        (claude / "engram.yaml").write_text(
            "backend: ollama\n" + TENANTED.replace("['-root-work']", "['-root-work', '-root-old']"))
        got = atlas.atlas_unassigned_stores()
        check("assigned later: gone", [row["slug"] for row in got["stores"]],
              ["-root-new-thing", "-root-empty"])

        # every store owned: an empty list, still enabled
        (claude / "engram.yaml").write_text(
            "backend: ollama\ntenants:\n  all:\n    slugs: ['-root', '-root-work', '-root-old', "
            "'-root-new-thing', '-root-empty']\n")
        got = atlas.atlas_unassigned_stores()
        check("all owned", (got["enabled"], got["stores"], got["count"]), (True, [], 0))

        # no tenants: the legacy tenant owns everything, so nothing is unassigned
        (claude / "engram.yaml").write_text("backend: ollama\n")
        got = atlas.atlas_unassigned_stores()
        check("untenanted: disabled", (got["enabled"], got["stores"], got["count"]),
              (False, [], 0))
        check("untenanted: says why", "legacy" in got["hint"], True)

        # no projects dir at all
        for path in sorted((claude / "projects").rglob("*"), reverse=True):
            path.unlink() if path.is_file() or path.is_symlink() else path.rmdir()
        (claude / "projects").rmdir()
        (claude / "engram.yaml").write_text("backend: ollama\n" + TENANTED)
        got = atlas.atlas_unassigned_stores()
        check("no projects dir", (got["enabled"], got["stores"]), (True, []))

    if FAILURES:
        print("FAIL test_atlas_unassigned")
        for line in FAILURES:
            print("  -", line)
        return 1
    print("PASS test_atlas_unassigned")
    return 0


if __name__ == "__main__":
    sys.exit(main())
