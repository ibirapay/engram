//! The `neo4j` add-on: engram's own graph model in a Neo4j server.
//!
//! The data model is the one the 1.4 native backend wrote (`EngramMemory`,
//! `EngramFact`, `EngramTriple`, joined by `HAS_FACT` / `HAS_TRIPLE` and scoped by
//! `tenant` + `slug`), so a graph written by 1.4 is read as it is, and
//! `engram-graph-to-sqlite` still copies a graph written here. Two things are
//! dropped, as in the SQLite backend: the `EngramEntity` nodes with their
//! `MENTIONS` / `SUBJECT` / `OBJECT` edges, which no query ever read, and the
//! legacy Graphiti surface (that is the `graphiti` add-on now).
//!
//! **Recall is identical to SQLite by construction.** Each read is a scoped fetch
//! of candidate rows with a substring prefilter (`CONTAINS` over `toLower(..)`);
//! the whole-word check, the scores, the per-token caps, the tie-breaks and the
//! limit are applied in Rust by the same functions the SQLite backend uses
//! ([`crate::rank`]). The conformance suite (`tests/conformance.rs`) runs one set
//! of scenarios against both backends.
//!
//! Every read goes THROUGH the memory (`(m:EngramMemory {tenant, slug})-[..]->`),
//! so the orphans a 1.4 retirement left behind (a fact or triple whose edge was
//! deleted) are never read. Retirement here deletes the node, as SQLite deletes
//! the row.
//!
//! The add-on is unindexed apart from the lookup indexes the writer creates once
//! per sync ([`Neo4jGraph::ensure_schema`]); its value is a shared, networked
//! graph, not speed.

use std::time::Duration;

use engram_config::{Config, GraphCredentials};
use engram_tenant::GraphScope;
use serde_json::{Value, json};

use crate::contract::{
    FileEvidence, GraphAddon, GraphBackend, GraphRead, GraphResult, GraphStats, GraphWrite,
    Neighbor, SyncedFile, WriterStatus,
};
use crate::neo4j::CypherHttp;
use crate::rank::{self, TokenRows, TripleCandidate};
use crate::{GraphError, NativeTriple, RecallHit, is_valid_relation, supersession_targets};
use crate::{triple_key, triple_status};

/// Never wait less than this for a graph read, whatever `recall.timeout_ms` says.
const MIN_READ_DEADLINE_MS: u64 = 250;

/// How long one write request may take. A write is one memory's facts or triples,
/// so this is generous; it exists so a hung server cannot stall the sync forever.
const WRITE_DEADLINE: Duration = Duration::from_secs(120);

// ---- reads ------------------------------------------------------------------

/// Triples that may name each token: active, open, and containing the token as a
/// substring of the subject or the object. `rank::facts_for_tokens` applies the
/// whole-word rule. One row per (token, triple).
const TRIPLE_CANDIDATES: &str = "\
UNWIND $names AS name \
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug})-[:HAS_TRIPLE]->(t:EngramTriple) \
WHERE t.tenant = $tenant AND t.slug = $slug \
  AND t.status = 'active' AND t.valid_until IS NULL \
  AND (toLower(t.subject) CONTAINS name OR toLower(t.object) CONTAINS name) \
RETURN name, t.subject, t.relation, t.object";

/// Live facts whose subject or object IS the token, by text. The first three rows
/// per token are kept in Rust (SQLite's `ORDER BY text LIMIT 3`).
const EXACT_FACTS: &str = "\
UNWIND $names AS name \
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug})-[:HAS_FACT]->(f:EngramFact) \
WHERE f.tenant = $tenant AND f.slug = $slug AND f.valid_until IS NULL \
  AND (toLower(f.subject) = name OR toLower(f.object) = name) \
RETURN name, f.text ORDER BY name, f.text";

/// One row per (token, memory) whose own text contains the token.
const KEYWORD_MEMORIES: &str = "\
UNWIND $tokens AS token \
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug}) \
WHERE toLower(coalesce(m.name, '') + ' ' + coalesce(m.description, '') + ' ' + coalesce(m.body, '')) \
  CONTAINS token \
RETURN m.file";

/// Live facts containing any token. `legacy_name` is searched too, as SQLite's
/// `fact_l` holds it for an imported Graphiti fact.
const KEYWORD_FACTS: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug})-[:HAS_FACT]->(f:EngramFact) \
WHERE f.tenant = $tenant AND f.slug = $slug AND f.valid_until IS NULL \
  AND any(token IN $tokens WHERE \
      toLower(f.text + ' ' + coalesce(f.legacy_name, '')) CONTAINS token) \
RETURN m.file, f.text ORDER BY m.file, f.text";

