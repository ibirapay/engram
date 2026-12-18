#!/usr/bin/env python3
"""Live test: the restored Graphiti writer, recall script, MCP tools and maintenance
pass against a REAL, throwaway Neo4j.

OPT-IN. Skips (exit 0, "skip — ...") unless ENGRAM_TEST_NEO4J_HTTP names a test Neo4j.
There is no default endpoint and never a fallback to the loopback ports 7474/7687 that
a deployed engram's own Neo4j publishes; tests/graphiti_live_env.py refuses those on
loopback and refuses a database that already holds a node. Environment:

  ENGRAM_TEST_NEO4J_HTTP      http://host:17474           (opt-in; HTTP transaction API)
  ENGRAM_TEST_NEO4J_BOLT      bolt://host:17687           (required once opted in)
  ENGRAM_TEST_NEO4J_PASSWORD  the test database password  (required once opted in)
  ENGRAM_TEST_NEO4J_USER      default neo4j
  ENGRAM_TEST_SEED_FILE       keep the graph and the writer's state after the run and
                              describe them in this JSON file, for the Rust live test
                              (crates/engram-graph/tests/graphiti_live.rs)

It must run under an interpreter that has the add-on's packages
(graph/requirements.txt: graphiti-core, neo4j, mcp, pyyaml); the CI job installs them
into a venv with uv, the way install.sh does. Nothing here touches ~/.claude: the
scripts run from a COPY of graph/ and bin/ inside a throwaway tree, with HOME pointed
there, so the writer's per-store state and the memory stores are the test's own.

Flow (design section 6.5): seed two tenants' memory stores; insert through
graph_sync.py with a stub engram_llm that returns pre-baked extractions (no model, no
network; a deterministic 768-dim embedder); check what landed in Neo4j and the state
files; recall and the three MCP tools, scoped per tenant; edit a memory and refresh it
with graph_maint.py --refresh-changed; export --verify and reconcile (the daemon's
restored tasks); finally clean up its own groups and check the database is empty.
"""
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import textwrap
import traceback
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(Path(__file__).resolve().parent))
import graphiti_live_env as live  # noqa: E402

FIXTURE = json.loads((ROOT / "tests" / "fixtures" / "addon_aliases.json").read_text())
FAILURES = []

TENANT_A, SLUG_A = "livea", "-live-a"
TENANT_B, SLUG_B = "liveb", "-live-b"

MEMORIES = {
    SLUG_A: {
        "alpha.md": "---\nname: alpha-note\ndescription: Where alpha-service runs\ntype: reference\n---\n"
                    "alpha-service runs on beta-host. See [[beta]].\n",
        "beta.md": "---\nname: beta-note\ndescription: What beta-host hosts\ntype: reference\n---\n"
                   "beta-host hosts gamma-db.\n",
    },
    SLUG_B: {
        "gamma.md": "---\nname: gamma-note\ndescription: zeta-service placement\ntype: reference\n---\n"
                    "zeta-service runs on omega-host.\n",
    },
}

# What the "model" answers for each file. `shared-name` and `alpha-service` exist in
# BOTH tenants on purpose: the same entity name in two groups must never mix.
EXTRACTIONS = {
    "alpha.md": {
        "file": "alpha.md",
        "entities": [{"name": "alpha-service", "type": "Service"},
                     {"name": "beta-host", "type": "Server"},
                     {"name": "shared-name", "type": "Concept"}],
        "edges": [{"source": "alpha-service", "relation": "RUNS_ON", "target": "beta-host",
                   "fact": "alpha-service runs on beta-host"},
                  {"source": "alpha-service", "relation": "TALKS_TO", "target": "shared-name",
                   "fact": "alpha-service talks to shared-name"}],
    },
    "beta.md": {
        "file": "beta.md",
        "entities": [{"name": "beta-host", "type": "Server"}, {"name": "gamma-db", "type": "Database"}],
        "edges": [{"source": "beta-host", "relation": "HOSTS", "target": "gamma-db",
                   "fact": "beta-host hosts gamma-db"}],
    },
    "gamma.md": {
        "file": "gamma.md",
        "entities": [{"name": "zeta-service", "type": "Service"},
                     {"name": "omega-host", "type": "Server"},
                     {"name": "shared-name", "type": "Concept"},
                     {"name": "alpha-service", "type": "Service"}],
        "edges": [{"source": "zeta-service", "relation": "RUNS_ON", "target": "omega-host",
                   "fact": "zeta-service runs on omega-host"},
                  {"source": "zeta-service", "relation": "TALKS_TO", "target": "shared-name",
                   "fact": "zeta-service talks to shared-name"},
                  {"source": "alpha-service", "relation": "LIVES_IN", "target": "omega-host",
                   "fact": "alpha-service lives in omega-host"}],
    },
}

