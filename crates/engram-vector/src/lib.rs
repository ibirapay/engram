//! The vector store: where the embeddings live, for the memory corpus
//! (`engram_memory__<tenant>`) and the wiki chunks (`engram_wiki__<tenant>`).
//!
//! Two stores satisfy one contract ([`contract`]):
//!
//! * [`qdrant::QdrantStore`]: a Qdrant server over HTTP, for a shared or large index.
//! * [`sqlite::SqliteStore`]: an embedded SQLite file per tenant and corpus, brute-force
//!   cosine over f32 BLOBs, for the small stores engram holds (a few hundred memories,
//!   a few thousand wiki chunks) with no service to run.
//!
//! `addons.vector` selects one; callers go through [`VectorStore`], which holds a
//! private enum over the two and forwards to the trait methods, so a call site never
//! names a backend and a third one never reaches a downstream `match`. There is no
//! `dyn` and no `async_trait`: the traits declare `-> impl Future + Send` (as the graph
//! contract does) and the backend set is closed and compiled in.
//!
//! `vector_store.enabled` still decides whether there is a vector leg at all.

pub mod contract;
pub mod qdrant;
pub mod sqlite;

pub use contract::*;
pub use engram_addons::VectorAddon;
pub use qdrant::QdrantStore;
pub use sqlite::SqliteStore;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use thiserror::Error;
use uuid::Uuid;

pub(crate) const POINT_NAMESPACE: Uuid = Uuid::from_u128(0x6f9b7c2e2a4d5e1f9c3a0a1b2c3d4e5f);

#[derive(Debug, Error)]
pub enum VectorError {
    #[error("request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error(
        "collection '{collection}' has dimension {actual:?}; expected {expected}. Rebuild the index before changing embedding spaces"
    )]
    Dimension {
        collection: String,
        expected: u32,
        actual: Option<u64>,
    },
    /// The embedded store's own failure: the file, the schema, a refused open.
    #[error("{0}")]
    Database(String),
    /// A vector or call the store refuses outright (not finite, empty, wrong corpus).
    #[error("{0}")]
    Invalid(String),
    /// The selected vector add-on is not one this binary knows; carries the operator hint
    /// (see [`engram_config::VectorSelection::refusal`]).
    #[error("{0}")]
    AddonUnavailable(String),
}

pub type VectorResult<T> = Result<T, VectorError>;

/// Which corpus a client addresses. The two have different payload shapes —
/// one point per memory file, many chunks per wiki document — and must never
/// share a collection.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Corpus {
    Memory,
    Wiki,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Hit {
    pub file: String,
    pub name: String,
    pub description: String,
    pub score: f64,
}

#[derive(Debug, Serialize)]
pub struct IndexPoint<'a> {
    pub file: &'a str,
    pub name: &'a str,
    pub description: &'a str,
    pub memory_type: &'a str,
    pub slug: &'a str,
    /// The owning tenant, written but never filtered on.
    ///
    /// The collection name IS the tenant boundary (see
    /// [`QdrantClient::for_tenant`]); this field does not enforce it and must
    /// not be mistaken for doing so. It is here so a point can be audited back
    /// to its owner and a misfiled one is detectable — which matters most
    /// during the migration, when points are being moved between collections.
    pub tenant: &'a str,
    pub sha: &'a str,
    /// Which embedding space produced `vector` — see
    /// `Config::embedding_space_id`. Stored so an operator can see at a glance
    /// whether a collection holds vectors from more than one model; freshness is
    /// enforced through `sha`, which the space id is folded into.
    pub space: &'a str,
    pub vector: Vec<f32>,
}

