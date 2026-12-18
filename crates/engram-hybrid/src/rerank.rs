//! The rerank stage of recall: fuse, then re-score the top candidates with a
//! cross-encoder (`addons.rerank`), reorder them and optionally drop the ones scoring
//! below `rerank.min_score`.
//!
//! The stage is advisory. It never fails a recall and never makes one late: every
//! problem (no budget left, a timeout, an HTTP error, a reply that does not score every
//! candidate) leaves the fused order untouched and is recorded in `legs.rerank`.

use crate::ResultItem;
use engram_config::Config;
use engram_models::rerank::RerankClient;
use engram_store::Memory;
use serde::Serialize;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

/// The part of a prompt sent as the query. Long prompts are mostly pasted context, and a
/// server with a small `--ubatch-size` refuses a pair that does not fit.
pub(crate) const QUERY_CHARS: usize = 1000;

/// What the indexer embeds of a memory's body (`engram-index`): the same text is scored.
const BODY_BYTES: usize = 1500;

/// Kept back from the prompt budget for what runs after the rerank call (building the
/// output, the hook's floor and dedup, printing). Generous on purpose: with 60 ms a
/// stalled reranker on a loaded box left the rest of the hook too little time, the
/// hook's own deadline fired, and the prompt got nothing instead of the fused order.
const RESERVE: Duration = Duration::from_millis(300);

/// The shortest deadline worth starting a call for.
const MIN_CALL: Duration = Duration::from_millis(100);

/// A candidate `rerank.min_score` removed. Kept in the output so the shadow log can show
/// what the threshold would do, and an operator can see why a memory is missing.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Dropped {
    pub file: String,
    pub rerank_score: f64,
}

/// What the stage did, besides reordering `results`.
#[derive(Debug, Default)]
pub(crate) struct Outcome {
    pub dropped: Vec<Dropped>,
    /// Wall time of the call, when one was made.
    pub elapsed_ms: Option<u64>,
}

/// The text a cross-encoder scores for one memory: what the vector indexer embeds (name,
/// description and the start of the body, each redacted first because the server may be
/// off-box), capped at `doc_chars` characters.
pub(crate) fn document_text(memory: &Memory, doc_chars: usize) -> String {
    let (name, _) = engram_secrets::redact(&memory.name);
    let (description, _) = engram_secrets::redact(&memory.description);
    let (body, _) = engram_secrets::redact(&memory.body);
    format!("{name} {description} {}", body_prefix(&body, BODY_BYTES))
        .chars()
        .take(doc_chars)
        .collect()
}

/// `engram-index`'s `truncate`: at most `max_bytes` bytes, cut on a character boundary.
fn body_prefix(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    value
        .char_indices()
        .take_while(|(index, _)| *index <= max_bytes)
        .last()
        .map(|(index, _)| &value[..index])
        .unwrap_or_default()
}

