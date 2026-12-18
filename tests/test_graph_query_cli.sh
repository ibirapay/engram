#!/usr/bin/env bash
# test_graph_query_cli.sh: the Python helper (bin/engram_graph_query.py) against the REAL
# engram-graph-query binary, over a throwaway SQLite graph.
#
# tests/test_graph_query_helper.py covers every helper branch against a stub; this checks
# that the two halves agree: the argv the helper builds is what clap accepts, the
# documents parse, the exit codes map to the exceptions, and the child sees the
# environment the helper gives it. Nothing outside a temp directory is read or written.
#
# SKIPPED unless the binary is built: set ENGRAM_GRAPH_QUERY, or run
# `cargo build -p engram-app --bin engram-graph-query` (target/debug or target/release).
set -uo pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"

BIN="${ENGRAM_GRAPH_QUERY:-}"
if [[ -z "$BIN" ]]; then
    for dir in "${CARGO_TARGET_DIR:-$REPO/target}"/{release,debug}; do
        [[ -x "$dir/engram-graph-query" ]] && { BIN="$dir/engram-graph-query"; break; }
    done
fi
if [[ -z "$BIN" || ! -x "$BIN" ]]; then
    echo "skip — engram-graph-query is not built (cargo build -p engram-app --bin engram-graph-query)"
    exit 0
fi
command -v python3 >/dev/null || { echo "skip — python3 not found"; exit 0; }

T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
export HOME="$T/home"; mkdir -p "$HOME"
python3 -I - "$REPO" "$BIN" "$T" <<'PY'
import json
import os
import sqlite3
import sys
from pathlib import Path

repo, binary, tmp = Path(sys.argv[1]), Path(sys.argv[2]).resolve(), Path(sys.argv[3])
sys.path.insert(0, str(repo / "bin"))
import engram_graph_query as gq

failures = []


def check(label, got, want):
    if got != want:
        failures.append("%s: got %r, want %r" % (label, got, want))


def raises(label, exc, fn):
    try:
        fn()
    except Exception as error:  # noqa: BLE001
        if type(error) is not exc:
            failures.append("%s: raised %s: %s, want %s" % (label, type(error).__name__, error, exc.__name__))
        return error
    failures.append("%s: no exception, want %s" % (label, exc.__name__))


# Every vault is a throwaway directory under tmp: validate_tenants canonicalizes each
# vault and requires it to exist, and nothing outside the temp directory may be read.
VAULTS = tmp / "vaults"
for _vault in ("homelab", "bbhost"):
    (VAULTS / _vault).mkdir(parents=True)
TENANTS = ("tenants:\n  homelab:\n    slugs: ['-root', '-srv-a']\n    vault: %s\n"
           "  bbhost:\n    slugs: ['-srv-b']\n    vault: %s\n") % (VAULTS / "homelab", VAULTS / "bbhost")
SYNCED_AT = 1_700_000_000


def schema():
    """The SCHEMA constant of the SQLite graph, read from its source so it cannot drift."""
    text = (repo / "crates" / "engram-graph" / "src" / "sqlite.rs").read_text()
    start = text.index('const SCHEMA: &str = "') + len('const SCHEMA: &str = "')
    return text[start:text.index('";', start)]


def world(name, config=TENANTS, db=True):
    """A config directory (and, when `db`, its graph.db) under tmp; returns the config path."""
    root = tmp / name
    root.mkdir()
    cfg = root / "engram.yaml"
    if config is not None:
        cfg.write_text(config)
    if db:
        (root / "index").mkdir()
        conn = sqlite3.connect(str(root / "index" / "graph.db"))
        conn.executescript(schema())
        for tenant, slug, file, sha in (("homelab", "-root", "a.md", "sha"), ("homelab", "-root", "b.md", None),
                                        ("homelab", "-srv-a", "c.md", "sha"), ("bbhost", "-srv-b", "d.md", "sha")):
            cur = conn.execute(
                "INSERT INTO memories (tenant, slug, file, name, body, search_l, sha, synced_at, updated_at) "
                "VALUES (?, ?, ?, 'n', 'corpo', '', ?, ?, 1)",
                (tenant, slug, file, sha, SYNCED_AT if sha else None))
            conn.execute(
                "INSERT INTO triples (memory_id, tenant, slug, memory_file, key, subject, relation, object, "
                "subject_l, object_l, triple_l, confidence, temporal, status, created_at, updated_at) "
                "VALUES (?, ?, ?, ?, 'k', 'Traefik', 'hosts', ?, 'traefik', ?, 't', 0.95, 'current', 'active', 1, 1)",
                (cur.lastrowid, tenant, slug, file, file, file.lower()))
        conn.commit()
        conn.close()
    return cfg