/// One wiki chunk to store. See [`QdrantClient::upsert_chunks`].
#[derive(Debug)]
pub struct WikiPoint<'a> {
    pub tenant: &'a str,
    pub path: &'a str,
    pub title: &'a str,
    /// `Page > Section > Subsection`, flattened for display and filtering.
    pub heading_path: &'a str,
    pub index: usize,
    pub count: usize,
    pub tags: &'a [String],
    /// The chunk's own text, stored so a hit can be shown without reading the
    /// file — recall must work even if the vault is unmounted at that moment.
    pub text: &'a str,
    pub sha: &'a str,
    pub space: &'a str,
    pub source_mtime: i64,
    pub vector: Vec<f32>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct ChunkHit {
    pub path: String,
    pub title: String,
    pub breadcrumb: String,
    pub chunk_index: usize,
    pub text: String,
    pub score: f64,
}

/// Deterministic id for a chunk: tenant, path, chunk index.
///
/// Includes the tenant even though collections are per-tenant, so an id is
/// globally unique and a point copied between collections during a migration
/// cannot collide with a different tenant's chunk.
pub fn wiki_point_id(tenant: &str, path: &str, index: usize) -> Uuid {
    Uuid::new_v5(
        &POINT_NAMESPACE,
        format!("{tenant}::{path}::{index}").as_bytes(),
    )
}

/// Deterministic id for a memory point: slug and file.
///
/// The same id on both stores, so an upsert replaces the memory's point instead of
/// adding a second one, and a delete addresses it without a search.
pub fn memory_point_id(slug: &str, file: &str) -> Uuid {
    Uuid::new_v5(&POINT_NAMESPACE, format!("{slug}::{file}").as_bytes())
}

/// What a search is allowed to see.
///
/// A struct rather than a pair of `Option` arguments. The embedding space is
/// never optional — comparing vectors from two models produces confident
/// nonsense — and the tenant boundary is enforced one level up, by the
/// collection name coming from a `Tenant`. What remains genuinely optional is
/// the slug: `recall.scope_to_slug` lets an operator search every store a
/// tenant owns at once.
#[derive(Clone, Copy, Debug)]
pub struct Scope<'a> {
    pub space: &'a str,
    pub slug: Option<&'a str>,
}

impl<'a> Scope<'a> {
    /// Every store in the current collection, pinned to one embedding space.
    pub fn space(space: &'a str) -> Self {
        Self { space, slug: None }
    }

    /// One store, pinned to one embedding space.
    pub fn slug(space: &'a str, slug: &'a str) -> Self {
        Self {
            space,
            slug: Some(slug),
        }
    }
}

/// The vector store the recall legs and the indexers talk to. Cheap to clone.
///
/// This is the facade callers use; the traits in [`contract`] are what the two stores
/// satisfy. One holder addresses one tenant's one corpus: [`VectorStore::connect`]
/// takes the tenant and the corpus, so reaching another identity's vectors means
/// naming it, never forgetting a filter.
#[derive(Clone)]
pub struct VectorStore {
    backend: Backend,
}

#[derive(Clone)]
enum Backend {
    Qdrant(QdrantStore),
    Sqlite(SqliteStore),
}

macro_rules! dispatch {
    ($store:expr, $trait:ident::$method:ident($($arg:expr),* $(,)?)) => {
        match &$store.backend {
            Backend::Qdrant(store) => $trait::$method(store, $($arg),*).await,
            Backend::Sqlite(store) => $trait::$method(store, $($arg),*).await,
        }
    };
}

impl From<QdrantStore> for VectorStore {
    fn from(store: QdrantStore) -> Self {
        Self {
            backend: Backend::Qdrant(store),
        }
    }
}

impl From<SqliteStore> for VectorStore {
    fn from(store: SqliteStore) -> Self {
        Self {
            backend: Backend::Sqlite(store),
        }
    }
}

impl VectorStore {
    /// The store `addons.vector` selects, addressed at `tenant`'s `corpus`.
    ///
    /// An unknown add-on name is [`VectorError::AddonUnavailable`] carrying the operator
    /// hint; the config itself still loads, so recall keeps answering from its other
    /// legs. Opening is lazy for the SQLite store: no file is created until something
    /// is written, so a recall on a never-indexed install touches nothing.
    pub fn connect(
        config: &engram_config::Config,
        config_path: &Path,
        tenant: &engram_tenant::Tenant,
        corpus: Corpus,
    ) -> VectorResult<Self> {
        Self::connect_selected(
            &config.vector_selection(),
            config,
            config_path,
            tenant,
            corpus,
        )
    }

