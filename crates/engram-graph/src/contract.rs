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
}

impl SyncedFile {
    pub fn new(file: impl Into<String>, synced_at: Option<i64>) -> Self {
        Self {
            file: file.into(),
            synced_at,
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
    fn the_unavailable_error_shows_only_the_hint() {
        assert_eq!(
            GraphError::AddonUnavailable("use sqlite".into()).to_string(),
            "use sqlite"
        );
    }
}
