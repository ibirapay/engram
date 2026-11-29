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

use std::path::{Path, PathBuf};
use std::time::Duration;

use engram_config::{Config, GraphCredentials};
use engram_tenant::GraphScope;

use crate::GraphError;
use crate::contract::{
    GraphAddon, GraphBackend, GraphRead, GraphResult, GraphStats, Neighbor, SyncedFile,
    WriterStatus,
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
        if !engram_paths::is_store_component(slug) {
            return Err(GraphError::Database(format!(
                "refusing writer state for slug '{slug}': not a single path component"
            )));
        }
        let store = self.state_dir.join(slug);
        let Some(insert) = read_state(&store.join("insert_state.json"))? else {
            return Ok(Vec::new());
        };
        let done = match insert.get("done") {
            None | Some(serde_json::Value::Null) => return Ok(Vec::new()),
            Some(serde_json::Value::Object(done)) => done,
            Some(_) => {
                return Err(GraphError::Database(format!(
                    "unreadable writer state {}: `done` is not an object",
                    store.join("insert_state.json").display()
                )));
            }
        };
        // The writer's own loader treats a missing or broken `sync_state.json` as
        // empty (it is rewritten on the next insert), so a missing sha is `None`.
        let shas = read_state(&store.join("sync_state.json"))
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
        assert_eq!(graph.addon().descriptor().capabilities.len(), 9);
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