# Expected counts per tenant after the first insert (entities merge per store by name).
COUNTS = {TENANT_A: {"episodes": 2, "entities": 4, "facts": 3},
          TENANT_B: {"episodes": 1, "entities": 4, "facts": 3}}

STUB_LLM = '''\
"""Stub engram_llm for the live Graphiti test: no model, no network.

generate() answers the extraction prompt with the canned JSON of the file named on
the prompt's `FILE: <name>` line; embed() is a deterministic 768-dim bag-of-words
hash vector (768 is what the deployed embedders produce)."""
import hashlib
import json
import math
import re
from pathlib import Path

DIM = 768


def model_for(role, cfg=None):
    return "stub-model"


def embed(text, cfg=None, kind=None):
    vec = [0.0] * DIM
    for token in re.findall(r"[a-z0-9]+", str(text).lower()):
        vec[int(hashlib.sha256(token.encode()).hexdigest(), 16) % DIM] += 1.0
    norm = math.sqrt(sum(x * x for x in vec))
    if not norm:
        vec[0], norm = 1.0, 1.0
    return [x / norm for x in vec]


def generate(prompt, role="distill", cfg=None):
    names = re.findall(r"^FILE: (\\S+\\.md)$", prompt, re.M)
    canned = json.loads((Path(__file__).with_name("canned_extractions.json")).read_text())
    return json.dumps(canned[names[-1]])
'''

MCP_DRIVER = '''\
import asyncio, json, sys
sys.path.insert(0, sys.argv[1])
import mg_mcp_server as server


async def main():
    return {
        "stats": await server.memory_stats(),
        "beta_host": await server.memory_neighbors("beta-host"),
        "alpha_service": await server.memory_neighbors("alpha-service"),
        "search": await server.memory_search_facts("alpha-service runs on beta-host", 8),
    }


print("RESULT " + json.dumps(asyncio.run(main())))
'''


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


def check_true(label, condition, detail=""):
    if not condition:
        FAILURES.append(f"{label} {detail}".strip())


