//! The rerank HTTP client (`addons.rerank: llama_cpp`).
//!
//! One call scores a query against N candidate texts with a cross-encoder and returns
//! one relevance score per candidate, in the order the candidates were sent. The wire
//! shape is the Jina/Cohere one that `llama-server --reranking` also speaks:
//!
//! ```text
//! POST <base>/v1/rerank
//! {"model": "...", "query": "...", "documents": ["...", ...], "top_n": N,
//!  "return_documents": false}
//! ```
//!
//! and the accepted replies are any of
//!
//! ```text
//! {"results": [{"index": 0, "relevance_score": 3.2}, ...]}   llama-server, Jina, Cohere
//! {"results": [{"index": 0, "score": 3.2}, ...]}
//! {"data":    [{"index": 0, "relevance_score": 3.2}, ...]}
//! [{"index": 0, "score": 3.2}, ...]                          a bare list (TEI-style)
//! ```
//!
//! in any order, with `relevance_score` or `score` as the number. The reply must score
//! every candidate exactly once: a missing, repeated or out-of-range index, a missing
//! score or a non-number is a malformed reply, never a partial ranking. Scores are
//! passed through untouched: their scale is the server's.
//!
//! Every failure is a [`RerankError`] whose text says what happened without carrying
//! the request, the credentials or the reply body, because recall records it in
//! `legs.rerank` and falls back to the fused order.

use reqwest::Client;
use serde_json::Value;
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RerankError {
    #[error("invalid rerank endpoint: {0}")]
    Endpoint(String),
    #[error("timed out after {0}ms")]
    Timeout(u128),
    #[error("rerank server returned HTTP {0}")]
    Status(u16),
    #[error("rerank request failed: {0}")]
    Transport(String),
    #[error("malformed rerank reply: {0}")]
    Malformed(String),
}

#[derive(Clone)]
pub struct RerankClient {
    endpoint: String,
    model: String,
    api_key: Option<String>,
    timeout: Duration,
    client: Client,
}

/// The rerank endpoint for a configured URL: a URL already ending in `/rerank` is used
/// as is, one ending in `/v1` gets `/rerank`, and a bare host gets `/v1/rerank`.
pub fn endpoint_for(url: &str) -> Result<String, RerankError> {
    let url = url.trim().trim_end_matches('/');
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(RerankError::Endpoint(
            "expected an absolute HTTP(S) URL".into(),
        ));
    }
    Ok(if url.ends_with("/rerank") {
        url.to_string()
    } else if url.ends_with("/v1") {
        format!("{url}/rerank")
    } else {
        format!("{url}/v1/rerank")
    })
}

impl RerankClient {
    /// `timeout` bounds the whole call (connect, send and read). An empty `model` is
    /// left out of the request; an empty or blank `api_key` sends no credentials.
    pub fn new(
        url: &str,
        model: &str,
        api_key: Option<&str>,
        timeout: Duration,
    ) -> Result<Self, RerankError> {
        let endpoint = endpoint_for(url)?;
        let client = Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|error| RerankError::Transport(error.without_url().to_string()))?;
        Ok(Self {
            endpoint,
            model: model.trim().to_string(),
            api_key: api_key
                .map(str::trim)
                .filter(|key| !key.is_empty())
                .map(str::to_string),
            timeout,
            client,
        })
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// One relevance score per document, in the order `documents` were given.
    pub async fn rerank(&self, query: &str, documents: &[String]) -> Result<Vec<f64>, RerankError> {
        if documents.is_empty() {
            return Ok(Vec::new());
        }
        let mut body = serde_json::json!({
            "query": query,
            "documents": documents,
            "top_n": documents.len(),
            "return_documents": false,
        });
        if !self.model.is_empty() {
            body["model"] = Value::String(self.model.clone());
        }
        let mut request = self.client.post(&self.endpoint).json(&body);
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
        // reqwest's own timeout covers the same span; this one also bounds a reply that
        // trickles in, and gives the failure one spelling.
        let answered = tokio::time::timeout(self.timeout, async {
            let response = request.send().await?;
            let status = response.status();
            if !status.is_success() {
                return Ok(Err(RerankError::Status(status.as_u16())));
            }
            Ok::<_, reqwest::Error>(Ok(response.bytes().await?))
        })
        .await;
        let bytes = match answered {
            Err(_) => return Err(RerankError::Timeout(self.timeout.as_millis())),
            Ok(Err(error)) if error.is_timeout() => {
                return Err(RerankError::Timeout(self.timeout.as_millis()));
            }
            // `without_url`: the error text must not repeat the endpoint
            Ok(Err(error)) => {
                return Err(RerankError::Transport(error.without_url().to_string()));
            }
            Ok(Ok(Err(error))) => return Err(error),
            Ok(Ok(Ok(bytes))) => bytes,
        };
        let reply: Value = serde_json::from_slice(&bytes)
            .map_err(|_| RerankError::Malformed("the reply is not JSON".into()))?;
        parse_reply(&reply, documents.len())
    }
}

