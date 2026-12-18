//! What `engram-graph-copy` reads, writes and checks: one store's native graph as
//! plain rows ([`CopySet`]), read out of SQLite ([`SqliteGraph::export`]), a native
//! Neo4j graph ([`read_neo4j`]) or a Graphiti graph ([`read_graphiti`]), and the
//! manifest ([`CopySet::manifest`]) that proves a destination holds exactly what was
//! read.
//!
//! Nothing here writes to a source. The writers are [`SqliteGraph::import`] and, in a
//! build with the `neo4j` feature, `Neo4jGraph::import`; both replace the scope.
//!
//! A Graphiti graph is read **store-driven**: the caller hands in the store's files,
//! and a file is copied only when one of the group's episodes ingested exactly its
//! current bytes (`source_md`). Its facts are that episode's facts; Graphiti's
//! entities, `MENTIONS` and `LINKS_TO` are not carried (no native read uses them),
//! and Graphiti's free-text relations are not native triples, so none are made.
//! These are the 1.4 bootstrap's rules (`--bootstrap-from-legacy`), moved here.
//!
//! [`SqliteGraph::export`]: crate::sqlite::SqliteGraph::export
//! [`SqliteGraph::import`]: crate::sqlite::SqliteGraph::import

use std::collections::{BTreeMap, HashSet};

use engram_tenant::GraphScope;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::GraphError;
use crate::neo4j::CypherHttp;
use crate::sqlite::{ImportFact, ImportMemory, ImportTriple};

/// One store's graph as rows. Facts and triples name their memory by file.
#[derive(Clone, Debug, Default)]
pub struct CopySet {
    pub memories: Vec<ImportMemory>,
    pub facts: Vec<ImportFact>,
    pub triples: Vec<ImportTriple>,
}

/// Four counts and a digest of every row, sorted, so two graphs that hold the same
/// rows in any order have the same manifest and any difference in any field
/// changes it. Timestamps of ingestion (`created_at`, `updated_at`, sync times) are
/// not rows a copy carries, so they are not part of it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Manifest {
    pub memories: usize,
    pub facts: usize,
    pub facts_embedded: usize,
    pub triples: usize,
    pub sha256: String,
}

/// The manifest's row encoding version; part of the digest.
const MANIFEST_VERSION: &str = "engram-graph-copy manifest 1";

/// An embedding as the little-endian bytes of its `f32`s, in hex: exact, unlike a
/// decimal rendering, and the same whichever store the vector came from.
fn embedding_hex(vector: &[f32]) -> String {
    let mut out = String::with_capacity(vector.len() * 8);
    for value in vector {
        for byte in value.to_le_bytes() {
            out.push_str(&format!("{byte:02x}"));
        }
    }
    out
}

impl CopySet {
    /// The rows every writer would actually store: a fact or triple whose memory is
    /// not in the set is dropped (both writers skip it), and of two facts with the
    /// same memory and text, or two triples with the same memory and key, the first
    /// is kept (both writers keep the first).
    pub fn normalized(self) -> Self {
        let files: HashSet<String> = self.memories.iter().map(|m| m.file.clone()).collect();
        let mut seen_facts = HashSet::new();
        let facts = self
            .facts
            .into_iter()
            .filter(|fact| files.contains(&fact.memory_file))
            .filter(|fact| seen_facts.insert((fact.memory_file.clone(), fact.text.clone())))
            .collect();
        let mut seen_triples = HashSet::new();
        let triples = self
            .triples
            .into_iter()
            .filter(|triple| files.contains(&triple.memory_file))
            .filter(|triple| seen_triples.insert((triple.memory_file.clone(), triple.key.clone())))
            .collect();
        let mut seen_memories = HashSet::new();
        let memories = self
            .memories
            .into_iter()
            .filter(|memory| seen_memories.insert(memory.file.clone()))
            .collect();
        Self {
            memories,
            facts,
            triples,
        }
    }