/// Active, open triples whose `subject relation object` contains any token.
const KEYWORD_TRIPLES: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug})-[:HAS_TRIPLE]->(t:EngramTriple) \
WHERE t.tenant = $tenant AND t.slug = $slug \
  AND t.status = 'active' AND t.valid_until IS NULL \
  AND any(token IN $tokens WHERE \
      toLower(t.subject + ' ' + t.relation + ' ' + t.object) CONTAINS token) \
RETURN m.file, t.subject + ' ' + t.relation + ' ' + t.object \
ORDER BY m.file, t.key";

/// Every live, embedded fact of the store. The similarity is computed in Rust, so
/// no vector index or `vector.*` function is needed on the server.
const EMBEDDED_FACTS: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug})-[:HAS_FACT]->(f:EngramFact) \
WHERE f.tenant = $tenant AND f.slug = $slug \
  AND f.valid_until IS NULL AND f.embedding IS NOT NULL \
RETURN m.file, f.text, f.embedding";

const STATS_MEMORIES: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug}) RETURN count(m)";

/// Distinct lowercased subjects and objects of every triple of the store, live or
/// not (SQLite's `UNION` over `subject_l` / `object_l`).
const STATS_ENTITIES: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug})-[:HAS_TRIPLE]->(t:EngramTriple) \
WHERE t.tenant = $tenant AND t.slug = $slug \
UNWIND [toLower(t.subject), toLower(t.object)] AS name \
RETURN count(DISTINCT name)";

const STATS_LIVE_FACTS: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug})-[:HAS_FACT]->(f:EngramFact) \
WHERE f.tenant = $tenant AND f.slug = $slug AND f.valid_until IS NULL \
RETURN count(f)";

const STATS_LIVE_TRIPLES: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug})-[:HAS_TRIPLE]->(t:EngramTriple) \
WHERE t.tenant = $tenant AND t.slug = $slug \
  AND t.status = 'active' AND t.valid_until IS NULL \
RETURN count(t)";

/// Live relationships of the entity, as subject or object, oldest first. SQLite
/// orders by row id, which is write order; here `seq` (milliseconds at creation
/// times 1000 plus the position in the write) stands in for it. A 1.4 triple has no
/// `seq` and sorts first, by its creation time, file and key.
const NEIGHBORS: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug})-[:HAS_TRIPLE]->(t:EngramTriple) \
WHERE t.tenant = $tenant AND t.slug = $slug \
  AND t.status = 'active' AND t.valid_until IS NULL \
  AND (toLower(t.subject) = $entity OR toLower(t.object) = $entity) \
RETURN t.relation, \
       CASE WHEN toLower(t.subject) = $entity THEN t.object ELSE t.subject END, \
       t.subject + ' ' + t.relation + ' ' + t.object \
ORDER BY coalesce(t.seq, 0), t.created_at, t.memory_file, t.key LIMIT $limit";

/// Per memory: whether the commit marker is set, and the endpoints of its live
/// facts and of its active, open triples. `collect` drops nulls.
const EVIDENCE: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug}) \
OPTIONAL MATCH (m)-[:HAS_FACT]->(f:EngramFact) \
  WHERE f.tenant = $tenant AND f.slug = $slug AND f.valid_until IS NULL \
WITH m, collect(f.subject) + collect(f.object) AS fact_names \
OPTIONAL MATCH (m)-[:HAS_TRIPLE]->(t:EngramTriple) \
  WHERE t.tenant = $tenant AND t.slug = $slug \
    AND t.status = 'active' AND t.valid_until IS NULL \
WITH m, fact_names, collect(t.subject) + collect(t.object) AS triple_names \
RETURN m.file, m.sha IS NOT NULL, fact_names + triple_names ORDER BY m.file";

/// Files whose commit marker is set, with the time of that sync. 1.4 named the
/// timestamp `native_triples_synced_at`; the name is kept so its graphs read.
const SYNCED_FILES: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug}) WHERE m.sha IS NOT NULL \
RETURN m.file, m.native_triples_synced_at.epochSeconds ORDER BY m.file";

// ---- writes -----------------------------------------------------------------

/// Lookup indexes for the `MERGE` keys. Schema statements cannot share a
/// transaction with data statements, so they are sent on their own.
const SCHEMA: [&str; 3] = [
    "CREATE INDEX engram_memory_key IF NOT EXISTS FOR (m:EngramMemory) ON (m.tenant, m.slug, m.file)",
    "CREATE INDEX engram_fact_key IF NOT EXISTS FOR (f:EngramFact) ON (f.tenant, f.slug, f.memory_file)",
    "CREATE INDEX engram_triple_key IF NOT EXISTS FOR (t:EngramTriple) ON (t.tenant, t.slug, t.memory_file)",
];

const MEMORY_IS_CURRENT: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug, file: $file, sha: $sha, \
                       embedding_space: $space, native_triple_version: 2}) \
RETURN count(m) > 0";

