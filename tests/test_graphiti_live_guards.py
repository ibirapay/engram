#!/usr/bin/env python3
"""The guards of the live Graphiti tests (tests/graphiti_live_env.py), run always.

The live tests (tests/test_graphiti_live.py and the Rust `#[ignore]` tests in
crates/engram-graph/tests/graphiti_live.rs) write to a Neo4j. This pins, with no
Neo4j and no graphiti (a fake HTTP endpoint on an ephemeral port stands in), that they
can only ever be pointed at a throwaway one:

  * unset opt-in = no run, and it is a skip, not a pass or a failure;
  * an opted-in run must be fully specified (HTTP, Bolt, password) or it fails;
  * 7474/7687 on any spelling of loopback are refused, for HTTP and for Bolt, while
    other loopback ports and non-loopback hosts are accepted;
  * a database that already holds a node is refused before anything is written;
  * cleanup deletes only the test's own groups, and only by group_id;
  * the live test script itself obeys all of the above when run (it never reaches
    the import of graphiti, so it needs no add-on venv here);
  * nothing in the live files falls back to the loopback default ports.
"""
import base64
import http.server
import json
import os
import re
import socket
import subprocess
import sys
import threading
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(Path(__file__).resolve().parent))
import graphiti_live_env as live  # noqa: E402

FAILURES = []


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


def refused(callable_, *args):
    try:
        callable_(*args)
    except live.LiveGuardError as error:
        return str(error)
    return None


class FakeNeo4j:
    """An HTTP transaction endpoint on 127.0.0.1:0 that records every request and
    answers each statement from `answer(statement, parameters)`."""

    def __init__(self, answer):
        self.requests = []
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                statement = body["statements"][0]
                outer.requests.append({"auth": self.headers.get("Authorization"),
                                       "statement": statement["statement"],
                                       "parameters": statement["parameters"],
                                       "path": self.path})
                reply = outer.answer(statement["statement"], statement["parameters"])
                payload = json.dumps(reply).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, *args):
                pass

        self.answer = answer
        self.server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def cfg(self):
        return live.live_config({
            live.ENV_HTTP: f"http://127.0.0.1:{self.port}",
            live.ENV_BOLT: f"bolt://127.0.0.1:{self.port + 1}",
            live.ENV_PASSWORD: "secret", live.ENV_USER: "tester"})

    def close(self):
        self.server.shutdown()
        self.server.server_close()


def rows(*values):
    return {"results": [{"columns": ["c"], "data": [{"row": list(v), "meta": []} for v in values]}],
            "errors": []}


def test_opt_in():
    check("unset is no run", live.live_config({}), None)
    check("blank is no run", live.live_config({live.ENV_HTTP: "   "}), None)
    check("credentials alone are no opt-in",
          live.live_config({live.ENV_PASSWORD: "x", live.ENV_BOLT: "bolt://h:1"}), None)
    base = {live.ENV_HTTP: "http://neo4j.test:17474"}
    check_msg = refused(live.live_config, base)
    check("an opted-in run without bolt and password fails, naming both",
          bool(check_msg) and live.ENV_BOLT in check_msg and live.ENV_PASSWORD in check_msg, True)
    msg = refused(live.live_config, {**base, live.ENV_BOLT: "bolt://neo4j.test:17687"})
    check("without a password it fails", bool(msg) and live.ENV_PASSWORD in msg, True)
    msg = refused(live.live_config, {**base, live.ENV_PASSWORD: "x"})
    check("without a Bolt URI it fails", bool(msg) and live.ENV_BOLT in msg, True)
    msg = refused(live.live_config, {live.ENV_HTTP: "not a url", live.ENV_BOLT: "bolt://h:1",
                                     live.ENV_PASSWORD: "x"})
    check("a non-URL fails", bool(msg), True)


