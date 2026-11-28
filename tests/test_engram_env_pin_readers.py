#!/usr/bin/env python3
"""Atlas (_graph_project) and the TUI (resolve_slug) read the engram.env pin through
engram_tenant.pinned_slug, the same parser the daemon, harvest and the Rust resolver
use (tests/test_engram_env_pins.py pins the grammar itself). This exercises both
callers against a sandboxed $HOME / ENGRAM_BIN, in the INSTALLED layout (bin/*.py
copied into ~/.claude, as install.sh does), including precedence:

  atlas: the pin, else "-root"
  tui:   $CLAUDE_MEMORY_SLUG, then the pin, then $HOME slugified

Both files use constructs the old ad-hoc readers got wrong: an assignment followed
by a bare `export NAME`, and the name inside a trailing comment.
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
class _App:
    def __getattr__(self, name):
        return lambda *a, **k: (lambda fn: fn)
app = _App()
'''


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


def main():
    with tempfile.TemporaryDirectory() as home:
        os.environ["HOME"] = home
        os.environ["ENGRAM_BIN"] = str(Path(home) / ".claude")
        os.environ.pop("CLAUDE_MEMORY_SLUG", None)
        claude = install(home)
        envf = claude / "engram.env"
        atlas = load_atlas(claude)
        sys.path.insert(0, str(claude))
        tui = load("engram_tui_under_test", ROOT / "bin" / "engram-tui.py")
        home_slug = str(Path(home)).replace("/", "-")

        # no engram.env at all
        check("atlas: no file", atlas._graph_project(), "-root")
        check("tui: no file", tui.resolve_slug(), home_slug)

        # a plain pin
        envf.write_text("export CLAUDE_MEMORY_SLUG=\"-pin\"   # mine\n")
        check("atlas: plain pin", atlas._graph_project(), "-pin")
        check("tui: plain pin", tui.resolve_slug(), "-pin")

        # assignment, then a bare export of the name, then the name in a comment
        envf.write_text("# pins\nCLAUDE_MEMORY_SLUG=-pin\nexport CLAUDE_MEMORY_SLUG\n"
                        "export OTHER=1 # CLAUDE_MEMORY_SLUG\nexport -- CLAUDE_MEMORY_SLUG\n")
        check("atlas: assign + bare export", atlas._graph_project(), "-pin")
        check("tui: assign + bare export", tui.resolve_slug(), "-pin")

        # `export -- NAME=VALUE`, last assignment wins
        envf.write_text("CLAUDE_MEMORY_SLUG=-old\nexport -- CLAUDE_MEMORY_SLUG=-new\n")
        check("atlas: export --", atlas._graph_project(), "-new")
        check("tui: export --", tui.resolve_slug(), "-new")

        # an empty last value is no pin
        envf.write_text("CLAUDE_MEMORY_SLUG=-old\nCLAUDE_MEMORY_SLUG=\n")
        check("atlas: empty clears", atlas._graph_project(), "-root")
        check("tui: empty clears", tui.resolve_slug(), home_slug)

        # a file outside the grammar is no pin for either caller
        envf.write_text("CLAUDE_MEMORY_SLUG=-pin\nif true; then\n  :\nfi\n")
        check("atlas: unsupported file", atlas._graph_project(), "-root")
        check("tui: unsupported file", tui.resolve_slug(), home_slug)

        # tui precedence: the caller's environment beats the pin; atlas ignores it
        envf.write_text("CLAUDE_MEMORY_SLUG=-pin\n")
        os.environ["CLAUDE_MEMORY_SLUG"] = "-session"
        check("tui: env beats pin", tui.resolve_slug(), "-session")
        check("atlas: env is not the pin", atlas._graph_project(), "-pin")
        os.environ.pop("CLAUDE_MEMORY_SLUG")

    if FAILURES:
        print("FAIL test_engram_env_pin_readers")
        for line in FAILURES:
            print("  -", line)
        return 1
    print("PASS test_engram_env_pin_readers")
    return 0


if __name__ == "__main__":
    sys.exit(main())
