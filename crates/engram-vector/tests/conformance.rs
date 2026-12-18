//! The vector conformance suite: one set of scenarios, run against every store.
//!
//! * `sqlite::*` runs every scenario against an embedded SQLite file in a scratch
//!   directory, in every build.
//! * `qdrant::*` runs the same scenarios against a real Qdrant named by
//!   `ENGRAM_TEST_QDRANT_URL` (`ENGRAM_TEST_QDRANT_API_KEY` when it needs one), as a CI job
//!   with a Qdrant service container can provide. With the variable unset each test prints
//!   `skip` and passes, so a plain `cargo test` needs no server. Every test writes under its
//!   own collections (`conf-<test>-<pid>-...`) and deletes them afterwards, so a server can
//!   be shared by concurrent runs; never point it at one that holds data you need.
//!
//! The scenarios go through [`VectorStore`], the holder callers use, so they cover the
//! dispatch as well as the two implementations.
//!
//! Only behaviour both stores promise is asserted here: a search on a store that was never
//! created answers empty on SQLite and is an HTTP 404 on Qdrant (the memory path), so that
//! lives in the SQLite-only module at the bottom with the rest of what is the embedded
//! store's own (its file, its schema, its guards, its latency).

use engram_vector::{
    ChunkHit, Corpus, IndexPoint, QdrantStore, Scope, SqliteStore, VectorAddon, VectorError,
    VectorStore, WikiPoint,
};
use std::path::PathBuf;
use std::sync::Mutex;

const DIM: u32 = 4;
const SPACE: &str = "space-a";
const OTHER_SPACE: &str = "space-b";
const TENANT: &str = "conf";

/// A scratch directory, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(test: &str) -> Self {
        let base = {
            let shm = std::path::Path::new("/dev/shm");
            if shm.is_dir() {
                shm.to_path_buf()
            } else {
                std::env::temp_dir()
            }
        };
        let dir = base.join(format!("engram-vector-{test}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

enum Kind {
    Sqlite(Scratch),
    Qdrant {
        url: String,
        api_key: Option<String>,
    },
}

/// Hands each scenario fresh, empty stores.
struct Harness {
    kind: Kind,
    test: String,
    collections: Mutex<Vec<String>>,
}

impl Harness {
    fn sqlite(test: &str) -> Self {
        Self {
            kind: Kind::Sqlite(Scratch::new(test)),
            test: test.to_string(),
            collections: Mutex::new(Vec::new()),
        }
    }

    /// `None` (the test then skips) when no Qdrant is configured.
    fn qdrant(test: &str) -> Option<Self> {
        let url = std::env::var("ENGRAM_TEST_QDRANT_URL")
            .ok()
            .filter(|url| !url.trim().is_empty());
        let Some(url) = url else {
            eprintln!("skip: ENGRAM_TEST_QDRANT_URL is not set");
            return None;
        };
        Some(Self {
            kind: Kind::Qdrant {
                url,
                api_key: std::env::var("ENGRAM_TEST_QDRANT_API_KEY").ok(),
            },
            test: test.to_string(),
            collections: Mutex::new(Vec::new()),
        })
    }

    fn store(&self, label: &str, corpus: Corpus, min_score: f64) -> VectorStore {
        match &self.kind {
            Kind::Sqlite(dir) => SqliteStore::open(
                dir.0.join(format!("{label}.db")),
                format!("{}-{label}", self.test),
                corpus,
            )
            .with_min_score(min_score)
            .into(),
            Kind::Qdrant { url, api_key } => {
                let collection = format!("conf-{}-{}-{label}", self.test, std::process::id());
                self.collections.lock().unwrap().push(collection.clone());
                QdrantStore::with_credentials(url.clone(), collection, api_key.as_deref(), 30)
                    .with_min_score(min_score)
                    .into()
            }
        }
    }

    fn memory(&self) -> VectorStore {
        self.store("memory", Corpus::Memory, 0.0)
    }

    fn wiki(&self) -> VectorStore {
        self.store("wiki", Corpus::Wiki, 0.0)
    }

    /// Delete every Qdrant collection this harness made.
    async fn cleanup(&self) {
        let Kind::Qdrant { url, api_key } = &self.kind else {
            return;
        };
        let client = reqwest::Client::new();
        let collections = self.collections.lock().unwrap().clone();
        for collection in collections {
            let mut request = client.delete(format!(
                "{}/collections/{collection}",
                url.trim_end_matches('/')
            ));
            if let Some(key) = api_key {
                request = request.header("api-key", key);
            }
            let _ = request.send().await;
        }
    }
}

fn point<'a>(
    slug: &'a str,
    file: &'a str,
    sha: &'a str,
    space: &'a str,
    vector: [f32; 4],
) -> IndexPoint<'a> {
    IndexPoint {
        file,
        name: file,
        description: "about the thing",
        memory_type: "reference",
        slug,
        tenant: TENANT,
        sha,
        space,
        vector: vector.to_vec(),
    }
}