def test_ports():
    env = {live.ENV_PASSWORD: "x"}
    for url in ("http://127.0.0.1:7474", "http://localhost:7474", "http://LOCALHOST:7474/",
                "http://[::1]:7474", "http://127.0.0.2:7474", "http://0.0.0.0:7474",
                "http://user:pw@127.0.0.1:7474/db/neo4j/tx/commit"):
        msg = refused(live.live_config, {**env, live.ENV_HTTP: url, live.ENV_BOLT: "bolt://h:17687"})
        check(f"HTTP {url} is refused", bool(msg) and "refusing" in msg, True)
    for url in ("bolt://127.0.0.1:7687", "bolt://localhost:7687", "bolt://[::1]:7687", "bolt://127.0.0.1"):
        msg = refused(live.live_config, {**env, live.ENV_HTTP: "http://h.test:17474", live.ENV_BOLT: url})
        check(f"Bolt {url} is refused", bool(msg) and "refusing" in msg, True)
    # Mixed: one good endpoint does not rescue the other.
    msg = refused(live.live_config, {**env, live.ENV_HTTP: "http://127.0.0.1:17474",
                                     live.ENV_BOLT: "bolt://127.0.0.1:7687"})
    check("a good HTTP endpoint does not excuse the live Bolt port", bool(msg), True)

    for http_url, bolt_url in (("http://127.0.0.1:17474", "bolt://127.0.0.1:17687"),
                               ("http://localhost:17474/", "bolt://localhost:17687"),
                               # A remote test Neo4j on the standard ports is not THE live one.
                               ("http://10.1.2.3:7474", "bolt://10.1.2.3:7687")):
        cfg = live.live_config({**env, live.ENV_HTTP: http_url, live.ENV_BOLT: bolt_url})
        check(f"{http_url} is accepted", bool(cfg), True)
    cfg = live.live_config({**env, live.ENV_HTTP: "http://h.test:17474/", live.ENV_BOLT: "bolt://h.test:17687"})
    check("the endpoint is derived", cfg["endpoint"], "http://h.test:17474/db/neo4j/tx/commit")
    check("the user defaults to neo4j", cfg["user"], "neo4j")
    check("the database is always neo4j", cfg["database"], "neo4j")
    cfg = live.live_config({**env, live.ENV_HTTP: "http://h.test:17474/db/neo4j/tx/commit",
                            live.ENV_BOLT: "bolt://h.test:17687"})
    check("an explicit endpoint is kept", cfg["endpoint"], "http://h.test:17474/db/neo4j/tx/commit")


def test_empty_database_and_cleanup():
    fake = FakeNeo4j(lambda statement, parameters: rows([0]))
    try:
        cfg = fake.cfg()
        check("an empty database passes", refused(live.require_empty_database, cfg), None)
        sent = fake.requests[0]
        token = base64.b64encode(b"tester:secret").decode()
        check("basic auth is sent", sent["auth"], f"Basic {token}")
        check("the guard counts nodes", sent["statement"], "MATCH (n) RETURN count(n) AS nodes")
        check("the transaction endpoint is used", sent["path"], "/db/neo4j/tx/commit")

        live.delete_groups(cfg, ["livea", "liveb"])
        sent = fake.requests[-1]
        check("cleanup is limited to the test's own groups, by group_id",
              (sent["statement"], sent["parameters"]),
              ("MATCH (n) WHERE n.group_id IN $groups DETACH DELETE n",
               {"groups": ["livea", "liveb"]}))
    finally:
        fake.close()

    fake = FakeNeo4j(lambda statement, parameters: rows([3]))
    try:
        msg = refused(live.require_empty_database, fake.cfg())
        check("a populated database is refused, with the count",
              bool(msg) and "already holds 3 node(s)" in msg, True)
        check("the refusal wrote nothing", [r["statement"] for r in fake.requests],
              ["MATCH (n) RETURN count(n) AS nodes"])
    finally:
        fake.close()

    errors = {"results": [], "errors": [{"code": "Neo.ClientError.Security.Unauthorized", "message": "bad auth"}]}
    fake = FakeNeo4j(lambda statement, parameters: errors)
    try:
        msg = refused(live.require_empty_database, fake.cfg())
        check("a database error is a failure, not an empty database", bool(msg) and "bad auth" in msg, True)
    finally:
        fake.close()

    # Nothing listening: also a failure, never "empty".
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    cfg = live.live_config({live.ENV_HTTP: f"http://127.0.0.1:{port}", live.ENV_BOLT: "bolt://127.0.0.1:1",
                            live.ENV_PASSWORD: "x"})
    msg = refused(live.require_empty_database, cfg)
    check("an unreachable database is a failure", bool(msg) and "did not answer" in msg, True)


