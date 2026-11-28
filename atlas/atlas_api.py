#!/usr/bin/env python3
"""Read-only all-project inventory and evidence-backed graph API for Engram."""
from __future__ import annotations

import hashlib
import importlib.util
import itertools
import json
import os
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

ATLAS_ROOT = Path(__file__).resolve().parent
DIST = ATLAS_ROOT / "dist"
ENGRAM_BIN = Path(os.environ.get("ENGRAM_BIN", Path.home() / ".claude"))
PROJECTS_ROOT = Path.home() / ".claude" / "projects"
GRAPH_DB = Path(os.environ.get("ENGRAM_GRAPH_DB", ENGRAM_BIN / "index" / "graph.db"))
RUST_API = os.environ.get("ENGRAM_RUST_API", "http://127.0.0.1:8787")
LINK_RE = re.compile(r"\[\[([^\]]+)\]\]")
SAFE_RE = re.compile(r"^[A-Za-z0-9._-]+$")

os.environ["ENGRAM_UI_DIR"] = str(DIST)
spec = importlib.util.spec_from_file_location("engram_base_api", ENGRAM_BIN / "engram_api.py")
if spec is None or spec.loader is None:
    raise RuntimeError("cannot load Engram API")
base = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = base
spec.loader.exec_module(base)

from fastapi import Body, HTTPException, Query  # noqa: E402
from fastapi.staticfiles import StaticFiles  # noqa: E402

app = base.app
if (DIST / "assets").exists():
    app.mount("/assets", StaticFiles(directory=DIST / "assets"), name="atlas-assets")

# LLM-call audit module, loaded from ENGRAM_BIN so the UI reads exactly the engine's
# schema. NON-FATAL: a missing or older installed copy must degrade to "unavailable",
# never break atlas startup. A unique module name avoids clashing with the engine's.
_audit = None
try:
    _audit_spec = importlib.util.spec_from_file_location(
        "engram_llm_audit_atlas", ENGRAM_BIN / "engram_llm_audit.py")
    if _audit_spec and _audit_spec.loader:
        _audit_mod = importlib.util.module_from_spec(_audit_spec)
        sys.modules[_audit_spec.name] = _audit_mod
        _audit_spec.loader.exec_module(_audit_mod)
        if all(hasattr(_audit_mod, fn) for fn in ("tail", "detect_loops")):
            _audit = _audit_mod
except Exception:
    _audit = None

# Tenant model, loaded from ENGRAM_BIN the same NON-FATAL way: atlas groups projects
# and links to SilverBullet by tenant, but a missing/older engram_tenant.py must leave
# atlas running untenanted rather than failing startup. The Rust API is single-tenant
# per process and lists no tenants, so this is the only source of the tenant set.
_tenant = None
try:
    _tenant_spec = importlib.util.spec_from_file_location(
        "engram_tenant_atlas", ENGRAM_BIN / "engram_tenant.py")
    if _tenant_spec and _tenant_spec.loader:
        _tenant_mod = importlib.util.module_from_spec(_tenant_spec)
        sys.modules[_tenant_spec.name] = _tenant_mod
        _tenant_spec.loader.exec_module(_tenant_mod)
        if all(hasattr(_tenant_mod, fn) for fn in
               ("names", "resolve", "tenant_of_slug", "tenancy_enabled")):
            _tenant = _tenant_mod
except Exception:
    _tenant = None

# Add-on selection (engram_addons.graph_raw), loaded from ENGRAM_BIN the same NON-FATAL way:
# an installed bin/ that predates the module must leave the editor reading graph.backend
# as before, never fail startup.
_addons = None
try:
    _addons_spec = importlib.util.spec_from_file_location(
        "engram_addons_atlas", ENGRAM_BIN / "engram_addons.py")
    if _addons_spec and _addons_spec.loader:
        _addons_mod = importlib.util.module_from_spec(_addons_spec)
        sys.modules[_addons_spec.name] = _addons_mod
        _addons_spec.loader.exec_module(_addons_mod)
        if hasattr(_addons_mod, "graph_raw"):
            _addons = _addons_mod
except Exception:
    _addons = None

_snapshot_cache: dict[str, tuple[float, dict]] = {}
_model_cache: tuple[float, dict] | None = None


def _project_dirs() -> list[Path]:
    if not PROJECTS_ROOT.exists():
        return []
    # A store reached through a symlink (e.g. a merged project dir pointing at the
    # main store) is the SAME memories; listing it again doubled every count.
    # Real directories first, so the canonical name wins over the alias.
    seen, out = set(), []
    for store in sorted(PROJECTS_ROOT.glob("*/memory"), key=lambda p: (p.is_symlink(), p)):
        if store.is_dir() and store.resolve() not in seen:
            seen.add(store.resolve())
            out.append(store.parent)
    return sorted(out)