/// Cosine against `[1, 0, 0, 0]`: a = 1, b = 0.8, c = 0, d = -1.
const A: [f32; 4] = [1.0, 0.0, 0.0, 0.0];
const B: [f32; 4] = [0.8, 0.6, 0.0, 0.0];
const C: [f32; 4] = [0.0, 1.0, 0.0, 0.0];
const D: [f32; 4] = [-1.0, 0.0, 0.0, 0.0];
const QUERY: [f32; 4] = [1.0, 0.0, 0.0, 0.0];

fn files(hits: &[engram_vector::Hit]) -> Vec<&str> {
    hits.iter().map(|hit| hit.file.as_str()).collect()
}

fn close(left: f64, right: f64) -> bool {
    (left - right).abs() < 1e-4
}

async fn seeded(harness: &Harness) -> VectorStore {
    let store = harness.memory();
    store.ensure(DIM, true).await.unwrap();
    for (file, vector) in [("a.md", A), ("b.md", B), ("c.md", C), ("d.md", D)] {
        store
            .upsert(point("-s", file, "sha", SPACE, vector))
            .await
            .unwrap();
    }
    store
}

// ---- memory scenarios ------------------------------------------------------------

async fn the_store_names_its_add_on(harness: &Harness) {
    let expected = match harness.kind {
        Kind::Sqlite(_) => VectorAddon::Sqlite,
        Kind::Qdrant { .. } => VectorAddon::Qdrant,
    };
    assert_eq!(harness.memory().addon(), expected);
}

async fn search_ranks_by_cosine_and_honours_the_limit(harness: &Harness) {
    let store = seeded(harness).await;
    let hits = store
        .search(QUERY.to_vec(), 10, Scope::space(SPACE))
        .await
        .unwrap();
    assert_eq!(files(&hits), ["a.md", "b.md", "c.md", "d.md"]);
    let expected = [1.0, 0.8, 0.0, -1.0];
    for (hit, want) in hits.iter().zip(expected) {
        assert!(
            close(hit.score, want),
            "{}: {} != {want}",
            hit.file,
            hit.score
        );
    }
    // a hit carries the payload a caller shows
    assert_eq!(hits[0].name, "a.md");
    assert_eq!(hits[0].description, "about the thing");

    let top = store
        .search(QUERY.to_vec(), 2, Scope::space(SPACE))
        .await
        .unwrap();
    assert_eq!(files(&top), ["a.md", "b.md"]);

    // the query's length does not matter, only its direction
    let long = store
        .search(vec![7.0, 0.0, 0.0, 0.0], 1, Scope::space(SPACE))
        .await
        .unwrap();
    assert!(close(long[0].score, 1.0), "{:?}", long[0]);
}

async fn the_slug_and_the_space_scope_a_search(harness: &Harness) {
    let store = harness.memory();
    store.ensure(DIM, true).await.unwrap();
    store
        .upsert(point("-one", "x.md", "s", SPACE, A))
        .await
        .unwrap();
    store
        .upsert(point("-two", "y.md", "s", SPACE, B))
        .await
        .unwrap();
    // the same file name in two stores is two points
    store
        .upsert(point("-two", "x.md", "s", SPACE, C))
        .await
        .unwrap();
    // a point from another embedding space is invisible, however close it is
    store
        .upsert(point("-one", "other-model.md", "s", OTHER_SPACE, A))
        .await
        .unwrap();

    let all = store
        .search(QUERY.to_vec(), 10, Scope::space(SPACE))
        .await
        .unwrap();
    assert_eq!(files(&all), ["x.md", "y.md", "x.md"]);

    let one = store
        .search(QUERY.to_vec(), 10, Scope::slug(SPACE, "-one"))
        .await
        .unwrap();
    assert_eq!(files(&one), ["x.md"]);
    let two = store
        .search(QUERY.to_vec(), 10, Scope::slug(SPACE, "-two"))
        .await
        .unwrap();
    assert_eq!(files(&two), ["y.md", "x.md"]);

    let other = store
        .search(QUERY.to_vec(), 10, Scope::space(OTHER_SPACE))
        .await
        .unwrap();
    assert_eq!(files(&other), ["other-model.md"]);
    let nobody = store
        .search(QUERY.to_vec(), 10, Scope::slug(SPACE, "-three"))
        .await
        .unwrap();
    assert!(nobody.is_empty());
}

