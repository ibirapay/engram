#!/usr/bin/env python3
"""Read-only all-project inventory and evidence-backed graph API for Engram."""
from __future__ import annotations

import hashlib
import importlib.util
import itertools
import json
import os
import re
import subprocess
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

# Graph reads (engram_graph_query.py), loaded from ENGRAM_BIN ONLY and NON-FATALLY like the
# modules above: the helper and the engram-graph-query binary it spawns always come from the
# same install, never from a checkout. Absent or too old, coverage degrades to "unknown"
# plus a warning; atlas never reads the graph itself.
_gq = None
_gq_error = ""
try:
    _gq_spec = importlib.util.spec_from_file_location(
        "engram_graph_query_atlas", ENGRAM_BIN / "engram_graph_query.py")
    if _gq_spec and _gq_spec.loader:
        _gq_mod = importlib.util.module_from_spec(_gq_spec)
        sys.modules[_gq_spec.name] = _gq_mod
        _gq_spec.loader.exec_module(_gq_mod)
        if all(hasattr(_gq_mod, name) for name in
               ("evidence", "synced_files", "is_stale", "GraphQueryError")):
            _gq = _gq_mod
except Exception:
    _gq = None
if _gq is None:
    _gq_error = ("engram_graph_query.py is missing or too old in %s; re-run install.sh"
                 % ENGRAM_BIN)

_snapshot_cache: dict[str, tuple[float, dict]] = {}
# synced-files answer for Pending: the page polls every 5 s, the graph is asked at most once
# per _PENDING_TTL (the snapshot's TTL). Keyed by the slug set; failures are cached too.
_pending_cache: tuple[tuple, float, object] | None = None
_PENDING_TTL = 15.0
_PENDING_TIMEOUT_MS = 4000      # below the page's 5 s poll
_model_cache: tuple[float, dict] | None = None
_addons_cache: tuple[float, dict] | None = None
_ADDONS_TTL = 30.0
_ADDONS_TIMEOUT_S = 5.0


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


def _ownership():
    """(tenanted, lookup): `lookup` maps slug -> owning tenant name (None for a slug no
    tenant claims), the config read a single time so _inventory doesn't reload it per
    project. `tenanted` is False when the install is untenanted or the tenant module is
    absent: the lookup then answers None for every slug although the legacy tenant owns them
    all, so the two cases must not be confused."""
    if _tenant is None:
        return False, lambda _slug: None
    try:
        cfg = base.memory_ai.load()
        if not _tenant.tenancy_enabled(cfg):
            return False, lambda _slug: None
        mapping: dict[str, str] = {}
        for name in _tenant.names(cfg):
            for slug in _tenant.resolve(cfg, name).slugs:
                mapping[str(slug)] = name
        return True, lambda slug: mapping.get(slug)
    except Exception:
        return False, lambda _slug: None


def _slug_owner():
    """slug -> tenant-name lookup (None for an unowned slug or an untenanted install)."""
    return _ownership()[1]


def _graph_slugs(slugs, ownership=None) -> list[str]:
    """The stores worth asking the graph about: every slug on an untenanted install (the
    legacy tenant owns all of them), only the tenant-owned ones otherwise. An unowned store
    is never sent: it has no graph scope, and that is not a failure."""
    tenanted, owner = ownership or _ownership()
    return [slug for slug in slugs if not tenanted or owner(slug)]


def _graph_config():
    try:
        return _config_path()
    except Exception:
        return None     # the helper then resolves $ENGRAM_CONFIG / <ENGRAM_BIN>/engram.yaml


def _graph_call(verb: str, slugs: list[str], **kw) -> tuple[dict, str]:
    """({slug: row}, "") from engram-graph-query, or ({}, why) when the graph cannot be
    asked at all (helper absent, binary absent or too old, crash, timeout, refused).
    Never raises."""
    if _gq is None:
        return {}, _gq_error
    try:
        fn = _gq.evidence if verb == "evidence" else _gq.synced_files
        return fn(slugs, config=_graph_config(), engram_bin=ENGRAM_BIN, **kw), ""
    except Exception as error:      # GraphQueryError and anything unforeseen
        return {}, str(error) or error.__class__.__name__


