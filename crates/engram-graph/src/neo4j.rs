//! The Cypher-over-HTTP transport, and a READ-ONLY reader built on it for the old
//! Neo4j native graph, kept for one job: copying a store into the SQLite graph
//! (`engram-graph-to-sqlite`). Delete the reader once every install has been
//! migrated; the transport ([`CypherHttp`]) is shared with the Graphiti add-on.

use std::time::Duration;

use engram_tenant::GraphScope;
use reqwest::Client;
use serde::Deserialize;

use crate::GraphError;
use crate::sqlite::{ImportFact, ImportMemory, ImportTriple};

/// How long to wait for a TCP connection when the caller set a request deadline.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// One HTTP transaction endpoint of a Neo4j server, with basic-auth credentials.
///
/// It sends one Cypher statement per request and returns the rows of its result
/// set. It knows nothing about any graph schema, so every consumer (the SQLite
/// exporter, the Graphiti reads) shares one wire format and one error mapping.
/// There is deliberately no `Debug` impl: the password must not reach a log.
#[derive(Clone)]
pub struct CypherHttp {
    endpoint: String,
    user: String,
    password: String,
    client: Client,
}

impl CypherHttp {
    /// `endpoint` is the full transaction URL (`.../db/<name>/tx/commit`).
    ///
    /// With `timeout: None` no deadline applies at all (a long export is allowed
    /// to take as long as it takes). With `Some(t)` every request, including the
    /// body read, is cut off after `t`, and connecting is cut off after 3 s.
    pub fn new(
        endpoint: String,
        user: String,
        password: String,
        timeout: Option<Duration>,
    ) -> Result<Self, GraphError> {
        let client = match timeout {
            None => Client::new(),
            Some(timeout) => Client::builder()
                .timeout(timeout)
                .connect_timeout(CONNECT_TIMEOUT.min(timeout))
                .build()?,
        };
        Ok(Self {
            endpoint,
            user,
            password,
            client,
        })
    }

    /// Build from the resolved config credentials: an explicit `http_url` wins,
    /// otherwise the endpoint is derived from the (loopback) Bolt URI.
    pub fn from_credentials(
        creds: &engram_config::GraphCredentials,
        timeout: Option<Duration>,
    ) -> Result<Self, GraphError> {
        let endpoint = resolve_endpoint(&creds.uri, &creds.database, creds.http_url.as_deref())?;
        Self::new(
            endpoint,
            creds.user.clone(),
            creds.password.expose().to_string(),
            timeout,
        )
    }

    /// Run one statement and return the rows of its result set.
    ///
    /// A Neo4j `errors` payload is a [`GraphError::Database`]; a transport failure,
    /// a non-2xx status or an undecodable body is a [`GraphError::Request`].
    pub async fn rows(
        &self,
        statement: &str,
        parameters: serde_json::Value,
    ) -> Result<Vec<Vec<serde_json::Value>>, GraphError> {
        let mut sets = self.transaction(&[(statement, parameters)]).await?;
        Ok(sets.pop().unwrap_or_default())
    }

    /// Run several statements in ONE request, which the transaction endpoint
    /// executes as one transaction: either every statement commits or none does
    /// (Neo4j rolls the whole request back on the first error). Returns the rows of
    /// each statement, in order.
    pub async fn transaction(
        &self,
        statements: &[(&str, serde_json::Value)],
    ) -> Result<Vec<Vec<Vec<serde_json::Value>>>, GraphError> {
        let body: Vec<serde_json::Value> = statements
            .iter()
            .map(|(statement, parameters)| {
                serde_json::json!({"statement": statement, "parameters": parameters})
            })
            .collect();
        let response = self
            .client
            .post(&self.endpoint)
            .basic_auth(&self.user, Some(&self.password))
            .json(&serde_json::json!({ "statements": body }))
            .send()
            .await?
            .error_for_status()?
            .json::<Response>()
            .await?;
        if let Some(error) = response.errors.first() {
            return Err(GraphError::Database(error.message.clone()));
        }
        Ok(response
            .results
            .into_iter()
            .map(|set| set.data.into_iter().map(|data| data.row).collect())
            .collect())
    }
}

#[derive(Clone)]
pub struct Neo4jReader {
    cypher: CypherHttp,
}

