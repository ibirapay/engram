#!/usr/bin/env python3
"""engram_graph_query.py: ask the graph add-on a question through `engram-graph-query`.

The Python side (the one-store API, Atlas, the TUI) never reads the graph itself. It
runs the Rust binary `engram-graph-query`, which prints one JSON document for the
stores the caller names, whichever add-on the install selects (sqlite, graphiti).
There is one implementation of the scoped reads, in Rust; this module only spawns it,
reads the document and turns every way it can go wrong into an explicit exception.

There is deliberately no stdlib fast path: a spawn is about 11 ms, and an "identical"
SQL copy in Python is exactly the unscoped query this seam replaced.

    doc = stats(["-root", "-srv-a"])           # the whole document (rows + totals)
    rows = evidence(["-root"])                 # {slug: row}
    row = neighbors("-root", "Traefik", 20)    # the one row

Every row carries `ok`. A call returns normally when the document is complete, even if
some rows failed (the binary exits 4): look at each row's `ok` and `error`. Exceptions
are for the call as a whole:

  GraphQueryUnavailable  no binary, a binary older than this helper, a crash, a
                         timeout, output that is not a document, a contract mismatch
  GraphQueryRefused      exit 3: the selected add-on cannot answer; the message is the
                         operator hint
  GraphQueryUsage        exit 2 with a document that names its verb: the config or the
                         tenant is unusable (a parse-level usage document is version skew)

Lookup of the binary, first hit wins, nothing else:

  1. $ENGRAM_GRAPH_QUERY   (tests, operators; when set it is the only candidate)
  2. <$ENGRAM_BIN or ~/.claude>/rust/engram-graph-query

The child gets the environment of the caller plus, when `ENGRAM_BIN` is not set, the
directory this module resolved: Python falls back to the passwd home where Rust falls
back to `/`, and a Graphiti store whose state directory is missing reads as "nothing
synced", so the mismatch would be a silent wrong answer.

Stdlib only; runs on Python 3.9.
"""
from __future__ import annotations

import hashlib
import importlib.util
import json
import os
import signal
import subprocess
from pathlib import Path

TOOL = "engram-graph-query"
DEFAULT_TIMEOUT_MS = 10_000

# The subprocess is killed this long after the budget it was told, so a binary that
# ignores its own deadline (a synchronous SQLite call) still cannot hold a caller.
GRACE_S = 2.0

VERBS = ("stats", "neighbors", "synced-files", "evidence")

# Error kinds the binary prints for an unusable invocation (exit 2).
_USAGE_KINDS = ("usage", "config", "tenant")

_STDERR_TAIL = 400


class GraphQueryError(Exception):
    """Base class. `kind` is a short machine-readable reason."""

    kind = "error"

    def __init__(self, message: str, kind: str | None = None):
        super().__init__(message)
        if kind is not None:
            self.kind = kind


class GraphQueryUnavailable(GraphQueryError):
    """The graph cannot be asked: no binary, a binary too old, a crash, a timeout,
    output that is not a document, or a contract number this helper does not speak."""

    kind = "unavailable"


class GraphQueryRefused(GraphQueryError):
    """Exit 3: the selected add-on is unknown, not built, or cannot answer this verb.
    The message is the operator hint."""

    kind = "refused"


class GraphQueryUsage(GraphQueryError):
    """Exit 2 with a document that names its verb: the config, the tenant or the run is unusable."""

    kind = "usage"


# --- the contract number, read from engram_addons -------------------------------------

_ADDONS = None


def _addons():
    """bin/engram_addons.py from this module's own directory (never sys.path, so the
    helper and the contract number always come from the same install)."""
    global _ADDONS
    if _ADDONS is None:
        path = Path(__file__).resolve().parent / "engram_addons.py"
        try:
            spec = importlib.util.spec_from_file_location("_engram_graph_query_addons", path)
            module = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(module)
            version = module.GRAPH_CONTRACT_VERSION
            if isinstance(version, bool) or not isinstance(version, int):
                raise TypeError("GRAPH_CONTRACT_VERSION is %r" % (version,))
        except Exception as error:  # ImportError, OSError, SyntaxError, AttributeError...
            raise GraphQueryUnavailable(
                "engram_graph_query.py cannot read the contract number from %s (%s); "
                "re-run install.sh so the two files come from the same engram" % (path, error),
                kind="helper",
            )
        _ADDONS = module
    return _ADDONS