def _graph_project() -> str:
    """The store the graph belongs to: the engram.env pin (the legacy graph is one
    unscoped group built from it; the native graph is keyed by it). "-root" was
    hard-coded here, which is one particular host's slug: everywhere else every
    memory showed coverage "unknown" and no shared-entity edge was ever drawn."""
    # One parser for engram.env, shared with the daemon, harvest and the Rust
    # resolver (engram_tenant.pinned_slug, loaded from ENGRAM_BIN above). An older
    # installed engram_tenant without it degrades to the default, never a failure.
    pin = _tenant.pinned_slug(ENGRAM_BIN) if hasattr(_tenant, "pinned_slug") else None
    return pin or "-root"


def _graph_rows(sql: str, params: tuple = ()) -> list[dict]:
    """Read-only query against the SQLite graph (`graph.db`). Raises on failure."""
    import sqlite3
    con = sqlite3.connect(f"file:{GRAPH_DB}?mode=ro", uri=True, timeout=5)
    con.row_factory = sqlite3.Row
    try:
        return [dict(row) for row in con.execute(sql, params)]
    finally:
        con.close()


def _project_label(project_id: str) -> str:
    if project_id == "-root":
        return "root"
    return project_id.removeprefix("-").replace("-", " / ")


def _memory_files(project_dir: Path) -> list[Path]:
    store = project_dir / "memory"
    return sorted(p for p in store.glob("*.md") if p.name != "MEMORY.md")


def _safe_project(project_id: str) -> Path:
    if not SAFE_RE.fullmatch(project_id):
        raise HTTPException(400, "invalid project")
    target = PROJECTS_ROOT / project_id
    if target not in _project_dirs():
        raise HTTPException(404, "project not found")
    return target


def _wiki_suffix(cfg: dict) -> str:
    """Host suffix for per-tenant SilverBullet (wiki-<tenant>.<suffix>), matching
    install.sh's SB_HOST_SUFFIX. Configurable via `ui.wiki_host_suffix`."""
    ui = cfg.get("ui", {}) or {}
    return str(ui.get("wiki_host_suffix") or "home.arpa").strip().strip(".")


def _slug_owner():
    """Return a slug -> tenant-name lookup, resolved once (config read a single
    time) so _inventory doesn't reload config per project. Untenanted / module
    absent -> every slug maps to None."""
    if _tenant is None:
        return lambda _slug: None
    try:
        cfg = base.memory_ai.load()
        if not _tenant.tenancy_enabled(cfg):
            return lambda _slug: None
        mapping: dict[str, str] = {}
        for name in _tenant.names(cfg):
            for slug in _tenant.resolve(cfg, name).slugs:
                mapping[str(slug)] = name
        return lambda slug: mapping.get(slug)
    except Exception:
        return lambda _slug: None


def _graph_done(slug: str) -> set[str]:
    """The FILENAMES of a slug's memories the graph has fully synced (a commit
    marker is set). Empty when the graph has nothing for the slug. Never raises."""
    try:
        return {row["file"] for row in _graph_rows(
            "SELECT file FROM memories WHERE slug = ? AND sha IS NOT NULL", (slug,))}
    except Exception:
        return set()


def _stale_count(project_dir: Path, graphed_names: set[str]) -> int:
    """Among a store's already-synced files, how many were EDITED after the sync and
    so need re-extraction: the file's mtime is newer than the graph's `synced_at`.
    Never raises."""
    if not graphed_names:
        return 0
    try:
        synced = {row["file"]: row["synced_at"] or 0 for row in _graph_rows(
            "SELECT file, synced_at FROM memories WHERE slug = ? AND sha IS NOT NULL",
            (project_dir.name,))}
    except Exception:
        return 0
    store = project_dir / "memory"
    stale = 0
    for name in graphed_names:
        try:
            if int((store / name).stat().st_mtime) > int(synced.get(name, 0)):
                stale += 1
        except OSError:
            continue
    return stale


def _area_count(project_dir: Path, area: str) -> int:
    """Number of memories waiting in a per-store queue dir (`.staging` =
    awaiting consolidation, `.quarantine` = awaiting review). Mirrors the base
    `/api/queues` listing, but per store so the pending view can sum across every
    slug rather than only the one active store."""
    d = project_dir / "memory" / area
    try:
        return sum(1 for _ in d.glob("*.md")) if d.is_dir() else 0
    except OSError:
        return 0