/// Backfill the supersession ordering key for the whole store, in one statement,
/// before any memory is synced (see the 1.4 notes on `SET_NATIVE_MEMORY_MTIMES`).
const SET_MEMORY_MTIMES: &str = "\
UNWIND $memories AS entry \
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug, file: entry.file}) \
WHERE coalesce(m.source_mtime, 0) <> entry.source_mtime \
SET m.source_mtime = entry.source_mtime";

/// Open a sync generation: write the new content and CLEAR the commit marker, so
/// an interrupted sync leaves the memory unstamped and therefore retryable.
const UPSERT_MEMORY: &str = "\
MERGE (m:EngramMemory {tenant: $tenant, slug: $slug, file: $file}) \
SET m.name = $name, m.description = $description, m.body = $body, \
    m.source_mtime = $source_mtime, m.updated_at = datetime(), \
    m.sha = null, m.embedding_space = null, \
    m.native_triple_version = null, m.native_triples_synced_at = null";

/// The facts this memory no longer states leave the graph.
const DELETE_OBSOLETE_FACTS: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug, file: $file})-[:HAS_FACT]->(old:EngramFact) \
WHERE NOT old.text IN $facts \
DETACH DELETE old";

/// The facts it states are written or reopened. A memory with no node matches
/// nothing, so the write is a no-op.
const WRITE_FACTS: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug, file: $file}) \
UNWIND $facts AS fact \
MERGE (f:EngramFact {tenant: $tenant, slug: $slug, memory_file: $file, text: fact}) \
ON CREATE SET f.valid_from = datetime(), f.created_at = datetime() \
SET f.valid_until = null, f.updated_at = datetime() \
MERGE (m)-[:HAS_FACT]->(f)";

const SET_FACT_EMBEDDINGS: &str = "\
UNWIND $points AS point \
MATCH (f:EngramFact {tenant: $tenant, slug: $slug, memory_file: $file, text: point.text}) \
SET f.embedding = point.embedding, f.embedding_updated_at = datetime(), \
    f.updated_at = datetime()";

/// The triples this memory no longer asserts leave the graph.
const DELETE_OBSOLETE_TRIPLES: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug, file: $file})-[:HAS_TRIPLE]->(old:EngramTriple) \
WHERE NOT old.key IN $keys \
DETACH DELETE old";

/// The triples it asserts are written. A closed status (superseded, refuted, past)
/// keeps the time it was first closed; an open one reopens.
const WRITE_TRIPLES: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug, file: $file}) \
UNWIND $triples AS triple \
MERGE (t:EngramTriple {tenant: $tenant, slug: $slug, memory_file: $file, key: triple.key}) \
ON CREATE SET t.valid_from = datetime(), t.created_at = datetime(), \
    t.seq = timestamp() * 1000 + triple.ordinal \
SET t.subject = triple.subject, t.relation = triple.relation, t.object = triple.object, \
    t.confidence = triple.confidence, t.temporal = triple.temporal, t.status = triple.status, \
    t.valid_until = CASE WHEN triple.closed THEN coalesce(t.valid_until, datetime()) ELSE null END, \
    t.updated_at = datetime() \
MERGE (m)-[:HAS_TRIPLE]->(t)";

/// Close the claims a `supersedes` triple of this memory names: only in OTHER
/// memories, and only claims the operator wrote earlier (source mtime, then the
/// file name). See the 1.4 notes on `APPLY_SUPERSESSION` for why each bound is
/// what it is.
const APPLY_SUPERSESSION: &str = "\
MATCH (sm:EngramMemory {tenant: $tenant, slug: $slug, file: $file})-[:HAS_TRIPLE]->(sup:EngramTriple) \
WHERE sup.relation = 'supersedes' AND toLower(sup.object) IN $targets \
MATCH (pm:EngramMemory {tenant: $tenant, slug: $slug})-[:HAS_TRIPLE]->(prior:EngramTriple) \
WHERE prior.valid_until IS NULL AND prior.relation <> 'supersedes' \
  AND toLower(prior.object) = toLower(sup.object) \
  AND pm.file <> $file \
  AND (coalesce(pm.source_mtime, 0) < coalesce(sm.source_mtime, 0) \
       OR (coalesce(pm.source_mtime, 0) = coalesce(sm.source_mtime, 0) \
           AND pm.file < $file)) \
SET prior.valid_until = datetime(), prior.status = 'superseded'";

/// The commit marker, written only after facts, embeddings and triples are in.
const MARK_MEMORY_CURRENT: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug, file: $file}) \
SET m.sha = $sha, m.embedding_space = $space, m.native_triple_version = 2, \
    m.native_triples_synced_at = datetime()";

/// Drop the memories no longer in the store, with their facts and triples.
const PRUNE_MISSING: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug}) WHERE NOT m.file IN $files \
OPTIONAL MATCH (m)-[:HAS_FACT]->(f:EngramFact) \
OPTIONAL MATCH (m)-[:HAS_TRIPLE]->(t:EngramTriple) \
DETACH DELETE f, t, m";

