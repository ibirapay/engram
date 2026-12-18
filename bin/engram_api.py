#!/usr/bin/env python3
"""engram_api.py — local-first FastAPI backend for the engram GUI.

Binds 127.0.0.1 only — your memories never leave the machine. It is a *view* over
the engine: every mutation calls the same gated scripts the CLI uses
(save_memory.sh / delete_memory.sh), so the GUI cannot bypass the safety model.

Run it via `engram-ui.sh` (which picks the graph venv python so graph endpoints
work). Endpoints under /api/*; the SPA (ui/index.html) is served at /.
"""
from __future__ import annotations
import json
import os
import re
import subprocess
import sys
from pathlib import Path

HOME = Path.home()
ENGRAM_BIN = Path(os.environ.get("ENGRAM_BIN", HOME / ".claude"))
GRAPH_DB = Path(os.environ.get("ENGRAM_GRAPH_DB", ENGRAM_BIN / "index" / "graph.db"))
ENGRAM_VECTOR = Path(os.environ.get("ENGRAM_VECTOR", ENGRAM_BIN / "vector"))
UI_DIR = Path(os.environ.get("ENGRAM_UI_DIR", Path(__file__).resolve().parent.parent / "ui"))

sys.path.insert(0, str(ENGRAM_BIN))
# The optional vector store modules live in ~/.claude/vector — make them importable
# so the API can query Qdrant in-process (it runs under the graph venv, which has
# qdrant-client when installed with --vector).
if str(ENGRAM_VECTOR) not in sys.path:
    sys.path.insert(0, str(ENGRAM_VECTOR))
import memory_ai  # noqa: E402

# The graph is read through `engram-graph-query` (bin/engram_graph_query.py), never from
# the SQLite file here: one implementation of the (tenant, slug)-scoped reads, in Rust,
# for every graph add-on. Both imports are guarded so an install whose bin/ predates the
# helper still serves everything else; the graph routes then answer 503 and say why.
try:
    import engram_graph_query as _gq
except Exception as _gq_error:  # pragma: no cover - exercised through the 503 path
    _gq = None
    _GQ_IMPORT_ERROR = str(_gq_error)
try:
    import engram_addons as _addons
except Exception:  # pragma: no cover
    _addons = None

try:
    from fastapi import FastAPI, HTTPException, Body
    from fastapi.responses import FileResponse, JSONResponse, PlainTextResponse
except ImportError:
    sys.exit("fastapi not installed — `pip install fastapi uvicorn` (the installer puts it in the graph venv)")

NAME_RE = re.compile(r"^[A-Za-z0-9._-]+\.md$")   # path-traversal guard


def _slug() -> str:
    return os.environ.get("CLAUDE_MEMORY_SLUG") or str(HOME).replace("/", "-")

def STORE() -> Path:
    return HOME / ".claude" / "projects" / _slug() / "memory"

def _frontmatter(text: str) -> dict:
    meta = {}
    if text.startswith("---"):
        end = text.find("\n---", 3)
        if end != -1:
            for ln in text[3:end].splitlines():
                m = re.match(r"^([A-Za-z_]+):\s*(.*)$", ln)
                if m:
                    meta[m.group(1)] = m.group(2).strip().strip('"')
                elif re.match(r"^\s+type:\s*", ln):  # nested metadata.type
                    meta["type"] = ln.split("type:", 1)[1].strip().strip('"')
    return meta

def _safe(fname: str) -> str:
    if not NAME_RE.match(fname or ""):
        raise HTTPException(400, "invalid filename")
    return fname

def _engine_python() -> str:
    return sys.executable


# ---- optional vector store helpers (degrade gracefully when off/unreachable) ----
def _vector_python() -> str:
    """Python that can run vector_sync.py (needs qdrant-client): the vector venv if
    present, the ENGRAM_VECTOR_PYTHON override, else this interpreter."""
    cand = os.environ.get("ENGRAM_VECTOR_PYTHON") or str(ENGRAM_VECTOR / "venv" / "bin" / "python")
    return cand if Path(cand).exists() else sys.executable