def env(**extra):
    base = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": os.environ["HOME"],
            "ENGRAM_GRAPH_QUERY": str(binary)}
    base.update(extra)
    return base


cfg = world("main")

# --- stats, scoped per (tenant, slug), over the real binary -----------------------------
doc = gq.stats(["-root", "-srv-a", "-srv-b"], config=cfg, env=env())
check("stats: ok document", (doc["ok"], doc["addon"], doc["granularity"], doc["contract"]),
      (True, "sqlite", "slug", gq.contract_version()))
rows = gq.rows_by_slug(doc)
check("stats: tenants follow the slug owner",
      {slug: row["tenant"] for slug, row in rows.items()},
      {"-root": "homelab", "-srv-a": "homelab", "-srv-b": "bbhost"})
check("stats: -root", rows["-root"]["stats"], {"episodes": 2, "entities": 3, "facts": 2})
check("stats: -srv-b is its own store", rows["-srv-b"]["stats"], {"episodes": 1, "entities": 2, "facts": 1})
check("stats: totals sum the stores", doc["totals"], {"episodes": 4, "entities": 7, "facts": 4})

# --- synced files and evidence -----------------------------------------------------------
files = gq.synced_files(["-root", "-srv-b"], config=cfg, env=env())
check("synced-files: only committed rows", [f["file"] for f in files["-root"]["files"]], ["a.md"])
check("synced-files: synced_at", files["-root"]["files"][0]["synced_at"], SYNCED_AT)
evidence = gq.evidence(["-root"], config=cfg, env=env())["-root"]
check("evidence: states", {f["file"]: f["state"] for f in evidence["files"]},
      {"a.md": "indexed", "b.md": "partial"})
check("evidence: entities", evidence["files"][0]["entities"], ["Traefik", "a.md"])

# --- is_stale over real rows ---------------------------------------------------------------
memory = tmp / "a.md"
memory.write_text("x")
indexed = next(f for f in evidence["files"] if f["file"] == "a.md")
os.utime(memory, (SYNCED_AT - 100, SYNCED_AT - 100))
check("is_stale: file older than the sync", gq.is_stale(memory, indexed), False)
os.utime(memory, (SYNCED_AT + 100, SYNCED_AT + 100))
check("is_stale: file edited after the sync", gq.is_stale(memory, indexed), True)
check("is_stale: a never-synced row has nothing to compare",
      gq.is_stale(memory, next(f for f in evidence["files"] if f["file"] == "b.md")), None)

# --- neighbors -------------------------------------------------------------------------------
row = gq.neighbors("-root", "traefik", 10, config=cfg, env=env())
check("neighbors: ok row", row["ok"], True)
check("neighbors: edges of the store only", sorted(edge["other"] for edge in row["edges"]), ["a.md", "b.md"])
check("neighbors: a hyphen-leading entity is accepted by clap",
      gq.neighbors("-root", "-nobody", config=cfg, env=env())["edges"], [])

# --- exit 4: failed rows come back in a complete document --------------------------------
doc = gq.stats(["-root", "-nobody", "a/b"], config=cfg, env=env())
check("rows that failed: document", doc["ok"], False)
rows = gq.rows_by_slug(doc)
check("rows that failed: kinds", {slug: (row["ok"], row.get("error", {}).get("kind")) for slug, row in rows.items()},
      {"-root": (True, None), "-nobody": (False, "unowned_store"), "a/b": (False, "invalid_slug")})
doc = gq.stats(["-root", "-srv-b"], tenant="homelab", config=cfg, env=env())
check("--tenant is a cross-check", gq.rows_by_slug(doc)["-srv-b"]["error"]["kind"], "foreign_slug")

# --- ENGRAM_TENANT in the environment does not narrow a multi-tenant call --------------------
doc = gq.stats(["-root", "-srv-b"], config=cfg, env=env(ENGRAM_TENANT="homelab"))
check("ENGRAM_TENANT is ignored", (doc["ok"], sorted(gq.rows_by_slug(doc))), (True, ["-root", "-srv-b"]))