def contract_version() -> int:
    """The contract number this helper speaks, read from engram_addons."""
    return _addons().GRAPH_CONTRACT_VERSION


# --- locating the binary -------------------------------------------------------------


def _text(value) -> str:
    return value.strip() if isinstance(value, str) else ""


def _engram_home(engram_bin, env) -> Path:
    """<engram_bin argument>, else $ENGRAM_BIN, else ~/.claude."""
    explicit = _text(str(engram_bin)) if engram_bin is not None else ""
    if explicit:
        return Path(explicit)
    from_env = _text(env.get("ENGRAM_BIN"))
    if from_env:
        return Path(from_env)
    return Path.home() / ".claude"


def _candidates(engram_bin, env) -> list:
    override = _text(env.get("ENGRAM_GRAPH_QUERY"))
    if override:
        return [Path(override)]
    return [_engram_home(engram_bin, env) / "rust" / TOOL]


def _usable(path: Path) -> bool:
    return path.is_file() and os.access(str(path), os.X_OK)


def find_binary(engram_bin=None, env=None):
    """The engram-graph-query to run, or None. `env` defaults to os.environ."""
    env = os.environ if env is None else env
    for candidate in _candidates(engram_bin, env):
        if _usable(candidate):
            return candidate
    return None


def _config_path(config, engram_bin, env) -> Path:
    """What Rust's `config_path` resolves: the argument, $ENGRAM_CONFIG, then
    <engram home>/engram.yaml. Always passed explicitly, so child and parent agree."""
    explicit = _text(str(config)) if config is not None else ""
    if explicit:
        return Path(explicit)
    from_env = _text(env.get("ENGRAM_CONFIG"))
    if from_env:
        return Path(from_env)
    return _engram_home(engram_bin, env) / "engram.yaml"


# --- running it -----------------------------------------------------------------------


def _tail(data) -> str:
    return (data or b"").decode("utf-8", "replace").strip()[-_STDERR_TAIL:]


def _document(stdout):
    """The one JSON document the binary prints, or None when stdout is anything else."""
    try:
        text = stdout.decode("utf-8")
        doc = json.loads(text)
    except (ValueError, UnicodeDecodeError):
        return None
    if not isinstance(doc, dict) or doc.get("tool") != TOOL:
        return None
    return doc


def _error_of(doc):
    error = doc.get("error") if doc else None
    return error if isinstance(error, dict) else {}


def _check_contract(doc, verb):
    want = contract_version()
    got = doc.get("contract")
    if isinstance(got, bool) or got != want:
        raise GraphQueryUnavailable(
            "%s answered with contract %r but this helper speaks %r; it is from a different "
            "engram, re-run install.sh" % (TOOL, got, want),
            kind="contract",
        )
    if doc.get("verb") not in (verb, None):
        raise GraphQueryUnavailable(
            "%s answered '%s' to a '%s' request" % (TOOL, doc.get("verb"), verb), kind="contract")


def _kill_group(proc) -> None:
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except (OSError, ProcessLookupError):
        proc.kill()