def _vector_filters(mtype: str = ""):
    """Build a Qdrant payload filter from a `type` arg + the default slug scope."""
    cfg = memory_ai.load()
    f = {}
    if mtype:
        f["type"] = mtype
    if memory_ai.scope_to_slug(cfg):
        try:
            from vector_store import slug
            f["slug"] = slug()
        except Exception:
            pass
    return f or None

def _vector_store():
    """Build an EngramVectorStore, or raise (VectorUnavailable / ImportError / conn
    error). Callers catch and return a graceful notice."""
    from vector_config import VectorUnavailable
    cfg = memory_ai.load()
    if not memory_ai.vector_enabled(cfg):
        raise VectorUnavailable("vector_store disabled (or local_enabled false)")
    from vector_store import EngramVectorStore
    s = EngramVectorStore(cfg)
    s.ensure_collection()
    return s

def _vector_not_python(cfg):
    """Why the Python vector tooling does not serve this config, or None (Qdrant).
    With `addons.vector: sqlite` the index is the Rust indexers' and recall's; there is
    no Qdrant to probe and nothing here to open, so say so instead of reporting "down"."""
    if _addons is None:
        return None
    name = _addons.vector_addon(cfg)
    if name == "qdrant":
        return None
    if name is None:
        return _addons.vector_refusal(cfg)
    return (f"addons.vector is '{name}': the {name} store is written by the Rust indexers and "
            f"searched by engram-rust recall; this dashboard's Python vector tooling is Qdrant-only")


def _vector_summary(cfg) -> dict:
    """Vector-store status for the dashboard, tenant-tolerant.

    EngramVectorStore resolves a single tenant in its constructor, so on a
    tenanted install the tenant-LESS dashboard process (engram-ui sets no
    ENGRAM_TENANT) could not get stats and reported Qdrant as *down* — a false
    negative, since "is Qdrant up and how many vectors does it hold" needs no
    identity. When a single tenant IS resolvable (no `tenants:` block, or
    ENGRAM_TENANT set) the exact per-collection stats are returned unchanged;
    otherwise we sum every tenant's memory collection through a tenant-free
    client. A genuinely unreachable Qdrant still raises VectorUnavailable."""
    import vector_config as vc
    import engram_tenant
    try:
        return {"reachable": True, **_vector_store().stats()}
    except vc.VectorUnavailable:
        raise                      # Qdrant down / vector disabled: a real outage
    except Exception:
        # Most likely: tenancy is on but no tenant is selected. If that is NOT
        # the reason, re-raise so the caller reports the true error.
        if not engram_tenant.tenancy_enabled(cfg):
            raise
    client = vc.build_client(cfg)  # raises VectorUnavailable if Qdrant is truly down
    per, total = [], 0
    for name in engram_tenant.names(cfg):
        collection = vc.collection_name(cfg, name)
        try:
            count = client.count(collection_name=collection, exact=True).count
        except Exception:
            count = 0
        per.append({"tenant": name, "collection": collection, "points": count})
        total += count
    return {"reachable": True, "points": total, "dim": vc.dim(cfg),
            "scope": "all tenants", "tenants": per}

app = FastAPI(title="engram", docs_url=None, redoc_url=None)
# Every route reads or writes memories/config, so every route needs the shared
# token (ENGRAM_API_TOKEN_FILE, default <engram home>/engram-api.token, 0600). A
# loopback bind alone is not a barrier: a web page can DNS-rebind its own name to
# 127.0.0.1. Scripts send `Authorization: Bearer <token>`; the browser signs in
# once at /login (a POST form) and gets an HttpOnly, SameSite=Strict cookie. Only the
# page shell (/ and /assets) and /login are public, so the login can load.
import hmac  # noqa: E402
import secrets  # noqa: E402
from fastapi import Request  # noqa: E402
from fastapi.responses import HTMLResponse, RedirectResponse  # noqa: E402

