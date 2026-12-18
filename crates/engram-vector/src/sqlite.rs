//! The embedded vector store: one SQLite file per tenant and corpus.
//!
//! engram's stores are small (a few hundred memories per store; a wiki vault of a few
//! thousand chunks), so the search is a brute-force cosine over every row in scope:
//! vectors are stored L2-normalised as little-endian f32 BLOBs, so the cosine is a dot
//! product, and the query streams the BLOBs out of the page cache without decoding them
//! into `Vec<f32>`. No ANN index, no extension, no service. The cost is linear in the
//! points in scope (about a millisecond per thousand 1024-dimension vectors in a release
//! build; see the `latency` test) and the design stops being right somewhere past a few
//! tens of thousands of points: that is what the Qdrant store is for.
//!
//! # One file per tenant and corpus
//!
//! `<engram home>/index/vector-<collection>.db` (see [`engram_paths::vector_db_path`]).
//! The collection name is the tenant boundary on Qdrant: reaching another identity's
//! vectors takes *naming* its collection, not forgetting a filter. A file per collection
//! keeps that property physical (a tenant's vectors cannot be selected by a bad WHERE),
//! gives each store its own dimension guard (tenants may be indexed with different
//! models), keeps the memory and wiki corpora out of one another's way (different
//! shapes, different writers), and makes "forget this tenant's index" a `rm`.
//!
//! # Schema
//!
//! `schema_version` holds one row, the version this file's tables were laid out at
//! ([`SCHEMA_VERSION`]); a file written by a NEWER engram is refused rather than
//! guessed at. `meta` holds `corpus` (`memory` or `wiki`; the other corpus's store
//! refuses the file) and `dim`, the vector dimension, set by the first [`ensure`].
//! Every point row also carries its own `dim` with `CHECK (length(vector) = dim * 4)`,
//! so a row whose BLOB is not whole f32s of the stored dimension cannot exist.
//!
//! # Guards
//!
//! * **Dimension**, like Qdrant's collection size: `ensure` of another dimension is
//!   [`VectorError::Dimension`] unless `recreate`; an upsert or a query of the wrong
//!   length is the same error. Switching embedding models of another dimension is a
//!   rebuild.
//! * **Embedding space**, as on Qdrant: every row stores the `space` that produced it
//!   and every search filters on the active one. Indexing is incremental, so after a
//!   same-dimension model change the store briefly holds two spaces; a search then
//!   returns fewer hits until the reindex finishes (incomplete beats wrongly ranked),
//!   and the space is part of the freshness `sha`, so the next index pass replaces the
//!   old rows.
//! * **Corpus**: a wiki file is not opened as a memory store, and vice versa.
//!
//! # Opening
//!
//! Lazy and read-friendly. Constructing a [`SqliteStore`] touches nothing. A READ on a
//! file that does not exist answers empty (a never-indexed install is "no vectors", and
//! the recall hook must not create directories); the first WRITE creates the file, sets
//! WAL and lays out the schema. WAL with a busy timeout lets the daemon's indexer, a
//! save hook's single-file index and a recall read the same file concurrently.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};

use crate::contract::{MemoryVectors, VectorAddon, VectorBackend, WikiVectors};
use crate::{
    ChunkHit, Corpus, Hit, IndexPoint, Scope, VectorError, VectorResult, WikiPoint,
    memory_point_id, wiki_point_id,
};

/// The layout version of the tables below. Bump when a table changes shape, and add the
/// step that migrates the previous version in [`migrate`].
pub const SCHEMA_VERSION: i64 = 1;

