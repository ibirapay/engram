#!/usr/bin/env python3
"""engram-daemon.py — the always-on engram supervisor.

Runs the memory maintenance pipeline + graph sync + health on independent
cadences. Two ways to run:
  systemd (host/ollama):   a .timer fires `engram-daemon.py --once` periodically.
  container (claude-only): `engram-daemon.py --loop` runs forever (docker-compose.yml).

Each task has its own interval; `--once` runs only the tasks that are DUE (last-run
times in daemon_state.json), so a single frequent timer yields per-task cadences.

Safety: respects `local_enabled` and the dry-run apply-gates in engram.yaml — the
daemon nudges and prepares; a human approves mutations. Apply-gates ship OFF.

Tasks + default intervals (s), override via engram.yaml `daemon.intervals`:
  health      300     backend (ollama|claude) + Qdrant reachability -> log
  graph       1800    addons.graph = sqlite:   engram-native-graph-sync (new memories -> the SQLite graph)
                      addons.graph = graphiti: graph_sync.py --insert in the add-on venv (new memories -> Neo4j)
  maintenance 21600   memory_fixate_cron.sh || memory_pipeline.sh  (light pass + pipeline, gated)
  logs        79200   rotate ~/.claude/logs/*.log over logs.max_mb (8) into .N.gz, keep logs.keep (3)
  export      79200   graphiti only: graph_sync.py --export --verify (round-trip drift report); skipped otherwise
  reconcile   79200   graphiti only: graph_sync.py --reconcile (superseded-fact report); skipped otherwise
  sync        79200   addons.sync = git only: engram_sync.py push (off-box git copy of the stores); skipped otherwise

Paths are resolved from env (the installer / container set these):
  ENGRAM_BIN   engine dir (default ~/.claude)        ENGRAM_GRAPH_DB  graph file (default $ENGRAM_BIN/index/graph.db)
  ENGRAM_GRAPH graphiti add-on dir (default $ENGRAM_BIN/graph)   ENGRAM_GRAPH_PYTHON  its interpreter (default venv/bin/python)
  ENGRAM_LOG_DIR (default ~/.claude/logs)
"""
import fcntl
import json
import os
import re
import socket
import subprocess
import sys
import time
from pathlib import Path
from urllib.parse import urlparse

HERE = Path(__file__).resolve().parent
HOME = Path.home()
ENGRAM_BIN = Path(os.environ.get("ENGRAM_BIN", HOME / ".claude"))
ENGRAM_VECTOR = Path(os.environ.get("ENGRAM_VECTOR", ENGRAM_BIN / "vector"))
ENGRAM_GRAPH = Path(os.environ.get("ENGRAM_GRAPH", ENGRAM_BIN / "graph"))
LOG_DIR = Path(os.environ.get("ENGRAM_LOG_DIR", HOME / ".claude" / "logs"))
STATE = Path(os.environ.get("ENGRAM_DAEMON_STATE", LOG_DIR / "daemon_state.json"))

sys.path.insert(0, str(ENGRAM_BIN))
# engram_tenant sits beside the daemon once installed; from a source checkout it is in ../bin.
sys.path.append(str(HERE.parent / "bin"))
import engram_tenant  # noqa: E402  (pinned_slug: the engram.env parser harvest shares)
import engram_addons  # noqa: E402  (graph selection: env > addons.graph > graph.backend > sqlite)
try:
    import memory_ai
except Exception:
    memory_ai = None

# engram.timer ticks ONCE a day (05:00), so a "daily" interval is 22 h, not 24 h: with 86400 a
# tick that stamped at 05:00:03 finds the task not due at 05:00:01 tomorrow and skips a day.
# Cadences reflect each stage's real time-constant (Fable 2026-07-12):
#   harvest = ENCODE  -> frequent (watermark makes it delta-cost; idle-grace skips
#             active chats so it only pays tokens on FINISHED sessions).
#   maintenance = fixate SCORE + light_pass -> nightly (signals move over days).
#   distill (LLM) is gated WEEKLY inside memory_fixate_cron.sh.
DEFAULT_INTERVALS = {"health": 300, "approvals": 300, "harvest": 3600,
                     "graph": 1800, "vector": 1800, "wiki": 1800, "maintenance": 79200,
                     "backup": 79200, "curate": 604800, "export": 79200, "reconcile": 79200,
                     "logs": 79200, "sync": 79200}
ORDER = ["health", "approvals", "harvest", "graph", "vector", "wiki", "maintenance",
         "backup", "curate", "export", "reconcile", "logs", "sync"]
# engram-wiki-index's exit code for "the wiki is off for this tenant" (Tenant::wiki_gate).
WIKI_REFUSED = 4
# engram_sync.py push: it pushed, and the secret scanner refused some files (see its docs).
SYNC_REFUSED = 4


def cfg():
    return memory_ai.load() if memory_ai else {}

ENGRAM_CONFIG = Path(os.environ.get("ENGRAM_CONFIG") or (ENGRAM_BIN / "engram.yaml"))


def memory_slug() -> str:
    """The store this daemon owns. Mirrors memory_recall.resolve_slug, minus the
    cwd step: a scheduled job's working directory says nothing about which project
    it is indexing."""
    s = (os.environ.get("CLAUDE_MEMORY_SLUG") or "").strip()
    if s:
        return s
    pin = engram_tenant.pinned_slug(ENGRAM_BIN)
    if pin:
        return pin
    return str(HOME).replace("/", "-")