async fn the_cosine_floor_drops_weak_hits(harness: &Harness) {
    let store = harness.store("floor", Corpus::Memory, 0.5);
    store.ensure(DIM, true).await.unwrap();
    for (file, vector) in [("a.md", A), ("b.md", B), ("c.md", C), ("d.md", D)] {
        store
            .upsert(point("-s", file, "sha", SPACE, vector))
            .await
            .unwrap();
    }
    let hits = store
        .search(QUERY.to_vec(), 10, Scope::space(SPACE))
        .await
        .unwrap();
    assert_eq!(
        files(&hits),
        ["a.md", "b.md"],
        "c (0.0) and d (-1.0) fall below 0.5"
    );
    // no floor, everything is returned
    let open = seeded(harness).await;
    assert_eq!(
        open.search(QUERY.to_vec(), 10, Scope::space(SPACE))
            .await
            .unwrap()
            .len(),
        4
    );
}

async fn an_upsert_replaces_the_point_of_the_same_file(harness: &Harness) {
    let store = harness.memory();
    store.ensure(DIM, true).await.unwrap();
    store
        .upsert(point("-s", "a.md", "v1", SPACE, C))
        .await
        .unwrap();
    store
        .upsert(point("-s", "a.md", "v2", SPACE, A))
        .await
        .unwrap();
    assert_eq!(store.count(None).await.unwrap(), 1);
    let hits = store
        .search(QUERY.to_vec(), 5, Scope::space(SPACE))
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert!(
        close(hits[0].score, 1.0),
        "the new vector replaced the old: {hits:?}"
    );
    assert!(store.is_current("-s", "a.md", "v2").await.unwrap());
    assert!(!store.is_current("-s", "a.md", "v1").await.unwrap());
}

async fn delete_removes_one_point_and_tolerates_an_absent_one(harness: &Harness) {
    let store = seeded(harness).await;
    store.delete("-s", "b.md").await.unwrap();
    store.delete("-s", "never-existed.md").await.unwrap();
    store.delete("-other", "a.md").await.unwrap();
    assert_eq!(store.count(None).await.unwrap(), 3);
    let hits = store
        .search(QUERY.to_vec(), 10, Scope::space(SPACE))
        .await
        .unwrap();
    assert_eq!(files(&hits), ["a.md", "c.md", "d.md"]);
}

async fn is_current_compares_the_freshness_key(harness: &Harness) {
    let store = harness.memory();
    store.ensure(DIM, true).await.unwrap();
    assert!(
        !store.is_current("-s", "a.md", "sha").await.unwrap(),
        "absent"
    );
    store
        .upsert(point("-s", "a.md", "sha", SPACE, A))
        .await
        .unwrap();
    assert!(store.is_current("-s", "a.md", "sha").await.unwrap());
    assert!(!store.is_current("-s", "a.md", "other").await.unwrap());
    assert!(
        !store.is_current("-other", "a.md", "sha").await.unwrap(),
        "the slug is part of the identity"
    );
}

async fn files_and_count_are_per_slug(harness: &Harness) {
    let store = harness.memory();
    store.ensure(DIM, true).await.unwrap();
    assert_eq!(store.count(None).await.unwrap(), 0);
    assert!(store.files("-one").await.unwrap().is_empty());
    for (slug, file) in [("-one", "b.md"), ("-one", "a.md"), ("-two", "c.md")] {
        store
            .upsert(point(slug, file, "s", SPACE, A))
            .await
            .unwrap();
    }
    assert_eq!(store.count(None).await.unwrap(), 3);
    assert_eq!(store.count(Some("-one")).await.unwrap(), 2);
    assert_eq!(store.count(Some("-nobody")).await.unwrap(), 0);
    let mut one = store.files("-one").await.unwrap();
    one.sort();
    assert_eq!(one, ["a.md", "b.md"]);
    assert_eq!(store.files("-two").await.unwrap(), ["c.md"]);
}