#[derive(Deserialize)]
struct Response {
    results: Vec<ResultSet>,
    errors: Vec<NeoError>,
}
#[derive(Deserialize)]
struct ResultSet {
    data: Vec<Row>,
}
#[derive(Deserialize)]
struct Row {
    row: Vec<serde_json::Value>,
}
#[derive(Deserialize)]
struct NeoError {
    message: String,
}

// ---------------------------------------------------------------------------
// Export to the SQLite backend (read-only). Only what recall can reach: facts and
// triples are read THROUGH their memory, so the orphans that retirement left behind
// (nodes whose HAS_FACT / HAS_TRIPLE edge was deleted) are not carried over.
// ---------------------------------------------------------------------------

const EXPORT_NATIVE_MEMORIES: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug}) \
RETURN m.file, m.name, m.description, m.body, m.source_mtime, m.sha, \
       m.embedding_space, m.native_triple_version ORDER BY m.file";

const EXPORT_NATIVE_FACTS: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug})-[:HAS_FACT]->(f:EngramFact) \
RETURN m.file, f.text, f.legacy_name, f.subject, f.object, f.embedding, \
       CASE WHEN f.valid_until IS NULL THEN null ELSE f.valid_until.epochSeconds END \
ORDER BY m.file, f.text SKIP $skip LIMIT $limit";

const EXPORT_NATIVE_TRIPLES: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug})-[:HAS_TRIPLE]->(t:EngramTriple) \
RETURN m.file, t.key, t.subject, t.relation, t.object, t.confidence, t.temporal, t.status, \
       CASE WHEN t.valid_until IS NULL THEN null ELSE t.valid_until.epochSeconds END \
ORDER BY m.file, t.key";

const COUNT_NATIVE_FACTS: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug})-[:HAS_FACT]->(f:EngramFact) \
RETURN count(f), count(f.embedding)";

impl Neo4jReader {
    /// Build a reader, optionally with an explicit HTTP(S) transaction endpoint.
    ///
    /// Required for a non-loopback Neo4j: basic-auth credentials must not cross a
    /// network in plaintext, and the derived endpoint is always `http://`.
    pub fn with_endpoint(
        uri: &str,
        database: &str,
        user: impl Into<String>,
        password: impl Into<String>,
        http_url: Option<&str>,
    ) -> Result<Self, GraphError> {
        let endpoint = resolve_endpoint(uri, database, http_url)?;
        Ok(Self {
            cypher: CypherHttp::new(endpoint, user.into(), password.into(), None)?,
        })
    }

    /// Build from the resolved config credentials.
    pub fn from_credentials(creds: &engram_config::GraphCredentials) -> Result<Self, GraphError> {
        Ok(Self {
            cypher: CypherHttp::from_credentials(creds, None)?,
        })
    }