def run_live_test(env_extra):
    env = {key: value for key, value in os.environ.items()
           if not key.startswith(("ENGRAM_TEST_", "NEO4J_"))}
    env.update(env_extra)
    done = subprocess.run([sys.executable, str(ROOT / "tests" / "test_graphiti_live.py")],
                          env=env, capture_output=True, text=True, timeout=120)
    return done.returncode, done.stdout


def test_the_live_script():
    rc, out = run_live_test({})
    check("unset: exit 0", rc, 0)
    check("unset: the output is a skip line (tests/run_all.sh counts it as a skip)",
          out.lower().startswith("skip"), True)

    rc, out = run_live_test({live.ENV_HTTP: "http://127.0.0.1:7474", live.ENV_BOLT: "bolt://127.0.0.1:17687",
                             live.ENV_PASSWORD: "x"})
    check("the live HTTP port: exit 1", rc, 1)
    check("the live HTTP port: refused", "refusing" in out, True)

    rc, out = run_live_test({live.ENV_HTTP: "http://127.0.0.1:17474", live.ENV_BOLT: "bolt://127.0.0.1:7687",
                             live.ENV_PASSWORD: "x"})
    check("the live Bolt port: exit 1", rc, 1)
    check("the live Bolt port: refused", "refusing" in out, True)

    rc, out = run_live_test({live.ENV_HTTP: "http://neo4j.test:17474"})
    check("half-configured: exit 1, not a skip", (rc, out.lower().startswith("skip")), (1, False))


def test_no_default_endpoint_in_the_live_files():
    """No live file may carry the loopback default ports as an endpoint to fall back to.
    (The Rust file spells them in its own refusal tests, so it is checked for a defaulted
    environment read instead.)"""
    pattern = re.compile(r"(127\.0\.0\.1|localhost|\[::1\]):(7474|7687)\b")
    for relative in ("tests/graphiti_live_env.py", "tests/test_graphiti_live.py",
                     ".github/workflows/graphiti-live.yml"):
        text = (ROOT / relative).read_text()
        check(f"{relative} names no loopback default endpoint", pattern.findall(text), [])
    rust = (ROOT / "crates/engram-graph/tests/graphiti_live.rs").read_text()
    non_test = rust.split("// ---- the guards themselves (always run) ----")[0]
    check("the Rust live file names no loopback default endpoint", pattern.findall(non_test), [])
    for needle in ("unwrap_or(\"http", "unwrap_or_else(|_| \"http", ".or(Some(\"http"):
        check(f"the Rust live file never defaults the endpoint ({needle})", needle in rust, False)
    py = (ROOT / "tests/graphiti_live_env.py").read_text() + (ROOT / "tests/test_graphiti_live.py").read_text()
    check("the Python live files never default ENGRAM_TEST_NEO4J_HTTP",
          bool(re.search(r"get\((live\.)?ENV_HTTP\s*,", py)), False)


def main():
    for test in (test_opt_in, test_ports, test_empty_database_and_cleanup,
                 test_the_live_script, test_no_default_endpoint_in_the_live_files):
        test()
    if FAILURES:
        print("FAIL")
        for failure in FAILURES:
            print(" -", failure)
        return 1
    print("ok — the live Graphiti tests can only run against an opted-in, empty, throwaway Neo4j")
    return 0


if __name__ == "__main__":
    sys.exit(main())