async fn a_store_of_another_dimension_is_refused_until_it_is_rebuilt(harness: &Harness) {
    let store = seeded(harness).await;
    // the same dimension is idempotent and keeps the points
    store.ensure(DIM, false).await.unwrap();
    assert_eq!(store.count(None).await.unwrap(), 4);

    let refused = store.ensure(DIM + 4, false).await.unwrap_err();
    assert!(
        matches!(refused, VectorError::Dimension { expected, .. } if expected == DIM + 4),
        "{refused}"
    );
    assert!(
        refused.to_string().contains("Rebuild the index"),
        "{refused}"
    );
    assert_eq!(
        store.count(None).await.unwrap(),
        4,
        "a refusal changes nothing"
    );

    // a vector of the wrong length is refused too
    assert!(
        store
            .upsert(IndexPoint {
                vector: vec![1.0; 8],
                ..point("-s", "wide.md", "s", SPACE, A)
            })
            .await
            .is_err()
    );
    assert!(
        store
            .search(vec![1.0; 8], 3, Scope::space(SPACE))
            .await
            .is_err()
    );

    // recreate rebuilds at the new dimension, empty
    store.ensure(DIM + 4, true).await.unwrap();
    assert_eq!(store.count(None).await.unwrap(), 0);
    store
        .upsert(IndexPoint {
            vector: vec![1.0; 8],
            ..point("-s", "wide.md", "s", SPACE, A)
        })
        .await
        .unwrap();
    assert_eq!(store.count(None).await.unwrap(), 1);
}

// ---- wiki scenarios --------------------------------------------------------------

fn chunk<'a>(
    path: &'a str,
    index: usize,
    count: usize,
    sha: &'a str,
    space: &'a str,
    vector: [f32; 4],
    tags: &'a [String],
) -> WikiPoint<'a> {
    WikiPoint {
        tenant: TENANT,
        path,
        title: "A page",
        heading_path: "A page > Section",
        index,
        count,
        tags,
        text: "the text of the chunk",
        sha,
        space,
        source_mtime: 1_700_000_000,
        vector: vector.to_vec(),
    }
}

fn chunk_ids(hits: &[ChunkHit]) -> Vec<String> {
    hits.iter()
        .map(|hit| format!("{}#{}", hit.path, hit.chunk_index))
        .collect()
}

async fn the_wiki_chunk_lifecycle(harness: &Harness) {
    let store = harness.wiki();
    store.ensure(DIM, true).await.unwrap();
    assert!(store.wiki_documents(TENANT).await.unwrap().is_empty());
    assert!(
        store
            .search_chunks(QUERY.to_vec(), 5, Scope::space(SPACE))
            .await
            .unwrap()
            .is_empty()
    );

    let tags = vec!["dns".to_string()];
    store
        .upsert_chunks(&[
            chunk("Runbooks/DNS.md", 0, 3, "s1", SPACE, A, &tags),
            chunk("Runbooks/DNS.md", 1, 3, "s1", SPACE, B, &tags),
            chunk("Runbooks/DNS.md", 2, 3, "s1", SPACE, C, &tags),
            chunk("Notes/Other.md", 0, 1, "s2", SPACE, D, &[]),
            chunk("Runbooks/Elsewhere.md", 0, 1, "s9", OTHER_SPACE, A, &[]),
        ])
        .await
        .unwrap();
    store.upsert_chunks(&[]).await.unwrap();

    // the document index: path -> freshness key, for this tenant only
    let documents = store.wiki_documents(TENANT).await.unwrap();
    assert_eq!(documents.len(), 3);
    assert_eq!(documents["Runbooks/DNS.md"], "s1");
    assert_eq!(documents["Notes/Other.md"], "s2");
    assert!(
        store
            .wiki_documents("another-tenant")
            .await
            .unwrap()
            .is_empty()
    );

    // search: ranked, scoped to the space, with the payload a hit is shown by
    let hits = store
        .search_chunks(QUERY.to_vec(), 10, Scope::space(SPACE))
        .await
        .unwrap();
    assert_eq!(
        chunk_ids(&hits),
        [
            "Runbooks/DNS.md#0",
            "Runbooks/DNS.md#1",
            "Runbooks/DNS.md#2",
            "Notes/Other.md#0"
        ]
    );
    assert_eq!(hits[0].title, "A page");
    assert_eq!(hits[0].breadcrumb, "A page > Section");
    assert_eq!(hits[0].text, "the text of the chunk");
    assert!(
        close(hits[0].score, 1.0) && close(hits[1].score, 0.8),
        "{hits:?}"
    );
    let limited = store
        .search_chunks(QUERY.to_vec(), 2, Scope::space(SPACE))
        .await
        .unwrap();
    assert_eq!(limited.len(), 2);
    let other = store
        .search_chunks(QUERY.to_vec(), 10, Scope::space(OTHER_SPACE))
        .await
        .unwrap();
    assert_eq!(chunk_ids(&other), ["Runbooks/Elsewhere.md#0"]);

    // an edit shortens the page: write the new chunks first, trim after
    store
        .upsert_chunks(&[
            chunk("Runbooks/DNS.md", 0, 2, "s3", SPACE, A, &tags),
            chunk("Runbooks/DNS.md", 1, 2, "s3", SPACE, B, &tags),
        ])
        .await
        .unwrap();
    store
        .prune_chunks(TENANT, "Runbooks/DNS.md", 2)
        .await
        .unwrap();
    let hits = store
        .search_chunks(QUERY.to_vec(), 10, Scope::space(SPACE))
        .await
        .unwrap();
    assert_eq!(
        chunk_ids(&hits),
        ["Runbooks/DNS.md#0", "Runbooks/DNS.md#1", "Notes/Other.md#0"],
        "the orphaned tail chunk no longer answers"
    );
    assert_eq!(
        store.wiki_documents(TENANT).await.unwrap()["Runbooks/DNS.md"],
        "s3"
    );

    // a re-upsert of a chunk replaces it instead of duplicating it
    store
        .upsert_chunks(&[chunk("Notes/Other.md", 0, 1, "s4", SPACE, A, &[])])
        .await
        .unwrap();
    let hits = store
        .search_chunks(QUERY.to_vec(), 10, Scope::space(SPACE))
        .await
        .unwrap();
    assert_eq!(hits.len(), 3);
    assert_eq!(
        store.wiki_documents(TENANT).await.unwrap()["Notes/Other.md"],
        "s4"
    );

    // a document leaves the vault
    store
        .delete_document(TENANT, "Notes/Other.md")
        .await
        .unwrap();
    store
        .delete_document(TENANT, "never/indexed.md")
        .await
        .unwrap();
    let documents = store.wiki_documents(TENANT).await.unwrap();
    assert!(!documents.contains_key("Notes/Other.md"));
    assert!(documents.contains_key("Runbooks/DNS.md"));

    // the wrong dimension is refused
    assert!(
        store
            .upsert_chunks(&[WikiPoint {
                vector: vec![1.0; 8],
                ..chunk("Wide.md", 0, 1, "s", SPACE, A, &[])
            }])
            .await
            .is_err()
    );
}