def tenants() -> list:
    """The agent identities this daemon serves, as (tenant_name_or_None, slug)
    pairs — exactly one entry per store that needs indexing.

    This daemon used to own ONE store (`memory_slug()`), which is still right for
    a pre-tenancy install: it yields a single (None, slug) pair and every task
    behaves as before. With tenants configured it yields one pair per declared
    store, and each task iterates — because a tenant's index is addressed by its
    own Qdrant collection and Graphiti group, so one pass per identity is the
    only way to write them all.

    Unassigned stores are deliberately NOT included. A store no tenant claims has
    no collection to be written to, and guessing one would put it in whichever
    identity ran last. `engram-tenant-migrate` is where that gets resolved.
    """
    config = cfg()
    declared = (config.get("tenants") or {}) if isinstance(config, dict) else {}
    if not declared:
        return [(None, memory_slug())]
    pairs = []
    for name in sorted(declared):
        for slug in ((declared[name] or {}).get("slugs") or []):
            slug = str(slug).strip()
            if slug:
                pairs.append((name, slug))
    if not pairs:
        log("tenants are configured but none declares a slug — nothing to index")
    return pairs


def _scoped(argv: list, tenant, slug: str) -> list:
    """Add --slug and, when tenancy is in use, --tenant to a child invocation.

    The tenant flag is omitted entirely on a pre-tenancy install rather than
    passed as an empty string: the binaries refuse a --tenant that names nothing,
    which is the correct behaviour and would otherwise break every existing
    install the moment this daemon was upgraded.
    """
    argv = argv + ["--slug", slug]
    if tenant:
        argv += ["--tenant", tenant]
    return argv


def _per_tenant(label: str, run_one, once_per_tenant: bool = False) -> bool:
    """Run `run_one(tenant, slug)` for every identity, isolating failures.

    With `once_per_tenant`, a tenant that declares several stores is visited once (its
    first slug): for work whose scope is the tenant's GROUP, not one store.

    One tenant's unreachable backend must not stop the others — the whole point
    of separate identities is that they are independent, and a shared failure
    mode would undo that at the orchestration layer.
    """
    results = []
    seen = set()
    for tenant, slug in tenants():
        if once_per_tenant and tenant is not None:
            if tenant in seen:
                continue
            seen.add(tenant)
        try:
            results.append(bool(run_one(tenant, slug)))
        except Exception as error:
            log("%s: %s/%s failed: %s" % (label, tenant or "(untenanted)", slug, error))
            results.append(False)
    return all(results) if results else False


def graph_backend() -> str:
    """The graph backend, resolved the SAME way the Rust reader resolves it.

    ENGRAM_GRAPH_BACKEND was honoured only on the read side, so exporting it moved
    recall to one index while this daemon kept writing to the other. And a config
    with no `graph:` block defaults to sqlite here, matching engram-config.

    Precedence is ENGRAM_GRAPH_BACKEND, then `addons.graph`, then `graph.backend`
    (engram_addons.graph_raw, pinned to the Rust resolver by a shared fixture). The
    RAW value comes back, aliases unresolved: no alias maps to sqlite, so comparing
    it with "sqlite" is exact.
    """
    return engram_addons.graph_raw(cfg(), os.environ)


def rust_embedding_supported() -> bool:
    """Whether the Rust binaries can serve the configured embedding provider.

    They implement exactly one transport: an OpenAI-compatible /v1/embeddings
    endpoint. Ollama, FastEmbed and the auto-selected default are all supported
    engram configurations that only the PYTHON path can index — but the Rust binary
    was preferred whenever it merely existed, so those installs had their indexing
    routed to a binary that could not perform it. Mirrors
    Config::rust_embedding_supported.

    Reads the RAW file, not memory_ai.load(): that merges in a default
    `llama_cpp.url` of localhost:8080, which Rust's own config model does not have.
    Deciding from the merged view would claim an endpoint the binary will reject.
    """
    c = _raw_cfg()
    embed = c.get("embed", {}) or {}
    provider = (embed.get("provider") or "").strip().lower()
    if provider == "openai":
        provider = "llama_cpp"
    if not provider:
        # Case-insensitive, like engram_llm._embed_provider and Rust's
        # Config::embed_provider. Comparing raw text made `backend: Ollama`
        # resolve to Ollama in both implementations and FastEmbed in this gate.
        provider = "ollama" if (c.get("backend") or "").strip().lower() == "ollama" else "fastembed"
    url = (embed.get("url") or (c.get("llama_cpp", {}) or {}).get("url") or "").strip()
    return provider == "llama_cpp" and bool(url)

def rust_reasoning_supported() -> bool:
    """Whether the Rust native sync has a generation endpoint to extract against.

    Separate from the embedding question because a native sync needs both, and a
    config can satisfy one and not the other: gating on embeddings alone sent the
    binary off to fail on an empty URL.

    The requirement is `llama_cpp.url` — what the sync's reasoning client is built
    from — and NOT `backend`, which selects the *Python pipeline's* generation
    backend. Requiring both declared an ordinary `backend: ollama` install with an
    OpenAI-compatible `llama_cpp.url` unserviceable. Mirrors
    Config::rust_reasoning_supported.
    """
    url = ((_raw_cfg().get("llama_cpp", {}) or {}).get("url") or "").strip()
    return bool(url)

def rust_native_sync_supported() -> bool:
    """A native graph sync needs an embedding endpoint AND a reasoning endpoint."""
    return rust_embedding_supported() and rust_reasoning_supported()


def _raw_cfg() -> dict:
    """engram.yaml exactly as written, with no defaults merged in."""
    try:
        import yaml
        return yaml.safe_load(ENGRAM_CONFIG.read_text()) or {}
    except Exception:
        return {}


