//! The contract a graph add-on satisfies.
//!
//! Three traits, split by who calls them:
//!
//! * [`GraphRead`]: what recall and the API ask of a graph. Every method has a
//!   default body that answers [`GraphError::Unsupported`], so a backend implements
//!   only what its capabilities declare.
//! * [`GraphWrite`]: the Rust sync protocol. Every method is required: a backend
//!   implements the whole protocol or not at all.
//! * [`WriterStatus`]: which files the writer has fully committed.
//!
//! All three extend [`GraphBackend`], which carries identity and capabilities.
//! The traits declare `-> impl Future<..> + Send` and implementations write
//! `async fn`; the backend set is closed and compiled in, so there is no `dyn`
//! dispatch ([`crate::GraphClient`] holds a private enum instead).

use std::collections::HashSet;
use std::future::Future;

use engram_tenant::GraphScope;
use serde::Serialize;

use crate::{GraphError, NativeTriple, RecallHit};

pub use engram_addons::{Capability, graph::GraphAddon};

pub type GraphResult<T> = Result<T, GraphError>;

/// Identity and capabilities; the supertrait of the three contract traits.
pub trait GraphBackend: Send + Sync + 'static {
    fn addon(&self) -> GraphAddon;

    fn supports(&self, capability: Capability) -> bool {
        self.addon().supports(capability)
    }
}

fn unsupported<T>(
    backend: &(impl GraphBackend + ?Sized),
    capability: Capability,
) -> GraphResult<T> {
    Err(GraphError::Unsupported {
        addon: backend.addon().name(),
        capability: capability.name(),
    })
}

pub trait GraphRead: GraphBackend {
    /// `Capability::FactLookup`. Live facts about the things these tokens name. The
    /// matching rule is the backend's own; the caller passes query tokens, never a
    /// query string.
    fn facts_for_tokens(
        &self,
        _scope: &GraphScope,
        _tokens: &[String],
        _limit: usize,
    ) -> impl Future<Output = GraphResult<Vec<String>>> + Send {
        std::future::ready(unsupported(self, Capability::FactLookup))
    }

    /// `Capability::FileRecall`.
    fn keyword_files(
        &self,
        _scope: &GraphScope,
        _tokens: &[String],
        _limit: usize,
    ) -> impl Future<Output = GraphResult<Vec<RecallHit>>> + Send {
        std::future::ready(unsupported(self, Capability::FileRecall))
    }

    /// `Capability::FileRecall`.
    fn semantic_files(
        &self,
        _scope: &GraphScope,
        _vector: &[f32],
        _limit: usize,
    ) -> impl Future<Output = GraphResult<Vec<RecallHit>>> + Send {
        std::future::ready(unsupported(self, Capability::FileRecall))
    }

    /// `Capability::Stats`.
    fn stats(&self, _scope: &GraphScope) -> impl Future<Output = GraphResult<GraphStats>> + Send {
        std::future::ready(unsupported(self, Capability::Stats))
    }

    /// `Capability::Neighbors`. Live relationships of the entity with this name
    /// (case-insensitive, exact).
    fn neighbors(
        &self,
        _scope: &GraphScope,
        _entity: &str,
        _limit: usize,
    ) -> impl Future<Output = GraphResult<Vec<Neighbor>>> + Send {
        std::future::ready(unsupported(self, Capability::Neighbors))
    }

    /// `Capability::Evidence`. For each file the graph knows of this store, how far
    /// it got (see [`EvidenceState`]) and the entity names it holds. A file the graph
    /// has never seen is absent: "unindexed" is the caller's set difference against
    /// the store's own files. Sorted by file name.
    fn evidence(
        &self,
        _scope: &GraphScope,
    ) -> impl Future<Output = GraphResult<Vec<FileEvidence>>> + Send {
        std::future::ready(unsupported(self, Capability::Evidence))
    }
}