    pub fn manifest(&self) -> Manifest {
        let mut memories: Vec<String> = self
            .memories
            .iter()
            .map(|m| {
                json!([
                    m.file,
                    m.name,
                    m.description,
                    m.body,
                    m.source_mtime,
                    m.sha,
                    m.embedding_space,
                    m.triple_version
                ])
                .to_string()
            })
            .collect();
        let mut facts: Vec<String> = self
            .facts
            .iter()
            .map(|f| {
                json!([
                    f.memory_file,
                    f.text,
                    f.legacy_name,
                    f.subject,
                    f.object,
                    f.embedding.as_deref().map(embedding_hex),
                    f.valid_until
                ])
                .to_string()
            })
            .collect();
        let mut triples: Vec<String> = self
            .triples
            .iter()
            .map(|t| {
                json!([
                    t.memory_file,
                    t.key,
                    t.subject,
                    t.relation,
                    t.object,
                    format!("{:016x}", t.confidence.to_bits()),
                    t.temporal,
                    t.status,
                    t.valid_until
                ])
                .to_string()
            })
            .collect();
        memories.sort_unstable();
        facts.sort_unstable();
        triples.sort_unstable();
        let mut digest = Sha256::new();
        digest.update(MANIFEST_VERSION.as_bytes());
        // A JSON row never holds a raw newline, so one per row (and per table)
        // keeps the encoding unambiguous.
        for (table, rows) in [
            ("memories", &memories),
            ("facts", &facts),
            ("triples", &triples),
        ] {
            digest.update(format!("\n{table} {}", rows.len()).as_bytes());
            for row in rows {
                digest.update(b"\n");
                digest.update(row.as_bytes());
            }
        }
        Manifest {
            memories: self.memories.len(),
            facts: self.facts.len(),
            facts_embedded: self.facts.iter().filter(|f| f.embedding.is_some()).count(),
            triples: self.triples.len(),
            sha256: format!("{:x}", digest.finalize()),
        }
    }
}

/// The native sync's freshness key for a memory: the embedding space, then the
/// name, description and body, NUL-separated. The space is part of it so that a
/// model swap at the same dimension invalidates stored fact vectors. Shared by the
/// sync and the copy, so a copied memory the copy marks committed is one the sync
/// then finds current.
pub fn memory_sha(space: &str, name: &str, description: &str, body: &str) -> String {
    format!(
        "{:x}",
        Sha256::digest(format!("{space}\u{0}{name}\u{0}{description}\u{0}{body}").as_bytes())
    )
}

// ---- native Neo4j -----------------------------------------------------------

const EXPORT_MEMORIES: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug}) \
RETURN m.file, m.name, m.description, m.body, m.source_mtime, m.sha, \
       m.embedding_space, m.native_triple_version ORDER BY m.file";

const EXPORT_FACTS: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug})-[:HAS_FACT]->(f:EngramFact) \
WHERE f.tenant = $tenant AND f.slug = $slug \
RETURN m.file, f.text, f.legacy_name, f.subject, f.object, f.embedding, \
       CASE WHEN f.valid_until IS NULL THEN null ELSE f.valid_until.epochSeconds END \
ORDER BY m.file, f.text SKIP $skip LIMIT $limit";

const COUNT_FACTS: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug})-[:HAS_FACT]->(f:EngramFact) \
WHERE f.tenant = $tenant AND f.slug = $slug \
RETURN count(f)";

/// In the order `neighbors` answers in, so a copy keeps that order.
const EXPORT_TRIPLES: &str = "\
MATCH (m:EngramMemory {tenant: $tenant, slug: $slug})-[:HAS_TRIPLE]->(t:EngramTriple) \
WHERE t.tenant = $tenant AND t.slug = $slug \
RETURN m.file, t.key, t.subject, t.relation, t.object, t.confidence, t.temporal, t.status, \
       CASE WHEN t.valid_until IS NULL THEN null ELSE t.valid_until.epochSeconds END \
ORDER BY coalesce(t.seq, 0), t.created_at, m.file, t.key";

