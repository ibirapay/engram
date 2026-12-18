"""Opt-in plumbing for the live Graphiti tests (not itself a test).

`tests/test_graphiti_live.py` drives the real Python writer against a real Neo4j.
That must never be the operator's own Neo4j, so this module is the only way those
tests learn where a database is, and it is deliberately strict:

  * There is NO default. The tests run only when ENGRAM_TEST_NEO4J_HTTP is set; with
    it unset they skip. Nothing here ever falls back to the loopback ports
    7474/7687, which the live Neo4j publishes on a deployed box.
  * An opted-in run is fully specified: the HTTP endpoint, the Bolt URI and the
    password must all be given, or it is refused as a misconfiguration (a skip would
    hide a CI job that silently tests nothing).
  * Loopback 7474/7687 is refused outright, for both endpoints, whichever spelling
    (127.0.0.1, localhost, ::1, 0.0.0.0, a name that resolves to loopback).
  * The database must be EMPTY before anything is written. A test that wrote into a
    populated graph could not tell its own nodes from real memories, and its cleanup
    would be a delete against someone's data.

Stdlib only: the guards must work (and be tested) without graphiti installed.
"""
import base64
import ipaddress
import json
import socket
import urllib.parse
import urllib.request

# The ports a deployed engram's own Neo4j publishes. Refused on any loopback address.
REFUSED_LOOPBACK_PORTS = (7474, 7687)

ENV_HTTP = "ENGRAM_TEST_NEO4J_HTTP"
ENV_BOLT = "ENGRAM_TEST_NEO4J_BOLT"
ENV_USER = "ENGRAM_TEST_NEO4J_USER"
ENV_PASSWORD = "ENGRAM_TEST_NEO4J_PASSWORD"
# Keep the seeded graph (and the writer's state dir) after the run, and write a
# description of it to this file, so the Rust live test can read what the real
# writer produced.
ENV_SEED_FILE = "ENGRAM_TEST_SEED_FILE"


class LiveGuardError(Exception):
    """The opt-in is set but unsafe or incomplete: fail, never skip."""


def _host_port(url, default_port):
    parsed = urllib.parse.urlsplit(url.strip())
    if not parsed.scheme or not parsed.hostname:
        raise LiveGuardError(f"{url!r} is not an absolute URL (scheme://host:port)")
    try:
        port = parsed.port
    except ValueError as error:
        raise LiveGuardError(f"{url!r} has an invalid port: {error}")
    return parsed.hostname, port if port is not None else default_port


def is_loopback_host(host):
    """True when `host` is, or resolves to, a loopback/unspecified address.

    A literal is judged as written. A name is resolved best-effort: a name that does
    not resolve cannot be the live Neo4j (nothing would answer), so it is not
    loopback and the connection simply fails later."""
    host = host.strip().strip("[]").lower()
    if host in ("localhost", "localhost.localdomain", "ip6-localhost", "ip6-loopback"):
        return True
    try:
        address = ipaddress.ip_address(host)
    except ValueError:
        try:
            infos = socket.getaddrinfo(host, None)
        except OSError:
            return False
        return any(ipaddress.ip_address(info[4][0].split("%")[0]).is_loopback for info in infos)
    return address.is_loopback or address.is_unspecified


def refuse_live_neo4j(url, default_port=80):
    """Raise LiveGuardError when `url` points at the loopback ports of a deployed
    engram's Neo4j (7474 HTTP, 7687 Bolt)."""
    host, port = _host_port(url, default_port)
    if port in REFUSED_LOOPBACK_PORTS and is_loopback_host(host):
        raise LiveGuardError(
            f"refusing {url}: loopback port {port} is where a deployed engram's own "
            f"Neo4j listens. Point the live tests at a throwaway test Neo4j on other "
            f"ports (CI uses 17474/17687).")


def live_config(env):
    """The test Neo4j this run may use, or None when the run did not opt in.

    `env` is a mapping (os.environ). Opt-in is exactly: ENGRAM_TEST_NEO4J_HTTP is set
    and non-blank. Everything else is then required, and the endpoints are checked."""
    http = (env.get(ENV_HTTP) or "").strip()
    if not http:
        return None
    bolt = (env.get(ENV_BOLT) or "").strip()
    password = env.get(ENV_PASSWORD) or ""
    missing = [name for name, value in ((ENV_BOLT, bolt), (ENV_PASSWORD, password)) if not value]
    if missing:
        raise LiveGuardError(
            f"{ENV_HTTP} is set but {', '.join(missing)} {'is' if len(missing) == 1 else 'are'} not: "
            "an opted-in live run needs the HTTP endpoint, the Bolt URI and the password")
    _host_port(bolt, 7687)            # shape check first: a clear error beats a refusal
    refuse_live_neo4j(http, 80)
    refuse_live_neo4j(bolt, 7687)
    base = http.rstrip("/")
    # The database is always `neo4j`: the Python writer (graphiti-core's Neo4jDriver)
    # is not told another name, so a different one here would test two databases.
    database = "neo4j"
    return {
        "http": base,
        "bolt": bolt,
        "user": (env.get(ENV_USER) or "neo4j").strip() or "neo4j",
        "password": password,
        "database": database,
        "endpoint": base if "/tx/commit" in base else f"{base}/db/{database}/tx/commit",
    }


def cypher(cfg, statement, **parameters):
    """Run one statement over the HTTP transaction endpoint; the rows of its result.

    The same wire format the Rust `CypherHttp` speaks, so a seeded or counted value
    here is the value the Rust reads see."""
    body = json.dumps({"statements": [{"statement": statement, "parameters": parameters}]}).encode()
    token = base64.b64encode(f"{cfg['user']}:{cfg['password']}".encode()).decode()
    request = urllib.request.Request(
        cfg["endpoint"], data=body, method="POST",
        headers={"Content-Type": "application/json", "Accept": "application/json",
                 "Authorization": f"Basic {token}"})
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            reply = json.loads(response.read().decode())
    except OSError as error:
        raise LiveGuardError(f"the test Neo4j at {cfg['endpoint']} did not answer: {error}")
    if reply.get("errors"):
        raise LiveGuardError(f"the test Neo4j refused a statement: {reply['errors'][0]}")
    return [data["row"] for result in reply.get("results", []) for data in result.get("data", [])]


def require_empty_database(cfg):
    """Raise LiveGuardError unless the database holds no node at all."""
    rows = cypher(cfg, "MATCH (n) RETURN count(n) AS nodes")
    count = rows[0][0] if rows else 0
    if count:
        raise LiveGuardError(
            f"refusing to run: the test Neo4j at {cfg['endpoint']} already holds {count} "
            "node(s). The live tests only run against an empty throwaway database.")


def delete_groups(cfg, groups):
    """Remove every node of the given group_ids (the test's own tenants)."""
    cypher(cfg, "MATCH (n) WHERE n.group_id IN $groups DETACH DELETE n", groups=list(groups))