def _inventory(scope: str) -> tuple[list[dict], list[dict]]:
    projects = []
    nodes = []
    owner = _slug_owner()
    for project_dir in _project_dirs():
        project_id = project_dir.name
        files = _memory_files(project_dir)
        projects.append({"id": project_id, "label": _project_label(project_id),
                         "count": len(files), "tenant": owner(project_id)})
        if scope != "all" and scope != project_id:
            continue
        for path in files:
            raw = path.read_text(errors="ignore")
            meta = base._frontmatter(raw)
            node_id = f"{project_id}:{path.name}"
            nodes.append({
                "id": node_id,
                "project": project_id,
                "projectLabel": _project_label(project_id),
                "file": path.name,
                "name": meta.get("name") or path.stem.replace("_", " "),
                "description": meta.get("description", ""),
                "type": meta.get("type", "reference").lower(),
                "mtime": int(path.stat().st_mtime),
                "links": sorted(set(x.strip() for x in LINK_RE.findall(raw) if x.strip())),
                "indexStatus": "unknown" if project_id != _graph_project() else "unindexed",
            })
    return projects, nodes


def _graph_evidence(nodes: list[dict]) -> tuple[list[dict], list[str]]:
    warnings: list[str] = []
    graph_project = _graph_project()
    root_by_file = {n["file"]: n for n in nodes if n["project"] == graph_project}
    if not root_by_file:
        return [], warnings
    return _native_graph_evidence(nodes, root_by_file, graph_project, warnings)


def _native_graph_evidence(nodes, root_by_file, slug, warnings):
    """Coverage and shared entities from the SQLite graph. A memory with a commit
    marker is indexed; a row without one is mid-sync or failed (stale); no row at
    all is unindexed. Entities are the live facts' endpoints plus active triples'
    subject/object."""
    try:
        rows = _graph_rows(
            "SELECT m.file AS file, m.sha IS NOT NULL AS current, "
            "(SELECT group_concat(x, char(31)) FROM ("
            "  SELECT f.subject AS x FROM facts f WHERE f.memory_id = m.id AND f.valid_until IS NULL AND f.subject IS NOT NULL "
            "  UNION SELECT f.object FROM facts f WHERE f.memory_id = m.id AND f.valid_until IS NULL AND f.object IS NOT NULL "
            "  UNION SELECT t.subject FROM triples t WHERE t.memory_id = m.id AND t.status = 'active' AND t.valid_until IS NULL "
            "  UNION SELECT t.object FROM triples t WHERE t.memory_id = m.id AND t.status = 'active' AND t.valid_until IS NULL"
            ")) AS entities "
            "FROM memories m WHERE m.slug = ?", (slug,))
    except Exception:
        warnings.append("Entity connections are temporarily unavailable.")
        return [], warnings
    node_entities: dict[str, set[str]] = {}
    for node in root_by_file.values():
        node["indexStatus"] = "unindexed"
    for row in rows:
        node = root_by_file.get(row["file"])
        if not node:
            continue
        node["indexStatus"] = "indexed" if row["current"] else "stale"
        node_entities[node["id"]] = {e for e in (row["entities"] or "").split("\x1f") if e}
    return _shared_entity_edges(nodes, node_entities), warnings