const COMMON_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS schema_version (version INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
";

const MEMORY_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS memory_points (
    id TEXT PRIMARY KEY,
    slug TEXT NOT NULL,
    file TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    description TEXT NOT NULL DEFAULT '',
    memory_type TEXT NOT NULL DEFAULT '',
    tenant TEXT NOT NULL DEFAULT '',
    sha TEXT NOT NULL,
    space TEXT NOT NULL,
    dim INTEGER NOT NULL,
    vector BLOB NOT NULL,
    updated_at INTEGER NOT NULL,
    CHECK (dim > 0 AND length(vector) = dim * 4)
);
CREATE INDEX IF NOT EXISTS memory_points_scope ON memory_points (space, slug);
CREATE INDEX IF NOT EXISTS memory_points_slug ON memory_points (slug, file);
";

const WIKI_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS wiki_chunks (
    id TEXT PRIMARY KEY,
    tenant TEXT NOT NULL,
    path TEXT NOT NULL,
    chunk_index INTEGER NOT NULL,
    chunk_count INTEGER NOT NULL,
    title TEXT NOT NULL DEFAULT '',
    heading_path TEXT NOT NULL DEFAULT '',
    tags TEXT NOT NULL DEFAULT '[]',
    text TEXT NOT NULL DEFAULT '',
    sha TEXT NOT NULL,
    space TEXT NOT NULL,
    source_mtime INTEGER NOT NULL DEFAULT 0,
    dim INTEGER NOT NULL,
    vector BLOB NOT NULL,
    updated_at INTEGER NOT NULL,
    CHECK (dim > 0 AND length(vector) = dim * 4)
);
CREATE INDEX IF NOT EXISTS wiki_chunks_document ON wiki_chunks (tenant, path, chunk_index);
CREATE INDEX IF NOT EXISTS wiki_chunks_space ON wiki_chunks (space);
";

fn db(error: impl std::fmt::Display) -> VectorError {
    VectorError::Database(format!("sqlite vector store: {error}"))
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|age| i64::try_from(age.as_secs()).ok())
        .unwrap_or_default()
}

/// A write transaction that takes the write lock up front. A deferred one that READS first
/// (ensure, the schema check) and writes after can be refused at once with a busy snapshot
/// when another process committed in between, without waiting for the busy timeout.
fn immediate(conn: &mut Connection) -> VectorResult<Transaction<'_>> {
    Transaction::new(conn, TransactionBehavior::Immediate).map_err(db)
}

/// Run blocking SQLite work on tokio's blocking pool. A search can wait on a lock (the
/// busy timeout is seconds); on the runtime thread that wait would stall the prompt
/// hook past its own deadline, which no async timeout can interrupt.
async fn off_thread<T: Send + 'static>(
    work: impl FnOnce() -> VectorResult<T> + Send + 'static,
) -> VectorResult<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| db(format!("the vector search task failed: {error}")))?
}

fn corpus_name(corpus: Corpus) -> &'static str {
    match corpus {
        Corpus::Memory => "memory",
        Corpus::Wiki => "wiki",
    }
}

/// The embedded vector store. Cheap to clone; every clone shares one connection.
#[derive(Clone)]
pub struct SqliteStore {
    inner: Arc<Inner>,
    /// Cosine floor for memory searches (`vector_store.recall.threshold`); 0.0 = none.
    min_score: f64,
    /// `vector_store.recall.wiki_threshold` for wiki chunk searches; `None` = no floor.
    chunk_min_score: Option<f64>,
}

struct Inner {
    path: PathBuf,
    /// The collection name, for messages: the same name Qdrant would hold this under.
    collection: String,
    corpus: Corpus,
    conn: Mutex<Option<Connection>>,
}

impl SqliteStore {
    /// A store over `path`. Touches nothing until it is read or written.
    pub fn open(path: impl Into<PathBuf>, collection: impl Into<String>, corpus: Corpus) -> Self {
        Self {
            inner: Arc::new(Inner {
                path: path.into(),
                collection: collection.into(),
                corpus,
                conn: Mutex::new(None),
            }),
            min_score: 0.0,
            chunk_min_score: None,
        }
    }

    /// The store of one tenant's corpus: the file is named after the collection, so
    /// reaching another identity's vectors requires naming its tenant, as on Qdrant.
    pub fn for_tenant(
        config: &engram_config::Config,
        config_path: &std::path::Path,
        tenant: &engram_tenant::Tenant,
        corpus: Corpus,
    ) -> Self {
        let collection = match corpus {
            Corpus::Memory => tenant.memory_collection(),
            Corpus::Wiki => tenant.wiki_collection(),
        };
        let mut store = Self::open(
            engram_paths::vector_db_path(config_path, collection),
            collection,
            corpus,
        );
        if corpus == Corpus::Memory {
            store.min_score = config.vector_store.recall.threshold.max(0.0);
        } else {
            store.chunk_min_score = config
                .vector_store
                .recall
                .wiki_threshold
                .filter(|value| value.is_finite());
        }
        store
    }

    /// The cosine floor of memory searches. 0.0 = none.
    pub fn with_min_score(mut self, min_score: f64) -> Self {
        self.min_score = min_score.max(0.0);
        self
    }

    pub fn path(&self) -> &std::path::Path {
        &self.inner.path
    }

    /// The vector dimension this store was created for, or `None` when it has not been
    /// created yet.
    pub fn dimension(&self) -> VectorResult<Option<u32>> {
        self.read(|conn| stored_dimension(conn).map(|dim| dim.map(|dim| dim as u32)))
    }