def query(verb, slugs, *, tenant=None, config=None, entity=None, limit=None,
          timeout_ms=DEFAULT_TIMEOUT_MS, engram_bin=None, env=None) -> dict:
    """Run `engram-graph-query <verb>` for `slugs` and return its document.

    Returns the document on exit 0 (every row ok) and on exit 4 (complete, some rows
    failed: check each row's `ok`). Raises GraphQueryUnavailable, GraphQueryRefused or
    GraphQueryUsage otherwise.

    `tenant` is passed (as --tenant=) only when the caller gives it: the binary treats it
    as a cross-check, so only a one-store caller should name one. `config` defaults like
    Rust's: $ENGRAM_CONFIG, then <engram home>/engram.yaml. `env` is the child's base
    environment (default os.environ).
    """
    if verb not in VERBS:
        raise GraphQueryUsage("unknown graph query verb %r (one of %s)" % (verb, ", ".join(VERBS)),
                              kind="usage")
    if isinstance(slugs, (str, bytes)) or not slugs:
        raise GraphQueryUsage("%s needs a non-empty list of store slugs" % verb, kind="usage")
    slugs = list(slugs)
    if not all(isinstance(slug, str) and slug for slug in slugs):
        raise GraphQueryUsage("every store slug must be a non-empty string", kind="usage")
    if verb == "neighbors" and not (isinstance(entity, str) and entity.strip()):
        raise GraphQueryUsage("neighbors needs an entity", kind="usage")
    if verb == "neighbors" and limit is not None and (
            isinstance(limit, bool) or not isinstance(limit, int) or limit < 0):
        raise GraphQueryUsage("limit must be a non-negative integer, not %r" % (limit,), kind="usage")
    if isinstance(timeout_ms, bool) or not isinstance(timeout_ms, int) or timeout_ms <= 0:
        raise GraphQueryUsage("timeout_ms must be a positive integer, not %r" % (timeout_ms,),
                              kind="usage")

    base = os.environ if env is None else env
    exe = find_binary(engram_bin, base)
    if exe is None:
        looked = ", ".join(str(path) for path in _candidates(engram_bin, base))
        raise GraphQueryUnavailable(
            "%s is not installed (looked in %s); run install.sh" % (TOOL, looked),
            kind="not_installed")
    contract_version()  # an unreadable engram_addons makes every query unavailable

    argv = [str(exe), "--config", str(_config_path(config, engram_bin, base)),
            "--timeout-ms", str(timeout_ms), verb]
    argv += ["--slug=%s" % slug for slug in slugs]
    if tenant:
        argv.append("--tenant=%s" % tenant)
    if verb == "neighbors":
        argv.append("--entity=%s" % entity)
        if limit is not None:
            argv.append("--limit=%d" % limit)

    child_env = dict(base)
    if not _text(child_env.get("ENGRAM_BIN")):
        child_env["ENGRAM_BIN"] = str(_engram_home(engram_bin, base))

    budget_s = timeout_ms / 1000.0 + GRACE_S
    try:
        # Its own session, so a timeout can kill the binary and anything it started: a
        # grandchild holding the pipes open would otherwise outlive the deadline.
        proc = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, env=child_env, start_new_session=True)
    except ValueError as error:  # an embedded NUL in an argument
        raise GraphQueryUsage("%s cannot be run with these arguments: %s" % (TOOL, error),
                              kind="usage")
    except OSError as error:
        raise GraphQueryUnavailable("%s could not be run (%s): %s" % (TOOL, exe, error),
                                    kind="spawn")
    try:
        stdout, stderr_bytes = proc.communicate(timeout=budget_s)
    except subprocess.TimeoutExpired:
        _kill_group(proc)
        proc.communicate()
        raise GraphQueryUnavailable(
            "%s did not answer '%s' within %.0f s" % (TOOL, verb, budget_s), kind="timeout")
    except BaseException:
        _kill_group(proc)
        proc.wait()
        raise

    code = proc.returncode
    doc = _document(stdout)
    stderr = _tail(stderr_bytes)

    if doc is not None:
        _check_contract(doc, verb)
    if code in (0, 4):
        if doc is None:
            raise GraphQueryUnavailable(
                "%s printed no JSON document for '%s' (exit %d)%s" % (
                    TOOL, verb, code, ": " + stderr if stderr else ""),
                kind="output")
        rows = doc.get("rows")
        if not isinstance(rows, list) or not all(isinstance(row, dict) for row in rows):
            raise GraphQueryUnavailable("%s's '%s' document has no rows list" % (TOOL, verb),
                                        kind="output")
        if (code == 0) != (doc.get("ok") is True):
            raise GraphQueryUnavailable(
                "%s exited %d but its document says ok=%r" % (TOOL, code, doc.get("ok")),
                kind="output")
        return doc

    error = _error_of(doc)
    message = error.get("message") if isinstance(error.get("message"), str) else ""
    if code == 3:
        raise GraphQueryRefused(message or stderr or "%s cannot answer '%s'" % (TOOL, verb),
                                kind=_text(error.get("kind")) or "addon_unavailable")
    if code == 2:
        # A usage document with no verb is clap refusing the argv (an unknown verb or
        # flag): this helper validated everything it sends, so the binary is older than
        # it. A document that names its verb got past parsing: config, tenant or run-level
        # trouble, the caller's to fix.
        parse_failure = doc is not None and error.get("kind") == "usage" and doc.get("verb") is None
        if doc is not None and error.get("kind") in _USAGE_KINDS and message and not parse_failure:
            raise GraphQueryUsage(message, kind=error["kind"])
        detail = (message[:_STDERR_TAIL].strip() if parse_failure and message else stderr)
        raise GraphQueryUnavailable(
            "%s did not answer '%s' (exit 2)%s; it predates this engram, re-run install.sh" % (
                TOOL, verb, ": " + detail if detail else ""),
            kind="skew")
    if code < 0:
        raise GraphQueryUnavailable(
            "%s was killed by signal %d while answering '%s'" % (TOOL, -code, verb), kind="crash")
    raise GraphQueryUnavailable(
        "%s failed on '%s' (exit %d)%s" % (
            TOOL, verb, code, ": " + (message or stderr) if (message or stderr) else ""),
        kind="crash")


