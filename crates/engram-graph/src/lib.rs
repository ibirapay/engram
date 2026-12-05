//! The native graph: facts and triples extracted from the memory store, scoped by
//! tenant and slug, in a local SQLite file (see [`sqlite`]).
//!
//! `graph.backend` used to select between Graphiti (Python, Neo4j) and a Rust writer
//! that put the same data into Neo4j. Both are gone; [`neo4j`] remains only as the
//! read-only source of the one-time copy into SQLite.

pub mod contract;
pub mod copy;
#[cfg(feature = "graphiti")]
pub mod graphiti;
pub mod neo4j;
#[cfg(feature = "neo4j")]
pub mod neo4j_native;
mod rank;
pub mod sqlite;

pub use contract::*;

// The registry's `compiled` flag for the Graphiti add-on must equal the Cargo feature
// this crate was built with. `graphiti` forwards to engram-addons, so the two only
// diverge if someone enables `engram-addons/graphiti` directly
// (`--features engram-addons/graphiti`); that now fails to compile instead of
// reporting an add-on this build does not contain.
const _: () =
    assert!(engram_addons::GraphAddon::Graphiti.is_compiled() == cfg!(feature = "graphiti"));
// The same for the Neo4j add-on and its `neo4j` feature.
const _: () = assert!(engram_addons::GraphAddon::Neo4j.is_compiled() == cfg!(feature = "neo4j"));

use engram_config::{Config, GraphSource};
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
    /// An out-of-process add-on answered with another contract version than this
    /// engram speaks (or none at all). See [`contract::check_contract`].
    #[error(
        "graph add-on '{addon}' replied with contract {found}, but this engram expects \
         {expected}; the add-on's scripts and this binary are out of step, re-run install.sh"
    )]
    ContractMismatch {
        addon: &'static str,
        expected: u32,
        found: String,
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
    #[cfg(feature = "neo4j")]
    Neo4j(neo4j_native::Neo4jGraph),
    #[cfg(feature = "graphiti")]
    Graphiti(graphiti::GraphitiGraph),
}

/// Forward one read method to whichever backend the client holds. The call is
/// path-qualified on purpose: `SqliteGraph` has inherent methods with the same
/// names, and a method-call spelling would resolve to those.
macro_rules! dispatch {
    ($client:expr, $trait:ident::$method:ident($($arg:expr),* $(,)?)) => {
        match &$client.backend {
            Backend::Sqlite(graph) => $trait::$method(graph, $($arg),*).await,
            #[cfg(feature = "neo4j")]
            Backend::Neo4j(graph) => $trait::$method(graph, $($arg),*).await,
            #[cfg(feature = "graphiti")]
            Backend::Graphiti(graph) => $trait::$method(graph, $($arg),*).await,
        }
    };
}

