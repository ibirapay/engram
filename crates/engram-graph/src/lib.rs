//! The native graph: facts and triples extracted from the memory store, scoped by
//! tenant and slug, in a local SQLite file (see [`sqlite`]).
//!
//! `graph.backend` used to select between Graphiti (Python, Neo4j) and a Rust writer
//! that put the same data into Neo4j. Both are gone; [`neo4j`] remains only as the
//! read-only source of the one-time copy into SQLite.

pub mod contract;
pub mod neo4j;
pub mod sqlite;

pub use contract::*;

use engram_tenant::GraphScope;
use serde::Serialize;
use thiserror::Error;

#[derive(Clone, Debug, PartialEq)]
pub struct RecallHit {
    pub file: String,
    pub facts: Vec<String>,
    pub score: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NativeTriple {
    pub subject: String,
    pub relation: String,
    pub object: String,
    pub confidence: f64,
    pub temporal: String,
}

pub const RELATION_TAXONOMY: &[&str] = &[
    "belongs_to",
    "conflicts_with",
    "connects_to",
    "depends_on",
    "hosts",
    "implements",
    "owns",
    "provides",
    "runs_on",
    "supersedes",
    "uses",
];

pub fn is_valid_relation(relation: &str) -> bool {
    RELATION_TAXONOMY.contains(&relation)
}

/// Triple lifecycle states. Only `Active` is eligible for recall.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TripleStatus {
    /// Believed true now.
    Active,
    /// Below the confidence floor — stored, never recalled.
    Quarantined,
    /// Explicitly a past state. Recall must not present it as current.
    Historical,
}

impl TripleStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Quarantined => "quarantined",
            Self::Historical => "historical",
        }
    }

    /// Whether this state carries a `valid_until`, i.e. is closed off in time.
    pub fn is_closed(self) -> bool {
        !matches!(self, Self::Active)
    }
}

/// Confidence below this is kept but never recalled.
pub const CONFIDENCE_FLOOR: f64 = 0.7;

/// Decide a triple's lifecycle state.
///
/// `temporal: "formerly"` used to be stored as `active` with no `valid_until`,
/// and no recall predicate ever read `temporal` — so a memory saying a service
/// *used to* run somewhere was returned as though it still did. A past state is
/// now closed off at write time, which is the only place that information exists.
pub fn triple_status(triple: &NativeTriple) -> TripleStatus {
    if triple.confidence < CONFIDENCE_FLOOR {
        return TripleStatus::Quarantined;
    }
    match triple.temporal.trim().to_lowercase().as_str() {
        "formerly" | "historical" | "past" => TripleStatus::Historical,
        _ => TripleStatus::Active,
    }
}

/// A stable identity for a triple within one memory.
pub fn triple_key(triple: &NativeTriple) -> String {
    format!(
        "{}|{}|{}",
        triple.subject.to_lowercase(),
        triple.relation,
        triple.object.to_lowercase()
    )
}

/// Which earlier claims a batch of triples retires.
///
/// For `(A, supersedes, B)`, the claim being replaced is the one about **B** — the
/// superseded object. The previous query instead looked for another triple with the
/// same `subject` and the relation `supersedes`, which is a different thing
/// entirely: it never matched the `uses`/`runs_on` claim actually being replaced,
/// so the old claim stayed active alongside the new one.
pub fn supersession_targets(triples: &[NativeTriple]) -> Vec<String> {
    let mut targets: Vec<String> = triples
        .iter()
        .filter(|triple| {
            triple.relation == "supersedes" && triple_status(triple) == TripleStatus::Active
        })
        .map(|triple| triple.object.trim().to_lowercase())
        .filter(|object| !object.is_empty())
        .collect();
    targets.sort();
    targets.dedup();
    targets
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum GraphError {
    #[error("invalid Neo4j URI: {0}")]
    Uri(String),
    #[error("request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("graph database error: {0}")]
    Database(String),
    /// The selected add-on is unknown or not built into this binary; the payload is
    /// the operator hint.
    #[error("{0}")]
    AddonUnavailable(String),
    /// The add-on does not declare this capability.
    #[error("graph add-on '{addon}' does not support {capability}")]
    Unsupported {
        addon: &'static str,
        capability: &'static str,
    },
}

/// The graph store the recall legs and the sync talk to. Cheap to clone.
///
/// This is the facade callers use; the traits in [`contract`] are what backends
/// satisfy. It wraps a private enum so a backend added behind a Cargo feature never
/// reaches a downstream `match`.
#[derive(Clone)]
pub struct GraphClient {
    backend: Backend,
}

#[derive(Clone)]
enum Backend {
    Sqlite(sqlite::SqliteGraph),
}

/// Forward one trait method to whichever backend the client holds. The call is
/// path-qualified on purpose: `SqliteGraph` has inherent methods with the same
/// names, and a method-call spelling would resolve to those.
macro_rules! dispatch {
    ($client:expr, $trait:ident::$method:ident($($arg:expr),* $(,)?)) => {
        match &$client.backend {
            Backend::Sqlite(graph) => $trait::$method(graph, $($arg),*).await,
        }
    };
}

/// Tokens of four characters or more, lowercased: what keyword recall matches on.
fn keyword_tokens(query: &str) -> Vec<String> {
    query
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| word.len() >= 4)
        .map(|word| word.to_lowercase())
        .collect()
}