macro_rules! conformance {
    ($($scenario:ident),+ $(,)?) => {
        mod sqlite {
            use super::*;
            $(
                #[tokio::test]
                async fn $scenario() {
                    let harness = Harness::sqlite(stringify!($scenario));
                    super::$scenario(&harness).await;
                    harness.cleanup().await;
                }
            )+
        }

        mod qdrant {
            use super::*;
            $(
                #[tokio::test]
                async fn $scenario() {
                    let Some(harness) = Harness::qdrant(stringify!($scenario)) else {
                        return;
                    };
                    super::$scenario(&harness).await;
                    harness.cleanup().await;
                }
            )+
        }
    };
}

conformance!(
    the_store_names_its_add_on,
    search_ranks_by_cosine_and_honours_the_limit,
    the_slug_and_the_space_scope_a_search,
    the_cosine_floor_drops_weak_hits,
    an_upsert_replaces_the_point_of_the_same_file,
    delete_removes_one_point_and_tolerates_an_absent_one,
    is_current_compares_the_freshness_key,
    files_and_count_are_per_slug,
    a_store_of_another_dimension_is_refused_until_it_is_rebuilt,
    the_wiki_chunk_lifecycle,
);

// ---- what only the embedded store promises --------------------------------------

mod sqlite_only {
    use super::*;
    use rusqlite::Connection;

    fn memory_at(dir: &Scratch, name: &str) -> SqliteStore {
        SqliteStore::open(dir.0.join(name), name, Corpus::Memory)
    }

    /// A recall on a never-indexed install finds nothing and creates nothing: the hook
    /// must not make directories or files just by reading.
    #[tokio::test]
    async fn reading_a_store_that_was_never_created_answers_empty_and_creates_nothing() {
        let dir = Scratch::new("never-created");
        let path = dir.0.join("index").join("vector-x.db");
        let store: VectorStore = SqliteStore::open(&path, "x", Corpus::Memory).into();
        assert!(
            store
                .search(QUERY.to_vec(), 5, Scope::space(SPACE))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.count(None).await.unwrap(), 0);
        assert!(store.files("-s").await.unwrap().is_empty());
        assert!(!store.is_current("-s", "a.md", "sha").await.unwrap());
        store.delete("-s", "a.md").await.unwrap();
        let wiki: VectorStore =
            SqliteStore::open(dir.0.join("index").join("vector-w.db"), "w", Corpus::Wiki).into();
        assert!(wiki.wiki_documents(TENANT).await.unwrap().is_empty());
        assert!(
            wiki.search_chunks(QUERY.to_vec(), 5, Scope::space(SPACE))
                .await
                .unwrap()
                .is_empty()
        );
        wiki.prune_chunks(TENANT, "p.md", 0).await.unwrap();
        assert!(!dir.0.join("index").exists(), "a read created {:?}", dir.0);
    }