/// How many native memories the scope has, and how many Graphiti episodes its
/// group has: a graph with the second and none of the first is a Graphiti graph.
const GRAPH_SHAPE: &str = "\
OPTIONAL MATCH (m:EngramMemory {tenant: $tenant, slug: $slug}) WITH count(m) AS native \
OPTIONAL MATCH (e:Episodic {group_id: $tenant}) RETURN native, count(e)";

const PAGE: usize = 500;

fn text(row: &[Value], at: usize) -> Option<String> {
    row.get(at).and_then(Value::as_str).map(str::to_string)
}

fn vector(value: Option<&Value>) -> Option<Vec<f32>> {
    value.and_then(Value::as_array).map(|values| {
        values
            .iter()
            .map(|value| value.as_f64().unwrap_or_default() as f32)
            .collect()
    })
}

fn scope_params(scope: &GraphScope) -> Value {
    json!({"tenant": scope.tenant(), "slug": scope.slug()})
}

/// `(native memories in the scope, Graphiti episodes in its group)`.
pub async fn graph_shape(
    cypher: &CypherHttp,
    scope: &GraphScope,
) -> Result<(i64, i64), GraphError> {
    let rows = cypher.rows(GRAPH_SHAPE, scope_params(scope)).await?;
    let row = rows.into_iter().next().unwrap_or_default();
    let at = |index: usize| row.get(index).and_then(Value::as_i64).unwrap_or(0);
    Ok((at(0), at(1)))
}

/// The scope's native graph, read through its memories (so retired orphans are not
/// carried). Refuses a scope with no native memory whose group holds Graphiti
/// episodes, since reading that "successfully" would copy nothing; and refuses a
/// read whose fact pages do not add up to the fact count.
pub async fn read_neo4j(cypher: &CypherHttp, scope: &GraphScope) -> Result<CopySet, GraphError> {
    let (native, episodes) = graph_shape(cypher, scope).await?;
    if native == 0 && episodes > 0 {
        return Err(GraphError::Database(format!(
            "{}/{} has no native (EngramMemory) nodes but its group holds {episodes} Graphiti \
             episode(s): this is a Graphiti graph; copy it with --from graphiti",
            scope.tenant(),
            scope.slug()
        )));
    }
    let memories = cypher
        .rows(EXPORT_MEMORIES, scope_params(scope))
        .await?
        .into_iter()
        .filter_map(|row| {
            Some(ImportMemory {
                file: text(&row, 0)?,
                name: text(&row, 1),
                description: text(&row, 2),
                body: text(&row, 3),
                source_mtime: row.get(4).and_then(Value::as_i64),
                sha: text(&row, 5),
                embedding_space: text(&row, 6),
                triple_version: row.get(7).and_then(Value::as_i64),
            })
        })
        .collect();
    let expected = cypher
        .rows(COUNT_FACTS, scope_params(scope))
        .await?
        .first()
        .and_then(|row| row.first())
        .and_then(Value::as_i64)
        .unwrap_or_default();
    let mut facts = Vec::new();
    let mut skip = 0;
    loop {
        let mut params = scope_params(scope);
        params["skip"] = json!(skip);
        params["limit"] = json!(PAGE);
        let page = cypher.rows(EXPORT_FACTS, params).await?;
        let got = page.len();
        facts.extend(page.into_iter().filter_map(|row| {
            Some(ImportFact {
                memory_file: text(&row, 0)?,
                text: text(&row, 1)?,
                legacy_name: text(&row, 2),
                subject: text(&row, 3),
                object: text(&row, 4),
                embedding: vector(row.get(5)),
                valid_until: row.get(6).and_then(Value::as_i64),
            })
        }));
        if got < PAGE {
            break;
        }
        skip += PAGE;
    }
    if i64::try_from(facts.len()).ok() != Some(expected) {
        return Err(GraphError::Database(format!(
            "read {} facts but Neo4j counts {expected}: the graph changed during the read, \
             or a page was cut short",
            facts.len()
        )));
    }
    let triples = cypher
        .rows(EXPORT_TRIPLES, scope_params(scope))
        .await?
        .into_iter()
        .filter_map(|row| {
            Some(ImportTriple {
                memory_file: text(&row, 0)?,
                key: text(&row, 1)?,
                subject: text(&row, 2)?,
                relation: text(&row, 3)?,
                object: text(&row, 4)?,
                confidence: row.get(5).and_then(Value::as_f64).unwrap_or_default(),
                temporal: text(&row, 6).unwrap_or_default(),
                status: text(&row, 7).unwrap_or_else(|| "active".into()),
                valid_until: row.get(8).and_then(Value::as_i64),
            })
        })
        .collect();
    Ok(CopySet {
        memories,
        facts,
        triples,
    })
}