def _rust(name: str):
    """An executable Rust binary, or None. Callers fall back to Python."""
    path = ENGRAM_BIN / "rust" / name
    return path if path.is_file() and os.access(path, os.X_OK) else None

def intervals():
    iv = dict(DEFAULT_INTERVALS)
    # sync.interval_seconds is the add-on's own cadence key; daemon.intervals.sync, the
    # general mechanism, wins when both are written.
    block = cfg().get("sync")
    seconds = block.get("interval_seconds") if isinstance(block, dict) else None
    if isinstance(seconds, int) and not isinstance(seconds, bool) and seconds > 0:
        iv["sync"] = seconds
    iv.update((cfg().get("daemon", {}) or {}).get("intervals", {}) or {})
    return iv

def log(msg: str):
    LOG_DIR.mkdir(parents=True, exist_ok=True)
    line = f"[{time.strftime('%Y-%m-%dT%H:%M:%S')}] {msg}"
    print(line, flush=True)
    try:
        with open(LOG_DIR / "daemon.log", "a") as f:
            f.write(line + "\n")
    except Exception:
        pass

def load_state() -> dict:
    try:
        return json.loads(STATE.read_text())
    except Exception:
        return {}

def save_state(s: dict):
    STATE.parent.mkdir(parents=True, exist_ok=True)
    STATE.write_text(json.dumps(s, indent=1))

def _task_timeout():
    """daemon.task_timeout_seconds; 0 (the default since 1.9.0) = no cap. Every stage bounds its
    own model calls, and a nightly run that reads everything can take hours on its first night:
    a fixed hour killed it mid-way."""
    t = int(((cfg().get("daemon") or {}).get("task_timeout_seconds")) or 0)
    return t if t > 0 else None


def _run(cmd, timeout="task", output=None, errors=None) -> int:
    """Run a child, logging its stdout. A caller that acts on what the child printed
    passes a list as `output` and gets the stdout appended to it, and one that needs
    the reason for a refusal passes `errors` for the stderr. Kept on this one
    primitive so a test that fakes `_run` fakes every child process."""
    if timeout == "task":
        timeout = _task_timeout()
    log("run: " + " ".join(str(c) for c in cmd))
    try:
        r = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
        if r.stdout.strip():
            log(r.stdout.strip()[-2000:])
        if r.returncode:
            log(f"  exit {r.returncode}: {(r.stderr or '')[-500:]}")
        if output is not None:
            output.append(r.stdout or "")
        if errors is not None:
            errors.append(r.stderr or "")
        return r.returncode
    except Exception as e:
        log(f"  ERROR: {e}")
        return 1

def _neo4j_uri() -> str:
    """NEO4J_URI env override > engram.yaml graph.neo4j_uri > loopback. Mirrors
    mg_config._neo4j_uri so the daemon probes the SAME Neo4j the graph code uses."""
    return (os.environ.get("NEO4J_URI")
            or (cfg().get("graph", {}) or {}).get("neo4j_uri")
            or "bolt://127.0.0.1:7687")

def _neo4j_up() -> bool:
    """TCP reachability of the Neo4j the graphiti add-on uses (see _neo4j_uri)."""
    p = urlparse(_neo4j_uri())
    try:
        with socket.create_connection((p.hostname or "127.0.0.1", p.port or 7687), timeout=3):
            return True
    except Exception:
        return False

def _graph_python():
    """The graphiti add-on's interpreter, or None when it is not there.

    ENGRAM_GRAPH_PYTHON when set, else <ENGRAM_GRAPH>/venv/bin/python. There is no
    fallback: sys.executable has no graphiti, so using it only moves the failure into
    an ImportError inside the child, after the extraction has been paid for.
    """
    py = os.environ.get("ENGRAM_GRAPH_PYTHON") or str(ENGRAM_GRAPH / "venv" / "bin" / "python")
    return py if Path(py).is_file() and os.access(py, os.X_OK) else None

def _vector_enabled() -> bool:
    return bool(memory_ai and memory_ai.vector_enabled(cfg()))

def _vector_addon():
    """The vector add-on the config selects, canonical (`qdrant`, `sqlite`), or None for a
    name this daemon does not know. engram_addons is pinned to the Rust resolver by the
    shared fixture; `qdrant` is what a config that never says anything runs."""
    return engram_addons.vector_addon(cfg())


def _vector_blocked() -> str:
    """Why the vector leg's tasks must not run on this `addons.vector`, or ''. Only an
    unknown name blocks: it is the Rust side's refusal too (the indexers would not open
    it), so the daemon logs the hint once per run instead of spawning them to fail."""
    if engram_addons.config_error(cfg()):
        return "engram.yaml does not load: %s" % engram_addons.config_error(cfg())
    return engram_addons.vector_refusal(cfg()) or ""


def _qdrant_up() -> bool:
    url = (cfg().get("vector_store", {}) or {}).get("url", "http://127.0.0.1:6333")
    p = urlparse(url)
    try:
        with socket.create_connection((p.hostname or "127.0.0.1", p.port or 6333), timeout=3):
            return True
    except Exception:
        return False

def _vector_python() -> str:
    """Python that can import qdrant-client: the vector venv if present, else this one."""
    cand = os.environ.get("ENGRAM_VECTOR_PYTHON") or str(ENGRAM_VECTOR / "venv" / "bin" / "python")
    return cand if Path(cand).exists() else sys.executable

