//! The Graphiti add-on's read side: facts, counts and neighbours read straight from
//! the Neo4j that Graphiti's Python writer fills, over the shared Cypher-over-HTTP
//! transport ([`CypherHttp`]). The writer, the recall script and the MCP tools stay
//! Python (`graph/`); nothing here writes.
//!
//! Graphiti partitions its data by `group_id`, which is the tenant
//! ([`GraphScope::tenant`]; the legacy tenant is the literal `canonical`). Its
//! `Entity` nodes carry no store slug, so no statement here takes `$slug`. Entities
//! are merged per store by the writer, not per group, so one group can hold several
//! `Entity` nodes with the same name: a name matches every one of them, and a read is
//! the union of their live edges. `stats().entities` counts nodes, so a name present
//! in two stores counts twice.
//!
//! A fact is live while neither `invalid_at` nor `expired_at` is set. The writer
//! this repository ships never sets `invalid_at`, so today every edge is live unless
//! Graphiti itself stamped `expired_at`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use engram_config::{Config, GraphCredentials};
use engram_tenant::GraphScope;

use crate::GraphError;
use crate::contract::{
    EvidenceState, FileEvidence, GraphAddon, GraphBackend, GraphRead, GraphResult, GraphStats,
    Neighbor, SyncedFile, WriterStatus,
};
use crate::neo4j::CypherHttp;

/// Never wait less than this for a graph read, whatever `recall.timeout_ms` says.
const MIN_DEADLINE_MS: u64 = 250;

/// Live facts about the entities whose names equal a token. Graphiti's own labels and
/// properties, partitioned by `$tenant` (the `group_id`) on both endpoints and the
/// edge. Equality, not substring, so filler words never hit; `invalid_at` /
/// `expired_at` drop edges Graphiti has superseded.
const GRAPHITI_FACTS_FOR_TOKENS: &str = "\
UNWIND $names AS nm \
MATCH (n:Entity)-[r:RELATES_TO]-(m:Entity) \
WHERE toLower(n.name) = toLower(nm) \
  AND n.group_id = $tenant AND m.group_id = $tenant AND r.group_id = $tenant \
  AND r.invalid_at IS NULL AND r.expired_at IS NULL \
RETURN r.fact AS fact LIMIT $lim";

/// The three counts of `mg_mcp_server.py::memory_stats`, with `facts` limited to live
/// edges. `OPTIONAL MATCH` so an empty group answers zeros instead of no row; the
/// validity filter belongs to the last `OPTIONAL MATCH` so it cannot drop that row.
const GRAPHITI_STATS: &str = "\
OPTIONAL MATCH (e:Episodic {group_id: $tenant}) WITH count(e) AS eps \
OPTIONAL MATCH (n:Entity {group_id: $tenant}) WITH eps, count(n) AS ents \
OPTIONAL MATCH ()-[r:RELATES_TO {group_id: $tenant}]->() \
  WHERE r.invalid_at IS NULL AND r.expired_at IS NULL \
RETURN eps AS episodes, ents AS entities, count(r) AS facts";

/// `mg_mcp_server.py::memory_neighbors` plus the validity filter, in a stable order.
const GRAPHITI_NEIGHBORS: &str = "\
MATCH (n:Entity)-[r:RELATES_TO]-(m:Entity) \
WHERE toLower(n.name) = toLower($entity) \
  AND n.group_id = $tenant AND m.group_id = $tenant AND r.group_id = $tenant \
  AND r.invalid_at IS NULL AND r.expired_at IS NULL \
RETURN r.name AS rel, m.name AS other, r.fact AS fact \
ORDER BY r.uuid LIMIT $limit";

/// Which of these episode uuids exist in the group. One statement per tenant, however
/// many stores it covers; the writer's `done` map says which uuid belongs to which
/// store and file, so the statement needs no `$slug`.
const GRAPHITI_EPISODES_PRESENT: &str = "\
MATCH (e:Episodic) \
WHERE e.group_id = $tenant AND e.uuid IN $uuids \
RETURN e.uuid AS uuid";

/// The live edges that cite any of these episodes, with the episodes they cite. Both
/// endpoints and the edge are checked against the group, as everywhere else here.
const GRAPHITI_EVIDENCE_EDGES: &str = "\
MATCH (a:Entity)-[r:RELATES_TO]->(b:Entity) \
WHERE r.group_id = $tenant AND a.group_id = $tenant AND b.group_id = $tenant \
  AND r.invalid_at IS NULL AND r.expired_at IS NULL \
  AND any(u IN coalesce(r.episodes, []) WHERE u IN $uuids) \
RETURN a.name AS a, b.name AS b, r.episodes AS episodes";

/// The Graphiti graph in Neo4j, read over HTTP. Cheap to clone.
#[derive(Clone)]
pub struct GraphitiGraph {
    cypher: CypherHttp,
    /// `<graph dir>/state`: the writer's per-store `insert_state.json` and
    /// `sync_state.json` live under `<state_dir>/<slug>/`.
    state_dir: PathBuf,
}

/// The request deadline for a graph read: the recall ceiling, never below 250 ms.
fn read_deadline(recall_timeout_ms: u64) -> Duration {
    Duration::from_millis(recall_timeout_ms.max(MIN_DEADLINE_MS))
}

impl GraphitiGraph {
    /// Open from the resolved config. Reads the process environment, `NEO4J_*`, and
    /// `<graph dir>/.env`, so tests use [`GraphitiGraph::from_credentials`] or
    /// [`GraphitiGraph::with_transport`] instead.
    pub fn open(config: &Config, graph_dir: &Path) -> GraphResult<Self> {
        Self::from_credentials(
            &config.graph.credentials(),
            read_deadline(config.recall.timeout_ms),
            graph_dir.join("state"),
        )
    }

    /// Open from explicit credentials: no environment, no `HOME`. An empty password
    /// is refused here, before any request, with the setting that fixes it.
    pub fn from_credentials(
        creds: &GraphCredentials,
        timeout: Duration,
        state_dir: PathBuf,
    ) -> GraphResult<Self> {
        if creds.password.is_empty() {
            return Err(GraphError::Database(
                "no Neo4j password (set NEO4J_PASSWORD or <graph dir>/.env)".into(),
            ));
        }
        Ok(Self::with_transport(
            CypherHttp::from_credentials(creds, Some(timeout))?,
            state_dir,
        ))
    }

    /// Build over an already-made transport (a fake endpoint in a test).
    pub fn with_transport(cypher: CypherHttp, state_dir: PathBuf) -> Self {
        Self { cypher, state_dir }
    }