/// `Capability::NativeWrite`.
pub trait GraphWrite: GraphBackend {
    /// The writer's freshness check for one file; its `sha` is the Rust freshness
    /// key. A read by effect, but part of the write protocol.
    fn memory_is_current(
        &self,
        scope: &GraphScope,
        file: &str,
        sha: &str,
        space: &str,
    ) -> impl Future<Output = GraphResult<bool>> + Send;

    /// Bring the supersession ordering key up to date for the whole store. Call
    /// once, before syncing any memory.
    fn set_memory_mtimes(
        &self,
        scope: &GraphScope,
        memories: &[(String, i64)],
    ) -> impl Future<Output = GraphResult<()>> + Send;

    /// Opens a sync generation and clears the commit marker.
    fn upsert_memory(
        &self,
        scope: &GraphScope,
        file: &str,
        name: &str,
        description: &str,
        body: &str,
        source_mtime: i64,
    ) -> impl Future<Output = GraphResult<()>> + Send;

    fn replace_facts(
        &self,
        scope: &GraphScope,
        file: &str,
        facts: &[String],
    ) -> impl Future<Output = GraphResult<()>> + Send;

    fn set_fact_embeddings(
        &self,
        scope: &GraphScope,
        file: &str,
        points: &[(&str, Vec<f32>)],
    ) -> impl Future<Output = GraphResult<()>> + Send;

    fn replace_triples(
        &self,
        scope: &GraphScope,
        file: &str,
        triples: &[NativeTriple],
    ) -> impl Future<Output = GraphResult<()>> + Send;

    /// Record that `file` is fully synced. Must be the LAST write of a sync.
    fn mark_memory_current(
        &self,
        scope: &GraphScope,
        file: &str,
        sha: &str,
        space: &str,
    ) -> impl Future<Output = GraphResult<()>> + Send;

    /// Remove graph data for memories that are no longer in the store.
    fn prune_missing(
        &self,
        scope: &GraphScope,
        files: &[String],
    ) -> impl Future<Output = GraphResult<()>> + Send;
}

/// `Capability::WriterStatus`.
pub trait WriterStatus: GraphBackend {
    /// Files the writer has fully committed for this store.
    fn synced_files(
        &self,
        scope: &GraphScope,
    ) -> impl Future<Output = GraphResult<Vec<SyncedFile>>> + Send;

    /// How many of `present` (the store's file names) are not synced yet. Provided:
    /// a set difference against [`WriterStatus::synced_files`].
    fn pending_count(
        &self,
        scope: &GraphScope,
        present: &[String],
    ) -> impl Future<Output = GraphResult<usize>> + Send {
        async move {
            let synced: HashSet<String> = self
                .synced_files(scope)
                .await?
                .into_iter()
                .map(|synced| synced.file)
                .collect();
            let missing: HashSet<&str> = present
                .iter()
                .map(String::as_str)
                .filter(|file| !synced.contains(*file))
                .collect();
            Ok(missing.len())
        }
    }
}

/// A file the writer has fully committed, and when.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct SyncedFile {
    pub file: String,
    pub synced_at: Option<i64>,
    /// SHA-256 of the file content the writer last inserted, when the writer keeps
    /// one (the Graphiti writer's `sync_state.json`). Absent from the JSON when the
    /// backend has none, so the SQLite shape is unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_sha256: Option<String>,
}

impl SyncedFile {
    pub fn new(file: impl Into<String>, synced_at: Option<i64>) -> Self {
        Self {
            file: file.into(),
            synced_at,
            content_sha256: None,
        }
    }

    pub fn with_content_sha256(mut self, content_sha256: Option<String>) -> Self {
        self.content_sha256 = content_sha256;
        self
    }
}

