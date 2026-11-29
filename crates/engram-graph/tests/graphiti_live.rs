//! Live tests of the Graphiti read side ([`GraphitiGraph`]) against a REAL, throwaway
//! Neo4j. OPT-IN: every live test is `#[ignore]` and, even when run with `--ignored`,
//! returns early unless `ENGRAM_TEST_NEO4J_HTTP` names a test Neo4j.
//!
//! There is no default endpoint, and never a fallback to the loopback ports
//! (7474 HTTP, 7687 Bolt) a deployed engram's own Neo4j publishes: those are refused
//! outright, as is a database that already holds a node (for the seeding test). The
//! Python twin is `tests/test_graphiti_live.py`; the CI job that runs both is
//! `.github/workflows/graphiti-live.yml`.
//!
//! Environment:
//!
//! * `ENGRAM_TEST_NEO4J_HTTP`      `http://host:17474` (the opt-in)
//! * `ENGRAM_TEST_NEO4J_PASSWORD`  required once opted in
//! * `ENGRAM_TEST_NEO4J_USER`      default `neo4j`
//! * `ENGRAM_TEST_NEO4J_BOLT`      optional here (required by the Python twin); checked
//!   against the same refusal when present
//! * `ENGRAM_TEST_SEED_FILE`       the JSON `tests/test_graphiti_live.py` writes when it
//!   keeps its graph; `live_reads_what_the_python_writer_wrote` reads it
//!
//! Run: `cargo test -p engram-graph --features graphiti --test graphiti_live -- --ignored`
//! (the two live tests need different database states, so CI runs them one at a time).
#![cfg(feature = "graphiti")]

use std::net::{IpAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::time::Duration;

use engram_graph::graphiti::GraphitiGraph;
use engram_graph::neo4j::CypherHttp;
use engram_graph::{GraphRead, GraphStats, WriterStatus};
use engram_tenant::GraphScope;
use serde_json::{Value, json};

/// Ports a deployed engram's own Neo4j publishes; refused on any loopback address.
const REFUSED_LOOPBACK_PORTS: [u16; 2] = [7474, 7687];

const ENV_HTTP: &str = "ENGRAM_TEST_NEO4J_HTTP";
const ENV_BOLT: &str = "ENGRAM_TEST_NEO4J_BOLT";
const ENV_USER: &str = "ENGRAM_TEST_NEO4J_USER";
const ENV_PASSWORD: &str = "ENGRAM_TEST_NEO4J_PASSWORD";
const ENV_SEED_FILE: &str = "ENGRAM_TEST_SEED_FILE";

/// The test Neo4j an opted-in run may use.
struct Live {
    endpoint: String,
    user: String,
    password: String,
}

impl Live {
    fn cypher(&self) -> CypherHttp {
        CypherHttp::new(
            self.endpoint.clone(),
            self.user.clone(),
            self.password.clone(),
            Some(Duration::from_secs(30)),
        )
        .expect("a Cypher transport")
    }

    fn graph(&self, state_dir: PathBuf) -> GraphitiGraph {
        GraphitiGraph::with_transport(self.cypher(), state_dir)
    }
}

/// `(host, port)` of an absolute URL, with `default_port` when it names none.
fn host_port(url: &str, default_port: u16) -> Result<(String, u16), String> {
    let (_, rest) = url
        .trim()
        .split_once("://")
        .ok_or_else(|| format!("{url:?} is not an absolute URL (scheme://host:port)"))?;
    let authority = rest.split('/').next().unwrap_or_default();
    let authority = authority.rsplit('@').next().unwrap_or_default();
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let (host, tail) = inner
            .split_once(']')
            .ok_or_else(|| format!("{url:?} has an unterminated IPv6 literal"))?;
        (host, tail.strip_prefix(':'))
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    if host.is_empty() {
        return Err(format!("{url:?} has no host"));
    }
    let port = match port {
        Some(port) => port
            .parse()
            .map_err(|_| format!("{url:?} has an invalid port"))?,
        None => default_port,
    };
    Ok((host.to_string(), port))
}

/// Whether `host` is, or resolves to, a loopback or unspecified address. A name that
/// does not resolve cannot be the live Neo4j (nothing would answer), so it is not.
fn is_loopback_host(host: &str) -> bool {
    let host = host.trim().trim_matches(['[', ']']).to_ascii_lowercase();
    if matches!(
        host.as_str(),
        "localhost" | "localhost.localdomain" | "ip6-localhost" | "ip6-loopback"
    ) {
        return true;
    }
    if let Ok(address) = host.parse::<IpAddr>() {
        return address.is_loopback() || address.is_unspecified();
    }
    (host.as_str(), 0)
        .to_socket_addrs()
        .map(|mut addresses| addresses.any(|address| address.ip().is_loopback()))
        .unwrap_or(false)
}

/// Refuse a URL on the loopback ports of a deployed engram's Neo4j.
fn refuse_live_neo4j(url: &str, default_port: u16) -> Result<(), String> {
    let (host, port) = host_port(url, default_port)?;
    if REFUSED_LOOPBACK_PORTS.contains(&port) && is_loopback_host(&host) {
        return Err(format!(
            "refusing {url}: loopback port {port} is where a deployed engram's own Neo4j \
             listens; point the live tests at a throwaway test Neo4j on other ports"
        ));
    }
    Ok(())
}

/// The test Neo4j this run may use: `Ok(None)` when it did not opt in, `Err` when it
/// opted in unsafely or incompletely.
fn live_from(get: impl Fn(&str) -> Option<String>) -> Result<Option<Live>, String> {
    let Some(http) = get(ENV_HTTP)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    let password = get(ENV_PASSWORD).unwrap_or_default();
    if password.is_empty() {
        return Err(format!(
            "{ENV_HTTP} is set but {ENV_PASSWORD} is not: an opted-in live run needs both"
        ));
    }
    host_port(&http, 80)?;
    refuse_live_neo4j(&http, 80)?;
    if let Some(bolt) = get(ENV_BOLT).filter(|value| !value.trim().is_empty()) {
        refuse_live_neo4j(&bolt, 7687)?;
    }
    let base = http.trim_end_matches('/');
    Ok(Some(Live {
        endpoint: if base.contains("/tx/commit") {
            base.to_string()
        } else {
            format!("{base}/db/neo4j/tx/commit")
        },
        user: get(ENV_USER)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "neo4j".to_string()),
        password,
    }))
}

