#!/usr/bin/env python3
"""graph/mg_mcp_server.py: the engram-graph MCP tools and their tenant scope.

Stub `mcp` and `mg_config` (no graphiti_core, no Neo4j, no network, no MCP SDK): a
recording fake Graphiti answers the tools. Pins:

  * the three tools, by name: memory_search_facts, memory_neighbors, memory_stats;
  * every Cypher statement a tool sends carries `$grp` and binds it to the group,
    and the search is `group_ids=[group]` — a tool can never read another
    identity's subgraph;
  * the group: ENGRAM_TENANT wins; else the tenant that owns the session's store
    (the engram-rust order: CLAUDE_MEMORY_SLUG, then the engram.env pin, then the
    EXACT slugified cwd, with no walk up to a parent store); a store no tenant
    claims REFUSES naming the slug, and never falls back
    to the shared group; a pre-tenancy install keeps the legacy group.
"""
import asyncio
import importlib.util
import os
import sys
import tempfile
import types
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FAILURES = []


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


class Hit:
    def __init__(self, fact):
        self.fact = fact


class FakeDriver:
    def __init__(self, graph):
        self.graph = graph

    async def execute_query(self, query, **params):
        self.graph.statements.append((query, params))
        return self.graph.rows, None, None


class FakeGraphiti:
    def __init__(self):
        self.rows = []
        self.hits = []
        self.searches = []
        self.statements = []
        self.driver = FakeDriver(self)

    async def search(self, query, group_ids=None, num_results=10):
        self.searches.append({"query": query, "group_ids": group_ids, "k": num_results})
        return self.hits


class FakeFastMCP:
    def __init__(self, name):
        self.name = name
        self.tools = {}

    def tool(self):
        def register(fn):
            self.tools[fn.__name__] = fn
            return fn
        return register

    def run(self):  # pragma: no cover - never started here
        raise AssertionError("the server must not start under test")


def install_stubs(fake):
    """A stub `mcp` and a stub `mg_config` whose active_group is the REAL rule
    (engram_tenant.resolve), so tenant resolution is exercised for real."""
    mcp = types.ModuleType("mcp")
    server = types.ModuleType("mcp.server")
    fastmcp = types.ModuleType("mcp.server.fastmcp")
    fastmcp.FastMCP = FakeFastMCP
    mcp.server, server.fastmcp = server, fastmcp
    sys.modules.update({"mcp": mcp, "mcp.server": server, "mcp.server.fastmcp": fastmcp})

    cfg = types.ModuleType("mg_config")
    cfg.build_graphiti = lambda: fake

    def active_group(tenant=None):
        import engram_tenant
        return engram_tenant.resolve(requested=tenant).graph_group

    cfg.active_group = active_group
    sys.modules["mg_config"] = cfg


