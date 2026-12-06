//! The Qdrant store: a reqwest client over one collection.
//!
//! Behaviour is the client engram shipped before the vector seam existed, moved
//! unchanged behind [`MemoryVectors`] and [`WikiVectors`]. The collection is the tenant
//! boundary: [`QdrantStore::for_tenant`] names it from a resolved `Tenant`.

use crate::contract::{MemoryVectors, VectorAddon, VectorBackend, WikiVectors};
use crate::{
    ChunkHit, Corpus, Hit, IndexPoint, Scope, VectorError, VectorResult, WikiPoint,
    memory_point_id, wiki_point_id,
};
use reqwest::Client;
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Clone)]
pub struct QdrantStore {
    base_url: String,
    collection: String,
    client: Client,
    /// Cosine floor for searches from this client. 0.0 = no floor. Set from
    /// `vector_store.recall.threshold` by [`QdrantStore::for_tenant`] for the
    /// memory corpus — the Python side honoured that key; the Rust side parsed
    /// it nowhere and injected every weak hit RRF could rank.
    min_score: f64,
    /// `vector_store.recall.wiki_threshold`, for wiki chunk searches only: `None`
    /// sends no `score_threshold` (the pre-2.1 behaviour).
    chunk_score_threshold: Option<f64>,
}

#[derive(Deserialize)]
struct ScrollResponse {
    result: ScrollResult,
}
#[derive(Deserialize)]
struct ScrollResult {
    points: Vec<ScrollPoint>,
    next_page_offset: Option<serde_json::Value>,
}
#[derive(Deserialize)]
struct ScrollPoint {
    payload: Option<Payload>,
}
#[derive(Deserialize)]
struct Response {
    result: Points,
}
#[derive(Deserialize)]
struct Points {
    points: Vec<Point>,
}
#[derive(Deserialize)]
struct Point {
    payload: Option<Payload>,
    score: Option<f64>,
}
#[derive(Deserialize)]
struct Payload {
    file: Option<String>,
    name: Option<String>,
    description: Option<String>,
}

/// The payload filter for a search. Extracted so its shape can be asserted
/// without a live Qdrant.
fn search_filter(scope: Scope<'_>) -> serde_json::Value {
    // The space clause is unconditional: it used to be an Option that the one
    // caller happened to fill in, which is a guarantee resting on a call site
    // rather than on the type.
    let mut must = vec![serde_json::json!({"key": "space", "match": {"value": scope.space}})];
    if let Some(slug) = scope.slug {
        must.push(serde_json::json!({"key": "slug", "match": {"value": slug}}));
    }
    serde_json::json!({"must": must})
}

impl QdrantStore {
    pub fn new(base_url: impl Into<String>, collection: impl Into<String>) -> Self {
        Self::with_credentials(base_url, collection, None, 0)
    }

    /// Build a client addressed at one tenant's collection for one corpus.
    ///
    /// This replaces a `from_config` that read `vector_store.collection`
    /// directly. The collection name now comes from a resolved
    /// [`engram_tenant::Tenant`], which is the whole isolation mechanism:
    /// reaching another identity's vectors requires *naming* its collection,
    /// rather than merely forgetting to add a filter clause. There is
    /// deliberately no constructor that picks a collection on its own.
    ///
    /// `vector_store.api_key` is documented and shipped in `engram.yaml.example`
    /// for Qdrant Cloud; it was not modelled in Rust, so a Cloud deployment got
    /// unauthenticated requests and a 401 with no explanation.
    pub fn for_tenant(
        config: &engram_config::Config,
        tenant: &engram_tenant::Tenant,
        corpus: Corpus,
    ) -> Self {
        let collection = match corpus {
            Corpus::Memory => tenant.memory_collection(),
            Corpus::Wiki => tenant.wiki_collection(),
        };
        let mut client = Self::with_credentials(
            config.vector_store.url.clone(),
            collection.to_string(),
            config.vector_store.api_key.present(),
            config.vector_store.timeout_seconds,
        );
        if corpus == Corpus::Memory {
            client.min_score = config.vector_store.recall.threshold.max(0.0);
        } else {
            client.chunk_score_threshold = config
                .vector_store
                .recall
                .wiki_threshold
                .filter(|value| value.is_finite());
        }
        client
    }