    /// How many points each embedding space holds. More than one space means a reindex
    /// after a model change is in progress.
    pub fn spaces(&self) -> VectorResult<BTreeMap<String, u64>> {
        let table = self.table();
        self.read(|conn| {
            let mut statement = conn
                .prepare(&format!(
                    "SELECT space, COUNT(*) FROM {table} GROUP BY space ORDER BY space"
                ))
                .map_err(db)?;
            let rows = statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })
                .map_err(db)?;
            let mut spaces = BTreeMap::new();
            for row in rows {
                let (space, count) = row.map_err(db)?;
                spaces.insert(space, count.max(0) as u64);
            }
            Ok(spaces)
        })
    }

    fn table(&self) -> &'static str {
        match self.inner.corpus {
            Corpus::Memory => "memory_points",
            Corpus::Wiki => "wiki_chunks",
        }
    }

    fn require(&self, corpus: Corpus) -> VectorResult<()> {
        if self.inner.corpus == corpus {
            return Ok(());
        }
        Err(VectorError::Invalid(format!(
            "collection '{}' holds the {} corpus, not the {} one",
            self.inner.collection,
            corpus_name(self.inner.corpus),
            corpus_name(corpus)
        )))
    }

    fn lock(&self) -> VectorResult<MutexGuard<'_, Option<Connection>>> {
        self.inner
            .conn
            .lock()
            .map_err(|_| db("the connection lock is poisoned"))
    }

    /// Run `f` against the store if it exists; a store that was never created answers
    /// `T::default()` and nothing is created.
    fn read<T: Default>(&self, f: impl FnOnce(&Connection) -> VectorResult<T>) -> VectorResult<T> {
        let mut guard = self.lock()?;
        if guard.is_none() {
            match self.connect(false)? {
                Some(conn) => *guard = Some(conn),
                None => return Ok(T::default()),
            }
        }
        match guard.as_ref() {
            Some(conn) => f(conn),
            None => Ok(T::default()),
        }
    }

    /// [`SqliteStore::read`] for a write that has nothing to do on a store that does not
    /// exist (a delete, a prune): it never creates the file.
    fn write_existing<T: Default>(
        &self,
        f: impl FnOnce(&mut Connection) -> VectorResult<T>,
    ) -> VectorResult<T> {
        let mut guard = self.lock()?;
        if guard.is_none() {
            match self.connect(false)? {
                Some(conn) => *guard = Some(conn),
                None => return Ok(T::default()),
            }
        }
        match guard.as_mut() {
            Some(conn) => f(conn),
            None => Ok(T::default()),
        }
    }

    /// Run `f` against the store, creating the file, the WAL and the schema first.
    fn write<T>(&self, f: impl FnOnce(&mut Connection) -> VectorResult<T>) -> VectorResult<T> {
        let mut guard = self.lock()?;
        if guard.is_none() {
            *guard = self.connect(true)?;
        }
        match guard.as_mut() {
            Some(conn) => f(conn),
            None => Err(db("the store could not be opened")),
        }
    }

    /// Open the file. `create = false` answers `None` for a file that does not exist or
    /// that holds no engram schema yet (an interrupted first write); `create = true`
    /// makes the directory, the file and the schema.
    fn connect(&self, create: bool) -> VectorResult<Option<Connection>> {
        let path = &self.inner.path;
        if !create && !path.exists() {
            return Ok(None);
        }
        if create && let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)
                .map_err(|error| db(format!("cannot create {}: {error}", dir.display())))?;
        }
        let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        if create {
            flags |= OpenFlags::SQLITE_OPEN_CREATE;
        }
        let mut conn = Connection::open_with_flags(path, flags)
            .map_err(|error| db(format!("cannot open {}: {error}", path.display())))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(db)?;
        // WAL: readers (recall) never wait for the indexer. A failure to switch (an
        // unsupported filesystem) leaves the default journal, which still works.
        let _ = conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()));
        let _ = conn.pragma_update(None, "synchronous", "NORMAL");

        let has_schema: bool = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_version'",
                [],
                |_| Ok(true),
            )
            .optional()
            .map_err(db)?
            .unwrap_or(false);
        if !has_schema {
            if !create {
                return Ok(None);
            }
            self.initialise(&mut conn)?;
        } else {
            self.check(&mut conn)?;
        }
        Ok(Some(conn))
    }

    fn initialise(&self, conn: &mut Connection) -> VectorResult<()> {
        let tx = immediate(conn)?;
        tx.execute_batch(COMMON_SCHEMA).map_err(db)?;
        // Another process may have laid the schema out between our check and now.
        let present: i64 = tx
            .query_row("SELECT COUNT(*) FROM schema_version", [], |row| row.get(0))
            .map_err(db)?;
        if present == 0 {
            tx.execute(
                "INSERT INTO schema_version (version) VALUES (?1)",
                [SCHEMA_VERSION],
            )
            .map_err(db)?;
        }
        tx.execute(
            "INSERT OR IGNORE INTO meta (key, value) VALUES ('corpus', ?1)",
            [corpus_name(self.inner.corpus)],
        )
        .map_err(db)?;
        tx.execute_batch(match self.inner.corpus {
            Corpus::Memory => MEMORY_SCHEMA,
            Corpus::Wiki => WIKI_SCHEMA,
        })
        .map_err(db)?;
        tx.commit().map_err(db)?;
        self.check(conn)
    }

    /// Refuse a file this build must not touch: written by a newer engram, or holding
    /// the other corpus.
    fn check(&self, conn: &mut Connection) -> VectorResult<()> {
        let version: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_version", [], |row| {
                row.get::<_, Option<i64>>(0)
            })
            .map_err(db)?
            .unwrap_or(0);
        if version > SCHEMA_VERSION {
            return Err(db(format!(
                "{} has schema version {version}, newer than the {SCHEMA_VERSION} this engram \
                 speaks; upgrade engram, or delete the file and re-index (it is rebuilt from \
                 the markdown)",
                self.inner.path.display()
            )));
        }
        if version < SCHEMA_VERSION {
            migrate(conn, version)?;
        }
        let corpus: Option<String> = conn
            .query_row("SELECT value FROM meta WHERE key = 'corpus'", [], |row| {
                row.get(0)
            })
            .optional()
            .map_err(db)?;
        if let Some(found) = corpus
            && found != corpus_name(self.inner.corpus)
        {
            return Err(VectorError::Invalid(format!(
                "{} holds the {found} corpus, not the {} one",
                self.inner.path.display(),
                corpus_name(self.inner.corpus)
            )));
        }
        Ok(())
    }
}

