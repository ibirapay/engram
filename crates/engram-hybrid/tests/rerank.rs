//! The rerank stage of recall against a fake local rerank server: reordering, the
//! `min_score` drop, every fallback (timeout, HTTP error, malformed reply, no budget),
//! the budget of the prompt hook, and that a disabled reranker changes nothing.
//!
//! No live server is involved: the fake is an axum router on 127.0.0.1:0, the same
//! pattern the Qdrant fakes in `src/lib.rs` use.

use axum::{
    Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
};
use engram_config::Config;
use engram_hybrid::{Output, recall, recall_fast, recall_fast_pool};
use engram_tenant::Tenant;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// What the fake server answers.
#[derive(Clone)]
enum Reply {
    /// 200 with this JSON.
    Json(Value),
    /// 200 with this raw body.
    Raw(&'static str),
    /// This status, no body.
    Status(u16),
    /// Wait, then answer with the inner reply.
    After(Duration, Box<Reply>),
}

type Handler = Arc<dyn Fn(&Value) -> Reply + Send + Sync>;
/// Each request body, with its `Authorization` header.
type Seen = Arc<Mutex<Vec<(Value, Option<String>)>>>;

#[derive(Clone)]
struct Fake {
    handler: Handler,
    seen: Seen,
}

struct Server {
    url: String,
    seen: Seen,
}

impl Server {
    fn requests(&self) -> Vec<Value> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.0.clone())
            .collect()
    }
    fn auth(&self) -> Vec<Option<String>> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.1.clone())
            .collect()
    }
}

async fn respond(reply: Reply) -> axum::response::Response {
    match reply {
        Reply::Json(value) => axum::Json(value).into_response(),
        Reply::Raw(text) => text.into_response(),
        Reply::Status(code) => StatusCode::from_u16(code).unwrap().into_response(),
        Reply::After(wait, inner) => {
            tokio::time::sleep(wait).await;
            Box::pin(respond(*inner)).await
        }
    }
}

async fn serve(handler: impl Fn(&Value) -> Reply + Send + Sync + 'static) -> Server {
    let fake = Fake {
        handler: Arc::new(handler),
        seen: Arc::default(),
    };
    let seen = fake.seen.clone();
    let app = Router::new()
        .route(
            "/v1/rerank",
            post(
                |State(fake): State<Fake>, headers: HeaderMap, body: axum::Json<Value>| async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_string);
                    fake.seen.lock().unwrap().push((body.0.clone(), auth));
                    respond((fake.handler)(&body.0)).await
                },
            ),
        )
        .with_state(fake);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Server {
        url: format!("http://127.0.0.1:{port}"),
        seen,
    }
}

/// A reply scoring each document by the marker its name carries: `m3` is the best.
fn scores_by_name(table: &'static [(&'static str, f64)]) -> impl Fn(&Value) -> Reply {
    move |request| {
        let results: Vec<Value> = request["documents"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(index, document)| {
                let name = document.as_str().unwrap().split(' ').next().unwrap();
                let score = table
                    .iter()
                    .find(|(marker, _)| *marker == name)
                    .map_or(-100.0, |(_, score)| *score);
                json!({"index": index, "relevance_score": score})
            })
            .collect();
        Reply::Json(json!({"results": results}))
    }
}

/// Four memories that all match the query "gateway"; BM25 prefers m1, then m2, m3, m4
/// (the more often the word occurs the better).
const MEMORIES: [(&str, &str); 4] = [
    ("m1", "gateway gateway gateway gateway resolves names"),
    ("m2", "gateway gateway gateway routes traffic"),
    ("m3", "gateway gateway answers questions"),
    ("m4", "gateway once"),
];
const QUERY: &str = "gateway";

struct Store {
    dir: PathBuf,
    config: PathBuf,
}

