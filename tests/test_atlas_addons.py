#!/usr/bin/env python3
"""The Atlas "Add-ons" page: GET /api/atlas/addons (atlas/atlas_api.py).

The endpoint runs the INSTALLED `<ENGRAM_BIN>/rust/engram-app --config <engram.yaml>
addons list --json` and passes its registry through. Covers:
  * a working binary: rows and the config block reach the page unchanged, and the
    binary gets the live config path;
  * the degrade paths (missing binary, non-zero exit, output that is not a report):
    `available: false` with a warning, never an exception;
  * the answer is cached for _ADDONS_TTL;
  * when a built engram-app is found in target/, its real report carries every field
    the page reads (the contract between addons_cmd.rs and main.jsx).
"""
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import types
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FAILURES = []

# The fields AddonsPage / AddonCard read, per row and in the config block.
ROW_FIELDS = {"kind", "name", "summary", "contract_version", "capabilities", "services",
              "install_deps", "feature", "compiled", "aliases", "selected", "connected",
              "wiring"}
CONFIG_FIELDS = {"path", "loaded", "error", "graph", "wiki", "unknown_keys", "sync"}

REPORT = {
    "registry_version": 1,
    "addons": [
        {"kind": "graph", "name": "sqlite", "summary": "s", "contract_version": 1,
         "capabilities": ["stats"], "services": [], "install_deps": [], "feature": None,
         "compiled": True, "aliases": [], "selected": True},
        {"kind": "graph", "name": "neo4j", "summary": "n", "contract_version": 1,
         "capabilities": [], "services": [{"name": "neo4j", "config_key": "graph.neo4j_uri"}],
         "install_deps": [], "feature": "neo4j", "compiled": False, "aliases": ["native"],
         "selected": False},
        {"kind": "agent", "name": "codex", "summary": "c", "contract_version": 0,
         "capabilities": [], "services": [], "install_deps": [], "feature": None,
         "compiled": True, "aliases": [], "selected": None, "connected": False,
         "wiring": {"hook": True, "mcp": False}},
    ],
    "config": {"path": "x", "loaded": True, "error": None,
               "graph": {"addon": "sqlite", "raw": "sqlite", "source": "default",
                         "ignored_graph_backend": None},
               "wiki": None, "unknown_keys": []},
}

STUB_API = '''
import memory_ai


class _App:
    def __getattr__(self, name):
        return lambda *a, **k: (lambda fn: fn)


app = _App()
'''


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


def load_atlas(claude):
    """atlas/atlas_api.py against bin/ copied into a throwaway HOME (fastapi faked, the
    real engram_api.py replaced by a stub), as test_atlas_tenants.py loads it."""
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
        spec = importlib.util.spec_from_file_location("atlas_api_addons_test",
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


def fake_binary(claude, body):
    """Install <claude>/rust/engram-app as a shell script with `body`."""
    rust = claude / "rust"
    rust.mkdir(exist_ok=True)
    binary = rust / "engram-app"
    binary.write_text("#!/bin/sh\n" + body + "\n")
    binary.chmod(0o755)
    return binary


def fresh(atlas):
    atlas._addons_cache = None
    return atlas.atlas_addons()


def test_a_working_binary(claude, atlas):
    args_file = claude / "args.txt"
    report = claude / "report.json"
    report.write_text(json.dumps(REPORT))
    fake_binary(claude, f'printf "%s\\n" "$@" > "{args_file}"\ncat "{report}"')
    got = fresh(atlas)
    check("available", got["available"], True)
    check("rows passed through", got["addons"], REPORT["addons"])
    check("config passed through", got["config"], REPORT["config"])
    check("registry version", got["registry_version"], 1)
    check("no warning", got["warning"], None)
    check("argv", args_file.read_text().split(),
          ["--config", str(claude / "engram.yaml"), "addons", "list", "--json"])

    # Cached: a broken binary is not asked again within the TTL.
    fake_binary(claude, "exit 3")
    check("cached", atlas.atlas_addons()["available"], True)


def test_the_degrade_paths(claude, atlas):
    (claude / "rust" / "engram-app").unlink()
    got = fresh(atlas)
    check("missing: unavailable", got["available"], False)
    check("missing: says re-run install", "re-run install.sh" in got["warning"], True)
    check("missing: empty rows", got["addons"], [])

    fake_binary(claude, "echo 'error: unrecognized subcommand addons' >&2\nexit 2")
    got = fresh(atlas)
    check("old binary: unavailable", got["available"], False)
    check("old binary: exit code", "exit 2" in got["warning"], True)
    check("old binary: stderr", "unrecognized subcommand" in got["warning"], True)

    fake_binary(claude, "echo '{\"addons\": 1}'")
    check("not a report: unavailable", fresh(atlas)["available"], False)

    fake_binary(claude, "echo 'not json'")
    check("not json: unavailable", fresh(atlas)["available"], False)


def built_engram_app():
    for profile in ("release", "debug"):
        candidate = ROOT / "target" / profile / "engram-app"
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    return None


def test_the_real_report_has_what_the_page_reads(claude):
    binary = built_engram_app()
    if binary is None:
        print("  (no target/*/engram-app built: the real-report contract check is skipped)")
        return
    done = subprocess.run([str(binary), "--config", str(claude / "engram.yaml"),
                           "addons", "list", "--json"], capture_output=True, text=True, timeout=30)
    check("real: exit", done.returncode, 0)
    report = json.loads(done.stdout)
    check("real: has rows", bool(report["addons"]), True)
    for row in report["addons"]:
        missing = ROW_FIELDS - set(row)
        check(f"real: {row.get('kind')}/{row.get('name')} fields", missing, set())
    check("real: config fields", CONFIG_FIELDS - set(report["config"]), set())


def main():
    with tempfile.TemporaryDirectory() as home:
        os.environ["HOME"] = home
        claude = Path(home) / ".claude"
        claude.mkdir()
        (claude / "engram.yaml").write_text("backend: claude\n")
        os.environ["ENGRAM_BIN"] = str(claude)
        os.environ["ENGRAM_CONFIG"] = str(claude / "engram.yaml")
        os.environ["ENGRAM_LOG_DIR"] = str(claude / "logs")
        atlas = load_atlas(claude)
        check("binary path", atlas._addons_binary(), claude / "rust" / "engram-app")
        test_a_working_binary(claude, atlas)
        test_the_degrade_paths(claude, atlas)
        test_the_real_report_has_what_the_page_reads(claude)

    if FAILURES:
        print("FAIL test_atlas_addons")
        for line in FAILURES:
            print("  -", line)
        return 1
    print("PASS test_atlas_addons")
    return 0


if __name__ == "__main__":
    sys.exit(main())