    /// Every memory of the scope, as the SQLite importer wants it.
    pub async fn export_native_memories(
        &self,
        scope: &GraphScope,
    ) -> Result<Vec<ImportMemory>, GraphError> {
        let rows = self
            .cypher
            .rows(
                EXPORT_NATIVE_MEMORIES,
                serde_json::json!({"slug": scope.slug(), "tenant": scope.tenant()}),
            )
            .await?;
        let text = |row: &[serde_json::Value], at: usize| {
            row.get(at)
                .and_then(|value| value.as_str())
                .map(str::to_string)
        };
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                Some(ImportMemory {
                    file: text(&row, 0)?,
                    name: text(&row, 1),
                    description: text(&row, 2),
                    body: text(&row, 3),
                    source_mtime: row.get(4).and_then(|value| value.as_i64()),
                    sha: text(&row, 5),
                    embedding_space: text(&row, 6),
                    triple_version: row.get(7).and_then(|value| value.as_i64()),
                })
            })
            .collect())
    }

    /// One page of the scope's facts (embeddings are large: ask in pages).
    pub async fn export_native_facts(
        &self,
        scope: &GraphScope,
        skip: usize,
        limit: usize,
    ) -> Result<Vec<ImportFact>, GraphError> {
        let rows = self
            .cypher
            .rows(
                EXPORT_NATIVE_FACTS,
                serde_json::json!({"slug": scope.slug(), "tenant": scope.tenant(),
                    "skip": skip, "limit": limit}),
            )
            .await?;
        let text = |row: &[serde_json::Value], at: usize| {
            row.get(at)
                .and_then(|value| value.as_str())
                .map(str::to_string)
        };
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                Some(ImportFact {
                    memory_file: text(&row, 0)?,
                    text: text(&row, 1)?,
                    legacy_name: text(&row, 2),
                    subject: text(&row, 3),
                    object: text(&row, 4),
                    embedding: row.get(5).and_then(|value| value.as_array()).map(|values| {
                        values
                            .iter()
                            .map(|value| value.as_f64().unwrap_or_default() as f32)
                            .collect()
                    }),
                    valid_until: row.get(6).and_then(|value| value.as_i64()),
                })
            })
            .collect())
    }

    pub async fn export_native_triples(
        &self,
        scope: &GraphScope,
    ) -> Result<Vec<ImportTriple>, GraphError> {
        let rows = self
            .cypher
            .rows(
                EXPORT_NATIVE_TRIPLES,
                serde_json::json!({"slug": scope.slug(), "tenant": scope.tenant()}),
            )
            .await?;
        let text = |row: &[serde_json::Value], at: usize| {
            row.get(at)
                .and_then(|value| value.as_str())
                .map(str::to_string)
        };
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                Some(ImportTriple {
                    memory_file: text(&row, 0)?,
                    key: text(&row, 1)?,
                    subject: text(&row, 2)?,
                    relation: text(&row, 3)?,
                    object: text(&row, 4)?,
                    confidence: row
                        .get(5)
                        .and_then(|value| value.as_f64())
                        .unwrap_or_default(),
                    temporal: text(&row, 6).unwrap_or_default(),
                    status: text(&row, 7).unwrap_or_else(|| "active".into()),
                    valid_until: row.get(8).and_then(|value| value.as_i64()),
                })
            })
            .collect())
    }

    /// `(facts, facts with an embedding)` reachable from the scope's memories.
    pub async fn count_native_facts(&self, scope: &GraphScope) -> Result<(i64, i64), GraphError> {
        let rows = self
            .cypher
            .rows(
                COUNT_NATIVE_FACTS,
                serde_json::json!({"slug": scope.slug(), "tenant": scope.tenant()}),
            )
            .await?;
        let row = rows.into_iter().next().unwrap_or_default();
        let at = |index: usize| row.get(index).and_then(|value| value.as_i64()).unwrap_or(0);
        Ok((at(0), at(1)))
    }
}

/// An explicit endpoint wins; otherwise derive it from the loopback Bolt URI.
fn resolve_endpoint(
    uri: &str,
    database: &str,
    http_url: Option<&str>,
) -> Result<String, GraphError> {
    match http_url.map(str::trim).filter(|url| !url.is_empty()) {
        Some(url) => explicit_endpoint(url, database),
        None => http_endpoint(uri, database),
    }
}

pub fn http_endpoint(uri: &str, database: &str) -> Result<String, GraphError> {
    let trimmed = uri.trim();
    let authority = trimmed
        .split("://")
        .nth(1)
        .ok_or_else(|| GraphError::Uri("expected bolt://host:port".into()))?;
    let host = authority
        .split('/')
        .next()
        .unwrap_or_default()
        .split(':')
        .next()
        .unwrap_or_default();
    if !matches!(host, "127.0.0.1" | "localhost" | "::1") {
        return Err(GraphError::Uri(format!(
            "remote Neo4j ({host}) requires an explicit HTTPS endpoint — set graph.neo4j_http_url"
        )));
    }
    Ok(format!("http://{host}:7474/db/{database}/tx/commit"))
}