    async fn strings(
        &self,
        statement: &str,
        parameters: serde_json::Value,
    ) -> GraphResult<Vec<String>> {
        Ok(self
            .cypher
            .rows(statement, parameters)
            .await?
            .into_iter()
            .filter_map(|row| row.into_iter().next())
            .filter_map(|value| value.as_str().map(str::to_string))
            .collect())
    }
}

impl GraphBackend for GraphitiGraph {
    fn addon(&self) -> GraphAddon {
        GraphAddon::Graphiti
    }
}

impl GraphRead for GraphitiGraph {
    /// Empty tokens are no query at all. `$slug` is never sent: see the module docs.
    async fn facts_for_tokens(
        &self,
        scope: &GraphScope,
        tokens: &[String],
        limit: usize,
    ) -> GraphResult<Vec<String>> {
        if tokens.is_empty() {
            return Ok(Vec::new());
        }
        self.strings(
            GRAPHITI_FACTS_FOR_TOKENS,
            serde_json::json!({"names": tokens, "lim": limit, "tenant": scope.tenant()}),
        )
        .await
    }

    async fn stats(&self, scope: &GraphScope) -> GraphResult<GraphStats> {
        let rows = self
            .cypher
            .rows(
                GRAPHITI_STATS,
                serde_json::json!({"tenant": scope.tenant()}),
            )
            .await?;
        let row = rows.into_iter().next().unwrap_or_default();
        let count = |at: usize| row.get(at).and_then(|value| value.as_i64()).unwrap_or(0);
        Ok(GraphStats::new(count(0), count(1), count(2)))
    }

    async fn neighbors(
        &self,
        scope: &GraphScope,
        entity: &str,
        limit: usize,
    ) -> GraphResult<Vec<Neighbor>> {
        let rows = self
            .cypher
            .rows(
                GRAPHITI_NEIGHBORS,
                serde_json::json!({"entity": entity, "limit": limit, "tenant": scope.tenant()}),
            )
            .await?;
        let text = |row: &[serde_json::Value], at: usize| {
            row.get(at)
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_string()
        };
        Ok(rows
            .into_iter()
            .map(|row| Neighbor::new(text(&row, 0), text(&row, 1), text(&row, 2)))
            .collect())
    }

    /// The batch of one: [`GraphitiGraph::evidence_for_stores`] over this store.
    async fn evidence(&self, scope: &GraphScope) -> GraphResult<Vec<FileEvidence>> {
        self.evidence_for_stores(scope.tenant(), &[scope.slug()])
            .await
            .pop()
            .unwrap_or_else(|| Ok(Vec::new()))
    }
}

impl WriterStatus for GraphitiGraph {
    /// The files the Python writer has committed for this store, from its own state
    /// files: `insert_state.json` (`done`: file to episode uuid) names them and
    /// `sync_state.json` (file to sha256) is the content each was inserted from.
    ///
    /// No store directory is `Ok(vec![])`: a store that was extracted but never
    /// inserted holds only `extractions/`. A state file that exists but cannot be
    /// parsed is an error, never "nothing synced".
    async fn synced_files(&self, scope: &GraphScope) -> GraphResult<Vec<SyncedFile>> {
        let slug = scope.slug();
        let done = self.done_map(slug)?;
        // The writer's own loader treats a missing or broken `sync_state.json` as
        // empty (it is rewritten on the next insert), so a missing sha is `None`.
        let shas = read_state(&self.state_dir.join(slug).join("sync_state.json"))
            .ok()
            .flatten()
            .unwrap_or_default();
        let mut files: Vec<SyncedFile> = done
            .keys()
            .map(|file| {
                SyncedFile::new(file.as_str(), None).with_content_sha256(
                    shas.get(file)
                        .and_then(|sha| sha.as_str())
                        .map(str::to_string),
                )
            })
            .collect();
        files.sort_by(|a, b| a.file.cmp(&b.file));
        Ok(files)
    }
}

impl GraphitiGraph {
    /// The writer's `done` map for one store: file to the episode uuid it recorded.
    /// Empty when the store has no directory, no `insert_state.json` or no `done`
    /// yet; an unreadable state file, or a `done` that is not an object, is an error,
    /// never "nothing synced".
    fn done_map(&self, slug: &str) -> GraphResult<serde_json::Map<String, serde_json::Value>> {
        if !engram_paths::is_store_component(slug) {
            return Err(GraphError::Database(format!(
                "refusing writer state for slug '{slug}': not a single path component"
            )));
        }
        let store = self.state_dir.join(slug);
        let Some(insert) = read_state(&store.join("insert_state.json"))? else {
            return Ok(Default::default());
        };
        match insert.get("done") {
            None | Some(serde_json::Value::Null) => Ok(Default::default()),
            Some(serde_json::Value::Object(done)) => Ok(done.clone()),
            Some(_) => Err(GraphError::Database(format!(
                "unreadable writer state {}: `done` is not an object",
                store.join("insert_state.json").display()
            ))),
        }
    }