def _maintenance_script():
    for c in (os.environ.get("ENGRAM_MAINTENANCE"),
              ENGRAM_BIN / "memory_fixate_cron.sh", HERE / "memory_fixate_cron.sh",
              ENGRAM_BIN / "memory_pipeline.sh", HERE / "memory_pipeline.sh"):
        if c and Path(c).exists():
            return Path(c)
    return None


# ---- tasks ----------------------------------------------------------------
def task_health():
    h = {}
    try:
        sys.path.insert(0, str(ENGRAM_BIN))
        import engram_llm
        h = engram_llm.health(cfg())
    except Exception as e:
        h = {"error": str(e)}
    h["graph"] = graph_backend()
    graph_error = engram_addons.config_error(cfg())
    if graph_error:
        h["graph_error"] = graph_error
    if _graphiti_selected():
        h["neo4j"] = _neo4j_up()
    # The wiki's state is reported here, so a permanent-off problem (task_wiki returns
    # None for it) stays visible every 300 s without failing a task.
    h["wiki"] = {"mode": engram_addons.wiki_raw(cfg()),
                 "tenants": len(engram_addons.wiki_tenants(cfg()))}
    wiki_problem = engram_addons.wiki_problem(cfg())
    if wiki_problem:
        h["wiki_problem"] = wiki_problem
    if _vector_enabled():
        # Qdrant is probed only when it is the selected store: with addons.vector: sqlite
        # there is no service to be down, and a "qdrant: false" would read as an outage.
        if _vector_addon() == "qdrant":
            h["qdrant"] = _qdrant_up()
        else:
            h["vector"] = engram_addons.vector_raw(cfg())
        if _vector_blocked():
            h["vector_problem"] = _vector_blocked()
    log(f"health: {json.dumps(h)}")

def _graph_sync_limit() -> int:
    n = int(((cfg().get("daemon") or {}).get("graph_sync_limit")) or 0)
    return n if n > 0 else 1_000_000


def _graphiti_selected() -> bool:
    """True when the config (as Rust would load it) selects the graphiti add-on."""
    return (engram_addons.config_error(cfg()) is None
            and engram_addons.graph_addon(cfg(), os.environ) == "graphiti")


def _neo4j_selected() -> bool:
    """True when the config (as Rust would load it) selects the native neo4j add-on."""
    return (engram_addons.config_error(cfg()) is None
            and engram_addons.graph_addon(cfg(), os.environ) == "neo4j")


def _graphiti_sync_limit() -> int:
    """daemon.graph_sync_limit when positive, else 25 (unlike the SQLite sync, which
    takes every pending memory when it is unset).

    graph_sync extracts EVERY pending memory before its insert child writes anything,
    so a run killed by daemon.task_timeout_seconds during extraction commits nothing.
    Seven consecutive nights were lost that way with the graph frozen at its bootstrap
    size. The insert commits per memory, so a bounded batch costs at most the memory
    in flight, and the backlog drains a batch per run.
    """
    n = int(((cfg().get("daemon") or {}).get("graph_sync_limit")) or 0)
    return n if n > 0 else 25


def _graphiti_footprint():
    """The add-on interpreter when graph_sync.py and the venv are both installed, else
    None after one log line. The daemon's own text: this path does not depend on the Rust
    `graphiti` feature, and it never falls back to sqlite or sys.executable."""
    py = _graph_python()
    if py is not None and (ENGRAM_GRAPH / "graph_sync.py").is_file():
        return py
    log("graph: addons.graph selects graphiti, but its Python footprint is not installed "
        "here (%s, %s); run install.sh"
        % (ENGRAM_GRAPH / "venv", ENGRAM_GRAPH / "graph_sync.py"))
    return None


def task_graph():
    # Source-aware, the same wording as the Rust graph leg (engram_addons.graph_refusal):
    # `native` keeps the copy-tool advice. A malformed `addons:` block (which Rust refuses
    # to load) is refused the same way instead of reading as "unset" and running the
    # sqlite sync: graph_addon is only asked once config_error is clear.
    if _graphiti_selected():
        return _task_graph_graphiti()
    # neo4j is written by the same Rust sync as sqlite. Whether this engram was built with
    # the add-on only the binary knows: a build without it refuses with the not-built
    # hint (GraphClient::connect_selected), which the run logs.
    refusal = None if _neo4j_selected() else engram_addons.graph_refusal(cfg(), os.environ)
    if refusal:
        log("graph: %s" % refusal)
        return False
    # --limit: daemon.graph_sync_limit, 0 (the default since 1.9.0) = every pending memory. The
    # native sync commits per memory, so a run cut short costs only the memory in flight. A
    # fixed 25 a night left 220 freshly graduated memories ~9 nights from the graph.
    rust_sync = _rust("engram-native-graph-sync")
    if rust_sync and rust_native_sync_supported():
        return _per_tenant("graph", lambda tenant, slug: _run(_scoped(
            [str(rust_sync), "--config", str(ENGRAM_CONFIG)],
            tenant, slug) + ["--limit", str(_graph_sync_limit())]) == 0)
    log("graph: the Rust sync cannot serve this config (embeddings: %s, reasoning: %s) — "
        "SKIPPING" % (rust_embedding_supported(), rust_reasoning_supported()))
    return False


def _task_graph_graphiti():
    """addons.graph = graphiti: the Python writer (graph/graph_sync.py) in the add-on venv.

    engram-native-graph-sync is never run here: it writes the SQLite graph, which nothing
    reads under this selection.
    """
    if _graphiti_footprint() is None:
        return False
    if not _neo4j_up():
        log("graph: Neo4j down — skipping insert")
        return False
    # Per tenant, like the vector task: graph_sync reads ONE store and inserts into ONE
    # Graphiti group, so a single pass would index whichever store the environment
    # happened to name and leave the others unsynced.
    return _per_tenant("graph", _graph_sync_store)


