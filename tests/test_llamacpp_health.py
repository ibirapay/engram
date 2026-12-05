#!/usr/bin/env python3
"""engram_llm.health() for the llama_cpp backend must be a model *listing*, never a generation
(a single-session llama-server replaces its cached conversation with whatever it last served, so a
generate probe every health tick cost every idle chat a full prompt re-read).

Covered, against a local http.server:
  * generate=True from GET /v1/models only, with the bearer token; nothing POSTed;
  * the result reports `model` (not `tier`, which is ollama-only);
  * a configured name the server does not list (llama-server reports the gguf path as the id unless
    started with --alias, and ignores the request's `model`) is NOT fatal: generate stays True and
    the detail names the model;
  * an auth failure on /models makes generate False.
"""
import importlib.util
import json
import os
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "bin"))


def _load():
    spec = importlib.util.spec_from_file_location("engram_llm_health_test", ROOT / "bin" / "engram_llm.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class _Server:
    def __init__(self, ids, token="sekrit"):
        seen, outer = [], self
        self.seen, self.ids, self.token = seen, ids, token

        class H(BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def do_GET(self):
                seen.append(("GET", self.path, self.headers.get("Authorization")))
                if self.headers.get("Authorization") != f"Bearer {outer.token}":
                    self.send_response(401); self.end_headers(); return
                body = json.dumps({"data": [{"id": i} for i in outer.ids]}).encode()
                self.send_response(200); self.send_header("Content-Type", "application/json")
                self.end_headers(); self.wfile.write(body)

            def do_POST(self):
                seen.append(("POST", self.path, self.headers.get("Authorization")))
                self.send_response(500); self.end_headers()
        self.httpd = HTTPServer(("127.0.0.1", 0), H)
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()

    @property
    def url(self):
        return f"http://127.0.0.1:{self.httpd.server_address[1]}/v1"

    def close(self):
        self.httpd.shutdown(); self.httpd.server_close()


def _cfg(url, model, key="sekrit"):
    return {"backend": "llama_cpp", "llama_cpp": {"url": url, "model": model, "api_key": key},
            "embed": {"provider": "none"}}


def main():
    os.environ["ENGRAM_LOG_DIR"] = tempfile.mkdtemp()
    llm = _load()

    # default model name "local", server reports a gguf path: healthy, GET only
    srv = _Server(["/models/qwen.gguf"])
    try:
        h = llm.health(_cfg(srv.url, "local"), force=True)
        assert h["generate"] is True, h
        assert h.get("model") == "local" and "tier" not in h, h
        assert "local" in h["detail"], h          # mismatch noted, not fatal
        assert srv.seen[0] == ("GET", "/v1/models", "Bearer sekrit"), srv.seen
        assert all(m == "GET" for m, _, _ in srv.seen), srv.seen
        print("ok — llama_cpp health: GET /models only, bearer sent, model reported, name mismatch non-fatal")

        # exact match: no note about the model
        srv.ids = ["swift"]
        h = llm.health(_cfg(srv.url, "swift"), force=True)
        assert h["generate"] is True and "swift" not in h["detail"].replace("embed", ""), h
        print("ok — llama_cpp health: listed model is clean")

        # wrong token: /models 401 -> not healthy
        h = llm.health(_cfg(srv.url, "swift", key="wrong"), force=True)
        assert h["generate"] is False and "401" in h["detail"], h
        print("ok — llama_cpp health: auth failure on /models is fatal")
        assert not [s for s in srv.seen if s[0] == "POST"], srv.seen
    finally:
        srv.close()


if __name__ == "__main__":
    main()