    /// The cosine floor of memory searches (`vector_store.recall.threshold`); 0.0 = none.
    pub fn with_min_score(mut self, min_score: f64) -> Self {
        self.min_score = min_score.max(0.0);
        self
    }

    pub fn with_credentials(
        base_url: impl Into<String>,
        collection: impl Into<String>,
        api_key: Option<&str>,
        timeout_seconds: u64,
    ) -> Self {
        // The key is attached as a default header rather than per request: every
        // method below builds its own request, and one missed call site is an
        // unauthenticated query.
        let mut builder = Client::builder();
        if let Some(key) = api_key.map(str::trim).filter(|key| !key.is_empty()) {
            let mut headers = reqwest::header::HeaderMap::new();
            if let Ok(value) = reqwest::header::HeaderValue::from_str(key) {
                let mut value = value;
                value.set_sensitive(true);
                headers.insert("api-key", value);
            }
            builder = builder.default_headers(headers);
        }
        if timeout_seconds > 0 {
            builder = builder.timeout(std::time::Duration::from_secs(timeout_seconds));
        }
        Self {
            base_url: base_url.into().trim_end_matches('/').into(),
            collection: collection.into(),
            client: builder.build().unwrap_or_else(|_| Client::new()),
            min_score: 0.0,
            chunk_score_threshold: None,
        }
    }

    /// Copy one slug's points into `destination`, unchanged, stamping `tenant`.
    ///
    /// For the tenancy migration. The vectors are carried across verbatim rather
    /// than recomputed: re-embedding 71 points is cheap, but re-embedding is also
    /// how an index silently changes meaning — the source vectors came from
    /// whatever model was configured when they were written, and the point of
    /// the migration is to move them, not to reinterpret them. Their `space`
    /// payload still records which model they belong to, so a later reindex can
    /// tell.
    ///
    /// Idempotent: point ids are a uuid5 of `slug::file`, so re-running upserts
    /// over the same ids instead of duplicating.
    pub async fn migrate_points(
        &self,
        destination: &str,
        slug: &str,
        tenant: &str,
    ) -> VectorResult<u64> {
        let mut moved = 0;
        let mut offset = None;
        loop {
            let mut body = serde_json::json!({
                "limit": 256,
                "with_payload": true,
                "with_vector": true,
                "filter": {"must": [{"key": "slug", "match": {"value": slug}}]},
            });
            if let Some(value) = offset {
                body["offset"] = value;
            }
            let page: serde_json::Value = self
                .client
                .post(format!(
                    "{}/collections/{}/points/scroll",
                    self.base_url, self.collection
                ))
                .json(&body)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let points = page
                .pointer("/result/points")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            if points.is_empty() {
                return Ok(moved);
            }
            let rewritten: Vec<serde_json::Value> = points
                .iter()
                .map(|point| {
                    let mut payload = point
                        .get("payload")
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!({}));
                    payload["tenant"] = serde_json::json!(tenant);
                    serde_json::json!({
                        "id": point.get("id"),
                        "vector": point.get("vector"),
                        "payload": payload,
                    })
                })
                .collect();
            moved += rewritten.len() as u64;
            self.client
                .put(format!(
                    "{}/collections/{}/points?wait=true",
                    self.base_url, destination
                ))
                .json(&serde_json::json!({"points": rewritten}))
                .send()
                .await?
                .error_for_status()?;
            let next = page.pointer("/result/next_page_offset").cloned();
            match next {
                Some(serde_json::Value::Null) | None => return Ok(moved),
                Some(value) => offset = Some(value),
            }
        }
    }
}

impl VectorBackend for QdrantStore {
    fn addon(&self) -> VectorAddon {
        VectorAddon::Qdrant
    }