impl Drop for Store {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

fn scratch(label: &str) -> PathBuf {
    let shm = Path::new("/dev/shm");
    let base = if shm.is_dir() {
        shm.to_path_buf()
    } else {
        std::env::temp_dir()
    };
    base.join(format!(
        "engram-hybrid-rerank-{label}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ))
}

/// A store holding `MEMORIES` and an `engram.yaml` of `yaml` plus the legs that need no
/// service.
fn store(label: &str, yaml: &str) -> Store {
    let dir = scratch(label);
    let memory = dir.join("projects/-test/memory");
    std::fs::create_dir_all(&memory).unwrap();
    for (name, body) in MEMORIES {
        std::fs::write(
            memory.join(format!("{name}.md")),
            format!("---\nname: {name}\ndescription: about {name}\n---\n{body}\n"),
        )
        .unwrap();
    }
    let config = dir.join("engram.yaml");
    std::fs::write(
        &config,
        format!("graph: {{backend: sqlite}}\nvector_store: {{enabled: false}}\n{yaml}\n"),
    )
    .unwrap();
    Store { dir, config }
}

/// The `addons` and `rerank` keys for a server, with `extra` inside the `rerank:` block.
fn rerank_yaml(url: &str, extra: &str) -> String {
    format!("addons: {{rerank: llama_cpp}}\nrerank: {{url: '{url}', {extra}}}\n")
}

fn tenant() -> Tenant {
    Tenant::resolve(
        &serde_yaml::from_str::<Config>("backend: ollama\n").unwrap(),
        None,
    )
    .unwrap()
}

async fn full(store: &Store, k: usize) -> Output {
    recall(&store.config, &tenant(), "-test", QUERY, k)
        .await
        .unwrap()
}

async fn fast(store: &Store, k: usize) -> Output {
    recall_fast(&store.config, &tenant(), "-test", QUERY, k)
        .await
        .unwrap()
}

async fn pool(store: &Store, k: usize) -> Output {
    recall_fast_pool(&store.config, &tenant(), "-test", QUERY, k)
        .await
        .unwrap()
}

fn files(output: &Output) -> Vec<&str> {
    output
        .results
        .iter()
        .map(|item| item.file.as_str())
        .collect()
}

fn scores(output: &Output) -> Vec<Option<f64>> {
    output
        .results
        .iter()
        .map(|item| item.rerank_score)
        .collect()
}

/// The order the keyword leg alone gives, with no reranker anywhere.
async fn baseline() -> Vec<String> {
    let plain = store("baseline", "");
    let output = full(&plain, 4).await;
    assert!(!output.legs.contains_key("rerank"), "{:?}", output.legs);
    files(&output).into_iter().map(String::from).collect()
}

const BEST_LAST_FIRST: &[(&str, f64)] = &[("m4", 9.0), ("m3", 5.0), ("m2", 1.0), ("m1", -2.0)];

#[tokio::test]
async fn the_fused_candidates_are_reordered_by_the_reranker_score() {
    let plain = baseline().await;
    assert_eq!(
        plain,
        ["m1.md", "m2.md", "m3.md", "m4.md"],
        "BM25 prefers more occurrences"
    );

    let server = serve(scores_by_name(BEST_LAST_FIRST)).await;
    let with = store(
        "reorder",
        &rerank_yaml(&server.url, "model: bge-reranker-v2-m3, api_key: sekrit"),
    );
    let output = full(&with, 4).await;
    assert_eq!(files(&output), ["m4.md", "m3.md", "m2.md", "m1.md"]);
    assert_eq!(
        scores(&output),
        [Some(9.0), Some(5.0), Some(1.0), Some(-2.0)]
    );
    assert_eq!(output.legs["rerank"], "ok");
    assert!(output.rerank_ms.is_some());
    assert!(output.rerank_dropped.is_empty());

    // the request is the documented Jina-style shape, in fused order
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request["query"], QUERY);
    assert_eq!(request["model"], "bge-reranker-v2-m3");
    assert_eq!(request["top_n"], 4);
    let documents: Vec<&str> = request["documents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d.as_str().unwrap())
        .collect();
    assert_eq!(documents.len(), 4);
    // the text the vector indexer embeds: name, description, body
    assert_eq!(
        documents[0],
        "m1 about m1 gateway gateway gateway gateway resolves names\n"
    );
    assert!(documents[3].starts_with("m4 about m4 gateway once"));
    assert_eq!(server.auth(), [Some("Bearer sekrit".to_string())]);

    // the JSON the MCP tool and the CLI print gains the field and nothing else changed
    let json = serde_json::to_value(&output).unwrap();
    assert_eq!(json["results"][0]["rerank_score"], 9.0);
    assert_eq!(json["legs"]["rerank"], "ok");
    assert!(json["rerank_ms"].is_number());
    assert!(json.get("rerank_dropped").is_none());
}

#[tokio::test]
async fn fast_recall_reranks_too_and_the_pool_is_cut_to_k_by_the_caller() {
    let server = serve(scores_by_name(BEST_LAST_FIRST)).await;
    let with = store("fast", &rerank_yaml(&server.url, "candidates: 4"));
    let wide = pool(&with, 2).await;
    // the hook's view: every reranked candidate, best first, so its floor can pick
    assert_eq!(files(&wide), ["m4.md", "m3.md", "m2.md", "m1.md"]);
    assert_eq!(wide.legs["rerank"], "ok");
    let cut = fast(&with, 2).await;
    assert_eq!(files(&cut), ["m4.md", "m3.md"]);
    let cut = full(&with, 3).await;
    assert_eq!(files(&cut), ["m4.md", "m3.md", "m2.md"]);
}

#[tokio::test]
async fn only_the_configured_candidates_are_reranked_and_the_rest_follow_unscored() {
    // k = 4 but candidates = 3: the fourth fused result is not sent, and stays last
    let server = serve(scores_by_name(BEST_LAST_FIRST)).await;
    let with = store("candidates", &rerank_yaml(&server.url, "candidates: 3"));
    let output = full(&with, 4).await;
    assert_eq!(
        server.requests()[0]["documents"].as_array().unwrap().len(),
        3
    );
    assert_eq!(files(&output), ["m3.md", "m2.md", "m1.md", "m4.md"]);
    assert_eq!(scores(&output), [Some(5.0), Some(1.0), Some(-2.0), None]);

    // k below candidates still scores `candidates`, then keeps k
    let server = serve(scores_by_name(BEST_LAST_FIRST)).await;
    let with = store(
        "candidates-wide",
        &rerank_yaml(&server.url, "candidates: 4"),
    );
    let output = full(&with, 1).await;
    assert_eq!(
        server.requests()[0]["documents"].as_array().unwrap().len(),
        4
    );
    assert_eq!(files(&output), ["m4.md"]);
}

#[tokio::test]
async fn min_score_drops_the_candidates_below_it_and_says_which() {
    let server = serve(scores_by_name(BEST_LAST_FIRST)).await;
    let with = store("min-score", &rerank_yaml(&server.url, "min_score: 1.0"));
    let output = full(&with, 4).await;
    // the boundary is kept: 1.0 >= 1.0
    assert_eq!(files(&output), ["m4.md", "m3.md", "m2.md"]);
    assert_eq!(output.rerank_dropped.len(), 1);
    assert_eq!(output.rerank_dropped[0].file, "m1.md");
    assert_eq!(output.rerank_dropped[0].rerank_score, -2.0);
    let json = serde_json::to_value(&output).unwrap();
    assert_eq!(
        json["rerank_dropped"],
        json!([{"file": "m1.md", "rerank_score": -2.0}])
    );

    // everything below the threshold: an off-topic prompt injects nothing
    let server = serve(scores_by_name(BEST_LAST_FIRST)).await;
    let with = store("min-score-all", &rerank_yaml(&server.url, "min_score: 50"));
    let output = pool(&with, 4).await;
    assert!(output.results.is_empty());
    assert_eq!(output.rerank_dropped.len(), 4);
    assert_eq!(output.legs["rerank"], "ok");
}

/// Every way the call can go wrong leaves exactly the order recall had without a
/// reranker, says why in `legs.rerank`, and never fails the recall.
#[tokio::test]
async fn every_failure_falls_back_to_the_fused_order_and_records_why() {
    let plain = baseline().await;
    let cases: Vec<(&str, Reply, &str)> = vec![
        (
            "http-500",
            Reply::Status(500),
            "fallback: rerank server returned HTTP 500",
        ),
        (
            "http-404",
            Reply::Status(404),
            "fallback: rerank server returned HTTP 404",
        ),
        (
            "not-json",
            Reply::Raw("<html>nope</html>"),
            "fallback: malformed rerank reply: the reply is not JSON",
        ),
        (
            "no-results",
            Reply::Json(json!({"error": "bad"})),
            "fallback: malformed rerank reply: no `results`",
        ),
        (
            "partial",
            Reply::Json(json!({"results": [{"index": 0, "relevance_score": 1.0}]})),
            "fallback: malformed rerank reply: 1 scores for 4 documents",
        ),
        (
            "duplicate",
            Reply::Json(json!({"results": [
                {"index": 0, "relevance_score": 1.0}, {"index": 0, "relevance_score": 1.0},
                {"index": 2, "relevance_score": 1.0}, {"index": 3, "relevance_score": 1.0}]})),
            "fallback: malformed rerank reply: index 0 is scored twice",
        ),
        (
            "text-score",
            Reply::Json(json!({"results": [
                {"index": 0, "relevance_score": "high"}, {"index": 1, "relevance_score": 1.0},
                {"index": 2, "relevance_score": 1.0}, {"index": 3, "relevance_score": 1.0}]})),
            "fallback: malformed rerank reply: entry 0 has no numeric",
        ),
    ];
    for (label, reply, why) in cases {
        let server = serve(move |_| reply.clone()).await;
        let with = store(label, &rerank_yaml(&server.url, "min_score: 0"));
        let output = full(&with, 4).await;
        assert_eq!(files(&output), plain, "{label}");
        assert!(scores(&output).iter().all(Option::is_none), "{label}");
        assert!(
            output.legs["rerank"].starts_with(why),
            "{label}: {}",
            output.legs["rerank"]
        );
        assert!(
            output.legs["rerank"].ends_with("the fused order was kept"),
            "{label}"
        );
        // min_score never drops what was not scored
        assert!(output.rerank_dropped.is_empty(), "{label}");
        assert_eq!(server.requests().len(), 1, "{label}: one try, no retry");
    }
}

#[tokio::test]
async fn a_server_that_is_down_or_unconfigured_never_fails_the_recall() {
    let plain = baseline().await;
    // nothing listens on port 1
    let with = store(
        "down",
        &rerank_yaml("http://127.0.0.1:1", "timeout_ms: 500"),
    );
    let output = full(&with, 4).await;
    assert_eq!(files(&output), plain);
    let why = &output.legs["rerank"];
    assert!(why.starts_with("fallback: rerank request failed"), "{why}");
    assert!(
        !why.contains("127.0.0.1"),
        "the address is not repeated: {why}"
    );

    // selected with no url
    let with = store("no-url", "addons: {rerank: llama_cpp}\n");
    let output = full(&with, 4).await;
    assert_eq!(files(&output), plain);
    assert_eq!(
        output.legs["rerank"],
        "off: addons.rerank is llama_cpp but rerank.url is not set; reranking is off until it is"
    );

    // an add-on name that does not exist: reported like an unknown graph add-on
    let with = store(
        "unknown",
        "addons: {rerank: cohere}\nrerank: {url: 'http://127.0.0.1:1'}\n",
    );
    let output = full(&with, 4).await;
    assert_eq!(files(&output), plain);
    assert_eq!(
        output.legs["rerank"],
        "off: addons.rerank: unknown rerank add-on 'cohere' (known: none, llama_cpp); reranking is off until it is fixed"
    );
}

#[tokio::test]
async fn a_slow_server_costs_the_timeout_and_no_more() {
    let plain = baseline().await;
    let server = serve(|_| {
        Reply::After(
            Duration::from_secs(10),
            Box::new(Reply::Json(json!({"results": []}))),
        )
    })
    .await;
    let with = store("timeout", &rerank_yaml(&server.url, "timeout_ms: 300"));
    let started = Instant::now();
    let output = full(&with, 4).await;
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    assert_eq!(files(&output), plain);
    assert_eq!(
        output.legs["rerank"],
        "fallback: timed out after 300ms; the fused order was kept"
    );
}

/// The hook's budget (`recall.inject.timeout_ms`) is the ceiling: the rerank deadline is
/// what the legs left of it, less a reserve, whatever `rerank.timeout_ms` says.
#[tokio::test]
async fn the_hook_budget_caps_the_rerank_deadline() {
    let plain = baseline().await;
    let server =
        serve(|_| Reply::After(Duration::from_secs(10), Box::new(Reply::Status(200)))).await;
    let with = store(
        "budget",
        &format!(
            "recall: {{inject: {{timeout_ms: 700}}}}\n{}",
            rerank_yaml(&server.url, "timeout_ms: 20000")
        ),
    );
    let started = Instant::now();
    let output = pool(&with, 4).await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(700),
        "over the 700ms budget: {elapsed:?}"
    );
    assert_eq!(files(&output), plain);
    let why = &output.legs["rerank"];
    assert!(why.starts_with("fallback: timed out after "), "{why}");
    let waited: u64 = why
        .trim_start_matches("fallback: timed out after ")
        .split("ms")
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(waited <= 640, "the deadline is capped by the budget: {why}");
}

/// With the add-on off (absent, `none`, or a stray `rerank:` block without it) the
/// output is byte for byte what it was before the add-on existed.
#[tokio::test]
async fn a_disabled_reranker_changes_nothing() {
    let server = serve(scores_by_name(BEST_LAST_FIRST)).await;
    let bare = store("off-bare", "");
    let none = store(
        "off-none",
        &format!(
            "addons: {{rerank: none}}\n{}",
            rerank_yaml(&server.url, "min_score: 99").replace("addons: {rerank: llama_cpp}\n", "")
        ),
    );
    let block_only = store(
        "off-block",
        &format!(
            "rerank: {{url: '{}', min_score: 99, candidates: 2}}\n",
            server.url
        ),
    );
    let falsy = store("off-false", "addons: {rerank: false}\n");
    let blank = store("off-blank", "addons: {rerank: '  '}\n");
    for (label, other) in [
        ("none", &none),
        ("block-only", &block_only),
        ("false", &falsy),
        ("blank", &blank),
    ] {
        for k in [1, 2, 4, 6] {
            let want = serde_json::to_value(&full(&bare, k).await).unwrap();
            let got = serde_json::to_value(&full(other, k).await).unwrap();
            assert_eq!(got, want, "{label} k={k} full");
        }
        // the fast paths too, and the pool is exactly k results
        let want = serde_json::to_value(&fast(&bare, 3).await).unwrap();
        assert_eq!(
            serde_json::to_value(&fast(other, 3).await).unwrap(),
            want,
            "{label} fast"
        );
        assert_eq!(
            serde_json::to_value(&pool(other, 3).await).unwrap(),
            want,
            "{label} pool"
        );
    }
    let text = serde_json::to_string(&full(&bare, 4).await).unwrap();
    assert!(
        !text.contains("rerank"),
        "nothing rerank-shaped in today's output: {text}"
    );
    assert!(
        server.requests().is_empty(),
        "a disabled reranker makes no call"
    );
}

/// The prompt goes to the rerank server redacted, like the candidates' text.
#[tokio::test]
async fn the_prompt_is_redacted_before_it_is_sent() {
    let server = serve(scores_by_name(BEST_LAST_FIRST)).await;
    let with = store("redact", &rerank_yaml(&server.url, ""));
    let secret = "sk-proj-abcdefghijklmnopqrstuvwxyz1234";
    recall(
        &with.config,
        &tenant(),
        "-test",
        &format!("gateway api_key={secret}"),
        4,
    )
    .await
    .unwrap();
    let sent = server.requests()[0]["query"].as_str().unwrap().to_string();
    assert!(sent.starts_with("gateway"), "{sent}");
    assert!(!sent.contains(secret), "{sent}");
}