/// Bring a file written at an older layout up to [`SCHEMA_VERSION`]. Version 1 is the
/// first, so this only stamps a (never released) version 0; the day a table changes
/// shape, the step goes here.
fn migrate(conn: &mut Connection, from: i64) -> VectorResult<()> {
    let tx = immediate(conn)?;
    tx.execute("DELETE FROM schema_version", []).map_err(db)?;
    tx.execute(
        "INSERT INTO schema_version (version) VALUES (?1)",
        [SCHEMA_VERSION],
    )
    .map_err(db)?;
    tx.commit().map_err(db)?;
    let _ = from;
    Ok(())
}

fn stored_dimension(conn: &Connection) -> VectorResult<Option<i64>> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM meta WHERE key = 'dim'", [], |row| {
            row.get(0)
        })
        .optional()
        .map_err(db)?;
    Ok(value.and_then(|value| value.parse().ok()))
}

// ---- vectors -------------------------------------------------------------------------

/// L2-normalise in place. A zero vector stays zero (its cosine with anything is 0).
fn normalise(vector: &mut [f32]) {
    let norm = vector
        .iter()
        .map(|value| f64::from(*value) * f64::from(*value))
        .sum::<f64>()
        .sqrt();
    if norm > 0.0 {
        let scale = (1.0 / norm) as f32;
        vector.iter_mut().for_each(|value| *value *= scale);
    }
}

fn check_finite(vector: &[f32], what: &str) -> VectorResult<()> {
    if vector.is_empty() {
        return Err(VectorError::Invalid(format!("{what}: the vector is empty")));
    }
    if vector.iter().any(|value| !value.is_finite()) {
        return Err(VectorError::Invalid(format!(
            "{what}: the vector holds a NaN or an infinity"
        )));
    }
    Ok(())
}

fn to_blob(vector: &[f32]) -> Vec<u8> {
    let mut blob = Vec::with_capacity(vector.len() * 4);
    for value in vector {
        blob.extend_from_slice(&value.to_le_bytes());
    }
    blob
}