# graph_sync only inserts NEW memories; an edited one is reported and left alone, so the
# graph would keep serving its old content indefinitely (the banner repeating every
# cycle with nobody to act on it).
GRAPH_CHANGED_RE = re.compile(r"^\[sync\] \d+ changed memory", re.MULTILINE)


def _graph_sync_store(tenant, slug) -> bool:
    """Insert new memories for one store, and refresh the ones edited since they were
    inserted: graph_maint drops their stale episodes (and backfills sync state for any
    that are byte-identical, which silences a false banner), then a second insert
    re-adds them with current content."""
    py = _graph_python()
    if py is None:
        log("graph: the graph interpreter disappeared mid-run — skipping %s" % slug)
        return False
    sync = _scoped([py, str(ENGRAM_GRAPH / "graph_sync.py"), "--insert"],
                   tenant, slug) + ["--limit", str(_graphiti_sync_limit())]
    out = []
    rc = _run(sync, output=out)
    if rc == 0 and GRAPH_CHANGED_RE.search("".join(out)):
        refresh = _scoped([py, str(ENGRAM_GRAPH / "graph_maint.py"),
                           "--refresh-changed", "--apply"], tenant, slug)
        if _run(refresh) == 0:
            rc = _run(sync)
    return rc == 0


def _graphiti_maintenance(label: str, *graph_sync_args: str):
    """Run one `graph_sync.py` maintenance pass per tenant, or skip it.

    Only meaningful when the add-on is graphiti: under any other selection there is
    nothing to export from or reconcile against, so the task is a PERMANENT skip (None,
    stamped, silent), not a failure to retry every tick. Under graphiti a missing
    footprint or a down Neo4j defers (False), exactly like task_graph.
    """
    if not _graphiti_selected():
        return None
    py = _graphiti_footprint()
    if py is None:
        return False
    if not _neo4j_up():
        log("%s: Neo4j down — skipping" % label)
        return False
    # Once per TENANT, not per store: both children operate on the tenant's whole
    # Graphiti group (export writes every episode of the group into a per-tenant dir,
    # reconcile reads the group), so one pass per slug would repeat the same work.
    # The pass carries the tenant's first slug; export's --verify compares the group
    # with the union of all the tenant's stores (graph_maint.group_store_dirs), so the
    # slug does not narrow it. An unscoped pass would operate on whichever store the
    # environment names and report success for the rest.
    return _per_tenant(label, lambda tenant, slug: _run(_scoped(
        [py, str(ENGRAM_GRAPH / "graph_sync.py")], tenant, slug)
        + list(graph_sync_args)) == 0, once_per_tenant=True)


def _graphiti_export_enabled() -> bool:
    """daemon.graphiti_export, off unless the operator wrote a literal `true`.

    Export writes a verbatim copy of every memory of the tenant's group into a git repo
    under <graph>/export/<tenant>/, so only an explicit opt-in turns it on: anything
    else (unset, false, a quoted "true", a number) stays off."""
    return (cfg().get("daemon") or {}).get("graphiti_export") is True


def task_export():
    if not _graphiti_selected():
        return None   # not the graphiti add-on: nothing to export (see _graphiti_maintenance)
    if not _graphiti_export_enabled():
        # A PERMANENT skip (None is stamped), never a failure; spawns no child and
        # creates no directory or git repo.
        log("export: graphiti export is off; set daemon.graphiti_export: true to enable")
        return None
    return _graphiti_maintenance("export", "--export", "--verify")


def task_reconcile():
    return _graphiti_maintenance("reconcile", "--reconcile")


def task_vector():
    if not _vector_enabled():
        return  # optional + off -> pure-markdown; nothing to do
    blocked = _vector_blocked()
    if blocked:
        log("vector: %s" % blocked)
        return None  # a permanent skip until the config is fixed, never a failure
    if _vector_addon() == "sqlite":
        # The embedded store has no service to probe, and only the Rust indexer writes it:
        # the Python vector_sync.py is Qdrant-only, so there is no fallback to run.
        rust_index = _rust("engram-index")
        if not rust_index:
            log("vector: addons.vector is sqlite but engram-index is not installed (%s); run "
                "install.sh" % (ENGRAM_BIN / "rust" / "engram-index"))
            return False
        if not rust_embedding_supported():
            log("vector: addons.vector is sqlite, whose indexer (engram-index) needs an "
                "OpenAI-compatible embedding endpoint; the configured embedding provider "
                "cannot be served — skipping (the Python indexer is Qdrant-only)")
            return None
        return _per_tenant("vector", lambda tenant, slug: _run(_scoped(
            [str(rust_index), "--config", str(ENGRAM_CONFIG)], tenant, slug)) == 0)
    if not _qdrant_up():
        log("vector: Qdrant down — skipping insert")
        return False
    rust_index = _rust("engram-index")
    if rust_index and rust_embedding_supported():
        return _per_tenant("vector", lambda tenant, slug: _run(_scoped(
            [str(rust_index), "--config", str(ENGRAM_CONFIG)], tenant, slug)) == 0)
    return _run([_vector_python(), str(ENGRAM_VECTOR / "vector_sync.py"), "--insert"]) == 0