def sha256(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


class Rig:
    """The throwaway tree the scripts run from, and the environment they see."""

    def __init__(self, cfg, tmp):
        self.cfg = cfg
        self.tmp = Path(tmp)
        self.home = self.tmp / "home"
        self.engine = self.tmp / "engine"
        self.graph = self.engine / "graph"
        self.bin = self.engine / "bin"
        self.logs = self.tmp / "logs"
        self.config = self.home / ".claude" / "engram.yaml"

    def build(self):
        for directory in (self.graph, self.bin, self.logs, self.config.parent):
            directory.mkdir(parents=True, exist_ok=True)
        # The scripts under test, copied so their `state/` and `export/` land here.
        for source in (ROOT / "graph").glob("*.py"):
            shutil.copy(source, self.graph / source.name)
        shutil.copy(ROOT / "graph" / "extract_spec.md", self.graph / "extract_spec.md")
        for name in ("engram_addons.py", "engram_tenant.py", "memory_ai.py"):
            shutil.copy(ROOT / "bin" / name, self.bin / name)
        (self.bin / "engram_llm.py").write_text(STUB_LLM)
        (self.bin / "canned_extractions.json").write_text(json.dumps(EXTRACTIONS))
        self.config.write_text(textwrap.dedent(f"""\
            backend: ollama
            tenants:
              {TENANT_A}: {{slugs: ["{SLUG_A}"]}}
              {TENANT_B}: {{slugs: ["{SLUG_B}"]}}
            """))
        for slug, files in MEMORIES.items():
            store = self.store(slug)
            store.mkdir(parents=True, exist_ok=True)
            for name, text in files.items():
                (store / name).write_text(text)

    def store(self, slug):
        return self.home / ".claude" / "projects" / slug / "memory"

    def state(self, slug):
        return self.graph / "state" / slug

    def env(self, **extra):
        """A clean environment: nothing of the operator's NEO4J_*/ENGRAM_*/CLAUDE_*
        leaks in, and the Neo4j is the test one."""
        env = {key: value for key, value in os.environ.items()
               if not key.startswith(("NEO4J_", "ENGRAM_", "CLAUDE_", "MG_", "MEMORY_AI", "OLLAMA_"))}
        env.update({
            "HOME": str(self.home),
            "ENGRAM_CONFIG": str(self.config),
            "ENGRAM_LOG_DIR": str(self.logs),
            "ENGRAM_GRAPH_PYTHON": sys.executable,
            "NEO4J_URI": self.cfg["bolt"],
            "NEO4J_USER": self.cfg["user"],
            "NEO4J_PASSWORD": self.cfg["password"],
            "PYTHONDONTWRITEBYTECODE": "1",
        })
        env.update(extra)
        return env

    def run(self, script, *args, **extra_env):
        """Run a graph/ script; (returncode, stdout, stderr)."""
        done = subprocess.run([sys.executable, str(self.graph / script), *args],
                              env=self.env(**extra_env), capture_output=True, text=True,
                              timeout=900)
        return done.returncode, done.stdout, done.stderr


def must(label, result):
    rc, out, err = result
    if rc != 0:
        raise RuntimeError(f"{label} exited {rc}\n--- stdout ---\n{out}\n--- stderr ---\n{err}")
    return out


def count(cfg, statement, **parameters):
    rows = live.cypher(cfg, statement, **parameters)
    return rows[0][0] if rows else 0


def group_counts(cfg, group):
    return {
        "episodes": count(cfg, "MATCH (e:Episodic {group_id: $g}) RETURN count(e)", g=group),
        "entities": count(cfg, "MATCH (n:Entity {group_id: $g}) RETURN count(n)", g=group),
        "facts": count(cfg, "MATCH ()-[r:RELATES_TO {group_id: $g}]->() RETURN count(r)", g=group),
    }


def parse_json_line(text):
    for line in reversed(text.strip().splitlines()):
        line = line.strip()
        if line.startswith("{"):
            return json.loads(line)
    raise RuntimeError(f"no JSON object in output:\n{text}")


def insert(rig, slug, tenant):
    return must(f"graph_sync --insert {slug}",
                rig.run("graph_sync.py", "--insert", "--slug", slug, "--tenant", tenant))


def step_insert(rig):
    out = insert(rig, SLUG_A, TENANT_A)
    check_true("insert A extracted both memories",
               "extracted alpha.md: 3 entities, 2 edges" in out and "extracted beta.md: 2 entities, 1 edges" in out, out)
    check_true("insert A completed", "[sync] insert complete" in out, out)
    out = insert(rig, SLUG_B, TENANT_B)
    check_true("insert B completed", "[sync] insert complete" in out, out)

    status = must("graph_sync --status", rig.run("graph_sync.py", "--status", "--slug", SLUG_A))
    check_true("status A: two in the graph, none pending",
               "in graph:       2" in status and "pending insert: 0" in status, status)

    for tenant in (TENANT_A, TENANT_B):
        check(f"graph counts of {tenant}", group_counts(rig.cfg, tenant), COUNTS[tenant])
    check("no node outside the two tenants' groups (nothing wrote the legacy group)",
          count(rig.cfg, "MATCH (n) WHERE n.group_id IS NULL OR NOT n.group_id IN $g RETURN count(n)",
                g=[TENANT_A, TENANT_B]), 0)
    check("episodes of A carry their file",
          sorted(row[0] for row in live.cypher(
              rig.cfg, "MATCH (e:Episodic {group_id: $g}) RETURN e.file", g=TENANT_A)),
          ["alpha.md", "beta.md"])
    check_true("episodes mention their entities",
               count(rig.cfg, "MATCH (:Episodic {group_id: $g})-[m:MENTIONS]->() RETURN count(m)",
                     g=TENANT_A) > 0)
    check("the [[beta]] link became one LINKS_TO",
          count(rig.cfg, "MATCH (:Episodic {group_id: $g})-[l:LINKS_TO]->(:Episodic {group_id: $g}) "
                         "RETURN count(l)", g=TENANT_A), 1)
    check("an entity name in two tenants is two nodes",
          count(rig.cfg, "MATCH (n:Entity) WHERE toLower(n.name) = 'shared-name' RETURN count(n)"), 2)
    check("no fact is superseded: the writer never sets invalid_at or expired_at",
          count(rig.cfg, "MATCH ()-[r:RELATES_TO]->() WHERE r.invalid_at IS NOT NULL OR r.expired_at IS NOT NULL "
                         "RETURN count(r)"), 0)


def step_state_files(rig):
    insert_state = json.loads((rig.state(SLUG_A) / "insert_state.json").read_text())
    sync_state = json.loads((rig.state(SLUG_A) / "sync_state.json").read_text())
    check("insert_state.done names both files", sorted(insert_state["done"]), ["alpha.md", "beta.md"])
    check("insert_state.entities has the four merged names",
          sorted(insert_state["entities"]),
          ["alpha-service", "beta-host", "gamma-db", "shared-name"])
    check("sync_state is the sha256 of each inserted file",
          sync_state, {name: sha256(rig.store(SLUG_A) / name) for name in ("alpha.md", "beta.md")})
    check("store B has its own state",
          sorted(json.loads((rig.state(SLUG_B) / "insert_state.json").read_text())["done"]), ["gamma.md"])


def step_recall(rig):
    contract = FIXTURE["graph_contract_version"]
    out = must("recall A", rig.run("memory_graph_recall.py", "alpha-service runs on beta-host",
                                   "--k", "8", "--group", TENANT_A, "--json-full"))
    reply = parse_json_line(out)
    check("recall A: contract", reply.get("contract"), contract)
    check("recall A: group echo", reply.get("group"), TENANT_A)
    files = [record["file"] for record in reply["records"]]
    check_true("recall A finds the memory that states the fact", "alpha.md" in files, repr(files))
    check_true("recall A returns nothing of tenant B", "gamma.md" not in files, repr(files))
    texts = " ".join(fact for record in reply["records"] for fact in record["facts"])
    check_true("recall A: no fact of tenant B", "zeta" not in texts and "omega" not in texts, texts)
    check_true("recall A: records keep their own facts",
               all(record["facts"] for record in reply["records"]), repr(reply["records"]))

    out = must("recall B", rig.run("memory_graph_recall.py", "zeta-service runs on omega-host",
                                   "--group", TENANT_B, "--json-full"))
    reply = parse_json_line(out)
    files = [record["file"] for record in reply["records"]]
    check("recall B: group echo", reply.get("group"), TENANT_B)
    check_true("recall B finds its own memory", "gamma.md" in files, repr(files))
    check_true("recall B returns nothing of tenant A", not {"alpha.md", "beta.md"} & set(files), repr(files))

    # The legacy group holds nothing: a reply with the contract and no records, not an error.
    out = must("recall legacy group", rig.run("memory_graph_recall.py", "alpha-service runs on beta-host",
                                              "--group", "canonical", "--json-full"))
    reply = parse_json_line(out)
    check("recall in the empty legacy group", (reply.get("records"), reply.get("group"), reply.get("contract")),
          ([], "canonical", contract))


def mcp(rig, **env):
    done = subprocess.run([sys.executable, "-c", MCP_DRIVER, str(rig.graph)],
                          env=rig.env(**env), capture_output=True, text=True, timeout=900)
    if done.returncode != 0:
        raise RuntimeError(f"MCP driver exited {done.returncode}\n{done.stdout}\n{done.stderr}")
    line = [x for x in done.stdout.splitlines() if x.startswith("RESULT ")][-1]
    return json.loads(line[len("RESULT "):])


def step_mcp(rig):
    a = mcp(rig, ENGRAM_TENANT=TENANT_A)
    check("MCP stats A", a["stats"], "episodes=2 entities=4 facts=3")
    check_true("MCP neighbors of beta-host (A)",
               "[RUNS_ON] alpha-service: alpha-service runs on beta-host" in a["beta_host"]
               and "[HOSTS] gamma-db: beta-host hosts gamma-db" in a["beta_host"], a["beta_host"])
    check_true("MCP neighbors of alpha-service (A) stay in A",
               "beta-host" in a["alpha_service"] and "omega-host" not in a["alpha_service"], a["alpha_service"])
    check_true("MCP search (A) finds the fact and nothing of B",
               "- alpha-service runs on beta-host" in a["search"]
               and "zeta" not in a["search"] and "omega" not in a["search"], a["search"])

    b = mcp(rig, ENGRAM_TENANT=TENANT_B)
    check("MCP stats B", b["stats"], "episodes=1 entities=4 facts=3")
    check("MCP: B does not know beta-host", b["beta_host"], "(no entity named 'beta-host')")
    check_true("MCP neighbors of alpha-service (B) are B's",
               "omega-host" in b["alpha_service"] and "beta-host" not in b["alpha_service"], b["alpha_service"])

    # No ENGRAM_TENANT: the tenant that owns the session's store.
    from_store = mcp(rig, CLAUDE_MEMORY_SLUG=SLUG_B)
    check("MCP tenant comes from the store when ENGRAM_TENANT is unset", from_store["stats"], b["stats"])
    # ENGRAM_TENANT wins over the store.
    wins = mcp(rig, ENGRAM_TENANT=TENANT_A, CLAUDE_MEMORY_SLUG=SLUG_B)
    check("MCP ENGRAM_TENANT wins over the store", wins["stats"], a["stats"])


def step_refresh_changed(rig):
    alpha = rig.store(SLUG_A) / "alpha.md"
    alpha.write_text(alpha.read_text() + "alpha-service also logs to beta-host.\n")
    new_sha = sha256(alpha)

    out = insert(rig, SLUG_A, TENANT_A)
    check_true("insert reports the changed memory and inserts nothing",
               "1 changed memory(ies)" in out and "no new memories to insert" in out, out)

    out = must("graph_maint dry run", rig.run("graph_maint.py", "--refresh-changed",
                                              "--slug", SLUG_A, "--tenant", TENANT_A))
    check_true("dry run names the stale memory",
               "DRY RUN" in out and "1 memory(ies) with stale content" in out, out)
    check("a dry run deletes nothing", group_counts(rig.cfg, TENANT_A), COUNTS[TENANT_A])

    out = must("graph_maint --apply", rig.run("graph_maint.py", "--refresh-changed", "--apply",
                                              "--slug", SLUG_A, "--tenant", TENANT_A))
    check_true("apply clears the stale state", "cleared 1 from insert_state/sync_state" in out, out)
    check("alpha's episode and the two edges only it cited are gone",
          group_counts(rig.cfg, TENANT_A), {"episodes": 1, "entities": 4, "facts": 1})
    check("tenant B is untouched", group_counts(rig.cfg, TENANT_B), COUNTS[TENANT_B])
    check("insert_state dropped alpha",
          sorted(json.loads((rig.state(SLUG_A) / "insert_state.json").read_text())["done"]), ["beta.md"])

    insert(rig, SLUG_A, TENANT_A)
    check("re-insert restores the graph", group_counts(rig.cfg, TENANT_A), COUNTS[TENANT_A])
    check("sync_state holds the new content hash",
          json.loads((rig.state(SLUG_A) / "sync_state.json").read_text())["alpha.md"], new_sha)
    check("the episode carries the new text verbatim",
          count(rig.cfg, "MATCH (e:Episodic {group_id: $g, file: 'alpha.md'}) "
                         "WHERE e.source_md CONTAINS 'also logs to beta-host' RETURN count(e)", g=TENANT_A), 1)


def step_export_and_reconcile(rig):
    out = must("graph_sync --export --verify", rig.run(
        "graph_sync.py", "--export", "--verify", "--no-git", "--slug", SLUG_A, "--tenant", TENANT_A))
    check_true("export round-trips both memories byte for byte",
               "identical=2  differ=0  live-missing=0" in out, out)
    exported = rig.graph / "export" / TENANT_A
    for name in ("alpha.md", "beta.md"):
        check(f"exported {name} is the store's file",
              (exported / name).read_bytes(), (rig.store(SLUG_A) / name).read_bytes())
    check_true("another tenant's memory is not in this export", not (exported / "gamma.md").exists())

    out = must("graph_sync --reconcile", rig.run("graph_sync.py", "--reconcile",
                                                 "--slug", SLUG_A, "--tenant", TENANT_A))
    check_true("reconcile finds nothing superseded", "0 superseded fact(s)" in out, out)


def write_seed_file(rig, path):
    """Describe the graph the real writer built, for the Rust live test to read back."""
    tenants = {}
    for tenant, slug in ((TENANT_A, SLUG_A), (TENANT_B, SLUG_B)):
        tenants[tenant] = {
            "slug": slug,
            "stats": group_counts(rig.cfg, tenant),
            "synced": {name: sha256(rig.store(slug) / name) for name in sorted(MEMORIES[slug])},
        }
    document = {
        "version": 1,
        "state_dir": str(rig.graph / "state"),
        "tenants": tenants,
        "facts": {
            TENANT_A: {"alpha-service": ["alpha-service runs on beta-host", "alpha-service talks to shared-name"],
                       "beta-host": ["alpha-service runs on beta-host", "beta-host hosts gamma-db"]},
            TENANT_B: {"alpha-service": ["alpha-service lives in omega-host"]},
        },
        "neighbors": {
            TENANT_A: {"entity": "beta-host",
                       "rows": [["HOSTS", "gamma-db", "beta-host hosts gamma-db"],
                                ["RUNS_ON", "alpha-service", "alpha-service runs on beta-host"]]},
        },
    }
    Path(path).write_text(json.dumps(document, indent=1, sort_keys=True))


def main():
    try:
        cfg = live.live_config(os.environ)
    except live.LiveGuardError as error:
        print(f"FAIL: {error}")
        return 1
    if cfg is None:
        print(f"skip — {live.ENV_HTTP} is not set; this test needs a throwaway test Neo4j "
              "(CI job 'graphiti (Neo4j service)')")
        return 0

    missing = []
    for module in ("graphiti_core", "neo4j", "mcp", "yaml"):
        try:
            __import__(module)
        except ImportError:
            missing.append(module)
    if missing:
        print(f"FAIL: {live.ENV_HTTP} is set but this interpreter lacks {', '.join(missing)}; "
              "run it under a venv built from graph/requirements.txt")
        return 1

    seed_file = (os.environ.get(live.ENV_SEED_FILE) or "").strip()
    tmp = tempfile.mkdtemp(prefix="engram-graphiti-live-")
    groups = [TENANT_A, TENANT_B]
    armed = False   # cleanup deletes only after the emptiness guard passed
    kept = False
    try:
        live.require_empty_database(cfg)
        armed = True
        rig = Rig(cfg, tmp)
        rig.build()
        for step in (step_insert, step_state_files, step_recall, step_mcp,
                     step_refresh_changed, step_export_and_reconcile):
            step(rig)
        if seed_file and not FAILURES:
            write_seed_file(rig, seed_file)
            kept = True
            print(f"kept the graph and {rig.graph / 'state'} for the Rust live test ({seed_file})")
    except live.LiveGuardError as error:
        FAILURES.append(f"guard: {error}")
    except Exception:
        FAILURES.append("unexpected error:\n" + traceback.format_exc())
    finally:
        if not kept:
            if armed:
                try:
                    live.delete_groups(cfg, groups)
                    left = count(cfg, "MATCH (n) RETURN count(n)")
                    if left:
                        FAILURES.append(f"cleanup left {left} node(s) in the test database")
                except Exception as error:  # the database may be the thing that failed
                    FAILURES.append(f"cleanup failed: {error}")
            shutil.rmtree(tmp, ignore_errors=True)

    if FAILURES:
        print("FAIL")
        for failure in FAILURES:
            print(" -", failure)
        return 1
    print("ok — the Graphiti writer, recall, MCP tools and maintenance pass work against a real Neo4j")
    return 0


if __name__ == "__main__":
    sys.exit(main())
