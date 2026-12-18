#!/usr/bin/env python3
"""Daemon upkeep chore that used to be nobody's job: log rotation.

The plain-text logs grew forever (daemon.log reached 13 MB). The `logs` task
rotates any *.log over the size limit into gzipped generations, drops the
oldest beyond `keep`, and leaves small logs alone.

(The Graphiti graph-refresh test lived here too; that path is dropped with the
Graphiti stack and returns with its gated add-on.)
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


def test_logs_task_is_scheduled():
    """A task that is defined but absent from ORDER / TASKS / DEFAULT_INTERVALS never runs."""
    with tempfile.TemporaryDirectory() as d:
        os.environ["ENGRAM_DAEMON_STATE"] = str(Path(d) / "state.json")
        m = _load({})
        assert "logs" in m.ORDER, "logs must be in the daemon's ORDER"
        assert m.TASKS.get("logs") is m.task_logs, "logs must be wired to task_logs in TASKS"
        assert m.DEFAULT_INTERVALS.get("logs") == 79200, m.DEFAULT_INTERVALS.get("logs")
        assert set(m.ORDER) == set(m.TASKS), "ORDER and TASKS must list the same tasks"
    print("ok — the logs task is scheduled (ORDER, TASKS, DEFAULT_INTERVALS=79200)")


def test_daemon_slug_uses_shared_pin_helper_with_unchanged_precedence():
    """The daemon's memory_slug() reads the engram.env pin through engram_tenant.pinned_slug()
    (shared with Codex harvest) and keeps its precedence: env CLAUDE_MEMORY_SLUG > pin > $HOME."""
    saved = {k: os.environ.get(k) for k in ("ENGRAM_BIN", "CLAUDE_MEMORY_SLUG", "ENGRAM_DAEMON_STATE")}
    try:
        with tempfile.TemporaryDirectory() as d:
            os.environ["ENGRAM_BIN"] = str(Path(d) / "bin")
            os.environ["ENGRAM_DAEMON_STATE"] = str(Path(d) / "state.json")
            os.environ.pop("CLAUDE_MEMORY_SLUG", None)
            (Path(d) / "bin").mkdir()
            env_file = Path(d) / "bin" / "engram.env"
            m = _load({})
            home_slug = str(m.HOME).replace("/", "-")
            assert m.memory_slug() == home_slug, "no engram.env: the $HOME-derived slug"
            for text, want in (
                ("export CLAUDE_MEMORY_SLUG=-pin-a\n", "-pin-a"),
                ('CLAUDE_MEMORY_SLUG="-pin-b"\n', "-pin-b"),
                ("CLAUDE_MEMORY_SLUG='-pin-c'\n", "-pin-c"),
                ("  export   CLAUDE_MEMORY_SLUG=-pin-d  \n", "-pin-d"),
                ("# c\nOTHER=1\nexport CLAUDE_MEMORY_SLUG=-pin-e\n", "-pin-e"),
                ("export CLAUDE_MEMORY_SLUG=\nexport CLAUDE_MEMORY_SLUG=-pin-f\n", "-pin-f"),
                ("export CLAUDE_MEMORY_SLUG=\n", home_slug),
                ("OTHER=1\n", home_slug),
            ):
                env_file.write_text(text)
                assert m.memory_slug() == want, (text, m.memory_slug(), want)
            env_file.write_text("export CLAUDE_MEMORY_SLUG=-pin-a\n")
            os.environ["CLAUDE_MEMORY_SLUG"] = "  -from-env  "
            assert m.memory_slug() == "-from-env", "env beats the pin (stripped, as before)"
            os.environ["CLAUDE_MEMORY_SLUG"] = "   "
            assert m.memory_slug() == "-pin-a", "a blank env value is no env value"
            os.environ.pop("CLAUDE_MEMORY_SLUG")
            # the daemon really goes through the shared helper, and hands it its own engine dir
            calls = []
            m.engram_tenant.pinned_slug = lambda base=None: calls.append(base) or "-via-helper"
            assert m.memory_slug() == "-via-helper" and calls == [m.ENGRAM_BIN], calls
    finally:
        for k, v in saved.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v
    print("ok — daemon slug: env > engram.env pin > $HOME, via engram_tenant.pinned_slug")


if __name__ == "__main__":
    test_log_rotation()
    test_logs_task_is_scheduled()
    test_daemon_slug_uses_shared_pin_helper_with_unchanged_precedence()