// ---- Graphiti -----------------------------------------------------------------

/// Every episode of these files in the group, with the markdown it ingested.
const GRAPHITI_SOURCES: &str = "\
MATCH (e:Episodic {group_id: $tenant}) WHERE e.file IN $files AND e.source_md IS NOT NULL \
RETURN e.file, e.uuid, e.source_md ORDER BY e.file, e.uuid";

/// The facts of exactly these episodes: every `RELATES_TO` edge of the group that
/// cites one, with its endpoints' names and Graphiti's own embedding. A superseded
/// edge (`invalid_at`, or `expired_at`) comes with that time and is copied as
/// history. `datetime(..)` accepts both a stored datetime and an ISO string.
const GRAPHITI_FACTS: &str = "\
MATCH (source:Entity)-[r:RELATES_TO]->(target:Entity) \
WHERE r.fact IS NOT NULL AND r.group_id = $tenant \
  AND source.group_id = $tenant AND target.group_id = $tenant \
UNWIND coalesce(r.episodes, []) AS episode \
WITH source, r, target, episode WHERE episode IN $episodes \
RETURN DISTINCT episode AS ep, r.fact AS fact, coalesce(source.name, '') AS subject, \
       coalesce(target.name, '') AS object, coalesce(r.name, '') AS name, \
       r.fact_embedding AS embedding, \
       CASE WHEN coalesce(r.invalid_at, r.expired_at) IS NULL THEN null \
            ELSE datetime(coalesce(r.invalid_at, r.expired_at)).epochSeconds END AS until \
ORDER BY ep, fact, subject, object, name";

/// One file of the store being copied, as it is on disk now.
pub struct StoreFile {
    pub file: String,
    /// The file's bytes, compared with what Graphiti ingested.
    pub bytes: Vec<u8>,
    pub name: String,
    pub description: String,
    pub body: String,
    pub source_mtime: Option<i64>,
}

pub struct GraphitiOptions {
    /// The configured embedding space (`Config::embedding_space_id`).
    pub space: String,
    /// Carry Graphiti's fact embeddings. Only right when Graphiti's embedder is the
    /// model `embed:` names: a vector from another model is noise to the semantic
    /// leg. Without it, facts are copied without vectors.
    pub keep_embeddings: bool,
}

/// What a Graphiti read produced, and what it left out.
pub struct GraphitiCopy {
    pub set: CopySet,
    /// Files some episode ingested, but never these bytes: edited since.
    pub edited: Vec<String>,
    /// Files no episode of the group ingested.
    pub not_ingested: Vec<String>,
    /// Memories copied with the commit marker set: every fact kept its vector, so
    /// the native sync finds them current and does not re-extract them.
    pub committed: usize,
    /// Facts in which a secret was found and redacted (their vectors are dropped).
    pub redacted: usize,
}