def _row_problem(row) -> tuple[str, str]:
    """('', '') for an ok row, ('unowned', '') for a store no tenant owns (not a failure),
    else ('failed', why)."""
    if not isinstance(row, dict):
        return "failed", "engram-graph-query returned no row for this store"
    if row.get("ok") is True:
        return "", ""
    error = row.get("error") if isinstance(row.get("error"), dict) else {}
    kind = error.get("kind") if isinstance(error.get("kind"), str) else "backend"
    if kind == "unowned_store":
        return "unowned", ""
    message = error.get("message") if isinstance(error.get("message"), str) else ""
    return "failed", "%s: %s" % (kind, message) if message else kind


def _unavailable_warning(why: str, count: int | None = None) -> str:
    scope = "" if count is None else " for %d store%s" % (count, "" if count == 1 else "s")
    return "Graph coverage is unavailable%s: %s" % (scope, why[:300])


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
                "indexStatus": "unknown",
            })
    return projects, nodes


def _graph_evidence(nodes: list[dict]) -> tuple[list[dict], list[str]]:
    """Coverage and shared-entity edges for every store that has a graph scope.

    ONE engram-graph-query `evidence` call for the owned stores that have memories on disk
    (graphiti answers per tenant group, sqlite per store; the binary decides). Per store with
    an ok row, a file is

      absent from the row  -> unindexed
      partial              -> incomplete   (the graph has a record but not the content)
      indexed + edited     -> stale        (sha256 against the writer state, else mtime)
      indexed              -> indexed

    A store no tenant owns, and a store whose row failed, keeps "unknown"; only failures
    (and an unreachable helper or binary) warn. Edges join memories of ONE store: none
    crosses a store or a tenant."""
    warnings: list[str] = []
    by_store: dict[str, list[dict]] = {}
    for node in nodes:
        by_store.setdefault(node["project"], []).append(node)
    for node in nodes:
        node["entityCount"] = 0
    targets = _graph_slugs(by_store)
    if not targets:
        return [], warnings
    rows, why = _graph_call("evidence", targets)
    if why:
        return [], [_unavailable_warning(why)]
    edges: list[dict] = []
    failed: dict[str, list[str]] = {}
    for slug in targets:
        row = rows.get(slug)
        problem, reason = _row_problem(row)
        if problem == "unowned":
            continue
        if problem:
            failed.setdefault(reason, []).append(slug)
            continue
        evidence = {entry["file"]: entry for entry in row.get("files") or []
                    if isinstance(entry, dict) and isinstance(entry.get("file"), str)}
        store = PROJECTS_ROOT / slug / "memory"
        node_entities: dict[str, set[str]] = {}
        for node in by_store[slug]:
            entry = evidence.get(node["file"])
            if entry is None:
                node["indexStatus"] = "unindexed"
                continue
            state = entry.get("state")
            if state == "partial":
                node["indexStatus"] = "incomplete"
            elif state == "indexed":
                node["indexStatus"] = ("stale" if _gq.is_stale(store / node["file"], entry) is True
                                       else "indexed")
            else:
                continue            # a state this atlas does not know stays "unknown"
            node_entities[node["id"]] = {e for e in entry.get("entities") or []
                                         if isinstance(e, str) and e}
        edges += _shared_entity_edges(by_store[slug], node_entities)
    for reason, slugs in failed.items():
        warnings.append(_unavailable_warning(reason, len(slugs)))
    return edges, warnings


def _shared_entity_edges(nodes: list[dict], node_entities: dict[str, set[str]]) -> list[dict]:
    """Edges between the memories of ONE store (`nodes` and `node_entities` are that
    store's); the hub cap is per store too."""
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
    counts = {"indexed": 0, "unindexed": 0, "stale": 0, "incomplete": 0, "unknown": 0}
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
    # Shown as the canonical name when the helper knows the spelling (`graphiti_compat`
    # is `graphiti`), the raw value otherwise: the same view the Rust editor returns.
    if _addons and hasattr(_addons, "canonical_graph_addon"):
        graph_backend = _addons.canonical_graph_addon(graph_backend) or graph_backend
    return {
        "backend": cfg.get("backend", ""),
        "llama_cpp": {key: llama.get(key, "") for key in ("url", "model", "timeout_seconds")},
        "embed": {key: embed.get(key, "") for key in ("provider", "url", "model", "dim")},
        # sqlite, matching Config::default_graph_backend and the daemon.
        "graph": {"backend": graph_backend},
    }