TOKEN_FILE = Path(os.environ.get("ENGRAM_API_TOKEN_FILE", ENGRAM_BIN / "engram-api.token"))
SESSION_COOKIE = "engram_session"


def api_token() -> str:
    """Read the token, creating it if this is the first server up. Written to a
    private temp file and link()ed into place, so a concurrent reader (the Rust
    API does the same) sees a complete token or none, never an empty file."""
    if not TOKEN_FILE.exists():
        temp = TOKEN_FILE.with_name(f".{TOKEN_FILE.name}.{os.getpid()}.{secrets.token_hex(16)}")
        fd = os.open(temp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "w") as handle:
            handle.write(secrets.token_hex(32) + "\n")
        try:
            os.link(temp, TOKEN_FILE)
        except FileExistsError:
            pass
        finally:
            temp.unlink()
    token = TOKEN_FILE.read_text().strip()
    if len(token) < 32:
        sys.exit(f"{TOKEN_FILE} is too short; delete it and restart to regenerate")
    return token


TOKEN = api_token()


def _authorized(request: Request) -> bool:
    header = request.headers.get("authorization", "")
    supplied = header[7:] if header.lower().startswith("bearer ") else request.cookies.get(SESSION_COOKIE, "")
    return hmac.compare_digest(supplied.encode(), TOKEN.encode())


@app.middleware("http")
async def require_token(request: Request, call_next):
    path = request.url.path
    if path in ("/", "/login") or path.startswith("/assets/") or _authorized(request):
        return await call_next(request)
    return JSONResponse({"detail": "unauthorized: sign in at /login"}, status_code=401)


# The token is never accepted in a URL: query strings land in browser history,
# reverse-proxy access logs and Referer headers. The form POSTs it in the body.
_NO_STORE = {"Cache-Control": "no-store", "Referrer-Policy": "no-referrer"}
_LOGIN_FORM = """<!doctype html><meta charset="utf-8"><title>engram sign in</title>
<form method="post" action="/login" style="font:16px system-ui;margin:4em auto;max-width:28em">
<p>Paste the token from <code>~/.claude/engram-api.token</code>.</p>
<input name="token" type="password" autocomplete="off" autofocus required style="width:100%">
<p><button type="submit">Sign in</button></p></form>"""


@app.get("/login")
def login_form():
    return HTMLResponse(_LOGIN_FORM, headers=_NO_STORE)


@app.post("/login")
async def login(request: Request):
    import urllib.parse
    token = urllib.parse.parse_qs((await request.body()).decode(errors="replace")).get("token", [""])[0]
    if not hmac.compare_digest(token.strip().encode(), TOKEN.encode()):
        return JSONResponse({"detail": "invalid token"}, status_code=401, headers=_NO_STORE)
    response = RedirectResponse("/", status_code=303, headers=_NO_STORE)
    response.set_cookie(SESSION_COOKIE, TOKEN, httponly=True, samesite="strict",
                        secure=request.url.scheme == "https", path="/")
    return response


@app.get("/api/health")
def health():
    out = {"backend": None, "graph": _graph_addon_name(), "daemon": None, "store": str(STORE()), "memories": 0}
    try:
        import engram_llm
        out.update(engram_llm.health(memory_ai.load()))
    except Exception as e:
        out["error"] = str(e)
    out["graph_db"] = GRAPH_DB.is_file()
    st = ENGRAM_BIN / "logs" / "daemon_state.json"
    if not st.exists():
        st = HOME / ".claude" / "logs" / "daemon_state.json"
    try:
        out["daemon"] = json.loads(st.read_text())
    except Exception:
        out["daemon"] = None
    try:
        out["memories"] = len([p for p in STORE().glob("*.md") if p.name != "MEMORY.md"])
    except Exception:
        pass
    # optional vector store summary (for the Dashboard card)
    cfg = memory_ai.load()
    if not memory_ai.vector_enabled(cfg):
        out["vector"] = {"enabled": False}
    elif _vector_not_python(cfg):
        out["vector"] = {"enabled": True, "addon": _addons.vector_raw(cfg), "reachable": None,
                         "note": _vector_not_python(cfg)}
    else:
        try:
            out["vector"] = {"enabled": True, "reachable": True, "points": _vector_summary(cfg)["points"]}
        except Exception as e:
            out["vector"] = {"enabled": True, "reachable": False, "error": str(e)[:200]}
    return out


