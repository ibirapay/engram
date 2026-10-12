#!/usr/bin/env python3
"""Two daemon chores that used to be nobody's job.

1. Log rotation: the plain-text logs grew forever (daemon.log reached 13 MB).
   The `logs` task rotates any *.log over the size limit into gzipped
   generations, drops the oldest beyond `keep`, and leaves small logs alone.
2. Graph refresh: graph_sync only inserts NEW memories and merely REPORTS edited
   ones, so the graph served stale content indefinitely. When it reports
   changes, the graph task must run graph_maint --refresh-changed --apply for
   that same tenant/store and then insert again — and must not when it doesn't.
"""
import gzip
import importlib.util
import os
import sys
import tempfile
import types
from pathlib import Path


def _load(conf):
    sys.modules["memory_ai"] = types.ModuleType("memory_ai")
    sys.modules["memory_ai"].load = lambda: conf
    sys.modules["memory_ai"].local_enabled = lambda c: True
    sys.modules["memory_ai"].vector_enabled = lambda c: True
    spec = importlib.util.spec_from_file_location(
        "engd_upkeep", Path(__file__).resolve().parent.parent / "daemon" / "engram-daemon.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def test_log_rotation():
    with tempfile.TemporaryDirectory() as d:
        os.environ["ENGRAM_DAEMON_STATE"] = str(Path(d) / "state.json")
        m = _load({"logs": {"max_mb": 0.001, "keep": 2}})   # ~1 KB limit
        m.LOG_DIR = Path(d)
        big, small = Path(d) / "pipeline.log", Path(d) / "quiet.log"
        for generation in (b"first", b"second", b"third"):
            big.write_bytes(generation * 400)
            small.write_bytes(b"tiny")
            assert m.task_logs() is True
        assert gzip.open(f"{big}.1.gz").read().startswith(b"third"), "newest generation is .1"
        assert gzip.open(f"{big}.2.gz").read().startswith(b"second")
        assert not Path(f"{big}.3.gz").exists(), "generations beyond keep must be dropped"
        assert not Path(f"{big}.1").exists(), "the uncompressed staging copy must be removed"
        assert small.read_bytes() == b"tiny" and not Path(f"{small}.1.gz").exists(), \
            "a log under the limit must be left alone"
    print("ok — log rotation: gzipped generations, bounded, small logs untouched")


def test_graph_refresh_runs_only_on_reported_changes():
    with tempfile.TemporaryDirectory() as d:
        os.environ["ENGRAM_DAEMON_STATE"] = str(Path(d) / "state.json")
        m = _load({})
        m.LOG_DIR = Path(d)
        calls = []

        def fake(printed):
            def run(cmd, timeout=3600, output=None):
                calls.append(cmd)
                if output is not None and len(calls) == 1:
                    output.append(printed)
                return 0
            return run

        m._run = fake("[sync] 4 changed memory(ies) — run `graph_maint.py ...`: a.md\n")
        assert m._graph_sync_store("homelab", "-root") is True
        scripts = [Path(str(c[1])).name for c in calls]
        assert scripts == ["graph_sync.py", "graph_maint.py", "graph_sync.py"], scripts
        refresh = calls[1]
        assert "--refresh-changed" in refresh and "--apply" in refresh
        assert refresh[refresh.index("--slug") + 1] == "-root"
        assert refresh[refresh.index("--tenant") + 1] == "homelab", "refresh must stay in the tenant"

        calls.clear()
        m._run = fake("[sync] no new memories to insert\n")
        assert m._graph_sync_store("homelab", "-root") is True
        assert len(calls) == 1, "no reported change -> no refresh, no second insert"
    print("ok — graph task refreshes edited memories, scoped to the store's tenant")


if __name__ == "__main__":
    test_log_rotation()
    test_graph_refresh_runs_only_on_reported_changes()