/// Refuse the reply of an out-of-process add-on that does not carry this engram's
/// contract version for that add-on's kind.
///
/// The reply must be a JSON object with an integer `contract` equal to
/// `addon.descriptor().contract_version`. A bare array (the pre-contract shape) or
/// an object without the field is a script older than this binary, and a different
/// number is a script from another contract; both are
/// [`GraphError::ContractMismatch`] rather than a best-effort parse.
pub fn check_contract(addon: GraphAddon, reply: &serde_json::Value) -> GraphResult<()> {
    let expected = addon.descriptor().contract_version;
    let found = match reply {
        serde_json::Value::Object(object) => match object.get("contract") {
            Some(value) if value.as_u64() == Some(u64::from(expected)) => return Ok(()),
            Some(value) => value.to_string(),
            None => "none".to_string(),
        },
        serde_json::Value::Array(_) => "none (a bare array)".to_string(),
        other => format!("none ({other})"),
    };
    Err(GraphError::ContractMismatch {
        addon: addon.name(),
        expected,
        found,
    })
}

/// How far a file got into the graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceState {
    /// The writer's commit marker is set (SQLite: `sha IS NOT NULL`; Graphiti: the
    /// episode the writer recorded for the file exists in the group).
    Indexed,
    /// The graph holds a row for the file but not the commit marker, or the writer's
    /// state names an episode the group does not have. A sync was interrupted, or
    /// the graph lost data; `graph_maint --reinsert-missing` repairs the second.
    Partial,
}

/// What the graph holds for one file of one store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct FileEvidence {
    pub file: String,
    pub state: EvidenceState,
    /// Entity names in their display case, sorted and distinct.
    pub entities: Vec<String>,
}

impl FileEvidence {
    /// Sorts and de-duplicates `entities` and drops empty names, so every backend
    /// answers in one canonical shape.
    pub fn new(file: impl Into<String>, state: EvidenceState, mut entities: Vec<String>) -> Self {
        entities.retain(|entity| !entity.is_empty());
        entities.sort();
        entities.dedup();
        Self {
            file: file.into(),
            state,
            entities,
        }
    }
}

/// Counts of one store. Serialises to the JSON `/api/graph/stats` returns today.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct GraphStats {
    pub episodes: i64,
    pub entities: i64,
    pub facts: i64,
}

impl GraphStats {
    pub fn new(episodes: i64, entities: i64, facts: i64) -> Self {
        Self {
            episodes,
            entities,
            facts,
        }
    }
}

/// One live relationship of an entity. Serialises to the JSON
/// `/api/graph/neighbors` returns today (`rel`, `other`, `fact`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Neighbor {
    #[serde(rename = "rel")]
    pub relation: String,
    pub other: String,
    pub fact: String,
}

