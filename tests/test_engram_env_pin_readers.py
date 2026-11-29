#!/usr/bin/env python3
"""The TUI (resolve_slug) reads the engram.env pin through engram_tenant.pinned_slug, the
same parser the daemon, harvest and the Rust resolver use (tests/test_engram_env_pins.py
pins the grammar itself). Atlas does NOT read the pin any more: it draws graph coverage
for every store a tenant owns (tests/test_atlas_graph_coverage.py), so the old
`_graph_project()` ("the pin, else -root") is gone. This exercises both against a
sandboxed $HOME / ENGRAM_BIN, in the INSTALLED layout (bin/*.py copied into ~/.claude, as
install.sh does):

  atlas: whatever engram.env says, the same stores are asked and drawn the same way
  tui:   $CLAUDE_MEMORY_SLUG, then the pin, then $HOME slugified; against an installed
         engram_tenant.py that predates `pinned_slug` it carries on when engram.env has
         no pin line and exits with instructions (before curses starts, no traceback)
         when it has one

The files use constructs the old ad-hoc readers got wrong: an assignment followed by a
bare `export NAME`, and the name inside a trailing comment.
"""
import importlib.util
import json
import os
import stat
import sys
import tempfile
import types
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FAILURES = []

STUB_API = '''
class _App:
    def __getattr__(self, name):
        return lambda *a, **k: (lambda fn: fn)
app = _App()

def _frontmatter(raw):
    return {}
'''


# A fake engram-graph-query: every file of every store it is asked about is indexed.
STUB_QUERY = """#!%(python)s
import json, os, sys
slugs = [a.split("=", 1)[1] for a in sys.argv[1:] if a.startswith("--slug=")]
with open(os.environ["STUB_CALLS"], "a") as f:
    f.write(json.dumps(slugs) + "\\n")
files = lambda slug: [{"file": n, "state": "indexed", "entities": ["Traefik"], "synced_at": None}
                      for n in sorted(os.listdir(os.path.join(os.environ["HOME"], ".claude",
                                      "projects", slug, "memory")))]
print(json.dumps({"contract": 1, "tool": "engram-graph-query", "verb": "evidence", "ok": True,
                  "addon": "sqlite", "granularity": "slug",
                  "rows": [{"slug": s, "tenant": "canonical", "group": "canonical", "ok": True,
                            "files": files(s)} for s in slugs]}))
"""


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


def install(home):
    claude = Path(home) / ".claude"
    claude.mkdir(parents=True, exist_ok=True)
    for f in (ROOT / "bin").glob("*.py"):
        (claude / f.name).write_bytes(f.read_bytes())
    return claude


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


def load_atlas(claude):
    (claude / "engram_api.py").write_text(STUB_API)   # the real one needs fastapi
    fake = types.ModuleType("fastapi")
    fake.Body = fake.Query = lambda *a, **k: None
    fake.HTTPException = Exception
    static = types.ModuleType("fastapi.staticfiles")
    static.StaticFiles = lambda **k: None
    saved = {k: sys.modules.get(k) for k in ("fastapi", "fastapi.staticfiles")}
    sys.modules["fastapi"], sys.modules["fastapi.staticfiles"] = fake, static
    try:
        return load("atlas_api_under_test", ROOT / "atlas" / "atlas_api.py")
    finally:
        for k, v in saved.items():
            if v is None:
                sys.modules.pop(k, None)
            else:
                sys.modules[k] = v


def load_old_tui(home):
    """The TUI against an installed engram_tenant.py with no `pinned_slug` (an install whose
    scripts predate this TUI). The module cache is swapped out and restored."""
    old = Path(home) / "old-claude"
    old.mkdir()
    for f in (ROOT / "bin").glob("*.py"):
        (old / f.name).write_bytes(f.read_bytes())
    (old / "engram_tenant.py").write_text('"""An engram_tenant.py from before pinned_slug."""\n')
    names = ("engram_tenant", "memory_ai", "engram_graph_query", "engram_addons")
    saved = {n: sys.modules.pop(n, None) for n in names}
    saved_path, saved_bin = list(sys.path), os.environ.get("ENGRAM_BIN")
    os.environ["ENGRAM_BIN"] = str(old)
    try:
        return old, load("engram_tui_old_tenant", ROOT / "bin" / "engram-tui.py")
    finally:
        sys.path[:] = saved_path
        os.environ["ENGRAM_BIN"] = saved_bin
        for n in names:
            sys.modules.pop(n, None)
            if saved[n] is not None:
                sys.modules[n] = saved[n]


def exits(fn):
    """(SystemExit message or None, return value)."""
    try:
        return None, fn()
    except SystemExit as e:
        return str(e.code), None


