#!/usr/bin/env python3
"""The engram.env CLAUDE_MEMORY_SLUG pin is read three ways: bash `source`
(memory_lib.sh), Python engram_tenant.pinned_slug() and Rust engram_paths. They
must agree. tests/fixtures/engram_env_pins.json is the shared table: this test
checks the Python reader against it AND real bash against it (every row that is
not marked unsupported); the Rust reader runs the same table in
crates/engram-paths.
"""
import contextlib
import importlib.util
import io
import json
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CASES = json.loads((ROOT / "tests" / "fixtures" / "engram_env_pins.json").read_text())["cases"]

spec = importlib.util.spec_from_file_location("engram_tenant", ROOT / "bin" / "engram_tenant.py")
tenant = importlib.util.module_from_spec(spec)
spec.loader.exec_module(tenant)


def test_table_is_sane():
    names = [c["name"] for c in CASES]
    assert len(names) == len(set(names)), "duplicate case names"
    assert len(CASES) >= 20
    assert any(c["unsupported"] for c in CASES) and any(not c["unsupported"] for c in CASES)
    reserved = {c["reserved"] for c in CASES if c.get("reserved")}
    assert reserved == {"abort", "posix"}, reserved
    for name in ("UID", "EUID", "PPID", "SHELLOPTS", "BASHOPTS", "BASH_VERSINFO", "POSIXLY_CORRECT"):
        assert any(c.get("reserved") and f"{name}=" in c["env"] for c in CASES), name
    for c in CASES:
        assert c["unsupported"] is False or c["expected"] is None, c["name"]


def test_python_parser_matches_table():
    for c in CASES:
        slug, problem = tenant.parse_env_pin(c["env"])
        assert slug == c["expected"], (c["name"], slug, c["expected"])
        assert bool(problem) == c["unsupported"], (c["name"], problem)
        assert not (slug and problem), c["name"]
        if c.get("reserved"):
            assert c["unsupported"] and "shell-reserved" in problem, (c["name"], problem)
            assert problem.endswith(tenant.RESERVED_WHY), (c["name"], problem)


def test_pinned_slug_reads_the_file_and_warns_once_on_unsupported():
    with tempfile.TemporaryDirectory() as d:
        (Path(d) / "engram.env").write_text("export CLAUDE_MEMORY_SLUG=-pin   # my pin\n")
        assert tenant.pinned_slug(d) == "-pin"
        (Path(d) / "engram.env").write_text("CLAUDE_MEMORY_SLUG=-a\nCLAUDE_MEMORY_SLUG=$(false)\n")
        tenant._pin_warned = False
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            assert tenant.pinned_slug(d) is None
            assert tenant.pinned_slug(d) is None
        assert err.getvalue().count("CLAUDE_MEMORY_SLUG") == 1, err.getvalue()
        assert "treated as no pin" in err.getvalue()
        # a supported file stays silent
        (Path(d) / "engram.env").write_text("CLAUDE_MEMORY_SLUG='-ok'\n")
        tenant._pin_warned = False
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            assert tenant.pinned_slug(d) == "-ok"
        assert err.getvalue() == ""
        # missing file: no pin, silent
        assert tenant.pinned_slug(Path(d) / "nope") is None


def test_non_utf8_env_file_is_no_pin_with_one_warning():
    with tempfile.TemporaryDirectory() as d:
        (Path(d) / "engram.env").write_bytes(b"CLAUDE_MEMORY_SLUG=-pin\n# caf\xe9\n")
        tenant._pin_warned = False
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            assert tenant.pinned_slug(d) is None
            assert tenant.pinned_slug(d) is None
        assert err.getvalue().count("CLAUDE_MEMORY_SLUG") == 1, err.getvalue()
        assert "not UTF-8" in err.getvalue()
        assert "treated as no pin" in err.getvalue()


def test_real_bash_agrees_with_the_table():
    bash = shutil.which("bash")
    if not bash:
        print("skip — bash not installed")
        return
    with tempfile.TemporaryDirectory() as d:
        env_file = Path(d) / "engram.env"
        for c in CASES:
            if c["unsupported"]:
                continue
            env_file.write_bytes(c["env"].encode())
            out = subprocess.run(
                [bash, "-c", 'unset CLAUDE_MEMORY_SLUG; source "$1" 2>/dev/null; printf %s "${CLAUDE_MEMORY_SLUG-}"',
                 "bash", str(env_file)],
                capture_output=True, text=True, check=True, env={"PATH": "/usr/bin:/bin"},
            ).stdout
            assert out == (c["expected"] or ""), (c["name"], out, c["expected"])


# What a sourcing shell does with the file, under the strictness install.sh and the pipeline run
# with (`set -euo pipefail`): the exit status, whether POSIX mode ended up on, and the pin.
_PROBE = (
    'unset CLAUDE_MEMORY_SLUG; set -euo pipefail; source "$1" 2>/dev/null; '
    'if shopt -oq posix; then echo POSIX >&2; fi; printf %s "${CLAUDE_MEMORY_SLUG-}"'
)


def _source_strict(bash, env_file):
    return subprocess.run(
        [bash, "-c", _PROBE, "bash", str(env_file)],
        capture_output=True, text=True, env={"PATH": "/usr/bin:/bin"},
    )


def test_real_bash_under_set_e_accepts_every_supported_row():
    bash = shutil.which("bash")
    if not bash:
        print("skip — bash not installed")
        return
    with tempfile.TemporaryDirectory() as d:
        env_file = Path(d) / "engram.env"
        for c in CASES:
            if c["unsupported"]:
                continue
            env_file.write_bytes(c["env"].encode())
            r = _source_strict(bash, env_file)
            assert r.returncode == 0, (c["name"], r.returncode, r.stderr)
            assert r.stdout == (c["expected"] or ""), (c["name"], r.stdout, c["expected"])
            assert "POSIX" not in r.stderr, (c["name"], "POSIX mode on")


def test_real_bash_shows_why_the_reserved_rows_are_refused():
    bash = shutil.which("bash")
    if not bash:
        print("skip — bash not installed")
        return
    with tempfile.TemporaryDirectory() as d:
        env_file = Path(d) / "engram.env"
        for c in CASES:
            kind = c.get("reserved")
            if not kind:
                continue
            env_file.write_bytes(c["env"].encode())
            r = _source_strict(bash, env_file)
            if kind == "abort":
                assert r.returncode != 0, (c["name"], "bash did not abort under set -e")
            else:
                assert kind == "posix", c["name"]
                assert r.returncode == 0 and "POSIX" in r.stderr, (c["name"], r.returncode, r.stderr)


def test_reserved_assignment_makes_pinned_slug_ignore_the_file_with_one_warning():
    with tempfile.TemporaryDirectory() as d:
        (Path(d) / "engram.env").write_text("CLAUDE_MEMORY_SLUG=-pin\nUID=0\n")
        tenant._pin_warned = False
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            assert tenant.pinned_slug(d) is None
        assert "shell-reserved variable" in err.getvalue() and "line 2" in err.getvalue(), err.getvalue()


if __name__ == "__main__":
    for name, fn in list(globals().items()):
        if name.startswith("test_") and callable(fn):
            fn()
    print(f"ok — engram.env pin parsing: {len(CASES)} shared cases (Python + real bash)")