/// The environment's test Neo4j, or `None` (the live test then skips). An unsafe
/// opt-in is a failure, never a skip.
fn live() -> Option<Live> {
    match live_from(|name| std::env::var(name).ok()) {
        Ok(live) => live,
        Err(message) => panic!("{message}"),
    }
}

fn skip(test: &str) {
    eprintln!("skip: {ENV_HTTP} is not set; {test} needs a throwaway test Neo4j");
}

// ---- the guards themselves (always run) ----

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let pairs: Vec<(String, String)> = pairs
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    move |name| {
        pairs
            .iter()
            .find(|(candidate, _)| candidate == name)
            .map(|(_, value)| value.clone())
    }
}

#[test]
fn an_unset_opt_in_is_no_live_run() {
    assert!(live_from(env_of(&[])).unwrap().is_none());
    assert!(live_from(env_of(&[(ENV_HTTP, "  ")])).unwrap().is_none());
    // Credentials alone are not an opt-in.
    assert!(
        live_from(env_of(&[(ENV_PASSWORD, "x"), (ENV_BOLT, "bolt://h:1")]))
            .unwrap()
            .is_none()
    );
}

#[test]
fn an_opted_in_run_needs_the_password() {
    let error = live_from(env_of(&[(ENV_HTTP, "http://neo4j.test:17474")]))
        .err()
        .expect("refused");
    assert!(error.contains(ENV_PASSWORD), "{error}");
}