/// Which episode, if any, may seed a file: one whose ingested markdown is
/// byte-identical to the file now (the first such, by uuid). An episode of an older
/// version of the file never qualifies, so its superseded facts are never copied.
pub fn verified_episode<'a>(
    bytes: &[u8],
    episodes: impl Iterator<Item = &'a (String, String, String)>,
) -> Option<&'a str> {
    let digest = Sha256::digest(bytes);
    episodes
        .filter(|(_, _, source)| Sha256::digest(source.as_bytes()) == digest)
        .map(|(_, uuid, _)| uuid.as_str())
        .min()
}

/// One fact per text, because native facts are keyed by (memory, text): when the
/// same claim exists both as a live and a superseded Graphiti edge, the live one
/// wins, or a still-true fact would be retired by its own older copy.
pub fn valid_wins(facts: Vec<ImportFact>) -> Vec<ImportFact> {
    let mut out: Vec<ImportFact> = Vec::new();
    for fact in facts {
        match out.iter_mut().find(|kept| kept.text == fact.text) {
            Some(kept) if kept.valid_until.is_some() && fact.valid_until.is_none() => *kept = fact,
            Some(_) => {}
            None => out.push(fact),
        }
    }
    out
}

/// The redacted `(text, subject, object, relation name)` of a fact, or `None` when
/// nothing in it looks secret. The relation name counts: it is searchable text.
pub fn redacted_fact(
    text: &str,
    subject: &str,
    object: &str,
    name: &str,
) -> Option<(String, String, String, String)> {
    let (safe_text, a) = engram_secrets::redact(text);
    let (safe_subject, b) = engram_secrets::redact(subject);
    let (safe_object, c) = engram_secrets::redact(object);
    let (safe_name, d) = engram_secrets::redact(name);
    (a + b + c + d > 0).then_some((safe_text, safe_subject, safe_object, safe_name))
}