def load():
    sys.modules.pop("mg_mcp_server", None)
    spec = importlib.util.spec_from_file_location(
        "mg_mcp_server", ROOT / "graph" / "mg_mcp_server.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def run(coro):
    return asyncio.run(coro)


def refuses(fn):
    import engram_tenant
    try:
        fn()
    except engram_tenant.TenantError as e:
        return str(e)
    return None


def main():
    with tempfile.TemporaryDirectory() as tmp:
        tmp = str(Path(tmp).resolve())
        home = Path(tmp) / "home"
        project = Path(tmp) / "work" / "alpha"
        other = Path(tmp) / "work" / "stranger"
        for d in (home, project / "src", other):
            d.mkdir(parents=True)
        os.environ["HOME"] = str(home)
        for var in ("ENGRAM_TENANT", "CLAUDE_MEMORY_SLUG", "ENGRAM_CONFIG", "ENGRAM_BIN"):
            os.environ.pop(var, None)
        sys.path.insert(0, str(ROOT / "bin"))
        import engram_tenant
        import memory_ai

        slug_alpha = str(project).replace("/", "-")
        slug_beta = "-explicit-beta-store"
        tenanted = {"tenants": {"alpha": {"slugs": [slug_alpha]},
                                "beta": {"slugs": [slug_beta]}}}
        config = {"cfg": tenanted}
        memory_ai.load = lambda: config["cfg"]

        fake = FakeGraphiti()
        install_stubs(fake)
        srv = load()

        # 1. the tool surface
        check("the server name", srv.mcp.name, "engram-graph")
        check("exactly the three graph-native tools", sorted(srv.mcp.tools),
              ["memory_neighbors", "memory_search_facts", "memory_stats"])

        def fresh():
            """Forget the resolved group and the recorded statements."""
            srv._group = None
            fake.statements.clear()
            fake.searches.clear()

        # 2. ENGRAM_TENANT wins, even when the cwd belongs to another tenant
        fresh()
        os.environ["ENGRAM_TENANT"] = "beta"
        os.chdir(project / "src")
        check("ENGRAM_TENANT wins over the store", srv._active_group(), "beta")
        os.environ.pop("ENGRAM_TENANT")

        # 3. no ENGRAM_TENANT: the tenant that owns the session's store
        fresh()
        os.chdir(project)                              # the exact cwd is alpha's store
        check("tenant from the exact slugified cwd", srv._active_group(), "alpha")
        check("resolved once", srv._active_group(), "alpha")

        fresh()
        os.chdir(project / "src")                      # a subdirectory of a claimed project
        msg = refuses(srv._active_group)
        check("a subdirectory does not walk up to the parent store (as engram-rust)",
              bool(msg and "unowned store" in msg and str(project / "src").replace("/", "-") in msg), True)

        fresh()
        os.chdir(other)                                # no store here: refuse
        msg = refuses(srv._active_group)
        check("an unowned directory on a tenanted install refuses, naming the slug",
              bool(msg and "unowned store" in msg and str(other).replace("/", "-") in msg), True)
        check("a refusal is not cached as a group", srv._group, None)

        # the operator's pin in <engram home>/engram.env sits between the env var
        # and the cwd, exactly as engram_paths::resolve orders them
        engram_bin = Path(tmp) / "engram-bin"
        engram_bin.mkdir()
        (engram_bin / "engram.env").write_text(f"CLAUDE_MEMORY_SLUG={slug_beta}\n")
        os.environ["ENGRAM_BIN"] = str(engram_bin)
        fresh()
        os.chdir(project)                              # alpha's own store, but the pin says beta
        check("the engram.env pin beats the cwd", srv._active_group(), "beta")
        fresh()
        os.environ["CLAUDE_MEMORY_SLUG"] = slug_alpha  # the env var beats the file pin
        check("CLAUDE_MEMORY_SLUG beats the engram.env pin", srv._active_group(), "alpha")
        os.environ.pop("CLAUDE_MEMORY_SLUG")
        (engram_bin / "engram.env").write_text("CLAUDE_MEMORY_SLUG=-pinned-but-unowned\n")
        fresh()
        msg = refuses(srv._active_group)
        check("an unowned pin refuses naming it, not falling back to the cwd",
              bool(msg and "unowned store -pinned-but-unowned" in msg), True)
        (engram_bin / "engram.env").unlink()
        os.environ.pop("ENGRAM_BIN")

        fresh()
        os.environ["CLAUDE_MEMORY_SLUG"] = slug_beta   # the pin beats the cwd
        os.chdir(project)
        check("CLAUDE_MEMORY_SLUG beats the cwd", srv._active_group(), "beta")

        fresh()
        os.environ["CLAUDE_MEMORY_SLUG"] = "-nobody-owns-this"
        os.chdir(project)                              # the pin is authoritative, even if the cwd is owned
        msg = refuses(srv._active_group)
        check("an unowned pinned slug refuses, it does not fall back to the cwd",
              bool(msg and "unowned store -nobody-owns-this" in msg), True)
        os.environ.pop("CLAUDE_MEMORY_SLUG")

        fresh()
        os.environ["ENGRAM_TENANT"] = "   "          # blank is unset
        os.chdir(project)
        check("a blank ENGRAM_TENANT is unset", srv._active_group(), "alpha")
        os.environ.pop("ENGRAM_TENANT")

        fresh()
        os.environ["ENGRAM_TENANT"] = "ghost"
        msg = refuses(srv._active_group)
        check("an unknown ENGRAM_TENANT still refuses", bool(msg and "unknown tenant" in msg), True)
        os.environ.pop("ENGRAM_TENANT")

        # 4. a pre-tenancy install keeps the historical group, with or without a slug
        config["cfg"] = {}
        fresh()
        os.chdir(other)
        check("no tenants: the legacy group", srv._active_group(), engram_tenant.LEGACY_GRAPH_GROUP)
        config["cfg"] = tenanted

        # 5. every tool is scoped by the resolved group
        fresh()
        os.chdir(project)
        fake.hits = [Hit("f1"), Hit("f2")]
        out = run(srv.memory_search_facts("db", k=5))
        check("search output", out, "- f1\n- f2")
        check("search is scoped to the group", fake.searches[0]["group_ids"], ["alpha"])
        check("search honours k", fake.searches[0]["k"], 5)
        fake.hits = []
        check("search with no hits", run(srv.memory_search_facts("db")), "(no facts found)")

        fake.statements.clear()
        fake.rows = [{"rel": "USES", "other": "postgres", "fact": "api uses postgres"}]
        out = run(srv.memory_neighbors("api"))
        check("neighbours output", out, "- [USES] postgres: api uses postgres")
        fake.rows = []
        check("unknown entity", run(srv.memory_neighbors("zzz")), "(no entity named 'zzz')")

        fake.rows = [{"episodes": 3, "entities": 4, "facts": 5}]
        check("stats output", run(srv.memory_stats()), "episodes=3 entities=4 facts=5")

        check("the tools sent three statements", len(fake.statements), 3)
        for query, params in fake.statements:
            head = query.split(" RETURN")[0][:60]
            check(f"binds the group: {head}", params.get("grp"), "alpha")
            check(f"mentions $grp: {head}", "$grp" in query, True)
        neighbours_q = fake.statements[0][0]
        check("neighbours scopes both entities and the relationship",
              all(f"{v}.group_id=$grp" in neighbours_q for v in ("n", "m", "r")), True)
        stats_q = fake.statements[2][0]
        check("stats scopes episodes, entities and facts", stats_q.count("$grp"), 3)
        check("stats survives an empty tenant (OPTIONAL MATCH)", "OPTIONAL MATCH" in stats_q, True)

        # 6. a tenanted install with no resolvable tenant: a tool refuses, it does not read
        fresh()
        os.chdir(other)
        fake.rows = [{"episodes": 9, "entities": 9, "facts": 9}]
        try:
            run(srv.memory_stats())
            FAILURES.append("memory_stats answered with no resolvable tenant")
        except engram_tenant.TenantError:
            pass
        check("no statement was sent for the refused tool", fake.statements, [])
        os.chdir(ROOT)

    if FAILURES:
        print("\n".join(FAILURES))
        sys.exit(1)
    print("ok — engram-graph tools are group-scoped; tenant comes from ENGRAM_TENANT, then the store")


if __name__ == "__main__":
    main()