def _same_graph_addon(requested: str, current: dict) -> bool:
    """Whether `requested` is the file's own graph selection: the same value, or a
    spelling that resolves to the same add-on (`graphiti_compat` and `graphiti`). An
    unknown current value is unchanged only when sent back exactly."""
    shown = _editable_config(current)["graph"]["backend"]
    if requested == shown:
        return True
    if not _addons:
        return False
    raw = _addons.graph_raw(current)
    if requested == raw:
        return True
    addon = _addons.canonical_graph_addon(requested)
    return addon is not None and addon == _addons.canonical_graph_addon(raw)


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
        requested = str(incoming_graph["backend"]).strip()
        if not _same_graph_addon(requested, current):
            # Changing the add-on needs the Rust editor: it knows what this build contains,
            # asks for the confirmation and writes the right key. This fallback spawns
            # nothing, so it only saves an unchanged selection.
            raise HTTPException(
                400, "changing the graph add-on needs the Rust API, which is unreachable")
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
    # No graph key is written: this fallback accepts only an unchanged graph selection
    # (`_validate_config_patch`), and an unchanged selection touches nothing, exactly as
    # the Rust writer. A change goes through the Rust API.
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
                           ("restart_required", "restartRequired"), ("graph_addons", "graphAddons"),
                           ("graph_switch", "graphSwitch")):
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


def _wiki_helper() -> bool:
    """Whether the installed engram_addons.py knows the wiki add-on. One that predates
    it is the old-helper case: the wiki then counts as on wherever a tenant has a vault,
    which is what Atlas showed before the add-on existed."""
    return bool(_addons) and all(
        hasattr(_addons, name) for name in ("wiki_on", "wiki_mode", "wiki_raw", "wiki_problem"))


def _wiki_tenant_on(cfg: dict, name: str, has_vault: bool) -> bool:
    """Whether the wiki is on for one tenant (addons.wiki and the tenant's vault)."""
    return bool(_addons.wiki_on(cfg, name)) if _wiki_helper() else has_vault


def _wiki_report(cfg: dict, effective: bool) -> dict:
    """The install-wide `wiki` block of /api/atlas/tenants. `mode` is auto | true | false,
    or null for a value that is not a mode (and with an old helper); `raw` is the
    canonical word or the trimmed text; `effective` is whether the wiki is on for at
    least one tenant, as the caller counted it; `problem` is why the wiki cannot do what
    the config asks, or null."""
    if not _wiki_helper():
        return {"mode": None, "raw": None, "effective": effective, "problem": None}
    return {"mode": _addons.wiki_mode(cfg), "raw": _addons.wiki_raw(cfg),
            "effective": effective, "problem": _addons.wiki_problem(cfg)}


def _addons_binary() -> Path:
    """The installed engram-app, from ENGRAM_BIN like every other helper Atlas runs: the
    registry it reports is the one the running install was built with, never a checkout's."""
    return ENGRAM_BIN / "rust" / "engram-app"


def _addons_listing() -> dict:
    """`engram-app addons list --json` for the live config, or an `available: false`
    payload saying why. The command never fails on a bad config (the failure is part of
    its report), so a non-zero exit or unparsable output means a missing or old binary."""
    binary = _addons_binary()
    unavailable = {"available": False, "binary": str(binary), "registry_version": None,
                   "addons": [], "config": None}
    if not (binary.is_file() and os.access(binary, os.X_OK)):
        return {**unavailable, "warning": "%s is missing; re-run install.sh" % binary}
    try:
        done = subprocess.run([str(binary), "--config", str(_config_path()), "addons", "list", "--json"],
                              capture_output=True, text=True, timeout=_ADDONS_TIMEOUT_S, check=False)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return {**unavailable, "warning": "engram-app addons list failed: %s" % str(exc)[:160]}
    try:
        report = json.loads(done.stdout) if done.returncode == 0 else None
    except ValueError:
        report = None
    if not isinstance(report, dict) or not isinstance(report.get("addons"), list):
        detail = (done.stderr or done.stdout).strip().splitlines()[-1:] or ["no output"]
        return {**unavailable, "warning": "engram-app predates `addons list` or failed (exit %d): %s"
                % (done.returncode, detail[0][:160])}
    return {"available": True, "binary": str(binary), "warning": None,
            "registry_version": report.get("registry_version"),
            "addons": report["addons"], "config": report.get("config")}