# --- exit 2 and 3 -------------------------------------------------------------------------------
error = raises("unknown tenant", gq.GraphQueryUsage,
               lambda: gq.stats(["-root"], tenant="nobody", config=cfg, env=env()))
check("unknown tenant: kind", error.kind if error else None, "tenant")
error = raises("config that does not load", gq.GraphQueryUsage,
               lambda: gq.stats(["-root"], config=tmp / "missing" / "engram.yaml", env=env()))
check("config that does not load: kind", error.kind if error else None, "config")
# An add-on this binary lacks is refused as unavailable (exit 3). Which one that is
# depends on the build's features, so each optional add-on is tried: one it lacks must be
# refused; one it has answers as a backend that cannot connect (no password here), never
# as "unavailable".
refused_any = False
for name in ("neo4j", "graphiti"):
    w = world(name, config="addons:\n  graph: %s\n" % name, db=False)
    try:
        rows = gq.evidence(["-root"], config=w, env=env())
        # built in: it is asked, and with no server its row carries the error
        check("%s: built in, no server: the row is not ok" % name,
              rows.get("-root", {}).get("ok"), False)
    except gq.GraphQueryRefused as error:
        check("an add-on that is not built (%s): kind" % name, error.kind, "addon_unavailable")
        refused_any = True
    except gq.GraphQueryError as error:
        check("a built add-on with no server (%s) is not 'unavailable'" % name,
              getattr(error, "kind", None) != "addon_unavailable", True)
if not refused_any:
    print("note: this binary has every optional graph add-on; the not-built refusal is "
          "covered by the Rust tests")

# --- version skew: a request the binary does not know is "unavailable", not a caller bug ----
# clap refuses it and the binary prints a usage document with verb null (exit 2). The
# helper validates its own verb, slugs and limit, so only an older binary can say this:
# a wrapper that appends a flag the binary does not know stands in for a newer helper.
wrapper = tmp / "newer-helper-wrapper"
wrapper.write_text('#!/bin/sh\nexec "%s" "$@" --flag-from-the-future=1\n' % binary)
wrapper.chmod(0o755)
error = raises("a flag the binary does not know", gq.GraphQueryUnavailable,
               lambda: gq.stats(["-root"], config=cfg, env=env(ENGRAM_GRAPH_QUERY=str(wrapper))))
check("a flag the binary does not know: kind", error.kind if error else None, "skew")
check("a flag the binary does not know: message",
      error is not None and "predates this engram" in str(error) and "re-run install.sh" in str(error)
      and "--flag-from-the-future" in str(error), True)
raises("a caller mistake never reaches clap", gq.GraphQueryUsage,
       lambda: gq.neighbors("-root", "x", -3, config=cfg, env=env()))

# --- a missing graph.db answers empty and is not created -------------------------------------
empty = world("empty", db=False)
doc = gq.stats(["-root", "-srv-b"], config=empty, env=env())
check("no graph.db: zeros", (doc["ok"], doc["totals"]), (True, {"episodes": 0, "entities": 0, "facts": 0}))
check("no graph.db: evidence is empty", gq.evidence(["-root"], config=empty, env=env())["-root"]["files"], [])
check("no graph.db: nothing created", sorted(p.name for p in empty.parent.iterdir()), ["engram.yaml"])

# --- the installed layout: ENGRAM_BIN alone finds the binary and the config ---------------------
home = tmp / "engram-home"
(home / "rust").mkdir(parents=True)
(home / "rust" / "engram-graph-query").symlink_to(binary)
(home / "engram.yaml").write_text(TENANTS)  # vaults are the throwaway ones above
(home / "index").mkdir()
(home / "index" / "graph.db").write_bytes((cfg.parent / "index" / "graph.db").read_bytes())
installed = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": str(tmp / "no-such-home"), "ENGRAM_BIN": str(home)}
doc = gq.stats(["-root"], env=installed)
check("ENGRAM_BIN: binary, config and graph found", (doc["ok"], doc["totals"]),
      (True, {"episodes": 2, "entities": 3, "facts": 2}))
doc = gq.stats(["-root"], env={k: v for k, v in installed.items() if k != "ENGRAM_BIN"}, engram_bin=home)
check("engram_bin argument", doc["ok"], True)

if failures:
    print("FAIL: test_graph_query_cli.sh")
    for line in failures:
        print("  - " + line)
    sys.exit(1)
print("ok: test_graph_query_cli.sh")
PY
exit $?