    async fn ensure(&self, dimension: u32, recreate: bool) -> VectorResult<()> {
        let url = format!("{}/collections/{}", self.base_url, self.collection);
        let response = self.client.get(&url).send().await?;
        if response.status().is_success() && !recreate {
            let body: serde_json::Value = response.json().await?;
            let actual = body
                .pointer("/result/config/params/vectors/size")
                .and_then(serde_json::Value::as_u64);
            if actual == Some(dimension.into()) {
                return Ok(());
            }
            return Err(VectorError::Dimension {
                collection: self.collection.clone(),
                expected: dimension,
                actual,
            });
        }
        if response.status().is_success() && recreate {
            self.client.delete(&url).send().await?.error_for_status()?;
        }
        self.client
            .put(&url)
            .json(&serde_json::json!({"vectors": {"size": dimension, "distance": "Cosine"}}))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }
}

impl MemoryVectors for QdrantStore {
    /// `scope.space` is the active [`engram_config::Config::embedding_space_id`].
    ///
    /// Filtering on it is not optional hygiene. Indexing is incremental, so during
    /// a reindex after a same-dimension model change the collection holds points
    /// from BOTH spaces at once — and vectors from two models are not comparable,
    /// so scoring a new query against old points produces confident nonsense with
    /// nothing to indicate it. Writing the space onto the payload without reading
    /// it back here left exactly that window open. A query returns fewer results
    /// until the reindex finishes, which is the right failure: incomplete beats
    /// wrongly ranked.
    ///
    /// The tenant boundary is NOT enforced here. It is enforced by
    /// [`QdrantStore::for_tenant`], which takes the collection name from a
    /// resolved `Tenant` — so reaching another identity's points requires naming
    /// its collection rather than forgetting a filter clause.
    async fn search(
        &self,
        vector: Vec<f32>,
        limit: usize,
        scope: Scope<'_>,
    ) -> VectorResult<Vec<Hit>> {
        let mut body = serde_json::json!({"query": vector, "limit": limit, "with_payload": true});
        body["filter"] = search_filter(scope);
        if self.min_score > 0.0 {
            // The field is `score_threshold`. `min_score` parses and does
            // nothing — verified against this server (1.20.2) 2026-11-21.
            body["score_threshold"] = serde_json::json!(self.min_score);
        }
        let response = self
            .client
            .post(format!(
                "{}/collections/{}/points/query",
                self.base_url, self.collection
            ))
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json::<Response>()
            .await?;
        Ok(response
            .result
            .points
            .into_iter()
            .filter_map(|point| {
                let payload = point.payload?;
                Some(Hit {
                    file: payload.file?,
                    name: payload.name.unwrap_or_default(),
                    description: payload.description.unwrap_or_default(),
                    score: point.score.unwrap_or_default(),
                })
            })
            .collect())
    }