#[test]
fn the_default_neo4j_ports_are_refused_on_loopback() {
    for url in [
        "http://127.0.0.1:7474",
        "http://localhost:7474",
        "http://LOCALHOST:7474/",
        "http://[::1]:7474",
        "http://127.0.0.2:7474",
        "http://0.0.0.0:7474",
        "http://user:pw@127.0.0.1:7474/db/neo4j/tx/commit",
        "bolt://127.0.0.1:7687",
        "bolt://localhost:7687",
        "bolt://127.0.0.1",
    ] {
        let http = live_from(env_of(&[(ENV_HTTP, url), (ENV_PASSWORD, "x")]));
        let bolt = live_from(env_of(&[
            (ENV_HTTP, "http://neo4j.test:17474"),
            (ENV_PASSWORD, "x"),
            (ENV_BOLT, url),
        ]));
        let refused = |result: Result<Option<Live>, String>| {
            result.err().is_some_and(|error| error.contains("refusing"))
        };
        if url.starts_with("http") {
            assert!(refused(http), "{url} must be refused as the HTTP endpoint");
        } else {
            assert!(refused(bolt), "{url} must be refused as the Bolt URI");
        }
    }
}

#[test]
fn a_test_neo4j_on_other_ports_is_accepted() {
    for (http, bolt) in [
        ("http://127.0.0.1:17474", "bolt://127.0.0.1:17687"),
        ("http://localhost:17474/", "bolt://localhost:17687"),
        // A non-loopback address is a remote test Neo4j, whatever its port.
        ("http://10.1.2.3:7474", "bolt://10.1.2.3:7687"),
    ] {
        let live = live_from(env_of(&[
            (ENV_HTTP, http),
            (ENV_BOLT, bolt),
            (ENV_PASSWORD, "x"),
        ]))
        .unwrap()
        .expect("opted in");
        assert!(
            live.endpoint.ends_with("/db/neo4j/tx/commit"),
            "{}",
            live.endpoint
        );
        assert_eq!(live.user, "neo4j");
    }
    let explicit = live_from(env_of(&[
        (ENV_HTTP, "http://neo4j.test:17474/db/neo4j/tx/commit"),
        (ENV_PASSWORD, "x"),
        (ENV_USER, "tester"),
    ]))
    .unwrap()
    .unwrap();
    assert_eq!(
        explicit.endpoint,
        "http://neo4j.test:17474/db/neo4j/tx/commit"
    );
    assert_eq!(explicit.user, "tester");
}

// ---- live: a hand-seeded graph ----

const GROUP_A: &str = "rustlive-a";
const GROUP_B: &str = "rustlive-b";

async fn run(cypher: &CypherHttp, statement: &str, parameters: Value) -> Vec<Vec<Value>> {
    cypher
        .rows(statement, parameters)
        .await
        .unwrap_or_else(|error| panic!("{statement}: {error}"))
}

async fn node_count(cypher: &CypherHttp) -> i64 {
    run(cypher, "MATCH (n) RETURN count(n)", json!({}))
        .await
        .first()
        .and_then(|row| row.first())
        .and_then(Value::as_i64)
        .expect("a count")
}

async fn entity(cypher: &CypherHttp, group: &str, uuid: &str, name: &str) {
    run(
        cypher,
        "CREATE (:Entity {uuid: $uuid, name: $name, group_id: $g})",
        json!({"uuid": uuid, "name": name, "g": group}),
    )
    .await;
}

async fn episode(cypher: &CypherHttp, group: &str, uuid: &str) {
    run(
        cypher,
        "CREATE (:Episodic {uuid: $uuid, name: $uuid, group_id: $g})",
        json!({"uuid": uuid, "g": group}),
    )
    .await;
}

/// One `RELATES_TO` edge. `invalid_at` / `expired_at` are `null` for a live fact (a
/// null property is simply not set).
#[allow(clippy::too_many_arguments)]
async fn edge(
    cypher: &CypherHttp,
    group: &str,
    uuid: &str,
    from: &str,
    to: &str,
    name: &str,
    fact: &str,
    invalid_at: Option<&str>,
    expired_at: Option<&str>,
) {
    run(
        cypher,
        "MATCH (a:Entity {uuid: $from}), (b:Entity {uuid: $to}) \
         CREATE (a)-[:RELATES_TO {uuid: $uuid, name: $name, fact: $fact, group_id: $g, \
                                  invalid_at: $invalid, expired_at: $expired}]->(b)",
        json!({
            "from": from, "to": to, "uuid": uuid, "name": name, "fact": fact, "g": group,
            "invalid": invalid_at, "expired": expired_at,
        }),
    )
    .await;
}

