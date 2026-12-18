//! The contract a vector add-on satisfies.
//!
//! * [`VectorBackend`]: identity and the store's lifecycle (`ensure`).
//! * [`MemoryVectors`]: the memory corpus, one point per memory file.
//! * [`WikiVectors`]: the wiki corpus, N chunks per document.
//!
//! A store is addressed at ONE tenant's ONE corpus (see [`crate::VectorStore::connect`]):
//! the tenant boundary is the collection (Qdrant) or the file (SQLite), which is why no
//! method here takes a tenant to filter by except the wiki's, where it is stored in the
//! chunk id and payload for audit and for the document index.
//!
//! The traits declare `-> impl Future<..> + Send` and implementations write `async fn`;
//! the backend set is closed and compiled in, so there is no `dyn` dispatch.

use std::collections::BTreeMap;
use std::future::Future;

pub use engram_addons::VectorAddon;

use crate::{ChunkHit, Hit, IndexPoint, Scope, VectorResult, WikiPoint};

/// Identity and lifecycle; the supertrait of the two corpus traits.
pub trait VectorBackend: Send + Sync + 'static {
    fn addon(&self) -> VectorAddon;

    /// Create the store for vectors of `dimension`, or verify an existing one has it.
    /// `recreate` empties it first (`--rebuild`). A store holding another dimension is
    /// [`crate::VectorError::Dimension`]: switching embedding spaces needs a rebuild.
    fn ensure(
        &self,
        dimension: u32,
        recreate: bool,
    ) -> impl Future<Output = VectorResult<()>> + Send;
}

/// The memory corpus.
pub trait MemoryVectors: VectorBackend {
    /// Cosine search, best first, at most `limit` hits.
    ///
    /// `scope.space` is the active embedding space and is always applied: indexing is
    /// incremental, so after a same-dimension model change the store holds points from
    /// two spaces at once, and scoring across them is confident nonsense. A hit scoring
    /// below the store's cosine floor (`vector_store.recall.threshold`; 0.0 = none) is
    /// not returned. `scope.slug`, when set, restricts the search to one memory store.
    /// A store that was never created holds nothing: empty, not an error.
    fn search(
        &self,
        vector: Vec<f32>,
        limit: usize,
        scope: Scope<'_>,
    ) -> impl Future<Output = VectorResult<Vec<Hit>>> + Send;

    /// Insert or replace the point of `(slug, file)`.
    fn upsert(&self, point: IndexPoint<'_>) -> impl Future<Output = VectorResult<()>> + Send;

    /// Remove the point of `(slug, file)`; absent is fine.
    fn delete(&self, slug: &str, file: &str) -> impl Future<Output = VectorResult<()>> + Send;

    /// Whether `(slug, file)` is indexed with exactly this freshness key.
    fn is_current(
        &self,
        slug: &str,
        file: &str,
        sha: &str,
    ) -> impl Future<Output = VectorResult<bool>> + Send;

    /// The files indexed for `slug`.
    fn files(&self, slug: &str) -> impl Future<Output = VectorResult<Vec<String>>> + Send;

    /// Points in the store, or in one slug.
    fn count(&self, slug: Option<&str>) -> impl Future<Output = VectorResult<u64>> + Send;
}

/// The wiki corpus.
pub trait WikiVectors: VectorBackend {
    /// Insert or replace chunks, keyed by [`crate::wiki_point_id`].
    fn upsert_chunks(
        &self,
        chunks: &[WikiPoint<'_>],
    ) -> impl Future<Output = VectorResult<()>> + Send;

    /// Drop a document's chunks from `keep_below` upwards. Called AFTER the new chunks
    /// are written, never before: the index is then always a superset of the truth.
    fn prune_chunks(
        &self,
        tenant: &str,
        path: &str,
        keep_below: usize,
    ) -> impl Future<Output = VectorResult<()>> + Send;

    /// Every document path present for `tenant`, with the freshness key on its chunks.
    fn wiki_documents(
        &self,
        tenant: &str,
    ) -> impl Future<Output = VectorResult<BTreeMap<String, String>>> + Send;

    /// Remove every chunk of a document.
    fn delete_document(
        &self,
        tenant: &str,
        path: &str,
    ) -> impl Future<Output = VectorResult<()>> + Send {
        self.prune_chunks(tenant, path, 0)
    }

    /// Cosine search over chunks of `scope.space`, best first. A store that was never
    /// created holds nothing: empty, not an error.
    fn search_chunks(
        &self,
        vector: Vec<f32>,
        limit: usize,
        scope: Scope<'_>,
    ) -> impl Future<Output = VectorResult<Vec<ChunkHit>>> + Send;
}