    async fn upsert(&self, point: IndexPoint<'_>) -> VectorResult<()> {
        let id = memory_point_id(point.slug, point.file);
        self.client
            .put(format!(
                "{}/collections/{}/points",
                self.base_url, self.collection
            ))
            .json(&serde_json::json!({"points": [{
                "id": id.to_string(),
                "vector": point.vector,
                "payload": {
                    "file": point.file,
                    "name": point.name,
                    "description": point.description,
                    "type": point.memory_type,
                    "slug": point.slug,
                    "tenant": point.tenant,
                    "sha": point.sha,
                    "space": point.space,
                }
            }]}))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    async fn delete(&self, slug: &str, file: &str) -> VectorResult<()> {
        let id = memory_point_id(slug, file);
        self.client
            .post(format!(
                "{}/collections/{}/points/delete",
                self.base_url, self.collection
            ))
            .json(&serde_json::json!({"points": [id.to_string()]}))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    async fn is_current(&self, slug: &str, file: &str, sha: &str) -> VectorResult<bool> {
        let id = memory_point_id(slug, file);
        let response = self
            .client
            .get(format!(
                "{}/collections/{}/points/{}",
                self.base_url, self.collection, id
            ))
            .send()
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        let body: serde_json::Value = response.error_for_status()?.json().await?;
        Ok(body
            .pointer("/result/payload/sha")
            .and_then(serde_json::Value::as_str)
            == Some(sha))
    }

    async fn files(&self, slug: &str) -> VectorResult<Vec<String>> {
        let mut files = Vec::new();
        let mut offset = None;
        loop {
            let mut body = serde_json::json!({"limit": 256, "with_payload": true, "with_vector": false, "filter": {"must": [{"key": "slug", "match": {"value": slug}}]}});
            if let Some(value) = offset {
                body["offset"] = value;
            }
            let response = self
                .client
                .post(format!(
                    "{}/collections/{}/points/scroll",
                    self.base_url, self.collection
                ))
                .json(&body)
                .send()
                .await?
                .error_for_status()?
                .json::<ScrollResponse>()
                .await?;
            files.extend(
                response
                    .result
                    .points
                    .into_iter()
                    .filter_map(|point| point.payload.and_then(|payload| payload.file)),
            );
            let next = response.result.next_page_offset;
            if next.is_none() {
                return Ok(files);
            }
            offset = next;
        }
    }

    async fn count(&self, slug: Option<&str>) -> VectorResult<u64> {
        let mut body = serde_json::json!({"exact": true});
        if let Some(slug) = slug {
            body["filter"] =
                serde_json::json!({"must": [{"key": "slug", "match": {"value": slug}}]});
        }
        let response: serde_json::Value = self
            .client
            .post(format!(
                "{}/collections/{}/points/count",
                self.base_url, self.collection
            ))
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(response
            .pointer("/result/count")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0))
    }
}

impl WikiVectors for QdrantStore {
    /// One wiki chunk.
    ///
    /// Separate from [`IndexPoint`] because the two corpora have genuinely
    /// different identities: a memory is one point per file, a wiki document is
    /// N points per file and needs the chunk index in its id and its payload.
    async fn upsert_chunks(&self, chunks: &[WikiPoint<'_>]) -> VectorResult<()> {
        if chunks.is_empty() {
            return Ok(());
        }
        let points: Vec<serde_json::Value> = chunks
            .iter()
            .map(|chunk| {
                serde_json::json!({
                    "id": wiki_point_id(chunk.tenant, chunk.path, chunk.index).to_string(),
                    "vector": chunk.vector,
                    "payload": {
                        "tenant": chunk.tenant,
                        "path": chunk.path,
                        "title": chunk.title,
                        "heading_path": chunk.heading_path,
                        "chunk_index": chunk.index,
                        "chunk_count": chunk.count,
                        "tags": chunk.tags,
                        "text": chunk.text,
                        "sha": chunk.sha,
                        "space": chunk.space,
                        "mtime": chunk.source_mtime,
                    }
                })
            })
            .collect();
        self.client
            .put(format!(
                "{}/collections/{}/points?wait=true",
                self.base_url, self.collection
            ))
            .json(&serde_json::json!({"points": points}))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Drop a document's chunks from `keep_below` upwards.
    ///
    /// Called AFTER the new chunks are written, never before. An edit that
    /// shortens a page leaves orphaned tail chunks — text that is no longer in
    /// the document but still answers queries — and deleting first would leave a
    /// window in which the page is partly or wholly missing from recall. Writing
    /// first and trimming after is monotonic: the index is always a superset of
    /// the truth, never a subset.
    async fn prune_chunks(&self, tenant: &str, path: &str, keep_below: usize) -> VectorResult<()> {
        self.client
            .post(format!(
                "{}/collections/{}/points/delete?wait=true",
                self.base_url, self.collection
            ))
            .json(&serde_json::json!({"filter": {"must": [
                {"key": "tenant", "match": {"value": tenant}},
                {"key": "path", "match": {"value": path}},
                {"key": "chunk_index", "range": {"gte": keep_below}},
            ]}}))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Every wiki document path present for a tenant, with the sha recorded on
    /// its chunks — the freshness and prune index.
    async fn wiki_documents(&self, tenant: &str) -> VectorResult<BTreeMap<String, String>> {
        let mut documents = BTreeMap::new();
        let mut offset = None;
        loop {
            let mut body = serde_json::json!({
                "limit": 512,
                "with_payload": ["path", "sha"],
                "with_vector": false,
                "filter": {"must": [{"key": "tenant", "match": {"value": tenant}}]},
            });
            if let Some(value) = offset {
                body["offset"] = value;
            }
            let response = self
                .client
                .post(format!(
                    "{}/collections/{}/points/scroll",
                    self.base_url, self.collection
                ))
                .json(&body)
                .send()
                .await?;
            // A collection that does not exist yet holds no documents. Treating
            // 404 as an error made `--dry-run` fail on a first-ever index, since
            // only the writing path creates the collection first.
            if response.status() == reqwest::StatusCode::NOT_FOUND {
                return Ok(documents);
            }
            let page: serde_json::Value = response.error_for_status()?.json().await?;
            for point in page
                .pointer("/result/points")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                let path = point.pointer("/payload/path").and_then(|v| v.as_str());
                let sha = point.pointer("/payload/sha").and_then(|v| v.as_str());
                if let (Some(path), Some(sha)) = (path, sha) {
                    documents.insert(path.to_string(), sha.to_string());
                }
            }
            match page.pointer("/result/next_page_offset").cloned() {
                Some(serde_json::Value::Null) | None => return Ok(documents),
                Some(value) => offset = Some(value),
            }
        }
    }

    /// Search wiki chunks, returning the payload a caller needs to show a hit.
    async fn search_chunks(
        &self,
        vector: Vec<f32>,
        limit: usize,
        scope: Scope<'_>,
    ) -> VectorResult<Vec<ChunkHit>> {
        let body = chunk_search_body(&vector, limit, scope, self.chunk_score_threshold);
        let raw = self
            .client
            .post(format!(
                "{}/collections/{}/points/query",
                self.base_url, self.collection
            ))
            .json(&body)
            .send()
            .await?;
        // A collection that was never created holds no chunks. Surfacing the raw
        // 404 made "this vault has not been indexed yet" read like a transport
        // failure in the leg status.
        if raw.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(Vec::new());
        }
        let response: serde_json::Value = raw.error_for_status()?.json().await?;
        Ok(response
            .pointer("/result/points")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|point| {
                let payload = point.get("payload")?;
                Some(ChunkHit {
                    path: payload.get("path")?.as_str()?.to_string(),
                    title: payload
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    breadcrumb: payload
                        .get("heading_path")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    chunk_index: payload
                        .get("chunk_index")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or_default() as usize,
                    text: payload
                        .get("text")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    score: point
                        .get("score")
                        .and_then(serde_json::Value::as_f64)
                        .unwrap_or_default(),
                })
            })
            .collect())
    }
}

/// The body of a wiki chunk search. `score_threshold` is present only when one is set,
/// so an unset `vector_store.recall.wiki_threshold` sends exactly what 2.0 did.
fn chunk_search_body(
    vector: &[f32],
    limit: usize,
    scope: Scope<'_>,
    score_threshold: Option<f64>,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "query": vector,
        "limit": limit,
        "with_payload": true,
        "filter": search_filter(scope),
    });
    if let Some(threshold) = score_threshold {
        body["score_threshold"] = serde_json::json!(threshold);
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The search filter must pin the embedding space, not just the slug.
    ///
    /// Indexing is incremental, so a same-dimension model change leaves points
    /// from two spaces in one collection, and vectors from different models are
    /// not comparable — scoring a new query against old points produces
    /// confident nonsense. The `space` payload was being written and never read
    /// back, which left exactly that window open.
    #[test]
    fn the_search_filter_pins_the_embedding_space() {
        let body = search_filter(Scope::slug("b941b4f74fc6de19", "-home-alice"));
        let must = body["must"].as_array().expect("a must clause");
        let keys = must
            .iter()
            .filter_map(|clause| clause["key"].as_str())
            .collect::<Vec<_>>();
        assert!(keys.contains(&"space"), "space is not filtered: {body}");
        assert!(keys.contains(&"slug"), "slug is not filtered: {body}");

        // The space is no longer expressible as absent — it was an Option that
        // one call site happened to fill in, which is a guarantee resting on a
        // call site rather than on the type. Dropping the slug is still allowed.
        let every_store = search_filter(Scope::space("b941b4f74fc6de19"));
        let must = every_store["must"].as_array().expect("a must clause");
        assert_eq!(must.len(), 1);
        assert_eq!(must[0]["key"], "space");
    }

    /// Two tenants must never address the same collection, and neither may
    /// address the pre-tenancy one.
    ///
    /// This is the isolation boundary for vectors: there is no constructor that
    /// chooses a collection by itself, so a cross-tenant read requires naming
    /// the other tenant rather than omitting a filter.
    #[test]
    fn each_tenant_and_corpus_addresses_its_own_collection() {
        let config: engram_config::Config = serde_yaml::from_str(
            "vector_store: {url: 'http://127.0.0.1:6333'}\n\
             tenants:\n  work:\n    slugs: ['-a']\n  homelab:\n    slugs: ['-b']\n",
        )
        .unwrap();
        config.validate().unwrap();
        let name = |tenant: &str, corpus| {
            let tenant = engram_tenant::Tenant::resolve(&config, Some(tenant)).unwrap();
            QdrantStore::for_tenant(&config, &tenant, corpus).collection
        };

        let seen = [
            name("work", Corpus::Memory),
            name("work", Corpus::Wiki),
            name("homelab", Corpus::Memory),
            name("homelab", Corpus::Wiki),
        ];
        assert_eq!(seen[0], "engram_memory__work");
        assert_eq!(seen[1], "engram_wiki__work");

        let unique: std::collections::BTreeSet<_> = seen.iter().collect();
        assert_eq!(unique.len(), seen.len(), "collections collide: {seen:?}");
        for collection in &seen {
            assert_ne!(
                collection, "engram_memory",
                "a named tenant must not address the shared pre-tenancy collection"
            );
        }
    }
    #[test]
    fn a_wiki_chunk_search_sends_score_threshold_only_when_configured() {
        let scope = || Scope::space("b941b4f74fc6de19");
        let unset = chunk_search_body(&[0.5, 0.25], 6, scope(), None);
        assert!(unset.get("score_threshold").is_none(), "{unset}");
        assert_eq!(unset["limit"], 6);
        let set = chunk_search_body(&[0.5, 0.25], 6, scope(), Some(0.4));
        assert_eq!(set["score_threshold"], 0.4);
        // an explicit zero is honoured, not read as unset
        let zero = chunk_search_body(&[0.5, 0.25], 6, scope(), Some(0.0));
        assert_eq!(zero["score_threshold"], 0.0);
    }

    /// `wiki_threshold` reaches the wiki client and never the memory one (that has
    /// `threshold`); unset or not finite is no threshold.
    #[test]
    fn wiki_threshold_applies_to_the_wiki_corpus_only() {
        let build = |yaml: &str, corpus| {
            let config: engram_config::Config =
                serde_yaml::from_str(&format!("{yaml}\ntenants:\n  work:\n    slugs: ['-a']\n"))
                    .unwrap();
            config.validate().unwrap();
            let tenant = engram_tenant::Tenant::resolve(&config, Some("work")).unwrap();
            QdrantStore::for_tenant(&config, &tenant, corpus)
        };
        let set = "vector_store: {recall: {threshold: 0.3, wiki_threshold: 0.55}}";
        assert_eq!(build(set, Corpus::Wiki).chunk_score_threshold, Some(0.55));
        assert_eq!(build(set, Corpus::Wiki).min_score, 0.0);
        assert_eq!(build(set, Corpus::Memory).chunk_score_threshold, None);
        assert_eq!(build(set, Corpus::Memory).min_score, 0.3);
        let unset = "vector_store: {recall: {threshold: 0.3}}";
        assert_eq!(build(unset, Corpus::Wiki).chunk_score_threshold, None);
        let nan = "vector_store: {recall: {wiki_threshold: .nan}}";
        assert_eq!(build(nan, Corpus::Wiki).chunk_score_threshold, None);
    }
}