// ---- the copy's bulk load (`Neo4jGraph::import`) --------------------------------

/// Replace a scope: its triples, facts and memories go first, orphans included
/// (anything carrying the scope's tenant and slug), so nothing of the old graph
/// survives under the new one.
const IMPORT_CLEAR: [&str; 3] = [
    "MATCH (t:EngramTriple {tenant: $tenant, slug: $slug}) DETACH DELETE t",
    "MATCH (f:EngramFact {tenant: $tenant, slug: $slug}) DETACH DELETE f",
    "MATCH (m:EngramMemory {tenant: $tenant, slug: $slug}) DETACH DELETE m",
];

/// A memory with a commit marker gets a sync time, as the sync writes it.
const IMPORT_MEMORIES: &str = "\
UNWIND $rows AS row \
CREATE (m:EngramMemory {tenant: $tenant, slug: $slug, file: row.file}) \
SET m.name = row.name, m.description = row.description, m.body = row.body, \
    m.source_mtime = row.source_mtime, m.sha = row.sha, \
    m.embedding_space = row.embedding_space, m.native_triple_version = row.triple_version, \
    m.native_triples_synced_at = CASE WHEN row.sha IS NULL THEN null ELSE datetime() END, \
    m.updated_at = datetime()";

const IMPORT_FACTS: &str = "\
UNWIND $rows AS row \
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug, file: row.memory_file}) \
CREATE (f:EngramFact {tenant: $tenant, slug: $slug, memory_file: row.memory_file, \
                      text: row.text}) \
SET f.legacy_name = row.legacy_name, f.subject = row.subject, f.object = row.object, \
    f.embedding = row.embedding, \
    f.embedding_updated_at = CASE WHEN row.embedding IS NULL THEN null ELSE datetime() END, \
    f.valid_until = CASE WHEN row.valid_until IS NULL THEN null \
                         ELSE datetime({epochSeconds: row.valid_until}) END, \
    f.valid_from = datetime(), f.created_at = datetime(), f.updated_at = datetime() \
CREATE (m)-[:HAS_FACT]->(f)";

/// `seq` follows the order the rows are given in, which is the order `neighbors`
/// then answers in.
const IMPORT_TRIPLES: &str = "\
UNWIND $rows AS row \
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug, file: row.memory_file}) \
CREATE (t:EngramTriple {tenant: $tenant, slug: $slug, memory_file: row.memory_file, \
                        key: row.key}) \
SET t.subject = row.subject, t.relation = row.relation, t.object = row.object, \
    t.confidence = row.confidence, t.temporal = row.temporal, t.status = row.status, \
    t.valid_until = CASE WHEN row.valid_until IS NULL THEN null \
                         ELSE datetime({epochSeconds: row.valid_until}) END, \
    t.seq = $base + row.ordinal, \
    t.valid_from = datetime(), t.created_at = datetime(), t.updated_at = datetime() \
CREATE (m)-[:HAS_TRIPLE]->(t)";

/// Rows per statement of the bulk load: a statement's parameters are one JSON
/// document, and a page of facts with their vectors is already megabytes.
const IMPORT_CHUNK: usize = 500;

/// Every statement this backend sends that reads or writes a store. Each one is
/// bound to `$tenant` AND `$slug` (checked by a test), so none can reach another
/// store.
#[cfg(test)]
const SCOPED_STATEMENTS: &[&str] = &[
    TRIPLE_CANDIDATES,
    EXACT_FACTS,
    KEYWORD_MEMORIES,
    KEYWORD_FACTS,
    KEYWORD_TRIPLES,
    EMBEDDED_FACTS,
    STATS_MEMORIES,
    STATS_ENTITIES,
    STATS_LIVE_FACTS,
    STATS_LIVE_TRIPLES,
    NEIGHBORS,
    EVIDENCE,
    SYNCED_FILES,
    MEMORY_IS_CURRENT,
    SET_MEMORY_MTIMES,
    UPSERT_MEMORY,
    DELETE_OBSOLETE_FACTS,
    WRITE_FACTS,
    SET_FACT_EMBEDDINGS,
    DELETE_OBSOLETE_TRIPLES,
    WRITE_TRIPLES,
    APPLY_SUPERSESSION,
    MARK_MEMORY_CURRENT,
    PRUNE_MISSING,
    IMPORT_CLEAR[0],
    IMPORT_CLEAR[1],
    IMPORT_CLEAR[2],
    IMPORT_MEMORIES,
    IMPORT_FACTS,
    IMPORT_TRIPLES,
];

// ---- row access ---------------------------------------------------------------

fn text(row: &[Value], at: usize) -> Option<String> {
    row.get(at).and_then(Value::as_str).map(str::to_string)
}