def task_wiki():
    """Index each wiki-on tenant's Obsidian vault.

    Follows `addons.wiki` through engram_addons, the Python reader pinned to the Rust
    resolver by a shared fixture: the task spawns the indexer only for the tenants it
    says are on (a mode that is not off AND a non-blank `vault:`). Per TENANT, not per
    store: a vault belongs to an identity, and several of a tenant's memory stores would
    otherwise each trigger a full re-walk of the same vault.

    Return values (tick() stamps anything but False):
      * None is a PERMANENT skip, retried at the next 1800 s interval and never listed
        as failed: an unrecognised mode, `false`, no tenant with a vault, the vectors
        off, or an embedding provider the Rust indexer cannot serve. A problem is logged
        once per run and is also in task_health ("wiki_problem").
      * False is a deferral or a failure: a config that does not load, a missing
        indexer, Qdrant down, a child that failed, or a child that refused (exit 4: the
        two parsers disagree, or the config changed during the pass).

    Needs the Rust indexer; there is no Python wiki path, so a provider it cannot serve
    is a no-op rather than a fallback to something that would write a different index.
    """
    config = cfg()
    error = engram_addons.config_error(config)
    if error:
        # As task_graph: nothing Rust runs would honour this file.
        log("wiki: %s" % error)
        return False
    mode = engram_addons.wiki_mode(config)
    if mode is None:
        log("wiki: %s" % engram_addons.wiki_problem(config))
        return None
    if mode == "false":
        vaults = engram_addons.wiki_vaults(config)
        if vaults:
            log("wiki: off by addons.wiki: false; %d vault(s) are not indexed" % len(vaults))
        return None
    names = engram_addons.wiki_tenants(config)
    if not names:
        if mode == "true":
            log("wiki: %s" % engram_addons.wiki_problem(config))
        return None
    if not _vector_enabled() or not rust_embedding_supported():
        return None
    blocked = _vector_blocked()
    if blocked:
        log("wiki: %s" % blocked)
        return None
    rust_wiki = _rust("engram-wiki-index")
    if not rust_wiki:
        log("wiki: the wiki is on for %d tenant(s) but engram-wiki-index is not installed "
            "(%s); run install.sh" % (len(names), ENGRAM_BIN / "rust" / "engram-wiki-index"))
        return False
    # Only the Qdrant store is a service to probe; the embedded one is a file.
    if _vector_addon() == "qdrant" and not _qdrant_up():
        log("wiki: Qdrant down — skipping")
        return False
    results = []
    for name in names:
        try:
            errors = []
            code = _run([str(rust_wiki), "--config", str(ENGRAM_CONFIG),
                         "--tenant", name], errors=errors)
            if code == WIKI_REFUSED:
                # The daemon spawns only tenants it read as on, so a refusal is a
                # parser disagreement or a config edited mid-pass: a failure, never a skip.
                log("wiki: engram-wiki-index refused %s, which the daemon read as on: %s"
                    % (name, "".join(errors).strip() or "no reason given"))
            results.append(code == 0)
        except Exception as error:
            log("wiki: %s failed: %s" % (name, error))
            results.append(False)
    return all(results)


def task_backup():
    """Daily encrypted off-host backup of the authoritative data.

    No-op unless `backup.enabled` AND the restic password is present, exactly
    like task_vector no-ops when Qdrant is down: a backup that cannot run is a
    one-line log, never a crash. Returns False (so the tick does NOT stamp it,
    and it retries next tick) when the password is missing or restic is absent —
    a transient misconfiguration should not cost a whole day. A clean run, or an
    explicitly-disabled backup, returns True so the daily interval holds.

    One whole-system snapshot: the per-tenant iteration the other tasks do does
    not apply, the backup is of everything at once.
    """
    b = (cfg().get("backup") or {})
    if not (isinstance(b, dict) and b.get("enabled")):
        return True  # disabled is a settled state, not a deferral
    script = ENGRAM_BIN / "engram_backup.py"
    if not script.is_file():
        log("backup: engram_backup.py not installed — skipping")
        return False
    if not (os.environ.get("ENGRAM_BACKUP_PASSWORD") or "").strip():
        log("backup: ENGRAM_BACKUP_PASSWORD not set (put it in daemon.env) — skipping")
        return False
    # restic's own presence is checked inside engram_backup.py, which exits with
    # a clear message the daemon logs; no need to duplicate the probe here.
    check_every = int(b.get("check_every_days", 7) or 0)
    # The script owns the backup+prune and its own periodic-check timer, so the
    # daemon stays a dumb scheduler and nothing writes daemon_state.json from
    # inside a task (tick() rewrites it wholesale at the end of the tick).
    return _run([sys.executable, str(script), "backup",
                 "--check-every-days", str(check_every)], timeout=3600) == 0


