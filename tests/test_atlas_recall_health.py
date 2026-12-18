#!/usr/bin/env python3
"""The Atlas "Recall health" page: GET /api/atlas/recall-health (atlas/atlas_api.py).

The endpoint summarises the recall telemetry log the `log` observe add-on writes
(<log dir>/observe/recall.jsonl, schema in crates/engram-hybrid/src/observe.rs). Covers:
  * the numbers: per-leg p50/p95, timeout and error rates, the floor's "unknown" rate,
    recalls per hour, the top failing reason, the time series;
  * the rotated generation (recall.jsonl.1) is read too, and the window filters by time;
  * the degrade paths: no log with the add-on off, on, or unknowable (an old
    engram_addons.py), an empty window, corrupt lines: `available: false` plus a hint,
    never an exception;
  * the answer is content-free (a stray `prompt` field in the log never comes back);
  * the cache, the window grammar, and that ENGRAM_LOG_DIR decides where the log is.
"""
import importlib.util
import json
import os
import sys
import tempfile
import time
import types
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FAILURES = []

# What RecallHealthPage reads (atlas/src/main.jsx).
PAGE_FIELDS = {"available", "enabled", "hint", "window", "path", "recalls", "per_hour",
               "span_seconds", "sources", "outcomes", "total_ms", "legs", "floor",
               "unscored_rate", "top_failure", "failures", "bucket_seconds", "series",
               "skipped_lines"}
LEG_FIELDS = {"status", "runs", "p50_ms", "p95_ms", "timeout_rate", "error_rate", "avg_hits"}

STUB_API = '''
import memory_ai


class _App:
    def __getattr__(self, name):
        return lambda *a, **k: (lambda fn: fn)


app = _App()
'''


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


def load_atlas(claude):
    for f in (ROOT / "bin").glob("*.py"):
        (claude / f.name).write_bytes(f.read_bytes())
    (claude / "engram_api.py").write_text(STUB_API)
    sys.path.insert(0, str(claude))
    fake = types.ModuleType("fastapi")
    fake.Body = fake.Query = lambda *a, **k: None
    fake.HTTPException = Exception
    static = types.ModuleType("fastapi.staticfiles")
    static.StaticFiles = lambda **k: None
    saved = {k: sys.modules.get(k) for k in ("fastapi", "fastapi.staticfiles")}
    sys.modules["fastapi"], sys.modules["fastapi.staticfiles"] = fake, static
    try:
        spec = importlib.util.spec_from_file_location("atlas_api_recall_health_test",
                                                      ROOT / "atlas" / "atlas_api.py")
        mod = importlib.util.module_from_spec(spec)
        sys.modules[spec.name] = mod
        spec.loader.exec_module(mod)
        return mod
    finally:
        for k, v in saved.items():
            if v is None:
                sys.modules.pop(k, None)
            else:
                sys.modules[k] = v


def leg(status, ms, hits=0, reason=None):
    row = {"status": status, "ms": ms, "hits": hits}
    if reason:
        row["reason"] = reason
    return row


def line(ts, source="hook", vector=("ok", 30), total=60, unknown=0, kept=1, dropped=0,
         outcome="ok", results=2, scored=2, **extra):
    """One telemetry record in the Rust schema."""
    record = {
        "v": 1, "ts": ts, "source": source, "mode": "fast", "outcome": outcome,
        "tenant": None, "slug": "-root", "prompt_chars": 120,
        "legs": {
            "keyword": leg("ok", 10, 3),
            "vector": leg(vector[0], vector[1], 2 if vector[0] == "ok" else 0,
                          "timeout" if vector[0] == "timeout" else
                          "unreachable" if vector[0] == "error" else None),
            "graph": leg("skipped", 0),
        },
        "fused": 2, "results": results, "scored": scored,
        "floor": {"min_cosine": 0.45, "mode": "shadow", "kept": kept, "dropped": dropped,
                  "unknown": unknown},
        "injected": 1, "injected_facts": 0, "total_ms": total, "budget_ms": 2500,
    }
    record.update(extra)
    return record


def write_log(directory, records, name="recall.jsonl", raw=()):
    directory.mkdir(parents=True, exist_ok=True)
    with open(directory / name, "w") as handle:
        for record in records:
            handle.write(json.dumps(record) + "\n")
        for text in raw:
            handle.write(text + "\n")


def fresh(atlas, window="24h"):
    atlas._recall_health_cache.clear()
    return atlas.atlas_recall_health(window)