@app.get("/api/atlas/addons")
def atlas_addons():
    """The add-on registry of the installed binaries: every add-on (kind, name, summary,
    contract version, capabilities, services, install deps, Cargo feature, aliases),
    whether this build includes it (`compiled`) and whether engram.yaml selects it
    (`selected`), plus the config's graph and wiki selection. Read-only; asked at most
    once per _ADDONS_TTL."""
    global _addons_cache
    now = time.monotonic()
    if _addons_cache and now - _addons_cache[0] < _ADDONS_TTL:
        return _addons_cache[1]
    listing = _addons_listing()
    _addons_cache = (now, listing)
    return listing


# ---- recall health (the `log` observe add-on) -----------------------------------------
# One JSON line per recall in <log dir>/observe/recall.jsonl (crates/engram-hybrid
# src/observe.rs owns the schema: counts, durations and closed words, never prompt or
# memory text). This summarises it; it never writes it.
_recall_health_cache: dict[str, tuple[float, dict]] = {}
_RECALL_HEALTH_TTL = 10.0
_RECALL_HEALTH_KEYS = 16
_RECALL_LOG_READ_MAX = 24 << 20      # bytes read per file: far above the 8 MiB rotation cap
_RECALL_WINDOW_MAX_S = 30 * 86400
_RECALL_LEGS = ("keyword", "vector", "graph")
_RECALL_BUCKETS = (300, 900, 1800, 3600, 7200, 21600, 43200, 86400)
_WINDOW_UNITS = {"m": 60, "h": 3600, "d": 86400}


def _observe_dir() -> Path:
    """Where the Rust side writes telemetry: ENGRAM_LOG_DIR, else <engram home>/logs."""
    base = (os.environ.get("ENGRAM_LOG_DIR") or "").strip()
    return (Path(base) if base else ENGRAM_BIN / "logs") / "observe"


def _parse_window(text: str) -> tuple[str, int]:
    """'24h' | '90m' | '7d' (or bare seconds) -> (canonical text, seconds); anything else,
    or a window over 30 days, is the 24 h default."""
    raw = (text or "").strip().lower()
    match = re.fullmatch(r"(\d{1,5})([mhd]?)", raw)
    if match:
        seconds = int(match.group(1)) * _WINDOW_UNITS.get(match.group(2) or "", 1)
        if 60 <= seconds <= _RECALL_WINDOW_MAX_S:
            return raw, seconds
    return "24h", 86400