def _shared_entity_edges(nodes: list[dict], node_entities: dict[str, set[str]]) -> list[dict]:
    for node in nodes:
        node["entityCount"] = len(node_entities.get(node["id"], set()))
    # Hub entities ("user", "gateway", "main") sit in hundreds of memories and say
    # nothing about how two of them relate; on a 606-memory store the top few alone
    # made 22k of the edges, a 60 s render and a single hairball. An entity shared
    # by more than ~2% of the memories is not evidence of a relationship.
    freq: dict[str, int] = {}
    for ents in node_entities.values():
        for entity in ents:
            freq[entity] = freq.get(entity, 0) + 1
    cap = max(8, len(node_entities) // 50)
    shared_edges = []
    connected = [(node_id, {e for e in ents if freq[e] <= cap})
                 for node_id, ents in node_entities.items()]
    connected = [(node_id, ents) for node_id, ents in connected if ents]
    for (left, left_entities), (right, right_entities) in itertools.combinations(connected, 2):
        shared = sorted(left_entities & right_entities, key=str.casefold)
        if not shared:
            continue
        edge_id = "shared:" + hashlib.sha1(f"{left}|{right}".encode()).hexdigest()[:16]
        shared_edges.append({
            "id": edge_id, "source": left, "target": right, "kind": "shared_entity",
            "count": len(shared), "entities": shared[:12], "truncated": len(shared) > 12,
        })
    return shared_edges


def _wiki_edges(nodes: list[dict]) -> list[dict]:
    by_project_file = {(n["project"], n["file"]): n for n in nodes}
    by_file: dict[str, list[dict]] = {}
    for node in nodes:
        by_file.setdefault(node["file"], []).append(node)
        by_file.setdefault(Path(node["file"]).stem, []).append(node)
    edges = []
    seen = set()
    for node in nodes:
        for raw_target in node.pop("links", []):
            target_file = raw_target if raw_target.endswith(".md") else raw_target + ".md"
            target = by_project_file.get((node["project"], target_file))
            if not target:
                matches = by_file.get(raw_target, []) or by_file.get(target_file, [])
                target = matches[0] if len(matches) == 1 else None
            if not target or target["id"] == node["id"]:
                continue
            key = (node["id"], target["id"])
            if key in seen:
                continue
            seen.add(key)
            edges.append({
                "id": "wiki:" + hashlib.sha1("|".join(key).encode()).hexdigest()[:16],
                "source": node["id"], "target": target["id"], "kind": "wiki_link", "count": 1,
            })
    return edges


def _build_snapshot(scope: str) -> dict:
    projects, nodes = _inventory(scope)
    wiki = _wiki_edges(nodes)
    shared, warnings = _graph_evidence(nodes)
    edges = wiki + shared
    counts = {"indexed": 0, "unindexed": 0, "stale": 0, "unknown": 0}
    for node in nodes:
        counts[node["indexStatus"]] = counts.get(node["indexStatus"], 0) + 1
    revision_payload = [(n["id"], n["mtime"], n["indexStatus"]) for n in nodes]
    revision_payload += [(e["id"], e["count"]) for e in edges]
    revision = hashlib.sha256(json.dumps(revision_payload, sort_keys=True).encode()).hexdigest()[:16]
    return {
        "revision": revision,
        "scope": scope,
        "coverage": {"totalMemories": len(nodes), **counts},
        "projects": projects,
        "nodes": nodes,
        "edges": edges,
        "warnings": warnings,
        "complete": True,
        "generatedAt": int(time.time()),
    }


def _redact(value, key: str = ""):
    if any(term in key.lower() for term in ("key", "token", "password", "secret")):
        return "••••••••" if value else ""
    if isinstance(value, dict):
        return {name: _redact(item, name) for name, item in value.items()}
    if isinstance(value, list):
        return [_redact(item) for item in value]
    return value


def _config_path() -> Path:
    return base.memory_ai.CONFIG_PATH


def _addons_error(cfg: dict) -> str:
    """Why Rust refuses to load this config's `addons:` block ("" when it loads)."""
    return (_addons.config_error(cfg) if _addons and hasattr(_addons, "config_error") else None) or ""


def _config_revision() -> str:
    try:
        return hashlib.sha256(_config_path().read_bytes()).hexdigest()[:16]
    except OSError:
        return ""


def _editable_config(cfg: dict) -> dict:
    llama = cfg.get("llama_cpp", {}) or {}
    embed = cfg.get("embed", {}) or {}
    graph = cfg.get("graph", {}) or {}
    # The file's selection (no environment override: the editor edits the file), read
    # the way the daemon and the Rust binaries read it. Without the helper, today's line.
    graph_backend = (_addons.graph_raw(cfg) if _addons
                     else graph.get("backend", "sqlite"))
    return {
        "backend": cfg.get("backend", ""),
        "llama_cpp": {key: llama.get(key, "") for key in ("url", "model", "timeout_seconds")},
        "embed": {key: embed.get(key, "") for key in ("provider", "url", "model", "dim")},
        # sqlite, matching Config::default_graph_backend and the daemon.
        "graph": {"backend": graph_backend},
    }


def _validate_config_patch(patch: dict, current: dict) -> tuple[dict, bool]:
    if not isinstance(patch, dict):
        raise HTTPException(400, "config patch must be an object")
    backend = patch.get("backend", current.get("backend", ""))
    if backend not in ("ollama", "claude", "ccg", "llama_cpp"):
        raise HTTPException(400, "unsupported backend")
    normalized = _editable_config(current)
    normalized["backend"] = backend
    for section, keys in (("llama_cpp", ("url", "model", "timeout_seconds")),
                          ("embed", ("provider", "url", "model", "dim"))):
        incoming = patch.get(section, {})
        if not isinstance(incoming, dict):
            raise HTTPException(400, f"{section} must be an object")
        for key in keys:
            if key in incoming:
                normalized[section][key] = incoming[key]
    for section in ("llama_cpp", "embed"):
        url = str(normalized[section].get("url", "")).strip()
        if url and not re.match(r"^https?://[^\s]+/v1/?$", url):
            raise HTTPException(400, f"{section}.url must be an HTTP(S) /v1 endpoint")
        # Credentials belong in api_key, which is redacted everywhere it is
        # served. A URL carrying userinfo is published verbatim by the model
        # status and editor views, so it routes a password around that. Rust's
        # endpoint() rejects it; this fallback accepted it, which is worse than
        # either — the bypass only appears when the Rust API is down.
        if url:
            parsed = urllib.parse.urlsplit(url)
            if parsed.username or parsed.password:
                raise HTTPException(
                    400,
                    f"{section}.url must not embed credentials; use {section}.api_key")
        normalized[section]["url"] = url.rstrip("/")
        normalized[section]["model"] = str(normalized[section].get("model", "")).strip()
    incoming_graph = patch.get("graph", {})
    if not isinstance(incoming_graph, dict):
        raise HTTPException(400, "graph must be an object")
    if "backend" in incoming_graph:
        normalized["graph"]["backend"] = str(incoming_graph["backend"]).strip().lower()
    if normalized["graph"]["backend"] not in ("sqlite",):
        raise HTTPException(400, "unsupported graph backend")
    provider = str(normalized["embed"].get("provider", "")).strip().lower()
    if provider not in ("", "ollama", "fastembed", "llama_cpp", "openai"):
        raise HTTPException(400, "unsupported embedding provider")
    normalized["embed"]["provider"] = provider
    try:
        normalized["embed"]["dim"] = int(normalized["embed"].get("dim", 0))
        normalized["llama_cpp"]["timeout_seconds"] = int(normalized["llama_cpp"].get("timeout_seconds", 600))
    except (TypeError, ValueError):
        raise HTTPException(400, "embedding dimension and timeout must be integers")
    if normalized["embed"]["dim"] <= 0 or normalized["llama_cpp"]["timeout_seconds"] <= 0:
        raise HTTPException(400, "embedding dimension and timeout must be positive")
    if provider in ("llama_cpp", "openai") and not normalized["embed"]["url"]:
        raise HTTPException(400, "embed.url is required for llama_cpp/openai")
    prior = _editable_config(current)
    reindex = any(prior["embed"].get(key) != normalized["embed"].get(key)
                  for key in ("provider", "url", "model", "dim"))
    return normalized, reindex


def _write_config(editable: dict) -> str:
    import yaml
    path = _config_path()
    raw = yaml.safe_load(path.read_text()) or {}
    raw["backend"] = editable["backend"]
    # A key is bound to its endpoint: if the edit moves `url`, drop the old key
    # rather than send it to the new host (same rule as the Rust writer). Set the
    # key for a new endpoint in engram.yaml by hand.
    for section in ("llama_cpp", "embed"):
        old, new = raw.get(section) or {}, editable[section]
        if "url" in new and str(old.get("url") or "").rstrip("/") != str(new["url"] or "").rstrip("/"):
            old.pop("api_key", None)
    raw.setdefault("llama_cpp", {}).update(editable["llama_cpp"])
    raw.setdefault("embed", {}).update(editable["embed"])
    # The graph selection is written where the config keeps it (same rule as the Rust
    # writer): `addons.graph` when that key is what the readers use, `graph.backend`
    # otherwise. `graph.backend` under a live `addons.graph` would change nothing
    # (addons.graph wins), and a new `addons.graph` in a file that never had one would
    # hide the edit from v1.9.x and `pre-2.0-local`, which ignore `addons:`.
    addons = raw.get("addons")
    uses_addons_key = (isinstance(addons, dict) and isinstance(addons.get("graph"), str)
                       and bool(addons["graph"].strip()))
    if uses_addons_key:
        addons["graph"] = editable["graph"]["backend"]
    else:
        raw.setdefault("graph", {}).update(editable["graph"])
    # Same directory and the same naming scheme as the Rust writer
    # (`engram.yaml.<secs>.<nanos>.<pid>.bak`). Two conventions in one directory
    # made the backup history unreadable, and second-granularity names collided
    # between concurrent saves.
    backup_dir = path.parent / "backups" / "config"
    backup_dir.mkdir(parents=True, exist_ok=True)
    now = time.time_ns()
    stamp = f"{now // 1_000_000_000}.{now % 1_000_000_000:09d}.{os.getpid()}"
    backup = backup_dir / f"engram.yaml.{stamp}.bak"
    # Both files carry every credential in the config: create them 0600 instead of
    # at the umask default (world-readable) and chmod-ing afterwards.
    def private(target: Path, data: bytes) -> None:
        fd = os.open(target, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
    private(backup, path.read_bytes())
    temp = path.with_suffix(f".yaml.{stamp}.tmp")
    private(temp, yaml.safe_dump(raw, sort_keys=False, allow_unicode=True).encode())
    os.chmod(temp, path.stat().st_mode & 0o700)
    temp.replace(path)
    return str(backup)


def _request_json(url: str, body: dict | None = None, timeout: float = 3.0) -> dict:
    data = json.dumps(body).encode() if body is not None else None
    request = urllib.request.Request(url, data=data, headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(request, timeout=timeout) as response:
        return json.loads(response.read().decode())


def _rust_json(path: str, body: dict | None = None, method: str = "GET") -> dict:
    data = json.dumps(body).encode() if body is not None else None
    request = urllib.request.Request(f"{RUST_API}{path}", data=data, method=method,
                                     headers={"Content-Type": "application/json",
                                              "Authorization": f"Bearer {base.TOKEN}"})
    try:
        with urllib.request.urlopen(request, timeout=5) as response:
            return json.loads(response.read().decode())
    except urllib.error.HTTPError as error:
        raise HTTPException(error.code, error.read().decode(errors="replace")) from error


def _atlas_model_status(status: dict) -> dict:
    for item in status.get("models", []):
        item["configuredModel"] = item.pop("configured_model", "")
        item["expectedDimension"] = item.pop("expected_dimension", None)
        item["observedModel"] = item.pop("observed_model", None)
        item["observedDimension"] = item.pop("observed_dimension", None)
        item["indexCompatible"] = item.pop("index_compatible", None)
        # Only an ACTUAL probe may report reachability. The old rule — endpoint
        # present and no error — painted a green "Healthy" badge for providers the
        # Rust status endpoint explicitly declines to probe (anything not
        # OpenAI-compatible returns untouched, hence no error). `probed` comes from
        # the Rust ModelStatus; `None` keeps the UI's "Not probed" state honest.
        probed = item.pop("probed", None)
        if probed is None:
            probed = bool(item.get("endpoint")) and (
                item.get("observedModel") is not None or bool(item.get("error"))
            )
        item["reachable"] = (not bool(item.get("error"))) if probed else None
        item["latencyMs"] = None
    return status


def _atlas_config_result(result: dict) -> dict:
    for source, target in (("read_only", "readOnly"), ("requires_reindex", "requiresReindex"),
                           ("restart_required", "restartRequired")):
        if source in result:
            result[target] = result.pop(source)
    return result


def _models_status() -> dict:
    cfg = base.memory_ai.load()
    embed = cfg.get("embed", {}) or {}
    llama = cfg.get("llama_cpp", {}) or {}
    backend = cfg.get("backend", "ollama")
    models = []
    for role, provider, endpoint, model, dimension in (
        ("reasoning", backend, llama.get("url", ""), llama.get("model", ""), None),
        ("embedding", embed.get("provider", ""), embed.get("url", ""), embed.get("model", ""), embed.get("dim")),
    ):
        item = {"role": role, "provider": provider or "auto", "endpoint": endpoint,
                "configuredModel": model or "auto", "expectedDimension": dimension,
                "reachable": None, "observedModel": "", "observedDimension": None, "latencyMs": None, "error": ""}
        if provider not in ("llama_cpp", "openai") or not endpoint:
            models.append(item)
            continue
        started = time.monotonic()
        try:
            discovered = _request_json(endpoint.rstrip("/") + "/models")
            ids = [entry.get("id", "") for entry in discovered.get("data", [])]
            item["reachable"] = True
            item["observedModel"] = ids[0] if ids else "server reachable"
            if role == "embedding":
                probe = _request_json(endpoint.rstrip("/") + "/embeddings", {"model": model, "input": "engram health probe"})
                item["observedDimension"] = len(probe.get("data", [{}])[0].get("embedding", []))
            item["latencyMs"] = round((time.monotonic() - started) * 1000)
        except (OSError, ValueError, KeyError, IndexError, urllib.error.URLError) as exc:
            item["reachable"] = False
            item["error"] = str(exc)[:180]
        models.append(item)
    return {"models": models, "generatedAt": int(time.time())}


@app.get("/api/atlas/projects")
def atlas_projects():
    projects, _ = _inventory("all")
    return {"projects": projects, "total": sum(x["count"] for x in projects)}


@app.get("/api/atlas/snapshot")
def atlas_snapshot(project: str = Query("all")):
    if project != "all":
        _safe_project(project)
    cached = _snapshot_cache.get(project)
    if cached and time.monotonic() - cached[0] < 15:
        return cached[1]
    snapshot = _build_snapshot(project)
    _snapshot_cache[project] = (time.monotonic(), snapshot)
    return snapshot


@app.get("/api/atlas/llm")
def atlas_llm(limit: int = Query(300, ge=1, le=2000),
              window: int = Query(300, ge=1, le=86400),
              repeats: int = Query(3, ge=2, le=100)):
    """The recent stream of generation calls engram sent to the model, plus groups
    of identical prompts repeated >= `repeats` times within `window` seconds (an
    exact-repeat / loop detector). Content-free: digests + metadata only. Degrades
    to an empty 'unavailable' payload if the audit module or its log is absent."""
    if _audit is None:
        return {"events": [], "loops": [], "callers": [], "limit": limit, "captured": "unavailable"}
    events = _audit.tail(limit)
    # Per-caller roll-up over a wider scan than the tail, so callers buried under
    # a noisy one (graph_sync dominates the newest rows) stay visible. Guarded:
    # an older installed audit module without this helper degrades to [].
    callers = _audit.summarize_callers() if hasattr(_audit, "summarize_callers") else []
    return {"events": events,
            "loops": _audit.detect_loops(events, window, repeats),
            "callers": callers,
            "limit": limit,
            "captured": "generation calls (python: engram_llm + graphiti)"}


@app.get("/api/atlas/tenants")
def atlas_tenants():
    """The configured tenants and, for each, the memory stores (slugs) it owns,
    its Qdrant collections, Graphiti group, vault, memory count, and the URL of
    its SilverBullet vault (wiki-<name>.<suffix>). Read-only. Degrades to an
    untenanted payload if the tenant module is absent or no tenants are defined —
    atlas is fully usable untenanted."""
    try:
        cfg = base.memory_ai.load()
    except Exception:
        cfg = {}
    suffix = _wiki_suffix(cfg)
    if _tenant is None or not _tenant.tenancy_enabled(cfg):
        return {"enabled": False, "legacy": True, "suffix": suffix, "tenants": []}
    counts = {project_dir.name: len(_memory_files(project_dir))
              for project_dir in _project_dirs()}
    out = []
    try:
        for name in _tenant.names(cfg):
            t = _tenant.resolve(cfg, name)
            slugs = [str(s) for s in t.slugs]
            out.append({
                "name": name,
                "label": t.label,
                "slugs": slugs,
                "vault": str(t.vault) if t.vault else None,
                "agent_subtree": t.agent_subtree,
                "extract_facts": bool(t.extract_facts),
                "memory_collection": t.memory_collection,
                "wiki_collection": t.wiki_collection,
                "graph_group": t.graph_group,
                "count": sum(counts.get(s, 0) for s in slugs),
                "wiki_url": f"https://wiki-{name}.{suffix}",
            })
    except Exception as exc:
        return {"enabled": True, "legacy": False, "suffix": suffix,
                "tenants": out, "warning": str(exc)[:180]}
    return {"enabled": True, "legacy": False, "suffix": suffix, "tenants": out}


@app.get("/api/atlas/pending")
def atlas_pending():
    """Backlog of queued daemon work, per store (slug) and rolled up by tenant.

    These are the jobs that PRODUCE the calls on this page. `graph` is the
    graph-harvest backlog: on-disk memories not yet extracted into the graph —
    each becomes a `harvest`-role generation call when the graph sync reaches it.
    `stale` is already-graphed memories edited since harvest, so they need
    re-extraction (measured for the root store only — see `_stale_count`).
    `staging` is memories awaiting consolidation (a distill call) and `quarantine`
    memories awaiting review. EVERY store is returned (even fully-drained ones) so
    the operator can confirm nothing is hidden. Read-only, derived from on-disk
    state; degrades to zeros rather than 500 if anything is unreadable."""
    owner = _slug_owner()
    stores = []
    totals = {"graph": 0, "stale": 0, "staging": 0, "quarantine": 0, "pending": 0}
    tenant_rollup: dict[str, dict] = {}
    for project_dir in _project_dirs():
        slug = project_dir.name
        names = {p.name for p in _memory_files(project_dir)}
        on_disk = len(names)
        done = _graph_done(slug)
        graphed_here = done & names
        graphed = len(graphed_here)
        graph_pending = len(names - done)             # true set-difference, not a count subtraction
        stale = _stale_count(project_dir, graphed_here)
        staging = _area_count(project_dir, ".staging")
        quarantine = _area_count(project_dir, ".quarantine")
        pending_total = graph_pending + stale + staging + quarantine
        tenant = owner(slug)
        totals["graph"] += graph_pending
        totals["stale"] += stale
        totals["staging"] += staging
        totals["quarantine"] += quarantine
        totals["pending"] += pending_total
        stores.append({
            "slug": slug,
            "label": _project_label(slug),
            "tenant": tenant,
            "on_disk": on_disk,
            "graphed": graphed,
            "graph_pending": graph_pending,
            "stale": stale,
            "staging": staging,
            "quarantine": quarantine,
            "pending_total": pending_total,
        })
        key = tenant or "—"
        bucket = tenant_rollup.get(key)
        if bucket is None:
            tenant_rollup[key] = bucket = {"tenant": tenant, "label": tenant or "Untenanted",
                                           "stores": 0, "graph": 0, "stale": 0, "staging": 0,
                                           "quarantine": 0, "pending_total": 0}
        bucket["stores"] += 1
        bucket["graph"] += graph_pending
        bucket["stale"] += stale
        bucket["staging"] += staging
        bucket["quarantine"] += quarantine
        bucket["pending_total"] += pending_total
    # Pending-first, then by name, so the operator sees work up top but can still
    # scroll to confirm the drained stores are present.
    stores.sort(key=lambda r: (-r["pending_total"], r["slug"]))
    tenants = sorted(tenant_rollup.values(), key=lambda t: (-t["pending_total"], t["label"]))
    return {"totals": totals, "stores": stores, "tenants": tenants}


@app.get("/api/atlas/memory")
def atlas_memory(project: str, file: str):
    project_dir = _safe_project(project)
    if not base.NAME_RE.fullmatch(file):
        raise HTTPException(400, "invalid filename")
    path = project_dir / "memory" / file
    if not path.is_file():
        raise HTTPException(404, "memory not found")
    raw = path.read_text(errors="ignore")
    meta = base._frontmatter(raw)
    return {"project": project, "file": file, "metadata": meta, "content": raw}


@app.get("/api/atlas/models")
def atlas_models():
    global _model_cache
    if _model_cache and time.monotonic() - _model_cache[0] < 15:
        return _model_cache[1]
    try:
        status = _atlas_model_status(_rust_json("/api/v1/status"))
        status["generatedAt"] = int(time.time())
    except (OSError, ValueError, urllib.error.URLError):
        status = _models_status()
    _model_cache = (time.monotonic(), status)
    return _model_cache[1]


@app.get("/api/atlas/models/recommended")
def atlas_models_recommended():
    """Proxy the embedder catalog the Rust API already serves.

    The frontend used to hardcode its own copy of this list, which had already
    drifted in wording from `engram_config::recommended_embedders`. The Rust
    endpoint existed but nothing routed to it. The fallback keeps the panel alive
    when the Rust API is down — it is informational only.
    """
    try:
        return _rust_json("/api/v1/models/recommended")
    except (OSError, ValueError, urllib.error.URLError):
        return []


@app.get("/api/atlas/config")
def atlas_config():
    try:
        return _atlas_config_result(_rust_json("/api/v1/config/editor"))
    except (OSError, ValueError, urllib.error.URLError):
        pass
    cfg = base.memory_ai.load()
    result = {"path": str(_config_path()), "revision": _config_revision(), "config": _redact(cfg),
              "editable": _editable_config(cfg), "readOnly": False}
    error = _addons_error(cfg)
    if error:
        # Rust cannot load this file; show why instead of an editor that looks healthy.
        result["error"] = error
    return result


@app.post("/api/atlas/config/validate")
def atlas_config_validate(payload: dict = Body(...)):
    try:
        return _atlas_config_result(_rust_json("/api/v1/config/editor/validate", payload, "POST"))
    except (OSError, ValueError, urllib.error.URLError):
        pass
    current = base.memory_ai.load()
    if _addons_error(current):
        raise HTTPException(400, "engram.yaml does not load: %s; fix it by hand first" % _addons_error(current))
    editable, reindex = _validate_config_patch(payload.get("config", {}), current)
    return {"valid": True, "config": editable, "requiresReindex": reindex}


@app.put("/api/atlas/config")
def atlas_config_save(payload: dict = Body(...)):
    try:
        return _atlas_config_result(_rust_json("/api/v1/config/editor", payload, "PUT"))
    except (OSError, ValueError, urllib.error.URLError):
        pass
    if payload.get("revision") != _config_revision():
        raise HTTPException(409, "configuration changed on disk; reload before saving")
    current = base.memory_ai.load()
    if _addons_error(current):
        raise HTTPException(400, "engram.yaml does not load: %s; fix it by hand first" % _addons_error(current))
    editable, reindex = _validate_config_patch(payload.get("config", {}), current)
    backup = _write_config(editable)
    return {"ok": True, "revision": _config_revision(), "backup": backup,
            "requiresReindex": reindex, "restartRequired": True}


def main():
    import uvicorn
    host = os.environ.get("ENGRAM_UI_HOST", "127.0.0.1")
    port = int(os.environ.get("ENGRAM_UI_PORT", "8765"))
    uvicorn.run(app, host=host, port=port, log_level="warning")


if __name__ == "__main__":
    main()
