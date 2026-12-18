#!/usr/bin/env python3
"""Pins the tenant-model contract the atlas "Tenants" tab depends on.

atlas/atlas_api.py's GET /api/atlas/tenants and its project→tenant annotation
read engram_tenant.py by file path (the Rust API is single-tenant per process and
lists no tenants, so Python is the only source). This test exercises exactly the
fields atlas consumes — names(), tenancy_enabled(), tenant_of_slug(), and a
resolved Tenant's label/slugs/vault/agent_subtree/extract_facts/collections/group
— plus the per-tenant SilverBullet URL shape (wiki-<name>.<suffix>) atlas builds,
and the untenanted degrade. If engram_tenant's surface drifts, the tab breaks and
this fails rather than the UI 500-ing in production.
"""
import importlib.util
import os
import sys
import tempfile
import types
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

CONFIG = """\
local_enabled: true
vector_store:
  collection: engram_memory
  wiki_collection: engram_wiki
ui:
  wiki_host_suffix: example.test
tenants:
  bbhost:
    slugs: ['-root-bbhost', '-root-bbhost-pcaps']
    vault: {bbhost}
    extract_facts: true
  homelab:
    slugs: ['-root', '-root-ASCP']
    vault: {homelab}
"""

FAILURES = []


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


def load(home, config):
    """Import bin/engram_tenant.py against a throwaway $HOME, as atlas loads it."""
    claude = Path(home) / ".claude"
    claude.mkdir(parents=True, exist_ok=True)
    for f in (ROOT / "bin").glob("*.py"):
        (claude / f.name).write_bytes(f.read_bytes())
    (claude / "engram.yaml").write_text(config)
    sys.path.insert(0, str(claude))
    spec = importlib.util.spec_from_file_location("engram_tenant", ROOT / "bin" / "engram_tenant.py")
    mod = importlib.util.module_from_spec(spec)
    sys.modules["engram_tenant"] = mod
    spec.loader.exec_module(mod)
    return mod


def _wiki_suffix(cfg):
    """The exact suffix logic atlas_api._wiki_suffix implements."""
    ui = cfg.get("ui", {}) or {}
    return str(ui.get("wiki_host_suffix") or "home.arpa").strip().strip(".")


STUB_API = '''
import memory_ai


class _App:
    def __getattr__(self, name):
        return lambda *a, **k: (lambda fn: fn)


app = _App()
'''

# An engram_addons.py from before the wiki add-on: the graph helpers only.
OLD_ADDONS = '''
def graph_raw(cfg, env=None):
    return "sqlite"


def config_error(cfg):
    return None
'''


def load_atlas(claude, name):
    """atlas/atlas_api.py against the installed bin/ in a throwaway HOME (fastapi faked,
    the real engram_api.py replaced by a stub), as test_addons_config.py loads it."""
    (claude / "engram_api.py").write_text(STUB_API)
    fake = types.ModuleType("fastapi")
    fake.Body = fake.Query = lambda *a, **k: None
    fake.HTTPException = Exception
    static = types.ModuleType("fastapi.staticfiles")
    static.StaticFiles = lambda **k: None
    saved = {k: sys.modules.get(k) for k in ("fastapi", "fastapi.staticfiles")}
    sys.modules["fastapi"], sys.modules["fastapi.staticfiles"] = fake, static
    try:
        spec = importlib.util.spec_from_file_location(name, ROOT / "atlas" / "atlas_api.py")
        mod = importlib.util.module_from_spec(spec)
        sys.modules[name] = mod
        spec.loader.exec_module(mod)
        return mod
    finally:
        for k, v in saved.items():
            if v is None:
                sys.modules.pop(k, None)
            else:
                sys.modules[k] = v


def endpoint(claude, atlas, config):
    """GET /api/atlas/tenants for one engram.yaml."""
    (claude / "engram.yaml").write_text(config)
    return atlas.atlas_tenants()


def wiki_urls(payload):
    return {row["name"]: row["wiki_url"] for row in payload["tenants"]}


def wiki_flags(payload):
    return {row["name"]: row["wiki"] for row in payload["tenants"]}