@app.get("/api/memories")
def list_memories():
    store = STORE()
    items = []
    if store.exists():
        for p in sorted(store.glob("*.md")):
            if p.name == "MEMORY.md":
                continue
            fm = _frontmatter(p.read_text(errors="ignore"))
            items.append({"file": p.name, "name": fm.get("name", p.stem),
                          "description": fm.get("description", ""), "type": fm.get("type", "reference")})
    return {"memories": items}


@app.get("/api/memories/{fname}")
def get_memory(fname: str):
    p = STORE() / _safe(fname)
    if not p.exists():
        raise HTTPException(404, "not found")
    return {"file": fname, "content": p.read_text(errors="ignore")}


@app.post("/api/memories")
def save_memory(payload: dict = Body(...)):
    fname = _safe(payload.get("filename", ""))
    desc = (payload.get("description") or "").strip() or "(no description)"
    content = payload.get("content") or ""
    if not content.strip():
        raise HTTPException(400, "empty content")
    r = subprocess.run(["bash", str(ENGRAM_BIN / "save_memory.sh"), fname, desc],
                       input=content, text=True, capture_output=True)
    if r.returncode:
        raise HTTPException(500, (r.stderr or "save failed")[-400:])
    return {"ok": True, "file": fname, "out": r.stdout.strip()}


@app.delete("/api/memories/{fname}")
def delete_memory(fname: str):
    fname = _safe(fname)
    script = ENGRAM_BIN / "delete_memory.sh"
    if not script.exists():
        raise HTTPException(501, "delete_memory.sh not installed")
    r = subprocess.run(["bash", str(script), fname], capture_output=True, text=True)
    if r.returncode:
        raise HTTPException(500, (r.stderr or "delete failed")[-400:])
    return {"ok": True}


@app.get("/api/scores")
def scores():
    sp = ENGRAM_BIN / "memory_score.py"
    if not sp.exists():
        return {"scores": [], "note": "memory_score.py not installed"}
    r = subprocess.run([_engine_python(), str(sp), "--json"], capture_output=True, text=True, timeout=120)
    if r.returncode:
        return JSONResponse({"error": (r.stderr or "")[-400:]}, status_code=500)
    try:
        return {"scores": json.loads(r.stdout)}
    except Exception:
        return {"scores": [], "raw": r.stdout[-2000:]}


@app.get("/api/queues")
def queues():
    store = STORE()
    def listing(area):
        d = store / area
        return [p.name for p in sorted(d.glob("*.md"))] if d.exists() else []
    return {"staging": listing(".staging"), "quarantine": listing(".quarantine")}


@app.get("/api/skills")
def skills():
    base = HOME / ".claude" / "skills"
    out = {"installed": [], "pending": []}
    if base.exists():
        for d in sorted(base.iterdir()):
            if not d.is_dir() or d.name.startswith("."):
                continue
            sk = d / "SKILL.md"
            desc = ""
            if sk.exists():
                m = re.search(r"(?m)^description:\s*(.+)$", sk.read_text(errors="ignore"))
                desc = (m.group(1).strip().strip(">").strip() if m else "")[:300]
            out["installed"].append({"name": d.name, "description": desc})
        pend = base / ".pending"
        if pend.exists():
            out["pending"] = [p.name for p in sorted(pend.glob("*"))]
    return out


@app.get("/api/config")
def get_config():
    cfg = memory_ai.load()
    return {
        "backend": cfg.get("backend", ""),
        "vector_enabled": memory_ai.vector_enabled(cfg),
        "scope_to_slug": memory_ai.scope_to_slug(cfg),
        "redacted": True,
    }