/// [`dispatch!`] for the write protocol. A Graphiti graph is written by its own
/// Python writer, so through this client every write is refused with the same
/// `Unsupported` the capability table promises.
macro_rules! dispatch_write {
    ($client:expr, GraphWrite::$method:ident($($arg:expr),* $(,)?)) => {
        match &$client.backend {
            Backend::Sqlite(graph) => GraphWrite::$method(graph, $($arg),*).await,
            #[cfg(feature = "neo4j")]
            Backend::Neo4j(graph) => GraphWrite::$method(graph, $($arg),*).await,
            #[cfg(feature = "graphiti")]
            Backend::Graphiti(_) => Err(GraphError::Unsupported {
                addon: GraphAddon::Graphiti.name(),
                capability: Capability::NativeWrite.name(),
            }),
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

/// What to tell the operator when the selected graph add-on is not in this build.
///
/// `raw` is the value as the operator wrote it and `source` is where they wrote it.
/// The fix named is the one that works from that source: `ENGRAM_GRAPH_BACKEND` beats
/// `addons.graph`, so under the environment the hint says to unset it (or set it to
/// `sqlite`) rather than offering a config key the variable would override.
///
/// `engram-graph-to-sqlite` copies a native Neo4j graph, so it is advised for Neo4j
/// only. The legacy `native` spelling under `graph.backend` keeps the 1.5.0 migration
/// text byte for byte. A Graphiti selection is never pointed at the copy tool, which
/// would leave an empty SQLite graph beside the Graphiti one.
fn not_built(addon: GraphAddon, raw: &str, source: GraphSource) -> String {
    let named = if raw == addon.name() {
        format!("graph add-on '{raw}'")
    } else {
        format!("graph add-on '{raw}' ({})", addon.name())
    };
    let switch = match source {
        GraphSource::Env => "unset ENGRAM_GRAPH_BACKEND or set it to sqlite",
        _ => "set addons.graph: sqlite",
    };
    match addon {
        GraphAddon::Graphiti => format!(
            "{named} is not built into this engram, so the graph leg is off. The existing \
             Graphiti graph is not read, written or changed. To use the built-in SQLite \
             graph instead (it starts empty), {switch}; to keep Graphiti, rebuild with the \
             `graphiti` feature (install.sh does this when addons.graph selects it)"
        ),
        GraphAddon::Neo4j => match source {
            GraphSource::GraphBackend if addon.descriptor().aliases.contains(&raw) => {
                engram_config::Graph::legacy_message(raw)
            }
            _ => format!(
                "{named} is not built into this engram; to keep it, rebuild with the \
                 `neo4j` feature (install.sh builds it when neo4j is selected), or \
                 copy it once with `engram-graph-to-sqlite`, then {switch}"
            ),
        },
        _ => format!("{named} is not built into this engram; {switch}"),
    }
}

/// Why [`GraphClient::connect`] would refuse this selection, or `None` when it would
/// open the add-on. The one source of the operator hint, shared with
/// `engram-app addons list`.
pub fn selection_refusal(selection: &engram_config::GraphSelection) -> Option<String> {
    match &selection.addon {
        Ok(addon) if addon.is_compiled() => None,
        Ok(addon) => Some(not_built(*addon, &selection.raw, selection.source)),
        Err(raw) => Some(format!(
            "unknown graph add-on '{raw}' (known: {})",
            GraphAddon::ALL.map(GraphAddon::name).join(", ")
        )),
    }
}

/// Lets a test (or a later phase) hold a client over an already-built Graphiti graph
/// without going through the environment-reading [`GraphClient::connect`].
/// The same for a Neo4j graph over an already-made transport.
#[cfg(feature = "neo4j")]
impl From<neo4j_native::Neo4jGraph> for GraphClient {
    fn from(graph: neo4j_native::Neo4jGraph) -> Self {
        Self {
            backend: Backend::Neo4j(graph),
        }
    }
}

#[cfg(feature = "graphiti")]
impl From<graphiti::GraphitiGraph> for GraphClient {
    fn from(graph: graphiti::GraphitiGraph) -> Self {
        Self {
            backend: Backend::Graphiti(graph),
        }
    }
}

impl GraphClient {
    /// A SQLite graph file.
    pub fn open(path: &std::path::Path) -> Result<Self, GraphError> {
        Ok(Self {
            backend: Backend::Sqlite(sqlite::SqliteGraph::open(path)?),
        })
    }

    /// The graph the config selects: `ENGRAM_GRAPH_BACKEND`, then `addons.graph`, then
    /// `graph.backend`, then `sqlite` (see [`Config::graph_selection`]).
    ///
    /// An unknown name, or an add-on this binary was not built with, is
    /// [`GraphError::AddonUnavailable`] carrying the operator hint. The config itself
    /// still loads, so recall keeps answering from its other legs.
    pub fn connect(config: &Config, config_path: &std::path::Path) -> Result<Self, GraphError> {
        Self::connect_selected(&config.graph_selection(), config, config_path)
    }

    /// [`GraphClient::connect`] for an already-resolved selection.
    ///
    /// A caller that resolved the selection to decide something (a capability gate, a
    /// recall mode) connects with that same value instead of reading the environment a
    /// second time; tests need no process environment.
    pub fn connect_selected(
        selection: &engram_config::GraphSelection,
        config: &Config,
        config_path: &std::path::Path,
    ) -> Result<Self, GraphError> {
        if let Some(hint) = selection_refusal(selection) {
            return Err(GraphError::AddonUnavailable(hint));
        }
        // `selection_refusal` is the one source of the operator text and refuses every
        // unknown name, so reaching here means the selection is a known, built add-on.
        match &selection.addon {
            Ok(addon) => Self::open_addon(*addon, config, config_path),
            Err(raw) => unreachable!(
                "selection_refusal refuses the unknown graph add-on '{raw}' before this match"
            ),
        }
    }

    /// Open a specific add-on, whatever the config selects. Private until a caller
    /// needs to choose a source and a target by flag.
    fn open_addon(
        addon: GraphAddon,
        config: &Config,
        config_path: &std::path::Path,
    ) -> Result<Self, GraphError> {
        // `config` is read by the Neo4j and Graphiti arms only.
        #[cfg(not(any(feature = "graphiti", feature = "neo4j")))]
        let _ = config;
        match addon {
            GraphAddon::Sqlite => Self::open(&engram_paths::graph_db_path(config_path)),
            #[cfg(feature = "neo4j")]
            GraphAddon::Neo4j => Ok(Self {
                backend: Backend::Neo4j(neo4j_native::Neo4jGraph::open(config)?),
            }),
            #[cfg(feature = "graphiti")]
            GraphAddon::Graphiti => Ok(Self {
                backend: Backend::Graphiti(graphiti::GraphitiGraph::open(
                    config,
                    &engram_paths::graph_dir(),
                )?),
            }),
            // Every add-on is compiled in a build with every feature, so this arm
            // exists only in the builds where it can be reached.
            #[cfg(not(all(feature = "graphiti", feature = "neo4j")))]
            other => Err(GraphError::AddonUnavailable(not_built(
                other,
                other.name(),
                GraphSource::Default,
            ))),
        }
    }

    pub fn addon(&self) -> GraphAddon {
        match &self.backend {
            Backend::Sqlite(graph) => GraphBackend::addon(graph),
            #[cfg(feature = "neo4j")]
            Backend::Neo4j(graph) => GraphBackend::addon(graph),
            #[cfg(feature = "graphiti")]
            Backend::Graphiti(graph) => GraphBackend::addon(graph),
        }
    }

    pub fn supports(&self, capability: Capability) -> bool {
        self.addon().supports(capability)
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

    /// Episode, entity and fact counts of one scope (`Capability::Stats`).
    pub async fn stats(&self, scope: &GraphScope) -> Result<GraphStats, GraphError> {
        dispatch!(self, GraphRead::stats(scope))
    }

    /// Live relationships of the entity with this name, case-insensitive and exact
    /// (`Capability::Neighbors`).
    pub async fn neighbors(
        &self,
        scope: &GraphScope,
        entity: &str,
        limit: usize,
    ) -> Result<Vec<Neighbor>, GraphError> {
        dispatch!(self, GraphRead::neighbors(scope, entity, limit))
    }

    /// The files the writer has fully committed for this store
    /// (`Capability::WriterStatus`).
    pub async fn synced_files(&self, scope: &GraphScope) -> Result<Vec<SyncedFile>, GraphError> {
        dispatch!(self, WriterStatus::synced_files(scope))
    }

    /// How many of `present` (the store's file names) the writer has not synced yet
    /// (`Capability::WriterStatus`).
    pub async fn pending_count(
        &self,
        scope: &GraphScope,
        present: &[String],
    ) -> Result<usize, GraphError> {
        dispatch!(self, WriterStatus::pending_count(scope, present))
    }

    /// How far each file of each scope got, and the entities it holds
    /// (`Capability::Evidence`): one answer per scope, in the order given.
    ///
    /// SQLite answers each scope on its own. Graphiti groups the scopes by tenant
    /// and sends one statement pair per distinct tenant, however many stores that
    /// tenant owns; the answers are put back in the caller's order.
    pub async fn evidence(
        &self,
        scopes: &[GraphScope],
    ) -> Vec<Result<Vec<FileEvidence>, GraphError>> {
        match &self.backend {
            Backend::Sqlite(graph) => {
                let mut answers = Vec::with_capacity(scopes.len());
                for scope in scopes {
                    answers.push(GraphRead::evidence(graph, scope).await);
                }
                answers
            }
            #[cfg(feature = "neo4j")]
            Backend::Neo4j(graph) => {
                let mut answers = Vec::with_capacity(scopes.len());
                for scope in scopes {
                    answers.push(GraphRead::evidence(graph, scope).await);
                }
                answers
            }
            #[cfg(feature = "graphiti")]
            Backend::Graphiti(graph) => {
                // Positions per tenant, in first-seen order, so each tenant is asked
                // once and its answers land back where the caller put the scopes.
                let mut tenants: Vec<(&str, Vec<usize>)> = Vec::new();
                for (position, scope) in scopes.iter().enumerate() {
                    match tenants
                        .iter_mut()
                        .find(|(tenant, _)| *tenant == scope.tenant())
                    {
                        Some((_, positions)) => positions.push(position),
                        None => tenants.push((scope.tenant(), vec![position])),
                    }
                }
                let mut answers: Vec<Option<Result<Vec<FileEvidence>, GraphError>>> =
                    scopes.iter().map(|_| None).collect();
                for (tenant, positions) in tenants {
                    let slugs: Vec<&str> = positions.iter().map(|at| scopes[*at].slug()).collect();
                    let batch = graph.evidence_for_stores(tenant, &slugs).await;
                    let mut batch = batch.into_iter();
                    for position in positions {
                        answers[position] = Some(batch.next().unwrap_or_else(|| {
                            Err(GraphError::Database(format!(
                                "the graph answered fewer stores than were asked for tenant \
                                 '{tenant}'"
                            )))
                        }));
                    }
                }
                answers
                    .into_iter()
                    .map(|answer| answer.unwrap_or_else(|| Ok(Vec::new())))
                    .collect()
            }
        }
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
        dispatch_write!(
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
        dispatch_write!(self, GraphWrite::set_memory_mtimes(scope, memories))
    }

    pub async fn native_memory_is_current(
        &self,
        scope: &GraphScope,
        file: &str,
        sha: &str,
        space: &str,
    ) -> Result<bool, GraphError> {
        dispatch_write!(self, GraphWrite::memory_is_current(scope, file, sha, space))
    }

    pub async fn replace_native_facts(
        &self,
        scope: &GraphScope,
        file: &str,
        facts: &[String],
    ) -> Result<(), GraphError> {
        dispatch_write!(self, GraphWrite::replace_facts(scope, file, facts))
    }

    pub async fn replace_native_triples(
        &self,
        scope: &GraphScope,
        file: &str,
        triples: &[NativeTriple],
    ) -> Result<(), GraphError> {
        dispatch_write!(self, GraphWrite::replace_triples(scope, file, triples))
    }

    pub async fn set_native_fact_embeddings(
        &self,
        scope: &GraphScope,
        file: &str,
        points: &[(&str, Vec<f32>)],
    ) -> Result<(), GraphError> {
        dispatch_write!(self, GraphWrite::set_fact_embeddings(scope, file, points))
    }

    /// Record that `file` is fully synced. Must be the LAST write of a sync.
    pub async fn mark_native_memory_current(
        &self,
        scope: &GraphScope,
        file: &str,
        sha: &str,
        space: &str,
    ) -> Result<(), GraphError> {
        dispatch_write!(
            self,
            GraphWrite::mark_memory_current(scope, file, sha, space)
        )
    }

    /// Remove graph data for memories that are no longer in the store.
    pub async fn prune_missing_memories(
        &self,
        scope: &GraphScope,
        files: &[String],
    ) -> Result<(), GraphError> {
        dispatch_write!(self, GraphWrite::prune_missing(scope, files))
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
            let pending = client
                .pending_count(&scope, &strings(&["a.md", "b.md"]))
                .await?;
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

    /// The read side of the facade over a SQLite file: every verb answers what the
    /// trait answers, scope by scope, and `evidence` keeps the caller's order.
    #[tokio::test]
    async fn the_facade_reads_stats_neighbors_writer_status_and_evidence() -> TestResult {
        let dir = std::env::temp_dir().join(format!(
            "engram-graph-facade-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        let result = async {
            let client = GraphClient::open(&dir.join("graph.db"))?;
            assert!(client.supports(Capability::Evidence));
            let one = GraphScope::unchecked("t", "one");
            let two = GraphScope::unchecked("t", "two");
            let empty = GraphScope::unchecked("u", "one");
            for (scope, file) in [(&one, "a.md"), (&two, "b.md")] {
                client
                    .upsert_native_memory(scope, file, "n", "", "corpo", 1)
                    .await?;
                client
                    .replace_native_triples(scope, file, &[triple("gateway", "hosts", file)])
                    .await?;
            }
            client
                .mark_native_memory_current(&one, "a.md", "sha", "space")
                .await?;

            assert_eq!(client.stats(&one).await?, GraphStats::new(1, 2, 1));
            assert_eq!(client.stats(&empty).await?, GraphStats::default());
            let neighbors = client.neighbors(&two, "Gateway", 5).await?;
            assert_eq!(
                neighbors,
                vec![Neighbor::new("hosts", "b.md", "gateway hosts b.md")]
            );
            assert!(client.neighbors(&empty, "gateway", 5).await?.is_empty());

            let synced = client.synced_files(&one).await?;
            assert_eq!(
                synced.iter().map(|f| f.file.as_str()).collect::<Vec<_>>(),
                vec!["a.md"]
            );
            assert!(client.synced_files(&two).await?.is_empty());
            let present = strings(&["a.md", "b.md", "c.md"]);
            assert_eq!(client.pending_count(&one, &present).await?, 2);
            assert_eq!(client.pending_count(&two, &present).await?, 3);
            assert_eq!(client.pending_count(&empty, &[]).await?, 0);

            // One answer per scope, in the caller's order, repeats included.
            let answers = client
                .evidence(&[two.clone(), empty.clone(), one.clone(), two.clone()])
                .await;
            assert_eq!(answers.len(), 4);
            let files: Vec<Vec<(String, EvidenceState)>> = answers
                .into_iter()
                .map(|answer| {
                    answer.map(|evidence| {
                        evidence
                            .into_iter()
                            .map(|file| (file.file, file.state))
                            .collect()
                    })
                })
                .collect::<Result<_, _>>()?;
            let partial = vec![("b.md".to_string(), EvidenceState::Partial)];
            assert_eq!(
                files,
                vec![
                    partial.clone(),
                    Vec::new(),
                    vec![("a.md".to_string(), EvidenceState::Indexed)],
                    partial,
                ]
            );
            assert!(client.evidence(&[]).await.is_empty());
            Ok::<_, Box<dyn std::error::Error>>(())
        }
        .await;
        let _ = std::fs::remove_dir_all(&dir);
        result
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
        let sqlite = sqlite::SqliteGraph::open_in_memory().expect("open");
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
        send(client.stats(&scope));
        send(client.neighbors(&scope, "e", 1));
        send(client.synced_files(&scope));
        send(client.pending_count(&scope, &[]));
        send(client.evidence(std::slice::from_ref(&scope)));
        // The provided trait method must be Send too.
        send(WriterStatus::pending_count(&sqlite, &scope, &[]));
        send(GraphRead::stats(&sqlite, &scope));
        send(GraphRead::evidence(&sqlite, &scope));
    }

    /// A config file with `yaml` in a fresh directory: `(dir, config path, config)`.
    fn config_in_tempdir(
        yaml: &str,
    ) -> Result<(std::path::PathBuf, std::path::PathBuf, Config), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!(
            "engram-graph-select-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("engram.yaml");
        std::fs::write(&path, yaml)?;
        let config = Config::load(&path)?;
        Ok((dir, path, config))
    }

    fn refusal(result: Result<GraphClient, GraphError>) -> String {
        match result {
            Err(GraphError::AddonUnavailable(hint)) => hint,
            Err(other) => panic!("expected a refusal, got {other}"),
            Ok(_) => panic!("expected a refusal, got a client"),
        }
    }

    #[test]
    #[cfg(not(feature = "neo4j"))]
    fn an_unbuilt_addon_refuses_with_its_hint() -> TestResult {
        for (yaml, expect, absent) in [
            // The legacy `native` spelling keeps the 1.5.0 migration text.
            (
                "graph: {backend: native}\n",
                "graph.backend: native was removed in 1.5.0. Copy the graph once with \
                 `engram-graph-to-sqlite`, then set graph.backend: sqlite",
                "",
            ),
            // Under `addons.graph` the hint names that key, not `graph.backend`.
            (
                "addons: {graph: native}\n",
                "graph add-on 'native' (neo4j) is not built into this engram; to keep it, \
                 rebuild with the `neo4j` feature (install.sh builds it when neo4j \
                 is selected), or copy it once with `engram-graph-to-sqlite`, then set \
                 addons.graph: sqlite",
                "graph.backend",
            ),
            (
                "addons: {graph: neo4j}\n",
                "graph add-on 'neo4j' is not built into this engram; to keep it, rebuild \
                 with the `neo4j` feature (install.sh builds it when neo4j is \
                 selected), or copy it once with `engram-graph-to-sqlite`, then set \
                 addons.graph: sqlite",
                "graph.backend",
            ),
        ] {
            let (dir, path, config) = config_in_tempdir(yaml)?;
            let hint = refusal(GraphClient::connect_selected(
                &config.graph_selection_from(None),
                &config,
                &path,
            ));
            assert!(hint.contains(expect), "{yaml:?}: {hint:?}");
            assert!(
                absent.is_empty() || !hint.contains(absent),
                "{yaml:?}: {hint:?}"
            );
            assert!(
                !engram_paths::graph_db_path(&path).exists(),
                "a refusal must not create a graph file"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
        // The environment override beats `addons.graph`, so its hints name the
        // variable, never `graph.backend` or an `addons.graph` it would override. This
        // is a deliberate split from the single `Graph::legacy_message` text.
        let (dir, path, config) = config_in_tempdir("graph: {backend: sqlite}\n")?;
        for (env, expect) in [
            (
                "native",
                "graph add-on 'native' (neo4j) is not built into this engram; to keep it, \
                 rebuild with the `neo4j` feature (install.sh builds it when neo4j \
                 is selected), or copy it once with `engram-graph-to-sqlite`, then unset \
                 ENGRAM_GRAPH_BACKEND or set it to sqlite",
            ),
            (
                "neo4j",
                "graph add-on 'neo4j' is not built into this engram; to keep it, rebuild \
                 with the `neo4j` feature (install.sh builds it when neo4j is \
                 selected), or copy it once with `engram-graph-to-sqlite`, then unset \
                 ENGRAM_GRAPH_BACKEND or set it to sqlite",
            ),
        ] {
            let hint = refusal(GraphClient::connect_selected(
                &config.graph_selection_from(Some(env)),
                &config,
                &path,
            ));
            assert_eq!(hint, expect, "ENGRAM_GRAPH_BACKEND={env}");
            assert!(!hint.contains("graph.backend"), "{hint}");
            assert!(!hint.contains("addons.graph"), "{hint}");
            assert!(!engram_paths::graph_db_path(&path).exists());
        }
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    /// The Graphiti hint is the same text whether or not this build has the add-on (it is
    /// what a build without it says), so it is pinned in every build: the graph is left
    /// untouched, the copy tool is never named, and the way to keep Graphiti is a build
    /// with the feature, which `install.sh` does.
    #[test]
    fn the_graphiti_hint_says_how_to_keep_the_graph_and_how_to_get_the_addon() {
        let tail = "to keep Graphiti, rebuild with the `graphiti` feature (install.sh does this \
                    when addons.graph selects it)";
        let hint = not_built(
            GraphAddon::Graphiti,
            "graphiti_compat",
            GraphSource::GraphBackend,
        );
        assert_eq!(
            hint,
            format!(
                "graph add-on 'graphiti_compat' (graphiti) is not built into this engram, so \
                 the graph leg is off. The existing Graphiti graph is not read, written or \
                 changed. To use the built-in SQLite graph instead (it starts empty), set \
                 addons.graph: sqlite; {tail}"
            )
        );
        assert!(!hint.contains("engram-graph-to-sqlite"), "{hint}");
        let env = not_built(GraphAddon::Graphiti, "graphiti", GraphSource::Env);
        assert_eq!(
            env,
            format!(
                "graph add-on 'graphiti' is not built into this engram, so the graph leg is \
                 off. The existing Graphiti graph is not read, written or changed. To use the \
                 built-in SQLite graph instead (it starts empty), unset ENGRAM_GRAPH_BACKEND \
                 or set it to sqlite; {tail}"
            )
        );
    }

    /// Without the feature a Graphiti selection is refused with that hint, from every
    /// source, and the refusal creates nothing.
    #[test]
    #[cfg(not(feature = "graphiti"))]
    fn an_unbuilt_graphiti_refuses_with_its_hint() -> TestResult {
        for (yaml, env, expect, absent) in [
            (
                "graph: {backend: graphiti_compat}\n",
                None,
                "graph add-on 'graphiti_compat' (graphiti) is not built into this engram",
                "engram-graph-to-sqlite",
            ),
            (
                "addons: {graph: graphiti}\n",
                None,
                "graph add-on 'graphiti' is not built into this engram",
                "engram-graph-to-sqlite",
            ),
            // The way out is the config key, and the copy tool is never mentioned.
            (
                "addons: {graph: graphiti}\n",
                None,
                "(it starts empty), set addons.graph: sqlite; to keep Graphiti, rebuild with \
                 the `graphiti` feature",
                "ENGRAM_GRAPH_BACKEND",
            ),
            // Under the environment the hint names the variable.
            (
                "graph: {backend: sqlite}\n",
                Some("graphiti"),
                "unset ENGRAM_GRAPH_BACKEND or set it to sqlite; to keep Graphiti, rebuild with",
                "set addons.graph: sqlite",
            ),
            (
                "graph: {backend: sqlite}\n",
                Some("graphiti_compat"),
                "graph add-on 'graphiti_compat' (graphiti) is not built into this engram",
                "graph.backend",
            ),
        ] {
            let (dir, path, config) = config_in_tempdir(yaml)?;
            let hint = refusal(GraphClient::connect_selected(
                &config.graph_selection_from(env),
                &config,
                &path,
            ));
            assert!(hint.contains(expect), "{yaml:?} {env:?}: {hint:?}");
            assert!(!hint.contains(absent), "{yaml:?} {env:?}: {hint:?}");
            assert!(!engram_paths::graph_db_path(&path).exists());
            let _ = std::fs::remove_dir_all(&dir);
        }
        Ok(())
    }

    /// The twin: with the feature a Graphiti selection is not refused. `connect_selected`
    /// would open it (reading the environment, `NEO4J_*` and `.env`), so only the
    /// refusal predicate is exercised here.
    #[test]
    #[cfg(feature = "graphiti")]
    fn a_built_graphiti_is_not_refused() -> TestResult {
        for (yaml, env) in [
            ("addons: {graph: graphiti}\n", None),
            ("graph: {backend: graphiti_compat}\n", None),
            ("graph: {backend: sqlite}\n", Some("graphiti")),
        ] {
            let (dir, _path, config) = config_in_tempdir(yaml)?;
            let selection = config.graph_selection_from(env);
            assert_eq!(
                selection.addon,
                Ok(GraphAddon::Graphiti),
                "{yaml:?} {env:?}"
            );
            assert_eq!(selection_refusal(&selection), None, "{yaml:?} {env:?}");
            let _ = std::fs::remove_dir_all(&dir);
        }
        Ok(())
    }

    /// With the feature, every spelling of Neo4j opens it: `graph.backend: native`
    /// (a 1.4 config) gets its graph back instead of the 1.5.0 removal text. With no
    /// password anywhere the open fails before any request, naming the setting.
    #[test]
    #[cfg(feature = "neo4j")]
    fn a_built_neo4j_is_not_refused() -> TestResult {
        for (yaml, env) in [
            ("addons: {graph: neo4j}\n", None),
            ("addons: {graph: native}\n", None),
            ("graph: {backend: native}\n", None),
            ("graph: {backend: sqlite}\n", Some("neo4j")),
        ] {
            let (dir, path, config) = config_in_tempdir(yaml)?;
            let selection = config.graph_selection_from(env);
            assert_eq!(selection.addon, Ok(GraphAddon::Neo4j), "{yaml:?} {env:?}");
            assert_eq!(selection_refusal(&selection), None, "{yaml:?} {env:?}");
            let _ = std::fs::remove_dir_all(&dir);
            let _ = path;
        }
        Ok(())
    }

    #[test]
    fn an_unknown_selection_names_the_known_addons() -> TestResult {
        let (dir, path, config) = config_in_tempdir("graph: {backend: sqlite}\n")?;
        let hint = refusal(GraphClient::connect_selected(
            &config.graph_selection_from(Some("memgraph")),
            &config,
            &path,
        ));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            hint,
            "unknown graph add-on 'memgraph' (known: sqlite, neo4j, graphiti)"
        );
        Ok(())
    }

    /// The exact hint for the legacy `native` spelling, no substring matching: it is
    /// byte-identical to `Graph::legacy_message` (and to the 1.5.0 text, kept as a
    /// literal so a change to both sides cannot pass). The `graphiti_compat` twin is
    /// `the_graphiti_hint_says_how_to_keep_the_graph_and_how_to_get_the_addon`.
    #[test]
    #[cfg(not(feature = "neo4j"))]
    fn the_legacy_graph_backend_hints_are_exact() -> TestResult {
        let (dir, path, config) = config_in_tempdir("graph: {backend: native}\n")?;
        let hint = refusal(GraphClient::connect_selected(
            &config.graph_selection_from(None),
            &config,
            &path,
        ));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(hint, engram_config::Graph::legacy_message("native"));
        assert_eq!(
            hint,
            "graph.backend: native was removed in 1.5.0. Copy the graph once with \
             `engram-graph-to-sqlite`, then set graph.backend: sqlite"
        );
        Ok(())
    }

    #[test]
    fn the_default_selection_opens_the_sqlite_graph_next_to_the_config() -> TestResult {
        // No `graph` block at all, and a selection pinned by the (absent) environment.
        let (dir, path, config) = config_in_tempdir("backend: ollama\n")?;
        let client =
            GraphClient::connect_selected(&config.graph_selection_from(None), &config, &path)?;
        assert_eq!(client.addon(), GraphAddon::Sqlite);
        assert!(client.supports(Capability::ScopeSlug));
        assert!(client.supports(Capability::NativeWrite));
        assert!(engram_paths::graph_db_path(&path).exists());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
