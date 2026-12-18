#!/usr/bin/env python3
"""The offline rerank simulation (tests/recall_eval/rerank_sim.py) against the real
`engram-recall` binary: the reranker reorders and filters the fused candidates, a
threshold removes off-topic injections without losing the answers, and a reranker
slower than its timeout leaves exactly the fused order.

Needs a built engram-recall (ENGRAM_RECALL_BIN_DIR, else CARGO_TARGET_DIR or ./target,
debug or release); skips, like the other binary-dependent tests, when there is none.
Loopback only: the "reranker" is a stdlib HTTP server in this process.
"""
import os
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "tests" / "recall_eval"))
import rerank_sim  # noqa: E402

FAILURES = []


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


def find_bin_dir():
    roots = [os.environ.get("ENGRAM_RECALL_BIN_DIR"), os.environ.get("CARGO_TARGET_DIR"), str(ROOT / "target")]
    for root in filter(None, roots):
        for candidate in (Path(root), Path(root) / "debug", Path(root) / "release"):
            binary = candidate / "engram-recall"
            if binary.is_file() and os.access(binary, os.X_OK):
                return candidate
    return None


def main():
    bin_dir = find_bin_dir()
    if bin_dir is None:
        print("skip — no built engram-recall (set ENGRAM_RECALL_BIN_DIR)")
        return 0
    result = rerank_sim.run(bin_dir, thresholds=(0.3, 0.4, 1.01))
    base = result["baseline (fused order)"]
    rerank = result["rerank"]
    check("baseline injects noise on off-topic prompts", base["neg_injected"] > 0.5, True)
    check("baseline finds every answer", base["hit"], 1.0)
    check("the bare reranker only reorders: same number injected",
          (rerank["pos_injected"], rerank["neg_injected"]), (base["pos_injected"], base["neg_injected"]))
    check("the reranker never loses an answer", rerank["hit"] >= base["hit"], True)
    check("the reranker ran", rerank["legs"][0], "ok")

    cut = result["rerank + min_score 0.4"]
    check("min_score keeps the answers", cut["hit"], base["hit"])
    check("min_score removes the off-topic injections", cut["neg_injected"] < base["neg_injected"], True)
    check("min_score injects fewer memories on the answered prompts", cut["pos_injected"] <= base["pos_injected"], True)
    # a threshold nothing reaches injects nothing at all
    none = result["rerank + min_score 1.01"]
    check("everything below the threshold injects nothing", (none["pos_injected"], none["neg_injected"]), (0.0, 0.0))
    check("thresholds only get stricter",
          result["rerank + min_score 0.3"]["neg_injected"] >= cut["neg_injected"] >= none["neg_injected"], True)

    # the same fused order comes back when the reranker is too slow for its timeout
    slow = rerank_sim.run(bin_dir, thresholds=(0.4,), delay=2.0, timeout_ms=150)
    slow_rows = slow["rerank + min_score 0.4"]["rows"]
    check("a timeout falls back to the fused order", slow_rows, slow["baseline (fused order)"]["rows"])
    check("the timeout is recorded", any(l.startswith("fallback: timed out after 150ms")
                                         for l in slow["rerank"]["legs"]), True)

    if FAILURES:
        print("FAIL test_recall_rerank_sim")
        for line in FAILURES:
            print("  -", line)
        return 1
    print("PASS test_recall_rerank_sim")
    return 0


if __name__ == "__main__":
    sys.exit(main())