def test_wiki_links_follow_the_add_on(claude, atlas, bbhost, homelab):
    """The wiki link exists only where addons.wiki is on AND the tenant has a vault."""
    base = CONFIG.format(bbhost=bbhost, homelab=homelab)
    url = {"bbhost": "https://wiki-bbhost.example.test", "homelab": "https://wiki-homelab.example.test"}
    none = {"bbhost": None, "homelab": None}

    # absent key = auto: every tenant with a vault is on, as before the add-on
    got = endpoint(claude, atlas, base)
    check("absent: urls", wiki_urls(got), url)
    check("absent: flags", wiki_flags(got), {"bbhost": True, "homelab": True})
    check("absent: block", (got["wiki"]["mode"], got["wiki"]["raw"], got["wiki"]["effective"],
                            got["wiki"]["problem"]), ("auto", "auto", True, None))
    check("absent: the other fields are still there",
          sorted(got["tenants"][0]), sorted(
              ["name", "label", "slugs", "vault", "agent_subtree", "extract_facts",
               "memory_collection", "wiki_collection", "graph_group", "count", "wiki", "wiki_url"]))
    check("absent: the suffix survives", got["suffix"], "example.test")

    for word in ("true", "'on'", "yes"):
        got = endpoint(claude, atlas, base + f"addons: {{wiki: {word}}}\n")
        check(f"{word}: urls", wiki_urls(got), url)
        check(f"{word}: mode", got["wiki"]["mode"], "true")

    # off: no link for anyone, the tenants are still listed
    for word in ("false", "'off'", "no"):
        got = endpoint(claude, atlas, base + f"addons: {{wiki: {word}}}\n")
        check(f"{word}: urls", wiki_urls(got), none)
        check(f"{word}: flags", wiki_flags(got), {"bbhost": False, "homelab": False})
        check(f"{word}: block", (got["wiki"]["mode"], got["wiki"]["effective"]), ("false", False))
        check(f"{word}: tenants still listed", [r["name"] for r in got["tenants"]], ["bbhost", "homelab"])
        check(f"{word}: collection still reported", got["tenants"][0]["wiki_collection"], "engram_wiki__bbhost")

    # a value that is not a mode is off everywhere, with the problem to show
    got = endpoint(claude, atlas, base + "addons: {wiki: maybe}\n")
    check("unknown: urls", wiki_urls(got), none)
    check("unknown: mode", got["wiki"]["mode"], None)
    check("unknown: raw", got["wiki"]["raw"], "maybe")
    check("unknown: effective", got["wiki"]["effective"], False)
    check("unknown: problem", "unrecognised value 'maybe'" in (got["wiki"]["problem"] or ""), True)

    # a tenant without a vault is off while its neighbour is on
    novault = base.replace("    vault: %s\n" % homelab, "")
    got = endpoint(claude, atlas, novault)
    check("no vault: urls", wiki_urls(got), {"bbhost": url["bbhost"], "homelab": None})
    check("no vault: flags", wiki_flags(got), {"bbhost": True, "homelab": False})
    check("no vault: effective", got["wiki"]["effective"], True)
    check("no vault: vault shown as null", got["tenants"][1]["vault"], None)

    # true with no vault anywhere: off, and the problem is reported
    neither = novault.replace("    vault: %s\n" % bbhost, "")
    got = endpoint(claude, atlas, neither + "addons: {wiki: true}\n")
    check("true, no vaults: urls", wiki_urls(got), none)
    check("true, no vaults: effective", got["wiki"]["effective"], False)
    check("true, no vaults: problem", "no tenant declares a vault" in (got["wiki"]["problem"] or ""), True)
    got = endpoint(claude, atlas, neither)
    check("auto, no vaults: silent", got["wiki"]["problem"], None)

    # a config that does not load has no wiki (Rust refuses it) and no wiki problem
    got = endpoint(claude, atlas, base + "addons: {graph: 3, wiki: true}\n")
    check("unloadable: urls", wiki_urls(got), none)
    check("unloadable: problem", got["wiki"]["problem"], None)

    # untenanted: the legacy shape carries the block, off
    got = endpoint(claude, atlas, "local_enabled: true\naddons: {wiki: true}\n")
    check("untenanted: shape", (got["enabled"], got["legacy"], got["tenants"]), (False, True, []))
    check("untenanted: wiki", (got["wiki"]["mode"], got["wiki"]["effective"]), ("true", False))

    # the partial answer keeps the per-tenant flags and the block
    real = atlas._tenant.resolve

    def flaky(cfg, name):
        if name == "homelab":
            raise RuntimeError("boom")
        return real(cfg, name)

    atlas._tenant.resolve = flaky
    try:
        got = endpoint(claude, atlas, base)
    finally:
        atlas._tenant.resolve = real
    check("warning: shape", ("warning" in got, [r["name"] for r in got["tenants"]]), (True, ["bbhost"]))
    check("warning: urls", wiki_urls(got), {"bbhost": url["bbhost"]})
    check("warning: block", (got["wiki"]["mode"], got["wiki"]["effective"]), ("auto", True))