async fn seed(cypher: &CypherHttp) {
    // Tenant A. The first node's name is mixed case: matching is case-insensitive.
    entity(cypher, GROUP_A, "a1", "Alpha-Service").await;
    entity(cypher, GROUP_A, "a2", "beta-host").await;
    entity(cypher, GROUP_A, "a3", "gamma-db").await;
    entity(cypher, GROUP_A, "a4", "shared-name").await;
    entity(cypher, GROUP_A, "a5", "old-host").await;
    // Tenant B holds an entity with the same name as A's first.
    entity(cypher, GROUP_B, "b1", "alpha-service").await;
    entity(cypher, GROUP_B, "b2", "omega-host").await;
    episode(cypher, GROUP_A, "ep-a1").await;
    episode(cypher, GROUP_A, "ep-a2").await;
    episode(cypher, GROUP_B, "ep-b1").await;

    let none = (None, None);
    edge(
        cypher,
        GROUP_A,
        "r1",
        "a1",
        "a2",
        "RUNS_ON",
        "alpha-service runs on beta-host",
        none.0,
        none.1,
    )
    .await;
    edge(
        cypher,
        GROUP_A,
        "r2",
        "a2",
        "a3",
        "HOSTS",
        "beta-host hosts gamma-db",
        none.0,
        none.1,
    )
    .await;
    edge(
        cypher,
        GROUP_A,
        "r3",
        "a1",
        "a4",
        "TALKS_TO",
        "alpha-service talks to shared-name",
        none.0,
        none.1,
    )
    .await;
    // Superseded: never a fact.
    edge(
        cypher,
        GROUP_A,
        "r4",
        "a1",
        "a5",
        "RAN_ON",
        "alpha-service ran on old-host",
        Some("2026-01-01T00:00:00Z"),
        None,
    )
    .await;
    edge(
        cypher,
        GROUP_A,
        "r5",
        "a3",
        "a2",
        "STALE",
        "gamma-db is stale",
        None,
        Some("2026-01-01T00:00:00Z"),
    )
    .await;
    // An edge stamped with tenant A whose far endpoint belongs to tenant B.
    edge(
        cypher,
        GROUP_A,
        "r6",
        "a1",
        "b1",
        "LEAK",
        "alpha-service leaks into tenant b",
        none.0,
        none.1,
    )
    .await;
    edge(
        cypher,
        GROUP_B,
        "r7",
        "b1",
        "b2",
        "LIVES_IN",
        "alpha-service lives in omega-host",
        none.0,
        none.1,
    )
    .await;
}