/// The dot product of `query` with a little-endian f32 BLOB of the same length, eight
/// independent lanes so the compiler can vectorise it.
fn dot(query: &[f32], blob: &[u8]) -> f32 {
    debug_assert_eq!(blob.len(), query.len() * 4);
    let (query_blocks, query_rest) = query.as_chunks::<8>();
    let (blob_blocks, blob_rest) = blob.as_chunks::<32>();
    let mut lanes = [0f32; 8];
    for (q, b) in query_blocks.iter().zip(blob_blocks) {
        for lane in 0..8 {
            let at = lane * 4;
            let value = f32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
            lanes[lane] += q[lane] * value;
        }
    }
    let mut total: f32 = lanes.iter().sum();
    let (blob_tail, _) = blob_rest.as_chunks::<4>();
    for (q, b) in query_rest.iter().zip(blob_tail) {
        total += q * f32::from_le_bytes(*b);
    }
    total
}

impl SqliteStore {
    /// The dimension error for a vector of `got` against a store of `stored`.
    fn dimension_error(&self, got: usize, stored: i64) -> VectorError {
        VectorError::Dimension {
            collection: self.inner.collection.clone(),
            expected: got as u32,
            actual: Some(stored.max(0) as u64),
        }
    }

    /// The scored ids of the rows in scope, best first, at most `limit`, none below
    /// `floor`. `query` must already be normalised and of the stored dimension.
    fn rank(
        &self,
        conn: &Connection,
        query: &[f32],
        limit: usize,
        floor: f64,
        scope: Scope<'_>,
    ) -> VectorResult<Vec<(f64, String)>> {
        let table = self.table();
        let sql = match scope.slug {
            Some(_) if self.inner.corpus == Corpus::Memory => {
                format!("SELECT id, vector FROM {table} WHERE space = ?1 AND slug = ?2")
            }
            _ => format!("SELECT id, vector FROM {table} WHERE space = ?1"),
        };
        let mut statement = conn.prepare_cached(&sql).map_err(db)?;
        let mut rows = match scope.slug {
            Some(slug) if self.inner.corpus == Corpus::Memory => {
                statement.query(params![scope.space, slug])
            }
            _ => statement.query(params![scope.space]),
        }
        .map_err(db)?;
        let mut scored: Vec<(f64, String)> = Vec::new();
        while let Some(row) = rows.next().map_err(db)? {
            let blob = row.get_ref(1).map_err(db)?.as_blob().map_err(db)?;
            if blob.len() != query.len() * 4 {
                // The CHECK makes this unreachable for a row written by this code; a
                // hand-edited file is skipped rather than scored against garbage.
                continue;
            }
            let score = f64::from(dot(query, blob)).clamp(-1.0, 1.0);
            // Qdrant's `score_threshold` keeps scores at or above the threshold.
            if score < floor {
                continue;
            }
            scored.push((score, row.get::<_, String>(0).map_err(db)?));
        }
        // Best first; equal scores by id, so a result never depends on row order.
        let order =
            |a: &(f64, String), b: &(f64, String)| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1));
        if scored.len() > limit {
            scored.select_nth_unstable_by(limit - 1, order);
            scored.truncate(limit);
        }
        scored.sort_by(order);
        Ok(scored)
    }

    /// The prepared query vector, or `None` when the store has no dimension yet (so
    /// holds nothing).
    fn prepare_query(
        &self,
        conn: &Connection,
        mut vector: Vec<f32>,
    ) -> VectorResult<Option<Vec<f32>>> {
        let Some(stored) = stored_dimension(conn)? else {
            return Ok(None);
        };
        check_finite(&vector, "query")?;
        if vector.len() as i64 != stored {
            return Err(self.dimension_error(vector.len(), stored));
        }
        normalise(&mut vector);
        Ok(Some(vector))
    }
    /// [`MemoryVectors::search`] on the calling thread. Ranking and the payload lookups
    /// run in ONE read transaction, so a concurrent upsert cannot pair a score from one
    /// embedding with another's payload.
    fn search_blocking(
        &self,
        vector: Vec<f32>,
        limit: usize,
        scope: Scope<'_>,
    ) -> VectorResult<Vec<Hit>> {
        self.read(|conn| {
            let conn = &conn.unchecked_transaction().map_err(db)?;
            let Some(query) = self.prepare_query(conn, vector)? else {
                return Ok(Vec::new());
            };
            // Like Qdrant, no `score_threshold` at all unless a floor is set: a
            // floor of 0.0 means "none", and must not hide negative cosines.
            let floor = if self.min_score > 0.0 {
                self.min_score
            } else {
                f64::NEG_INFINITY
            };
            let ranked = self.rank(conn, &query, limit, floor, scope)?;
            let mut statement = conn
                .prepare_cached("SELECT file, name, description FROM memory_points WHERE id = ?1")
                .map_err(db)?;
            let mut hits = Vec::with_capacity(ranked.len());
            for (score, id) in ranked {
                let hit = statement
                    .query_row([&id], |row| {
                        Ok(Hit {
                            file: row.get(0)?,
                            name: row.get(1)?,
                            description: row.get(2)?,
                            score,
                        })
                    })
                    .optional()
                    .map_err(db)?;
                hits.extend(hit);
            }
            Ok(hits)
        })
    }
}