def task_sync():
    """Push the memory stores to the git remote, when `addons.sync: git`.

    The selection is engram_addons.sync_enabled (the Rust resolver's twin, pinned by a
    shared fixture): off, or a value that is not a mode, is a PERMANENT skip (None,
    stamped, nothing spawned, no directory made); an unrecognised value is logged once
    per run. On, the work is `engram_sync.py push`, a child with its own per-git-command
    timeouts, so a dead remote cannot hang the daemon; the 3600 s cap here is the
    outer bound, as for backup.

    Returns (tick() stamps anything but False): True for a clean push and for exit 4 (it
    pushed; the secret scanner refused some files, which the child names, never their
    values); False for anything else: exit 3 (the remote moved: needs a human, the child
    says how), an unreachable remote, a missing script or a config that does not load. A
    False is retried next tick and shows the unit as failed; nothing here raises.
    """
    try:
        config = cfg()
        if engram_addons.sync_mode(config) != "git":
            problem = engram_addons.sync_problem(config)
            if problem:
                log("sync: %s" % problem)
            return None
        error = engram_addons.config_error(config)
        if error:
            # As task_graph: nothing Rust runs would honour this file.
            log("sync: %s" % error)
            return False
        script = ENGRAM_BIN / "engram_sync.py"
        if not script.is_file():
            log("sync: addons.sync is git but engram_sync.py is not installed (%s); run install.sh" % script)
            return False
        rc = _run([sys.executable, str(script), "push"], timeout=3600)
        if rc == SYNC_REFUSED:
            log("sync: pushed, but the secret scanner refused file(s): `engram_sync.py status` lists them "
                "(paths and line numbers, never the values)")
            return True
        return rc == 0
    except Exception as error:
        log("sync: failed: %s" % error)
        return False


def _generate_available() -> bool:
    """Can the configured backend (or its fallback) actually generate right now?
    Gate the LLM pipeline on this so a down backend DEFERS cleanly (skip + one log
    line) instead of spraying per-transcript failures and stalling silently."""
    try:
        sys.path.insert(0, str(ENGRAM_BIN))
        import engram_llm
        return bool(engram_llm.health(cfg()).get("generate"))
    except Exception:
        return False

def task_harvest():
    """ENCODE (frequent): harvest just-finished chats -> graduate. The LLM is needed,
    so DEFER cleanly when no backend can generate (watermark preserved, nothing lost)."""
    if not _generate_available():
        log("harvest: no generate backend — deferring encode (watermark preserved)")
        return False
    pipe = None
    for c in (ENGRAM_BIN / "memory_pipeline.sh", HERE / "memory_pipeline.sh"):
        if c.exists():
            pipe = c; break
    if not pipe:
        log("harvest: memory_pipeline.sh not found"); return False
    rust_lifecycle = _rust("engram-lifecycle")
    ok = (_run([str(rust_lifecycle), "--bin", str(ENGRAM_BIN), "--mode", "harvest"]) == 0
          if rust_lifecycle
          else _run(["bash", str(pipe)]) == 0)
    if ((cfg().get("telegram") or {}).get("activity_log")):
        gate = ENGRAM_BIN / "engram_telegram_gate.py"
        if gate.exists():
            _run([sys.executable, str(gate), "--activity"], timeout=30)
    # Report the PIPELINE's result, not the activity ping's: a timed-out encode must
    # not stamp as a completed run (it did until 2026-08-14). Each pipeline stage is
    # bounded by its own settings (harvest max_files_per_run, stage-apply
    # auto_graduate.llm_budget_seconds; 0 = no limit, the default since 1.9.0), so a
    # failure here is a real fault worth retrying, not runaway work.
    return ok


def task_maintenance():
    # FIXATE (nightly): score + quarantine + light_pass + weekly-gated distill. Encode
    # (harvest->graduate) is now its own frequent task, NOT run here. Deterministic
    # scoring needs no LLM, but distill does — the cron gates that internally.
    sh = _maintenance_script()
    if sh and sh.name == "memory_pipeline.sh":
        # No dedicated fixate script on this install, so _maintenance_script() falls
        # through to the very pipeline task_harvest already ran — measured as two full
        # runs a night (04:00 + 06:00, 2026-08-14), each capable of burning the 3600s
        # cap. Stamp (not defer) so this logs once a day, not every 30 min.
        log(f"maintenance: no dedicated fixate script — {sh.name} already ran in harvest; skipping duplicate")
        return
    if sh:
        rust_lifecycle = _rust("engram-lifecycle")
        if sh.name == "memory_fixate_cron.sh" and rust_lifecycle:
            return _run([str(rust_lifecycle), "--bin", str(ENGRAM_BIN), "--mode", "maintenance"]) == 0
        return _run(["bash", str(sh)]) == 0   # activity notify lives in task_harvest (encode is where the news is)
    log("maintenance: no maintenance script found (memory_fixate_cron.sh / memory_pipeline.sh)")
    return False

def task_curate():
    """CONSOLIDATE (weekly): auto-merge near-duplicate memories. Same slow time-constant
    as distill — near-dups accrue as new memories graduate over days, and each merge is
    self-reviewed by its own backend (needs generate) + reversible. No-op unless auto_curate.enabled=true.
    Uses the vector venv (qdrant-client) for the ANN clustering."""
    if not (cfg().get("auto_curate") or {}).get("enabled"):
        return
    if _vector_enabled() and _vector_addon() != "qdrant":
        # The near-duplicate finder is Qdrant's ANN search (memory_auto_curate.py); the
        # embedded store has no Python reader, so say so rather than fail every week.
        log("curate: auto-consolidation needs the Qdrant index and addons.vector is %s — "
            "skipping (set addons.vector: qdrant to use it)" % engram_addons.vector_raw(cfg()))
        return None
    if not _generate_available():
        log("curate: no generate backend — deferring auto-consolidation")
        return False
    ac = ENGRAM_BIN / "memory_auto_curate.py"
    if ac.exists():
        rust_lifecycle = _rust("engram-lifecycle")
        if rust_lifecycle:
            return _run([str(rust_lifecycle), "--bin", str(ENGRAM_BIN), "--mode", "curate"]) == 0
        _run([_vector_python(), str(ac), "--apply"])