    /// What the graph holds for each of these stores of one tenant, in the order
    /// given: one answer per slug.
    ///
    /// Store-scoped through the writer state and group-scoped in Cypher. Per slug the
    /// `done` map gives file to episode uuid; the union of those uuids goes to the
    /// group in two statements (the episodes that exist, and the live edges citing
    /// them), however many stores there are, and the rows are split back by uuid. A
    /// file is `Indexed` when its recorded episode exists in the group and `Partial`
    /// when the state says done but the group has no such episode. A store whose
    /// state is unreadable fails alone; a failed request fails every store of the
    /// tenant with the same message. No uuids, no query.
    pub async fn evidence_for_stores(
        &self,
        tenant: &str,
        slugs: &[&str],
    ) -> Vec<GraphResult<Vec<FileEvidence>>> {
        /// One file of one requested store, by position in `slugs`.
        struct Target {
            store: usize,
            file: String,
        }
        let mut answers: Vec<Option<GraphResult<Vec<FileEvidence>>>> =
            slugs.iter().map(|_| None).collect();
        // Per store: its files, with the uuid each recorded (None: the state names a
        // file but no usable uuid, which can never be found in the group).
        type Recorded = Vec<(String, Option<String>)>;
        let mut stores: Vec<(usize, Recorded)> = Vec::new();
        let mut by_uuid: HashMap<String, Vec<Target>> = HashMap::new();
        for (store, slug) in slugs.iter().enumerate() {
            match self.done_map(slug) {
                Err(error) => answers[store] = Some(Err(error)),
                Ok(done) => {
                    let mut files = Vec::with_capacity(done.len());
                    for (file, uuid) in done {
                        let uuid = uuid
                            .as_str()
                            .filter(|uuid| !uuid.is_empty())
                            .map(str::to_string);
                        if let Some(uuid) = &uuid {
                            by_uuid.entry(uuid.clone()).or_default().push(Target {
                                store,
                                file: file.clone(),
                            });
                        }
                        files.push((file, uuid));
                    }
                    stores.push((store, files));
                }
            }
        }

        let mut uuids: Vec<&str> = by_uuid.keys().map(String::as_str).collect();
        uuids.sort_unstable();
        let reads = if uuids.is_empty() {
            Ok((Vec::new(), Vec::new()))
        } else {
            let parameters = serde_json::json!({"tenant": tenant, "uuids": uuids});
            let (present, edges) = tokio::join!(
                self.cypher
                    .rows(GRAPHITI_EPISODES_PRESENT, parameters.clone()),
                self.cypher.rows(GRAPHITI_EVIDENCE_EDGES, parameters),
            );
            present.and_then(|present| Ok((present, edges?)))
        };
        let (present, edges) = match reads {
            Ok(rows) => rows,
            Err(error) => {
                for (store, _) in stores {
                    answers[store] = Some(Err(same_failure(&error)));
                }
                return answers.into_iter().flatten().collect();
            }
        };

        let present: std::collections::HashSet<&str> = present
            .iter()
            .filter_map(|row| row.first().and_then(|uuid| uuid.as_str()))
            .collect();
        // (store, file) to the entity names of its live edges.
        let mut entities: HashMap<(usize, String), Vec<String>> = HashMap::new();
        for row in &edges {
            let name = |at: usize| row.get(at).and_then(|value| value.as_str());
            let (Some(a), Some(b), Some(cited)) = (
                name(0),
                name(1),
                row.get(2).and_then(|value| value.as_array()),
            ) else {
                continue;
            };
            for uuid in cited.iter().filter_map(|uuid| uuid.as_str()) {
                for target in by_uuid.get(uuid).into_iter().flatten() {
                    let names = entities
                        .entry((target.store, target.file.clone()))
                        .or_default();
                    names.push(a.to_string());
                    names.push(b.to_string());
                }
            }
        }

        for (store, files) in stores {
            let evidence: BTreeMap<String, FileEvidence> = files
                .into_iter()
                .map(|(file, uuid)| {
                    let state = match &uuid {
                        Some(uuid) if present.contains(uuid.as_str()) => EvidenceState::Indexed,
                        _ => EvidenceState::Partial,
                    };
                    let names = match state {
                        EvidenceState::Indexed => {
                            entities.remove(&(store, file.clone())).unwrap_or_default()
                        }
                        EvidenceState::Partial => Vec::new(),
                    };
                    (file.clone(), FileEvidence::new(file, state, names))
                })
                .collect();
            answers[store] = Some(Ok(evidence.into_values().collect()));
        }
        answers.into_iter().flatten().collect()
    }
}

/// The same failure again, for each store a failed batch covered. `GraphError` is not
/// `Clone` (it wraps a `reqwest::Error`), so a transport failure becomes a database
/// error carrying its message.
fn same_failure(error: &GraphError) -> GraphError {
    match error {
        GraphError::Uri(message) => GraphError::Uri(message.clone()),
        GraphError::Database(message) => GraphError::Database(message.clone()),
        GraphError::AddonUnavailable(hint) => GraphError::AddonUnavailable(hint.clone()),
        GraphError::Unsupported { addon, capability } => {
            GraphError::Unsupported { addon, capability }
        }
        GraphError::ContractMismatch {
            addon,
            expected,
            found,
        } => GraphError::ContractMismatch {
            addon,
            expected: *expected,
            found: found.clone(),
        },
        other => GraphError::Database(other.to_string()),
    }
}

