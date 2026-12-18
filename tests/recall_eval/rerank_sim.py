#!/usr/bin/env python3
"""Offline simulation of the recall reranker (`addons.rerank`), with no live service.

A derivative of the 2.0 recall eval harness (keyword leg of the real `engram-recall`
binary over a COPY of a store, scored by hit@4 / MRR@4 / how many memories a prompt
injects), with the vector leg replaced by this module's own fake rerank server: a
loopback HTTP server that speaks the `POST /v1/rerank` shape the real servers speak
(request and reply in crates/engram-models/src/rerank.rs). The binary under test is the
real one, so the whole path is exercised: the candidate window, the document text it
sends, the reorder, the `rerank.min_score` drop and the fallback.

The scorer is the simulation's stand-in for a cross-encoder. It is deliberately simple
and lexical (the share of the prompt's content words a document contains), so the
numbers show how the PIPELINE behaves, not how good bge-reranker-v2-m3 is. To replay
scores recorded from a real reranker, pass `--scores FILE`: a JSON object
`{prompt: {memory name: score}}`; a candidate it does not list scores -100.

    python3 tests/recall_eval/rerank_sim.py target/debug
    python3 tests/recall_eval/rerank_sim.py target/debug --store ~/.claude/projects/-root/memory \\
        --cases my_cases.json --scores recorded.json --thresholds 0 2 4

BIN_DIR holds `engram-recall`. `--store` (default: the bundled corpus) is COPIED to a
temp dir; nothing is written to it or to any install, and the only network is loopback.
`--cases` has the shape of tests/recall_eval/cases.json (slug, positive, negative).
"""
import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

HERE = Path(__file__).resolve().parent
K_INJECT = 4

STOP = set("""a an and are as at be by can do does for from get got has have how i if in is it its
me my of on or so that the then there this to was we what when where which who why will with you
your should would could into about after before each every""".split())


def words(text):
    """Content words, crudely stemmed (a trailing plural s) so 'embeddings' meets 'embedding'."""
    out = set()
    for token in re.findall(r"[a-z0-9][a-z0-9.\-]*", text.lower()):
        token = token.strip(".-")
        if len(token) > 2 and token not in STOP:
            out.add(token[:-1] if token.endswith("s") and len(token) > 3 else token)
    return out


def overlap_score(query, document):
    """The share of the prompt's content words the document contains, 0..1."""
    want = words(query)
    return len(want & words(document)) / len(want) if want else 0.0


class QuietServer(ThreadingHTTPServer):
    daemon_threads = True

    def handle_error(self, request, client_address):
        """A client that gave up (the timeout case) is not worth a traceback."""