// ---- the contract --------------------------------------------------------------------

impl VectorBackend for SqliteStore {
    fn addon(&self) -> VectorAddon {
        VectorAddon::Sqlite
    }

    async fn ensure(&self, dimension: u32, recreate: bool) -> VectorResult<()> {
        let table = self.table();
        self.write(|conn| {
            let tx = immediate(conn)?;
            if recreate {
                tx.execute(&format!("DELETE FROM {table}"), [])
                    .map_err(db)?;
                tx.execute("DELETE FROM meta WHERE key = 'dim'", [])
                    .map_err(db)?;
            }
            match stored_dimension(&tx)? {
                Some(stored) if stored == i64::from(dimension) => {}
                Some(stored) => {
                    return Err(VectorError::Dimension {
                        collection: self.inner.collection.clone(),
                        expected: dimension,
                        actual: Some(stored.max(0) as u64),
                    });
                }
                None => {
                    tx.execute(
                        "INSERT INTO meta (key, value) VALUES ('dim', ?1)",
                        [dimension.to_string()],
                    )
                    .map_err(db)?;
                }
            }
            tx.commit().map_err(db)
        })
    }
}

impl MemoryVectors for SqliteStore {
    async fn search(
        &self,
        vector: Vec<f32>,
        limit: usize,
        scope: Scope<'_>,
    ) -> VectorResult<Vec<Hit>> {
        self.require(Corpus::Memory)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let (store, space, slug) = (
            self.clone(),
            scope.space.to_string(),
            scope.slug.map(str::to_string),
        );
        off_thread(move || {
            let scope = Scope {
                space: &space,
                slug: slug.as_deref(),
            };
            store.search_blocking(vector, limit, scope)
        })
        .await
    }
    async fn upsert(&self, point: IndexPoint<'_>) -> VectorResult<()> {
        self.require(Corpus::Memory)?;
        let mut vector = point.vector;
        check_finite(&vector, point.file)?;
        normalise(&mut vector);
        let id = memory_point_id(point.slug, point.file).to_string();
        self.write(|conn| {
            // The dimension is read inside the write transaction, so a concurrent
            // `ensure(.., recreate)` cannot change it between the check and the insert.
            let tx = immediate(conn)?;
            let stored = stored_dimension(&tx)?.ok_or_else(|| {
                VectorError::Invalid(format!(
                    "collection '{}' has no dimension yet; ensure() it before writing",
                    self.inner.collection
                ))
            })?;
            if vector.len() as i64 != stored {
                return Err(self.dimension_error(vector.len(), stored));
            }
            tx.execute(
                "INSERT INTO memory_points
                     (id, slug, file, name, description, memory_type, tenant, sha, space,
                      dim, vector, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT(id) DO UPDATE SET
                     slug = excluded.slug, file = excluded.file, name = excluded.name,
                     description = excluded.description, memory_type = excluded.memory_type,
                     tenant = excluded.tenant, sha = excluded.sha, space = excluded.space,
                     dim = excluded.dim, vector = excluded.vector,
                     updated_at = excluded.updated_at",
                params![
                    id,
                    point.slug,
                    point.file,
                    point.name,
                    point.description,
                    point.memory_type,
                    point.tenant,
                    point.sha,
                    point.space,
                    stored,
                    to_blob(&vector),
                    now()
                ],
            )
            .map_err(db)?;
            tx.commit().map_err(db)
        })
    }

    async fn delete(&self, slug: &str, file: &str) -> VectorResult<()> {
        self.require(Corpus::Memory)?;
        let id = memory_point_id(slug, file).to_string();
        self.write_existing(|conn| {
            conn.execute("DELETE FROM memory_points WHERE id = ?1", [id])
                .map_err(db)?;
            Ok(())
        })
    }

    async fn is_current(&self, slug: &str, file: &str, sha: &str) -> VectorResult<bool> {
        self.require(Corpus::Memory)?;
        let id = memory_point_id(slug, file).to_string();
        self.read(|conn| {
            let stored: Option<String> = conn
                .query_row("SELECT sha FROM memory_points WHERE id = ?1", [id], |row| {
                    row.get(0)
                })
                .optional()
                .map_err(db)?;
            Ok(stored.as_deref() == Some(sha))
        })
    }

    async fn files(&self, slug: &str) -> VectorResult<Vec<String>> {
        self.require(Corpus::Memory)?;
        self.read(|conn| {
            let mut statement = conn
                .prepare_cached("SELECT file FROM memory_points WHERE slug = ?1 ORDER BY file")
                .map_err(db)?;
            let rows = statement
                .query_map([slug], |row| row.get::<_, String>(0))
                .map_err(db)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(db)
        })
    }

    async fn count(&self, slug: Option<&str>) -> VectorResult<u64> {
        self.require(Corpus::Memory)?;
        self.read(|conn| {
            let count: i64 = match slug {
                Some(slug) => conn
                    .query_row(
                        "SELECT COUNT(*) FROM memory_points WHERE slug = ?1",
                        [slug],
                        |row| row.get(0),
                    )
                    .map_err(db)?,
                None => conn
                    .query_row("SELECT COUNT(*) FROM memory_points", [], |row| row.get(0))
                    .map_err(db)?,
            };
            Ok(count.max(0) as u64)
        })
    }
}

impl WikiVectors for SqliteStore {
    async fn upsert_chunks(&self, chunks: &[WikiPoint<'_>]) -> VectorResult<()> {
        self.require(Corpus::Wiki)?;
        if chunks.is_empty() {
            return Ok(());
        }
        let mut prepared = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            let what = format!("{} chunk {}", chunk.path, chunk.index);
            check_finite(&chunk.vector, &what)?;
            let mut vector = chunk.vector.clone();
            normalise(&mut vector);
            prepared.push(vector);
        }
        self.write(|conn| {
            // One transaction, opened before the dimension is read: a document's chunks
            // land together or not at all, and a concurrent `ensure(.., recreate)` cannot
            // change the dimension between the check and the inserts.
            let tx = immediate(conn)?;
            let stored = stored_dimension(&tx)?.ok_or_else(|| {
                VectorError::Invalid(format!(
                    "collection '{}' has no dimension yet; ensure() it before writing",
                    self.inner.collection
                ))
            })?;
            if let Some(bad) = prepared.iter().find(|vector| vector.len() as i64 != stored) {
                return Err(self.dimension_error(bad.len(), stored));
            }
            {
                let mut statement = tx
                    .prepare_cached(
                        "INSERT INTO wiki_chunks
                             (id, tenant, path, chunk_index, chunk_count, title, heading_path,
                              tags, text, sha, space, source_mtime, dim, vector, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
                         ON CONFLICT(id) DO UPDATE SET
                             tenant = excluded.tenant, path = excluded.path,
                             chunk_index = excluded.chunk_index,
                             chunk_count = excluded.chunk_count, title = excluded.title,
                             heading_path = excluded.heading_path, tags = excluded.tags,
                             text = excluded.text, sha = excluded.sha, space = excluded.space,
                             source_mtime = excluded.source_mtime, dim = excluded.dim,
                             vector = excluded.vector, updated_at = excluded.updated_at",
                    )
                    .map_err(db)?;
                for (chunk, vector) in chunks.iter().zip(&prepared) {
                    let tags = serde_json::to_string(chunk.tags).map_err(db)?;
                    statement
                        .execute(params![
                            wiki_point_id(chunk.tenant, chunk.path, chunk.index).to_string(),
                            chunk.tenant,
                            chunk.path,
                            chunk.index as i64,
                            chunk.count as i64,
                            chunk.title,
                            chunk.heading_path,
                            tags,
                            chunk.text,
                            chunk.sha,
                            chunk.space,
                            chunk.source_mtime,
                            stored,
                            to_blob(vector),
                            now()
                        ])
                        .map_err(db)?;
                }
            }
            tx.commit().map_err(db)
        })
    }

    async fn prune_chunks(&self, tenant: &str, path: &str, keep_below: usize) -> VectorResult<()> {
        self.require(Corpus::Wiki)?;
        self.write_existing(|conn| {
            conn.execute(
                "DELETE FROM wiki_chunks WHERE tenant = ?1 AND path = ?2 AND chunk_index >= ?3",
                params![tenant, path, keep_below as i64],
            )
            .map_err(db)?;
            Ok(())
        })
    }

    /// The freshness index. A document whose chunks carry more than one `sha` was
    /// interrupted between two writes; it is reported with an empty sha, which no real
    /// one equals, so the next pass re-indexes it instead of trusting one chunk's word.
    async fn wiki_documents(&self, tenant: &str) -> VectorResult<BTreeMap<String, String>> {
        self.require(Corpus::Wiki)?;
        self.read(|conn| {
            let mut statement = conn
                .prepare_cached(
                    "SELECT path, MIN(sha), MAX(sha) FROM wiki_chunks WHERE tenant = ?1
                     GROUP BY path",
                )
                .map_err(db)?;
            let rows = statement
                .query_map([tenant], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .map_err(db)?;
            let mut documents = BTreeMap::new();
            for row in rows {
                let (path, low, high) = row.map_err(db)?;
                documents.insert(path, if low == high { low } else { String::new() });
            }
            Ok(documents)
        })
    }

    async fn search_chunks(
        &self,
        vector: Vec<f32>,
        limit: usize,
        scope: Scope<'_>,
    ) -> VectorResult<Vec<ChunkHit>> {
        self.require(Corpus::Wiki)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let (store, space, slug) = (
            self.clone(),
            scope.space.to_string(),
            scope.slug.map(str::to_string),
        );
        off_thread(move || {
            let scope = Scope {
                space: &space,
                slug: slug.as_deref(),
            };
            store.search_chunks_blocking(vector, limit, scope)
        })
        .await
    }
}

impl SqliteStore {
    /// [`WikiVectors::search_chunks`] on the calling thread, in one read transaction
    /// (see [`SqliteStore::search_blocking`]).
    fn search_chunks_blocking(
        &self,
        vector: Vec<f32>,
        limit: usize,
        scope: Scope<'_>,
    ) -> VectorResult<Vec<ChunkHit>> {
        self.read(|conn| {
            let conn = &conn.unchecked_transaction().map_err(db)?;
            let Some(query) = self.prepare_query(conn, vector)? else {
                return Ok(Vec::new());
            };
            // `vector_store.recall.wiki_threshold` when set (Qdrant's `score_threshold`
            // keeps scores at or above it); otherwise no floor, as on Qdrant.
            let floor = self.chunk_min_score.unwrap_or(f64::NEG_INFINITY);
            let ranked = self.rank(conn, &query, limit, floor, scope)?;
            let mut statement = conn
                .prepare_cached(
                    "SELECT path, title, heading_path, chunk_index, text
                     FROM wiki_chunks WHERE id = ?1",
                )
                .map_err(db)?;
            let mut hits = Vec::with_capacity(ranked.len());
            for (score, id) in ranked {
                let hit = statement
                    .query_row([&id], |row| {
                        Ok(ChunkHit {
                            path: row.get(0)?,
                            title: row.get(1)?,
                            breadcrumb: row.get(2)?,
                            chunk_index: row.get::<_, i64>(3)?.max(0) as usize,
                            text: row.get(4)?,
                            score,
                        })
                    })
                    .optional()
                    .map_err(db)?;
                hits.extend(hit);
            }
            Ok(hits)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dot_agrees_with_a_plain_loop_for_every_remainder_length() {
        for dim in [1usize, 3, 7, 8, 9, 15, 16, 17, 31, 33, 64, 100] {
            let a: Vec<f32> = (0..dim).map(|i| ((i * 7 + 1) % 13) as f32 / 13.0).collect();
            let b: Vec<f32> = (0..dim)
                .map(|i| ((i * 5 + 3) % 11) as f32 / 11.0 - 0.4)
                .collect();
            let expected: f32 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
            let got = dot(&a, &to_blob(&b));
            assert!(
                (expected - got).abs() < 1e-4,
                "dim {dim}: {expected} vs {got}"
            );
        }
    }

    #[test]
    fn normalise_makes_unit_vectors_and_leaves_zero_alone() {
        let mut v = vec![3.0, 4.0];
        normalise(&mut v);
        assert!((v[0] - 0.6).abs() < 1e-6 && (v[1] - 0.8).abs() < 1e-6);
        let mut zero = vec![0.0; 4];
        normalise(&mut zero);
        assert_eq!(zero, vec![0.0; 4]);
    }

    #[test]
    fn the_blob_is_little_endian_f32() {
        assert_eq!(to_blob(&[1.0]), 1.0f32.to_le_bytes());
        assert_eq!(to_blob(&[1.0, -2.0]).len(), 8);
    }
}