/// Read one writer state file as a JSON object: `None` when it does not exist.
fn read_state(path: &Path) -> GraphResult<Option<serde_json::Map<String, serde_json::Value>>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(GraphError::Database(format!(
                "unreadable writer state {}: {error}",
                path.display()
            )));
        }
    };
    match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(serde_json::Value::Object(object)) => Ok(Some(object)),
        Ok(_) => Err(GraphError::Database(format!(
            "unreadable writer state {}: not a JSON object",
            path.display()
        ))),
        Err(error) => Err(GraphError::Database(format!(
            "unreadable writer state {}: {error}",
            path.display()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::routing::post;
    use axum::{Json, Router};
    use engram_config::Secret;

    use super::*;
    use crate::{Capability, GraphClient};

    /// The statements a fake endpoint received, with their parameters.
    type Seen = Arc<Mutex<Vec<(String, serde_json::Value)>>>;

    /// A fake Neo4j transaction endpoint on `127.0.0.1:0` answering every statement
    /// with `reply` after `delay`. It never touches a real database.
    async fn fake(reply: serde_json::Value, delay: Duration) -> (CypherHttp, Seen) {
        #[derive(Clone)]
        struct Fake {
            seen: Seen,
            reply: serde_json::Value,
            delay: Duration,
        }
        async fn handle(
            State(fake): State<Fake>,
            Json(body): Json<serde_json::Value>,
        ) -> (StatusCode, Json<serde_json::Value>) {
            let statement = &body["statements"][0];
            fake.seen.lock().unwrap().push((
                statement["statement"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                statement["parameters"].clone(),
            ));
            tokio::time::sleep(fake.delay).await;
            (StatusCode::OK, Json(fake.reply))
        }
        let seen: Seen = Arc::default();
        let app = Router::new()
            .route("/db/neo4j/tx/commit", post(handle))
            .with_state(Fake {
                seen: seen.clone(),
                reply,
                delay,
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/db/neo4j/tx/commit",
            listener.local_addr().unwrap()
        );
        tokio::spawn(async move { axum::serve(listener, app).await });
        let cypher =
            CypherHttp::new(url, "u".into(), "p".into(), Some(Duration::from_secs(5))).unwrap();
        (cypher, seen)
    }

    fn rows(rows: serde_json::Value) -> serde_json::Value {
        let data: Vec<_> = rows
            .as_array()
            .unwrap()
            .iter()
            .map(|row| serde_json::json!({"row": row, "meta": []}))
            .collect();
        serde_json::json!({"results": [{"columns": [], "data": data}], "errors": []})
    }

    fn scope() -> GraphScope {
        GraphScope::unchecked("homelab", "-root-ASCP")
    }

    fn tokens(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    async fn graph_over(reply: serde_json::Value) -> (GraphitiGraph, Seen) {
        let (cypher, seen) = fake(reply, Duration::ZERO).await;
        (
            GraphitiGraph::with_transport(cypher, PathBuf::from("/nonexistent/state")),
            seen,
        )
    }

    /// A unique temp directory, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "engram-graphiti-{tag}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn facts_are_scoped_by_group_and_never_by_slug() {
        let (graph, seen) = graph_over(rows(serde_json::json!([
            ["unbound runs on gateway"],
            ["gateway hosts adguard"],
            [null]
        ])))
        .await;
        let facts = graph
            .facts_for_tokens(&scope(), &tokens(&["unbound", "gateway"]), 7)
            .await
            .unwrap();
        assert_eq!(
            facts,
            vec!["unbound runs on gateway", "gateway hosts adguard"]
        );

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let (statement, parameters) = &seen[0];
        assert_eq!(statement, GRAPHITI_FACTS_FOR_TOKENS);
        assert!(statement.contains("n.group_id = $tenant"));
        assert!(statement.contains("m.group_id = $tenant"));
        assert!(statement.contains("r.group_id = $tenant"));
        assert!(statement.contains("r.invalid_at IS NULL AND r.expired_at IS NULL"));
        assert!(!statement.contains("$slug"), "Entity nodes carry no slug");
        assert_eq!(
            *parameters,
            serde_json::json!({"names": ["unbound", "gateway"], "lim": 7, "tenant": "homelab"})
        );
    }

    #[tokio::test]
    async fn no_tokens_means_no_query() {
        let (graph, seen) = graph_over(rows(serde_json::json!([["never"]]))).await;
        assert!(
            graph
                .facts_for_tokens(&scope(), &[], 5)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_database_error_is_not_an_empty_result() {
        let reply = serde_json::json!({
            "results": [],
            "errors": [{"code": "Neo.ClientError.Security.Unauthorized", "message": "bad auth"}]
        });
        let (graph, _) = graph_over(reply).await;
        let error = graph
            .facts_for_tokens(&scope(), &tokens(&["unbound"]), 5)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, GraphError::Database(message) if message == "bad auth"),
            "{error}"
        );
        assert!(graph.stats(&scope()).await.is_err());
        assert!(graph.neighbors(&scope(), "x", 5).await.is_err());
    }

    #[tokio::test]
    async fn stats_and_neighbors_serialise_to_the_api_shape() {
        let (graph, seen) = graph_over(rows(serde_json::json!([[4, 12, 30]]))).await;
        let stats = graph.stats(&scope()).await.unwrap();
        assert_eq!(
            serde_json::to_value(stats).unwrap(),
            serde_json::json!({"episodes": 4, "entities": 12, "facts": 30})
        );
        {
            let seen = seen.lock().unwrap();
            let (statement, parameters) = &seen[0];
            assert_eq!(statement, GRAPHITI_STATS);
            assert_eq!(*parameters, serde_json::json!({"tenant": "homelab"}));
            assert!(statement.contains("count(r) AS facts"));
            assert!(!statement.contains("$slug"));
            // `facts` counts live edges only, and the filter must stay inside the
            // OPTIONAL MATCH so an empty group still returns its row of zeros.
            let optional = statement.rfind("OPTIONAL MATCH").unwrap();
            let live = statement
                .find("WHERE r.invalid_at IS NULL AND r.expired_at IS NULL")
                .unwrap();
            let ret = statement.find("RETURN").unwrap();
            assert!(optional < live && live < ret);
        }

        let (graph, seen) = graph_over(rows(serde_json::json!([
            ["uses", "adguard", "unbound serves adguard"],
            ["runs_on", "gateway", null]
        ])))
        .await;
        let neighbors = graph.neighbors(&scope(), "Unbound", 50).await.unwrap();
        assert_eq!(
            serde_json::to_value(&neighbors).unwrap(),
            serde_json::json!([
                {"rel": "uses", "other": "adguard", "fact": "unbound serves adguard"},
                {"rel": "runs_on", "other": "gateway", "fact": ""}
            ])
        );
        let seen = seen.lock().unwrap();
        let (statement, parameters) = &seen[0];
        assert_eq!(statement, GRAPHITI_NEIGHBORS);
        assert!(statement.contains("r.invalid_at IS NULL AND r.expired_at IS NULL"));
        assert!(statement.contains("ORDER BY r.uuid LIMIT $limit"));
        assert!(!statement.contains("$slug"));
        assert_eq!(
            *parameters,
            serde_json::json!({"entity": "Unbound", "limit": 50, "tenant": "homelab"})
        );
    }

    #[tokio::test]
    async fn an_empty_group_answers_zero_counts() {
        let (graph, _) = graph_over(rows(serde_json::json!([]))).await;
        assert_eq!(
            graph.stats(&scope()).await.unwrap(),
            GraphStats::new(0, 0, 0)
        );
        assert!(graph.neighbors(&scope(), "x", 5).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn file_recall_is_unsupported() {
        let (graph, seen) = graph_over(rows(serde_json::json!([]))).await;
        for result in [
            graph
                .keyword_files(&scope(), &tokens(&["unbound"]), 5)
                .await,
            graph.semantic_files(&scope(), &[0.1, 0.2], 5).await,
        ] {
            match result {
                Err(GraphError::Unsupported { addon, capability }) => {
                    assert_eq!((addon, capability), ("graphiti", "file_recall"));
                }
                other => panic!("expected Unsupported, got {other:?}"),
            }
        }
        assert!(seen.lock().unwrap().is_empty(), "no query for a refusal");
    }

    /// The registry row is what the traits answer: every capability it lists is one
    /// the read side serves, and the two it withholds are the two it refuses.
    #[tokio::test]
    async fn the_registry_row_matches_what_this_read_side_serves() {
        let (graph, _) = graph_over(rows(serde_json::json!([]))).await;
        for capability in [
            Capability::ScopeTenant,
            Capability::FactLookup,
            Capability::WriterStatus,
            Capability::Stats,
            Capability::Neighbors,
            Capability::Evidence,
            Capability::FactSearch,
            Capability::EntityResolution,
            Capability::MultiHop,
            Capability::Temporal,
        ] {
            assert!(graph.supports(capability), "{}", capability.name());
        }
        for capability in [
            Capability::ScopeSlug,
            Capability::NativeWrite,
            Capability::FileRecall,
        ] {
            assert!(!graph.supports(capability), "{}", capability.name());
        }
        assert_eq!(graph.addon().descriptor().capabilities.len(), 10);
    }

    #[tokio::test]
    async fn writes_are_unsupported_through_the_client() {
        let (graph, seen) = graph_over(rows(serde_json::json!([]))).await;
        let client = GraphClient::from(graph);
        assert_eq!(client.addon(), GraphAddon::Graphiti);
        let scope = scope();
        let refused = |result: Result<(), GraphError>| match result {
            Err(GraphError::Unsupported { addon, capability }) => {
                assert_eq!((addon, capability), ("graphiti", "native_write"));
            }
            other => panic!("expected Unsupported, got {other:?}"),
        };
        refused(
            client
                .upsert_native_memory(&scope, "a.md", "n", "d", "b", 1)
                .await,
        );
        refused(
            client
                .set_native_memory_mtimes(&scope, &[("a.md".into(), 1)])
                .await,
        );
        refused(client.replace_native_facts(&scope, "a.md", &[]).await);
        refused(client.replace_native_triples(&scope, "a.md", &[]).await);
        refused(client.set_native_fact_embeddings(&scope, "a.md", &[]).await);
        refused(
            client
                .mark_native_memory_current(&scope, "a.md", "sha", "space")
                .await,
        );
        refused(client.prune_missing_memories(&scope, &[]).await);
        match client
            .native_memory_is_current(&scope, "a.md", "sha", "space")
            .await
        {
            Err(GraphError::Unsupported { capability, .. }) => {
                assert_eq!(capability, "native_write");
            }
            other => panic!("expected Unsupported, got {other:?}"),
        }
        // The read half of the facade still works, and file recall is refused.
        assert!(
            client
                .native_facts_for_tokens(&scope, &[], 5)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(matches!(
            client.native_keyword_files(&scope, "unbound", 5).await,
            Err(GraphError::Unsupported {
                capability: "file_recall",
                ..
            })
        ));
        assert!(seen.lock().unwrap().is_empty());
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn graph_with_state(state: &Path) -> GraphitiGraph {
        // The transport is never used by `synced_files`.
        let cypher =
            CypherHttp::new("http://127.0.0.1:1/x".into(), "u".into(), "p".into(), None).unwrap();
        GraphitiGraph::with_transport(cypher, state.to_path_buf())
    }

    #[tokio::test]
    async fn synced_files_come_from_insert_state_with_the_sync_sha() {
        let dir = TempDir::new("synced");
        let store = dir.0.join("-root-ASCP");
        write(
            &store.join("insert_state.json"),
            r#"{"done": {"b.md": "ep-2", "a.md": "ep-1", "c.md": "ep-3"}, "entities": {"x": "u"}}"#,
        );
        write(
            &store.join("sync_state.json"),
            r#"{"a.md": "aaa", "b.md": "bbb", "stale.md": "zzz", "c.md": 7}"#,
        );
        let files = graph_with_state(&dir.0)
            .synced_files(&scope())
            .await
            .unwrap();
        assert_eq!(
            files,
            vec![
                SyncedFile::new("a.md", None).with_content_sha256(Some("aaa".into())),
                SyncedFile::new("b.md", None).with_content_sha256(Some("bbb".into())),
                SyncedFile::new("c.md", None),
            ],
            "sorted; a file the writer inserted but never hashed has no sha; \
             a hash with no done entry is not a synced file"
        );
        let pending = graph_with_state(&dir.0)
            .pending_count(&scope(), &tokens(&["a.md", "d.md", "e.md"]))
            .await
            .unwrap();
        assert_eq!(pending, 2, "pending_count is the provided set difference");
    }

    #[tokio::test]
    async fn a_missing_sync_state_leaves_the_shas_empty() {
        let dir = TempDir::new("nosha");
        let store = dir.0.join("-root-ASCP");
        write(
            &store.join("insert_state.json"),
            r#"{"done": {"a.md": "ep"}}"#,
        );
        let files = graph_with_state(&dir.0)
            .synced_files(&scope())
            .await
            .unwrap();
        assert_eq!(files, vec![SyncedFile::new("a.md", None)]);
        write(&store.join("sync_state.json"), "{not json");
        let files = graph_with_state(&dir.0)
            .synced_files(&scope())
            .await
            .unwrap();
        assert_eq!(files, vec![SyncedFile::new("a.md", None)]);
    }

    #[tokio::test]
    async fn a_missing_state_dir_is_empty_and_a_corrupt_one_is_an_error() {
        let dir = TempDir::new("state");
        let graph = graph_with_state(&dir.0);
        // No store directory at all.
        assert!(graph.synced_files(&scope()).await.unwrap().is_empty());
        // A store that was extracted but never inserted holds only `extractions/`.
        std::fs::create_dir_all(dir.0.join("-root-ASCP").join("extractions")).unwrap();
        assert!(graph.synced_files(&scope()).await.unwrap().is_empty());
        // An insert state with no `done` yet.
        write(
            &dir.0.join("-root-ASCP").join("insert_state.json"),
            r#"{"entities": {}}"#,
        );
        assert!(graph.synced_files(&scope()).await.unwrap().is_empty());

        for corrupt in ["{broken", "[]", r#"{"done": []}"#, ""] {
            write(&dir.0.join("-root-ASCP").join("insert_state.json"), corrupt);
            let error = graph.synced_files(&scope()).await.unwrap_err();
            assert!(
                matches!(&error, GraphError::Database(message)
                    if message.starts_with("unreadable writer state ")
                        && message.contains("insert_state.json")),
                "{corrupt:?}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn a_slug_with_a_separator_is_refused() {
        let dir = TempDir::new("slug");
        // A decoy a traversal would reach.
        write(
            &dir.0.join("insert_state.json"),
            r#"{"done": {"leak.md": "ep"}}"#,
        );
        write(
            &dir.0.join("sub").join("insert_state.json"),
            r#"{"done": {"leak.md": "ep"}}"#,
        );
        let graph = graph_with_state(&dir.0.join("state"));
        for slug in ["..", ".", "", "a/b", "../x", "/abs", "a\\b"] {
            let scope = GraphScope::unchecked("homelab", slug);
            let error = graph.synced_files(&scope).await.unwrap_err();
            assert!(
                matches!(&error, GraphError::Database(message) if message.contains("refusing")),
                "{slug:?}: {error}"
            );
        }
    }

    /// A fake endpoint that answers by statement text, recording every request.
    async fn fake_routes(
        answer: impl Fn(&str, &serde_json::Value) -> serde_json::Value + Send + Sync + 'static,
    ) -> (CypherHttp, Seen) {
        type Answer = Arc<dyn Fn(&str, &serde_json::Value) -> serde_json::Value + Send + Sync>;
        #[derive(Clone)]
        struct Routes {
            seen: Seen,
            answer: Answer,
        }
        async fn handle(
            State(routes): State<Routes>,
            Json(body): Json<serde_json::Value>,
        ) -> (StatusCode, Json<serde_json::Value>) {
            let statement = body["statements"][0]["statement"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let parameters = body["statements"][0]["parameters"].clone();
            let reply = (routes.answer)(&statement, &parameters);
            routes.seen.lock().unwrap().push((statement, parameters));
            (StatusCode::OK, Json(reply))
        }
        let seen: Seen = Arc::default();
        let app = Router::new()
            .route("/db/neo4j/tx/commit", post(handle))
            .with_state(Routes {
                seen: seen.clone(),
                answer: Arc::new(answer),
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/db/neo4j/tx/commit",
            listener.local_addr().unwrap()
        );
        tokio::spawn(async move { axum::serve(listener, app).await });
        let cypher =
            CypherHttp::new(url, "u".into(), "p".into(), Some(Duration::from_secs(5))).unwrap();
        (cypher, seen)
    }

    fn write_done(dir: &TempDir, slug: &str, done: &str) {
        write(
            &dir.0.join(slug).join("insert_state.json"),
            &format!(r#"{{"done": {done}}}"#),
        );
    }

    /// Two stores of one tenant, each with files whose episodes are or are not in the
    /// group; the group holds `ep-1`, `ep-2`, `ep-4` (never `ep-3`).
    async fn evidence_graph(dir: &TempDir) -> (GraphitiGraph, Seen) {
        write_done(
            dir,
            "-root",
            r#"{"a.md": "ep-1", "b.md": "ep-2", "gone.md": "ep-3"}"#,
        );
        write_done(dir, "-proj", r#"{"c.md": "ep-4", "d.md": 7, "e.md": ""}"#);
        let (cypher, seen) = fake_routes(|statement, _| {
            if statement == GRAPHITI_EPISODES_PRESENT {
                rows(serde_json::json!([["ep-1"], ["ep-2"], ["ep-4"], ["ep-zz"]]))
            } else if statement == GRAPHITI_EVIDENCE_EDGES {
                rows(serde_json::json!([
                    ["Traefik", "gateway", ["ep-1"]],
                    ["gateway", "Unbound", ["ep-1", "ep-4", "ep-unrelated"]],
                    ["Adguard", "Unbound", ["ep-2"]],
                    // cites the missing episode only: an edge cannot index a file whose
                    // own episode is absent.
                    ["Fantasma", "Outro", ["ep-3"]],
                    [null, "x", ["ep-1"]],
                    ["no", "episodes", null]
                ]))
            } else {
                panic!("unexpected statement {statement}")
            }
        })
        .await;
        (GraphitiGraph::with_transport(cypher, dir.0.clone()), seen)
    }

    #[tokio::test]
    async fn two_stores_of_a_tenant_send_one_statement_pair_and_split_by_uuid() {
        let dir = TempDir::new("evidence");
        let (graph, seen) = evidence_graph(&dir).await;
        let answers = graph
            .evidence_for_stores("homelab", &["-root", "-proj"])
            .await;
        assert_eq!(answers.len(), 2);
        assert_eq!(
            answers[0].as_ref().unwrap(),
            &vec![
                FileEvidence::new(
                    "a.md",
                    EvidenceState::Indexed,
                    tokens(&["Traefik", "gateway", "Unbound"])
                ),
                FileEvidence::new(
                    "b.md",
                    EvidenceState::Indexed,
                    tokens(&["Adguard", "Unbound"])
                ),
                // The state says done, the group has no ep-3: partial, no entities.
                FileEvidence::new("gone.md", EvidenceState::Partial, Vec::new()),
            ]
        );
        assert_eq!(
            answers[1].as_ref().unwrap(),
            &vec![
                FileEvidence::new(
                    "c.md",
                    EvidenceState::Indexed,
                    tokens(&["Unbound", "gateway"])
                ),
                // A uuid that is not a string, or empty, can never be found.
                FileEvidence::new("d.md", EvidenceState::Partial, Vec::new()),
                FileEvidence::new("e.md", EvidenceState::Partial, Vec::new()),
            ]
        );

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "one statement pair for the whole tenant");
        let mut statements: Vec<&str> = seen.iter().map(|(text, _)| text.as_str()).collect();
        statements.sort_unstable();
        let mut expected = vec![GRAPHITI_EPISODES_PRESENT, GRAPHITI_EVIDENCE_EDGES];
        expected.sort_unstable();
        assert_eq!(statements, expected);
        for (statement, parameters) in seen.iter() {
            assert!(!statement.contains("$slug"), "{statement}");
            assert!(statement.contains("$tenant") && statement.contains("$uuids"));
            assert_eq!(
                *parameters,
                serde_json::json!({"tenant": "homelab", "uuids": ["ep-1", "ep-2", "ep-3", "ep-4"]})
            );
        }
        assert!(GRAPHITI_EVIDENCE_EDGES.contains("r.invalid_at IS NULL AND r.expired_at IS NULL"));
        for side in [
            "r.group_id = $tenant",
            "a.group_id = $tenant",
            "b.group_id = $tenant",
        ] {
            assert!(GRAPHITI_EVIDENCE_EDGES.contains(side), "{side}");
        }
        assert!(GRAPHITI_EPISODES_PRESENT.contains("e.group_id = $tenant"));
    }

    #[tokio::test]
    async fn the_trait_method_is_the_batch_of_one() {
        let dir = TempDir::new("evidence-one");
        let (graph, seen) = evidence_graph(&dir).await;
        let one = GraphScope::unchecked("homelab", "-proj");
        let files = graph.evidence(&one).await.unwrap();
        assert_eq!(
            files
                .iter()
                .map(|f| (f.file.as_str(), f.state))
                .collect::<Vec<_>>(),
            vec![
                ("c.md", EvidenceState::Indexed),
                ("d.md", EvidenceState::Partial),
                ("e.md", EvidenceState::Partial),
            ]
        );
        // Only this store's uuid went to the group.
        for (_, parameters) in seen.lock().unwrap().iter() {
            assert_eq!(parameters["uuids"], serde_json::json!(["ep-4"]));
        }
        // A store with no state: empty answer, and no query.
        let (graph, seen) = graph_over(rows(serde_json::json!([]))).await;
        assert!(
            graph
                .evidence(&GraphScope::unchecked("homelab", "-nada"))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(seen.lock().unwrap().is_empty());
        assert!(graph.supports(Capability::Evidence));
    }

    #[tokio::test]
    async fn no_uuids_means_no_query() {
        let dir = TempDir::new("evidence-empty");
        write_done(&dir, "-empty", "{}");
        write(
            &dir.0.join("-noshape").join("insert_state.json"),
            r#"{"entities": {}}"#,
        );
        let (cypher, seen) = fake_routes(|_, _| panic!("no query expected")).await;
        let graph = GraphitiGraph::with_transport(cypher, dir.0.clone());
        let answers = graph
            .evidence_for_stores("homelab", &["-empty", "-noshape", "-missing"])
            .await;
        assert_eq!(answers.len(), 3);
        for answer in &answers {
            assert!(answer.as_ref().unwrap().is_empty());
        }
        // A store whose files all lack a usable uuid still names them, partial, and
        // still sends nothing.
        write_done(&dir, "-nouuid", r#"{"a.md": null}"#);
        let answers = graph.evidence_for_stores("homelab", &["-nouuid"]).await;
        assert_eq!(
            answers[0].as_ref().unwrap(),
            &vec![FileEvidence::new(
                "a.md",
                EvidenceState::Partial,
                Vec::new()
            )]
        );
        assert!(seen.lock().unwrap().is_empty());
        assert!(graph.evidence_for_stores("homelab", &[]).await.is_empty());
    }

    #[tokio::test]
    async fn an_unreadable_state_fails_that_store_only() {
        let dir = TempDir::new("evidence-corrupt");
        write_done(&dir, "-good", r#"{"a.md": "ep-1"}"#);
        write(&dir.0.join("-bad").join("insert_state.json"), "{broken");
        write(
            &dir.0.join("-shape").join("insert_state.json"),
            r#"{"done": []}"#,
        );
        let (cypher, seen) = fake_routes(|statement, _| {
            if statement == GRAPHITI_EPISODES_PRESENT {
                rows(serde_json::json!([["ep-1"]]))
            } else {
                rows(serde_json::json!([["A", "B", ["ep-1"]]]))
            }
        })
        .await;
        let graph = GraphitiGraph::with_transport(cypher, dir.0.clone());
        let answers = graph
            .evidence_for_stores("homelab", &["-bad", "-good", "../x", "-shape"])
            .await;
        assert_eq!(answers.len(), 4);
        let unreadable = |answer: &GraphResult<Vec<FileEvidence>>, needle: &str| matches!(answer, Err(GraphError::Database(message)) if message.contains(needle));
        assert!(
            unreadable(&answers[0], "unreadable writer state"),
            "{:?}",
            answers[0]
        );
        assert_eq!(
            answers[1].as_ref().unwrap(),
            &vec![FileEvidence::new(
                "a.md",
                EvidenceState::Indexed,
                tokens(&["A", "B"])
            )]
        );
        assert!(
            unreadable(&answers[2], "refusing writer state"),
            "{:?}",
            answers[2]
        );
        assert!(unreadable(&answers[3], "not an object"), "{:?}", answers[3]);
        // The good store's uuid alone went out: one pair.
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_failed_request_fails_every_store_of_the_tenant() {
        let dir = TempDir::new("evidence-fail");
        write_done(&dir, "-a", r#"{"a.md": "ep-1"}"#);
        write_done(&dir, "-b", r#"{"b.md": "ep-2"}"#);
        write(&dir.0.join("-bad").join("insert_state.json"), "{broken");
        let (cypher, _) = fake_routes(|_, _| {
            serde_json::json!({
                "results": [],
                "errors": [{"code": "Neo.ClientError.Statement.SyntaxError", "message": "boom"}]
            })
        })
        .await;
        let graph = GraphitiGraph::with_transport(cypher, dir.0.clone());
        let answers = graph
            .evidence_for_stores("homelab", &["-a", "-bad", "-b"])
            .await;
        for at in [0, 2] {
            assert!(
                matches!(&answers[at], Err(GraphError::Database(message)) if message == "boom"),
                "{at}: {:?}",
                answers[at]
            );
        }
        // The unreadable store keeps its own error, not the batch's.
        assert!(
            matches!(&answers[1], Err(GraphError::Database(message))
                if message.starts_with("unreadable writer state")),
            "{:?}",
            answers[1]
        );

        // A dead endpoint is the same failure for each store, as a message.
        let dead = CypherHttp::new(
            "http://127.0.0.1:1/x".into(),
            "u".into(),
            "p".into(),
            Some(Duration::from_secs(2)),
        )
        .unwrap();
        let graph = GraphitiGraph::with_transport(dead, dir.0.clone());
        let answers = graph.evidence_for_stores("homelab", &["-a", "-b"]).await;
        let messages: Vec<String> = answers
            .iter()
            .map(|answer| answer.as_ref().unwrap_err().to_string())
            .collect();
        assert_eq!(messages[0], messages[1]);
        assert!(messages[0].contains("request failed"), "{}", messages[0]);
    }

    /// The facade over a Graphiti graph: stats, neighbors, writer status and pending
    /// count are the trait answers, scope for scope.
    #[tokio::test]
    async fn the_facade_reads_stats_neighbors_and_writer_status() {
        let dir = TempDir::new("facade-read");
        write_done(&dir, "-root-ASCP", r#"{"a.md": "ep-1", "b.md": "ep-2"}"#);
        write(
            &dir.0.join("-root-ASCP").join("sync_state.json"),
            r#"{"a.md": "aaa"}"#,
        );
        let (cypher, seen) = fake_routes(|statement, _| {
            if statement == GRAPHITI_STATS {
                rows(serde_json::json!([[4, 12, 30]]))
            } else if statement == GRAPHITI_NEIGHBORS {
                rows(serde_json::json!([[
                    "uses",
                    "adguard",
                    "unbound serves adguard"
                ]]))
            } else {
                panic!("unexpected statement {statement}")
            }
        })
        .await;
        let client = GraphClient::from(GraphitiGraph::with_transport(cypher, dir.0.clone()));
        let scope = scope();

        assert_eq!(
            client.stats(&scope).await.unwrap(),
            GraphStats::new(4, 12, 30)
        );
        assert_eq!(
            client.neighbors(&scope, "Unbound", 9).await.unwrap(),
            vec![Neighbor::new("uses", "adguard", "unbound serves adguard")]
        );
        assert_eq!(
            client.synced_files(&scope).await.unwrap(),
            vec![
                SyncedFile::new("a.md", None).with_content_sha256(Some("aaa".into())),
                SyncedFile::new("b.md", None),
            ]
        );
        assert_eq!(
            client
                .pending_count(&scope, &tokens(&["a.md", "b.md", "c.md", "d.md"]))
                .await
                .unwrap(),
            2
        );
        // The writer-status verbs read state files, never the database.
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 2);
            assert_eq!(seen[0].1, serde_json::json!({"tenant": "homelab"}));
            assert_eq!(
                seen[1].1,
                serde_json::json!({"entity": "Unbound", "limit": 9, "tenant": "homelab"})
            );
        }
        // A corrupt state is an error through the facade too.
        write(
            &dir.0.join("-root-ASCP").join("insert_state.json"),
            "{broken",
        );
        assert!(client.synced_files(&scope).await.is_err());
        assert!(client.pending_count(&scope, &[]).await.is_err());
    }

    /// The facade batches by tenant: four scopes of two tenants, three of them
    /// sharing one, cost one statement pair per tenant, and the answers come back in
    /// the caller's order.
    #[tokio::test]
    async fn the_facade_sends_one_statement_pair_per_tenant_and_keeps_order() {
        let dir = TempDir::new("facade-evidence");
        write_done(&dir, "-root", r#"{"a.md": "ep-1", "gone.md": "ep-3"}"#);
        write_done(&dir, "-proj", r#"{"c.md": "ep-4"}"#);
        write_done(&dir, "-solo", r#"{"z.md": "ep-9"}"#);
        write(&dir.0.join("-bad").join("insert_state.json"), "{broken");
        let (cypher, seen) = fake_routes(|statement, parameters| {
            let wanted = |uuid: &str| {
                parameters["uuids"]
                    .as_array()
                    .is_some_and(|all| all.iter().any(|candidate| candidate == uuid))
            };
            if statement == GRAPHITI_EPISODES_PRESENT {
                let present: Vec<serde_json::Value> = ["ep-1", "ep-4", "ep-9"]
                    .into_iter()
                    .filter(|uuid| wanted(uuid))
                    .map(|uuid| serde_json::json!([uuid]))
                    .collect();
                rows(serde_json::Value::Array(present))
            } else if statement == GRAPHITI_EVIDENCE_EDGES {
                rows(serde_json::json!([
                    ["Traefik", "gateway", ["ep-1"]],
                    ["Unbound", "gateway", ["ep-4"]],
                    ["Solo", "Other", ["ep-9"]]
                ]))
            } else {
                panic!("unexpected statement {statement}")
            }
        })
        .await;
        let client = GraphClient::from(GraphitiGraph::with_transport(cypher, dir.0.clone()));
        let scopes = [
            GraphScope::unchecked("homelab", "-root"),
            GraphScope::unchecked("other", "-solo"),
            GraphScope::unchecked("homelab", "-bad"),
            GraphScope::unchecked("homelab", "-proj"),
        ];
        let answers = client.evidence(&scopes).await;
        assert_eq!(answers.len(), 4);
        assert_eq!(
            answers[0].as_ref().unwrap(),
            &vec![
                FileEvidence::new(
                    "a.md",
                    EvidenceState::Indexed,
                    tokens(&["Traefik", "gateway"])
                ),
                FileEvidence::new("gone.md", EvidenceState::Partial, Vec::new()),
            ]
        );
        assert_eq!(
            answers[1].as_ref().unwrap(),
            &vec![FileEvidence::new(
                "z.md",
                EvidenceState::Indexed,
                tokens(&["Other", "Solo"])
            )]
        );
        assert!(
            matches!(&answers[2], Err(GraphError::Database(message))
                if message.starts_with("unreadable writer state")),
            "{:?}",
            answers[2]
        );
        assert_eq!(
            answers[3].as_ref().unwrap(),
            &vec![FileEvidence::new(
                "c.md",
                EvidenceState::Indexed,
                tokens(&["Unbound", "gateway"])
            )]
        );

        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 4, "one statement pair for each of two tenants");
            for tenant in ["homelab", "other"] {
                let of_tenant: Vec<&(String, serde_json::Value)> = seen
                    .iter()
                    .filter(|(_, parameters)| parameters["tenant"] == tenant)
                    .collect();
                assert_eq!(of_tenant.len(), 2, "{tenant}");
                let expected = if tenant == "homelab" {
                    serde_json::json!(["ep-1", "ep-3", "ep-4"])
                } else {
                    serde_json::json!(["ep-9"])
                };
                for (_, parameters) in of_tenant {
                    assert_eq!(parameters["uuids"], expected, "{tenant}");
                }
            }
        }

        // No scopes, no query; the answer count always equals the scope count.
        assert!(client.evidence(&[]).await.is_empty());
    }

    #[test]
    fn the_graphiti_facade_futures_are_send() {
        fn send<T: Send>(_: T) {}
        let cypher =
            CypherHttp::new("http://127.0.0.1:1/x".into(), "u".into(), "p".into(), None).unwrap();
        let client = GraphClient::from(GraphitiGraph::with_transport(cypher, PathBuf::from("/s")));
        let scope = scope();
        send(client.stats(&scope));
        send(client.neighbors(&scope, "e", 1));
        send(client.synced_files(&scope));
        send(client.pending_count(&scope, &[]));
        send(client.evidence(std::slice::from_ref(&scope)));
    }

    #[test]
    fn an_empty_password_refuses_to_open() {
        let mut creds = GraphCredentials {
            uri: "bolt://127.0.0.1:7687".into(),
            database: "neo4j".into(),
            user: "neo4j".into(),
            password: Secret::new("  "),
            http_url: None,
        };
        let open = |creds: &GraphCredentials| {
            GraphitiGraph::from_credentials(creds, Duration::from_secs(1), PathBuf::from("/s"))
        };
        match open(&creds) {
            Err(GraphError::Database(message)) => assert_eq!(
                message,
                "no Neo4j password (set NEO4J_PASSWORD or <graph dir>/.env)"
            ),
            other => panic!("expected a refusal, got {:?}", other.err()),
        }
        creds.password = Secret::new("pw");
        assert!(open(&creds).is_ok());
        // A remote URI still needs an explicit endpoint.
        creds.uri = "bolt://10.0.0.9:7687".into();
        let error = open(&creds)
            .err()
            .expect("remote needs graph.neo4j_http_url");
        assert!(
            error.to_string().contains("graph.neo4j_http_url"),
            "{error}"
        );
    }

    #[test]
    fn the_read_deadline_follows_recall_with_a_floor() {
        assert_eq!(read_deadline(0), Duration::from_millis(250));
        assert_eq!(read_deadline(100), Duration::from_millis(250));
        assert_eq!(read_deadline(4000), Duration::from_millis(4000));
    }

    /// Built exactly the way `open` builds it (credentials, floor deadline), against
    /// an endpoint that never answers: the read must end at the deadline.
    #[tokio::test]
    async fn a_stalled_endpoint_hits_the_graph_deadline() {
        let app = Router::new().route(
            "/db/neo4j/tx/commit",
            post(|| async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                StatusCode::OK
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/db/neo4j/tx/commit",
            listener.local_addr().unwrap()
        );
        tokio::spawn(async move { axum::serve(listener, app).await });
        let creds = GraphCredentials {
            uri: "bolt://127.0.0.1:7687".into(),
            database: "neo4j".into(),
            user: "u".into(),
            password: Secret::new("p"),
            http_url: Some(url),
        };
        let graph =
            GraphitiGraph::from_credentials(&creds, read_deadline(0), PathBuf::from("/s")).unwrap();
        let started = Instant::now();
        let error = graph
            .facts_for_tokens(&scope(), &tokens(&["unbound"]), 5)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, GraphError::Request(inner) if inner.is_timeout()),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