def test_the_numbers(claude, atlas, logs):
    now = time.time()
    records = []
    # 10 recalls over the last hour: vector timed out 4 times (1000 ms), failed once
    # (7 ms), answered 5 times (20..100 ms). Floor: unknown on every timed-out recall.
    for i in range(10):
        ts = now - 3000 + i * 60
        if i < 4:
            records.append(line(ts, vector=("timeout", 1000), total=1010, unknown=2, kept=0,
                                scored=0))
        elif i == 4:
            records.append(line(ts, source="mcp", vector=("error", 7), total=15, unknown=2,
                                kept=0, scored=0))
        else:
            records.append(line(ts, vector=("ok", 20 * (i - 4)), total=40, kept=2, scored=2))
    records.append(line(now - 100, outcome="timeout", legs={}, results=0, scored=0,
                        floor=None, error="timeout", total_ms=2500))
    write_log(logs, records)
    got = fresh(atlas)
    check("available", got["available"], True)
    check("page fields", PAGE_FIELDS - set(got), set())
    check("window", (got["window"], got["window_seconds"]), ("24h", 86400))
    check("recalls", got["recalls"], 11)
    check("sources", got["sources"], {"hook": 10, "mcp": 1})
    check("outcomes", got["outcomes"], {"ok": 10, "timeout": 1, "error": 0})
    vector = got["legs"]["vector"]
    check("leg fields", LEG_FIELDS - set(vector), set())
    check("vector statuses", vector["status"],
          {"ok": 5, "timeout": 4, "error": 1, "skipped": 0, "disabled": 0})
    check("vector runs", vector["runs"], 10)
    check("vector timeout rate", vector["timeout_rate"], 0.4)
    check("vector error rate", vector["error_rate"], 0.1)
    # ascending ms: 7, 20, 40, 60, 80, 100, 1000 x4 -> p50 = 5th = 80, p95 = 10th = 1000
    check("vector p50", vector["p50_ms"], 80)
    check("vector p95", vector["p95_ms"], 1000)
    check("vector avg hits", vector["avg_hits"], 2.0)
    keyword = got["legs"]["keyword"]
    check("keyword", (keyword["runs"], keyword["p50_ms"], keyword["p95_ms"],
                      keyword["timeout_rate"], keyword["error_rate"]), (10, 10, 10, 0.0, 0.0))
    graph = got["legs"]["graph"]
    check("graph skipped is not a run", (graph["runs"], graph["p50_ms"], graph["timeout_rate"]),
          (0, None, None))
    # the hook-timeout record has no legs: it counts as a recall, not as a leg run
    check("graph status", graph["status"]["skipped"], 10)
    # floor: 5 recalls x (unknown 2, kept 0) + 5 recalls x (kept 2) = 10 unknown of 20
    check("floor", got["floor"], {"recalls": 10, "kept": 10, "dropped": 0, "unknown": 10,
                                  "unknown_rate": 0.5})
    # results 2 per ok recall (10 of them), scored on 5 of them
    check("unscored rate", got["unscored_rate"], 0.5)
    check("total p95", got["total_ms"]["p95"], 2500)
    top = got["top_failure"]
    check("top failure", (top["leg"], top["status"], top["reason"], top["count"]),
          ("vector", "timeout", "timeout", 4))
    check("top failure share", top["share"], round(4 / 11, 4))
    check("failures list", [(f["leg"], f["status"], f["reason"], f["count"])
                            for f in got["failures"]],
          [("vector", "timeout", "timeout", 4), ("recall", "timeout", "timeout", 1),
           ("vector", "error", "unreachable", 1)])
    # ~51 minutes of data in a 24 h window: the rate is over the span the log covers
    check("span", 3000 <= got["span_seconds"] <= 3100, True)
    check("per hour", abs(got["per_hour"] - 11 / (got["span_seconds"] / 3600)) < 0.05, True)
    check("series covers every recall", sum(p["recalls"] for p in got["series"]), 11)
    check("series degraded", sum(p["degraded"] for p in got["series"]), 6)
    check("series bucket", got["bucket_seconds"], 3600)
    check("series is ordered", [p["ts"] for p in got["series"]],
          sorted(p["ts"] for p in got["series"]))
    check("no skipped lines", got["skipped_lines"], 0)


def test_rotation_window_and_corruption(claude, atlas, logs):
    now = time.time()
    write_log(logs, [line(now - 600), line(now - 300)], name="recall.jsonl",
              raw=["not json", '{"v": 1}', "[1, 2]", ""])
    write_log(logs, [line(now - 7200), line(now - 3 * 86400)], name="recall.jsonl.1")
    got = fresh(atlas, "24h")
    check("both generations, inside 24 h", got["recalls"], 3)
    check("corrupt lines are counted, not fatal", got["skipped_lines"], 3)
    check("1h window", fresh(atlas, "1h")["recalls"], 2)
    check("90 minutes", fresh(atlas, "90m")["recalls"], 2)
    check("7d window", fresh(atlas, "7d")["recalls"], 4)
    # a bad window is the default, an over-long one too
    check("bad window", fresh(atlas, "banana")["window"], "24h")
    check("too long", fresh(atlas, "90d")["window"], "24h")
    check("seconds", fresh(atlas, "3600")["window_seconds"], 3600)
    # a small window gets small buckets
    check("5 minute buckets for 1 h", fresh(atlas, "1h")["bucket_seconds"], 300)