# ---- vector store (optional Qdrant index) ---------------------------------
@app.get("/api/vector/stats")
def vector_stats():
    cfg = memory_ai.load()
    if not memory_ai.vector_enabled(cfg):
        return {"enabled": False}
    if _vector_not_python(cfg):
        # Not "down": there is no Qdrant to be down. `reachable` is null, `addon` says what
        # serves the leg, and the Atlas card shows it as embedded rather than as an outage.
        return {"enabled": True, "addon": _addons.vector_raw(cfg), "reachable": None,
                "note": _vector_not_python(cfg)}
    try:
        return {"enabled": True, **_vector_summary(cfg)}
    except Exception as e:
        return {"enabled": True, "reachable": False, "error": str(e)[:200]}


@app.get("/api/vector/search")
def vector_search(q: str, k: int = 8, type: str = ""):
    try:
        hits = _vector_store().search(q, k=k, filters=_vector_filters(type))
        return {"hits": hits}
    except Exception as e:
        return {"hits": [], "note": f"vector store unavailable: {str(e)[:200]}"}


@app.post("/api/vector/sync")
def vector_sync(payload: dict = Body(...)):
    mode = (payload.get("mode") or "insert").strip()
    if mode not in ("insert", "rebuild"):
        raise HTTPException(400, "mode must be 'insert' or 'rebuild'")
    not_python = _vector_not_python(memory_ai.load())
    if not_python:
        raise HTTPException(409, not_python)
    script = ENGRAM_VECTOR / "vector_sync.py"
    if not script.exists():
        raise HTTPException(501, "vector_sync.py not installed (run ./install.sh --vector)")
    flag = "--rebuild" if mode == "rebuild" else "--insert"
    r = subprocess.run([_vector_python(), str(script), flag],
                       capture_output=True, text=True, timeout=1800)
    if r.returncode:
        raise HTTPException(500, (r.stderr or "sync failed")[-400:])
    return {"ok": True, "mode": mode, "out": (r.stdout or "").strip()[-2000:]}


# ---- hybrid recall (RRF over graph + vector + keyword) --------------------
def _hybrid_fuse(graph_records, vector_hits, keyword_pairs, cfg, k):
    """Pure fusion core (no FastAPI/IO) — testable in isolation. Fuses three
    filename-keyed rankings via RRF and assembles display records."""
    import memory_fusion
    import memory_keyword
    rc = memory_ai.recall_cfg(cfg).get("hybrid", {})
    rankings = {"graph": [r["file"] for r in graph_records],
                "vector": [h["file"] for h in vector_hits],
                "keyword": [f for f, _ in keyword_pairs]}
    names, facts = {}, {}
    for r in graph_records:
        names.setdefault(r["file"], (r.get("name"), r.get("desc")))
        facts[r["file"]] = r.get("facts", [])
    for h in vector_hits:
        names.setdefault(h["file"], (h.get("name"), h.get("description")))
    fused = memory_fusion.fuse(rankings, k_rrf=int(rc.get("k_rrf", 60)),
                               weights=rc.get("weights"))[:k]
    results = []
    for d in fused:
        if d["file"] not in names:                  # keyword-only hit -> frontmatter
            nm, desc, _ = memory_keyword.meta(d["file"])
            names[d["file"]] = (nm, desc)
        nm, desc = names[d["file"]]
        results.append({"file": d["file"], "name": nm or d["file"],
                        "description": desc or "", "sources": d["sources"],
                        "facts": facts.get(d["file"], [])[:3]})
    return results


@app.get("/api/recall/hybrid")
def recall_hybrid(q: str, k: int = 6, type: str = ""):
    cfg = memory_ai.load()
    want = max(k * 2, 10)
    # vector leg (in-process; optional)
    vector_hits = []
    try:
        if memory_ai.vector_enabled(cfg):
            vector_hits = _vector_store().search(q, k=want, filters=_vector_filters(type))
    except Exception:
        pass
    # keyword leg (pure-python; effectively always available)
    try:
        import memory_keyword
        keyword_pairs = memory_keyword.rank(q, want, type or None)
    except Exception:
        keyword_pairs = []
    # graph leg: the facts live in the SQLite graph and are fused by the Rust recall
    # (engram-mcp / engram-recall); this Python fallback fuses vector + keyword only.
    graph_records = []
    results = _hybrid_fuse(graph_records, vector_hits, keyword_pairs, cfg, k)
    sources = sorted({s for r in results for s in r["sources"]})
    return {"query": q, "results": results, "sources_used": sources}