    /// The first write creates the directory, the file, the WAL and an explicit version.
    #[tokio::test]
    async fn the_first_write_lays_out_a_versioned_wal_database() {
        let dir = Scratch::new("layout");
        let path = dir.0.join("index").join("vector-m.db");
        let store: VectorStore = SqliteStore::open(&path, "m", Corpus::Memory).into();
        store.ensure(DIM, false).await.unwrap();
        store
            .upsert(point("-s", "a.md", "sha", SPACE, [3.0, 4.0, 0.0, 0.0]))
            .await
            .unwrap();

        let conn = Connection::open(&path).unwrap();
        let version: i64 = conn
            .query_row("SELECT version FROM schema_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, engram_vector::sqlite::SCHEMA_VERSION);
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let meta = |key: &str| -> String {
            conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .unwrap()
        };
        assert_eq!(meta("corpus"), "memory");
        assert_eq!(meta("dim"), "4");

        // vectors are stored normalised, as little-endian f32
        let (dim, space, blob): (i64, String, Vec<u8>) = conn
            .query_row("SELECT dim, space, vector FROM memory_points", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();
        assert_eq!((dim, space.as_str(), blob.len()), (4, SPACE, 16));
        let floats: Vec<f32> = blob
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect();
        assert!((floats[0] - 0.6).abs() < 1e-6 && (floats[1] - 0.8).abs() < 1e-6);

        // the schema itself refuses a BLOB that is not whole f32s of the stored dimension
        let bad = conn.execute(
            "INSERT INTO memory_points (id, slug, file, sha, space, dim, vector, updated_at)
             VALUES ('x', 's', 'f', 'sha', 'sp', 4, x'00', 0)",
            [],
        );
        assert!(bad.is_err(), "a truncated vector was accepted");
    }

    #[tokio::test]
    async fn a_file_written_by_a_newer_engram_is_refused_and_left_alone() {
        let dir = Scratch::new("newer");
        let path = dir.0.join("m.db");
        let store: VectorStore = memory_at(&dir, "m.db").into();
        store.ensure(DIM, false).await.unwrap();
        drop(store);
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE schema_version SET version = 99", [])
            .unwrap();

        let reopened: VectorStore = memory_at(&dir, "m.db").into();
        let refused = reopened.count(None).await.unwrap_err().to_string();
        assert!(refused.contains("schema version 99"), "{refused}");
        assert!(refused.contains("upgrade engram"), "{refused}");
        assert!(reopened.ensure(DIM, true).await.is_err());
        let still: i64 = Connection::open(&path)
            .unwrap()
            .query_row("SELECT version FROM schema_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(still, 99, "the newer file was not touched");
    }

    #[tokio::test]
    async fn a_file_of_the_other_corpus_is_refused() {
        let dir = Scratch::new("corpus");
        let path = dir.0.join("shared.db");
        let memory: VectorStore = SqliteStore::open(&path, "c", Corpus::Memory).into();
        memory.ensure(DIM, false).await.unwrap();
        let wiki: VectorStore = SqliteStore::open(&path, "c", Corpus::Wiki).into();
        let refused = wiki.ensure(DIM, false).await.unwrap_err().to_string();
        assert!(refused.contains("holds the memory corpus"), "{refused}");
        // and a store refuses the other corpus's calls
        assert!(memory.wiki_documents(TENANT).await.is_err());
        assert!(
            wiki.search(QUERY.to_vec(), 1, Scope::space(SPACE))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn writes_need_a_dimension_and_refuse_vectors_that_cannot_be_compared() {
        let dir = Scratch::new("guards");
        let store: VectorStore = memory_at(&dir, "m.db").into();
        // no ensure() yet: nothing to check a vector against
        let early = store
            .upsert(point("-s", "a.md", "s", SPACE, A))
            .await
            .unwrap_err()
            .to_string();
        assert!(early.contains("no dimension yet"), "{early}");

        store.ensure(DIM, false).await.unwrap();
        for (vector, why) in [
            (vec![], "empty"),
            (vec![f32::NAN, 0.0, 0.0, 0.0], "NaN"),
            (vec![f32::INFINITY, 0.0, 0.0, 0.0], "infinity"),
        ] {
            let result = store
                .upsert(IndexPoint {
                    vector,
                    ..point("-s", "a.md", "s", SPACE, A)
                })
                .await;
            assert!(result.is_err(), "{why} was accepted");
        }
        assert_eq!(store.count(None).await.unwrap(), 0);

        // a zero vector is storable and scores 0 against everything
        store
            .upsert(IndexPoint {
                vector: vec![0.0; 4],
                ..point("-s", "zero.md", "s", SPACE, A)
            })
            .await
            .unwrap();
        let hits = store
            .search(QUERY.to_vec(), 5, Scope::space(SPACE))
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].score.abs() < 1e-9);
    }

    /// Same dimension, another model: the old rows are invisible to the new space and are
    /// replaced as the reindex reaches them, so the store never ranks across models.
    #[tokio::test]
    async fn a_model_change_of_the_same_dimension_is_never_ranked_across_spaces() {
        let dir = Scratch::new("spaces");
        let store = memory_at(&dir, "m.db");
        let holder: VectorStore = store.clone().into();
        holder.ensure(DIM, false).await.unwrap();
        holder
            .upsert(point("-s", "a.md", "old", "model-1", A))
            .await
            .unwrap();
        holder
            .upsert(point("-s", "b.md", "old", "model-1", B))
            .await
            .unwrap();
        assert!(
            holder
                .search(QUERY.to_vec(), 5, Scope::space("model-2"))
                .await
                .unwrap()
                .is_empty(),
            "model-1 vectors answered a model-2 query"
        );
        // the reindex reaches a.md first
        holder
            .upsert(point("-s", "a.md", "new", "model-2", C))
            .await
            .unwrap();
        let spaces = store.spaces().unwrap();
        assert_eq!(spaces.get("model-1"), Some(&1));
        assert_eq!(spaces.get("model-2"), Some(&1));
        assert_eq!(
            files(
                &holder
                    .search(vec![0.0, 1.0, 0.0, 0.0], 5, Scope::space("model-2"))
                    .await
                    .unwrap()
            ),
            ["a.md"]
        );
        assert_eq!(store.dimension().unwrap(), Some(DIM));
    }

    /// A tenant's vectors are in their own file: another tenant's store cannot reach them
    /// by any query, and each has its own dimension.
    #[tokio::test]
    async fn each_tenant_has_its_own_file_and_its_own_dimension() {
        let dir = Scratch::new("tenants");
        let work: VectorStore = memory_at(&dir, "vector-engram_memory__work.db").into();
        let home: VectorStore = memory_at(&dir, "vector-engram_memory__home.db").into();
        work.ensure(DIM, false).await.unwrap();
        home.ensure(DIM * 2, false).await.unwrap();
        work.upsert(point("-s", "secret.md", "s", SPACE, A))
            .await
            .unwrap();
        assert_eq!(home.count(None).await.unwrap(), 0);
        assert!(
            home.search(vec![1.0; 8], 5, Scope::space(SPACE))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(work.count(None).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn the_data_survives_a_reopen_and_two_handles_share_the_file() {
        let dir = Scratch::new("reopen");
        let first: VectorStore = memory_at(&dir, "m.db").into();
        first.ensure(DIM, false).await.unwrap();
        first
            .upsert(point("-s", "a.md", "s", SPACE, A))
            .await
            .unwrap();
        // a second process's view: a fresh store over the same file, while the first lives
        let second: VectorStore = memory_at(&dir, "m.db").into();
        assert_eq!(second.count(None).await.unwrap(), 1);
        second
            .upsert(point("-s", "b.md", "s", SPACE, B))
            .await
            .unwrap();
        assert_eq!(first.count(None).await.unwrap(), 2);
        assert_eq!(first.files("-s").await.unwrap(), ["a.md", "b.md"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_writers_do_not_lose_points() {
        let dir = Scratch::new("concurrent");
        let seed: VectorStore = memory_at(&dir, "m.db").into();
        seed.ensure(DIM, false).await.unwrap();
        let mut tasks = Vec::new();
        for worker in 0..4 {
            let store: VectorStore = memory_at(&dir, "m.db").into();
            tasks.push(tokio::spawn(async move {
                for n in 0..25 {
                    let file = format!("w{worker}-{n}.md");
                    store
                        .upsert(point("-s", &file, "s", SPACE, A))
                        .await
                        .unwrap();
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(seed.count(None).await.unwrap(), 100);
    }

    /// Several indexers starting on a store that does not exist yet (the daemon's per-tenant
    /// passes and a save hook's single-file index can) each lay out the schema and `ensure`
    /// the dimension; none may fail, and the file ends up with exactly one of each.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_first_writers_agree_on_one_schema() {
        let dir = Scratch::new("first-writers");
        let mut tasks = Vec::new();
        for worker in 0..6 {
            let store: VectorStore = memory_at(&dir, "m.db").into();
            tasks.push(tokio::spawn(async move {
                store.ensure(DIM, false).await.unwrap();
                store
                    .upsert(point("-s", &format!("w{worker}.md"), "s", SPACE, A))
                    .await
                    .unwrap();
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        let conn = Connection::open(dir.0.join("m.db")).unwrap();
        let versions: i64 = conn
            .query_row("SELECT COUNT(*) FROM schema_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(versions, 1);
        let points: i64 = conn
            .query_row("SELECT COUNT(*) FROM memory_points", [], |row| row.get(0))
            .unwrap();
        assert_eq!(points, 6);
    }

    /// A document interrupted between two writes carries two freshness keys. It must not
    /// pass for fresh on one chunk's word.
    #[tokio::test]
    async fn a_half_written_document_is_never_reported_fresh() {
        let dir = Scratch::new("half");
        let store: VectorStore = SqliteStore::open(dir.0.join("w.db"), "w", Corpus::Wiki).into();
        store.ensure(DIM, false).await.unwrap();
        store
            .upsert_chunks(&[
                chunk("P.md", 0, 2, "new", SPACE, A, &[]),
                chunk("P.md", 1, 2, "old", SPACE, B, &[]),
            ])
            .await
            .unwrap();
        let documents = store.wiki_documents(TENANT).await.unwrap();
        assert_eq!(
            documents["P.md"], "",
            "mixed keys match nothing, so it is re-indexed"
        );
    }

    /// The floor keeps scores AT it, as Qdrant's `score_threshold` does.
    #[tokio::test]
    async fn a_score_exactly_at_the_floor_is_kept() {
        let dir = Scratch::new("boundary");
        let store: VectorStore = memory_at(&dir, "m.db").with_min_score(1.0).into();
        store.ensure(DIM, false).await.unwrap();
        store
            .upsert(point("-s", "a.md", "s", SPACE, A))
            .await
            .unwrap();
        let hits = store
            .search(QUERY.to_vec(), 5, Scope::space(SPACE))
            .await
            .unwrap();
        assert_eq!(files(&hits), ["a.md"]);
    }

    /// Brute force has to be fast where it is meant to be used: 1 000 vectors of 1 024
    /// dimensions answer in well under 20 ms in a release build. The optimised bound is
    /// asserted only when the test is built with optimisations (`cargo test --release`);
    /// a debug build asserts a loose one so the suite stays green and the number is
    /// still printed.
    #[tokio::test]
    async fn a_thousand_vectors_of_1024_dimensions_search_quickly() {
        const N: usize = 1000;
        const WIDE: usize = 1024;
        let dir = Scratch::new("latency");
        let store: VectorStore = memory_at(&dir, "m.db").into();
        store.ensure(WIDE as u32, false).await.unwrap();
        // a deterministic pseudo-random generator: no dependency, no flakiness
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 40) as f32 / (1u64 << 24) as f32 - 0.5
        };
        for n in 0..N {
            let vector: Vec<f32> = (0..WIDE).map(|_| next()).collect();
            store
                .upsert(IndexPoint {
                    file: &format!("m{n}.md"),
                    name: "n",
                    description: "d",
                    memory_type: "t",
                    slug: "-s",
                    tenant: TENANT,
                    sha: "s",
                    space: SPACE,
                    vector,
                })
                .await
                .unwrap();
        }
        let query: Vec<f32> = (0..WIDE).map(|_| next()).collect();
        // warm: the connection, the statement cache and the page cache, as a hook's second
        // query would be; then measure the median of several
        store
            .search(query.clone(), 64, Scope::slug(SPACE, "-s"))
            .await
            .unwrap();
        let mut timings = Vec::new();
        for _ in 0..15 {
            let started = std::time::Instant::now();
            let hits = store
                .search(query.clone(), 64, Scope::slug(SPACE, "-s"))
                .await
                .unwrap();
            timings.push(started.elapsed());
            assert_eq!(hits.len(), 64);
        }
        timings.sort();
        let median = timings[timings.len() / 2];
        eprintln!(
            "vector latency: {N} x {WIDE} dims, top 64: median {median:?} (min {:?}, max {:?}, optimised: {})",
            timings[0],
            timings[timings.len() - 1],
            !cfg!(debug_assertions)
        );
        let bound = if cfg!(debug_assertions) {
            std::time::Duration::from_millis(1500)
        } else {
            std::time::Duration::from_millis(20)
        };
        assert!(median < bound, "median {median:?} >= {bound:?}");
    }
}