/// Read one store's facts out of its tenant's Graphiti group, store-driven.
///
/// Read-only. Every memory written is redacted the way the native sync redacts
/// (name, description, body, and each fact's text, endpoints and relation name). A
/// redacted fact loses its vector, since a vector of a secret still leaks it through
/// similarity, and a memory with any fact lacking a vector is copied without its
/// commit marker, so the native sync re-extracts it.
pub async fn read_graphiti(
    cypher: &CypherHttp,
    scope: &GraphScope,
    files: &[StoreFile],
    options: &GraphitiOptions,
) -> Result<GraphitiCopy, GraphError> {
    let names: Vec<&str> = files.iter().map(|file| file.file.as_str()).collect();
    let sources: Vec<(String, String, String)> = if names.is_empty() {
        Vec::new()
    } else {
        cypher
            .rows(
                GRAPHITI_SOURCES,
                json!({"tenant": scope.tenant(), "files": names}),
            )
            .await?
            .into_iter()
            .filter_map(|row| Some((text(&row, 0)?, text(&row, 1)?, text(&row, 2)?)))
            .collect()
    };
    let mut verified: Vec<(&StoreFile, String)> = Vec::new();
    let (mut edited, mut not_ingested) = (Vec::new(), Vec::new());
    for file in files {
        let mut episodes = sources
            .iter()
            .filter(|(name, _, _)| *name == file.file)
            .peekable();
        if episodes.peek().is_none() {
            not_ingested.push(file.file.clone());
            continue;
        }
        match verified_episode(&file.bytes, episodes) {
            Some(uuid) => verified.push((file, uuid.to_string())),
            None => edited.push(file.file.clone()),
        }
    }
    let episodes: Vec<&str> = verified.iter().map(|(_, uuid)| uuid.as_str()).collect();
    let mut by_episode: BTreeMap<String, Vec<Vec<Value>>> = BTreeMap::new();
    if !episodes.is_empty() {
        for row in cypher
            .rows(
                GRAPHITI_FACTS,
                json!({"tenant": scope.tenant(), "episodes": episodes}),
            )
            .await?
        {
            if let Some(episode) = text(&row, 0) {
                by_episode.entry(episode).or_default().push(row);
            }
        }
    }

    let mut set = CopySet::default();
    let (mut committed, mut redacted) = (0, 0);
    for (file, episode) in &verified {
        let mut facts = Vec::new();
        for row in by_episode.remove(episode).unwrap_or_default() {
            let (Some(fact), Some(subject), Some(object), Some(name)) =
                (text(&row, 1), text(&row, 2), text(&row, 3), text(&row, 4))
            else {
                continue;
            };
            let valid_until = row.get(6).and_then(Value::as_i64);
            let embedding = vector(row.get(5)).filter(|v| options.keep_embeddings && !v.is_empty());
            let fact = match redacted_fact(&fact, &subject, &object, &name) {
                None => ImportFact {
                    memory_file: file.file.clone(),
                    text: fact,
                    legacy_name: Some(name),
                    subject: Some(subject),
                    object: Some(object),
                    embedding,
                    valid_until,
                },
                Some((text, subject, object, name)) => {
                    redacted += 1;
                    ImportFact {
                        memory_file: file.file.clone(),
                        text,
                        legacy_name: Some(name),
                        subject: Some(subject),
                        object: Some(object),
                        embedding: None,
                        valid_until,
                    }
                }
            };
            facts.push(fact);
        }
        let facts = valid_wins(facts);
        let complete = options.keep_embeddings && facts.iter().all(|f| f.embedding.is_some());
        let (name, _) = engram_secrets::redact(&file.name);
        let (description, _) = engram_secrets::redact(&file.description);
        let (body, _) = engram_secrets::redact(&file.body);
        set.memories.push(ImportMemory {
            file: file.file.clone(),
            sha: complete
                .then(|| memory_sha(&options.space, &file.name, &file.description, &file.body)),
            embedding_space: complete.then(|| options.space.clone()),
            triple_version: complete.then_some(2),
            name: Some(name),
            description: Some(description),
            body: Some(body),
            source_mtime: file.source_mtime,
        });
        committed += usize::from(complete);
        set.facts.extend(facts);
    }
    Ok(GraphitiCopy {
        set: set.normalized(),
        edited,
        not_ingested,
        committed,
        redacted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fact(file: &str, text: &str, until: Option<i64>) -> ImportFact {
        ImportFact {
            memory_file: file.into(),
            text: text.into(),
            valid_until: until,
            ..ImportFact::default()
        }
    }

    fn memory(file: &str) -> ImportMemory {
        ImportMemory {
            file: file.into(),
            name: Some(file.into()),
            ..ImportMemory::default()
        }
    }

    #[test]
    fn a_live_copy_of_a_claim_beats_its_superseded_copy() {
        let out = valid_wins(vec![
            fact("a.md", "a", Some(1)),
            fact("a.md", "a", None),
            fact("a.md", "b", Some(1)),
        ]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].valid_until, None);
        assert_eq!(out[1].valid_until, Some(1));
    }

    #[test]
    fn a_secret_in_any_part_of_a_fact_is_redacted() {
        let secret = "api_key=sk-proj-abcdefghijklmnopqrstuvwxyz1234";
        assert!(redacted_fact("plain fact", "a", "b", "USES").is_none());
        let (text, _, _, _) = redacted_fact(&format!("uses {secret}"), "a", "b", "USES").unwrap();
        assert!(!text.contains("sk-proj-"), "{text}");
        let (_, _, object, _) = redacted_fact("plain", "svc", secret, "USES").unwrap();
        assert!(!object.contains("sk-proj-"), "{object}");
        let (_, _, _, name) = redacted_fact("plain", "a", "b", secret).unwrap();
        assert!(!name.contains("sk-proj-"), "{name}");
    }

    #[test]
    fn only_a_byte_identical_episode_seeds_a_file() {
        let episodes = [
            ("a.md".to_string(), "old".to_string(), "v1".to_string()),
            ("a.md".to_string(), "new".to_string(), "v2".to_string()),
            ("a.md".to_string(), "dup-b".to_string(), "v2".to_string()),
        ];
        assert_eq!(verified_episode(b"v2", episodes.iter()), Some("dup-b"));
        assert_eq!(verified_episode(b"v1", episodes.iter()), Some("old"));
        assert_eq!(verified_episode(b"v3 edited", episodes.iter()), None);
    }

    #[test]
    fn the_manifest_ignores_order_and_sees_every_field() {
        let set = CopySet {
            memories: vec![memory("a.md"), memory("b.md")],
            facts: vec![fact("a.md", "x", None), fact("b.md", "y", Some(5))],
            triples: Vec::new(),
        };
        let mut reversed = set.clone();
        reversed.memories.reverse();
        reversed.facts.reverse();
        assert_eq!(set.manifest(), reversed.manifest());

        let mut changed = set.clone();
        changed.facts[1].valid_until = Some(6);
        assert_ne!(set.manifest().sha256, changed.manifest().sha256);
        let mut embedded = set.clone();
        embedded.facts[0].embedding = Some(vec![0.25, -1.0]);
        assert_ne!(set.manifest().sha256, embedded.manifest().sha256);
        assert_eq!(embedded.manifest().facts_embedded, 1);
        let mut vector = embedded.clone();
        vector.facts[0].embedding = Some(vec![0.25, -1.000_000_1]);
        assert_ne!(embedded.manifest().sha256, vector.manifest().sha256);
        // An absent value and an empty one are different rows.
        let mut empty = set.clone();
        empty.memories[0].description = Some(String::new());
        assert_ne!(set.manifest().sha256, empty.manifest().sha256);
    }

    #[test]
    fn normalizing_keeps_what_a_writer_would_store() {
        let set = CopySet {
            memories: vec![memory("a.md"), memory("a.md")],
            facts: vec![
                fact("a.md", "x", None),
                fact("a.md", "x", Some(1)),
                fact("gone.md", "y", None),
            ],
            triples: vec![ImportTriple {
                memory_file: "gone.md".into(),
                key: "k".into(),
                ..ImportTriple::default()
            }],
        }
        .normalized();
        assert_eq!(set.memories.len(), 1);
        assert_eq!(set.facts.len(), 1);
        assert_eq!(set.facts[0].valid_until, None);
        assert!(set.triples.is_empty());
    }

    #[test]
    fn the_sync_key_is_the_1_4_one() {
        // sha256("space\0name\0desc\0body"), as engram-native-graph-sync wrote it.
        let expected = format!(
            "{:x}",
            Sha256::digest("space\u{0}name\u{0}desc\u{0}body".as_bytes())
        );
        assert_eq!(memory_sha("space", "name", "desc", "body"), expected);
    }

    #[test]
    fn every_graphiti_and_native_statement_is_scoped() {
        for statement in [EXPORT_MEMORIES, EXPORT_FACTS, COUNT_FACTS, EXPORT_TRIPLES] {
            assert!(
                statement.contains("tenant: $tenant, slug: $slug"),
                "{statement}"
            );
        }
        for statement in [GRAPHITI_SOURCES, GRAPHITI_FACTS, GRAPH_SHAPE] {
            assert!(statement.contains("$tenant"), "{statement}");
        }
        // Read-only: no statement of a reader writes.
        for statement in [
            EXPORT_MEMORIES,
            EXPORT_FACTS,
            COUNT_FACTS,
            EXPORT_TRIPLES,
            GRAPH_SHAPE,
            GRAPHITI_SOURCES,
            GRAPHITI_FACTS,
        ] {
            for verb in ["CREATE", "MERGE", "SET ", "DELETE", "REMOVE"] {
                assert!(!statement.contains(verb), "{verb} in {statement}");
            }
        }
    }
}