# ---- graph stats / neighbors: scoped by (tenant, slug) -----------------------------------
# The one-store API answers for ITS store: the owner of `_slug()` and that slug. The
# whole-install view is opt-in (`scope=all`) and never a guess: a backend that cannot
# answer is a 503, not a partial sum presented as a total.
_SKIPPED_KINDS = ("unowned_store", "invalid_slug")      # a store with no graph identity here
_SCOPE_KINDS = ("unowned_store", "invalid_slug", "foreign_slug")  # the caller named a bad scope


def _graph_addon_name() -> str:
    """The selected graph add-on (canonical name; the raw value when it is unknown)."""
    if _addons is None:
        return "unknown"
    try:
        raw = _addons.graph_raw(memory_ai.load(), os.environ)
        return _addons.canonical_graph_addon(raw) or raw
    except Exception:
        return "unknown"


def _tenant_arg():
    """ENGRAM_TENANT, passed to the binary as a cross-check for one-store reads only."""
    return (os.environ.get("ENGRAM_TENANT") or "").strip() or None


def _graph_verb(call, *args, **kwargs):
    """Run one engram_graph_query verb, mapping its exceptions to HTTP errors:
    usage gives 400, a refusal (add-on not built, verb unsupported) 501, anything
    that means the graph cannot be asked 503."""
    if _gq is None:
        raise HTTPException(503, "graph unavailable: engram_graph_query.py is not installed "
                                 "beside the API (%s); run install.sh" % _GQ_IMPORT_ERROR)
    kwargs.setdefault("config", memory_ai.CONFIG_PATH)
    kwargs.setdefault("engram_bin", ENGRAM_BIN)
    try:
        return getattr(_gq, call)(*args, **kwargs)
    except _gq.GraphQueryUsage as e:
        raise HTTPException(400, str(e))
    except _gq.GraphQueryRefused as e:
        raise HTTPException(501, str(e))
    except _gq.GraphQueryError as e:
        raise HTTPException(503, "graph unavailable: %s" % e)


def _row_error(row) -> str:
    error = row.get("error") if isinstance(row.get("error"), dict) else {}
    return str(error.get("message") or error.get("kind") or "the graph answered with an error")


def _raise_row(row) -> None:
    """A failed row of a one-store answer as an HTTP error."""
    error = row.get("error") if isinstance(row.get("error"), dict) else {}
    if error.get("kind") in _SCOPE_KINDS:
        raise HTTPException(400, _row_error(row))
    raise HTTPException(503, "graph unavailable: %s" % _row_error(row))


def _counts(stats) -> dict:
    """{episodes, entities, facts} as ints, or a 503: the document broke its contract."""
    keys = ("episodes", "entities", "facts")
    if not isinstance(stats, dict) or not all(
            isinstance(stats.get(k), int) and not isinstance(stats.get(k), bool) for k in keys):
        raise HTTPException(503, "graph unavailable: engram-graph-query returned malformed counts")
    return {k: stats[k] for k in keys}


def _on_disk_slugs() -> list:
    """Every store directory under <home>/.claude/projects, as Atlas lists them: a store
    reached through a symlink is the same memories, so the real directory wins."""
    root = HOME / ".claude" / "projects"
    if not root.exists():
        return []
    seen, out = set(), []
    for store in sorted(root.glob("*/memory"), key=lambda p: (p.is_symlink(), p)):
        if store.is_dir() and store.resolve() not in seen:
            seen.add(store.resolve())
            out.append(store.parent.name)
    return sorted(out)