fn tokens(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

fn sorted(mut values: Vec<String>) -> Vec<String> {
    values.sort();
    values
}

async fn hand_seeded_checks(graph: GraphitiGraph) {
    let scope_a = GraphScope::unchecked(GROUP_A, "-live-a");
    let scope_b = GraphScope::unchecked(GROUP_B, "-live-b");

    // Facts: group-scoped, case-insensitive on the name, live edges only, both ends
    // and the edge in the tenant.
    let facts = graph
        .facts_for_tokens(&scope_a, &tokens(&["alpha-service"]), 10)
        .await
        .unwrap();
    assert_eq!(
        sorted(facts),
        vec![
            "alpha-service runs on beta-host".to_string(),
            "alpha-service talks to shared-name".to_string(),
        ],
        "r4 is invalid, r6 reaches into tenant B"
    );
    let facts = graph
        .facts_for_tokens(&scope_a, &tokens(&["BETA-HOST"]), 10)
        .await
        .unwrap();
    assert_eq!(
        sorted(facts),
        vec![
            "alpha-service runs on beta-host".to_string(),
            "beta-host hosts gamma-db".to_string(),
        ],
        "r5 is expired"
    );
    let facts = graph
        .facts_for_tokens(&scope_b, &tokens(&["alpha-service"]), 10)
        .await
        .unwrap();
    assert_eq!(
        facts,
        vec!["alpha-service lives in omega-host".to_string()],
        "the same entity name in another tenant never mixes"
    );
    assert_eq!(
        graph
            .facts_for_tokens(&scope_a, &tokens(&["alpha-service"]), 1)
            .await
            .unwrap()
            .len(),
        1,
        "the limit is applied"
    );
    assert!(
        graph
            .facts_for_tokens(&scope_a, &tokens(&["no-such-entity"]), 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        graph
            .facts_for_tokens(
                &GraphScope::unchecked("canonical", "-live-a"),
                &tokens(&["alpha-service"]),
                10
            )
            .await
            .unwrap()
            .is_empty(),
        "the legacy group holds nothing"
    );

    // Stats: episodes and entities of the group; facts are the group's live edges
    // (the count is by the edge's own group, as the MCP tool's is).
    assert_eq!(
        graph.stats(&scope_a).await.unwrap(),
        GraphStats::new(2, 5, 4)
    );
    assert_eq!(
        graph.stats(&scope_b).await.unwrap(),
        GraphStats::new(1, 2, 1)
    );
    assert_eq!(
        graph
            .stats(&GraphScope::unchecked("rustlive-none", "-live-a"))
            .await
            .unwrap(),
        GraphStats::new(0, 0, 0),
        "an empty group answers zeros, not an error"
    );

    // Neighbours: both directions, the other end's name, stable order, no superseded
    // edge, case-insensitive.
    let neighbors = graph.neighbors(&scope_a, "BETA-host", 10).await.unwrap();
    let rows: Vec<(&str, &str, &str)> = neighbors
        .iter()
        .map(|n| (n.relation.as_str(), n.other.as_str(), n.fact.as_str()))
        .collect();
    assert_eq!(
        rows,
        vec![
            (
                "RUNS_ON",
                "Alpha-Service",
                "alpha-service runs on beta-host"
            ),
            ("HOSTS", "gamma-db", "beta-host hosts gamma-db"),
        ],
        "ordered by edge uuid; r5 is expired"
    );
    assert_eq!(
        graph
            .neighbors(&scope_a, "beta-host", 1)
            .await
            .unwrap()
            .len(),
        1
    );
    let neighbors = graph
        .neighbors(&scope_b, "alpha-service", 10)
        .await
        .unwrap();
    assert_eq!(neighbors.len(), 1);
    assert_eq!(neighbors[0].other, "omega-host");
}

/// Seeds a graph by hand into an EMPTY test database, runs every read, and removes
/// its own groups afterwards.
#[tokio::test]
#[ignore = "needs a throwaway Neo4j: set ENGRAM_TEST_NEO4J_HTTP (see this file's docs)"]
async fn live_reads_over_a_hand_seeded_graph() {
    let Some(live) = live() else {
        return skip("live_reads_over_a_hand_seeded_graph");
    };
    let cypher = live.cypher();
    let existing = node_count(&cypher).await;
    assert_eq!(
        existing, 0,
        "refusing to run: the test Neo4j already holds {existing} node(s); the live tests only \
         run against an empty throwaway database"
    );

    seed(&cypher).await;
    let graph = live.graph(PathBuf::from("/nonexistent/state"));
    let outcome = tokio::spawn(hand_seeded_checks(graph.clone())).await;
    // Clean up before reporting, so a failed assertion still leaves the database empty.
    run(
        &cypher,
        "MATCH (n) WHERE n.group_id IN $groups DETACH DELETE n",
        json!({"groups": [GROUP_A, GROUP_B]}),
    )
    .await;
    assert_eq!(node_count(&cypher).await, 0, "cleanup left nodes behind");
    if let Err(error) = outcome {
        std::panic::resume_unwind(error.into_panic());
    }

    // A wrong password is a request error, never an empty result.
    let wrong = GraphitiGraph::with_transport(
        CypherHttp::new(
            live.endpoint.clone(),
            live.user.clone(),
            "not-the-password".into(),
            Some(Duration::from_secs(30)),
        )
        .unwrap(),
        PathBuf::from("/nonexistent/state"),
    );
    assert!(
        wrong
            .facts_for_tokens(
                &GraphScope::unchecked(GROUP_A, "-live-a"),
                &tokens(&["x"]),
                1
            )
            .await
            .is_err()
    );
}

// ---- live: what the Python writer wrote ----

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("an array")
        .iter()
        .map(|item| item.as_str().expect("a string").to_string())
        .collect()
}

/// Reads the graph and state `tests/test_graphiti_live.py` left behind (it keeps them
/// when `ENGRAM_TEST_SEED_FILE` is set) through the Rust side, and compares them with
/// what that script measured with its own Cypher and its own hashing: this is the
/// schema-parity check between the Python writer and the Rust reader.
#[tokio::test]
#[ignore = "needs the graph tests/test_graphiti_live.py keeps: set ENGRAM_TEST_NEO4J_HTTP and ENGRAM_TEST_SEED_FILE"]
async fn live_reads_what_the_python_writer_wrote() {
    let Some(live) = live() else {
        return skip("live_reads_what_the_python_writer_wrote");
    };
    let Some(seed_path) = std::env::var(ENV_SEED_FILE)
        .ok()
        .filter(|path| !path.trim().is_empty())
    else {
        return eprintln!(
            "skip: {ENV_SEED_FILE} is not set; run tests/test_graphiti_live.py first"
        );
    };
    let seed: Value =
        serde_json::from_str(&std::fs::read_to_string(&seed_path).expect("the seed file"))
            .expect("the seed file is JSON");
    assert_eq!(seed["version"], 1);
    let graph = live.graph(PathBuf::from(
        seed["state_dir"].as_str().expect("state_dir"),
    ));

    for (tenant, entry) in seed["tenants"].as_object().expect("tenants") {
        let slug = entry["slug"].as_str().expect("slug");
        let scope = GraphScope::unchecked(tenant.as_str(), slug);

        let stats = &entry["stats"];
        let want = GraphStats::new(
            stats["episodes"].as_i64().unwrap(),
            stats["entities"].as_i64().unwrap(),
            stats["facts"].as_i64().unwrap(),
        );
        assert_eq!(
            graph.stats(&scope).await.unwrap(),
            want,
            "stats of {tenant}"
        );
        assert!(
            want.episodes > 0 && want.entities > 0 && want.facts > 0,
            "{tenant} is not empty"
        );

        // The files the Python writer committed, with the hashes it stamped.
        let synced = graph.synced_files(&scope).await.unwrap();
        let want_synced = entry["synced"].as_object().expect("synced");
        assert_eq!(
            synced
                .iter()
                .map(|file| file.file.as_str())
                .collect::<Vec<_>>(),
            want_synced.keys().map(String::as_str).collect::<Vec<_>>(),
            "synced files of {tenant}"
        );
        for file in &synced {
            assert_eq!(
                file.content_sha256.as_deref(),
                want_synced[&file.file].as_str(),
                "{tenant}/{}",
                file.file
            );
        }
    }

    for (tenant, by_token) in seed["facts"].as_object().expect("facts") {
        let slug = seed["tenants"][tenant]["slug"].as_str().expect("slug");
        let scope = GraphScope::unchecked(tenant.as_str(), slug);
        for (token, facts) in by_token.as_object().unwrap() {
            let got = graph
                .facts_for_tokens(&scope, &tokens(&[token.as_str()]), 50)
                .await
                .unwrap();
            assert_eq!(
                sorted(got),
                sorted(strings(facts)),
                "facts of {token} in {tenant}"
            );
        }
    }

    for (tenant, entry) in seed["neighbors"].as_object().expect("neighbors") {
        let slug = seed["tenants"][tenant]["slug"].as_str().expect("slug");
        let scope = GraphScope::unchecked(tenant.as_str(), slug);
        let got = graph
            .neighbors(&scope, entry["entity"].as_str().unwrap(), 50)
            .await
            .unwrap();
        let mut got: Vec<Vec<String>> = got
            .into_iter()
            .map(|n| vec![n.relation, n.other, n.fact])
            .collect();
        got.sort();
        let mut want: Vec<Vec<String>> = entry["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(strings)
            .collect();
        want.sort();
        assert_eq!(got, want, "neighbors in {tenant}");
    }

    // Nothing was written to the legacy group, so it reads as empty.
    let legacy = GraphScope::unchecked("canonical", "-live-a");
    assert_eq!(
        graph.stats(&legacy).await.unwrap(),
        GraphStats::new(0, 0, 0)
    );
}
