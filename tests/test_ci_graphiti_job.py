#!/usr/bin/env python3
"""The opt-in CI workflow for the Graphiti live tests (.github/workflows/graphiti-live.yml).

Nothing here runs the workflow; it pins the properties that keep it safe and
meaningful, because a mistake in it is invisible until a PR touches graph/**:

  * opt-in only: workflow_dispatch plus pull requests on the Graphiti footprint, and
    NOT push or schedule (the main CI workflow must never grow a Neo4j dependency, and
    must never carry the live tests' opt-in variable);
  * the Neo4j service is the pinned image, published on 17474/17687, never on the
    host's 7474/7687, and the opt-in variables point at exactly those ports with the
    service's own password;
  * the add-on venv is built the installer's way (uv, the pinned requirements file);
  * the live steps run in an order that keeps the database state each one needs, and
    run the Rust tests by names that exist, through --ignored;
  * every non-glob path the trigger lists exists.
"""
import re
import sys
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parent.parent
WORKFLOW = ROOT / ".github" / "workflows" / "graphiti-live.yml"
FAILURES = []


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


def check_true(label, condition, detail=""):
    if not condition:
        FAILURES.append(f"{label} {detail}".strip())


def main():
    text = WORKFLOW.read_text()
    doc = yaml.safe_load(text)
    # YAML 1.1 reads the bare key `on` as the boolean True.
    triggers = doc.get("on", doc.get(True))
    check("triggers are workflow_dispatch and pull_request only", sorted(triggers), ["pull_request", "workflow_dispatch"])
    paths = triggers["pull_request"]["paths"]
    for needed in ("graph/**", "**/graphiti.rs", "daemon/**"):
        check_true(f"the trigger covers {needed}", needed in paths, repr(paths))
    for path in paths:
        if "*" not in path:
            check_true(f"trigger path {path} exists", (ROOT / path).exists())
    check("the permissions are read-only", doc.get("permissions"), {"contents": "read"})

    env = doc["env"]
    jobs = doc["jobs"]
    check("one job", list(jobs), ["graphiti-live"])
    job = jobs["graphiti-live"]
    check("the job's display name", job["name"], "graphiti (Neo4j service)")

    service = job["services"]["neo4j"]
    check("the pinned Neo4j image", service["image"], "neo4j:5.26-community")
    check("the service is published on 17474/17687 only", sorted(service["ports"]),
          ["17474:7474", "17687:7687"])
    user, _, password = service["env"]["NEO4J_AUTH"].partition("/")
    check("the service user", user, "neo4j")
    check("the opt-in password is the service's", env["ENGRAM_TEST_NEO4J_PASSWORD"], password)
    check("the opt-in HTTP endpoint is the published HTTP port",
          env["ENGRAM_TEST_NEO4J_HTTP"], "http://127.0.0.1:17474")
    check("the opt-in Bolt URI is the published Bolt port",
          env["ENGRAM_TEST_NEO4J_BOLT"], "bolt://127.0.0.1:17687")
    check("the opt-in user", env["ENGRAM_TEST_NEO4J_USER"], user)
    check_true("no step may re-point the opt-in at the default ports",
               not re.search(r"(127\.0\.0\.1|localhost|\[::1\]):(7474|7687)\b", text))

    steps = job["steps"]
    commands = [(step.get("name", ""), step.get("run", "")) for step in steps]
    joined = "\n".join(run for _, run in commands)

    check_true("the venv is built with uv from the pinned requirements",
               "uv venv" in joined and "uv pip install" in joined and "-r graph/requirements.txt" in joined)
    check_true("the venv python is exported for the live test",
               "GRAPH_PY=" in joined and '"$GRAPH_PY" tests/test_graphiti_live.py' in joined)
    check_true("the Python live test must not be allowed to skip silently", "'^skip'" in joined)

    rust_file = (ROOT / "crates/engram-graph/tests/graphiti_live.rs").read_text()
    live_tests = [m for m in re.findall(r"async fn (live_\w+)\(", rust_file)]
    cargo_steps = [(name, run) for name, run in commands if "cargo test" in run]
    check("two Rust live steps", len(cargo_steps), 2)
    for name, run in cargo_steps:
        flat = " ".join(run.split())
        check_true(f"{name}: engram-graph with the graphiti feature",
                   "-p engram-graph --features graphiti --test graphiti_live" in flat, flat)
        check_true(f"{name}: --ignored --exact", "-- --ignored --exact " in flat, flat)
        check_true(f"{name}: --locked", "--locked" in flat, flat)
        named = flat.split("--exact ")[-1].strip()
        check_true(f"{name}: runs a live test that exists ({named})", named in live_tests, repr(live_tests))

    # Order: the hand-seeded Rust test and the Python test both need an empty database,
    # and the Rust test over the writer's graph needs the Python test's output.
    order = []
    for name, run in commands:
        if "live_reads_over_a_hand_seeded_graph" in run:
            order.append("rust-hand-seeded")
        elif "test_graphiti_live.py" in run and "guards" not in run:
            order.append("python-live")
        elif "live_reads_what_the_python_writer_wrote" in run:
            order.append("rust-python-graph")
        elif "test_graphiti_live_guards.py" in run:
            order.append("guards")
    check("step order", order, ["guards", "rust-hand-seeded", "python-live", "rust-python-graph"])
    check_true("the seed file handoff is configured",
               "ENGRAM_TEST_SEED_FILE=" in joined)

    # The default CI must never carry the opt-in.
    main_ci = (ROOT / ".github" / "workflows" / "ci.yml").read_text()
    check_true("ci.yml never sets the live opt-in", "ENGRAM_TEST_NEO4J" not in main_ci)
    check_true("ci.yml starts no Neo4j service", "neo4j:" not in main_ci)

    if FAILURES:
        print("FAIL")
        for failure in FAILURES:
            print(" -", failure)
        return 1
    print("ok — the Graphiti live workflow is opt-in, on a throwaway Neo4j, in a working order")
    return 0


if __name__ == "__main__":
    sys.exit(main())