def main():
    with tempfile.TemporaryDirectory() as home:
        os.environ["HOME"] = home
        os.environ["ENGRAM_BIN"] = str(Path(home) / ".claude")
        os.environ.pop("CLAUDE_MEMORY_SLUG", None)
        claude = install(home)
        envf = claude / "engram.env"
        stub = Path(home) / "engram-graph-query"
        stub.write_text(STUB_QUERY % {"python": sys.executable})
        stub.chmod(stub.stat().st_mode | stat.S_IXUSR)
        calls = Path(home) / "calls"
        os.environ.update(ENGRAM_GRAPH_QUERY=str(stub), STUB_CALLS=str(calls))
        for slug in ("-root", "-pin"):
            memory = claude / "projects" / slug / "memory"
            memory.mkdir(parents=True)
            (memory / "a.md").write_text("---\nname: a\n---\nbody\n")
        atlas = load_atlas(claude)
        sys.path.insert(0, str(claude))

        def atlas_view():
            """What Atlas asks and what it draws: both must ignore engram.env."""
            calls.unlink(missing_ok=True)
            atlas._snapshot_cache.clear()
            snapshot = atlas.atlas_snapshot("all")
            asked = [sorted(json.loads(line)) for line in calls.read_text().splitlines()]
            return asked, {n["id"]: n["indexStatus"] for n in snapshot["nodes"]}

        want_view = ([["-pin", "-root"]], {"-pin:a.md": "indexed", "-root:a.md": "indexed"})
        check("atlas: no longer has a pin-derived graph project", hasattr(atlas, "_graph_project"), False)
        tui = load("engram_tui_under_test", ROOT / "bin" / "engram-tui.py")
        home_slug = str(Path(home)).replace("/", "-")

        # no engram.env at all
        check("atlas: no file", atlas_view(), want_view)
        check("tui: no file", tui.resolve_slug(), home_slug)

        # a plain pin
        envf.write_text("export CLAUDE_MEMORY_SLUG=\"-pin\"   # mine\n")
        check("atlas: plain pin", atlas_view(), want_view)
        check("tui: plain pin", tui.resolve_slug(), "-pin")

        # assignment, then a bare export of the name, then the name in a comment
        envf.write_text("# pins\nCLAUDE_MEMORY_SLUG=-pin\nexport CLAUDE_MEMORY_SLUG\n"
                        "export OTHER=1 # CLAUDE_MEMORY_SLUG\nexport -- CLAUDE_MEMORY_SLUG\n")
        check("atlas: assign + bare export", atlas_view(), want_view)
        check("tui: assign + bare export", tui.resolve_slug(), "-pin")

        # `export -- NAME=VALUE`, last assignment wins
        envf.write_text("CLAUDE_MEMORY_SLUG=-old\nexport -- CLAUDE_MEMORY_SLUG=-new\n")
        check("atlas: export --", atlas_view(), want_view)
        check("tui: export --", tui.resolve_slug(), "-new")

        # an empty last value is no pin
        envf.write_text("CLAUDE_MEMORY_SLUG=-old\nCLAUDE_MEMORY_SLUG=\n")
        check("atlas: empty clears", atlas_view(), want_view)
        check("tui: empty clears", tui.resolve_slug(), home_slug)

        # a file outside the grammar is no pin for either caller
        envf.write_text("CLAUDE_MEMORY_SLUG=-pin\nif true; then\n  :\nfi\n")
        check("atlas: unsupported file", atlas_view(), want_view)
        check("tui: unsupported file", tui.resolve_slug(), home_slug)

        # tui precedence: the caller's environment beats the pin; atlas ignores it
        envf.write_text("CLAUDE_MEMORY_SLUG=-pin\n")
        os.environ["CLAUDE_MEMORY_SLUG"] = "-session"
        check("tui: env beats pin", tui.resolve_slug(), "-session")
        check("atlas: env is not the pin", atlas_view(), want_view)
        os.environ.pop("CLAUDE_MEMORY_SLUG")

        # tui against an engram_tenant.py without pinned_slug: no traceback, no guessed store
        old, old_tui = load_old_tui(home)
        oldf = old / "engram.env"
        check("old tenant: has no pinned_slug", hasattr(old_tui.engram_tenant, "pinned_slug"), False)
        check("old tenant: no engram.env", exits(old_tui.resolve_slug), (None, home_slug))
        oldf.write_text("# nothing pinned here\nexport OTHER=1\n")
        check("old tenant: engram.env without a pin line", exits(old_tui.resolve_slug), (None, home_slug))
        oldf.write_text("export CLAUDE_MEMORY_SLUG=\"-pin\"\n")
        msg, value = exits(old_tui.resolve_slug)
        check("old tenant: a pin line stops the TUI", (value, bool(msg)), (None, True))
        check("old tenant: the message names the fix",
              all(w in (msg or "") for w in ("engram.env", "install.sh", "CLAUDE_MEMORY_SLUG", str(old))), True)
        os.environ["CLAUDE_MEMORY_SLUG"] = "-session"
        check("old tenant: the env var still wins over a pin line", exits(old_tui.resolve_slug), (None, "-session"))
        os.environ.pop("CLAUDE_MEMORY_SLUG")

        # main() resolves before curses: a pin it cannot read exits without ever starting it
        started = []
        old_tui.curses.wrapper = lambda fn: started.append(fn)
        msg, _ = exits(old_tui.main)
        check("old tenant: main exits before curses", (bool(msg), started), (True, []))
        oldf.write_text("export OTHER=1\n")
        check("old tenant: main without a pin line starts curses", (exits(old_tui.main)[0], len(started)), (None, 1))
        check("old tenant: main caches the slug it resolved", old_tui.resolve_slug(), home_slug)
        oldf.write_text("export CLAUDE_MEMORY_SLUG=\"-pin\"\n")
        check("old tenant: a resolved slug is not re-read mid-run", exits(old_tui.resolve_slug), (None, home_slug))

    if FAILURES:
        print("FAIL test_engram_env_pin_readers")
        for line in FAILURES:
            print("  -", line)
        return 1
    print("PASS test_engram_env_pin_readers")
    return 0


if __name__ == "__main__":
    sys.exit(main())