def test_an_old_helper_falls_back_to_has_a_vault(home, bbhost, homelab):
    """An installed engram_addons.py that predates the wiki add-on: the link is shown
    wherever a tenant has a vault, as it was, and the mode is unknown."""
    claude = Path(home) / "old" / ".claude"
    claude.mkdir(parents=True)
    for f in (ROOT / "bin").glob("*.py"):
        (claude / f.name).write_bytes(f.read_bytes())
    (claude / "engram_addons.py").write_text(OLD_ADDONS)
    os.environ["ENGRAM_BIN"] = str(claude)
    os.environ["ENGRAM_CONFIG"] = str(claude / "engram.yaml")
    sys.modules.pop("memory_ai", None)
    sys.path.insert(0, str(claude))
    atlas = load_atlas(claude, "atlas_api_old_helper_test")
    check("old helper: module loaded", atlas._addons is not None, True)
    check("old helper: wiki not known", atlas._wiki_helper(), False)
    base = CONFIG.format(bbhost=bbhost, homelab=homelab)
    # addons.wiki: false is invisible to the old helper, so the link stays
    got = endpoint(claude, atlas, base + "addons: {wiki: false}\n")
    check("old helper: urls", wiki_urls(got), {"bbhost": "https://wiki-bbhost.example.test",
                                              "homelab": "https://wiki-homelab.example.test"})
    check("old helper: flags", wiki_flags(got), {"bbhost": True, "homelab": True})
    check("old helper: block", got["wiki"], {"mode": None, "raw": None, "effective": True, "problem": None})
    got = endpoint(claude, atlas, base.replace("    vault: %s\n" % homelab, ""))
    check("old helper: no vault, no link", wiki_urls(got),
          {"bbhost": "https://wiki-bbhost.example.test", "homelab": None})
    got = endpoint(claude, atlas, "local_enabled: true\n")
    check("old helper: untenanted", (got["enabled"], got["wiki"]["effective"]), (False, False))

    # no helper at all: the same fallback
    (claude / "engram_addons.py").unlink()
    atlas = load_atlas(claude, "atlas_api_no_helper_test")
    check("no helper: module absent", atlas._addons, None)
    got = endpoint(claude, atlas, base)
    check("no helper: flags", wiki_flags(got), {"bbhost": True, "homelab": True})


def main():
    with tempfile.TemporaryDirectory() as home:
        os.environ["HOME"] = home
        os.environ.pop("ENGRAM_TENANT", None)
        bbhost = Path(home) / "vaults" / "bbhost"
        homelab = Path(home) / "vaults" / "homelab"
        for vault in (bbhost, homelab):
            (vault / "_agent").mkdir(parents=True, exist_ok=True)
        et = load(home, CONFIG.format(bbhost=bbhost, homelab=homelab))
        cfg = et._cfg(None)

        # 1. The tenant set atlas iterates, and the degrade gate.
        check("tenancy_enabled", et.tenancy_enabled(cfg), True)
        check("names sorted", et.names(cfg), ["bbhost", "homelab"])

        # 2. Every field the endpoint puts in each tenant's payload, plus the URL.
        suffix = _wiki_suffix(cfg)
        check("suffix from ui block", suffix, "example.test")
        expected = {
            "bbhost": {"memory_collection": "engram_memory__bbhost",
                       "wiki_collection": "engram_wiki__bbhost", "graph_group": "bbhost",
                       "extract_facts": True, "slugs": ["-root-bbhost", "-root-bbhost-pcaps"]},
            "homelab": {"memory_collection": "engram_memory__homelab",
                        "wiki_collection": "engram_wiki__homelab", "graph_group": "homelab",
                        "extract_facts": False, "slugs": ["-root", "-root-ASCP"]},
        }
        for name, want in expected.items():
            t = et.resolve(cfg, name)
            check(f"{name} label", t.label, name)
            check(f"{name} slugs", [str(s) for s in t.slugs], want["slugs"])
            check(f"{name} memory_collection", t.memory_collection, want["memory_collection"])
            check(f"{name} wiki_collection", t.wiki_collection, want["wiki_collection"])
            check(f"{name} graph_group", t.graph_group, want["graph_group"])
            check(f"{name} extract_facts", bool(t.extract_facts), want["extract_facts"])
            check(f"{name} agent_subtree", t.agent_subtree, "_agent")
            check(f"{name} vault present", bool(t.vault), True)
            check(f"{name} wiki_url", f"https://wiki-{name}.{suffix}", f"https://wiki-{name}.example.test")

        # 3. Slug → tenant, the map atlas annotates every project with.
        check("owner of -root", et.tenant_of_slug("-root", cfg), "homelab")
        check("owner of -root-bbhost-pcaps", et.tenant_of_slug("-root-bbhost-pcaps", cfg), "bbhost")
        check("unowned slug -> None", et.tenant_of_slug("-root-nobody", cfg), None)

        # 4. Untenanted config → the endpoint's degrade branch (enabled:false).
        check("no tenants -> disabled", et.tenancy_enabled({"local_enabled": True}), False)
        check("no tenants -> empty names", et.names({"local_enabled": True}), [])

        # 5. Default suffix when no ui block is set.
        check("default suffix", _wiki_suffix({}), "home.arpa")

        # 6. The wiki link follows addons.wiki, through the real endpoint.
        claude = Path(home) / ".claude"
        os.environ["ENGRAM_BIN"] = str(claude)
        os.environ["ENGRAM_CONFIG"] = str(claude / "engram.yaml")
        os.environ["ENGRAM_LOG_DIR"] = str(claude / "logs")
        atlas = load_atlas(claude, "atlas_api_wiki_test")
        check("helper picked up", atlas._wiki_helper(), True)
        test_wiki_links_follow_the_add_on(claude, atlas, bbhost, homelab)
        test_an_old_helper_falls_back_to_has_a_vault(home, bbhost, homelab)

    if FAILURES:
        print("FAIL test_atlas_tenants")
        for line in FAILURES:
            print("  -", line)
        return 1
    print("PASS test_atlas_tenants")
    return 0


if __name__ == "__main__":
    sys.exit(main())