impl GraphClient {
    pub fn open(path: &std::path::Path) -> Result<Self, GraphError> {
        Ok(Self {
            backend: Backend::Sqlite(sqlite::SqliteGraph::open(path)?),
        })
    }

    /// The graph file next to the config (`<engram home>/index/graph.db`).
    pub fn connect(config_path: &std::path::Path) -> Result<Self, GraphError> {
        Self::open(&engram_paths::graph_db_path(config_path))
    }

    pub fn sqlite_graph(&self) -> &sqlite::SqliteGraph {
        match &self.backend {
            Backend::Sqlite(graph) => graph,
        }
    }

    pub async fn native_facts_for_tokens(
        &self,
        scope: &GraphScope,
        tokens: &[String],
        limit: usize,
    ) -> Result<Vec<String>, GraphError> {
        dispatch!(self, GraphRead::facts_for_tokens(scope, tokens, limit))
    }

    /// Keyword recall over a memory's own text, its facts and its active triples.
    /// Substring matching on tokens of four characters or more.
    pub async fn native_keyword_files(
        &self,
        scope: &GraphScope,
        query: &str,
        limit: usize,
    ) -> Result<Vec<RecallHit>, GraphError> {
        let tokens = keyword_tokens(query);
        dispatch!(self, GraphRead::keyword_files(scope, &tokens, limit))
    }

    pub async fn native_semantic_files(
        &self,
        scope: &GraphScope,
        vector: &[f32],
        limit: usize,
    ) -> Result<Vec<RecallHit>, GraphError> {
        dispatch!(self, GraphRead::semantic_files(scope, vector, limit))
    }

    pub async fn upsert_native_memory(
        &self,
        scope: &GraphScope,
        file: &str,
        name: &str,
        description: &str,
        body: &str,
        source_mtime: i64,
    ) -> Result<(), GraphError> {
        dispatch!(
            self,
            GraphWrite::upsert_memory(scope, file, name, description, body, source_mtime)
        )
    }

    /// Bring the supersession ordering key up to date for the whole store. Call once,
    /// before syncing any memory.
    pub async fn set_native_memory_mtimes(
        &self,
        scope: &GraphScope,
        memories: &[(String, i64)],
    ) -> Result<(), GraphError> {
        dispatch!(self, GraphWrite::set_memory_mtimes(scope, memories))
    }

    pub async fn native_memory_is_current(
        &self,
        scope: &GraphScope,
        file: &str,
        sha: &str,
        space: &str,
    ) -> Result<bool, GraphError> {
        dispatch!(self, GraphWrite::memory_is_current(scope, file, sha, space))
    }

    pub async fn replace_native_facts(
        &self,
        scope: &GraphScope,
        file: &str,
        facts: &[String],
    ) -> Result<(), GraphError> {
        dispatch!(self, GraphWrite::replace_facts(scope, file, facts))
    }

    pub async fn replace_native_triples(
        &self,
        scope: &GraphScope,
        file: &str,
        triples: &[NativeTriple],
    ) -> Result<(), GraphError> {
        dispatch!(self, GraphWrite::replace_triples(scope, file, triples))
    }

    pub async fn set_native_fact_embeddings(
        &self,
        scope: &GraphScope,
        file: &str,
        points: &[(&str, Vec<f32>)],
    ) -> Result<(), GraphError> {
        dispatch!(self, GraphWrite::set_fact_embeddings(scope, file, points))
    }

    /// Record that `file` is fully synced. Must be the LAST write of a sync.
    pub async fn mark_native_memory_current(
        &self,
        scope: &GraphScope,
        file: &str,
        sha: &str,
        space: &str,
    ) -> Result<(), GraphError> {
        dispatch!(
            self,
            GraphWrite::mark_memory_current(scope, file, sha, space)
        )
    }

    /// Every memory file the graph holds for a slug.
    pub async fn native_memory_files(&self, scope: &GraphScope) -> Result<Vec<String>, GraphError> {
        match &self.backend {
            Backend::Sqlite(graph) => graph.memory_files(scope),
        }
    }

    /// Remove graph data for memories that are no longer in the store.
    pub async fn prune_missing_memories(
        &self,
        scope: &GraphScope,
        files: &[String],
    ) -> Result<(), GraphError> {
        dispatch!(self, GraphWrite::prune_missing(scope, files))
    }