@app.get("/api/graph/recall")
def graph_recall(q: str, k: int = 6):
    exe = ENGRAM_BIN / "rust" / "engram-recall"
    if not exe.exists():
        return PlainTextResponse("(graph recall unavailable — engram-recall is not installed)")
    r = subprocess.run([str(exe), q, "--k", str(k)], capture_output=True, text=True, timeout=120)
    return PlainTextResponse(r.stdout or (r.stderr or "(no output)")[-400:])


@app.get("/api/graph/stats")
def graph_stats(scope: str = "store"):
    """Graph counts. `scope=store` (default) is the active store: the owner of the
    store this API serves and its slug. A tenant-wide add-on (graphiti) answers for the
    tenant's whole group and says so in `scope.granularity`. `scope=all` is every store
    on disk, with `totals` that count each distinct scope once."""
    if scope not in ("store", "all"):
        raise HTTPException(400, "scope must be 'store' or 'all', not %r" % scope)
    if scope == "all":
        return _graph_stats_all()
    slug = _slug()
    doc = _graph_verb("stats", [slug], tenant=_tenant_arg())
    row = _gq.rows_by_slug(doc).get(slug)
    if row is None:
        raise HTTPException(503, "graph unavailable: engram-graph-query returned no row for '%s'" % slug)
    if row.get("ok") is not True:
        _raise_row(row)
    out = _counts(row.get("stats"))
    out["addon"] = doc.get("addon")
    out["scope"] = {"tenant": row.get("tenant"), "slug": slug, "granularity": doc.get("granularity")}
    return out


def _graph_stats_all() -> dict:
    slugs = _on_disk_slugs()
    if not slugs:                       # nothing on disk: a truthful zero, no spawn
        return {"totals": {"episodes": 0, "entities": 0, "facts": 0}, "addon": _graph_addon_name(),
                "scope": "all", "stores": [], "skipped": []}
    doc = _graph_verb("stats", slugs)  # never --tenant: this call spans tenants
    stores, skipped = [], []
    for row in doc.get("rows", []):
        if row.get("ok") is True:
            stores.append(row)
            continue
        error = row.get("error") if isinstance(row.get("error"), dict) else {}
        if error.get("kind") in _SKIPPED_KINDS:
            skipped.append({"slug": row.get("slug"), "kind": error.get("kind"),
                            "message": error.get("message")})
        else:   # backend, timeout, contract, ...: never a partial sum
            raise HTTPException(503, "graph unavailable: %s (store '%s')" % (
                _row_error(row), row.get("slug")))
    totals = doc.get("totals")
    if not stores and not isinstance(totals, dict):
        totals = {"episodes": 0, "entities": 0, "facts": 0}
    return {"totals": _counts(totals), "addon": doc.get("addon"), "scope": "all",
            "granularity": doc.get("granularity"), "stores": stores, "skipped": skipped}


@app.get("/api/graph/neighbors")
def graph_neighbors(entity: str):
    """Live relationships of `entity` in the active store's scope (the same scope as
    `/api/graph/stats`), at most 50."""
    slug = _slug()
    row = _graph_verb("neighbors", slug, entity, 50, tenant=_tenant_arg())
    if row.get("ok") is not True:
        _raise_row(row)
    edges = row.get("edges")
    if not isinstance(edges, list):
        raise HTTPException(503, "graph unavailable: engram-graph-query returned no edge list")
    return {"entity": entity, "edges": edges}


# ---- serve the SPA --------------------------------------------------------
@app.get("/")
def index():
    idx = UI_DIR / "index.html"
    if idx.exists():
        return FileResponse(str(idx))
    return PlainTextResponse("engram API is up. UI not found at " + str(idx))


def main():
    import uvicorn
    host = os.environ.get("ENGRAM_UI_HOST", "127.0.0.1")
    port = int(os.environ.get("ENGRAM_UI_PORT", "8765"))
    print(f"engram GUI: http://{host}:{port}  (store: {STORE()})", flush=True)
    uvicorn.run(app, host=host, port=port, log_level="warning")


if __name__ == "__main__":
    main()