impl Neighbor {
    pub fn new(
        relation: impl Into<String>,
        other: impl Into<String>,
        fact: impl Into<String>,
    ) -> Self {
        Self {
            relation: relation.into(),
            other: other.into(),
            fact: fact.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A backend that declares nothing and implements no read.
    struct Bare;

    impl GraphBackend for Bare {
        fn addon(&self) -> GraphAddon {
            GraphAddon::Neo4j
        }

        // Declares nothing whatever this build contains.
        fn supports(&self, _capability: Capability) -> bool {
            false
        }
    }

    impl GraphRead for Bare {}

    fn scope() -> GraphScope {
        GraphScope::unchecked("t", "s")
    }

    fn refusal<T: std::fmt::Debug>(result: GraphResult<T>) -> (&'static str, &'static str) {
        match result {
            Err(GraphError::Unsupported { addon, capability }) => (addon, capability),
            other => panic!("expected Unsupported, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_backend_with_no_reads_reports_unsupported() {
        let bare = Bare;
        let scope = scope();
        assert_eq!(
            refusal(bare.facts_for_tokens(&scope, &[], 1).await),
            ("neo4j", "fact_lookup")
        );
        assert_eq!(
            refusal(bare.keyword_files(&scope, &[], 1).await),
            ("neo4j", "file_recall")
        );
        assert_eq!(
            refusal(bare.semantic_files(&scope, &[], 1).await),
            ("neo4j", "file_recall")
        );
        assert_eq!(refusal(bare.stats(&scope).await), ("neo4j", "stats"));
        assert_eq!(
            refusal(bare.neighbors(&scope, "x", 1).await),
            ("neo4j", "neighbors")
        );
        assert_eq!(refusal(bare.evidence(&scope).await), ("neo4j", "evidence"));
        assert!(!bare.supports(Capability::FactLookup));
        assert_eq!(
            GraphError::Unsupported {
                addon: "neo4j",
                capability: "stats"
            }
            .to_string(),
            "graph add-on 'neo4j' does not support stats"
        );
    }

    #[test]
    fn a_reply_with_the_contract_version_passes() {
        let reply = serde_json::json!({"records": [], "contract": 1});
        assert!(check_contract(GraphAddon::Graphiti, &reply).is_ok());
        // The version is the kind's, read from the registry row.
        let expected = GraphAddon::Graphiti.descriptor().contract_version;
        let reply = serde_json::json!({"contract": expected});
        assert!(check_contract(GraphAddon::Graphiti, &reply).is_ok());
    }

    #[test]
    fn a_reply_without_the_contract_version_is_refused() {
        let expected = GraphAddon::Graphiti.descriptor().contract_version;
        let refused = |reply: serde_json::Value| match check_contract(GraphAddon::Graphiti, &reply)
        {
            Err(GraphError::ContractMismatch {
                addon,
                expected: wanted,
                found,
            }) => {
                assert_eq!(addon, "graphiti");
                assert_eq!(wanted, expected);
                found
            }
            other => panic!("expected ContractMismatch for {reply}, got {other:?}"),
        };
        assert_eq!(refused(serde_json::json!({"records": []})), "none");
        assert_eq!(
            refused(serde_json::json!([{"file": "a.md"}])),
            "none (a bare array)"
        );
        assert_eq!(refused(serde_json::json!(null)), "none (null)");
        assert_eq!(refused(serde_json::json!({"contract": 2})), "2");
        assert_eq!(refused(serde_json::json!({"contract": "1"})), "\"1\"");
        assert_eq!(refused(serde_json::json!({"contract": 1.5})), "1.5");
        assert_eq!(refused(serde_json::json!({"contract": null})), "null");
        // 2^32 + 1 must not wrap to 1.
        assert_eq!(
            refused(serde_json::json!({"contract": 4294967297u64})),
            "4294967297"
        );
    }

    #[test]
    fn the_mismatch_error_says_how_to_fix_it() {
        let error = check_contract(GraphAddon::Graphiti, &serde_json::json!([])).unwrap_err();
        let text = error.to_string();
        assert!(text.contains("'graphiti'"), "{text}");
        assert!(text.contains("expects 1"), "{text}");
        assert!(text.contains("install.sh"), "{text}");
    }

    #[test]
    fn synced_file_json_omits_an_absent_sha() {
        let plain = SyncedFile::new("a.md", Some(5));
        assert_eq!(
            serde_json::to_value(&plain).unwrap(),
            serde_json::json!({"file": "a.md", "synced_at": 5})
        );
        let stamped = SyncedFile::new("a.md", None).with_content_sha256(Some("ab".into()));
        assert_eq!(
            serde_json::to_value(&stamped).unwrap(),
            serde_json::json!({"file": "a.md", "synced_at": null, "content_sha256": "ab"})
        );
    }

    #[test]
    fn file_evidence_is_canonical_and_serialises_in_snake_case() {
        let evidence = FileEvidence::new(
            "a.md",
            EvidenceState::Partial,
            ["gateway", "", "Traefik", "gateway"]
                .map(String::from)
                .to_vec(),
        );
        assert_eq!(evidence.entities, ["Traefik", "gateway"]);
        assert_eq!(
            serde_json::to_value(&evidence).unwrap(),
            serde_json::json!({"file": "a.md", "state": "partial", "entities": ["Traefik", "gateway"]})
        );
        assert_eq!(
            serde_json::to_value(EvidenceState::Indexed).unwrap(),
            serde_json::json!("indexed")
        );
    }

    #[test]
    fn the_unavailable_error_shows_only_the_hint() {
        assert_eq!(
            GraphError::AddonUnavailable("use sqlite".into()).to_string(),
            "use sqlite"
        );
    }
}