# --- the verbs ------------------------------------------------------------------------


def rows_by_slug(doc) -> dict:
    """{slug: row} over a document's rows. A slug asked twice keeps its last row."""
    return {row.get("slug"): row for row in doc.get("rows", []) if isinstance(row, dict)}


def stats(slugs, **kw) -> dict:
    """The whole stats document: `rows` (one per slug) and the `totals`."""
    return query("stats", slugs, **kw)


def neighbors(slug, entity, limit=50, **kw) -> dict:
    """The row for `slug`: `edges: [{rel, other, fact}]` when it is ok."""
    doc = query("neighbors", [slug], entity=entity, limit=limit, **kw)
    row = rows_by_slug(doc).get(slug)
    if row is None:
        raise GraphQueryUnavailable("%s's neighbors document has no row for '%s'" % (TOOL, slug),
                                    kind="output")
    return row


def synced_files(slugs, **kw) -> dict:
    """{slug: row}; an ok row has `files: [{file, synced_at, content_sha256?}]`."""
    return rows_by_slug(query("synced-files", slugs, **kw))


def evidence(slugs, **kw) -> dict:
    """{slug: row}; an ok row has `files: [{file, state, entities, synced_at, ...}]`."""
    return rows_by_slug(query("evidence", slugs, **kw))


# --- staleness ------------------------------------------------------------------------


def is_stale(path, synced):
    """Was `path` edited after the graph took it in? `synced` is the file entry of a
    synced-files or evidence row.

    True or False when it can be measured, None when it cannot (the caller never counts
    None as stale):

      * `content_sha256` present: sha256 of the file's bytes differs from it;
      * else `synced_at` present: the file's mtime (whole seconds) is after it, the
        rule the SQLite graph has always used;
      * neither, or the file cannot be read: None.
    """
    if not isinstance(synced, dict):
        return None
    sha = synced.get("content_sha256")
    if isinstance(sha, str) and sha.strip():
        try:
            digest = hashlib.sha256(Path(path).read_bytes()).hexdigest()
        except OSError:
            return None
        return digest != sha.strip().lower()
    at = synced.get("synced_at")
    if isinstance(at, (int, float)) and not isinstance(at, bool):
        try:
            return int(Path(path).stat().st_mtime) > int(at)
        except OSError:
            return None
    return None