def _percentile(sorted_values: list, fraction: float):
    """Nearest-rank percentile of an ascending list; None when empty."""
    if not sorted_values:
        return None
    rank = max(1, int(-(-fraction * len(sorted_values) // 1)))
    return sorted_values[min(rank, len(sorted_values)) - 1]


def _recall_log_lines(directory: Path, since: float):
    """Parsed records at or after `since` from recall.jsonl.1 then recall.jsonl, plus the
    count of lines that were not records. Each file is read through a size cap, from its
    tail, so a runaway file cannot cost unbounded memory."""
    records, skipped = [], 0
    for name in ("recall.jsonl.1", "recall.jsonl"):
        path = directory / name
        try:
            with open(path, "rb") as handle:
                size = path.stat().st_size
                if size > _RECALL_LOG_READ_MAX:
                    handle.seek(size - _RECALL_LOG_READ_MAX)
                    handle.readline()          # a partial line
                data = handle.read()
        except OSError:
            continue
        for raw in data.splitlines():
            if not raw.strip():
                continue
            try:
                record = json.loads(raw)
            except ValueError:
                skipped += 1
                continue
            if not isinstance(record, dict) or not isinstance(record.get("v"), int) \
                    or not isinstance(record.get("ts"), (int, float)):
                skipped += 1
                continue
            if record["ts"] >= since:
                records.append(record)
    return records, skipped


def _observe_hint(directory: Path) -> tuple[bool | None, str]:
    """(is the log add-on on?, what to tell the operator) for a log that is absent or
    holds nothing in the window. None = the installed helper cannot say."""
    enabled = None
    try:
        cfg = base.memory_ai.load()
        if _addons is not None and hasattr(_addons, "observe_enabled"):
            enabled = bool(_addons.observe_enabled(cfg, "log"))
    except Exception:
        enabled = None
    path = directory / "recall.jsonl"
    if enabled is False:
        return enabled, ("Recall telemetry is off. Set `addons: {observe: [log]}` in engram.yaml "
                         "(add `prometheus` for GET /metrics); each recall then appends one "
                         "content-free line to %s." % path)
    if enabled is None:
        return enabled, ("No recall telemetry found at %s. It is written when `addons.observe` "
                         "lists `log` (this install's engram_addons.py cannot say whether it does)."
                         % path)
    return enabled, ("The log add-on is on, but %s has no recalls in this window yet. A recall "
                     "from the prompt hook, the MCP server or the API writes the first line." % path)


def _recall_summary(records: list, now: float, window_s: int, skipped: int) -> dict:
    first = min((r["ts"] for r in records), default=now)
    span = max(60.0, min(float(window_s), now - first))
    sources: dict[str, int] = {}
    outcomes = {"ok": 0, "timeout": 0, "error": 0}
    totals: list = []
    legs = {name: {"status": {k: 0 for k in ("ok", "timeout", "error", "skipped", "disabled")},
                   "ms": [], "hits": 0} for name in _RECALL_LEGS}
    failures: dict[tuple, int] = {}
    floor_counts = [0, 0, 0]
    floor_recalls = results = scored = 0
    bucket_s = next((b for b in _RECALL_BUCKETS if b * 24 >= window_s), _RECALL_BUCKETS[-1])
    series: dict[int, dict] = {}
    for record in records:
        source = record.get("source") if record.get("source") in ("hook", "mcp", "api") else "other"
        sources[source] = sources.get(source, 0) + 1
        outcome = record.get("outcome") if record.get("outcome") in outcomes else "ok"
        outcomes[outcome] += 1
        if isinstance(record.get("total_ms"), (int, float)):
            totals.append(record["total_ms"])
        degraded = outcome != "ok"
        if outcome != "ok":
            key = ("recall", outcome, str(record.get("error") or outcome))
            failures[key] = failures.get(key, 0) + 1
        for name in _RECALL_LEGS:
            leg = (record.get("legs") or {}).get(name)
            if not isinstance(leg, dict):
                continue
            status = leg.get("status") if leg.get("status") in legs[name]["status"] else None
            if status is None:
                continue
            legs[name]["status"][status] += 1
            if status in ("ok", "timeout", "error"):
                if isinstance(leg.get("ms"), (int, float)):
                    legs[name]["ms"].append(leg["ms"])
                legs[name]["hits"] += int(leg.get("hits") or 0) if status == "ok" else 0
            if status in ("timeout", "error"):
                degraded = True
                key = (name, status, str(leg.get("reason") or status))
                failures[key] = failures.get(key, 0) + 1
        floor = record.get("floor")
        if isinstance(floor, dict):
            floor_recalls += 1
            for slot, key in enumerate(("kept", "dropped", "unknown")):
                floor_counts[slot] += int(floor.get(key) or 0)
        if outcome == "ok":
            results += int(record.get("results") or 0)
            scored += int(record.get("scored") or 0)
        bucket = int(record["ts"] // bucket_s) * bucket_s
        point = series.setdefault(bucket, {"ts": bucket, "recalls": 0, "degraded": 0})
        point["recalls"] += 1
        point["degraded"] += 1 if degraded else 0
    leg_rows = {}
    for name, data in legs.items():
        ran = sum(data["status"][k] for k in ("ok", "timeout", "error"))
        ms = sorted(data["ms"])
        leg_rows[name] = {
            "status": data["status"], "runs": ran,
            "p50_ms": _percentile(ms, 0.5), "p95_ms": _percentile(ms, 0.95),
            "timeout_rate": round(data["status"]["timeout"] / ran, 4) if ran else None,
            "error_rate": round(data["status"]["error"] / ran, 4) if ran else None,
            "avg_hits": round(data["hits"] / data["status"]["ok"], 2) if data["status"]["ok"] else None,
        }
    failure_rows = [{"leg": leg, "status": status, "reason": reason, "count": count,
                     "share": round(count / len(records), 4)}
                    for (leg, status, reason), count in
                    sorted(failures.items(), key=lambda item: (-item[1], item[0]))[:6]]
    judged = sum(floor_counts)
    totals.sort()
    return {
        "recalls": len(records), "span_seconds": int(span),
        "per_hour": round(len(records) / (span / 3600.0), 2),
        "sources": sources, "outcomes": outcomes,
        "total_ms": {"p50": _percentile(totals, 0.5), "p95": _percentile(totals, 0.95)},
        "legs": leg_rows,
        "floor": {"recalls": floor_recalls, "kept": floor_counts[0], "dropped": floor_counts[1],
                  "unknown": floor_counts[2],
                  "unknown_rate": round(floor_counts[2] / judged, 4) if judged else None},
        "unscored_rate": round(1 - scored / results, 4) if results else None,
        "top_failure": failure_rows[0] if failure_rows else None,
        "failures": failure_rows,
        "bucket_seconds": bucket_s,
        "series": [series[key] for key in sorted(series)],
        "skipped_lines": skipped,
    }


def _recall_health(window: str) -> dict:
    label, window_s = _parse_window(window)
    directory = _observe_dir()
    now = time.time()
    records, skipped = _recall_log_lines(directory, now - window_s)
    out = {"available": False, "window": label, "window_seconds": window_s,
           "path": str(directory / "recall.jsonl"), "generated_at": int(now),
           "enabled": None, "hint": None}
    if not records:
        out["enabled"], out["hint"] = _observe_hint(directory)
        out["skipped_lines"] = skipped
        return out
    out.update({"available": True, "enabled": True, **_recall_summary(records, now, window_s, skipped)})
    return out


@app.get("/api/atlas/recall-health")
def atlas_recall_health(window: str = Query("24h")):
    """What the recall telemetry log says about recall health over `window` (30m, 24h,
    7d; at most 30 days): per-leg p50/p95 latency and timeout/error rates, the share of
    floor decisions that were "unknown" (no cosine, because the vector leg failed),
    recalls per hour, the commonest failure and a time series. Read-only and
    content-free. Without a log (the `log` add-on is off, or nothing was recalled in the
    window) it answers `available: false` and a `hint`, like /api/atlas/addons."""
    # Keyed by the window as parsed (every invalid spelling is the one 24 h default), and
    # bounded: expired entries are dropped and at most _RECALL_HEALTH_KEYS are kept, so
    # arbitrary query strings can neither grow the cache nor bypass it.
    label, _ = _parse_window(window if isinstance(window, str) else "24h")
    now = time.monotonic()
    cached = _recall_health_cache.get(label)
    if cached and now - cached[0] < _RECALL_HEALTH_TTL:
        return cached[1]
    report = _recall_health(label)
    for key in [k for k, (at, _) in _recall_health_cache.items() if now - at >= _RECALL_HEALTH_TTL]:
        _recall_health_cache.pop(key, None)
    while len(_recall_health_cache) >= _RECALL_HEALTH_KEYS:
        _recall_health_cache.pop(min(_recall_health_cache, key=lambda k: _recall_health_cache[k][0]))
    _recall_health_cache[label] = (now, report)
    return report


@app.get("/api/atlas/tenants")
def atlas_tenants():
    """The configured tenants and, for each, the memory stores (slugs) it owns,
    its Qdrant collections, Graphiti group, vault, memory count, whether the wiki
    add-on is on for it (`wiki`) and, only then, the URL of its SilverBullet vault
    (wiki-<name>.<suffix>; null otherwise). The install-wide `wiki` block carries
    the mode. Read-only: `addons.wiki` is shown, never edited, here. Degrades to an
    untenanted payload if the tenant module is absent or no tenants are defined —
    atlas is fully usable untenanted."""
    try:
        cfg = base.memory_ai.load()
    except Exception:
        cfg = {}
    suffix = _wiki_suffix(cfg)
    if _tenant is None or not _tenant.tenancy_enabled(cfg):
        return {"enabled": False, "legacy": True, "suffix": suffix, "tenants": [],
                "wiki": _wiki_report(cfg, False)}
    counts = {project_dir.name: len(_memory_files(project_dir))
              for project_dir in _project_dirs()}
    out = []
    try:
        for name in _tenant.names(cfg):
            t = _tenant.resolve(cfg, name)
            slugs = [str(s) for s in t.slugs]
            wiki_on = _wiki_tenant_on(cfg, name, bool(t.vault))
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
                "wiki": wiki_on,
                "wiki_url": f"https://wiki-{name}.{suffix}" if wiki_on else None,
            })
    except Exception as exc:
        return {"enabled": True, "legacy": False, "suffix": suffix,
                "tenants": out, "warning": str(exc)[:180],
                "wiki": _wiki_report(cfg, any(row["wiki"] for row in out))}
    return {"enabled": True, "legacy": False, "suffix": suffix, "tenants": out,
            "wiki": _wiki_report(cfg, any(row["wiki"] for row in out))}


UNASSIGNED_HINT = (
    "To give one of these stores to a tenant, add its slug to that tenant's `slugs:` list in "
    "engram.yaml (CONFIG.md, \"Tenants: agent identities\"), then reindex it into the tenant's "
    "collection (`engram-index --slug <slug>`) and re-sync its graph "
    "(`engram-native-graph-sync`); see \"Migrating existing stores\". A slug that two tenants "
    "claim fails config validation. Until then nothing recalls, indexes or graphs this store "
    "under a tenant, and it is never adopted by one."
)


def _store_modified(project_dir: Path):
    """Newest mtime (epoch seconds) among a store's memories, or None when it has none."""
    newest = None
    for path in _memory_files(project_dir):
        try:
            mtime = path.stat().st_mtime
        except OSError:
            continue        # vanished between the listing and the stat
        if newest is None or mtime > newest:
            newest = mtime
    return int(newest) if newest is not None else None


@app.get("/api/atlas/unassigned-stores")
def atlas_unassigned_stores():
    """Memory stores under the projects dir that no tenant in engram.yaml owns: `slug`,
    `label`, memory `count` and `modified` (newest memory, epoch seconds; null for an
    empty store), newest first. A tenanted install refuses to recall, index or graph such
    a store, so it is otherwise invisible. Read-only: nothing here assigns one; `hint`
    says how to. `enabled` is false on an untenanted install, where the legacy tenant owns
    every store and none is unassigned."""
    tenanted, owner = _ownership()
    if not tenanted:
        return {"enabled": False, "stores": [], "count": 0, "memories": 0,
                "hint": "No tenants are configured, so the legacy install owns every store "
                        "and none is unassigned."}
    stores = []
    for project_dir in _project_dirs():
        if owner(project_dir.name):
            continue
        stores.append({"slug": project_dir.name, "label": _project_label(project_dir.name),
                       "count": len(_memory_files(project_dir)),
                       "modified": _store_modified(project_dir)})
    stores.sort(key=lambda row: (row["modified"] is None, -(row["modified"] or 0), row["slug"]))
    return {"enabled": True, "stores": stores, "count": len(stores),
            "memories": sum(row["count"] for row in stores), "hint": UNASSIGNED_HINT}


def _synced_files_cached(slugs: list[str]) -> tuple[dict, str]:
    """({slug: row}, why) from `synced-files`, asked at most once per _PENDING_TTL for the
    same set of stores (the Pending page polls every 5 s). A failed ask is cached too: a
    missing binary or a down Neo4j must not turn every poll into a spawn."""
    global _pending_cache
    key = tuple(sorted(slugs))
    now = time.monotonic()
    if _pending_cache and _pending_cache[0] == key and now - _pending_cache[1] < _PENDING_TTL:
        return _pending_cache[2]
    answer = _graph_call("synced_files", list(key), timeout_ms=_PENDING_TIMEOUT_MS)
    _pending_cache = (key, now, answer)
    return answer


@app.get("/api/atlas/pending")
def atlas_pending():
    """Backlog of queued daemon work, per store (slug) and rolled up by tenant.

    These are the jobs that PRODUCE the calls on this page. `graph` is the
    graph-harvest backlog: on-disk memories not yet extracted into the graph —
    each becomes a `harvest`-role generation call when the graph sync reaches it.
    `stale` is already-graphed memories edited since harvest, so they need
    re-extraction, measured for every store with a graph scope (sha256 against the
    writer state, else mtime against the sync time); `stale_unmeasured` counts the
    graphed files for which neither is recorded. `staging` is memories awaiting
    consolidation (a distill call) and `quarantine` memories awaiting review.
    EVERY store is returned (even fully-drained ones) so the operator can confirm
    nothing is hidden; a store no tenant owns has `graph_scope: false`. Read-only,
    derived from on-disk state and one cached `synced-files` call; a graph that
    cannot be asked gives zeros for the affected stores, `graph_known: false` on
    each of them (counted in `totals.graph_unknown_stores`) and a `warnings` entry
    rather than a 500; the zeros mean "unmeasured", never "drained"."""
    ownership = _ownership()
    owner = ownership[1]
    project_dirs = _project_dirs()
    listing = {d.name: {p.name for p in _memory_files(d)} for d in project_dirs}
    targets = _graph_slugs([slug for slug, names in listing.items() if names], ownership)
    rows, why = _synced_files_cached(targets) if targets else ({}, "")
    warnings: list[str] = []
    if why:
        warnings.append(_unavailable_warning(why))
    failed: dict[str, int] = {}
    stores = []
    totals = {"graph": 0, "stale": 0, "stale_unmeasured": 0, "staging": 0, "quarantine": 0,
              "pending": 0, "graph_unknown_stores": 0}
    tenant_rollup: dict[str, dict] = {}
    sendable = set(_graph_slugs(listing, ownership))
    for project_dir in project_dirs:
        slug = project_dir.name
        names = listing[slug]
        on_disk = len(names)
        graph_scope = slug in sendable
        done: set[str] = set()
        stale = unmeasured = 0
        graph_known = True
        if slug in targets and not why:
            problem, reason = _row_problem(rows.get(slug))
            if problem == "failed":
                graph_known = False
                failed[reason] = failed.get(reason, 0) + 1
            elif problem == "unowned":
                graph_scope = False
            else:
                synced = {f["file"]: f for f in rows[slug].get("files") or []
                          if isinstance(f, dict) and isinstance(f.get("file"), str)}
                done = set(synced)
                for name in done & names:
                    verdict = _gq.is_stale(project_dir / "memory" / name, synced[name])
                    if verdict is True:
                        stale += 1
                    elif verdict is None:
                        unmeasured += 1
        elif slug in targets:
            graph_known = False         # the whole ask failed; the warning says so
        graphed = len(done & names)
        # true set-difference, not a count subtraction. A store whose graph could not be
        # asked is zero, never "everything pending": the warning carries the failure.
        graph_pending = len(names - done) if graph_known else 0
        staging = _area_count(project_dir, ".staging")
        quarantine = _area_count(project_dir, ".quarantine")
        pending_total = graph_pending + stale + staging + quarantine
        tenant = owner(slug)
        totals["graph"] += graph_pending
        totals["stale"] += stale
        totals["stale_unmeasured"] += unmeasured
        totals["staging"] += staging
        totals["quarantine"] += quarantine
        totals["pending"] += pending_total
        if not graph_known:
            totals["graph_unknown_stores"] += 1
        stores.append({
            "slug": slug,
            "label": _project_label(slug),
            "tenant": tenant,
            "on_disk": on_disk,
            "graphed": graphed,
            "graph_pending": graph_pending,
            "stale": stale,
            "stale_unmeasured": unmeasured,
            "graph_scope": graph_scope,
            "graph_known": graph_known,
            "staging": staging,
            "quarantine": quarantine,
            "pending_total": pending_total,
        })
        key = tenant or "—"
        bucket = tenant_rollup.get(key)
        if bucket is None:
            tenant_rollup[key] = bucket = {"tenant": tenant, "label": tenant or "Untenanted",
                                           "stores": 0, "graph": 0, "stale": 0,
                                           "stale_unmeasured": 0, "staging": 0,
                                           "quarantine": 0, "pending_total": 0,
                                           "graph_unknown_stores": 0}
        bucket["stores"] += 1
        if not graph_known:
            bucket["graph_unknown_stores"] += 1
        bucket["graph"] += graph_pending
        bucket["stale"] += stale
        bucket["stale_unmeasured"] += unmeasured
        bucket["staging"] += staging
        bucket["quarantine"] += quarantine
        bucket["pending_total"] += pending_total
    for reason, count in failed.items():
        warnings.append(_unavailable_warning(reason, count))
    # Pending-first, then by name, so the operator sees work up top but can still
    # scroll to confirm the drained stores are present.
    stores.sort(key=lambda r: (-r["pending_total"], r["slug"]))
    tenants = sorted(tenant_rollup.values(), key=lambda t: (-t["pending_total"], t["label"]))
    return {"totals": totals, "stores": stores, "tenants": tenants, "warnings": warnings}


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
