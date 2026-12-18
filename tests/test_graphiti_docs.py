#!/usr/bin/env python3
"""The docs of the graphiti add-on say what the code does.

Prose cannot be type-checked, so this pins the facts that a reader acts on to the
source that makes them true, and fails when either moves alone:

  * the operator-facing strings the docs quote (the fast-path refusal, the full-recall
    failure, the daemon's missing-footprint line, the native-sync refusal, the hint tail)
    are in the docs AND in the source;
  * every capability name, the footprint (feature, venv dir, requirements, compose file,
    service key) and the contract version from the shared fixture are in CONFIG.md;
  * the install flags, environment variables and hard stops the docs name exist in
    install.sh;
  * ruling D1: the docs describe `export` and `reconcile` as restored and gated on
    graphiti, and the daemon still has both tasks;
  * the doc links and anchors that point at the new sections resolve;
  * no doc still says the graphiti add-on is unconditionally not built in.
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


def slug(heading):
    """GitHub's anchor for a heading."""
    text = heading.strip().lstrip("#").strip().lower()
    text = re.sub(r"[^\w\- ]", "", text)
    return text.replace(" ", "-")


def anchors(markdown):
    return {slug(line) for line in markdown.splitlines() if line.startswith("#")}


def main():
    config = read("CONFIG.md")
    arch = read("ARCHITECTURE.md")
    readme = read("README.md")
    changelog = read("CHANGELOG.md")
    example = read("engram.yaml.example")
    config_f, arch_f, readme_f, change_f = map(flat, (config, arch, readme, changelog))

    # -- operator-facing strings: in the docs and in the source ---------------------
    hybrid = flat(read("crates", "engram-hybrid", "src", "lib.rs"))
    hybrid_graphiti = flat(read("crates", "engram-hybrid", "src", "graphiti.rs"))
    sync_bin = flat(read("crates", "engram-app", "src", "bin", "engram-native-graph-sync.rs"))
    daemon = flat(read("daemon", "engram-daemon.py"))
    graph_lib = flat(read("crates", "engram-graph", "src", "lib.rs"))
    quoted = [
        ("the fast-path refusal",
         "fast: the graphiti add-on scopes by tenant only; untenanted, its facts serve only the pinned store",
         [hybrid], [config_f]),
        ("the full-recall failure", "Graphiti recall is unavailable:", [hybrid], [config_f]),
        ("the disabled legs", "disabled: the graphiti add-on returns Graphiti's own ordering",
         [hybrid], [config_f]),
        ("the missing venv", "the add-on venv is missing", [hybrid_graphiti], [config_f]),
        ("the native-sync refusal",
         "is not written by this tool; its writer is graph/graph_sync.py", [sync_bin], [config_f]),
        ("the daemon's footprint line",
         "graph: addons.graph selects graphiti, but its Python footprint is not installed here",
         [daemon], [config_f]),
        ("the hint tail",
         "to keep Graphiti, rebuild with the `graphiti` feature (install.sh does this when addons.graph selects it)",
         [graph_lib], [config_f, change_f]),
        ("the empty-password refusal",
         "no Neo4j password (set NEO4J_PASSWORD or <graph dir>/.env)",
         [flat(read("crates", "engram-graph", "src", "graphiti.rs"))], [config_f]),
    ]
    for label, text, sources, docs in quoted:
        for source in sources:
            check_true(f"{label} is in the source:", text in source, repr(text))
        for doc in docs:
            # the docs wrap a quoted line over several `<...>`-free lines; compare on the
            # prefix that never contains a path placeholder split by wrapping
            check_true(f"{label} is in the docs:", text in doc, repr(text))

    # -- capabilities, footprint and contract come from the fixture ------------------
    fixture = json.loads(read("tests", "fixtures", "addon_aliases.json"))
    footprint = fixture["graphiti_footprint"]
    names = re.findall(r'Capability::\w+ => "([^"]+)"', read("crates", "engram-addons", "src", "lib.rs"))
    check_true("the registry names its capabilities", len(names) >= 12, repr(names))
    for name in names:
        check_true(f"capability `{name}` is in CONFIG.md", f"`{name}`" in config)
        check_true(f"capability `{name}` is in ARCHITECTURE.md", f"`{name}`" in arch)
    for key in ("venv_dir", "requirements", "compose_file"):
        check_true(f"footprint {key} ({footprint[key]}) is in CONFIG.md", footprint[key] in config)
    check_true("the footprint feature is in CONFIG.md", f"`{footprint['feature']}`" in config)
    check_true("the footprint service key is in CONFIG.md", footprint["service"]["config_key"] in config)
    check_true("the contract version is in CONFIG.md",
               f'"contract": {fixture["graph_contract_version"]}' in config)

    # -- install flags, variables and stops exist in install.sh ----------------------
    install = read("install.sh")
    for needle in ("--graph-addon", "ENGRAM_GRAPH_ADDON", "--no-start-services", "ENGRAM_RUST_BUILD",
                   "ENGRAM_GRAPH_PYTHON", "uv pip install", "uv venv --python 3.12"):
        check_true(f"install.sh has `{needle}`", needle in install)
    for needle in ("--graph-addon", "ENGRAM_GRAPH_ADDON", "uv pip install", "--no-start-services",
                   "ENGRAM_GRAPH_PYTHON", "uv venv --python 3.12"):
        check_true(f"CONFIG.md names `{needle}`", needle in config)
    # neo4j is buildable now: the docs show its flag, and no doc says it cannot be built
    check_true("CONFIG.md and the example show --graph-addon neo4j",
               "./install.sh --graph-addon neo4j" in config_f and "--graph-addon neo4j" in example)
    check_true("no doc says the neo4j add-on cannot be built",
               "cannot be built from this engram yet" not in config_f
               and "Not built in." not in example)
    check_true("the README shows the flag", "--graph-addon graphiti" in readme)
    check_true("the example config names the flag", "--graph-addon graphiti" in example)
    check_true("every doc says an existing engram.yaml is never edited",
               all(re.search(r"never edit|never edits|never edited", flat(d)) for d in (config, readme)))

    # -- D1: export and reconcile are restored and gated on graphiti -----------------
    for task in ("task_export", "task_reconcile"):
        check_true(f"the daemon has {task}", f"def {task}(" in read("daemon", "engram-daemon.py"))
    graph_sync = read("graph", "graph_sync.py")
    for flag in ("--export", "--reconcile", "--all"):
        check_true(f"graph_sync.py still has {flag}", f'"{flag}"' in graph_sync)
    for label, doc in (("CONFIG.md", config_f), ("ARCHITECTURE.md", arch_f), ("CHANGELOG.md", change_f)):
        check_true(f"{label} describes export and reconcile",
                   "export" in doc and "reconcile" in doc)
        check_true(f"{label} gates them on graphiti (permanent skip otherwise)",
                   "permanent skip" in doc)
        check_true(f"{label} does not say they are dropped",
                   not re.search(r"(export|reconcile)[^.]{0,60}(is|are) (not restored|dropped|removed)", doc))
    check_true("CONFIG.md names the export and reconcile commands",
               "graph_sync.py --export --verify" in config and "graph_sync.py --reconcile" in config)

    # -- links and anchors ------------------------------------------------------------
    check_true("CONFIG.md has the graphiti section", "the-graphiti-add-on" in anchors(config))
    check_true("ARCHITECTURE.md has the graphiti section",
               "4a-bis-the-graphiti-add-on-cargo-feature-graphiti" in anchors(arch))
    for doc_name, text in (("README.md", readme), ("CONFIG.md", config), ("ARCHITECTURE.md", arch)):
        for target, anchor in re.findall(r"\]\((CONFIG\.md|ARCHITECTURE\.md)#([^)]+)\)", text):
            check_true(f"{doc_name} links to {target}#{anchor}",
                       anchor in anchors(read(target)), "(no such heading)")

    # -- stale claims -----------------------------------------------------------------
    for label, doc in (("CONFIG.md", config_f), ("README.md", readme_f), ("ARCHITECTURE.md", arch_f),
                       ("engram.yaml.example", flat(example))):
        check_true(f"{label} no longer calls sqlite the only graph add-on built in today",
                   "only graph add-on built in today" not in doc
                   and "only graph add-on built into this engram today" not in doc)
    check_true("CONFIG.md no longer says the neo4j_* keys are read only by the copy tool",
               "read only by that command" not in config_f)
    check_true("README says Atlas, the API and the TUI read the graph through engram-graph-query",
               "Atlas graph views read `graph.db`" not in readme_f
               and "through `engram-graph-query`" in readme_f)
    check_true("CONFIG.md and ARCHITECTURE.md no longer say Atlas and the API read graph.db",
               "Atlas and `engram_api.py` read `graph.db`" not in config_f
               and "Atlas and\n  `engram_api.py` still read `graph.db`" not in arch_f
               and "still read `graph.db`" not in arch_f)

    if FAILURES:
        print("FAIL")
        for failure in FAILURES:
            print(" -", failure)
        return 1
    print("ok — the graphiti docs match the code they quote")
    return 0


if __name__ == "__main__":
    sys.exit(main())