fn int(row: &[Value], at: usize) -> i64 {
    row.get(at).and_then(Value::as_i64).unwrap_or_default()
}

/// The single integer a `RETURN count(..)` statement answers.
fn count(rows: &[Vec<Value>]) -> i64 {
    rows.first().map(|row| int(row, 0)).unwrap_or_default()
}

fn embedding(value: Option<&Value>) -> Vec<f32> {
    value
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .map(|value| value.as_f64().unwrap_or_default() as f32)
                .collect()
        })
        .unwrap_or_default()
}

/// Two text columns, dropping a row where either is null.
fn pairs(rows: Vec<Vec<Value>>) -> Vec<(String, String)> {
    rows.iter()
        .filter_map(|row| Some((text(row, 0)?, text(row, 1)?)))
        .collect()
}

fn scope_params(scope: &GraphScope) -> serde_json::Map<String, Value> {
    let mut params = serde_json::Map::new();
    params.insert("tenant".into(), json!(scope.tenant()));
    params.insert("slug".into(), json!(scope.slug()));
    params
}

/// `$tenant`, `$slug` and the given extra parameters.
fn with_scope(scope: &GraphScope, extra: Value) -> Value {
    let mut params = scope_params(scope);
    if let Value::Object(extra) = extra {
        params.extend(extra);
    }
    Value::Object(params)
}

/// The native graph in a Neo4j server, over the HTTP transaction endpoint. Cheap
/// to clone.
#[derive(Clone)]
pub struct Neo4jGraph {
    /// Reads, with the recall deadline.
    read: CypherHttp,
    /// Writes, with [`WRITE_DEADLINE`].
    write: CypherHttp,
}

impl Neo4jGraph {
    /// Open from the resolved config. Reads the process environment, `NEO4J_*`, and
    /// `<graph dir>/.env` (see `Graph::credentials`), so tests use
    /// [`Neo4jGraph::from_credentials`] or [`Neo4jGraph::with_transport`] instead.
    pub fn open(config: &Config) -> GraphResult<Self> {
        Self::from_credentials(
            &config.graph.credentials(),
            Duration::from_millis(config.recall.timeout_ms.max(MIN_READ_DEADLINE_MS)),
        )
    }

    /// Open from explicit credentials. An empty password is refused here, before
    /// any request, with the setting that fixes it.
    pub fn from_credentials(
        creds: &GraphCredentials,
        read_deadline: Duration,
    ) -> GraphResult<Self> {
        if creds.password.is_empty() {
            return Err(GraphError::Database(
                "no Neo4j password (set NEO4J_PASSWORD, graph.neo4j_password or <graph dir>/.env)"
                    .into(),
            ));
        }
        Ok(Self::with_transport(
            CypherHttp::from_credentials(creds, Some(read_deadline))?,
            CypherHttp::from_credentials(creds, Some(WRITE_DEADLINE))?,
        ))
    }

    /// Build over already-made transports (a test server, a fake endpoint).
    pub fn with_transport(read: CypherHttp, write: CypherHttp) -> Self {
        Self { read, write }
    }

    /// Create the lookup indexes for the writer's `MERGE` keys if they are missing.
    /// Idempotent; the writer calls it once per sync (from `set_memory_mtimes`).
    pub async fn ensure_schema(&self) -> GraphResult<()> {
        for statement in SCHEMA {
            self.write.rows(statement, json!({})).await?;
        }
        Ok(())
    }