def task_approvals():
    """Process the async human-approval queue: consume Telegram callbacks, expire
    stale proposals (drop), apply approved ops. No-op (cheap) when the queue is
    empty or no Telegram token is set."""
    gate = ENGRAM_BIN / "engram_telegram_gate.py"
    if not gate.exists():
        return
    _run([sys.executable, str(gate), "--poll"], timeout=60)

# Plain-text logs in LOG_DIR (daemon.log, pipeline.log, codex-advisor.log, ...)
# were append-only forever — daemon.log alone reached 13 MB, and the Telegram
# gate re-reads all of pipeline.log on every activity check. Every writer opens
# in append mode per write, so renaming a log away is safe: the next write
# simply creates a fresh file. (llm_events.jsonl and observe/recall.jsonl rotate
# themselves; this task only globs LOG_DIR/*.log.)
LOG_ROTATE_DEFAULTS = {"max_mb": 8, "keep": 3}

def rotate_log(path: Path, keep: int):
    """path -> path.1.gz, shifting older generations up and dropping the oldest."""
    import gzip
    import shutil
    path.with_name(f"{path.name}.{keep}.gz").unlink(missing_ok=True)
    for n in range(keep - 1, 0, -1):
        older = path.with_name(f"{path.name}.{n}.gz")
        if older.exists():
            older.replace(path.with_name(f"{path.name}.{n + 1}.gz"))
    staged = path.with_name(f"{path.name}.1")
    path.replace(staged)                      # atomic: writers reopen a new file
    with open(staged, "rb") as src, gzip.open(f"{staged}.gz", "wb") as dst:
        shutil.copyfileobj(src, dst)
    staged.unlink()

def task_logs():
    conf = {**LOG_ROTATE_DEFAULTS, **((cfg().get("logs") or {}))}
    limit = float(conf["max_mb"]) * 1024 * 1024
    keep = max(1, int(conf["keep"]))
    for path in sorted(LOG_DIR.glob("*.log")):
        try:
            size = path.stat().st_size
            if size > limit:
                rotate_log(path, keep)
                log(f"logs: rotated {path.name} ({size / 1048576:.1f} MB, keeping {keep})")
        except OSError as error:
            log(f"logs: could not rotate {path.name}: {error}")
    return True

TASKS = {"health": task_health, "approvals": task_approvals, "harvest": task_harvest,
         "graph": task_graph, "vector": task_vector, "wiki": task_wiki,
         "backup": task_backup, "maintenance": task_maintenance,
         "curate": task_curate, "export": task_export, "reconcile": task_reconcile,
         "logs": task_logs, "sync": task_sync}


def tick(force=None):
    iv, st, now = intervals(), load_state(), int(time.time())
    failed = []
    enabled = memory_ai.local_enabled(cfg()) if memory_ai else True
    if force:
        order = [force]
    elif not enabled:
        order = ["health"]
        log("local_enabled=false — running health only (no automated memory work)")
    else:
        order = ORDER
    for t in order:
        fn = TASKS.get(t)
        if not fn:
            log(f"unknown task: {t}")
            continue
        if force or (now - st.get(t, 0)) >= iv[t]:
            # A task returns False when it DEFERRED — a dependency was down (Neo4j,
            # Qdrant, generate backend) so it did no work. Don't stamp those: the
            # stamp means "this ran", and stamping a no-op makes a transient outage
            # cost a full interval (a daily task skipped at 21:04 with Qdrant down
            # would not retry until 21:04 tomorrow). Anything else stamps as before.
            if fn() is not False:
                st[t] = now
            else:
                failed.append(t)
    save_state(st)
    if failed:
        log(f"FAILED tasks (not stamped, retried next tick): {', '.join(failed)}")
    return failed


_SINGLETON_FD = None  # held open for the process lifetime so the lock persists


def acquire_singleton_lock():
    """Refuse to start a second daemon instance.

    A manual ``--once`` run overlapping the systemd ``--loop`` service means two
    pipelines harvest the SAME memories at once — double the LLM calls and a race
    on the per-slug ingest state. An exclusive, non-blocking flock makes the
    second starter exit cleanly (0, not an error: "already running" is not a
    failure). The lock is released by the kernel when the holder dies — even on
    SIGKILL or a crash — so it never goes stale. Guards every mode (--loop,
    --once, --force) because it is taken before any of them dispatch."""
    global _SINGLETON_FD
    lock = ENGRAM_BIN / "engram-daemon.lock"
    try:
        fd = open(lock, "a+")
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        log("another engram-daemon already holds the lock — exiting without starting a second instance")
        sys.exit(0)
    except OSError as e:
        # Can't create or lock the file (e.g. a read-only FS). Don't wedge the
        # daemon over a missing guard — log and run, matching the old behaviour.
        log(f"singleton lock unavailable ({e}); continuing without it")
        return
    _SINGLETON_FD = fd  # keep the fd open; closing it would drop the lock


def main():
    acquire_singleton_lock()
    a = sys.argv[1:]
    # --once/--force exit 1 when a task failed, so systemd shows the unit as failed
    # instead of "Finished" (a broken curate ran green for 3 days, 2026-11-22..25).
    if "--force" in a:
        sys.exit(1 if tick(force=a[a.index("--force") + 1]) else 0)
    if "--loop" in a:
        base = int(a[a.index("--tick") + 1]) if "--tick" in a else 60
        log(f"engram-daemon loop start (base tick {base}s; backend={cfg().get('backend','ollama')})")
        while True:
            try:
                tick()
            except Exception as e:
                log(f"tick ERROR: {e}")
            time.sleep(base)
    sys.exit(1 if tick() else 0)  # default: --once


if __name__ == "__main__":
    main()
