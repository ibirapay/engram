#!/usr/bin/env python3
"""The docs of the wiki add-on say what the code does.

Prose cannot be type-checked, so this pins the facts a reader acts on to the source
that makes them true, and fails when either moves alone:

  * the operator-facing strings the docs quote (the installer's refusal, the daemon's
    missing-indexer and refusal lines, the wiki-off tool error, the path refusal, the two
    `memory_recall` descriptions) are in the docs AND in the source;
  * the mode words, the capability names and the registry row named in the docs are the
    shared fixture's and the registry's;
  * `engram.yaml.example` ships `wiki: auto` under `addons:` and documents the switch;
  * the CI portability job asserts the wiki row, `config.wiki == null` for a missing
    config, and compares the real binary with engram_addons.py on `addons: {wiki: on}`;
  * the CHANGELOG records the reversal of 53fada3 / 21770b2 as opt-in and the behaviour
    changes (the --silverbullet refusal, the missing-indexer failure, the redaction);
  * no doc still says the MCP tools "follow in a later change".
"""
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FAILURES = []


def read(*parts):
    return (ROOT.joinpath(*parts)).read_text()


def flat(text):
    """Whitespace folded, so a string wrapped across lines in prose or in a Rust
    literal (`\\` continuations) still compares equal."""
    text = re.sub(r'"\s*\n\s*"', "", text)
    text = re.sub(r"\\\n\s*", "", text)
    return " ".join(text.split())


def check_true(label, condition, detail=""):
    if not condition:
        FAILURES.append(f"{label} {detail}".strip())


def main():
    config = flat(read("CONFIG.md"))
    arch = flat(read("ARCHITECTURE.md"))
    changelog = flat(read("CHANGELOG.md"))
    example = read("engram.yaml.example")
    ci = read(".github", "workflows", "ci.yml")
    fixture = json.loads(read("tests", "fixtures", "addon_aliases.json"))

    install = flat(read("install.sh"))
    daemon = flat(read("daemon", "engram-daemon.py"))
    mcp = flat(read("crates", "engram-app", "src", "bin", "engram-mcp.rs"))
    hybrid = flat(read("crates", "engram-hybrid", "src", "lib.rs"))
    tenant = flat(read("crates", "engram-tenant", "src", "lib.rs"))
    indexer = flat(read("crates", "engram-app", "src", "bin", "engram-wiki-index.rs"))

    # -- operator-facing strings: in the docs and in the source ----------------------
    quoted = [
        ("the installer's refusal",
         "--silverbullet, but the wiki add-on is off (<reason>). Nothing was installed or changed.",
         "--silverbullet, but the wiki add-on is off ($(wiki_why_off)). Nothing was installed or changed.",
         install),
        ("the daemon's refusal line",
         "wiki: engram-wiki-index refused <tenant>, which the daemon read as on: <reason>",
         "wiki: engram-wiki-index refused %s, which the daemon read as on: %s",
         daemon),
        ("the daemon's missing-indexer hint", "run `install.sh`", "run install.sh", daemon),
        ("the wiki-off tool error", "wiki_search is not available: ...",
         "is not available: ", mcp),
        ("the secret-path refusal",
         "the path looks like it contains a secret; choose a path without credentials or "
         "long token-like strings",
         "the path looks like it contains a secret; choose a path without credentials or "
         "long token-like strings",
         hybrid),
        ("the graphiti memory_recall description",
         "Primary memory recall. Uses the configured graph backend; Graphiti compatibility "
         "preserves Graphiti ordering exactly.",
         "Primary memory recall. Uses the configured graph backend; Graphiti compatibility "
         "preserves Graphiti ordering exactly.",
         mcp),
        ("the default memory_recall description",
         "Primary memory recall: keyword index, vector search and the SQLite graph, fused.",
         "Primary memory recall: keyword index, vector search and the SQLite graph, fused.",
         mcp),
    ]
    for label, in_docs, in_source, source in quoted:
        check_true(f"CONFIG.md quotes {label}", in_docs in config, f"({in_docs!r})")
        check_true(f"the source has {label}", in_source in source, f"({in_source!r})")
    check_true("the installer's end-of-run line is in install.sh",
               "wiki: on for $(wc -w" in install and "wiki: off ($(wiki_why_off))" in install)
    check_true("CONFIG.md quotes the installer's end-of-run lines",
               "wiki: on for N tenant(s): <names>" in config
               and "wiki: off (<reason>)" in config)
    check_true("the indexer exit code the docs name is 4",
               "const EXIT_WIKI_OFF: u8 = 4;" in indexer and "exits **4**" in config)
    check_true("the indexer runs the gate the docs name", "wiki_gate(&config)" in indexer)
    for variant in ("the wiki is switched off (addons.wiki: false in engram.yaml)",):
        check_true("the gate's disabled reason is in the tenant crate", variant in tenant)

    # -- the shared fixture: words, capabilities, the row ---------------------------
    for word in ("auto", "true", "false"):
        check_true(f"CONFIG.md names the mode {word}", f"`{word}`" in config)
    for spelling in ("yes", "on", "no", "off"):
        check_true(f"CONFIG.md names the word {spelling}", f"`{spelling}`" in config)
    footprint = fixture["wiki_footprint"]
    for capability in footprint["capabilities"]:
        check_true(f"CONFIG.md names the capability {capability}", capability in config)
        check_true(f"ARCHITECTURE.md names the capability {capability}", capability in arch)
    check_true("CONFIG.md names the wiki row", "`wiki/vault`" in config)
    check_true("CONFIG.md names the indexer binary", footprint["binary"] in config)

    # -- engram.yaml.example ---------------------------------------------------------
    block = re.search(r"^addons:\n((?:[ \t]+.*\n|\n)+)", example, re.M)
    check_true("the example has an addons: block", block is not None)
    if block:
        check_true("the example's addons block selects wiki: auto",
                   re.search(r"^  wiki: auto\s*$", block.group(1), re.M) is not None)
    check_true("the example documents addons.wiki",
               "addons.wiki is the wiki add-on's switch" in example)
    check_true("the example's engram-rust note says where the wiki tools appear",
               "where the wiki is on for the tenant (addons.wiki" in example)

    # -- CI --------------------------------------------------------------------------
    check_true("CI asserts the wiki row compiled true",
               'r["kind"] == "wiki"' in ci and 'wiki[0]["compiled"] is True' in ci)
    check_true("CI asserts config.wiki is null for a missing config",
               'doc["config"]["wiki"] is None' in ci)
    check_true("CI compares the binary with engram_addons.py on addons.wiki: on",
               "for value in on off yes no auto true false" in ci
               and "a.wiki_raw(cfg)" in ci and "a.wiki_mode(cfg)" in ci)

    # -- CHANGELOG -------------------------------------------------------------------
    for needle in ("`21770b2` (merged as `53fada3`)", "reversed as an opt-in",
                   "exactly the two 1.9.2 tools, byte for byte",
                   "`--silverbullet` while the wiki is off exits 2",
                   "silent skip and is now a failed task",
                   "**Redaction (behaviour change).**"):
        check_true(f"CHANGELOG says {needle!r}", needle in changelog)

    # -- stale claims ----------------------------------------------------------------
    check_true("no doc says the MCP tools follow in a later change",
               "follow in a later change" not in config
               and "follow in a later change" not in arch
               and "follow in a later change" not in changelog)

    if FAILURES:
        print("FAIL")
        for failure in FAILURES:
            print(" -", failure)
        return 1
    print("ok — the wiki docs match the code they quote")
    return 0


if __name__ == "__main__":
    sys.exit(main())
