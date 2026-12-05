#!/usr/bin/env python3
"""`addons.observe` as the Python side reads it (bin/engram_addons.py).

tests/fixtures/observe_cases.json is the table crates/engram-config reads too
(Config::observe_selection / observe_problem), so the two parsers cannot drift.
Covers the fixture rows, the names the Python registry mirror knows, and the
degenerate configs (nothing raises, nothing is on).
"""
import json
import sys
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "bin"))
import engram_addons as addons  # noqa: E402

FIXTURE = json.loads((ROOT / "tests" / "fixtures" / "observe_cases.json").read_text())
FAILURES = []


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


def test_fixture_rows():
    cases = FIXTURE["cases"]
    check("enough rows", len(cases) >= 20, True)
    for case in cases:
        name = case["name"]
        cfg = yaml.safe_load(case["yaml"]) or {}
        check(f"{name}: loads", addons.config_error(cfg), None)
        enabled, unknown, source = addons.observe_selection(cfg)
        check(f"{name}: enabled", enabled, case["expected_enabled"])
        check(f"{name}: unknown", unknown, case["expected_unknown"])
        check(f"{name}: source", source, case["expected_source"])
        check(f"{name}: problem", addons.observe_problem(cfg), case["expected_problem"])
        for each in addons.OBSERVE_ADDONS:
            check(f"{name}: observe_enabled {each}", addons.observe_enabled(cfg, each),
                  each in case["expected_enabled"])


def test_the_registry_mirror():
    check("names", addons.OBSERVE_ADDONS, ("log", "prometheus"))


def test_degenerate_configs():
    for cfg in ({}, None, {"addons": None}, {"addons": "x"}, {"addons": {"observe": None}},
                {"addons": []}, {"addons": {"observe": ""}}):
        check(f"degenerate {cfg!r}", addons.observe_selection(cfg)[0], [])
        check(f"degenerate {cfg!r} problem", addons.observe_problem(cfg), None)
        check(f"degenerate {cfg!r} enabled", addons.observe_enabled(cfg, "log"), False)
    # A config Rust cannot load reports its own error, not an observe problem.
    check("unloadable", addons.observe_problem({"addons": "x"}), None)


def main():
    test_fixture_rows()
    test_the_registry_mirror()
    test_degenerate_configs()
    if FAILURES:
        print("FAIL test_observe_config")
        for line in FAILURES:
            print("  -", line)
        return 1
    print("PASS test_observe_config")
    return 0


if __name__ == "__main__":
    sys.exit(main())