def test_the_degrade_paths(claude, atlas, logs):
    cfg = claude / "engram.yaml"
    # no log at all, the add-on off
    cfg.write_text("backend: claude\n")
    got = fresh(atlas)
    check("off: unavailable", got["available"], False)
    check("off: enabled", got["enabled"], False)
    check("off: hint names the key", "addons: {observe: [log]}" in got["hint"], True)
    check("off: names the path", str(logs / "recall.jsonl") in got["hint"], True)
    check("off: no data keys", "legs" in got, False)

    # on, but nothing logged yet
    cfg.write_text("backend: claude\naddons:\n  observe: [log]\n")
    got = fresh(atlas)
    check("on: unavailable", got["available"], False)
    check("on: enabled", got["enabled"], True)
    check("on: hint", "no recalls in this window" in got["hint"], True)

    # prometheus alone does not write the log
    cfg.write_text("backend: claude\naddons:\n  observe: [prometheus]\n")
    check("prometheus only is off", fresh(atlas)["enabled"], False)

    # a log whose lines are all old: unavailable for the window
    write_log(logs, [line(time.time() - 5 * 86400)])
    cfg.write_text("backend: claude\naddons:\n  observe: [log]\n")
    got = fresh(atlas)
    check("old lines only: unavailable", got["available"], False)
    check("old lines only: still fine for 7d", fresh(atlas, "7d")["available"], True)

    # an installed engram_addons.py that predates the add-on cannot say
    saved = atlas._addons
    atlas._addons = types.SimpleNamespace()
    (logs / "recall.jsonl").unlink()
    got = fresh(atlas)
    atlas._addons = saved
    check("unknowable: enabled", got["enabled"], None)
    check("unknowable: hint", "cannot say" in got["hint"], True)

    # an unreadable log is the same as an absent one
    (logs / "recall.jsonl").mkdir()
    check("a directory in the way", fresh(atlas)["available"], False)
    (logs / "recall.jsonl").rmdir()


def test_the_answer_is_content_free(claude, atlas, logs):
    now = time.time()
    write_log(logs, [line(now - 60, prompt="hunter2-prompt-text", memory="secret-memory-name",
                          legs={"keyword": {"status": "ok", "ms": 5, "hits": 1,
                                            "detail": "leaked-error-text"}})])
    text = json.dumps(fresh(atlas))
    for leaked in ("hunter2", "secret-memory-name", "leaked-error-text"):
        check(f"{leaked} not echoed", leaked in text, False)


def test_the_cache(claude, atlas, logs):
    now = time.time()
    write_log(logs, [line(now - 60)])
    check("first", fresh(atlas)["recalls"], 1)
    write_log(logs, [line(now - 60), line(now - 30)])
    check("cached", atlas.atlas_recall_health("24h")["recalls"], 1)
    atlas._recall_health_cache.clear()
    check("refreshed", atlas.atlas_recall_health("24h")["recalls"], 2)
    # keyed by window
    check("another window", atlas.atlas_recall_health("1h")["window"], "1h")
    # invalid windows share the default's entry, and the cache stays bounded
    atlas._recall_health_cache.clear()
    for i in range(200):
        atlas.atlas_recall_health("junk-%d" % i)
    check("invalid windows share one entry", list(atlas._recall_health_cache), ["24h"])
    for i in range(1, 60):
        atlas.atlas_recall_health("%dm" % (i + 60))
    check("bounded", len(atlas._recall_health_cache) <= atlas._RECALL_HEALTH_KEYS, True)


def test_the_log_dir(claude, atlas, logs):
    # ENGRAM_LOG_DIR wins; without it the log is under <ENGRAM_BIN>/logs
    check("env", atlas._observe_dir(), logs)
    saved = os.environ.pop("ENGRAM_LOG_DIR")
    try:
        check("default", atlas._observe_dir(), claude / "logs" / "observe")
    finally:
        os.environ["ENGRAM_LOG_DIR"] = saved


def test_the_page_is_wired():
    source = (ROOT / "atlas" / "src" / "main.jsx").read_text()
    check("page fetches the endpoint", "/api/atlas/recall-health" in source, True)
    check("nav entry", '"Recall health"' in source, True)
    for name in sorted(PAGE_FIELDS - {"path", "available", "enabled"}):
        check(f"page reads {name}", name in source, True)


def main():
    with tempfile.TemporaryDirectory() as home:
        os.environ["HOME"] = home
        claude = Path(home) / ".claude"
        claude.mkdir()
        (claude / "engram.yaml").write_text("backend: claude\n")
        os.environ["ENGRAM_BIN"] = str(claude)
        os.environ["ENGRAM_CONFIG"] = str(claude / "engram.yaml")
        logs = claude / "elsewhere" / "observe"
        os.environ["ENGRAM_LOG_DIR"] = str(logs.parent)
        atlas = load_atlas(claude)
        for test in (test_the_numbers, test_rotation_window_and_corruption,
                     test_the_degrade_paths, test_the_answer_is_content_free, test_the_cache,
                     test_the_log_dir):
            for name in ("recall.jsonl", "recall.jsonl.1"):
                (logs / name).unlink(missing_ok=True)
            test(claude, atlas, logs)
    test_the_page_is_wired()

    if FAILURES:
        print("FAIL test_atlas_recall_health")
        for text in FAILURES:
            print("  -", text)
        return 1
    print("PASS test_atlas_recall_health")
    return 0


if __name__ == "__main__":
    sys.exit(main())
