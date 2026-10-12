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
  health      300     backend (ollama|claude) + Neo4j reachability -> log
  graph       1800    graph_sync.py --insert  (new memories -> graph)
  maintenance 21600   memory_fixate_cron.sh || memory_pipeline.sh  (light pass + pipeline, gated)
  export      86400   graph_sync.py --export --verify  (round-trip drift report)
  reconcile   86400   graph_sync.py --reconcile  (superseded-fact report)

Paths are resolved from env (the installer / container set these):
  ENGRAM_BIN   engine dir (default ~/.claude)        ENGRAM_GRAPH  graph dir (default $ENGRAM_BIN/graph)
  ENGRAM_LOG_DIR (default ~/.claude/logs)            NEO4J_URI     (default bolt://127.0.0.1:7687)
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
ENGRAM_GRAPH = Path(os.environ.get("ENGRAM_GRAPH", ENGRAM_BIN / "graph"))
ENGRAM_VECTOR = Path(os.environ.get("ENGRAM_VECTOR", ENGRAM_BIN / "vector"))
LOG_DIR = Path(os.environ.get("ENGRAM_LOG_DIR", HOME / ".claude" / "logs"))
STATE = Path(os.environ.get("ENGRAM_DAEMON_STATE", LOG_DIR / "daemon_state.json"))

sys.path.insert(0, str(ENGRAM_BIN))
try:
    import memory_ai
except Exception:
    memory_ai = None

# Cadences reflect each stage's real time-constant (Fable 2026-07-12):
#   harvest = ENCODE  -> frequent (watermark makes it delta-cost; idle-grace skips
#             active chats so it only pays tokens on FINISHED sessions).
#   maintenance = fixate SCORE + light_pass -> nightly (signals move over days).
#   distill (LLM) is gated WEEKLY inside memory_fixate_cron.sh.
DEFAULT_INTERVALS = {"health": 300, "approvals": 300, "harvest": 3600,
                     "graph": 1800, "vector": 1800, "wiki": 1800, "maintenance": 86400,
                     "backup": 86400, "curate": 604800, "export": 86400, "reconcile": 86400,
                     "logs": 86400}
ORDER = ["health", "approvals", "harvest", "graph", "vector", "wiki", "maintenance",
         "backup", "curate", "export", "reconcile", "logs"]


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
    try:
        for line in (ENGRAM_BIN / "engram.env").read_text().splitlines():
            line = line.strip().removeprefix("export ").strip()
            if line.startswith("CLAUDE_MEMORY_SLUG="):
                v = line.split("=", 1)[1].strip().strip('"').strip("'")
                if v:
                    return v
    except Exception:
        pass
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


def _per_tenant(label: str, run_one) -> bool:
    """Run `run_one(tenant, slug)` for every identity, isolating failures.

    One tenant's unreachable backend must not stop the others — the whole point
    of separate identities is that they are independent, and a shared failure
    mode would undo that at the orchestration layer.
    """
    results = []
    for tenant, slug in tenants():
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
    with no `graph:` block defaults to graphiti_compat here, matching
    engram-config: almost every upgraded install has no such block, and switching
    those writes to the unproven native path is not something a default should do.
    """
    env = (os.environ.get("ENGRAM_GRAPH_BACKEND") or "").strip()
    if env:
        return env
    return ((cfg().get("graph", {}) or {}).get("backend") or "graphiti_compat").strip()


def graphiti_compat_enabled() -> bool:
    """Keep the Graphiti writer and reader on the same index during migration."""
    return graph_backend() == "graphiti_compat"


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

def _run(cmd, timeout=3600, output=None) -> int:
    """Run a child, logging its stdout. A caller that acts on what the child
    printed passes a list as `output` and gets the stdout appended to it — kept on
    this one primitive so a test that fakes `_run` fakes every child process."""
    log("run: " + " ".join(str(c) for c in cmd))
    try:
        r = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
        if r.stdout.strip():
            log(r.stdout.strip()[-2000:])
        if r.returncode:
            log(f"  exit {r.returncode}: {(r.stderr or '')[-500:]}")
        if output is not None:
            output.append(r.stdout or "")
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
    p = urlparse(_neo4j_uri())
    try:
        with socket.create_connection((p.hostname or "127.0.0.1", p.port or 7687), timeout=3):
            return True
    except Exception:
        return False

def _vector_enabled() -> bool:
    return bool(memory_ai and memory_ai.vector_enabled(cfg()))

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
    h["neo4j"] = _neo4j_up()
    if _vector_enabled():
        h["qdrant"] = _qdrant_up()
    log(f"health: {json.dumps(h)}")

def task_graph():
    if not _neo4j_up():
        log("graph: Neo4j down — skipping insert")
        return False
    # --limit: graph_sync extracts every pending memory BEFORE its single terminal
    # write, so an unbounded run on a large backlog is killed mid-extraction by the
    # 3600s _run cap and commits NOTHING. That cost 7 consecutive nights (2026-08-08
    # .. 08-14) with the graph frozen at the 327 the bootstrap left. Keep N * per-
    # memory-time comfortably under the cap; the backlog drains a batch per night.
    # Bound the batch: an unbounded run on a large backlog is killed mid-extraction
    # by the 3600s _run cap, which is how the graph sat frozen at the bootstrap's 327
    # for 7 nights (2026-08-08..08-14). memory_graph_insert commits per memory, so a
    # kill costs the in-flight memory, not the batch — size this for the cap, not for
    # safety. 25 @ ~40s measured (think:false, 2026-08-14) ~= 17 min, 3x headroom.
    rust_sync = _rust("engram-native-graph-sync")
    if not graphiti_compat_enabled():
        # The native backend is selected, so the READER queries the native index.
        # Only the native writer may run here.
        if rust_sync and rust_native_sync_supported():
            return _per_tenant("graph", lambda tenant, slug: _run(_scoped(
                [str(rust_sync), "--config", str(ENGRAM_CONFIG)],
                tenant, slug) + ["--limit", "25"]) == 0)
        # Do NOT fall back to graph_sync.py: it writes the Graphiti index, which
        # nothing is reading in this configuration. The old fallback produced a
        # split brain — writes landing in one index while recall queried the
        # other — and presented as memories that were saved and then could not be
        # recalled. Skipping is visible and recoverable; writing to the wrong
        # index is neither.
        log("graph: native backend selected but the Rust sync cannot serve this "
            "config (embeddings: %s, reasoning: %s) — SKIPPING. Set "
            "graph.backend: graphiti_compat to use the Python writer."
            % (rust_embedding_supported(), rust_reasoning_supported()))
        return False
    # Per tenant, like the vector task: graph_sync reads ONE store and inserts
    # into ONE Graphiti group, so a single pass would index whichever store the
    # environment happened to name and leave the others unsynced.
    return _per_tenant("graph", _graph_sync_store)

# graph_sync only inserts NEW memories; an edited one is reported and left alone,
# so the graph kept serving its old content indefinitely (the banner repeated
# every cycle with nobody to act on it).
GRAPH_CHANGED_RE = re.compile(r"^\[sync\] \d+ changed memory", re.MULTILINE)

def _graph_sync_store(tenant, slug) -> bool:
    """Insert new memories for one store, and refresh the ones edited since they
    were inserted: graph_maint drops their stale episodes (and backfills sync
    state for any that are byte-identical, which silences a false banner), then
    a second insert re-adds them with current content."""
    sync = _scoped([sys.executable, str(ENGRAM_GRAPH / "graph_sync.py"), "--insert"],
                   tenant, slug) + ["--limit", "25"]
    out = []
    rc = _run(sync, output=out)
    if rc == 0 and GRAPH_CHANGED_RE.search("".join(out)):
        refresh = _scoped([sys.executable, str(ENGRAM_GRAPH / "graph_maint.py"),
                           "--refresh-changed", "--apply"], tenant, slug)
        if _run(refresh) == 0:
            rc = _run(sync)
    return rc == 0

def task_vector():
    if not _vector_enabled():
        return  # optional + off -> pure-markdown; nothing to do
    if not _qdrant_up():
        log("vector: Qdrant down — skipping insert")
        return False
    rust_index = _rust("engram-index")
    if rust_index and rust_embedding_supported():
        return _per_tenant("vector", lambda tenant, slug: _run(_scoped(
            [str(rust_index), "--config", str(ENGRAM_CONFIG)], tenant, slug)) == 0)
    return _run([_vector_python(), str(ENGRAM_VECTOR / "vector_sync.py"), "--insert"]) == 0

def task_wiki():
    """Index each tenant's Obsidian vault.

    Per TENANT, not per store: a vault belongs to an identity, and several of a
    tenant's memory stores would otherwise each trigger a full re-walk of the
    same vault. Tenants with no `vault:` are skipped silently — that is the
    normal state for an identity that only keeps memories.

    Needs the Rust indexer; there is no Python wiki path, so when the binary is
    absent or the provider is one it cannot serve, this is a no-op rather than a
    fallback to something that would write a different index.
    """
    if not _vector_enabled():
        return
    rust_wiki = _rust("engram-wiki-index")
    if not rust_wiki or not rust_embedding_supported():
        return
    if not _qdrant_up():
        log("wiki: Qdrant down — skipping")
        return False
    config = cfg()
    declared = (config.get("tenants") or {}) if isinstance(config, dict) else {}
    vaulted = [name for name in sorted(declared)
               if ((declared[name] or {}).get("vault") or "").strip()]
    if not vaulted:
        return
    results = []
    for name in vaulted:
        try:
            results.append(_run([str(rust_wiki), "--config", str(ENGRAM_CONFIG),
                                 "--tenant", name]) == 0)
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
    # already bounded internally (harvest max_files_per_run, stage-apply max_per_run),
    # so a failure here is a real fault worth retrying, not runaway work.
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
    Codex-reviewed (needs generate) + reversible. No-op unless auto_curate.enabled=true.
    Uses the vector venv (qdrant-client) for the ANN clustering."""
    if not (cfg().get("auto_curate") or {}).get("enabled"):
        return
    if not _generate_available():
        log("curate: no generate backend — deferring auto-consolidation")
        return False
    ac = ENGRAM_BIN / "memory_auto_curate.py"
    if ac.exists():
        rust_lifecycle = _rust("engram-lifecycle")
        if rust_lifecycle:
            return _run([str(rust_lifecycle), "--bin", str(ENGRAM_BIN), "--mode", "curate"]) == 0
        _run([_vector_python(), str(ac), "--apply"])


def _graphiti_maintenance(mode: str, *python_args: str) -> bool:
    """Run a Graphiti export/reconcile pass, or skip it under a native reader.

    `engram-graph-sync` is a thin wrapper that shells out to graph/graph_sync.py,
    so BOTH branches here write and verify the legacy Graphiti schema. The old
    condition had it backwards: it reached for the wrapper precisely when the
    backend was `native`, running a Graphiti export while recall read the native
    index — the same split brain that task_graph was fixed for, left in place on
    the export and reconcile jobs.

    There is no native export or reconcile yet, and operating on an index nothing
    reads is worse than not operating: it looks like maintenance is happening.
    """
    if not graphiti_compat_enabled():
        log(f"{mode}: native backend selected and there is no native {mode} — "
            f"SKIPPING (graph.backend: graphiti_compat enables the Graphiti one)")
        return False
    # Per tenant: export regenerates .md from ONE store's episodes and reconcile
    # reads ONE group, so an unscoped pass operates on whichever store the
    # environment names and reports success for the rest.
    rust_sync = _rust("engram-graph-sync")
    if rust_sync:
        return _per_tenant(mode, lambda tenant, slug: _run(_scoped(
            [str(rust_sync), "--config", str(ENGRAM_CONFIG),
             "--graph-dir", str(ENGRAM_GRAPH)], tenant, slug)
            + ["--mode", mode]) == 0)
    return _per_tenant(mode, lambda tenant, slug: _run(_scoped(
        [sys.executable, str(ENGRAM_GRAPH / "graph_sync.py")], tenant, slug)
        + list(python_args)) == 0)

def task_export():
    if not _neo4j_up():
        return False
    return _graphiti_maintenance("export", "--export", "--verify")

def task_reconcile():
    if not _neo4j_up():
        return False
    return _graphiti_maintenance("reconcile", "--reconcile")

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
# simply creates a fresh file. (llm_events.jsonl rotates itself.)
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
         "logs": task_logs}


def tick(force=None):
    iv, st, now = intervals(), load_state(), int(time.time())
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
    save_state(st)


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
    if "--force" in a:
        tick(force=a[a.index("--force") + 1])
        return
    if "--loop" in a:
        base = int(a[a.index("--tick") + 1]) if "--tick" in a else 60
        log(f"engram-daemon loop start (base tick {base}s; backend={cfg().get('backend','ollama')})")
        while True:
            try:
                tick()
            except Exception as e:
                log(f"tick ERROR: {e}")
            time.sleep(base)
    tick()  # default: --once


if __name__ == "__main__":
    main()