    /// Replace one scope with `set` (as `SqliteGraph::import` does), in ONE
    /// transaction: either the whole copy commits or the scope is left as it was.
    /// Rows are sent in chunks of [`IMPORT_CHUNK`] statements within it. A fact or
    /// triple whose memory is not in the set is not written.
    ///
    /// The caller verifies the result by reading the scope back
    /// ([`crate::copy::read_neo4j`]) and comparing manifests.
    pub async fn import(&self, scope: &GraphScope, set: &crate::copy::CopySet) -> GraphResult<()> {
        self.ensure_schema().await?;
        let mut statements: Vec<(&str, Value)> = IMPORT_CLEAR
            .iter()
            .map(|statement| (*statement, with_scope(scope, json!({}))))
            .collect();
        let memories: Vec<Value> = set
            .memories
            .iter()
            .map(|m| {
                json!({"file": m.file, "name": m.name, "description": m.description,
                    "body": m.body, "source_mtime": m.source_mtime, "sha": m.sha,
                    "embedding_space": m.embedding_space, "triple_version": m.triple_version})
            })
            .collect();
        let facts: Vec<Value> = set
            .facts
            .iter()
            .map(|f| {
                json!({"memory_file": f.memory_file, "text": f.text,
                    "legacy_name": f.legacy_name, "subject": f.subject, "object": f.object,
                    "embedding": f.embedding, "valid_until": f.valid_until})
            })
            .collect();
        let triples: Vec<Value> = set
            .triples
            .iter()
            .enumerate()
            .map(|(ordinal, t)| {
                json!({"memory_file": t.memory_file, "key": t.key, "subject": t.subject,
                    "relation": t.relation, "object": t.object, "confidence": t.confidence,
                    "temporal": t.temporal, "status": t.status, "valid_until": t.valid_until,
                    "ordinal": ordinal})
            })
            .collect();
        for chunk in memories.chunks(IMPORT_CHUNK) {
            statements.push((IMPORT_MEMORIES, with_scope(scope, json!({"rows": chunk}))));
        }
        for chunk in facts.chunks(IMPORT_CHUNK) {
            statements.push((IMPORT_FACTS, with_scope(scope, json!({"rows": chunk}))));
        }
        // The same base for every chunk, so `seq` is the row's position in `set`.
        let base = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|age| i64::try_from(age.as_millis()).unwrap_or(i64::MAX / 2) * 1000)
            .unwrap_or_default();
        for chunk in triples.chunks(IMPORT_CHUNK) {
            statements.push((
                IMPORT_TRIPLES,
                with_scope(scope, json!({"rows": chunk, "base": base})),
            ));
        }
        self.write_all(&statements).await
    }

    async fn read_rows(&self, statement: &str, params: Value) -> GraphResult<Vec<Vec<Value>>> {
        self.read.rows(statement, params).await
    }

    /// Several statements in one transaction on the write transport.
    async fn write_all(&self, statements: &[(&str, Value)]) -> GraphResult<()> {
        self.write.transaction(statements).await.map(|_| ())
    }
}

impl GraphBackend for Neo4jGraph {
    fn addon(&self) -> GraphAddon {
        GraphAddon::Neo4j
    }
}

impl GraphRead for Neo4jGraph {
    async fn facts_for_tokens(
        &self,
        scope: &GraphScope,
        tokens: &[String],
        limit: usize,
    ) -> GraphResult<Vec<String>> {
        if tokens.is_empty() {
            return Ok(Vec::new());
        }
        let names: Vec<String> = tokens.iter().map(|token| token.to_lowercase()).collect();
        // Each distinct name is asked once; its rows then go to every position that
        // lists it, as SQLite runs its two statements once per listed token.
        let mut distinct: Vec<&str> = Vec::new();
        for name in &names {
            if !distinct.contains(&name.as_str()) {
                distinct.push(name);
            }
        }
        let params = with_scope(scope, json!({ "names": distinct }));
        let mut sets = self
            .read
            .transaction(&[(TRIPLE_CANDIDATES, params.clone()), (EXACT_FACTS, params)])
            .await?
            .into_iter();
        let (candidates, exact) = (
            sets.next().unwrap_or_default(),
            sets.next().unwrap_or_default(),
        );
        let mut triples: std::collections::HashMap<String, Vec<(String, String, String)>> =
            std::collections::HashMap::new();
        for row in &candidates {
            if let (Some(name), Some(subject), Some(relation), Some(object)) =
                (text(row, 0), text(row, 1), text(row, 2), text(row, 3))
            {
                triples
                    .entry(name)
                    .or_default()
                    .push((subject, relation, object));
            }
        }
        // Rows arrive ordered by (name, text); the first three per name are
        // SQLite's `ORDER BY text LIMIT 3`.
        let mut facts: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for row in &exact {
            if let (Some(name), Some(fact)) = (text(row, 0), text(row, 1)) {
                let kept = facts.entry(name).or_default();
                if kept.len() < 3 {
                    kept.push(fact);
                }
            }
        }
        let per_token: Vec<TokenRows> = names
            .iter()
            .map(|name| TokenRows {
                triples: triples
                    .get(name)
                    .into_iter()
                    .flatten()
                    .map(|(subject, relation, object)| TripleCandidate {
                        subject: subject.clone(),
                        relation: relation.clone(),
                        object: object.clone(),
                    })
                    .collect(),
                facts: facts.get(name).cloned().unwrap_or_default(),
            })
            .collect();
        Ok(rank::facts_for_tokens(&names, per_token, limit))
    }

    async fn keyword_files(
        &self,
        scope: &GraphScope,
        tokens: &[String],
        limit: usize,
    ) -> GraphResult<Vec<RecallHit>> {
        if tokens.is_empty() {
            return Ok(Vec::new());
        }
        let params = with_scope(scope, json!({ "tokens": tokens }));
        let mut sets = self
            .read
            .transaction(&[
                (KEYWORD_MEMORIES, params.clone()),
                (KEYWORD_FACTS, params.clone()),
                (KEYWORD_TRIPLES, params),
            ])
            .await?
            .into_iter();
        let memories: Vec<String> = sets
            .next()
            .unwrap_or_default()
            .iter()
            .filter_map(|row| text(row, 0))
            .collect();
        let facts = pairs(sets.next().unwrap_or_default());
        let triples = pairs(sets.next().unwrap_or_default());
        Ok(rank::keyword_files(memories, facts, triples, limit))
    }