/// The scores of a reply to a request with `count` documents, in document order.
pub fn parse_reply(reply: &Value, count: usize) -> Result<Vec<f64>, RerankError> {
    let malformed = |what: String| RerankError::Malformed(what);
    let entries = match reply {
        Value::Array(entries) => entries,
        Value::Object(map) => match map.get("results").or_else(|| map.get("data")) {
            Some(Value::Array(entries)) => entries,
            _ => {
                return Err(malformed(
                    "no `results` (or `data`) list in the reply".into(),
                ));
            }
        },
        _ => {
            return Err(malformed(
                "the reply is neither a list nor an object".into(),
            ));
        }
    };
    if entries.len() != count {
        return Err(malformed(format!(
            "{} scores for {count} documents",
            entries.len()
        )));
    }
    let mut scores: Vec<Option<f64>> = vec![None; count];
    for entry in entries {
        let index = entry
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|index| usize::try_from(index).ok())
            .ok_or_else(|| malformed("an entry has no integer `index`".into()))?;
        let score = entry
            .get("relevance_score")
            .or_else(|| entry.get("score"))
            .and_then(Value::as_f64)
            .filter(|score| score.is_finite())
            .ok_or_else(|| {
                malformed(format!(
                    "entry {index} has no numeric `relevance_score` or `score`"
                ))
            })?;
        match scores.get_mut(index) {
            None => return Err(malformed(format!("index {index} is out of range"))),
            Some(slot @ None) => *slot = Some(score),
            Some(Some(_)) => return Err(malformed(format!("index {index} is scored twice"))),
        }
    }
    // `count` distinct in-range indices over `count` entries leaves no gap.
    Ok(scores.into_iter().flatten().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_endpoint_is_built_from_a_base_url_or_a_full_one() {
        for (given, want) in [
            ("http://h:8082", "http://h:8082/v1/rerank"),
            ("http://h:8082/", "http://h:8082/v1/rerank"),
            ("http://h:8082/v1", "http://h:8082/v1/rerank"),
            ("http://h:8082/v1/", "http://h:8082/v1/rerank"),
            ("http://h:8082/v1/rerank", "http://h:8082/v1/rerank"),
            ("https://h/rerank", "https://h/rerank"),
            (" http://h:8082 ", "http://h:8082/v1/rerank"),
        ] {
            assert_eq!(endpoint_for(given).unwrap(), want, "{given}");
        }
        assert!(endpoint_for("h:8082").is_err());
        assert!(endpoint_for("").is_err());
        assert!(endpoint_for("ftp://h").is_err());
    }

    #[test]
    fn every_documented_reply_shape_parses_and_comes_back_in_document_order() {
        let shuffled = json!([{"index": 2, "score": 0.1}, {"index": 0, "score": 0.9}, {"index": 1, "score": 0.5}]);
        for reply in [
            json!({"results": [{"index": 2, "relevance_score": 0.1}, {"index": 0, "relevance_score": 0.9}, {"index": 1, "relevance_score": 0.5}]}),
            json!({"results": [{"index": 2, "score": 0.1}, {"index": 0, "score": 0.9}, {"index": 1, "score": 0.5}]}),
            json!({"data": [{"index": 2, "relevance_score": 0.1}, {"index": 0, "relevance_score": 0.9}, {"index": 1, "relevance_score": 0.5}]}),
            shuffled,
        ] {
            assert_eq!(parse_reply(&reply, 3).unwrap(), [0.9, 0.5, 0.1], "{reply}");
        }
        // integers and negative logits are scores too; extra fields are ignored
        let reply = json!({"model": "m", "usage": {}, "results": [
            {"index": 0, "relevance_score": -7, "document": {"text": "x"}},
            {"index": 1, "relevance_score": 4}]});
        assert_eq!(parse_reply(&reply, 2).unwrap(), [-7.0, 4.0]);
    }

    #[test]
    fn a_reply_that_does_not_score_every_document_once_is_malformed() {
        for (reply, why) in [
            (json!({}), "no list"),
            (json!("x"), "a string"),
            (json!(null), "null"),
            (json!({"results": "x"}), "results not a list"),
            (json!({"results": []}), "empty for 2 documents"),
            (json!({"results": [{"index": 0, "score": 1}]}), "short"),
            (
                json!({"results": [{"index": 0, "score": 1}, {"index": 1, "score": 1}, {"index": 1, "score": 1}]}),
                "long",
            ),
            (
                json!({"results": [{"index": 0, "score": 1}, {"index": 0, "score": 2}]}),
                "duplicate index",
            ),
            (
                json!({"results": [{"index": 0, "score": 1}, {"index": 2, "score": 2}]}),
                "out of range",
            ),
            (
                json!({"results": [{"index": -1, "score": 1}, {"index": 1, "score": 2}]}),
                "negative index",
            ),
            (
                json!({"results": [{"index": 0.5, "score": 1}, {"index": 1, "score": 2}]}),
                "fractional index",
            ),
            (
                json!({"results": [{"index": 0, "score": 1}, {"score": 2}]}),
                "no index",
            ),
            (
                json!({"results": [{"index": 0, "score": 1}, {"index": 1}]}),
                "no score",
            ),
            (
                json!({"results": [{"index": 0, "score": 1}, {"index": 1, "score": "high"}]}),
                "text score",
            ),
            (
                json!({"results": [{"index": 0, "score": 1}, {"index": 1, "score": null}]}),
                "null score",
            ),
        ] {
            assert!(
                matches!(parse_reply(&reply, 2), Err(RerankError::Malformed(_))),
                "{why}: {reply}"
            );
        }
    }

    #[tokio::test]
    async fn no_documents_is_no_call() {
        let client =
            RerankClient::new("http://127.0.0.1:1", "", None, Duration::from_millis(50)).unwrap();
        assert_eq!(client.rerank("q", &[]).await.unwrap(), Vec::<f64>::new());
    }

    #[tokio::test]
    async fn a_refused_connection_is_a_transport_error_without_the_address() {
        let client =
            RerankClient::new("http://127.0.0.1:1", "", None, Duration::from_millis(500)).unwrap();
        let error = client.rerank("q", &["a".into()]).await.unwrap_err();
        assert!(matches!(error, RerankError::Transport(_)), "{error:?}");
        assert!(!error.to_string().contains("127.0.0.1"), "{error}");
    }
}