/// Validate an operator-supplied transaction endpoint.
///
/// Plain `http` is allowed for any host: this deployment reaches a remote Neo4j
/// over the tailnet (WireGuard-encrypted at the wire), where plaintext HTTP
/// carries no credential exposure. An operator putting Neo4j on a network they
/// do not trust should set an `https://` endpoint instead.
pub fn explicit_endpoint(url: &str, database: &str) -> Result<String, GraphError> {
    let trimmed = url.trim().trim_end_matches('/');
    let (scheme, _) = trimmed
        .split_once("://")
        .ok_or_else(|| GraphError::Uri("neo4j_http_url must be an absolute HTTP(S) URL".into()))?;
    match scheme {
        "https" | "http" => {}
        other => return Err(GraphError::Uri(format!("unsupported scheme {other}"))),
    }
    // Accept either a bare base URL or a full transaction endpoint.
    if trimmed.contains("/tx/commit") {
        return Ok(trimmed.to_string());
    }
    Ok(format!("{trimmed}/db/{database}/tx/commit"))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    use axum::{Json, Router};
    use engram_tenant::GraphScope;

    use super::{CypherHttp, Neo4jReader, explicit_endpoint, http_endpoint};
    use crate::GraphError;

    /// What a fake endpoint saw: the `Authorization` header and the JSON body.
    type Seen = Arc<Mutex<Vec<(Option<String>, serde_json::Value)>>>;

    /// A fake Neo4j transaction endpoint on `127.0.0.1:0` answering every request
    /// with `reply` (after `delay`). Returns its `/db/neo4j/tx/commit` URL and the
    /// requests it recorded. Never touches a real database.
    async fn fake_endpoint(
        status: StatusCode,
        reply: serde_json::Value,
        delay: Duration,
    ) -> (String, Seen) {
        #[derive(Clone)]
        struct Fake {
            seen: Seen,
            status: StatusCode,
            reply: serde_json::Value,
            delay: Duration,
        }
        async fn handle(
            State(fake): State<Fake>,
            headers: HeaderMap,
            Json(body): Json<serde_json::Value>,
        ) -> (StatusCode, Json<serde_json::Value>) {
            let auth = headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            fake.seen.lock().unwrap().push((auth, body));
            tokio::time::sleep(fake.delay).await;
            (fake.status, Json(fake.reply))
        }
        let seen: Seen = Arc::default();
        let app = Router::new()
            .route("/db/neo4j/tx/commit", post(handle))
            .with_state(Fake {
                seen: seen.clone(),
                status,
                reply,
                delay,
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/db/neo4j/tx/commit",
            listener.local_addr().unwrap()
        );
        tokio::spawn(async move { axum::serve(listener, app).await });
        (url, seen)
    }

    fn rows_reply(rows: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"results": [{"columns": [], "data": rows}], "errors": []})
    }

    fn cypher(url: &str, timeout: Option<Duration>) -> CypherHttp {
        CypherHttp::new(url.into(), "user".into(), "pass".into(), timeout).unwrap()
    }

    #[tokio::test]
    async fn the_transport_sends_basic_auth_and_one_statement() {
        let reply = rows_reply(serde_json::json!([
            {"row": ["a", 1], "meta": []},
            {"row": ["b", 2], "meta": []}
        ]));
        let (url, seen) = fake_endpoint(StatusCode::OK, reply, Duration::ZERO).await;
        let rows = cypher(&url, None)
            .rows("RETURN $x", serde_json::json!({"x": 7}))
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![
                vec![serde_json::json!("a"), serde_json::json!(1)],
                vec![serde_json::json!("b"), serde_json::json!(2)],
            ]
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "one request per call");
        // base64("user:pass")
        assert_eq!(seen[0].0.as_deref(), Some("Basic dXNlcjpwYXNz"));
        let statements = seen[0].1["statements"].as_array().unwrap();
        assert_eq!(statements.len(), 1, "one statement per request");
        assert_eq!(statements[0]["statement"], "RETURN $x");
        assert_eq!(statements[0]["parameters"], serde_json::json!({"x": 7}));
    }

    #[tokio::test]
    async fn a_neo4j_error_payload_is_a_database_error() {
        let reply = serde_json::json!({
            "results": [],
            "errors": [{"code": "Neo.ClientError.Statement.SyntaxError", "message": "bad cypher"}]
        });
        let (url, _) = fake_endpoint(StatusCode::OK, reply, Duration::ZERO).await;
        let error = cypher(&url, None)
            .rows("NOPE", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(
            matches!(&error, GraphError::Database(message) if message == "bad cypher"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_non_success_status_is_a_request_error() {
        let (url, _) = fake_endpoint(
            StatusCode::UNAUTHORIZED,
            serde_json::json!({}),
            Duration::ZERO,
        )
        .await;
        let error = cypher(&url, None)
            .rows("RETURN 1", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(matches!(error, GraphError::Request(_)), "{error}");
    }

    #[tokio::test]
    async fn a_stalled_endpoint_hits_the_deadline() {
        let (url, _) = fake_endpoint(
            StatusCode::OK,
            rows_reply(serde_json::json!([])),
            Duration::from_secs(30),
        )
        .await;
        let started = Instant::now();
        let error = cypher(&url, Some(Duration::from_millis(250)))
            .rows("RETURN 1", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(
            matches!(&error, GraphError::Request(inner) if inner.is_timeout()),
            "{error}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the deadline, not the endpoint, ended the call"
        );
    }

    /// The reader keeps its old behaviour on the shared transport: no deadline
    /// (a slow endpoint is waited for) and the same row mapping.
    #[tokio::test]
    async fn the_reader_rides_the_shared_transport_without_a_deadline() {
        let reply = rows_reply(serde_json::json!([{"row": [3, 2], "meta": []}]));
        let (url, seen) = fake_endpoint(StatusCode::OK, reply, Duration::from_millis(400)).await;
        let reader = Neo4jReader::with_endpoint(
            "bolt://127.0.0.1:7687",
            "neo4j",
            "user",
            "pass",
            Some(&url),
        )
        .unwrap();
        let scope = GraphScope::unchecked("t", "-tmp-x");
        assert_eq!(reader.count_native_facts(&scope).await.unwrap(), (3, 2));
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].0.as_deref(), Some("Basic dXNlcjpwYXNz"));
        let statement = &seen[0].1["statements"][0];
        assert!(
            statement["statement"]
                .as_str()
                .unwrap()
                .contains("EngramFact")
        );
        assert_eq!(statement["parameters"]["slug"], "-tmp-x");
    }

    #[tokio::test]
    async fn the_reader_maps_memory_rows() {
        let reply = rows_reply(serde_json::json!([
            {"row": ["a.md", "A", "d", "body", 5, "sha", "space", 2], "meta": []},
            {"row": [null, "dropped: no file"], "meta": []}
        ]));
        let (url, _) = fake_endpoint(StatusCode::OK, reply, Duration::ZERO).await;
        let reader =
            Neo4jReader::with_endpoint("bolt://127.0.0.1:7687", "neo4j", "u", "p", Some(&url))
                .unwrap();
        let scope = GraphScope::unchecked("t", "-tmp-x");
        let memories = reader.export_native_memories(&scope).await.unwrap();
        assert_eq!(memories.len(), 1);
        assert_eq!(memories[0].file, "a.md");
        assert_eq!(memories[0].source_mtime, Some(5));
        assert_eq!(memories[0].triple_version, Some(2));
    }

    #[test]
    fn credentials_resolve_an_endpoint_the_same_way_for_both_users() {
        use engram_config::{GraphCredentials, Secret};
        let mut creds = GraphCredentials {
            uri: "bolt://127.0.0.1:7687".into(),
            database: "neo4j".into(),
            user: "neo4j".into(),
            password: Secret::new("pw"),
            http_url: None,
        };
        assert!(CypherHttp::from_credentials(&creds, None).is_ok());
        assert!(CypherHttp::from_credentials(&creds, Some(Duration::from_secs(1))).is_ok());
        creds.uri = "bolt://10.0.0.9:7687".into();
        let error = CypherHttp::from_credentials(&creds, None)
            .err()
            .expect("a remote URI needs an explicit endpoint");
        assert!(
            error.to_string().contains("graph.neo4j_http_url"),
            "{error}"
        );
        creds.http_url = Some("http://10.0.0.9:7474".into());
        assert!(CypherHttp::from_credentials(&creds, None).is_ok());
    }

    #[test]
    fn loopback_only_without_an_explicit_endpoint() {
        assert_eq!(
            http_endpoint("bolt://127.0.0.1:7687", "neo4j").unwrap(),
            "http://127.0.0.1:7474/db/neo4j/tx/commit"
        );
        let error = http_endpoint("bolt://10.0.0.9:7687", "neo4j").unwrap_err();
        assert!(
            error.to_string().contains("graph.neo4j_http_url"),
            "the error must name the setting that fixes it: {error}"
        );
    }

    /// The remote path the old error message promised but never implemented.
    #[test]
    fn an_explicit_endpoint_enables_remote_neo4j() {
        assert_eq!(
            explicit_endpoint("https://neo.example:7473", "memories").unwrap(),
            "https://neo.example:7473/db/memories/tx/commit"
        );
        // a full endpoint is passed through
        assert_eq!(
            explicit_endpoint("https://neo.example:7473/db/x/tx/commit", "ignored").unwrap(),
            "https://neo.example:7473/db/x/tx/commit"
        );
        // http is allowed: the remote endpoint we actually deploy lives on the
        // tailnet, which is encrypted at the wire (see fn docs).
        assert!(explicit_endpoint("http://127.0.0.1:7474", "neo4j").is_ok());
        assert_eq!(
            explicit_endpoint("http://100.64.0.4:7474", "neo4j").unwrap(),
            "http://100.64.0.4:7474/db/neo4j/tx/commit"
        );
        assert!(explicit_endpoint("neo.example", "neo4j").is_err());
    }
}