    async fn semantic_files(
        &self,
        scope: &GraphScope,
        vector: &[f32],
        limit: usize,
    ) -> GraphResult<Vec<RecallHit>> {
        let rows = self
            .read_rows(EMBEDDED_FACTS, with_scope(scope, json!({})))
            .await?;
        let rows = rows
            .into_iter()
            .filter_map(|row| Some((text(&row, 0)?, text(&row, 1)?, embedding(row.get(2)))));
        Ok(rank::semantic_files(rows, vector, limit))
    }

    async fn stats(&self, scope: &GraphScope) -> GraphResult<GraphStats> {
        let params = with_scope(scope, json!({}));
        let sets = self
            .read
            .transaction(&[
                (STATS_MEMORIES, params.clone()),
                (STATS_ENTITIES, params.clone()),
                (STATS_LIVE_FACTS, params.clone()),
                (STATS_LIVE_TRIPLES, params),
            ])
            .await?;
        let at = |index: usize| sets.get(index).map(|rows| count(rows)).unwrap_or_default();
        Ok(GraphStats::new(at(0), at(1), at(2) + at(3)))
    }

    async fn neighbors(
        &self,
        scope: &GraphScope,
        entity: &str,
        limit: usize,
    ) -> GraphResult<Vec<Neighbor>> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = self
            .read_rows(
                NEIGHBORS,
                with_scope(
                    scope,
                    json!({ "entity": entity.to_lowercase(), "limit": limit }),
                ),
            )
            .await?;
        Ok(rows
            .iter()
            .filter_map(|row| Some(Neighbor::new(text(row, 0)?, text(row, 1)?, text(row, 2)?)))
            .collect())
    }

    async fn evidence(&self, scope: &GraphScope) -> GraphResult<Vec<FileEvidence>> {
        let rows = self
            .read_rows(EVIDENCE, with_scope(scope, json!({})))
            .await?;
        let mut flat: Vec<(String, bool, Option<String>)> = Vec::new();
        for row in &rows {
            let Some(file) = text(row, 0) else { continue };
            let indexed = row.get(1).and_then(Value::as_bool).unwrap_or(false);
            let names: Vec<String> = row
                .get(2)
                .and_then(Value::as_array)
                .map(|names| {
                    names
                        .iter()
                        .filter_map(|name| name.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            if names.is_empty() {
                flat.push((file, indexed, None));
            } else {
                flat.extend(
                    names
                        .into_iter()
                        .map(|name| (file.clone(), indexed, Some(name))),
                );
            }
        }
        Ok(rank::evidence(flat))
    }
}

impl GraphWrite for Neo4jGraph {
    async fn memory_is_current(
        &self,
        scope: &GraphScope,
        file: &str,
        sha: &str,
        space: &str,
    ) -> GraphResult<bool> {
        let rows = self
            .write
            .rows(
                MEMORY_IS_CURRENT,
                with_scope(scope, json!({ "file": file, "sha": sha, "space": space })),
            )
            .await?;
        Ok(rows
            .first()
            .and_then(|row| row.first())
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }

    /// Also the writer's once-per-sync hook: it creates the lookup indexes first.
    async fn set_memory_mtimes(
        &self,
        scope: &GraphScope,
        memories: &[(String, i64)],
    ) -> GraphResult<()> {
        self.ensure_schema().await?;
        if memories.is_empty() {
            return Ok(());
        }
        let entries: Vec<Value> = memories
            .iter()
            .map(|(file, mtime)| json!({ "file": file, "source_mtime": mtime }))
            .collect();
        self.write_all(&[(
            SET_MEMORY_MTIMES,
            with_scope(scope, json!({ "memories": entries })),
        )])
        .await
    }

    async fn upsert_memory(
        &self,
        scope: &GraphScope,
        file: &str,
        name: &str,
        description: &str,
        body: &str,
        source_mtime: i64,
    ) -> GraphResult<()> {
        self.write_all(&[(
            UPSERT_MEMORY,
            with_scope(
                scope,
                json!({ "file": file, "name": name, "description": description,
                        "body": body, "source_mtime": source_mtime }),
            ),
        )])
        .await
    }

    async fn replace_facts(
        &self,
        scope: &GraphScope,
        file: &str,
        facts: &[String],
    ) -> GraphResult<()> {
        let params = with_scope(scope, json!({ "file": file, "facts": facts }));
        self.write_all(&[
            (DELETE_OBSOLETE_FACTS, params.clone()),
            (WRITE_FACTS, params),
        ])
        .await
    }

    async fn set_fact_embeddings(
        &self,
        scope: &GraphScope,
        file: &str,
        points: &[(&str, Vec<f32>)],
    ) -> GraphResult<()> {
        if points.is_empty() {
            return Ok(());
        }
        let points: Vec<Value> = points
            .iter()
            .map(|(text, vector)| json!({ "text": text, "embedding": vector }))
            .collect();
        self.write_all(&[(
            SET_FACT_EMBEDDINGS,
            with_scope(scope, json!({ "file": file, "points": points })),
        )])
        .await
    }

    async fn replace_triples(
        &self,
        scope: &GraphScope,
        file: &str,
        triples: &[NativeTriple],
    ) -> GraphResult<()> {
        let valid: Vec<&NativeTriple> = triples
            .iter()
            .filter(|triple| is_valid_relation(&triple.relation))
            .collect();
        let keys: Vec<String> = valid.iter().map(|triple| triple_key(triple)).collect();
        let mut statements: Vec<(&str, Value)> = vec![(
            DELETE_OBSOLETE_TRIPLES,
            with_scope(scope, json!({ "file": file, "keys": keys })),
        )];
        if !valid.is_empty() {
            let rows: Vec<Value> = valid
                .iter()
                .enumerate()
                .map(|(ordinal, triple)| {
                    let status = triple_status(triple);
                    json!({
                        "ordinal": ordinal,
                        "key": triple_key(triple),
                        "subject": triple.subject,
                        "relation": triple.relation,
                        "object": triple.object,
                        "confidence": triple.confidence,
                        "temporal": triple.temporal,
                        "status": status.as_str(),
                        "closed": status.is_closed(),
                    })
                })
                .collect();
            statements.push((
                WRITE_TRIPLES,
                with_scope(scope, json!({ "file": file, "triples": rows })),
            ));
            let targets: Vec<String> = supersession_targets(triples)
                .iter()
                .map(|target| target.to_lowercase())
                .collect();
            if !targets.is_empty() {
                statements.push((
                    APPLY_SUPERSESSION,
                    with_scope(scope, json!({ "file": file, "targets": targets })),
                ));
            }
        }
        self.write_all(&statements).await
    }

    async fn mark_memory_current(
        &self,
        scope: &GraphScope,
        file: &str,
        sha: &str,
        space: &str,
    ) -> GraphResult<()> {
        self.write_all(&[(
            MARK_MEMORY_CURRENT,
            with_scope(scope, json!({ "file": file, "sha": sha, "space": space })),
        )])
        .await
    }

    async fn prune_missing(&self, scope: &GraphScope, files: &[String]) -> GraphResult<()> {
        self.write_all(&[(PRUNE_MISSING, with_scope(scope, json!({ "files": files })))])
            .await
    }
}

impl WriterStatus for Neo4jGraph {
    async fn synced_files(&self, scope: &GraphScope) -> GraphResult<Vec<SyncedFile>> {
        let rows = self
            .read_rows(SYNCED_FILES, with_scope(scope, json!({})))
            .await?;
        Ok(rows
            .iter()
            .filter_map(|row| {
                Some(SyncedFile::new(
                    text(row, 0)?,
                    row.get(1).and_then(Value::as_i64),
                ))
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No statement can reach another store: each binds both halves of the scope.
    #[test]
    fn every_statement_is_bound_to_tenant_and_slug() {
        for statement in SCOPED_STATEMENTS {
            assert!(
                statement.contains("$tenant"),
                "unscoped by tenant: {statement}"
            );
            assert!(statement.contains("$slug"), "unscoped by slug: {statement}");
        }
    }

    /// The model is 1.4's: the labels, edges and property names it wrote, so its
    /// graphs read and `engram-graph-to-sqlite` copies ours.
    #[test]
    fn the_model_is_the_one_1_4_wrote() {
        for label in [
            "EngramMemory",
            "EngramFact",
            "EngramTriple",
            "HAS_FACT",
            "HAS_TRIPLE",
        ] {
            assert!(
                SCOPED_STATEMENTS
                    .iter()
                    .any(|statement| statement.contains(label)),
                "{label}"
            );
        }
        assert!(MARK_MEMORY_CURRENT.contains("native_triples_synced_at"));
        assert!(MEMORY_IS_CURRENT.contains("native_triple_version: 2"));
        // Nothing writes the entity nodes no query ever read.
        assert!(
            !SCOPED_STATEMENTS
                .iter()
                .any(|statement| statement.contains("EngramEntity"))
        );
    }

    #[test]
    fn an_empty_password_is_refused_before_any_request() {
        let creds = GraphCredentials {
            uri: "bolt://127.0.0.1:7687".into(),
            database: "neo4j".into(),
            user: "neo4j".into(),
            password: engram_config::Secret::new(""),
            http_url: None,
        };
        let error = Neo4jGraph::from_credentials(&creds, Duration::from_secs(1))
            .err()
            .expect("an empty password must be refused");
        assert!(error.to_string().contains("NEO4J_PASSWORD"), "{error}");
    }
}
