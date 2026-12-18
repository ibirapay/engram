//! Ranking shared by the native backends (SQLite and Neo4j).
//!
//! A native backend fetches candidate rows for one scope, with a cheap substring
//! prefilter where it has one, and hands them to these functions, which apply every
//! rule that decides what recall returns: the whole-word check, the scores, the
//! per-token caps, the tie-breaks and the limit. Both backends therefore rank
//! identically by construction; the conformance suite (`tests/conformance.rs`) pins
//! the data each one fetches.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::RecallHit;
use crate::contract::{EvidenceState, FileEvidence};

/// Neo4j's `vector.similarity.cosine`: the cosine mapped from [-1, 1] to [0, 1].
/// Kept so `score > 0` and anything reading the score mean what they always meant.
pub(crate) fn similarity(left: &[f32], right: &[f32]) -> Option<f64> {
    if left.len() != right.len() || left.is_empty() {
        return None;
    }
    let (mut dot, mut norm_l, mut norm_r) = (0.0f64, 0.0f64, 0.0f64);
    for (a, b) in left.iter().zip(right) {
        let (a, b) = (f64::from(*a), f64::from(*b));
        dot += a * b;
        norm_l += a * a;
        norm_r += b * b;
    }
    if norm_l == 0.0 || norm_r == 0.0 {
        return None;
    }
    Some((1.0 + dot / (norm_l.sqrt() * norm_r.sqrt())) / 2.0)
}