/// Rerank the first `rerank.candidates` of `results` in place.
///
/// `remaining` is what is left of the prompt budget (`None` for an explicit recall,
/// which may wait for `rerank.timeout_ms` alone). Candidates are the head of `results`;
/// anything beyond them (only when `k` exceeds `candidates`) stays behind them, unscored.
/// `memories` holds the loaded files, so no candidate is read twice.
pub(crate) async fn apply(
    config: &Config,
    query: &str,
    results: &mut Vec<ResultItem>,
    memories: &HashMap<String, Memory>,
    remaining: Option<Duration>,
    legs: &mut HashMap<String, String>,
) -> Outcome {
    let rerank = &config.rerank;
    let count = results.len().min(rerank.candidates());
    if count == 0 {
        legs.insert("rerank".into(), "skipped: no candidates".into());
        return Outcome::default();
    }
    let mut deadline = rerank.timeout();
    if let Some(remaining) = remaining {
        let usable = remaining.saturating_sub(RESERVE);
        if usable < MIN_CALL {
            legs.insert(
                "rerank".into(),
                format!(
                    "skipped: {}ms of the prompt budget left; the fused order was kept",
                    remaining.as_millis()
                ),
            );
            return Outcome::default();
        }
        deadline = deadline.min(usable);
    }
    let client = match RerankClient::new(
        rerank.endpoint_url(),
        &rerank.model,
        rerank.api_key.present(),
        deadline,
    ) {
        Ok(client) => client,
        Err(error) => {
            legs.insert(
                "rerank".into(),
                format!("fallback: {error}; the fused order was kept"),
            );
            return Outcome::default();
        }
    };
    let documents: Vec<String> = results[..count]
        .iter()
        .map(|item| match memories.get(&item.file) {
            Some(memory) => document_text(memory, rerank.doc_chars()),
            // Every result was loaded to become one; the fallback is the description.
            None => item.description.clone(),
        })
        .collect();
    // The server may be off-box: the prompt is redacted like the candidates' text.
    let query: String = engram_secrets::redact(query)
        .0
        .chars()
        .take(QUERY_CHARS)
        .collect();
    let started = Instant::now();
    let answered = client.rerank(&query, &documents).await;
    let elapsed_ms = Some(started.elapsed().as_millis() as u64);
    let scores = match answered {
        Ok(scores) => scores,
        Err(error) => {
            legs.insert(
                "rerank".into(),
                format!("fallback: {error}; the fused order was kept"),
            );
            return Outcome {
                dropped: Vec::new(),
                elapsed_ms,
            };
        }
    };
    for (item, score) in results.iter_mut().zip(&scores) {
        item.rerank_score = Some(*score);
    }
    // Best score first; equal scores keep their fused order (the sort is stable).
    results[..count].sort_by(|left, right| {
        right
            .rerank_score
            .partial_cmp(&left.rerank_score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut dropped = Vec::new();
    if let Some(min_score) = rerank.min_score() {
        let tail = results.split_off(count);
        results.retain(|item| match item.rerank_score {
            Some(score) if score < min_score => {
                dropped.push(Dropped {
                    file: item.file.clone(),
                    rerank_score: score,
                });
                false
            }
            _ => true,
        });
        results.extend(tail);
    }
    legs.insert("rerank".into(), "ok".into());
    Outcome {
        dropped,
        elapsed_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory(name: &str, description: &str, body: &str) -> Memory {
        Memory {
            file: "m.md".into(),
            name: name.into(),
            description: description.into(),
            memory_type: String::new(),
            body: body.into(),
            source_mtime: 0,
        }
    }

    /// The text is the indexer's: `name description body`, the body cut at 1500 bytes.
    #[test]
    fn the_document_is_what_the_indexer_embeds() {
        let text = document_text(&memory("n", "d", "body"), 1800);
        assert_eq!(text, "n d body");
        let long = "é".repeat(2000);
        let text = document_text(&memory("n", "d", &long), 10_000);
        let body = text.strip_prefix("n d ").unwrap();
        assert!(body.len() <= BODY_BYTES, "{}", body.len());
        assert!(body.chars().all(|ch| ch == 'é'));
    }

    #[test]
    fn the_document_is_capped_in_characters_and_redacted() {
        let text = document_text(&memory("name", "desc", &"lorem ipsum ".repeat(500)), 300);
        assert_eq!(text.chars().count(), 300);
        let secret = "sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let text = document_text(&memory("n", "d", &format!("token {secret} end")), 1800);
        assert!(!text.contains(secret), "{text}");
        // multi-byte text is cut on a character, not a byte
        let text = document_text(&memory("é", "é", &"é".repeat(400)), 301);
        assert_eq!(text.chars().count(), 301);
    }

    fn item(file: &str) -> ResultItem {
        ResultItem {
            file: file.into(),
            name: file.into(),
            description: String::new(),
            sources: vec!["keyword".into()],
            facts: Vec::new(),
            cosine: None,
            cosine_at_most: None,
            rerank_score: None,
        }
    }

    fn config(yaml: &str) -> Config {
        serde_yaml::from_str(yaml).unwrap()
    }

    /// Under the reserve and the shortest useful call, no request is made (the url
    /// would refuse one anyway: the answer would be a transport error, not a skip).
    #[tokio::test]
    async fn too_little_budget_skips_the_call() {
        let config = config("addons: {rerank: llama_cpp}\nrerank: {url: 'http://127.0.0.1:1'}\n");
        for remaining in [0, 59, 300, 340, 399] {
            let mut results = vec![item("a.md"), item("b.md")];
            let mut legs = HashMap::new();
            let outcome = apply(
                &config,
                "q",
                &mut results,
                &HashMap::new(),
                Some(Duration::from_millis(remaining)),
                &mut legs,
            )
            .await;
            assert!(
                legs["rerank"].starts_with("skipped: "),
                "{remaining}ms: {:?}",
                legs
            );
            assert!(outcome.elapsed_ms.is_none());
            assert_eq!(results.len(), 2);
            assert!(results.iter().all(|item| item.rerank_score.is_none()));
        }
        // 400ms leaves a 100ms call: it is attempted (and fails against the dead port)
        let mut results = vec![item("a.md")];
        let mut legs = HashMap::new();
        apply(
            &config,
            "q",
            &mut results,
            &HashMap::new(),
            Some(Duration::from_millis(400)),
            &mut legs,
        )
        .await;
        assert!(legs["rerank"].starts_with("fallback: "), "{legs:?}");
    }

    #[tokio::test]
    async fn no_candidates_is_reported_not_called() {
        let config = config("addons: {rerank: llama_cpp}\nrerank: {url: 'http://127.0.0.1:1'}\n");
        let mut legs = HashMap::new();
        apply(
            &config,
            "q",
            &mut Vec::new(),
            &HashMap::new(),
            None,
            &mut legs,
        )
        .await;
        assert_eq!(legs["rerank"], "skipped: no candidates");
    }
}
