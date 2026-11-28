#!/usr/bin/env python3
"""graph/graph_sync.py runs its children under the graph venv's python, and ONLY that.

The orchestrator itself needs no graphiti, but memory_graph_insert.py, _export.py
and _reconcile.py do. It used to fall back to `sys.executable` when the venv was
missing, which only moved the failure into an ImportError inside the child, after
the (slow, LLM-backed) extraction had been paid for. Now:

  * ENGRAM_GRAPH_PYTHON, else <graph dir>/venv/bin/python;
  * a missing or non-executable interpreter is a clear stderr message and exit 2,
    for insert, export and reconcile alike, with no child spawned;
  * the check happens BEFORE extraction, and not at all for --status or an
    insert with nothing pending (so those still work on a box with no venv);
  * the child's argv[0] is exactly that interpreter, never sys.executable.

No graphiti, no Neo4j, no LLM: engram_llm.generate and subprocess.run are faked.
"""
import importlib.util
import io
import os
import contextlib
import stat
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FAILURES = []


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


def load():
    sys.path.insert(0, str(ROOT / "bin"))
    sys.path.insert(0, str(ROOT / "graph"))   # as when run as a script
    sys.modules.pop("graph_sync", None)
    sys.argv = ["graph_sync.py", "--slug", "-s"]
    spec = importlib.util.spec_from_file_location("graph_sync", ROOT / "graph" / "graph_sync.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def exit_code(fn):
    err = io.StringIO()
    try:
        with contextlib.redirect_stderr(err), contextlib.redirect_stdout(io.StringIO()):
            fn()
    except SystemExit as e:
        return e.code, err.getvalue()
    return None, err.getvalue()


def main():
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp).resolve()
        os.environ["HOME"] = str(tmp / "home")
        for var in ("ENGRAM_GRAPH_PYTHON", "ENGRAM_TENANT", "CLAUDE_MEMORY_SLUG"):
            os.environ.pop(var, None)
        gs = load()

        # 1. resolution order, and no fallback
        fake_venv = tmp / "venv" / "bin" / "python"
        fake_venv.parent.mkdir(parents=True)
        fake_venv.write_text("#!/bin/sh\n")
        fake_venv.chmod(fake_venv.stat().st_mode | stat.S_IXUSR)
        gs.HERE = tmp
        check("the venv beside the script", gs._graph_py(), str(fake_venv))
        override = tmp / "elsewhere-python"
        override.write_text("#!/bin/sh\n")
        override.chmod(0o755)
        os.environ["ENGRAM_GRAPH_PYTHON"] = str(override)
        check("ENGRAM_GRAPH_PYTHON wins", gs._graph_py(), str(override))

        os.environ["ENGRAM_GRAPH_PYTHON"] = str(tmp / "no-such-python")
        code, err = exit_code(gs._graph_py)
        check("a missing override exits 2", code, 2)
        check("the message names the interpreter", str(tmp / "no-such-python") in err, True)
        check("the message says what to do", "install.sh" in err, True)
        os.environ.pop("ENGRAM_GRAPH_PYTHON")

        fake_venv.chmod(0o644)
        code, _ = exit_code(gs._graph_py)
        check("a non-executable venv python exits 2", code, 2)
        fake_venv.chmod(0o755)
        fake_venv.unlink()
        code, _ = exit_code(gs._graph_py)
        check("a missing venv exits 2, with no sys.executable fallback", code, 2)
        check("the module no longer has an eager GRAPH_PY", hasattr(gs, "GRAPH_PY"), False)

        # 2. the children are spawned with that interpreter and no other
        fake_venv.write_text("#!/bin/sh\n")
        fake_venv.chmod(0o755)
        spawned = []

        class Done:
            returncode = 0

        gs.subprocess.run = lambda argv, **kw: (spawned.append(list(argv)), Done())[1]
        gs.cmd_export(verify=True)
        gs.cmd_reconcile()
        check("export runs under the venv python", spawned[0][0], str(fake_venv))
        check("export is the export script", spawned[0][1].endswith("memory_graph_export.py"), True)
        check("export --verify is passed through", spawned[0][2:], ["--verify"])
        check("reconcile runs under the venv python", spawned[1][0], str(fake_venv))
        check("reconcile is the reconcile script", spawned[1][1].endswith("memory_graph_reconcile.py"), True)
        check("never sys.executable", any(a[0] == sys.executable for a in spawned), False)

        # 3. insert: nothing pending needs no venv; pending work fails BEFORE extraction
        store = tmp / "store"
        store.mkdir()
        gs.EXTRACT_DIR = tmp / "extractions"
        gs.INSERT_STATE = tmp / "insert_state.json"
        gs.SYNC_STATE = tmp / "sync_state.json"
        gs.MEM_DIR = store
        fake_venv.unlink()
        out = io.StringIO()
        spawned.clear()
        with contextlib.redirect_stdout(out):
            gs.cmd_insert()
        check("nothing pending: no venv needed", "no new memories" in out.getvalue(), True)

        (store / "note.md").write_text("---\nname: n\n---\nbody\n")
        extracted = []
        gs.extract = lambda p: (extracted.append(p), {"entities": [], "edges": []})[1]
        code, err = exit_code(gs.cmd_insert)
        check("pending work without a venv exits 2", code, 2)
        check("...before any extraction was paid for", extracted, [])
        check("...and no child was spawned", spawned, [])

        # 4. with the venv, insert runs the insert child under it with the slug
        fake_venv.parent.mkdir(parents=True, exist_ok=True)
        fake_venv.write_text("#!/bin/sh\n")
        fake_venv.chmod(0o755)
        with contextlib.redirect_stdout(io.StringIO()):
            gs.cmd_insert()
        check("one insert child", len(spawned), 1)
        check("insert child under the venv python", spawned[0][0], str(fake_venv))
        check("insert child is memory_graph_insert.py", spawned[0][1].endswith("memory_graph_insert.py"), True)
        check("insert child gets the store slug", spawned[0][2:4], ["--slug", gs._SLUG])
        check("insert child gets --only <extracted>", spawned[0][-2:], ["--only", "note.md"])
        check("the file was extracted once", len(extracted), 1)

        # 5. --status needs no venv
        fake_venv.unlink()
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            gs.cmd_status()
        check("--status works without a venv", "store memories: 1" in out.getvalue(), True)

    if FAILURES:
        print("\n".join(FAILURES))
        sys.exit(1)
    print("ok — graph_sync runs its children under the graph venv python only, and fails early without it")


if __name__ == "__main__":
    main()