    /// Files that already hold a commit marker or facts.
    pub async fn native_files(&self, scope: &GraphScope) -> Result<Vec<String>, GraphError> {
        match &self.backend {
            Backend::Sqlite(graph) => graph.native_files(scope),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn scope() -> GraphScope {
        GraphScope::unchecked("t", "s")
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    fn triple(subject: &str, relation: &str, object: &str) -> NativeTriple {
        NativeTriple {
            subject: subject.into(),
            relation: relation.into(),
            object: object.into(),
            confidence: 0.95,
            temporal: "current".into(),
        }
    }

    /// One write-then-read round through the traits, returning what a reader sees.
    async fn through_the_traits<G: GraphRead + GraphWrite + WriterStatus>(
        graph: &G,
    ) -> Result<(Vec<String>, Vec<RecallHit>, bool, usize), GraphError> {
        let scope = scope();
        graph
            .upsert_memory(&scope, "a.md", "gateway dns", "", "unbound local", 1)
            .await?;
        graph
            .replace_facts(&scope, "a.md", &strings(&["o resolver usa unbound"]))
            .await?;
        graph
            .replace_triples(&scope, "a.md", &[triple("unbound", "runs_on", "gateway")])
            .await?;
        graph
            .mark_memory_current(&scope, "a.md", "sha", "space")
            .await?;
        let facts = graph
            .facts_for_tokens(&scope, &strings(&["unbound"]), 5)
            .await?;
        let hits = graph
            .keyword_files(&scope, &strings(&["unbound"]), 5)
            .await?;
        let current = graph
            .memory_is_current(&scope, "a.md", "sha", "space")
            .await?;
        let pending = graph
            .pending_count(&scope, &strings(&["a.md", "b.md"]))
            .await?;
        Ok((facts, hits, current, pending))
    }

    #[tokio::test]
    async fn the_trait_and_the_client_agree() -> TestResult {
        let direct = through_the_traits(&sqlite::SqliteGraph::open_in_memory()?).await?;

        let dir = std::env::temp_dir().join(format!(
            "engram-graph-client-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        let result = async {
            let client = GraphClient::open(&dir.join("graph.db"))?;
            let scope = scope();
            client
                .upsert_native_memory(&scope, "a.md", "gateway dns", "", "unbound local", 1)
                .await?;
            client
                .replace_native_facts(&scope, "a.md", &strings(&["o resolver usa unbound"]))
                .await?;
            client
                .replace_native_triples(&scope, "a.md", &[triple("unbound", "runs_on", "gateway")])
                .await?;
            client
                .mark_native_memory_current(&scope, "a.md", "sha", "space")
                .await?;
            let facts = client
                .native_facts_for_tokens(&scope, &strings(&["unbound"]), 5)
                .await?;
            // The facade tokenises the query; the trait takes tokens.
            let hits = client.native_keyword_files(&scope, "Unbound!", 5).await?;
            let current = client
                .native_memory_is_current(&scope, "a.md", "sha", "space")
                .await?;
            let sqlite = client.sqlite_graph();
            let pending =
                WriterStatus::pending_count(sqlite, &scope, &strings(&["a.md", "b.md"])).await?;
            Ok::<_, GraphError>((facts, hits, current, pending))
        }
        .await;
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(result?, direct);
        assert_eq!(direct.0, vec!["unbound runs_on gateway"]);
        assert_eq!(direct.1.len(), 1);
        assert!(direct.2);
        assert_eq!(direct.3, 1);
        Ok(())
    }

    #[test]
    fn keyword_tokens_keep_words_of_four_characters_or_more() {
        assert_eq!(
            keyword_tokens("O Resolver usa unbound, DNS!"),
            strings(&["resolver", "unbound"])
        );
        assert!(keyword_tokens("a b cde").is_empty());
    }

    #[test]
    fn client_futures_are_send() {
        fn send<T: Send>(_: T) {}
        fn send_sync<T: Send + Sync + Clone + 'static>() {}
        send_sync::<GraphClient>();

        let client = GraphClient::open(std::path::Path::new(":memory:")).expect("open");
        let scope = scope();
        send(client.native_facts_for_tokens(&scope, &[], 1));
        send(client.native_keyword_files(&scope, "", 1));
        send(client.native_semantic_files(&scope, &[], 1));
        send(client.upsert_native_memory(&scope, "f", "n", "d", "b", 1));
        send(client.set_native_memory_mtimes(&scope, &[]));
        send(client.native_memory_is_current(&scope, "f", "s", "p"));
        send(client.replace_native_facts(&scope, "f", &[]));
        send(client.replace_native_triples(&scope, "f", &[]));
        send(client.set_native_fact_embeddings(&scope, "f", &[]));
        send(client.mark_native_memory_current(&scope, "f", "s", "p"));
        send(client.prune_missing_memories(&scope, &[]));
        // The provided trait method must be Send too.
        let sqlite = client.sqlite_graph();
        send(WriterStatus::pending_count(sqlite, &scope, &[]));
        send(GraphRead::stats(sqlite, &scope));
    }
}