class Reranker:
    """The fake server. `names` maps a memory name to nothing; it is only used to find the
    name a document starts with when replaying recorded scores."""

    def __init__(self, names, recorded=None, delay=0.0):
        self.names, self.recorded, self.delay = sorted(names, key=len, reverse=True), recorded, delay
        self.calls = 0
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                outer.calls += 1
                if outer.delay:
                    time.sleep(outer.delay)
                results = [{"index": i, "relevance_score": outer.score(body["query"], doc)}
                           for i, doc in enumerate(body["documents"])]
                payload = json.dumps({"results": results}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

        self.httpd = QuietServer(("127.0.0.1", 0), Handler)
        self.url = "http://127.0.0.1:%d" % self.httpd.server_address[1]
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()

    def score(self, query, document):
        if self.recorded is None:
            return overlap_score(query, document)
        name = next((n for n in self.names if document.startswith(n + " ")), None)
        return self.recorded.get(query, {}).get(name, -100.0)

    def close(self):
        self.httpd.shutdown()


def parse_name(path):
    for line in path.read_text(errors="replace").splitlines()[:8]:
        if line.startswith("name:"):
            return line[5:].strip().strip('"')
    return path.stem


def recall(bin_dir, config, home, slug, query, k):
    env = {"HOME": str(home), "PATH": "/usr/bin:/bin", "ENGRAM_BIN": str(home)}
    out = subprocess.run([str(Path(bin_dir) / "engram-recall"), "--config", str(config), "--slug", slug,
                          "--fast", "--k", str(k), query], capture_output=True, text=True, env=env, timeout=60)
    if out.returncode:
        raise SystemExit("engram-recall failed: " + out.stderr)
    return json.loads(out.stdout)


def metrics(rows, cases):
    hit = mrr = pos_n = neg_n = 0
    for kind, want, files in rows:
        if kind == "pos":
            pos_n += len(files)
            rank = next((i + 1 for i, f in enumerate(files) if f in want), None)
            hit += rank is not None
            mrr += 1 / rank if rank else 0
        else:
            neg_n += len(files)
    npos, nneg = len(cases["positive"]), len(cases["negative"])
    return {"hit": hit / npos, "mrr": mrr / npos, "pos_injected": pos_n / npos,
            "neg_injected": neg_n / nneg if nneg else 0.0}


def run(bin_dir, store=None, cases=None, recorded=None, candidates=12, thresholds=(0.2, 0.3, 0.4, 0.5),
        delay=0.0, timeout_ms=800):
    """Evaluate baseline, rerank, rerank + each min_score, and (when `delay` is set) a
    reranker slower than its timeout. Returns {variant: metrics + `legs`}."""
    store = Path(store or HERE / "corpus")
    cases = json.loads(Path(cases or HERE / "cases.json").read_text()) if not isinstance(cases, dict) else cases
    slug = cases["slug"]
    tmp = Path(tempfile.mkdtemp(prefix="rerank-sim-"))
    try:
        target = tmp / "projects" / slug / "memory"
        shutil.copytree(store, target, ignore=shutil.ignore_patterns(".*", "*.lock"))
        names = [parse_name(f) for f in target.glob("*.md")]
        server = Reranker(names, recorded, delay)
        variants = [("baseline (fused order)", None)]
        base = f"addons: {{rerank: llama_cpp}}\nrerank: {{url: '{server.url}', candidates: {candidates}, timeout_ms: {timeout_ms}"
        variants.append(("rerank", base + "}"))
        for t in thresholds:
            variants.append((f"rerank + min_score {t}", base + f", min_score: {t}}}"))
        queries = [("pos", q, want) for q, want in cases["positive"]] + [("neg", q, []) for q in cases["negative"]]
        result = {}
        for label, extra in variants:
            config = tmp / "engram.yaml"
            config.write_text("backend: claude\nvector_store:\n  enabled: false\naddons: {graph: sqlite}\n"
                              if extra is None else
                              "backend: claude\nvector_store:\n  enabled: false\ngraph: {backend: sqlite}\n" + extra + "\n")
            rows, legs = [], set()
            for kind, query, want in queries:
                reply = recall(bin_dir, config, tmp, slug, query, K_INJECT)
                rows.append((kind, want, [r["file"] for r in reply["results"]]))
                legs.add(reply["legs"].get("rerank", "-"))
            result[label] = dict(metrics(rows, cases), legs=sorted(legs), rows=rows)
        server.close()
        return result
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("bin_dir")
    ap.add_argument("--store")
    ap.add_argument("--cases")
    ap.add_argument("--scores", help="recorded scores: {prompt: {memory name: score}}")
    ap.add_argument("--candidates", type=int, default=12)
    ap.add_argument("--thresholds", type=float, nargs="*", default=[0.2, 0.3, 0.4, 0.5])
    args = ap.parse_args()
    recorded = json.loads(Path(args.scores).read_text()) if args.scores else None
    result = run(args.bin_dir, args.store, args.cases, recorded, args.candidates, args.thresholds)
    print(f"{'variant':<28} hit@{K_INJECT}  MRR@{K_INJECT}  pos_injected  neg_injected(avg)  legs.rerank")
    for label, m in result.items():
        print(f"  {label:<26} {m['hit']:5.2f}  {m['mrr']:5.2f}  {m['pos_injected']:12.2f}  "
              f"{m['neg_injected']:17.2f}  {'; '.join(m['legs'])}")


if __name__ == "__main__":
    sys.exit(main())