    /// [`VectorStore::connect`] for an already-resolved selection.
    pub fn connect_selected(
        selection: &engram_config::VectorSelection,
        config: &engram_config::Config,
        config_path: &Path,
        tenant: &engram_tenant::Tenant,
        corpus: Corpus,
    ) -> VectorResult<Self> {
        if let Some(hint) = selection.refusal() {
            return Err(VectorError::AddonUnavailable(hint));
        }
        match &selection.addon {
            Ok(VectorAddon::Qdrant) => Ok(QdrantStore::for_tenant(config, tenant, corpus).into()),
            Ok(VectorAddon::Sqlite) => {
                Ok(SqliteStore::for_tenant(config, config_path, tenant, corpus).into())
            }
            Err(raw) => unreachable!(
                "VectorSelection::refusal refuses the unknown vector add-on '{raw}' before this match"
            ),
        }
    }

    pub fn addon(&self) -> VectorAddon {
        match &self.backend {
            Backend::Qdrant(store) => VectorBackend::addon(store),
            Backend::Sqlite(store) => VectorBackend::addon(store),
        }
    }

    /// Create the store for vectors of `dimension`, or check that an existing one has
    /// it; `recreate` empties it first. A store of another dimension is
    /// [`VectorError::Dimension`], never silently reused.
    pub async fn ensure(&self, dimension: u32, recreate: bool) -> VectorResult<()> {
        dispatch!(self, VectorBackend::ensure(dimension, recreate))
    }

    /// The memory corpus, best first. See [`MemoryVectors::search`].
    pub async fn search(
        &self,
        vector: Vec<f32>,
        limit: usize,
        scope: Scope<'_>,
    ) -> VectorResult<Vec<Hit>> {
        dispatch!(self, MemoryVectors::search(vector, limit, scope))
    }

    pub async fn upsert(&self, point: IndexPoint<'_>) -> VectorResult<()> {
        dispatch!(self, MemoryVectors::upsert(point))
    }

    pub async fn delete(&self, slug: &str, file: &str) -> VectorResult<()> {
        dispatch!(self, MemoryVectors::delete(slug, file))
    }

    pub async fn is_current(&self, slug: &str, file: &str, sha: &str) -> VectorResult<bool> {
        dispatch!(self, MemoryVectors::is_current(slug, file, sha))
    }

    pub async fn files(&self, slug: &str) -> VectorResult<Vec<String>> {
        dispatch!(self, MemoryVectors::files(slug))
    }

    pub async fn count(&self, slug: Option<&str>) -> VectorResult<u64> {
        dispatch!(self, MemoryVectors::count(slug))
    }

    pub async fn upsert_chunks(&self, chunks: &[WikiPoint<'_>]) -> VectorResult<()> {
        dispatch!(self, WikiVectors::upsert_chunks(chunks))
    }

    pub async fn prune_chunks(
        &self,
        tenant: &str,
        path: &str,
        keep_below: usize,
    ) -> VectorResult<()> {
        dispatch!(self, WikiVectors::prune_chunks(tenant, path, keep_below))
    }

    pub async fn wiki_documents(&self, tenant: &str) -> VectorResult<BTreeMap<String, String>> {
        dispatch!(self, WikiVectors::wiki_documents(tenant))
    }

    pub async fn delete_document(&self, tenant: &str, path: &str) -> VectorResult<()> {
        dispatch!(self, WikiVectors::delete_document(tenant, path))
    }

    pub async fn search_chunks(
        &self,
        vector: Vec<f32>,
        limit: usize,
        scope: Scope<'_>,
    ) -> VectorResult<Vec<ChunkHit>> {
        dispatch!(self, WikiVectors::search_chunks(vector, limit, scope))
    }
}
