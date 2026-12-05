#!/usr/bin/env python3
"""The rerank add-on selection as the Python side reads it (bin/engram_addons.py).

tests/fixtures/addon_rerank.json is the table the Rust tests read too
(crates/engram-addons, crates/engram-config `Config::rerank_selection`): the words,
the canonical `raw`, the source and the problem text must be identical on both sides.
Also pins that the Python registry mirror and the Atlas page know the kind.
"""
import importlib.util
import json
import sys
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parent.parent
FIXTURE = json.loads((ROOT / "tests" / "fixtures" / "addon_rerank.json").read_text())
FAILURES = []


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


spec = importlib.util.spec_from_file_location("engram_addons_rerank_test",
                                              ROOT / "bin" / "engram_addons.py")
addons = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = addons
spec.loader.exec_module(addons)


def test_table_matches_the_fixture():
    table = FIXTURE["rerank_addons"]
    check("names", list(addons.RERANK_ADDONS), table["names"])
    check("default", addons.RERANK_DEFAULT, table["default"])


def test_cases_match_the_fixture():
    cases = FIXTURE["cases"]
    assert len(cases) >= 15, len(cases)
    for case in cases:
        name = case["name"]
        cfg = yaml.safe_load(case["yaml"]) or {}
        check(f"{name}: loads", addons.config_error(cfg), None)
        check(f"{name}: raw", addons.rerank_raw(cfg), case["expected_raw"])
        check(f"{name}: addon", addons.rerank_addon(cfg), case["expected_addon"])
        check(f"{name}: source", addons.rerank_source(cfg), case["expected_source"])
        check(f"{name}: problem", addons.rerank_problem(cfg), case["expected_problem"])


def test_degenerate_configs():
    for cfg in ({}, None, {"addons": None}, {"addons": "x"}, {"addons": {"rerank": None}},
                {"addons": {"rerank": ""}}, {"rerank": "x"}):
        check(f"degenerate {cfg!r} raw", addons.rerank_raw(cfg), "none")
        check(f"degenerate {cfg!r} addon", addons.rerank_addon(cfg), "none")
        check(f"degenerate {cfg!r} problem", addons.rerank_problem(cfg), None)
    # a float is not an add-on, and nothing raises
    check("float", addons.rerank_addon({"addons": {"rerank": 1.5}}), None)
    check("float raw", addons.rerank_raw({"addons": {"rerank": 1.5}}), "1.5")
    # llama_cpp with a non-string url has no url
    check("non-string url", addons.rerank_problem(
        {"addons": {"rerank": "llama_cpp"}, "rerank": {"url": 3}}) is not None, True)


def test_atlas_page_lists_the_kind():
    jsx = (ROOT / "atlas" / "src" / "main.jsx").read_text()
    check("ADDON_KINDS has rerank", '["rerank",' in jsx, True)


def main():
    test_table_matches_the_fixture()
    test_cases_match_the_fixture()
    test_degenerate_configs()
    test_atlas_page_lists_the_kind()
    if FAILURES:
        print("FAIL test_addons_rerank")
        for line in FAILURES:
            print("  -", line)
        return 1
    print("PASS test_addons_rerank")
    return 0


if __name__ == "__main__":
    sys.exit(main())