/// `needle` occurs in `haystack` delimited by non-alphanumerics (or the ends): the
/// whole-word rule the Cypher expressed as a regex. Both arguments are lowercase.
pub(crate) fn has_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    haystack.match_indices(needle).any(|(start, _)| {
        let before = haystack[..start].chars().next_back();
        let after = haystack[start + needle.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

/// A live, active triple that passed a backend's substring prefilter for a token.
pub(crate) struct TripleCandidate {
    pub subject: String,
    pub relation: String,
    pub object: String,
}

/// What one token found: the triple candidates (any order) and the live facts whose
/// subject or object equals the token, already ordered by text and cut to three.
pub(crate) struct TokenRows {
    pub triples: Vec<TripleCandidate>,
    pub facts: Vec<String>,
}

/// Facts about the query's tokens, ranked: whole-word matches only, an exact
/// subject/object match (2.0) outranks a partial one (1.0), at most 3 triple facts
/// per token picked by score then text, and facts supported by more tokens first.
/// `per_token` is in the order of `tokens`; each token is lowercase.
pub(crate) fn facts_for_tokens(
    tokens: &[String],
    per_token: Vec<TokenRows>,
    limit: usize,
) -> Vec<String> {
    // (fact, score as bits) rows across all tokens, one set per token: the UNION
    // inside the original CALL deduped a row within a token, not across them.
    let mut rows: Vec<(String, u64)> = Vec::new();
    for (name, found) in tokens.iter().zip(per_token) {
        let mut best: BTreeMap<String, f64> = BTreeMap::new();
        for candidate in found.triples {
            let (subject_l, object_l) = (
                candidate.subject.to_lowercase(),
                candidate.object.to_lowercase(),
            );
            if !(has_word(&subject_l, name) || has_word(&object_l, name)) {
                continue;
            }
            let score = if subject_l == *name || object_l == *name {
                2.0
            } else {
                1.0
            };
            let slot = best
                .entry(format!(
                    "{} {} {}",
                    candidate.subject, candidate.relation, candidate.object
                ))
                .or_insert(0.0);
            if score > *slot {
                *slot = score;
            }
        }
        let mut ranked: Vec<(String, f64)> = best.into_iter().collect();
        ranked.sort_by(|left, right| {
            right
                .1
                .total_cmp(&left.1)
                .then_with(|| left.0.cmp(&right.0))
        });
        ranked.truncate(3);
        let mut token_rows: HashSet<(String, u64)> = ranked
            .into_iter()
            .map(|(fact, score)| (fact, score.to_bits()))
            .collect();
        for fact in found.facts {
            token_rows.insert((fact, 2.0f64.to_bits()));
        }
        rows.extend(token_rows);
    }
    let mut by_fact: HashMap<String, (f64, usize)> = HashMap::new();
    for (fact, bits) in rows {
        let entry = by_fact.entry(fact).or_insert((0.0, 0));
        entry.0 = entry.0.max(f64::from_bits(bits));
        entry.1 += 1;
    }
    let mut ordered: Vec<(String, f64, usize)> = by_fact
        .into_iter()
        .map(|(fact, (score, support))| (fact, score, support))
        .collect();
    ordered.sort_by(|left, right| {
        right
            .1
            .total_cmp(&left.1)
            .then_with(|| right.2.cmp(&left.2))
            .then_with(|| left.0.cmp(&right.0))
    });
    ordered.truncate(limit);
    ordered.into_iter().map(|(fact, _, _)| fact).collect()
}

/// Keyword recall: a memory scores one point per token found in its own text
/// (`memory_hits` holds its file once per such token), plus one per matching live
/// fact, plus one per matching active triple. `facts` and `triples` are
/// `(memory file, text)` rows in the backend's order; a triple's text is listed
/// once per memory even when a fact says the same.
pub(crate) fn keyword_files(
    memory_hits: impl IntoIterator<Item = String>,
    facts: impl IntoIterator<Item = (String, String)>,
    triples: impl IntoIterator<Item = (String, String)>,
    limit: usize,
) -> Vec<RecallHit> {
    #[derive(Default)]
    struct Acc {
        score: usize,
        facts: Vec<String>,
    }
    let mut files: BTreeMap<String, Acc> = BTreeMap::new();
    for file in memory_hits {
        files.entry(file).or_default().score += 1;
    }
    for (file, text) in facts {
        let acc = files.entry(file).or_default();
        acc.score += 1;
        acc.facts.push(text);
    }
    for (file, text) in triples {
        let acc = files.entry(file).or_default();
        acc.score += 1;
        if !acc.facts.contains(&text) {
            acc.facts.push(text);
        }
    }
    let mut hits: Vec<RecallHit> = files
        .into_iter()
        .filter(|(_, acc)| acc.score > 0)
        .map(|(file, acc)| RecallHit {
            file,
            facts: acc.facts,
            score: acc.score as f64,
        })
        .collect();
    sort_hits(&mut hits);
    hits.truncate(limit);
    hits
}

/// Semantic recall: the best fact similarity per memory. `rows` are
/// `(memory file, fact text, embedding)` of the scope's live, embedded facts.
pub(crate) fn semantic_files(
    rows: impl IntoIterator<Item = (String, String, Vec<f32>)>,
    vector: &[f32],
    limit: usize,
) -> Vec<RecallHit> {
    let mut best: BTreeMap<String, (f64, Vec<String>)> = BTreeMap::new();
    for (file, text, embedding) in rows {
        let Some(score) = similarity(&embedding, vector) else {
            continue;
        };
        if score <= 0.0 {
            continue;
        }
        let entry = best.entry(file).or_insert((0.0, Vec::new()));
        entry.0 = entry.0.max(score);
        if !entry.1.contains(&text) {
            entry.1.push(text);
        }
    }
    let mut hits: Vec<RecallHit> = best
        .into_iter()
        .map(|(file, (score, facts))| RecallHit { file, facts, score })
        .collect();
    sort_hits(&mut hits);
    hits.truncate(limit);
    hits
}

fn sort_hits(hits: &mut [RecallHit]) {
    hits.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| left.file.cmp(&right.file))
    });
}

/// Evidence from `(file, committed, entity)` rows: one row per memory with no
/// entity, or one per entity. `Indexed` when the commit marker is set, `Partial`
/// otherwise. Sorted by file name.
pub(crate) fn evidence(
    rows: impl IntoIterator<Item = (String, bool, Option<String>)>,
) -> Vec<FileEvidence> {
    let mut files: BTreeMap<String, (bool, Vec<String>)> = BTreeMap::new();
    for (file, indexed, entity) in rows {
        let entry = files.entry(file).or_default();
        entry.0 = indexed;
        entry.1.extend(entity);
    }
    files
        .into_iter()
        .map(|(file, (indexed, entities))| {
            let state = if indexed {
                EvidenceState::Indexed
            } else {
                EvidenceState::Partial
            };
            FileEvidence::new(file, state, entities)
        })
        .collect()
}
