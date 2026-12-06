//! Recall orchestration: the keyword, vector and graph legs, and their fusion.
//!
//! The graph leg reads the SQLite native graph (the `sqlite` graph add-on); the keyword
//! leg reads the persistent keyword index; the vector leg reads Qdrant. With the
//! `graphiti` feature the Graphiti add-on can replace the fusion with its own ranking
//! (see [`graphiti`]).

#[cfg(feature = "graphiti")]
mod graphiti;
pub mod observe;
mod rerank;

pub use rerank::Dropped;

use engram_config::{Config, RerankState};
use engram_graph::{Capability, GraphAddon, GraphClient, GraphError};

// The registry's `compiled` flag for the Graphiti add-on must equal the Cargo feature
// this crate was built with. `graphiti` forwards to engram-graph (and through it to
// engram-addons), so the two only diverge if someone enables a downstream feature
// directly (`-p engram-hybrid --features engram-graph/graphiti`); that now fails to
// compile instead of leaving `graphiti_mode` reachable with no Graphiti leg behind it.
const _: () = assert!(GraphAddon::Graphiti.is_compiled() == cfg!(feature = "graphiti"));

use engram_models::OpenAiCompatibleClient;
use engram_retrieval::index::KeywordIndex;
use engram_retrieval::{bm25, rrf, rrf_weighted};
use engram_store::{Memory, load, load_file};
use engram_tenant::{GraphScope, Tenant};
use engram_vector::{Corpus, Scope, VectorStore};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::Duration,
};

#[derive(Debug, Serialize)]
pub struct ResultItem {
    pub file: String,
    pub name: String,
    pub description: String,
    pub sources: Vec<String>,
    /// The facts that led to THIS memory.
    ///
    /// Facts are kept per memory. Flattening everything into one global list throws
    /// away the attribution: a caller could see twelve facts and not know which
    /// memory any of them came from.
    pub facts: Vec<String>,
    /// Cosine similarity between the query and this memory, when the vector leg
    /// scored it (it keeps scores for a wider window than the files that vote).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cosine: Option<f64>,
    /// When the vector leg answered without scoring this memory: its cosine is at most
    /// this (the window's lowest score, or the Qdrant threshold) — if it is indexed at
    /// all. Absent when nothing can be said (the leg did not answer, or it returned
    /// every indexed memory in scope and this one was not among them).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cosine_at_most: Option<f64>,
    /// The cross-encoder's relevance score for the query and this memory, in the
    /// reranker's own scale, when `addons.rerank` scored it. Absent when reranking is
    /// off, failed or timed out (then `legs.rerank` says why), or when the memory ranked
    /// beyond `rerank.candidates`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rerank_score: Option<f64>,
}

#[derive(Debug, Default, Serialize)]
pub struct Output {
    pub query: String,
    pub results: Vec<ResultItem>,
    /// Every fact from the graph leg, deduped — retained for callers that just
    /// want context. Per-record attribution lives on each [`ResultItem`].
    pub facts: Vec<String>,
    /// Related memories (1 hop). Kept in the response contract; the SQLite graph does
    /// not produce them, so it is empty.
    pub neighbours: Vec<String>,
    pub legs: HashMap<String, String>,
    /// Candidates `rerank.min_score` removed, with their scores. Absent unless it
    /// removed something.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rerank_dropped: Vec<Dropped>,
    /// How long the rerank call took, when one was made.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rerank_ms: Option<u64>,
    /// What this recall measured about itself (per-leg latency and hit counts), for the
    /// `log` observe add-on. Not part of the response contract.
    #[serde(skip)]
    pub trace: observe::RecallTrace,
}

/// What the graph leg produced.
struct GraphLeg {
    files: Vec<String>,
    /// file -> facts, so attribution survives fusion.
    facts_by_file: HashMap<String, Vec<String>>,
    /// Facts not attributable to a single file (the native token leg).
    loose_facts: Vec<String>,
    /// 1-hop related memory names, when the backend reports them.
    neighbours: Vec<String>,
}

impl GraphLeg {
    fn empty() -> Self {
        Self {
            files: Vec::new(),
            facts_by_file: HashMap::new(),
            loose_facts: Vec::new(),
            neighbours: Vec::new(),
        }
    }

    /// All facts, deduped, for `Output::facts`.
    fn all_facts(&self) -> Vec<String> {
        let mut facts: Vec<String> = self
            .facts_by_file
            .values()
            .flatten()
            .chain(self.loose_facts.iter())
            .cloned()
            .collect();
        facts.sort();
        facts.dedup();
        facts
    }
}

pub async fn recall(
    config_path: &Path,
    tenant: &Tenant,
    slug: &str,
    query: &str,
    k: usize,
) -> Result<Output, String> {
    let config = Config::load(config_path).map_err(|error| error.to_string())?;
    let mut output = recall_with_config(config, config_path, tenant, slug, query, k).await?;
    // With a reranker the pipeline works on a wider pool than `k`; the caller asked
    // for `k`.
    output.results.truncate(k);
    Ok(output)
}

/// Recall for the prompt hook: the cheap legs only.
///
/// Fast mode runs the keyword index and the vector leg, plus ONE graph fact query,
/// so a prompt stays well inside its 2.5s budget.
pub async fn recall_fast(
    config_path: &Path,
    tenant: &Tenant,
    slug: &str,
    query: &str,
    k: usize,
) -> Result<Output, String> {
    let mut output = recall_fast_pool(config_path, tenant, slug, query, k).await?;
    output.results.truncate(k);
    Ok(output)
}

/// [`recall_fast`] without the final cut to `k`: what the prompt hook uses.
///
/// Without a reranker the pool IS `k` results and this is `recall_fast`. With one it is
/// the reranked candidates (`rerank.candidates`, at least `k`), best first, so the
/// hook can apply its relevance floor to the whole pool and only then take `k`: a
/// memory the floor drops is replaced by the next candidate, not by nothing.
pub async fn recall_fast_pool(
    config_path: &Path,
    tenant: &Tenant,
    slug: &str,
    query: &str,
    k: usize,
) -> Result<Output, String> {
    let config = Config::load(config_path).map_err(|error| error.to_string())?;
    recall_with_backend(config, config_path, tenant, slug, query, k, Mode::Fast).await
}

/// Which legs to run.
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// Graph facts, keyword and semantic legs.
    Full,
    /// Local + vector legs plus a single graph fact query.
    Fast,
}

async fn recall_with_config(
    config: Config,
    config_path: &Path,
    tenant: &Tenant,
    slug: &str,
    query: &str,
    k: usize,
) -> Result<Output, String> {
    recall_with_backend(config, config_path, tenant, slug, query, k, Mode::Full).await
}

/// Everything a recall reads from the process rather than from its arguments: the
/// graph selection (`ENGRAM_GRAPH_BACKEND`), the operator's store pin and, with the
/// `graphiti` feature, where the add-on's interpreter and script are.
///
/// Resolved once per recall and passed down, so a test builds one with temp paths
/// instead of setting process-global variables (`set_var` is unsafe in edition 2024,
/// and every test would race on it).
struct RecallEnv {
    selection: engram_config::GraphSelection,
    pinned_slug: Option<String>,
    #[cfg(feature = "graphiti")]
    graphiti: graphiti::GraphitiPaths,
}

impl RecallEnv {
    fn from_process(config: &Config) -> Self {
        Self {
            selection: config.graph_selection(),
            pinned_slug: engram_paths::pinned_slug(),
            #[cfg(feature = "graphiti")]
            graphiti: graphiti::GraphitiPaths::resolve(),
        }
    }
}

async fn recall_with_backend(
    config: Config,
    config_path: &Path,
    tenant: &Tenant,
    slug: &str,
    query: &str,
    k: usize,
    mode: Mode,
) -> Result<Output, String> {
    let env = RecallEnv::from_process(&config);
    recall_with_backend_in(config, config_path, tenant, slug, query, k, mode, &env).await
}

#[allow(clippy::too_many_arguments)]
async fn recall_with_backend_in(
    config: Config,
    config_path: &Path,
    tenant: &Tenant,
    slug: &str,
    query: &str,
    k: usize,
    mode: Mode,
    env: &RecallEnv,
) -> Result<Output, String> {
    // Authorise before reading anything. `graph_scope` refuses a slug this
    // tenant does not own, which is the one place operator input (`--slug`)
    // could ask one agent's process to read another agent's store. Doing it here
    // rather than inside each leg means a refusal cannot be bypassed by a leg
    // that forgot to check — and the markdown store below is read straight off
    // disk, where no database filter would have helped.
    let started = std::time::Instant::now();
    let scope = tenant
        .graph_scope(slug)
        .map_err(|error| error.to_string())?;
    let store = engram_paths::store_dir(config_path, slug);
    // The store must be readable even when no leg reads it whole: a wrong slug or an
    // unmounted store is an error, not "no matches". Only the directory is opened.
    std::fs::read_dir(&store).map_err(|error| {
        format!(
            "could not read the memory store at {}: {error}",
            store.display()
        )
    })?;
    // The Graphiti add-on returns its own ordering, so the local legs are suppressed
    // and the fusion is skipped — unless `recall.graphiti_fuse` makes Graphiti's
    // ranking one RRF voter among the local legs. The registry is the one gate:
    // `is_compiled()` stays false until the add-on is selectable, and the body is
    // absent without the feature.
    let graphiti_mode = graphiti_mode(mode, &env.selection);
    let fused_graphiti = graphiti_mode && config.recall.graphiti_fuse;
    let local_legs = !graphiti_mode || fused_graphiti;
    // The reranker re-scores the top `rerank.candidates` of the fusion, so the fusion
    // and its legs are sized for that when it runs (never smaller than `k`). Graphiti's
    // own ordering (the unfused mode) IS the product and is not reranked. With the
    // reranker off `pool` is `k` and nothing below changes.
    let rerank_state = config.rerank_state();
    let reranking = rerank_state == RerankState::On && (!graphiti_mode || fused_graphiti);
    let pool = if reranking {
        k.max(config.rerank.candidates())
    } else {
        k
    };
    // In fast mode each remote leg gets its OWN deadline, a fraction of the prompt
    // budget.
    //
    // The hook wraps this entire call in `recall.inject.timeout_ms`, so a slow
    // embedding endpoint used to consume the whole budget and the prompt got NOTHING
    // — including the local BM25 result that was already computed in ~66ms from
    // markdown on disk. The slowest leg starving the fastest is the wrong failure:
    // incomplete beats empty. A tenanted host indexes one store per tenant, so the
    // embedding endpoint sees far more load than it did when the daemon owned a
    // single store — and a queued request behind three indexing passes blew the 2.5s
    // budget on every prompt. The fast graph read is bounded the same way.
    let leg_budget = (mode == Mode::Fast)
        .then(|| Duration::from_millis(config.recall.inject.timeout_ms.max(250) * 2 / 5));
    let graph_limit = if graphiti_mode && !fused_graphiti {
        pool
    } else {
        pool * 2
    };
    // The legs are independent, so they run at once: the recall costs its slowest
    // leg, not the sum, and each leg records its own status.
    let mut keyword_legs = HashMap::new();
    let mut vector_legs = HashMap::new();
    let mut graph_legs = HashMap::new();
    let keyword = timed(async {
        if !local_legs {
            keyword_legs.insert("keyword".into(), GRAPHITI_LEG_DISABLED.into());
            return Ok(Vec::new());
        }
        // In fast mode the keyword leg is bounded too (3/5 of the budget; it is
        // normally the fastest leg). Its SQLite fsyncs can stall on a busy disk, and
        // that must cost the prompt the keyword results, not the other legs'.
        let deadline = (mode == Mode::Fast)
            .then(|| Duration::from_millis(config.recall.inject.timeout_ms.max(250) * 3 / 5));
        keyword_leg_off_thread(
            config_path,
            &store,
            slug,
            query,
            pool * 2,
            mode,
            deadline,
            &mut keyword_legs,
        )
        .await
    });
    let vector = timed(async {
        if !local_legs {
            vector_legs.insert("vector".into(), GRAPHITI_LEG_DISABLED.into());
            return VectorLeg::empty();
        }
        vector_leg(
            &config,
            config_path,
            tenant,
            query,
            slug,
            pool * 2,
            &mut vector_legs,
            leg_budget,
        )
        .await
    });
    let graph = timed(async {
        match (mode, leg_budget) {
            (Mode::Fast, Some(budget)) => {
                let leg = tokio::time::timeout(
                    budget,
                    fast_graph_leg(&config, config_path, env, &scope, query, &mut graph_legs),
                )
                .await;
                leg.unwrap_or_else(|_| {
                    graph_legs.insert(
                        "graph".into(),
                        format!(
                            "fast: timed out after {}ms; the local legs still ran",
                            budget.as_millis()
                        ),
                    );
                    GraphLeg::empty()
                })
            }
            _ => {
                full_graph_leg(
                    &config,
                    config_path,
                    env,
                    graphiti_mode,
                    &scope,
                    query,
                    graph_limit,
                    &mut graph_legs,
                )
                .await
            }
        }
    });
    let ((keyword, keyword_ms), (vector, vector_ms), (graph, graph_ms)) =
        tokio::join!(keyword, vector, graph);
    let keyword = keyword?;
    let mut legs = HashMap::new();
    legs.extend(keyword_legs);
    legs.extend(vector_legs);
    legs.extend(graph_legs);
    // Fail closed. In this mode the ordering IS the product; a failed leg that fell
    // through to an empty ranking would look like "no matches". Fused, the local
    // legs are a real ranking, so the failure is reported in `legs.graph` instead.
    if graphiti_mode && !fused_graphiti && !graphiti_leg_succeeded(&legs) {
        return Err(format!(
            "Graphiti recall is unavailable: {}",
            legs.get("graph").map(String::as_str).unwrap_or("unknown")
        ));
    }
    let ranked: Vec<String> = if graphiti_mode && !fused_graphiti {
        graph.files.clone()
    } else {
        // Weights and the RRF constant come from config; they were hardcoded to
        // equal weighting and 60.0 while engram.yaml documented both. The order
        // of the rankings below must match the weight lookup.
        let weight_of = |leg: &str| {
            config
                .recall
                .hybrid
                .weights
                .get(leg)
                .copied()
                .unwrap_or(1.0)
        };
        rrf_weighted(
            &[keyword.clone(), vector.files.clone(), graph.files.clone()],
            &[
                weight_of("keyword"),
                weight_of("vector"),
                weight_of("graph"),
            ],
            pool,
            config.recall.hybrid.k_rrf,
        )
        .into_iter()
        .map(|hit| hit.file)
        .collect()
    };
    // Only the files that survived fusion are read: `load_file` refuses any name that
    // is not a bare memory file name, so a hostile vector payload or graph node cannot
    // point this at a path outside the store.
    let mut by_file: HashMap<String, Memory> = HashMap::new();
    for file in &ranked {
        if by_file.contains_key(file) {
            continue;
        }
        if let Ok(Some(memory)) = load_file(&store, file) {
            by_file.insert(file.clone(), memory);
        }
    }
    // A graph hit for a file that is not on disk in this slug's store is dropped.
    // Say so, rather than silently returning fewer results than the leg found:
    // with the wrong slug this produced zero results and a healthy-looking report.
    let fused = ranked.len();
    let dropped = ranked
        .iter()
        .filter(|file| !by_file.contains_key(*file))
        .count();
    if dropped > 0 {
        legs.insert(
            "store".into(),
            format!(
                "{dropped} hit(s) had no file in {} — wrong slug?",
                store.display()
            ),
        );
    }
    let mut results: Vec<ResultItem> = ranked
        .into_iter()
        .filter_map(|file| {
            let memory = by_file.get(&file)?;
            let mut sources = Vec::new();
            if keyword.contains(&file) {
                sources.push("keyword".into());
            }
            if vector.files.contains(&file) {
                sources.push("vector".into());
            }
            if graph.files.contains(&file) {
                sources.push("graph".into());
            }
            let cosine = vector.scores.get(&file).copied();
            Some(ResultItem {
                file: memory.file.clone(),
                name: memory.name.clone(),
                description: memory.description.clone(),
                sources,
                facts: graph.facts_by_file.get(&file).cloned().unwrap_or_default(),
                cosine,
                cosine_at_most: cosine
                    .is_none()
                    .then_some(vector.unscored_at_most)
                    .flatten(),
                rerank_score: None,
            })
        })
        .collect();
    // fuse -> rerank -> (min_score) -> the caller's floor and cut to `k`.
    let outcome = if reranking {
        // In fast mode the call lives inside the hook's budget (`recall.inject.timeout_ms`,
        // the same number the hook's own deadline uses): what the legs left of it.
        let remaining = (mode == Mode::Fast).then(|| {
            Duration::from_millis(config.recall.inject.timeout_ms.max(250))
                .saturating_sub(started.elapsed())
        });
        rerank::apply(&config, query, &mut results, &by_file, remaining, &mut legs).await
    } else {
        match &rerank_state {
            RerankState::Broken(problem) => {
                legs.insert("rerank".into(), format!("off: {problem}"));
            }
            RerankState::On => {
                legs.insert(
                    "rerank".into(),
                    "skipped: the graphiti add-on returns Graphiti's own ordering".into(),
                );
            }
            RerankState::Off => {}
        }
        rerank::Outcome::default()
    };
    let facts = graph.all_facts();
    let trace = observe::RecallTrace {
        mode: if mode == Mode::Fast { "fast" } else { "full" },
        keyword: observe::LegTrace {
            ms: keyword_ms,
            hits: keyword.len(),
        },
        vector: observe::LegTrace {
            ms: vector_ms,
            hits: vector.files.len(),
        },
        graph: observe::LegTrace {
            ms: graph_ms,
            hits: graph.files.len() + facts.len(),
        },
        fused,
        scored: results.iter().filter(|item| item.cosine.is_some()).count(),
        total_ms: started.elapsed().as_millis() as u64,
        log: config
            .observe_selection()
            .has(engram_config::ObserveAddon::Log),
    };
    Ok(Output {
        query: query.into(),
        results,
        facts,
        neighbours: graph.neighbours.clone(),
        legs,
        rerank_dropped: outcome.dropped,
        rerank_ms: outcome.elapsed_ms,
        trace,
    })
}

/// Run `leg` and report how long it took, in milliseconds. The clock starts when the
/// leg is first polled, which `join!` does at once for all of them.
async fn timed<T>(leg: impl std::future::Future<Output = T>) -> (T, u64) {
    let started = std::time::Instant::now();
    let answer = leg.await;
    (answer, started.elapsed().as_millis() as u64)
}

/// How long the prompt hook's keyword leg waits for an index lock another process
/// (the daemon's re-index) holds before scanning the store instead.
const FAST_INDEX_BUSY: Duration = Duration::from_millis(200);

/// How long an explicit recall's keyword leg waits for that lock.
const FULL_INDEX_BUSY: Duration = Duration::from_millis(3000);

/// The keyword leg on the blocking pool. Its SQLite calls block the thread, and an
/// async deadline cannot interrupt a blocked thread: on the runtime they would stall
/// the other legs (and the hook's own timeout) for as long as SQLite waits.
///
/// The leg hands its answer back over a channel, so a fast-mode leg can answer from a
/// scan and THEN bring the index up to date on the same thread. With a `deadline` the
/// recall stops waiting then; the thread runs on until SQLite returns, so a short-lived
/// caller must not wait for blocking tasks when it exits (the hook shuts its runtime
/// down in the background, which also abandons a sync still running after the answer:
/// its transaction rolls back, and the next recall picks it up).
#[allow(clippy::too_many_arguments)]
async fn keyword_leg_off_thread(
    config_path: &Path,
    store: &Path,
    slug: &str,
    query: &str,
    limit: usize,
    mode: Mode,
    deadline: Option<Duration>,
    legs: &mut HashMap<String, String>,
) -> Result<Vec<String>, String> {
    let index = engram_paths::keyword_index_path(config_path, slug);
    let (store, query) = (store.to_path_buf(), query.to_string());
    let (reply, answer) = tokio::sync::oneshot::channel();
    // Detached: the answer arrives over the channel, and a fast leg keeps working
    // after it has answered.
    drop(tokio::task::spawn_blocking(move || match mode {
        Mode::Full => {
            let mut legs = HashMap::new();
            let hits = keyword_leg(&index, &store, &query, limit, FULL_INDEX_BUSY, &mut legs);
            let _ = reply.send((hits, legs));
        }
        Mode::Fast => fast_keyword_leg(&index, &store, &query, limit, reply),
    }));
    let answered = match deadline {
        Some(deadline) => match tokio::time::timeout(deadline, answer).await {
            Ok(answered) => answered,
            Err(_) => {
                legs.insert(
                    "keyword".into(),
                    format!(
                        "timed out after {}ms; the other legs still ran",
                        deadline.as_millis()
                    ),
                );
                return Ok(Vec::new());
            }
        },
        None => answer.await,
    };
    match answered {
        Ok((hits, own)) => {
            legs.extend(own);
            hits
        }
        Err(_) => Err("the keyword leg did not finish".into()),
    }
}

/// What a keyword leg hands back: the ranked files (or why the store is unreadable)
/// and its leg status.
type KeywordAnswer = (Result<Vec<String>, String>, HashMap<String, String>);

/// The prompt hook's keyword leg. A current index answers with nothing written. A
/// stale, missing or locked one is not brought up to date first: the store is scanned
/// (the same BM25 ranking, no fsync), the answer is sent, and only then is the index
/// synced. A first build on a busy disk measured 14.7 s for 78 memories (0.01 s once
/// built), so syncing first would cost the prompt its keyword results, or the whole
/// prompt budget, on every prompt until some other recall built the index.
fn fast_keyword_leg(
    index: &Path,
    store: &Path,
    query: &str,
    limit: usize,
    reply: tokio::sync::oneshot::Sender<KeywordAnswer>,
) {
    let mut legs = HashMap::new();
    if index.exists()
        && let Ok(current) = KeywordIndex::open_with_busy_timeout(index, FAST_INDEX_BUSY)
        && current.is_current(store).unwrap_or(false)
        && let Ok(hits) = current.rank(query, limit)
    {
        legs.insert("keyword".into(), "ok".into());
        let _ = reply.send((Ok(hits.into_iter().map(|hit| hit.file).collect()), legs));
        return;
    }
    let scanned = scan_store(
        store,
        query,
        limit,
        &mut legs,
        "the keyword index is not current; it is updated after this answer",
    );
    let readable = scanned.is_ok();
    let _ = reply.send((scanned, legs));
    // The prompt has its answer, so this may wait out a lock like any other writer.
    if readable && let Ok(mut index) = KeywordIndex::open_with_busy_timeout(index, FULL_INDEX_BUSY)
    {
        let _ = index.sync(store);
    }
}

/// BM25 over the store read from disk: the same ranking as the index, without it.
fn scan_store(
    store: &Path,
    query: &str,
    limit: usize,
    legs: &mut HashMap<String, String>,
    why: &str,
) -> Result<Vec<String>, String> {
    let memories = load(store).map_err(|error| {
        format!(
            "could not read the memory store at {}: {error}",
            store.display()
        )
    })?;
    legs.insert("keyword".into(), format!("ok (scanned the store: {why})"));
    Ok(bm25(&memories, query, limit)
        .into_iter()
        .map(|hit| hit.file)
        .collect())
}

/// The keyword leg: BM25 over the persistent SQLite index, falling back to scanning
/// the store when the index cannot be opened or written (read-only disk, locked by a
/// long writer). Same ranking either way; only the cost differs.
fn keyword_leg(
    index: &Path,
    store: &Path,
    query: &str,
    limit: usize,
    busy: Duration,
    legs: &mut HashMap<String, String>,
) -> Result<Vec<String>, String> {
    let indexed = KeywordIndex::open_with_busy_timeout(index, busy).and_then(|mut index| {
        index.sync(store)?;
        index.rank(query, limit)
    });
    match indexed {
        Ok(hits) => {
            legs.insert("keyword".into(), "ok".into());
            Ok(hits.into_iter().map(|hit| hit.file).collect())
        }
        Err(error) => scan_store(
            store,
            query,
            limit,
            legs,
            &format!("keyword index unavailable: {error}"),
        ),
    }
}

/// How many vector hits a recall keeps scores for. Only the first `k * 2` vote in the
/// fusion; the rest let a memory the keyword or graph leg found carry its cosine too
/// (the injection floor reads it). Stores here hold tens to low hundreds of memories,
/// and the payload is a few short fields, so the wider window costs Qdrant next to
/// nothing and needs no second embedding.
const SCORE_WINDOW: usize = 64;

/// What the vector leg produced.
struct VectorLeg {
    /// The files that vote in the fusion, best first.
    files: Vec<String>,
    /// file -> cosine for every hit in the score window.
    scores: HashMap<String, f64>,
    /// An upper bound on the cosine of an indexed memory missing from `scores`:
    /// the window's lowest score when the window was full, else the Qdrant
    /// threshold when one is set. `None` when the leg did not answer, or when the
    /// window held every indexed memory in scope.
    unscored_at_most: Option<f64>,
}

impl VectorLeg {
    fn empty() -> Self {
        Self {
            files: Vec::new(),
            scores: HashMap::new(),
            unscored_at_most: None,
        }
    }

    fn from_hits(
        hits: Vec<engram_vector::Hit>,
        vote: usize,
        window: usize,
        threshold: f64,
    ) -> Self {
        let unscored_at_most = if hits.len() >= window {
            hits.iter().map(|hit| hit.score).reduce(f64::min)
        } else {
            (threshold > 0.0).then_some(threshold)
        };
        let mut scores = HashMap::new();
        for hit in &hits {
            // The best score wins if a file appears twice (`scope_to_slug: false`).
            scores.entry(hit.file.clone()).or_insert(hit.score);
        }
        Self {
            files: hits.into_iter().take(vote).map(|hit| hit.file).collect(),
            scores,
            unscored_at_most,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn vector_leg(
    config: &Config,
    config_path: &Path,
    tenant: &Tenant,
    query: &str,
    slug: &str,
    k: usize,
    legs: &mut HashMap<String, String>,
    budget: Option<Duration>,
) -> VectorLeg {
    if !config.vector_store.enabled {
        legs.insert("vector".into(), "disabled".into());
        return VectorLeg::empty();
    }
    let window = k.max(SCORE_WINDOW);
    let result = async {
        let embeddings = OpenAiCompatibleClient::new(config.embed_endpoint())?
            .with_api_key(config.embed.api_key.present())
            .with_timeout(config.embed_timeout_seconds());
        // Query prefix, not the document prefix: an asymmetric model indexed with
        // one and queried with neither searches a different part of the space.
        // `recall.vector.max_query_chars` caps only this text. The keyword leg and
        // the output's `query` keep the whole prompt.
        let vector = embeddings
            .embedding(&config.embed.model, &config.embed_query_text(query))
            .await?;
        // Scope to the active embedding space always, and to the slug when
        // configured: a reindex after a model change leaves both spaces in the
        // collection at once, and vectors from two models cannot be compared.
        //
        // The TENANT boundary is the collection (or, for the SQLite store, the
        // file), not a filter clause — see VectorStore::connect. `scope_to_slug:
        // false` therefore widens the search across this tenant's own stores and
        // no further.
        let space = config.embedding_space_id();
        let scope = match config.recall.scope_to_slug {
            true => Scope::slug(&space, slug),
            false => Scope::space(&space),
        };
        let hits = VectorStore::connect(config, config_path, tenant, Corpus::Memory)?
            .search(vector, window, scope)
            .await?;
        Ok::<_, Box<dyn std::error::Error>>(hits)
    };
    // Unbounded when no budget is given (an explicit CLI/MCP call may wait);
    // bounded in fast mode, where a prompt may not.
    let result = match budget {
        Some(budget) => tokio::time::timeout(budget, result).await,
        None => Ok(result.await),
    };
    match result {
        Ok(Ok(hits)) => {
            legs.insert("vector".into(), "ok".into());
            VectorLeg::from_hits(
                hits,
                k,
                window,
                config.vector_store.recall.threshold.max(0.0),
            )
        }
        Ok(Err(error)) => {
            legs.insert("vector".into(), error.to_string());
            VectorLeg::empty()
        }
        Err(_) => {
            legs.insert(
                "vector".into(),
                format!(
                    "timed out after {}ms; the local legs still ran",
                    budget.unwrap_or_default().as_millis()
                ),
            );
            VectorLeg::empty()
        }
    }
}

/// `legs["keyword"]` and `legs["vector"]` in Graphiti mode.
const GRAPHITI_LEG_DISABLED: &str = "disabled: the graphiti add-on returns Graphiti's own ordering";

/// `legs["graph"]` when the Graphiti leg answered.
const GRAPHITI_LEG_OK: &str = "graphiti";

// The leg texts [`observe::classify_leg`] reads as more than ok or error. They are
// constants so the producers below and the classifier cannot drift apart.
/// What every leg's text says when its own deadline passed (`timed out after 1000ms`).
const TIMED_OUT: &str = "timed out after";
/// `legs["graph"]` when the fast fact query answered.
const FAST_FACTS_OK: &str = "fast facts";
/// `legs["graph"]` in fast mode when the prompt has no word worth a lookup.
const LEG_NO_TOKENS: &str = "fast: no usable query tokens";
/// `legs["graph"]` in fast mode before the daemon has built the SQLite graph.
const LEG_GRAPH_NOT_BUILT: &str = "fast: the sqlite graph has not been built yet";
/// Inside [`fast_scope_refusal`]'s text.
const SCOPE_REFUSAL_MARK: &str = "scopes by tenant only";

/// Whether this recall is the Graphiti add-on's: full recall, Graphiti selected, and
/// this binary has it. `is_compiled()` rather than `cfg!` keeps the add-on registry the
/// one gate; the feature only decides whether the code below exists.
#[cfg(feature = "graphiti")]
fn graphiti_mode(mode: Mode, selection: &engram_config::GraphSelection) -> bool {
    mode == Mode::Full
        && selection.addon == Ok(GraphAddon::Graphiti)
        && GraphAddon::Graphiti.is_compiled()
}

#[cfg(not(feature = "graphiti"))]
fn graphiti_mode(_mode: Mode, _selection: &engram_config::GraphSelection) -> bool {
    false
}

fn graphiti_leg_succeeded(legs: &HashMap<String, String>) -> bool {
    legs.get("graph").map(String::as_str) == Some(GRAPHITI_LEG_OK)
}

/// Whether a read that scopes by tenant only may serve this scope. Tenanted, the
/// group IS the isolation boundary. Untenanted, the legacy graph is ONE group built
/// from the pinned store, so any other store would be handed another project's facts.
fn tenant_scope_allows(config: &Config, pinned: Option<&str>, scope: &GraphScope) -> bool {
    config.tenancy_enabled() || pinned == Some(scope.slug())
}

/// Why the fast fact read must not run for `addon`, or `None`. Only an add-on that
/// scopes by tenant alone (no `scope:slug`) can leak across stores, so only it is
/// guarded; the caller has already checked that the add-on is built in.
fn fast_scope_refusal(
    addon: GraphAddon,
    config: &Config,
    pinned: Option<&str>,
    scope: &GraphScope,
) -> Option<String> {
    (!addon.supports(Capability::ScopeSlug) && !tenant_scope_allows(config, pinned, scope)).then(
        || {
            format!(
                "fast: the {} add-on {SCOPE_REFUSAL_MARK}; untenanted, its facts serve only \
                 the pinned store",
                addon.name()
            )
        },
    )
}

/// Entity-ish words for the graph lookup: 4+ chars, case-insensitively deduped.
/// The cap is generous on purpose: at 6, prose prompts spent it on filler words
/// ("that", "when") and the real entity further in was never looked up. Every
/// token goes in one UNWIND query, so cost is flat in token count. Mirrors
/// `memory_recall.graph_facts`.
fn graph_query_tokens(query: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    query
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_' && ch != '-')
        .filter(|word| word.len() >= 4 && seen.insert(word.to_lowercase()))
        // Same function-word filter the BM25 leg uses: "esta"/"como" reached
        // the fact query and matched "restarts" through a substring.
        .filter(|word| !engram_retrieval::is_stopword(word))
        .take(32)
        .map(str::to_string)
        .collect()
}

/// The full-recall graph leg: the Graphiti child in Graphiti mode, the selected
/// add-on's native reads otherwise.
#[allow(clippy::too_many_arguments)]
async fn full_graph_leg(
    config: &Config,
    config_path: &Path,
    env: &RecallEnv,
    graphiti_mode: bool,
    scope: &GraphScope,
    query: &str,
    k: usize,
    legs: &mut HashMap<String, String>,
) -> GraphLeg {
    #[cfg(feature = "graphiti")]
    if graphiti_mode {
        return graphiti::recall_leg(config, config_path, scope, &env.graphiti, query, k, legs)
            .await;
    }
    // Without the feature `graphiti_mode` is always false.
    let _ = graphiti_mode;
    native_leg(config, config_path, env, scope, query, k, legs).await
}

async fn native_leg(
    config: &Config,
    config_path: &Path,
    env: &RecallEnv,
    scope: &GraphScope,
    query: &str,
    k: usize,
    legs: &mut HashMap<String, String>,
) -> GraphLeg {
    let client = match GraphClient::connect_selected(&env.selection, config, config_path) {
        Ok(client) => client,
        // The hint is the whole message: it names the add-on and what to do.
        Err(GraphError::AddonUnavailable(hint)) => {
            legs.insert("graph".into(), hint);
            return GraphLeg::empty();
        }
        Err(error) => {
            legs.insert("graph".into(), format!("native: {error}"));
            return GraphLeg::empty();
        }
    };
    let tokens = graph_query_tokens(query);

    // Each sub-leg's failure is recorded. These were all `unwrap_or_default()`
    // followed by an unconditional legs["graph"] = "ok", so an auth failure, a
    // schema error or a dead database all reported as a healthy empty result.
    let mut problems = Vec::new();
    let mut leg = GraphLeg::empty();

    match client.native_facts_for_tokens(scope, &tokens, 6).await {
        Ok(facts) => leg.loose_facts = facts,
        Err(error) => problems.push(format!("facts: {error}")),
    }

    let keyword = match client.native_keyword_files(scope, query, k).await {
        Ok(hits) => hits,
        Err(error) => {
            problems.push(format!("keyword: {error}"));
            Vec::new()
        }
    };

    let semantic = match embed_query(config, query).await {
        Ok(vector) => match client.native_semantic_files(scope, &vector, k).await {
            Ok(hits) => hits,
            Err(error) => {
                problems.push(format!("semantic: {error}"));
                Vec::new()
            }
        },
        Err(error) => {
            problems.push(format!("embedding: {error}"));
            Vec::new()
        }
    };

    // Keep each hit's own facts rather than melting them into one list.
    for hit in keyword.iter().chain(semantic.iter()) {
        let entry = leg.facts_by_file.entry(hit.file.clone()).or_default();
        for fact in &hit.facts {
            if !entry.contains(fact) {
                entry.push(fact.clone());
            }
        }
    }
    leg.files = rrf(
        &[
            keyword.iter().map(|hit| hit.file.clone()).collect(),
            semantic.iter().map(|hit| hit.file.clone()).collect(),
        ],
        k,
        config.recall.hybrid.k_rrf,
    )
    .into_iter()
    .map(|hit| hit.file)
    .collect();

    legs.insert(
        "graph".into(),
        if problems.is_empty() {
            "ok".into()
        } else {
            format!("native degraded — {}", problems.join("; "))
        },
    );
    leg
}

/// One graph query for facts about the query's tokens, no ranking, no child
/// process: one fact query against the selected add-on's graph.
async fn fast_graph_leg(
    config: &Config,
    config_path: &Path,
    env: &RecallEnv,
    scope: &GraphScope,
    query: &str,
    legs: &mut HashMap<String, String>,
) -> GraphLeg {
    let mut leg = GraphLeg::empty();
    let tokens = graph_query_tokens(query);
    if tokens.is_empty() {
        legs.insert("graph".into(), LEG_NO_TOKENS.into());
        return leg;
    }
    // Before connecting: a refused read opens no transport and reads no password. An
    // add-on this build lacks falls through, so `connect_selected` still says how to
    // get it.
    if let Ok(addon) = &env.selection.addon
        && addon.is_compiled()
        && let Some(why) = fast_scope_refusal(*addon, config, env.pinned_slug.as_deref(), scope)
    {
        legs.insert("graph".into(), why);
        return leg;
    }
    // The SQLite graph is opened on this thread (its reads are synchronous), and
    // opening a missing `graph.db` creates it: a schema write and its fsyncs, which on
    // a busy disk can outlast the whole prompt budget with no deadline able to fire.
    // A graph that does not exist has no facts; the daemon's graph task builds it.
    if env.selection.addon == Ok(GraphAddon::Sqlite)
        && !engram_paths::graph_db_path(config_path).exists()
    {
        legs.insert("graph".into(), LEG_GRAPH_NOT_BUILT.into());
        return leg;
    }
    let client = match GraphClient::connect_selected(&env.selection, config, config_path) {
        Ok(client) => client,
        Err(GraphError::AddonUnavailable(hint)) => {
            legs.insert("graph".into(), hint);
            return leg;
        }
        Err(error) => {
            legs.insert("graph".into(), format!("fast: {error}"));
            return leg;
        }
    };
    fast_facts(&client, scope, &tokens, config, legs, &mut leg).await;
    leg
}

/// The fast path's one fact query, on whatever client the caller holds (so a test can
/// hand it a Graphiti client over a fake Cypher endpoint).
async fn fast_facts(
    client: &GraphClient,
    scope: &GraphScope,
    tokens: &[String],
    config: &Config,
    legs: &mut HashMap<String, String>,
    leg: &mut GraphLeg,
) {
    let facts = client
        .native_facts_for_tokens(scope, tokens, config.recall.inject.max_facts.max(1))
        .await;
    match facts {
        Ok(mut facts) => {
            facts.sort();
            facts.dedup();
            leg.loose_facts = facts;
            legs.insert("graph".into(), FAST_FACTS_OK.into());
        }
        Err(error) => {
            legs.insert("graph".into(), format!("fast: {error}"));
        }
    }
}

async fn embed_query(config: &Config, query: &str) -> Result<Vec<f32>, String> {
    OpenAiCompatibleClient::new(config.embed_endpoint())
        .map_err(|error| error.to_string())?
        .with_api_key(config.embed.api_key.present())
        .with_timeout(config.embed_timeout_seconds())
        .embedding(&config.embed.model, &config.embed_query_text(query))
        .await
        .map_err(|error| error.to_string())
}

/// Where the wall-clock tests put their stores and indexes: tmpfs when the box has
/// one. On a disk-backed `/tmp` a SQLite fsync under a parallel test run (or any other
/// disk load) can stall for seconds, and a budget test would measure the disk
/// instead of the deadline logic it is about.
#[cfg(test)]
fn scratch_root() -> PathBuf {
    let shm = Path::new("/dev/shm");
    let writable =
        shm.is_dir() && std::fs::metadata(shm).is_ok_and(|meta| !meta.permissions().readonly());
    if writable {
        shm.to_path_buf()
    } else {
        std::env::temp_dir()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_tokens_reach_an_entity_past_the_filler() {
        let tokens = graph_query_tokens(
            "I'm noticing that when i start a chat qdrant recall and neo4j recall isn't working",
        );
        assert!(tokens.iter().any(|t| t == "neo4j"), "{tokens:?}");
        assert_eq!(
            tokens.iter().filter(|t| *t == "recall").count(),
            1,
            "{tokens:?}"
        );
    }

    fn config(yaml: &str) -> Config {
        serde_yaml::from_str(yaml).unwrap()
    }

    /// The pre-tenancy identity (the single legacy group), which most tests use.
    fn legacy_tenant() -> Tenant {
        Tenant::resolve(&config("backend: ollama\n"), None).unwrap()
    }

    /// The telemetry line a caller would write for `output` (the hook's shape).
    fn observed(output: &Output) -> serde_json::Value {
        observe::build_record(
            &observe::Observation {
                source: observe::Source::Hook,
                tenant: None,
                slug: "-test",
                prompt_chars: 20,
                outcome: observe::Outcome::Ok,
                output: Some(output),
                floor: None,
                injected: 0,
                injected_facts: 0,
                total_ms: output.trace.total_ms,
                budget_ms: None,
            },
            1,
        )
    }

    fn hit(file: &str, score: f64) -> engram_vector::Hit {
        engram_vector::Hit {
            file: file.into(),
            name: String::new(),
            description: String::new(),
            score,
        }
    }

    /// Only the first `vote` hits vote; every hit in the window keeps its score; and
    /// the bound for an unscored memory is the window's floor when the window was
    /// full, the Qdrant threshold otherwise, and nothing when neither says anything.
    #[test]
    fn the_vector_leg_keeps_scores_beyond_the_voters() {
        let hits = vec![
            hit("a.md", 0.7),
            hit("b.md", 0.5),
            hit("c.md", 0.3),
            hit("a.md", 0.2),
        ];
        let full = VectorLeg::from_hits(hits.clone(), 2, 4, 0.0);
        assert_eq!(full.files, ["a.md", "b.md"]);
        assert_eq!(full.scores["c.md"], 0.3);
        assert_eq!(
            full.scores["a.md"], 0.7,
            "a repeated file keeps its best score"
        );
        assert_eq!(full.unscored_at_most, Some(0.2));
        let short = VectorLeg::from_hits(hits.clone(), 2, 64, 0.25);
        assert_eq!(short.unscored_at_most, Some(0.25));
        let everything = VectorLeg::from_hits(hits, 2, 64, 0.0);
        assert_eq!(everything.unscored_at_most, None);
    }

    #[test]
    fn facts_stay_attributed_to_their_memory() {
        let mut leg = GraphLeg::empty();
        leg.files = vec!["a.md".into(), "b.md".into()];
        leg.facts_by_file
            .insert("a.md".into(), vec!["a1".into(), "shared".into()]);
        leg.facts_by_file
            .insert("b.md".into(), vec!["shared".into()]);
        leg.loose_facts = vec!["token-fact".into()];

        assert_eq!(leg.facts_by_file["a.md"], vec!["a1", "shared"]);
        // the global list is deduped across sources
        assert_eq!(leg.all_facts(), vec!["a1", "shared", "token-fact"]);
    }

    /// Fast mode is what the prompt hook uses: keyword and vector legs plus one graph
    /// fact query, inside the 2.5s per-prompt budget.
    #[tokio::test]
    async fn fast_recall_uses_the_local_legs_and_the_sqlite_graph() {
        let dir = scratch_root().join(format!(
            "engram-hybrid-fast-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = dir.join("projects/-test/memory");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(
            store.join("reference_qdrant.md"),
            "---\nname: qdrant-notes\ndescription: the vector store\nmetadata:\n  type: reference\n---\nQdrant holds the embedding collection for recall.\n",
        )
        .unwrap();
        let config_path = dir.join("engram.yaml");
        std::fs::write(
            &config_path,
            "graph: {backend: sqlite}\nvector_store: {enabled: false}\n",
        )
        .unwrap();

        let started = std::time::Instant::now();
        let output = recall_fast(
            &config_path,
            &legacy_tenant(),
            "-test",
            "qdrant embedding collection",
            4,
        )
        .await
        .expect("fast recall must not fail when only the graph is unavailable");
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(2500),
            "fast recall took {elapsed:?}, over the per-prompt budget"
        );
        assert_eq!(
            output.results.first().map(|hit| hit.file.as_str()),
            Some("reference_qdrant.md"),
            "the local BM25 leg must run in the fast path"
        );
        assert!(
            output.legs["keyword"].starts_with("ok"),
            "{:?}",
            output.legs
        );
        assert!(
            output.legs["graph"].starts_with("fast"),
            "expected the single-query fact leg, got {:?}",
            output.legs["graph"]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Recall over one stored memory under `graph_yaml`; returns the output.
    async fn recall_with_graph_config(label: &str, graph_yaml: &str, mode: Mode) -> Output {
        let dir = scratch_root().join(format!(
            "engram-hybrid-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = dir.join("projects/-test/memory");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(
            store.join("reference_qdrant.md"),
            "---\nname: qdrant-notes\ndescription: the vector store\n---\nQdrant holds the embedding collection.\n",
        )
        .unwrap();
        let config_path = dir.join("engram.yaml");
        std::fs::write(
            &config_path,
            format!("{graph_yaml}\nvector_store: {{enabled: false}}\n"),
        )
        .unwrap();
        let output = match mode {
            Mode::Fast => {
                recall_fast(
                    &config_path,
                    &legacy_tenant(),
                    "-test",
                    "qdrant embedding collection",
                    4,
                )
                .await
            }
            Mode::Full => {
                recall(
                    &config_path,
                    &legacy_tenant(),
                    "-test",
                    "qdrant embedding collection",
                    4,
                )
                .await
            }
        }
        .expect("an unavailable graph add-on must not fail recall");
        std::fs::remove_dir_all(&dir).ok();
        output
    }

    /// A config still on `native` or `graphiti_compat` must not break recall: the graph
    /// leg says what to do and the keyword leg still answers.
    #[tokio::test]
    async fn a_legacy_graph_backend_degrades_with_the_migration_message() {
        // `native` is a Neo4j graph, which `engram-graph-to-sqlite` copies. A build
        // with the `neo4j` add-on opens it instead (here it has no password, so the
        // leg reports that); either way the keyword leg answers.
        let output =
            recall_with_graph_config("legacy-native", "graph: {backend: native}", Mode::Fast).await;
        if !engram_graph::GraphAddon::Neo4j.is_compiled() {
            assert!(
                output.legs["graph"].contains("engram-graph-to-sqlite"),
                "the leg must say how to migrate, got {:?}",
                output.legs["graph"]
            );
        }
        assert!(
            output.legs["keyword"].starts_with("ok"),
            "{:?}",
            output.legs
        );
        assert_eq!(
            output.results.first().map(|hit| hit.file.as_str()),
            Some("reference_qdrant.md")
        );
    }

    /// A Graphiti graph is not one the copy tool understands: it would leave an empty
    /// SQLite graph. Without the add-on the leg must not recommend it.
    #[tokio::test]
    #[cfg(not(feature = "graphiti"))]
    async fn a_legacy_graphiti_backend_degrades_without_the_copy_tool() {
        let output = recall_with_graph_config(
            "legacy-graphiti",
            "graph: {backend: graphiti_compat}",
            Mode::Fast,
        )
        .await;
        let hint = &output.legs["graph"];
        assert!(hint.contains("not built into this engram"), "got {hint:?}");
        assert!(!hint.contains("engram-graph-to-sqlite"), "got {hint:?}");
        assert!(
            output.legs["keyword"].starts_with("ok"),
            "{:?}",
            output.legs
        );
    }

    /// `addons.graph` selects the graph the same way `graph.backend` did: an add-on this
    /// build lacks degrades the graph leg, names the add-on, and leaves the rest alone.
    #[tokio::test]
    #[cfg(not(feature = "graphiti"))]
    async fn an_addons_graphiti_selection_degrades_when_unbuilt() {
        let output =
            recall_with_graph_config("addons-graphiti", "addons: {graph: graphiti}", Mode::Fast)
                .await;
        let hint = &output.legs["graph"];
        assert!(
            hint.contains("graph add-on 'graphiti' is not built into this engram"),
            "the leg must name the add-on, got {hint:?}"
        );
        assert!(!hint.contains("engram-graph-to-sqlite"), "got {hint:?}");
        assert!(
            output.legs["keyword"].starts_with("ok"),
            "{:?}",
            output.legs
        );
        assert_eq!(
            output.results.first().map(|hit| hit.file.as_str()),
            Some("reference_qdrant.md")
        );
    }

    /// An unknown add-on name degrades the graph leg in every build.
    #[tokio::test]
    async fn an_unknown_addons_graph_selection_degrades_the_graph_leg() {
        let output =
            recall_with_graph_config("addons-unknown", "addons: {graph: kuzu}", Mode::Fast).await;
        assert_eq!(
            output.legs["graph"],
            "unknown graph add-on 'kuzu' (known: sqlite, neo4j, graphiti)"
        );
        assert!(
            output.legs["keyword"].starts_with("ok"),
            "{:?}",
            output.legs
        );
    }

    /// The full (non-hook) recall reports an unavailable add-on exactly as fast recall
    /// does: the hint is the whole `graph` leg, with no `native: ` prefix, and the
    /// keyword leg still answers.
    #[tokio::test]
    async fn full_recall_reports_an_unavailable_graph_addon_by_its_hint_alone() {
        // Graphiti is an unavailable add-on only in a build without it.
        #[cfg(not(feature = "graphiti"))]
        let graphiti_row = Some((
            "full-graphiti",
            "addons: {graph: graphiti}",
            "graph add-on 'graphiti' is not built into this engram, so the graph leg is \
             off. The existing Graphiti graph is not read, written or changed. To use the \
             built-in SQLite graph instead (it starts empty), set addons.graph: sqlite; \
             to keep Graphiti, rebuild with the `graphiti` feature (install.sh does this \
             when addons.graph selects it)",
        ));
        #[cfg(feature = "graphiti")]
        let graphiti_row: Option<(&str, &str, &str)> = None;
        for (label, yaml, hint) in graphiti_row.into_iter().chain([(
            "full-unknown",
            "addons: {graph: kuzu}",
            "unknown graph add-on 'kuzu' (known: sqlite, neo4j, graphiti)",
        )]) {
            let output = recall_with_graph_config(label, yaml, Mode::Full).await;
            assert_eq!(output.legs["graph"], hint, "{yaml}");
            assert_eq!(output.legs["keyword"], "ok", "{yaml}");
            assert_eq!(output.legs["vector"], "disabled", "{yaml}");
            assert_eq!(
                output.results.first().map(|hit| hit.file.as_str()),
                Some("reference_qdrant.md"),
                "{yaml}"
            );
        }
    }

    /// A `RecallEnv` over an explicit selection: no process environment, no pin, and
    /// (with the feature) Graphiti paths that do not exist, so a test that wrongly
    /// reached the add-on fails loudly instead of touching the host.
    fn recall_env(graph_yaml: &str, pinned: Option<&str>) -> RecallEnv {
        RecallEnv {
            selection: config(graph_yaml).graph_selection_from(None),
            pinned_slug: pinned.map(str::to_string),
            #[cfg(feature = "graphiti")]
            graphiti: graphiti::GraphitiPaths {
                python: PathBuf::from("/nonexistent/engram-test/venv/bin/python"),
                script: PathBuf::from("/nonexistent/engram-test/memory_graph_recall.py"),
            },
        }
    }

    /// Recall over one stored memory, with the environment handed in.
    async fn recall_in(label: &str, yaml: &str, env: &RecallEnv, mode: Mode) -> Output {
        let dir = scratch_root().join(format!(
            "engram-hybrid-env-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = dir.join("projects/-test/memory");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(
            store.join("reference_qdrant.md"),
            "---\nname: qdrant-notes\ndescription: the vector store\n---\nQdrant holds the embedding collection.\n",
        )
        .unwrap();
        let config_path = dir.join("engram.yaml");
        std::fs::write(
            &config_path,
            format!("{yaml}\nvector_store: {{enabled: false}}\n"),
        )
        .unwrap();
        let output = recall_with_backend_in(
            config(&format!("{yaml}\nvector_store: {{enabled: false}}\n")),
            &config_path,
            &legacy_tenant(),
            "-test",
            "qdrant embedding collection",
            4,
            mode,
            env,
        )
        .await
        .expect("recall over an unavailable graph add-on must not fail");
        std::fs::remove_dir_all(&dir).ok();
        output
    }

    /// The graph selection is the environment's, not re-read from the process: a
    /// `RecallEnv` that says `kuzu` wins over a config that says `sqlite`.
    #[tokio::test]
    async fn the_graph_selection_comes_from_the_recall_env() {
        let env = recall_env("addons: {graph: kuzu}\n", None);
        for mode in [Mode::Fast, Mode::Full] {
            let output = recall_in("seam", "graph: {backend: sqlite}", &env, mode).await;
            assert_eq!(
                output.legs["graph"],
                "unknown graph add-on 'kuzu' (known: sqlite, neo4j, graphiti)"
            );
            assert!(
                output.legs["keyword"].starts_with("ok"),
                "{:?}",
                output.legs
            );
        }
    }

    #[test]
    fn tenant_scope_allows_only_tenanted_or_pinned() {
        let untenanted = config("backend: ollama\n");
        let tenanted = config("tenants:\n  work:\n    slugs: ['-test']\n    vault: /vaults/work\n");
        let scope = GraphScope::unchecked("canonical", "-test");

        // untenanted: only the pinned store
        assert!(!tenant_scope_allows(&untenanted, None, &scope));
        assert!(!tenant_scope_allows(&untenanted, Some("-other"), &scope));
        assert!(tenant_scope_allows(&untenanted, Some("-test"), &scope));
        // tenanted: the group is the boundary, pinned or not
        assert!(tenant_scope_allows(&tenanted, None, &scope));
        assert!(tenant_scope_allows(&tenanted, Some("-other"), &scope));
    }

    /// The fail-closed check keys on the exact success marker, so a leg that recorded
    /// any reason (or nothing) fails the recall.
    #[test]
    fn only_the_exact_marker_counts_as_a_successful_graphiti_leg() {
        let legs = |value: Option<&str>| {
            let mut legs = HashMap::new();
            if let Some(value) = value {
                legs.insert("graph".to_string(), value.to_string());
            }
            legs
        };
        assert!(graphiti_leg_succeeded(&legs(Some("graphiti"))));
        assert!(!graphiti_leg_succeeded(&legs(Some(
            "graphiti: timed out after 300ms"
        ))));
        assert!(!graphiti_leg_succeeded(&legs(Some("ok"))));
        assert!(!graphiti_leg_succeeded(&legs(None)));
    }

    /// Only an add-on that scopes by tenant alone is guarded, and the refusal names it.
    #[test]
    fn the_tenant_only_guard_applies_to_graphiti_and_not_to_sqlite() {
        let untenanted = config("backend: ollama\n");
        let tenanted = config("tenants:\n  work:\n    slugs: ['-test']\n    vault: /vaults/work\n");
        let scope = GraphScope::unchecked("canonical", "-test");

        assert_eq!(
            fast_scope_refusal(GraphAddon::Graphiti, &untenanted, Some("-other"), &scope),
            Some(
                "fast: the graphiti add-on scopes by tenant only; untenanted, its facts serve \
                 only the pinned store"
                    .to_string()
            )
        );
        assert_eq!(
            fast_scope_refusal(GraphAddon::Graphiti, &untenanted, None, &scope),
            fast_scope_refusal(GraphAddon::Graphiti, &untenanted, Some("-other"), &scope),
        );
        assert_eq!(
            fast_scope_refusal(GraphAddon::Graphiti, &untenanted, Some("-test"), &scope),
            None
        );
        assert_eq!(
            fast_scope_refusal(GraphAddon::Graphiti, &tenanted, None, &scope),
            None
        );
        // sqlite scopes by slug as well, so the pin is irrelevant to it
        assert_eq!(
            fast_scope_refusal(GraphAddon::Sqlite, &untenanted, None, &scope),
            None
        );
    }

    /// Without the feature there is no Graphiti mode, whatever is selected.
    #[tokio::test]
    #[cfg(not(feature = "graphiti"))]
    async fn without_the_feature_a_graphiti_selection_never_enters_the_mode() {
        let env = recall_env("addons: {graph: graphiti}\n", None);
        assert!(!graphiti_mode(Mode::Full, &env.selection));
        let output = recall_in("nofeat", "addons: {graph: graphiti}", &env, Mode::Full).await;
        assert!(output.legs["graph"].contains("not built into this engram"));
        assert_eq!(output.legs["keyword"], "ok");
    }

    /// A slow embedding endpoint must not cost the prompt its local results.
    ///
    /// The hook wraps the whole recall in `recall.inject.timeout_ms`, so a
    /// queued embedding request used to consume the entire budget and inject
    /// NOTHING — discarding a BM25 result already computed in ~66ms from
    /// markdown on disk. Found on a live host: a tenanted install indexes one
    /// store per tenant, so the embedding endpoint sees far more load than when
    /// the daemon owned a single store, and every prompt timed out at exactly
    /// 2.515s with zero results while a direct embedding call took 0.6s.
    #[tokio::test]
    async fn a_stalled_vector_leg_does_not_starve_the_local_legs() {
        let dir = scratch_root().join(format!(
            "engram-hybrid-legbudget-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = dir.join("projects/-test/memory");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(
            store.join("reference_chateau.md"),
            "---\nname: chateau-host-memory\ndescription: the host ledger\nmetadata:\n  type: reference\n---\n\
             chateau free output is unreliable; the real 251 GiB ledger lives here.\n",
        )
        .unwrap();
        // A vector endpoint that accepts the connection and never answers — the
        // shape of a saturated embedder, not of a refused one.
        let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = dead.local_addr().unwrap().port();
        tokio::spawn(async move {
            // Accept and hold, so the client waits rather than erroring.
            let mut held = Vec::new();
            while let Ok((socket, _)) = dead.accept().await {
                held.push(socket);
            }
        });
        let config_path = dir.join("engram.yaml");
        std::fs::write(
            &config_path,
            format!(
                "graph: {{backend: sqlite}}\n\
                 vector_store: {{enabled: true, url: 'http://127.0.0.1:{port}'}}\n\
                 embed: {{provider: llama_cpp, url: 'http://127.0.0.1:{port}/v1', model: m, dim: 1024}}\n\
                 recall: {{inject: {{timeout_ms: 4000}}}}\n"
            ),
        )
        .unwrap();

        let tenant = legacy_tenant();
        let started = std::time::Instant::now();
        let output = recall_fast(&config_path, &tenant, "-test", "chateau host ledger", 4)
            .await
            .expect("fast recall must survive a stalled vector leg");
        let elapsed = started.elapsed();

        // The local result survives...
        assert_eq!(
            output.results.first().map(|hit| hit.file.as_str()),
            Some("reference_chateau.md"),
            "the BM25 result was discarded because the vector leg was slow: {:?}",
            output.legs
        );
        // ...the vector leg reports why, rather than looking healthy...
        assert!(
            output.legs["vector"].contains("timed out"),
            "expected an explicit vector timeout, got {:?}",
            output.legs["vector"]
        );
        // ...and the leg's own deadline is a FRACTION of the prompt budget (2/5: 1.6s of 4s),
        // so there is time left to do the local work and return. The budget is 4s, not 1s, so a
        // slow CI runner's local work (it took 0.7s there) still fits: the claim is "the vector
        // leg did not eat the whole budget", not "the machine is fast".
        assert!(
            elapsed < Duration::from_millis(4000),
            "the vector leg consumed the whole prompt budget: {elapsed:?}"
        );
        // ...and the telemetry line says the same, with the leg's own latency.
        let line = observed(&output);
        assert_eq!(line["legs"]["vector"]["status"], "timeout", "{line}");
        assert_eq!(line["legs"]["vector"]["reason"], "timeout");
        assert!(
            (1500..4000).contains(&line["legs"]["vector"]["ms"].as_u64().unwrap()),
            "the vector leg ran to its 2/5 deadline (1.6s): {line}"
        );
        assert_eq!(line["legs"]["keyword"]["status"], "ok");
        assert_eq!(line["legs"]["keyword"]["hits"], 1);
        assert_eq!(line["mode"], "fast");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A loopback server that answers every request with a 4-dimension embedding and
    /// records each request body. It also answers Qdrant's paths (with an empty hit
    /// list), so a recall's vector leg runs end to end.
    async fn capturing_embedder() -> (u16, std::sync::Arc<Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let bodies = std::sync::Arc::new(Mutex::new(Vec::new()));
        let seen = bodies.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let body_at = loop {
                        let n = socket.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            break at + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&raw[..body_at]).to_lowercase();
                    let length: usize = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse().ok())
                        .unwrap_or(0);
                    while raw.len() < body_at + length {
                        let n = socket.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                    }
                    let request = String::from_utf8_lossy(&raw[body_at..]).to_string();
                    let reply = if head.contains("/embeddings") {
                        seen.lock().unwrap().push(request);
                        r#"{"data":[{"embedding":[0.1,0.2,0.3,0.4]}]}"#
                    } else {
                        r#"{"result":{"points":[]}}"#
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (port, bodies)
    }

    async fn run_recall(
        fast: bool,
        config_path: &Path,
        tenant: &Tenant,
        prompt: &str,
    ) -> Result<Output, String> {
        if fast {
            recall_fast(config_path, tenant, "-test", prompt, 4).await
        } else {
            recall(config_path, tenant, "-test", prompt, 4).await
        }
    }

    fn embed_inputs(bodies: &Mutex<Vec<String>>) -> Vec<String> {
        bodies
            .lock()
            .unwrap()
            .iter()
            .map(|body| {
                serde_json::from_str::<serde_json::Value>(body).unwrap()["input"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    /// `recall.vector.max_query_chars` caps what the embedder is sent, in the hook's fast
    /// recall and in the full recall alike, while the keyword leg still reads the whole
    /// prompt (a word past the cut is still found by BM25).
    #[tokio::test]
    async fn max_query_chars_caps_the_embedded_query_only() {
        for (mode_name, fast) in [("fast", true), ("full", false)] {
            let dir = scratch_root().join(format!(
                "engram-hybrid-qcap-{mode_name}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            std::fs::remove_dir_all(&dir).ok();
            let store = dir.join("projects/-test/memory");
            std::fs::create_dir_all(&store).unwrap();
            std::fs::write(
                store.join("reference_tail.md"),
                "---\nname: tail-memory\ndescription: the zymurgy notes\n---\n\
                 zymurgy is the study of fermentation.\n",
            )
            .unwrap();
            let (port, bodies) = capturing_embedder().await;
            let config_path = dir.join("engram.yaml");
            let write_config = |cap: usize| {
                std::fs::write(
                    &config_path,
                    format!(
                        "graph: {{backend: sqlite}}\n\
                         vector_store: {{enabled: true, url: 'http://127.0.0.1:{port}'}}\n\
                         embed: {{provider: llama_cpp, url: 'http://127.0.0.1:{port}/v1', model: m, dim: 4, query_prefix: 'q: '}}\n\
                         recall: {{vector: {{max_query_chars: {cap}}}, inject: {{timeout_ms: 4000}}}}\n"
                    ),
                )
                .unwrap();
            };
            // 13 words of padding, then the one word only the keyword leg needs.
            let prompt = format!("{} zymurgy", "alpha beta gamma delta ".repeat(13));
            let tenant = legacy_tenant();

            // no cap: the whole prompt reaches the embedder
            write_config(0);
            let uncapped = run_recall(fast, &config_path, &tenant, &prompt)
                .await
                .unwrap();
            assert_eq!(
                embed_inputs(&bodies).last().map(String::as_str),
                Some(format!("q: {prompt}").as_str()),
                "{mode_name}"
            );

            // capped: the prefix, then the head cut on a word boundary
            bodies.lock().unwrap().clear();
            write_config(50);
            let capped = run_recall(fast, &config_path, &tenant, &prompt)
                .await
                .unwrap();
            let inputs = embed_inputs(&bodies);
            let last = inputs.last().expect("the vector leg embedded the query");
            let text = last.strip_prefix("q: ").expect("the query prefix stays");
            assert!(
                text.chars().count() <= 50 && text.len() >= 30,
                "{mode_name}: {text:?}"
            );
            assert!(prompt.starts_with(text), "{mode_name}: {text:?}");
            assert!(
                text.ends_with("delta")
                    || text.ends_with("gamma")
                    || text.ends_with("beta")
                    || text.ends_with("alpha"),
                "{mode_name}: cut mid-word: {text:?}"
            );
            assert!(!text.contains("zymurgy"), "{mode_name}");
            assert_eq!(
                capped.legs["vector"], "ok",
                "{mode_name}: {:?}",
                capped.legs
            );
            // the prompt is untouched in the answer, and the keyword leg still found
            // the memory through the word the embedder never saw
            assert_eq!(capped.query, prompt, "{mode_name}");
            for output in [&uncapped, &capped] {
                assert_eq!(
                    output.results.first().map(|hit| hit.file.as_str()),
                    Some("reference_tail.md"),
                    "{mode_name}: {:?}",
                    output.legs
                );
            }
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    /// The hook never makes a prompt wait for an index build: a stale index answers
    /// from a scan, the index is synced after the answer, and the next prompt reads it.
    #[tokio::test]
    async fn the_fast_keyword_leg_scans_first_and_indexes_after_answering() {
        let dir = scratch_root().join(format!(
            "engram-hybrid-scanfirst-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = dir.join("projects/-test/memory");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(
            store.join("reference_unbound.md"),
            "---\nname: unbound-resolver\ndescription: the gateway resolver\n---\n\
             The gateway resolves through unbound.\n",
        )
        .unwrap();
        let config_path = dir.join("engram.yaml");
        std::fs::write(
            &config_path,
            "graph: {backend: sqlite}\nvector_store: {enabled: false}\n",
        )
        .unwrap();
        let tenant = legacy_tenant();
        let fast = || recall_fast(&config_path, &tenant, "-test", "gateway unbound", 4);

        let first = fast().await.unwrap();
        assert!(
            first.legs["keyword"]
                .starts_with("ok (scanned the store: the keyword index is not current"),
            "{:?}",
            first.legs
        );
        assert_eq!(first.results[0].file, "reference_unbound.md");
        // The sync runs on after the answer; wait for it rather than for a fixed time.
        let index = engram_paths::keyword_index_path(&config_path, "-test");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        // Only once the sync has created the file: opening it first would create it here
        // and race the sync for the schema write.
        while !(index.exists()
            && KeywordIndex::open(&index)
                .is_ok_and(|built| built.is_current(&store).unwrap_or(false)))
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the index was never built"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let second = fast().await.unwrap();
        assert_eq!(second.legs["keyword"], "ok", "the built index answers");
        assert_eq!(second.results[0].file, "reference_unbound.md");
        // A missing sqlite graph is reported, not created, by the fast path.
        assert_eq!(
            second.legs["graph"],
            "fast: the sqlite graph has not been built yet"
        );
        assert!(!engram_paths::graph_db_path(&config_path).exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The daemon re-indexing (a held write lock on the keyword index) costs the
    /// hook a short wait and a store scan, not the 3 s SQLite busy wait: that wait
    /// blocks a thread, and no async deadline can interrupt it.
    #[tokio::test]
    async fn a_locked_keyword_index_falls_back_to_a_scan_quickly() {
        let dir = scratch_root().join(format!(
            "engram-hybrid-locked-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = dir.join("projects/-test/memory");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(
            store.join("reference_unbound.md"),
            "---\nname: unbound-resolver\ndescription: the gateway resolver\n---\n\
             The gateway resolves through unbound.\n",
        )
        .unwrap();
        let config_path = dir.join("engram.yaml");
        std::fs::write(
            &config_path,
            "graph: {backend: sqlite}\nvector_store: {enabled: false}\n",
        )
        .unwrap();
        // The index exists but has not seen the file, so the sync must write.
        let index = engram_paths::keyword_index_path(&config_path, "-test");
        drop(KeywordIndex::open(&index).unwrap());
        let writer = rusqlite::Connection::open(&index).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();

        let started = std::time::Instant::now();
        let output = recall_fast(
            &config_path,
            &legacy_tenant(),
            "-test",
            "gateway unbound resolver",
            4,
        )
        .await
        .expect("a locked index is not a failed recall");
        let elapsed = started.elapsed();
        writer.execute_batch("ROLLBACK").unwrap();

        assert!(
            output.legs["keyword"].starts_with("ok (scanned the store"),
            "{:?}",
            output.legs
        );
        assert_eq!(
            output.results.first().map(|hit| hit.file.as_str()),
            Some("reference_unbound.md")
        );
        assert!(
            elapsed < Duration::from_millis(1500),
            "the hook waited out the full busy timeout: {elapsed:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The cosine of every memory the vector leg scored reaches the results, including
    /// one that ranked too low to vote: the request asks Qdrant for the score window
    /// (64), not just the `k * 2` voters, over one embedding.
    #[tokio::test]
    async fn results_carry_the_cosine_from_the_score_window() {
        use axum::{Json, Router, extract::State, routing::post};
        use std::sync::Arc;
        let dir = scratch_root().join(format!(
            "engram-hybrid-cosine-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = dir.join("projects/-test/memory");
        std::fs::create_dir_all(&store).unwrap();
        for (file, body) in [
            ("a.md", "The gateway resolves through unbound."),
            ("b.md", "Qdrant holds the vectors."),
            ("c.md", "Neo4j holds the graph."),
        ] {
            std::fs::write(
                store.join(file),
                format!("---\nname: {file}\ndescription: d\n---\n{body}\n"),
            )
            .unwrap();
        }
        let limits: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
        let app = Router::new()
            .route(
                "/v1/embeddings",
                post(|| async {
                    Json(serde_json::json!({"data": [{"embedding": [0.1, 0.2, 0.3, 0.4]}]}))
                }),
            )
            .route(
                "/collections/{collection}/points/query",
                post(
                    |State(limits): State<Arc<Mutex<Vec<serde_json::Value>>>>,
                     Json(body): Json<serde_json::Value>| async move {
                        limits.lock().unwrap().push(body["limit"].clone());
                        Json(serde_json::json!({"result": {"points": [
                            {"score": 0.7, "payload": {"file": "b.md"}},
                            {"score": 0.5, "payload": {"file": "c.md"}},
                            {"score": 0.31, "payload": {"file": "a.md"}}
                        ]}}))
                    },
                ),
            )
            .with_state(limits.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let yaml = format!(
            "graph: {{backend: sqlite}}\n\
             vector_store: {{enabled: true, url: 'http://127.0.0.1:{port}'}}\n\
             embed: {{provider: llama_cpp, url: 'http://127.0.0.1:{port}/v1', model: m, dim: 4}}\n"
        );
        let config_path = dir.join("engram.yaml");
        std::fs::write(&config_path, &yaml).unwrap();

        // k = 1: two voters (b, c); a.md is the keyword leg's only hit and is scored
        // only through the window. It wins the RRF tie on its name.
        let output = recall(
            &config_path,
            &legacy_tenant(),
            "-test",
            "gateway unbound",
            1,
        )
        .await
        .unwrap();
        assert_eq!(output.legs["vector"], "ok");
        assert_eq!(output.results.len(), 1);
        let a = &output.results[0];
        assert_eq!(a.file, "a.md");
        assert_eq!(
            a.sources,
            ["keyword"],
            "a.md did not vote through the vector leg"
        );
        assert_eq!(a.cosine, Some(0.31));
        assert_eq!(a.cosine_at_most, None);
        assert_eq!(*limits.lock().unwrap(), [serde_json::json!(SCORE_WINDOW)]);
        // The trace: three scored hits voted or windowed, one memory came back, and it
        // carries a cosine. The vector leg answered, so it is `ok`.
        let line = observed(&output);
        assert_eq!(line["mode"], "full");
        assert_eq!(line["legs"]["vector"]["status"], "ok", "{line}");
        assert_eq!(line["legs"]["vector"]["hits"], 2, "the two voters");
        assert_eq!(line["results"], 1);
        assert_eq!(line["scored"], 1);
        assert_eq!(line["fused"], 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Every guard on the one path by which an agent's output reaches disk.
    ///
    /// Containment, subtree confinement, extension, and redaction BEFORE the
    /// bytes land — the last one matters most, because a vault is synced: a
    /// credential written there has left the box whatever the index holds.
    #[test]
    fn agent_writes_are_guarded_four_ways() {
        let dir = scratch_root().join(format!(
            "engram-hybrid-write-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::remove_dir_all(&dir).ok();
        let vault = dir.join("vault");
        std::fs::create_dir_all(vault.join("Runbooks")).unwrap();
        std::fs::create_dir_all(vault.join("_agent")).unwrap();
        std::fs::write(vault.join("Runbooks/DNS.md"), "# curated\n").unwrap();
        let config: Config = serde_yaml::from_str(&format!(
            "tenants:\n  t:\n    slugs: ['-t']\n    vault: {}\n",
            vault.display()
        ))
        .unwrap();
        config.validate().unwrap();
        let tenant = Tenant::resolve(&config, Some("t")).unwrap();

        // 1. the happy path, including a directory that does not exist yet
        let report = wiki_write(
            &tenant,
            "_agent/findings/dns.md",
            "# Finding\n\nResolver drops queries under load.\n",
            WriteMode::Create,
        )
        .unwrap();
        assert!(report.contains("_agent/findings/dns.md"), "{report}");
        let written = std::fs::read_to_string(vault.join("_agent/findings/dns.md")).unwrap();
        assert!(written.contains("Resolver drops queries"));

        // 2. create refuses to clobber; append adds; replace overwrites
        assert!(
            wiki_write(&tenant, "_agent/findings/dns.md", "x", WriteMode::Create).is_err(),
            "create must not silently discard an earlier note"
        );
        wiki_write(
            &tenant,
            "_agent/findings/dns.md",
            "More detail.\n",
            WriteMode::Append,
        )
        .unwrap();
        let appended = std::fs::read_to_string(vault.join("_agent/findings/dns.md")).unwrap();
        assert!(appended.contains("Resolver drops") && appended.contains("More detail"));
        wiki_write(
            &tenant,
            "_agent/findings/dns.md",
            "# Fresh\n",
            WriteMode::Replace,
        )
        .unwrap();
        assert!(
            !std::fs::read_to_string(vault.join("_agent/findings/dns.md"))
                .unwrap()
                .contains("Resolver drops")
        );

        // 3. the curated vault, traversal, and non-markdown are all refused
        for (path, why) in [
            ("Runbooks/DNS.md", "curated page"),
            ("_agent/../Runbooks/DNS.md", "traversal out of the subtree"),
            ("../outside.md", "traversal out of the vault"),
            ("/etc/cron.d/x.md", "absolute path"),
            ("_agent/payload.sh", "non-markdown"),
        ] {
            assert!(
                wiki_write(&tenant, path, "x", WriteMode::Replace).is_err(),
                "{why} was allowed: {path}"
            );
        }
        // the curated page is untouched by any of that
        assert_eq!(
            std::fs::read_to_string(vault.join("Runbooks/DNS.md")).unwrap(),
            "# curated\n"
        );

        // 4. a credential is redacted ON DISK, not merely in the index
        let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let report = wiki_write(
            &tenant,
            "_agent/creds.md",
            &format!("token={secret}\n"),
            WriteMode::Create,
        )
        .unwrap();
        let on_disk = std::fs::read_to_string(vault.join("_agent/creds.md")).unwrap();
        assert!(
            !on_disk.contains(secret),
            "the credential reached the vault: {on_disk}"
        );
        assert!(on_disk.contains(engram_secrets::REDACTION), "{on_disk}");
        assert!(
            report.contains("redacted"),
            "the caller must be told: {report}"
        );

        // and a runaway write is capped
        assert!(
            wiki_write(
                &tenant,
                "_agent/big.md",
                &"x".repeat(MAX_WRITE_BYTES + 1),
                WriteMode::Replace
            )
            .is_err()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A temp tenant whose vault holds the given pages, plus its config path.
    /// Vector disabled, so a search is the pure keyword leg.
    fn wiki_fixture(tag: &str, pages: &[(&str, &str)]) -> (PathBuf, PathBuf, Tenant) {
        let dir = scratch_root().join(format!(
            "engram-hybrid-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::remove_dir_all(&dir).ok();
        let vault = dir.join("vault");
        std::fs::create_dir_all(vault.join("_agent")).unwrap();
        for (path, body) in pages {
            let file = vault.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, body).unwrap();
        }
        let yaml = format!(
            "vector_store:\n  enabled: false\ntenants:\n  t:\n    slugs: ['-t']\n    vault: {}\n",
            vault.display()
        );
        let config: Config = serde_yaml::from_str(&yaml).unwrap();
        config.validate().unwrap();
        let tenant = Tenant::resolve(&config, Some("t")).unwrap();
        let config_path = dir.join("engram.yaml");
        std::fs::write(&config_path, &yaml).unwrap();
        (dir, config_path, tenant)
    }

    fn ranked(ids: &[&str]) -> Vec<engram_retrieval::Hit> {
        ids.iter()
            .enumerate()
            .map(|(position, id)| engram_retrieval::Hit {
                file: (*id).into(),
                score: 1.0 / (position as f64 + 1.0),
            })
            .collect()
    }

    fn capped(ids: &[&str], cap: usize, k: usize) -> Vec<String> {
        cap_chunks_per_page(
            ranked(ids),
            |id| id.rsplit_once('#').map(|(page, _)| page.to_string()),
            cap,
            k,
        )
        .into_iter()
        .map(|hit| hit.file)
        .collect()
    }

    #[test]
    fn the_page_cap_keeps_rank_order_and_backfills_to_k() {
        let ids = ["a#0", "a#1", "a#2", "b#0", "a#3", "c#0", "b#1", "d#0"];
        // cap 1: the best chunk of each page, in rank order, then backfilled to k
        assert_eq!(capped(&ids, 1, 3), ["a#0", "b#0", "c#0"]);
        assert_eq!(capped(&ids, 1, 10), ["a#0", "b#0", "c#0", "d#0"]);
        // cap 2
        assert_eq!(capped(&ids, 2, 5), ["a#0", "a#1", "b#0", "c#0", "b#1"]);
        // a cap that never bites changes nothing
        assert_eq!(capped(&ids, 9, 4), ["a#0", "a#1", "a#2", "b#0"]);
        // fewer candidates than k: what there is
        assert_eq!(capped(&["a#0", "a#1"], 1, 5), ["a#0"]);
        // a chunk with no page cannot be answered and does not take a slot
        let skipped = cap_chunks_per_page(
            ranked(&["ghost", "a#0"]),
            |id| (id != "ghost").then(|| "a".to_string()),
            2,
            1,
        );
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].file, "a#0");
    }

    /// One page with four sections that all match, one page with a single match: with no
    /// cap the long page takes the answer, with `wiki_max_chunks_per_page: 1` each page
    /// appears once, and `k` is still met from deeper candidates when pages allow.
    #[tokio::test]
    async fn wiki_search_honours_the_per_page_chunk_cap() {
        let section = |name: &str| {
            format!(
                "## {name}\n\nzebrafish notes for {name}: the zebrafish colony needs the \
                 {name} protocol written down, with enough prose to stand alone as a chunk.\n\n"
            )
        };
        let long: String = ["Alpha", "Beta", "Gamma", "Delta"]
            .iter()
            .map(|name| section(name))
            .collect();
        let pages = [
            ("Long.md", format!("# Long\n\n{long}")),
            ("Short.md", format!("# Short\n\n{}", section("Epsilon"))),
            ("Other.md", format!("# Other\n\n{}", section("Zeta"))),
        ];
        let borrowed: Vec<(&str, &str)> = pages.iter().map(|(p, b)| (*p, b.as_str())).collect();
        let (dir, config_path, tenant) = wiki_fixture("page-cap", &borrowed);
        let pages_of = |out: &WikiOutput| -> Vec<String> {
            out.results.iter().map(|hit| hit.path.clone()).collect()
        };

        let off = wiki_search(&config_path, &tenant, "zebrafish", 3)
            .await
            .unwrap();
        assert_eq!(off.results.len(), 3);

        let yaml = std::fs::read_to_string(&config_path).unwrap();
        std::fs::write(
            &config_path,
            format!("{yaml}recall:\n  wiki_max_chunks_per_page: 1\n"),
        )
        .unwrap();
        let on = wiki_search(&config_path, &tenant, "zebrafish", 3)
            .await
            .unwrap();
        let mut distinct = pages_of(&on);
        assert_eq!(distinct.len(), 3, "k is still met: {distinct:?}");
        distinct.sort();
        distinct.dedup();
        assert_eq!(distinct.len(), 3, "one chunk per page: {:?}", pages_of(&on));

        // k above the page count: every page once, nothing invented
        let wide = wiki_search(&config_path, &tenant, "zebrafish", 8)
            .await
            .unwrap();
        assert_eq!(wide.results.len(), 3, "{:?}", pages_of(&wide));

        // cap 2 lets the long page back in, twice at most
        std::fs::write(
            &config_path,
            yaml + "recall:\n  wiki_max_chunks_per_page: 2\n",
        )
        .unwrap();
        let two = wiki_search(&config_path, &tenant, "zebrafish", 8)
            .await
            .unwrap();
        let long_hits = pages_of(&two).iter().filter(|p| *p == "Long.md").count();
        assert_eq!(long_hits, 2, "{:?}", pages_of(&two));
        assert_eq!(two.results.len(), 4, "{:?}", pages_of(&two));
        std::fs::remove_dir_all(&dir).ok();
    }

    const TEST_SECRET: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";

    /// A page with a credential in its title, a heading and its body. The vault
    /// is hand-authored and never passed a save-time guard, so search must
    /// redact what it hands the model, as fetch already does.
    fn secret_page() -> String {
        format!(
            "---\ntitle: Deploy {TEST_SECRET}\n---\n# Deploy {TEST_SECRET}\n\n## Rotate {TEST_SECRET}\n\nzebrafish token={TEST_SECRET}\n"
        )
    }

    #[tokio::test]
    async fn search_redacts_what_it_returns() {
        let (dir, config_path, tenant) =
            wiki_fixture("search-redact", &[("Runbooks/Deploy.md", &secret_page())]);
        let out = wiki_search(&config_path, &tenant, "zebrafish", 5)
            .await
            .unwrap();
        assert!(!out.results.is_empty(), "the page was not found");
        for hit in &out.results {
            for field in [&hit.title, &hit.breadcrumb, &hit.text] {
                assert!(!field.contains(TEST_SECRET), "a credential leaked: {field}");
            }
        }
        let hit = &out.results[0];
        assert!(
            hit.title.contains(engram_secrets::REDACTION),
            "{}",
            hit.title
        );
        assert!(
            hit.breadcrumb.contains(engram_secrets::REDACTION),
            "{}",
            hit.breadcrumb
        );
        assert!(hit.text.contains(engram_secrets::REDACTION), "{}", hit.text);
        // the serialized form, which is what crosses MCP, is clean too
        let json = serde_json::to_string(&out).unwrap();
        assert!(!json.contains(TEST_SECRET), "{json}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_secret_shaped_heading_round_trips_from_search_to_fetch() {
        let (dir, config_path, tenant) = wiki_fixture(
            "heading-round-trip",
            &[("Runbooks/Deploy.md", &secret_page())],
        );
        let out = wiki_search(&config_path, &tenant, "zebrafish", 5)
            .await
            .unwrap();
        let hit = &out.results[0];
        // the last breadcrumb part, exactly as search printed it
        let printed = hit.breadcrumb.rsplit(" > ").next().unwrap().to_string();
        assert!(printed.contains(engram_secrets::REDACTION), "{printed}");
        let page = wiki_fetch(&tenant, &hit.path, Some(&printed), 8000).unwrap();
        assert!(page.contains("zebrafish"), "{page}");
        assert!(!page.contains(TEST_SECRET), "{page}");
        // the raw heading still resolves, and case is still ignored
        let raw = format!("rotate {TEST_SECRET}");
        let by_raw = wiki_fetch(&tenant, &hit.path, Some(&raw), 8000).unwrap();
        assert!(by_raw.contains("zebrafish"), "{by_raw}");
        assert!(!by_raw.contains(TEST_SECRET), "{by_raw}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_no_section_error_lists_redacted_breadcrumbs() {
        let (dir, _config, tenant) =
            wiki_fixture("no-section", &[("Runbooks/Deploy.md", &secret_page())]);
        let error = wiki_fetch(&tenant, "Runbooks/Deploy.md", Some("Nonexistent"), 8000)
            .expect_err("a missing heading must be an error");
        assert!(error.contains("no section matching"), "{error}");
        assert!(
            !error.contains(TEST_SECRET),
            "the error leaked a credential: {error}"
        );
        assert!(error.contains(engram_secrets::REDACTION), "{error}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wiki_write_refuses_a_secret_looking_path() {
        let (dir, _config, tenant) = wiki_fixture("secret-path", &[]);
        let vault = dir.join("vault");
        let path = format!("_agent/{TEST_SECRET}.md");
        let error = wiki_write(&tenant, &path, "# note\n", WriteMode::Create)
            .expect_err("a secret-looking path was accepted");
        assert!(error.contains("secret"), "{error}");
        assert!(
            !error.contains(TEST_SECRET),
            "the refusal echoed it: {error}"
        );
        assert!(
            !vault.join(&path).exists(),
            "the file was written despite the refusal"
        );
        // an `sk-` key at a segment start, after a separator, or later in a
        // segment that also holds an embedded `sk-` is still refused
        for keyed in [
            "_agent/sk-abcdefghijklmnopqrstuvwx.md",
            "_agent/openai_sk-abcdefghijklmnopqrstuvwx.md",
            "_agent/task-list sk-abcdefghijklmnopqrstuvwx.md",
            "_agent/task-planning-sk-abcdefghijklmnopqrstuvwx.md",
        ] {
            let error = wiki_write(&tenant, keyed, "# note\n", WriteMode::Create).expect_err(keyed);
            assert!(error.contains("secret"), "{keyed}: {error}");
            assert!(!vault.join(keyed).exists(), "{keyed} was written");
        }
        // an ordinary name still writes
        wiki_write(&tenant, "_agent/notes.md", "# note\n", WriteMode::Create).unwrap();
        // and so does a long, ordinary nested path: the long-token pattern
        // admits '/', so only a single segment may be judged, not the whole path
        for ordinary in [
            "_agent/runbooks/kubernetes/ingress/troubleshooting.md",
            "_agent/Projects/Infrastructure/Networking/Firewall.md",
            "_agent/sessions/2026/11/29/dseclab/notes/summary.md",
            // `sk-` inside an ordinary word is not a key
            "_agent/task-management-and-planning.md",
            "_agent/disk-usage-investigation-notes.md",
            "_agent/risk-assessment-for-the-new-cluster.md",
            "_agent/Desk-setup-and-peripherals-inventory.md",
        ] {
            wiki_write(&tenant, ordinary, "# note\n", WriteMode::Create)
                .unwrap_or_else(|error| panic!("{ordinary} was refused: {error}"));
            assert!(vault.join(ordinary).exists(), "{ordinary} was not written");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `wiki_fetch` takes a path from the MODEL, so containment is enforced
    /// there and not only at the MCP boundary.
    ///
    /// A path argument is the one input an agent fully controls, and the vault
    /// sits next to other tenants' vaults and the config itself. Traversal is
    /// refused on shape before anything is opened, and a symlink out of the
    /// vault is refused after resolution.
    #[test]
    fn wiki_fetch_refuses_to_leave_the_vault() {
        let dir = scratch_root().join(format!(
            "engram-hybrid-fetch-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::remove_dir_all(&dir).ok();
        let vault = dir.join("vault");
        std::fs::create_dir_all(vault.join("Runbooks")).unwrap();
        std::fs::write(vault.join("Runbooks/DNS.md"), "# DNS\n\nResolver notes.\n").unwrap();
        std::fs::write(
            dir.join("secret.md"),
            "# other tenant\n\nNOT-FOR-THIS-AGENT\n",
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("secret.md"), vault.join("leak.md")).unwrap();

        let config: Config = serde_yaml::from_str(&format!(
            "tenants:\n  t:\n    slugs: ['-t']\n    vault: {}\n",
            vault.display()
        ))
        .unwrap();
        config.validate().unwrap();
        let tenant = Tenant::resolve(&config, Some("t")).unwrap();

        // its own page reads
        let page = wiki_fetch(&tenant, "Runbooks/DNS.md", None, 8000).unwrap();
        assert!(page.contains("Resolver notes"));

        for bad in [
            "../secret.md",
            "/etc/passwd",
            "Runbooks/../../secret.md",
            "leak.md",
        ] {
            let error =
                wiki_fetch(&tenant, bad, None, 8000).expect_err(&format!("{bad} was not refused"));
            assert!(
                !error.contains("NOT-FOR-THIS-AGENT"),
                "the refusal leaked the content: {error}"
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The keyword leg caches each file's chunks, so the property that matters is
    /// that the cache follows the vault: an edited file's NEW text is served (the
    /// `(mtime, size)` key invalidated the stale entry) and a deleted file stops
    /// appearing (the entry was evicted). A steady-state vault reusing cached
    /// chunks is what the other wiki tests already exercise; this one drives the
    /// invalidate and evict branches that only a changing vault reaches.
    ///
    /// The edit changes the byte length, so the `size` half of the key fires
    /// deterministically — no dependence on the filesystem's coarse mtime clock,
    /// which is exactly the same-second-same-size edit the cache is documented not
    /// to catch and which no test should hinge on.
    #[tokio::test]
    async fn keyword_leg_cache_refreshes_on_edit_and_delete() {
        let dir = scratch_root().join(format!(
            "engram-hybrid-wikicache-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::remove_dir_all(&dir).ok();
        let vault = dir.join("vault");
        std::fs::create_dir_all(vault.join("Notes")).unwrap();
        let page = vault.join("Notes/A.md");
        std::fs::write(&page, "# Alpha\n\nThe BEFORE marker lives here.\n").unwrap();

        // Written literally (not re-serialized) so the test needs no Serialize on
        // Config; vector disabled makes this a pure keyword-leg search.
        let yaml = format!(
            "vector_store:\n  enabled: false\ntenants:\n  t:\n    slugs: ['-t']\n    vault: {}\n",
            vault.display()
        );
        let config: Config = serde_yaml::from_str(&yaml).unwrap();
        config.validate().unwrap();
        let tenant = Tenant::resolve(&config, Some("t")).unwrap();
        let config_path = dir.join("engram.yaml");
        std::fs::write(&config_path, &yaml).unwrap();

        // Finds the original content.
        let hit = wiki_search(&config_path, &tenant, "before marker", 5)
            .await
            .unwrap();
        assert!(
            hit.results.iter().any(|r| r.text.contains("BEFORE")),
            "first search did not find the original page"
        );

        // Rewrite with new, longer content: the differing byte length changes the
        // cache key, so the stale entry is dropped and the page re-parsed.
        std::fs::write(
            &page,
            "# Alpha\n\nThe AFTER marker lives here now, extended.\n",
        )
        .unwrap();
        let hit = wiki_search(&config_path, &tenant, "after marker extended", 5)
            .await
            .unwrap();
        assert!(
            hit.results.iter().any(|r| r.text.contains("AFTER")),
            "edited content was not served — cache did not invalidate"
        );
        assert!(
            !hit.results.iter().any(|r| r.text.contains("BEFORE")),
            "stale content still served after edit"
        );

        // Delete it: the evict branch must drop it from the cache.
        std::fs::remove_file(&page).unwrap();
        let hit = wiki_search(&config_path, &tenant, "after marker extended", 5)
            .await
            .unwrap();
        assert!(
            hit.results.is_empty(),
            "deleted page still returned from cache: {:?}",
            hit.results
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The whole point of the feature, end to end: one identity's recall must not
    /// surface another's memory, even when the two stores hold a file of the same
    /// name saying different things.
    ///
    /// Colliding filenames on purpose. Node and point identity used to be the
    /// bare filename, so `Runbook.md` in two stores merged into one record — and
    /// the markdown store is read straight off DISK, where no database filter
    /// would have helped. This asserts the refusal happens before any read, and
    /// that the other tenant's text appears nowhere in the response.
    #[tokio::test]
    async fn one_tenants_recall_cannot_reach_another_tenants_store() {
        let dir = scratch_root().join(format!(
            "engram-hybrid-isolation-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::remove_dir_all(&dir).ok();
        for (slug, secret) in [("-work", "WORK-ONLY-PAYROLL"), ("-home", "HOME-ONLY-NAS")] {
            let store = dir.join(format!("projects/{slug}/memory"));
            std::fs::create_dir_all(&store).unwrap();
            // the same filename in both stores, saying different things
            std::fs::write(
                store.join("Runbook.md"),
                format!(
                    "---\nname: runbook\ndescription: the runbook\nmetadata:\n  type: reference\n---\n\
                     Restore procedure for {secret} systems.\n"
                ),
            )
            .unwrap();
        }
        let config_path = dir.join("engram.yaml");
        std::fs::write(
            &config_path,
            "vector_store: {enabled: false}\ngraph: {backend: native}\n\
             tenants:\n  work:\n    slugs: ['-work']\n  homelab:\n    slugs: ['-home']\n",
        )
        .unwrap();
        let config = Config::load(&config_path).unwrap();
        let work = Tenant::resolve(&config, Some("work")).unwrap();

        // Its own store: found, with its own content.
        let mine = recall(&config_path, &work, "-work", "restore procedure", 4)
            .await
            .expect("a tenant must be able to read its own store");
        assert_eq!(
            mine.results.first().map(|hit| hit.file.as_str()),
            Some("Runbook.md")
        );

        // The other tenant's store: refused outright, not filtered afterwards.
        let error = recall(&config_path, &work, "-home", "restore procedure", 4)
            .await
            .expect_err("reading another identity's store must fail");
        assert!(
            error.contains("does not own"),
            "the refusal must name the cause: {error}"
        );

        // And the other tenant's text is nowhere in the successful response —
        // the check that would catch a leak through any leg, not just the store.
        let rendered = serde_json::to_string(&mine).unwrap();
        assert!(
            !rendered.contains("HOME-ONLY-NAS"),
            "the other identity's content reached the response: {rendered}"
        );
        assert!(
            rendered.contains("Runbook.md"),
            "guard the guard — the response must be non-empty: {rendered}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A vector endpoint that refuses the connection is an `error` (unreachable), a
    /// switched-off vector store is `disabled`, and neither is a timeout: the three
    /// outcomes the 2.0 hook could not tell apart.
    #[tokio::test]
    async fn the_trace_tells_error_from_disabled_from_timeout() {
        let dir = scratch_root().join(format!(
            "engram-hybrid-trace-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = dir.join("projects/-test/memory");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(
            store.join("a.md"),
            "---\nname: alpha\ndescription: d\n---\nthe gateway resolves through unbound\n",
        )
        .unwrap();
        // A port nothing listens on.
        let closed = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().port()
        };
        let config_path = dir.join("engram.yaml");
        std::fs::write(
            &config_path,
            format!(
                "graph: {{backend: sqlite}}\naddons: {{observe: [log]}}\n\
                 vector_store: {{enabled: true, url: 'http://127.0.0.1:{closed}'}}\n\
                 embed: {{provider: llama_cpp, url: 'http://127.0.0.1:{closed}/v1', model: m, dim: 4}}\n"
            ),
        )
        .unwrap();
        let output = recall_fast(
            &config_path,
            &legacy_tenant(),
            "-test",
            "gateway resolves unbound",
            4,
        )
        .await
        .unwrap();
        let line = observed(&output);
        assert_eq!(line["legs"]["vector"]["status"], "error", "{line}");
        assert_eq!(line["legs"]["vector"]["reason"], "unreachable", "{line}");
        assert_eq!(line["legs"]["keyword"]["status"], "ok");
        assert!(output.trace.log, "addons.observe: [log] turns the line on");

        // The same recall with the vector store off, and observe left alone.
        std::fs::write(
            &config_path,
            "graph: {backend: sqlite}\nvector_store: {enabled: false}\n",
        )
        .unwrap();
        let output = recall_fast(
            &config_path,
            &legacy_tenant(),
            "-test",
            "gateway resolves unbound",
            4,
        )
        .await
        .unwrap();
        let line = observed(&output);
        assert_eq!(line["legs"]["vector"]["status"], "disabled", "{line}");
        assert!(line["legs"]["vector"].get("reason").is_none());
        assert_eq!(line["legs"]["vector"]["hits"], 0);
        assert!(!output.trace.log, "off by default");
        // no fact query ran for lack of a graph, and that is a skip, not a failure
        assert_eq!(line["legs"]["graph"]["status"], "skipped", "{line}");
        // what the legs report is what the caller sees: no prompt text anywhere
        assert!(!line.to_string().contains("gateway"), "{line}");
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// The Graphiti mode's seams, which need the feature (the leg itself is tested in
/// `graphiti.rs`). Nothing here reaches a graphiti selection through `recall`,
/// `recall_fast` or `GraphClient::connect`: those read HOME, `NEO4J_*` and `.env`.
#[cfg(all(test, feature = "graphiti"))]
mod graphiti_mode_tests {
    use super::*;
    use axum::extract::State;
    use axum::routing::post;
    use axum::{Json, Router};
    use engram_graph::graphiti::GraphitiGraph;
    use engram_graph::neo4j::CypherHttp;
    use std::sync::{Arc, Mutex};

    type Seen = Arc<Mutex<Vec<(String, serde_json::Value)>>>;

    fn config(yaml: &str) -> Config {
        serde_yaml::from_str(yaml).unwrap()
    }

    /// A fake Neo4j transaction endpoint on `127.0.0.1:0` answering every statement
    /// with `reply`. It never touches a real database.
    async fn fake_cypher(reply: serde_json::Value) -> (CypherHttp, Seen) {
        #[derive(Clone)]
        struct Fake {
            seen: Seen,
            reply: serde_json::Value,
        }
        async fn handle(
            State(fake): State<Fake>,
            Json(body): Json<serde_json::Value>,
        ) -> Json<serde_json::Value> {
            let statement = &body["statements"][0];
            fake.seen.lock().unwrap().push((
                statement["statement"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                statement["parameters"].clone(),
            ));
            Json(fake.reply)
        }
        let seen: Seen = Arc::default();
        let app = Router::new()
            .route("/db/neo4j/tx/commit", post(handle))
            .with_state(Fake {
                seen: seen.clone(),
                reply,
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/db/neo4j/tx/commit",
            listener.local_addr().unwrap()
        );
        tokio::spawn(async move { axum::serve(listener, app).await });
        let cypher =
            CypherHttp::new(url, "u".into(), "p".into(), Some(Duration::from_secs(5))).unwrap();
        (cypher, seen)
    }

    fn client(cypher: CypherHttp) -> GraphClient {
        GraphitiGraph::with_transport(cypher, PathBuf::from("/nonexistent/state")).into()
    }

    fn tokens(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    /// The fast fact query runs on the Graphiti client: it asks the Cypher endpoint
    /// for the tokens in the tenant's group, then sorts and dedups what comes back.
    #[tokio::test]
    async fn fast_facts_on_graphiti_ask_the_cypher_endpoint() {
        let (cypher, seen) = fake_cypher(serde_json::json!({
            "results": [{"columns": ["fact"], "data": [
                {"row": ["unbound runs on gateway"], "meta": []},
                {"row": ["adguard forwards to unbound"], "meta": []},
                {"row": ["unbound runs on gateway"], "meta": []}
            ]}],
            "errors": []
        }))
        .await;
        let client = client(cypher);
        let scope = GraphScope::unchecked("homelab", "-root");
        let mut legs = HashMap::new();
        let mut leg = GraphLeg::empty();
        fast_facts(
            &client,
            &scope,
            &tokens(&["unbound", "gateway"]),
            &config("recall: {inject: {max_facts: 5}}\n"),
            &mut legs,
            &mut leg,
        )
        .await;

        assert_eq!(legs["graph"], "fast facts");
        assert_eq!(
            leg.loose_facts,
            vec!["adguard forwards to unbound", "unbound runs on gateway"]
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "one fact query, nothing else");
        let (statement, parameters) = &seen[0];
        assert!(statement.contains("$tenant"), "{statement}");
        assert!(!statement.contains("$slug"), "{statement}");
        assert_eq!(
            *parameters,
            serde_json::json!({"names": ["unbound", "gateway"], "lim": 5, "tenant": "homelab"})
        );
    }

    /// A database error is a visible `fast:` leg, not an empty "ok".
    #[tokio::test]
    async fn a_fast_fact_error_is_reported_in_the_leg() {
        let (cypher, _) = fake_cypher(serde_json::json!({
            "results": [],
            "errors": [{"code": "Neo.ClientError.Statement.SyntaxError", "message": "boom"}]
        }))
        .await;
        let client = client(cypher);
        let scope = GraphScope::unchecked("homelab", "-root");
        let mut legs = HashMap::new();
        let mut leg = GraphLeg::empty();
        fast_facts(
            &client,
            &scope,
            &tokens(&["unbound"]),
            &config("backend: ollama\n"),
            &mut legs,
            &mut leg,
        )
        .await;
        assert!(legs["graph"].starts_with("fast: "), "{:?}", legs["graph"]);
        assert!(legs["graph"].contains("boom"), "{:?}", legs["graph"]);
        assert!(leg.loose_facts.is_empty());
    }

    fn graphiti_env(yaml: &str, pinned: Option<&str>, paths: graphiti::GraphitiPaths) -> RecallEnv {
        RecallEnv {
            selection: config(yaml).graph_selection_from(None),
            pinned_slug: pinned.map(str::to_string),
            graphiti: paths,
        }
    }

    /// Paths that do not exist: a test that wrongly reached the add-on fails loudly
    /// instead of touching the host.
    fn no_paths() -> graphiti::GraphitiPaths {
        graphiti::GraphitiPaths {
            python: PathBuf::from("/nonexistent/engram-test/venv/bin/python"),
            script: PathBuf::from("/nonexistent/engram-test/memory_graph_recall.py"),
        }
    }

    /// `recall_with_backend_in` over a three-memory store, with the graph config and
    /// environment handed in. Nothing here reads HOME, `NEO4J_*` or `.env`.
    async fn recall_over_store(
        label: &str,
        graph_yaml: &str,
        env: &RecallEnv,
        mode: Mode,
    ) -> Result<Output, String> {
        let dir = scratch_root().join(format!(
            "engram-hybrid-gmode-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = dir.join("projects/-test/memory");
        std::fs::create_dir_all(&store).unwrap();
        for (file, name, body) in [
            ("a.md", "a-notes", "Alpha holds the vector collection."),
            ("b.md", "b-notes", "Beta indexes the embedding collection."),
            // The strongest keyword match for the query, and never in Graphiti's reply.
            (
                "c.md",
                "qdrant-embedding-collection",
                "Qdrant embedding collection, qdrant embedding collection.",
            ),
        ] {
            std::fs::write(
                store.join(file),
                format!("---\nname: {name}\ndescription: {name} desc\n---\n{body}\n"),
            )
            .unwrap();
        }
        let yaml = format!("{graph_yaml}\nvector_store: {{enabled: false}}\n");
        let config_path = dir.join("engram.yaml");
        std::fs::write(&config_path, &yaml).unwrap();
        let result = recall_with_backend_in(
            config(&yaml),
            &config_path,
            &Tenant::resolve(&config("backend: ollama\n"), None).unwrap(),
            "-test",
            "qdrant embedding collection",
            4,
            mode,
            env,
        )
        .await;
        std::fs::remove_dir_all(&dir).ok();
        result
    }

    const GRAPHITI_YAML: &str = "addons: {graph: graphiti}\n";

    /// The mode is Graphiti selected, full recall, and a build that has it: the registry
    /// is the gate, `is_compiled()` is true here because the feature is on.
    #[test]
    fn the_mode_is_full_recall_on_a_built_graphiti_selection_only() {
        assert!(GraphAddon::Graphiti.is_compiled());
        let selection = config(GRAPHITI_YAML).graph_selection_from(None);
        assert!(graphiti_mode(Mode::Full, &selection));
        assert!(!graphiti_mode(Mode::Fast, &selection), "fast has no mode");
        for other in ["addons: {graph: sqlite}\n", "addons: {graph: kuzu}\n"] {
            let selection = config(other).graph_selection_from(None);
            assert!(!graphiti_mode(Mode::Full, &selection), "{other}");
        }
        // An alias selects the same add-on.
        let alias = config("graph: {backend: graphiti_compat}\n").graph_selection_from(None);
        assert!(graphiti_mode(Mode::Full, &alias));
    }

    /// Full recall on Graphiti: the keyword and vector legs are disabled and the
    /// fusion is skipped, so the results are Graphiti's records, in Graphiti's order,
    /// each with its own facts, even though another memory matches the query better.
    /// `k` reaches the child unchanged (no `k * 2`), and a record with no file on disk
    /// is dropped with a note.
    #[tokio::test]
    async fn graphiti_mode_disables_keyword_and_vector_and_returns_graphiti_order() {
        let fake = graphiti::fake::FakeGraphiti::new(
            "order",
            &graphiti::fake::replying(
                "{'contract': 1, 'group': 'canonical', 'neighbours': ['n-one'], 'records': [\
                 {'file': 'b.md', 'facts': ['b uses y', __import__('sys').argv[1], __import__('sys').argv[3]]},\
                 {'file': 'ghost.md', 'facts': ['g']},\
                 {'file': 'a.md', 'facts': ['a owns x']}]}",
            ),
        );
        let env = graphiti_env(GRAPHITI_YAML, None, fake.paths.clone());
        let output = recall_over_store("order", GRAPHITI_YAML, &env, Mode::Full)
            .await
            .expect("a healthy Graphiti leg answers");

        assert_eq!(output.legs["graph"], "graphiti");
        assert_eq!(output.legs["keyword"], GRAPHITI_LEG_DISABLED);
        assert_eq!(output.legs["vector"], GRAPHITI_LEG_DISABLED);
        let files: Vec<&str> = output.results.iter().map(|hit| hit.file.as_str()).collect();
        assert_eq!(
            files,
            ["b.md", "a.md"],
            "Graphiti's order; c.md is not fused in"
        );
        assert_eq!(output.results[0].sources, ["graph"]);
        assert_eq!(
            output.results[0].facts,
            ["b uses y", "qdrant embedding collection", "4"],
            "the child got the query and k as asked"
        );
        assert_eq!(output.results[1].facts, ["a owns x"]);
        assert_eq!(output.neighbours, ["n-one"]);
        assert!(output.legs["store"].starts_with("1 hit(s) had no file"));
    }

    /// There is no degrade: whatever stops the Graphiti leg answering fails the recall
    /// with the leg's reason, instead of an empty ranking that reads as "no matches".
    #[tokio::test]
    async fn a_failed_graph_leg_fails_the_recall() {
        let failing = graphiti::fake::FakeGraphiti::new(
            "fails",
            "import sys\nsys.stderr.write('neo4j unreachable\\n')\nsys.exit(1)\n",
        );
        let no_contract = graphiti::fake::FakeGraphiti::new(
            "nocontract",
            &graphiti::fake::replying("[{'file': 'a.md', 'facts': ['f']}]"),
        );
        let no_venv = graphiti::fake::FakeGraphiti::without_venv(
            "novenv",
            &graphiti::fake::replying("{'contract': 1, 'records': []}"),
        );
        for (label, paths, expect) in [
            ("fails", &failing.paths, "graphiti: exited"),
            ("nocontract", &no_contract.paths, "replied with contract"),
            ("novenv", &no_venv.paths, "the add-on venv is missing"),
            ("nonexistent", &no_paths(), "the add-on venv is missing"),
        ] {
            let env = graphiti_env(GRAPHITI_YAML, None, paths.clone());
            let error = recall_over_store(label, GRAPHITI_YAML, &env, Mode::Full)
                .await
                .expect_err(label);
            assert!(
                error.starts_with("Graphiti recall is unavailable: graphiti: "),
                "{label}: {error}"
            );
            assert!(error.contains(expect), "{label}: {error}");
        }
        assert!(
            recall_over_store(
                "stderr",
                GRAPHITI_YAML,
                &graphiti_env(GRAPHITI_YAML, None, failing.paths.clone()),
                Mode::Full
            )
            .await
            .unwrap_err()
            .contains("neo4j unreachable")
        );
    }

    const FUSED_YAML: &str = "addons: {graph: graphiti}\nrecall: {graphiti_fuse: true}\n";

    /// Fused, Graphiti's ranking is one voter: the local legs run, and the memory
    /// Graphiti has not ingested (c.md, the best keyword match) is found, while
    /// Graphiti's records keep their facts and their `graph` source.
    #[tokio::test]
    async fn a_fused_graphiti_recall_finds_what_graphiti_has_not_ingested() {
        let fake = graphiti::fake::FakeGraphiti::new(
            "fused",
            &graphiti::fake::replying(
                "{'contract': 1, 'group': 'canonical', 'neighbours': [], 'records': [\
                 {'file': 'b.md', 'facts': ['b uses y', __import__('sys').argv[3]]},\
                 {'file': 'a.md', 'facts': ['a owns x']}]}",
            ),
        );
        let env = graphiti_env(FUSED_YAML, None, fake.paths.clone());
        let output = recall_over_store("fused", FUSED_YAML, &env, Mode::Full)
            .await
            .expect("a fused recall answers");
        assert_eq!(output.legs["graph"], "graphiti");
        assert_eq!(output.legs["keyword"], "ok");
        assert_eq!(output.legs["vector"], "disabled");
        let files: Vec<&str> = output.results.iter().map(|hit| hit.file.as_str()).collect();
        assert!(
            files.contains(&"c.md"),
            "the un-ingested memory is fused in: {files:?}"
        );
        assert!(
            files.contains(&"b.md") && files.contains(&"a.md"),
            "{files:?}"
        );
        let b = output
            .results
            .iter()
            .find(|hit| hit.file == "b.md")
            .unwrap();
        assert!(b.sources.contains(&"graph".to_string()), "{:?}", b.sources);
        assert_eq!(b.facts, ["b uses y", "8"], "the child was asked for k * 2");
        let c = output
            .results
            .iter()
            .find(|hit| hit.file == "c.md")
            .unwrap();
        assert_eq!(c.sources, ["keyword"]);
    }

    /// Fused, a dead Graphiti leg degrades to the local legs and says why, instead of
    /// failing the recall: the local legs are a real ranking of their own.
    #[tokio::test]
    async fn a_fused_recall_degrades_when_graphiti_fails() {
        let failing = graphiti::fake::FakeGraphiti::new(
            "fusedfail",
            "import sys\nsys.stderr.write('neo4j unreachable\\n')\nsys.exit(1)\n",
        );
        let env = graphiti_env(FUSED_YAML, None, failing.paths.clone());
        let output = recall_over_store("fusedfail", FUSED_YAML, &env, Mode::Full)
            .await
            .expect("fused, a failed Graphiti leg does not fail the recall");
        assert!(
            output.legs["graph"].contains("neo4j unreachable"),
            "{:?}",
            output.legs
        );
        assert_eq!(
            output.results.first().map(|hit| hit.file.as_str()),
            Some("c.md")
        );
    }

    /// The hook's graph read has its own deadline: a Neo4j that accepts and never
    /// answers costs the prompt its facts, not its keyword results.
    #[tokio::test]
    async fn a_stalled_fast_graph_read_does_not_starve_the_local_legs() {
        let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = dead.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = dead.accept().await {
                held.push(socket);
            }
        });
        let yaml = format!(
            "addons: {{graph: graphiti}}\n\
             graph: {{neo4j_http_url: 'http://127.0.0.1:{port}', neo4j_password: x}}\n\
             recall: {{timeout_ms: 30000, inject: {{timeout_ms: 2000}}}}\n"
        );
        let env = graphiti_env(&yaml, Some("-test"), no_paths());
        let started = std::time::Instant::now();
        let output = recall_over_store("stallgraph", &yaml, &env, Mode::Fast)
            .await
            .expect("a stalled graph read does not fail the hook's recall");
        let elapsed = started.elapsed();
        assert!(
            output.legs["graph"].contains("timed out after 800ms"),
            "{:?}",
            output.legs
        );
        assert_eq!(
            output.results.first().map(|hit| hit.file.as_str()),
            Some("c.md")
        );
        assert!(
            elapsed < Duration::from_millis(2000),
            "the graph read ate the prompt budget: {elapsed:?} {:?}",
            output.legs
        );
    }

    /// The hook's fast recall has no Graphiti mode: it keeps the local legs, and an
    /// untenanted install serves tenant-scoped facts only to the pinned store. The paths
    /// do not exist, so the leg text proves nothing tried to connect or run a child.
    #[tokio::test]
    async fn an_untenanted_fast_recall_is_refused_before_connecting() {
        for pinned in [None, Some("-other")] {
            let env = graphiti_env(GRAPHITI_YAML, pinned, no_paths());
            let output = recall_over_store("fastguard", GRAPHITI_YAML, &env, Mode::Fast)
                .await
                .expect("a refused fact read does not fail the hook's recall");
            assert_eq!(
                output.legs["graph"],
                "fast: the graphiti add-on scopes by tenant only; untenanted, its facts serve \
                 only the pinned store",
                "pinned {pinned:?}"
            );
            assert!(
                output.legs["keyword"].starts_with("ok"),
                "{:?}",
                output.legs
            );
            assert_eq!(
                output.results.first().map(|hit| hit.file.as_str()),
                Some("c.md"),
                "the local legs still answer"
            );
            assert!(output.facts.is_empty());
        }
    }
}

// ---------------------------------------------------------------------------
// Wiki recall.
//
// A SEPARATE entry point from `recall`, deliberately. Memories are atomic facts
// and wiki chunks are fragments of long documents; fusing them into one ranking
// would let a 40-chunk page outvote every memory in the store, and the prompt
// hook injects from `recall` on every single prompt. Wiki is retrieved when
// asked for — which is also why `wiki_fetch` exists: search finds the section,
// fetch returns the surrounding document within a budget.
// ---------------------------------------------------------------------------

/// One wiki search result.
#[derive(Debug, Serialize)]
pub struct WikiHit {
    pub path: String,
    pub title: String,
    /// `Page > Section > Subsection`.
    pub breadcrumb: String,
    pub chunk_index: usize,
    pub text: String,
    pub sources: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct WikiOutput {
    pub query: String,
    pub results: Vec<WikiHit>,
    pub legs: HashMap<String, String>,
}

/// A chunk read off disk, for the local keyword leg.
#[derive(Clone)]
struct LocalChunk {
    path: String,
    title: String,
    breadcrumb: String,
    index: usize,
    text: String,
}

/// One file's parsed+chunked form, held between queries.
///
/// `mtime`/`size` are the freshness key: a `stat` rather than a content hash,
/// precisely because reading the content is the cost being cached away. The one
/// edit this cannot see is a same-second, same-byte-length rewrite — and the
/// keyword leg is best-effort and local-first, so a rare staleness there just
/// means the SHA-accurate vector leg (the authoritative wiki index) carries the
/// hit instead.
struct CachedFile {
    mtime: i64,
    size: u64,
    chunks: Vec<LocalChunk>,
}

/// Process-global, per-vault cache of parsed chunks, so `local_chunks` re-reads
/// and re-chunks only files that changed since the last query rather than the
/// whole vault every time. Keyed by canonical vault root in the outer map so two
/// vaults (or two tenants) can never share entries — correctness holds even
/// though in practice one `engram-mcp` process serves exactly one tenant for its
/// whole life. Only that long-lived server calls `wiki_search`, so this is where
/// the caching pays off; a one-shot caller would simply build it once and exit.
fn wiki_cache() -> &'static Mutex<HashMap<PathBuf, HashMap<String, CachedFile>>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, HashMap<String, CachedFile>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

impl engram_retrieval::Indexable for LocalChunk {
    fn id(&self) -> String {
        format!("{}#{}", self.path, self.index)
    }
    fn text(&self) -> String {
        // The breadcrumb is searchable too: "DNS > Failover" should match a
        // query for "dns failover" even when neither word is in the prose.
        format!("{} {} {}", self.title, self.breadcrumb, self.text)
    }
}

/// Search one tenant's vault: keyword over the files, vectors over the chunks,
/// fused with RRF.
///
/// The keyword leg needs no index: it walks the vault and chunks it in process,
/// so it works the moment a file is saved and keeps working when Qdrant or the
/// embedder is down — the same local-first posture the memory keyword leg has.
/// It does not re-chunk the whole vault per query, though: [`local_chunks`]
/// caches each file's chunks under its `(mtime, size)` and re-parses only what
/// changed, so a large vault costs a walk plus the parse of its edits, not a
/// full re-read every time.
pub async fn wiki_search(
    config_path: &Path,
    tenant: &Tenant,
    query: &str,
    k: usize,
) -> Result<WikiOutput, String> {
    let config = Config::load(config_path).map_err(|error| error.to_string())?;
    // Say so plainly rather than returning an empty result with a puzzling leg
    // status: an unconfigured vault is a setup step, not a search that found
    // nothing, and the two look identical to a caller.
    if tenant.vault().is_none() {
        return Err(format!(
            "tenant '{}' has no vault configured; add `vault: /path/to/vault` under it \
             in engram.yaml",
            tenant.label()
        ));
    }
    let mut legs = HashMap::new();

    let local = local_chunks(tenant, &mut legs);
    // With a per-page cap the candidate lists are deeper, so dropping a page's surplus
    // chunks still leaves `k` hits to backfill from.
    let page_cap = config.recall.wiki_max_chunks_per_page;
    let depth = if page_cap > 0 { k * 6 } else { k * 3 };
    let keyword: Vec<String> = engram_retrieval::rank(&local, query, depth)
        .into_iter()
        .map(|hit| hit.file)
        .collect();
    if !local.is_empty() {
        legs.insert("keyword".into(), "ok".into());
    }

    let mut by_id: HashMap<String, WikiHit> = local
        .iter()
        .map(|chunk| {
            (
                format!("{}#{}", chunk.path, chunk.index),
                WikiHit {
                    path: chunk.path.clone(),
                    title: chunk.title.clone(),
                    breadcrumb: chunk.breadcrumb.clone(),
                    chunk_index: chunk.index,
                    text: chunk.text.clone(),
                    sources: Vec::new(),
                },
            )
        })
        .collect();

    let vector = wiki_vector_leg(
        &config,
        config_path,
        tenant,
        query,
        depth,
        &mut by_id,
        &mut legs,
    )
    .await;

    let ranked = rrf(
        &[keyword.clone(), vector.clone()],
        if page_cap > 0 { usize::MAX } else { k },
        config.recall.hybrid.k_rrf,
    );
    let ranked = if page_cap > 0 {
        cap_chunks_per_page(
            ranked,
            |id| by_id.get(id).map(|hit| hit.path.clone()),
            page_cap,
            k,
        )
    } else {
        ranked
    };
    let results = ranked
        .into_iter()
        .filter_map(|hit| {
            let mut found = by_id.remove(&hit.file)?;
            // Redact what leaves: the vault is hand-authored or imported and never
            // passed a save-time guard, and this goes straight to the model over MCP
            // (as `wiki_fetch` already does). Ranking above ran on the raw text, so
            // only the returned fields change. `path` is a vault-relative path, not
            // content.
            found.title = engram_secrets::redact(&found.title).0;
            found.breadcrumb = engram_secrets::redact(&found.breadcrumb).0;
            found.text = engram_secrets::redact(&found.text).0;
            if keyword.contains(&hit.file) {
                found.sources.push("keyword".into());
            }
            if vector.contains(&hit.file) {
                found.sources.push("vector".into());
            }
            Some(found)
        })
        .collect();
    Ok(WikiOutput {
        query: query.into(),
        results,
        legs,
    })
}

/// The first `k` of `ranked` with at most `cap` chunks of any one page: a chunk whose
/// page already has `cap` is skipped and the next candidate takes its place, so the
/// answer still has `k` hits whenever the candidates hold that many. A chunk with no
/// page (`page_of` returns `None`) cannot be answered and is skipped too. `ranked`
/// keeps its order.
fn cap_chunks_per_page(
    ranked: Vec<engram_retrieval::Hit>,
    page_of: impl Fn(&str) -> Option<String>,
    cap: usize,
    k: usize,
) -> Vec<engram_retrieval::Hit> {
    let mut per_page: HashMap<String, usize> = HashMap::new();
    let mut kept = Vec::with_capacity(k.min(ranked.len()));
    for hit in ranked {
        if kept.len() >= k {
            break;
        }
        let Some(page) = page_of(&hit.file) else {
            continue;
        };
        let taken = per_page.entry(page).or_default();
        if *taken >= cap {
            continue;
        }
        *taken += 1;
        kept.push(hit);
    }
    kept
}

/// Walk the vault and return its chunks for the keyword leg, re-reading and
/// re-chunking only the files that changed since the last query.
///
/// The walk still runs every call — it is cheap (readdir + stat) and it is how
/// new, deleted and renamed files are noticed. What it no longer does is
/// `read_to_string` + parse + chunk every page on every query: each file's
/// chunks are cached under its `(mtime, size)` in [`wiki_cache`], so a
/// steady-state vault produces its chunks from memory and only a genuinely
/// edited page pays the parse cost. A deleted file is evicted at the end of the
/// walk so its chunks stop being served.
fn local_chunks(tenant: &Tenant, legs: &mut HashMap<String, String>) -> Vec<LocalChunk> {
    let root = match tenant.vault_root() {
        Ok(root) => root,
        Err(error) => {
            legs.insert("keyword".into(), error.to_string());
            return Vec::new();
        }
    };
    let paths = match engram_wiki::walk(&root) {
        Ok(paths) => paths,
        Err(error) => {
            legs.insert("keyword".into(), error.to_string());
            return Vec::new();
        }
    };
    let params = engram_wiki::ChunkParams::default();

    // One short critical section for the whole walk. `local_chunks` is sync (no
    // `.await` anywhere below) and the MCP server drives it single-threaded, so
    // holding the std `Mutex` across the fs reads neither parks the async
    // executor nor contends — and it keeps "only one re-chunk of a given vault
    // at a time" true if a second caller ever appears.
    let mut guard = wiki_cache()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let files = guard.entry(root.clone()).or_default();

    let present: HashSet<&String> = paths.iter().collect();
    files.retain(|path, _| present.contains(path));

    let mut chunks = Vec::new();
    for path in &paths {
        let absolute = engram_wiki::absolute(&root, path);
        let Ok(metadata) = std::fs::metadata(&absolute) else {
            continue; // vanished between walk and stat — skip, as a read failure would
        };
        let size = metadata.len();
        let mtime = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|age| age.as_secs() as i64)
            .unwrap_or_default();

        if let Some(cached) = files
            .get(path)
            .filter(|cached| cached.mtime == mtime && cached.size == size)
        {
            chunks.extend(cached.chunks.iter().cloned());
            continue;
        }

        let Ok(raw) = std::fs::read_to_string(&absolute) else {
            continue;
        };
        let document = engram_wiki::parse(path, &raw, mtime);
        let file_chunks: Vec<LocalChunk> = engram_wiki::chunk(&document, params)
            .into_iter()
            .map(|chunk| LocalChunk {
                path: path.clone(),
                title: document.title.clone(),
                breadcrumb: chunk.breadcrumb(),
                index: chunk.index,
                text: chunk.text,
            })
            .collect();
        chunks.extend(file_chunks.iter().cloned());
        files.insert(
            path.clone(),
            CachedFile {
                mtime,
                size,
                chunks: file_chunks,
            },
        );
    }
    chunks
}

async fn wiki_vector_leg(
    config: &Config,
    config_path: &Path,
    tenant: &Tenant,
    query: &str,
    k: usize,
    by_id: &mut HashMap<String, WikiHit>,
    legs: &mut HashMap<String, String>,
) -> Vec<String> {
    if !config.vector_store.enabled {
        legs.insert("vector".into(), "disabled".into());
        return Vec::new();
    }
    let space = config.embedding_space_id();
    let result = async {
        let embeddings = OpenAiCompatibleClient::new(config.embed_endpoint())?
            .with_api_key(config.embed.api_key.present())
            .with_timeout(config.embed_timeout_seconds());
        let vector = embeddings
            .embedding(&config.embed.model, &config.query_text(query))
            .await?;
        let hits = VectorStore::connect(config, config_path, tenant, Corpus::Wiki)?
            .search_chunks(vector, k, Scope::space(&space))
            .await?;
        Ok::<_, Box<dyn std::error::Error>>(hits)
    }
    .await;
    match result {
        Ok(hits) => {
            legs.insert("vector".into(), "ok".into());
            hits.into_iter()
                .map(|hit| {
                    let id = format!("{}#{}", hit.path, hit.chunk_index);
                    // A chunk may be in Qdrant and not on disk — the vault is
                    // unmounted, or indexing ran before a delete. The stored
                    // text means the hit is still answerable.
                    by_id.entry(id.clone()).or_insert_with(|| WikiHit {
                        path: hit.path,
                        title: hit.title,
                        breadcrumb: hit.breadcrumb,
                        chunk_index: hit.chunk_index,
                        text: hit.text,
                        sources: Vec::new(),
                    });
                    id
                })
                .collect()
        }
        Err(error) => {
            legs.insert("vector".into(), error.to_string());
            Vec::new()
        }
    }
}

/// A whole document, or one of its sections, within a character budget.
///
/// This is the half that makes the feature useful: search locates the section,
/// this returns the context around it. Returning a truncated fragment is what
/// the memory path already does badly for long documents, so the budget cuts at
/// a section boundary where it can and says what it dropped.
pub fn wiki_fetch(
    tenant: &Tenant,
    path: &str,
    heading: Option<&str>,
    max_chars: usize,
) -> Result<String, String> {
    // Through the tenant, so `..` and a symlink out of the vault are refused
    // before anything is opened.
    let resolved = tenant
        .resolve_in_vault(Path::new(path))
        .map_err(|error| error.to_string())?;
    let raw = std::fs::read_to_string(&resolved).map_err(|error| format!("{path}: {error}"))?;
    let document = engram_wiki::parse(path, &raw, 0);
    let params = engram_wiki::ChunkParams::default();
    let chunks = engram_wiki::chunk(&document, params);

    let wanted: Vec<&engram_wiki::Chunk> = match heading {
        None => chunks.iter().collect(),
        Some(heading) => {
            let matching: Vec<&engram_wiki::Chunk> = chunks
                .iter()
                .filter(|chunk| {
                    // Raw or redacted: search and fetch print redacted headings, so
                    // a heading copied from their output must still resolve.
                    chunk.heading_path.iter().any(|part| {
                        part.eq_ignore_ascii_case(heading.trim())
                            || engram_secrets::redact(part)
                                .0
                                .eq_ignore_ascii_case(heading.trim())
                    })
                })
                .collect();
            if matching.is_empty() {
                return Err(format!(
                    "no section matching {heading:?} in {path}; sections are: {}",
                    chunks
                        .iter()
                        .map(|chunk| engram_secrets::redact(&chunk.breadcrumb()).0)
                        .collect::<Vec<_>>()
                        .join(" | ")
                ));
            }
            matching
        }
    };

    // Redact on the READ path too. The vault is hand-authored/imported and never
    // passed a save-time guard, and this text is handed straight to the model over
    // MCP — the same boundary the write and index paths redact at. (`path` is a
    // vault-relative path, not content, so it is left as-is.)
    let (safe_title, _) = engram_secrets::redact(&document.title);
    let mut out = format!("# {safe_title}\n_{}_\n\n", path);
    let mut dropped = 0;
    for chunk in wanted {
        let (safe_crumb, _) = engram_secrets::redact(&chunk.breadcrumb());
        let (safe_text, _) = engram_secrets::redact(&chunk.text);
        let piece = format!("## {safe_crumb}\n\n{safe_text}\n\n");
        if out.len() + piece.len() > max_chars && !out.is_empty() {
            dropped += 1;
            continue;
        }
        out.push_str(&piece);
    }
    if dropped > 0 {
        out.push_str(&format!(
            "_[{dropped} further section(s) omitted to stay within {max_chars} characters — \
             fetch a specific heading to read them]_\n"
        ));
    }
    Ok(out)
}

/// How an agent write behaves when the file already exists.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WriteMode {
    /// Refuse if the path exists. The default, so an agent cannot silently
    /// discard a note it or another session wrote earlier.
    Create,
    /// Append, creating the file if absent. The natural mode for a running log.
    Append,
    /// Overwrite. Explicit, because it is the only mode that destroys content.
    Replace,
}

impl WriteMode {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "create" => Ok(Self::Create),
            "append" => Ok(Self::Append),
            "replace" => Ok(Self::Replace),
            other => Err(format!(
                "unknown mode {other:?}; use create, append or replace"
            )),
        }
    }
}

/// Largest single write. A guard against a looping agent filling the disk, not
/// a judgement about document length — a page longer than this should be
/// several pages anyway.
const MAX_WRITE_BYTES: usize = 1 << 20;

/// Write a note into the agent-writable subtree of a tenant's vault.
///
/// Four independent guards, because this is the only path by which an agent's
/// output reaches the operator's disk (a path that itself looks like a secret
/// is refused before any of them):
///
/// 1. **Containment** — the path must resolve inside the vault, symlinks and
///    `..` included, so one identity cannot write into another's vault.
/// 2. **Subtree** — and inside `agent_subtree` specifically, so a curated page
///    cannot be touched. Separate from (1) on purpose: a future change to one
///    must not silently widen the other.
/// 3. **Extension** — `.md` only. Obsidian renders nothing else, and without
///    this an agent could drop a script or a binary into a directory a human
///    browses and a sync client propagates.
/// 4. **Redaction** — through the shared detector, BEFORE the bytes hit disk.
///    Not merely before indexing: a credential written to a synced vault has
///    left the box regardless of what the index holds.
///
/// The write itself is temp file + fsync + rename, the discipline the config
/// saver already uses, so a crash leaves either the old file or the new one and
/// never a half-written page for Obsidian to render.
/// `looks_secret` for one path segment. The shared `sk-` pattern has no word
/// boundary, so in prose-like file names it fires inside ordinary words
/// (`task-management-and-planning.md`, `disk-usage-...`, `risk-...`). In a path,
/// an `sk-` hit counts only at the start of the segment or after a
/// non-alphanumeric character; an embedded one is skipped and the rest of the
/// segment is still tested, so a real key later in the same segment is caught.
fn path_segment_looks_secret(segment: &str) -> bool {
    let mut from = 0;
    while let Some(hit) = engram_secrets::find_secret(&segment[from..]) {
        let start = from + hit.start;
        let embedded_sk = segment[start..].len() >= 3
            && segment[start..start + 3].eq_ignore_ascii_case("sk-")
            && segment[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric());
        if !embedded_sk {
            return true;
        }
        // "sk-" is ASCII, so start + 1 is a char boundary
        from = start + 1;
    }
    false
}

pub fn wiki_write(
    tenant: &Tenant,
    path: &str,
    content: &str,
    mode: WriteMode,
) -> Result<String, String> {
    use std::io::Write as _;

    if content.len() > MAX_WRITE_BYTES {
        return Err(format!(
            "content is {} bytes; the limit is {MAX_WRITE_BYTES}",
            content.len()
        ));
    }
    let relative = path.trim();
    if !relative.to_ascii_lowercase().ends_with(".md") {
        return Err(format!(
            "{relative:?} must end in .md — the vault holds markdown, and a sync \
             client propagates whatever is in it"
        ));
    }
    // The path is a name the operator will see in a synced vault, and it is
    // not content, so the redaction below does not cover it. A path that looks
    // like a credential is refused rather than rewritten, so the model picks a
    // different name. The value is not echoed back. Each path segment is
    // tested on its own: the long-token pattern admits '/', so testing the
    // whole path would read any 40+ characters of an ordinary nested path
    // (_agent/runbooks/kubernetes/ingress/troubleshooting.md) as a credential.
    if relative.split(['/', '\\']).any(path_segment_looks_secret) {
        return Err(
            "the path looks like it contains a secret; choose a path without credentials \
             or long token-like strings"
                .into(),
        );
    }
    let target = tenant
        .resolve_for_agent_write(Path::new(relative))
        .map_err(|error| error.to_string())?;

    let (safe, redacted) = engram_secrets::redact(content);
    if target.exists() && mode == WriteMode::Create {
        return Err(format!(
            "{relative} already exists; use mode=append to add to it or \
             mode=replace to overwrite it"
        ));
    }
    let parent = target
        .parent()
        .ok_or_else(|| format!("{relative} has no parent directory"))?;
    std::fs::create_dir_all(parent).map_err(|error| format!("{relative}: {error}"))?;

    if mode == WriteMode::Append && target.exists() {
        // Append must NOT read-modify-rename the whole file: two concurrent appends
        // would each read the old content and the last rename would silently discard
        // the other's addition. Open with O_APPEND, under which each write() syscall
        // seeks to EOF atomically, so no append is ever lost. Separator and body are
        // concatenated into ONE write_all so they are not split by a concurrent
        // append; a note large enough for the kernel to split one write_all into
        // several syscalls could still interleave with another concurrent large
        // append (no data loss, only ordering) — fine for hand-sized notes. The
        // separator is decided from a cheap last-byte read — a stale read only adds or
        // omits one blank line, it can never lose data the way the whole-file replace did.
        let ends_with_newline = {
            use std::io::{Read, Seek, SeekFrom};
            std::fs::File::open(&target)
                .and_then(|mut f| {
                    if f.seek(SeekFrom::End(0))? == 0 {
                        return Ok(true); // empty file: no separator wanted
                    }
                    f.seek(SeekFrom::End(-1))?;
                    let mut last = [0u8; 1];
                    f.read_exact(&mut last)?;
                    Ok(last[0] == b'\n')
                })
                .unwrap_or(true)
        };
        let separator: &str = if ends_with_newline { "" } else { "\n" };
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&target)
            .map_err(|error| format!("{relative}: {error}"))?;
        let payload = format!("{separator}{safe}");
        file.write_all(payload.as_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|error| format!("{relative}: {error}"))?;
        if let Ok(dir) = std::fs::File::open(parent) {
            dir.sync_all().ok();
        }
    } else {
        // Create (refused above if the path exists), Replace, or appending to a file
        // that does not exist yet: write the whole body to a uniquely named temp file
        // in the destination directory and atomically rename it into place. The temp
        // name carries a per-process monotonic counter as well as the pid, so two
        // concurrent writes to the same target in one process cannot collide on it.
        static WRITE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let temporary = parent.join(format!(
            ".engram-write-{}-{}-{}.tmp",
            std::process::id(),
            WRITE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            target
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default()
        ));
        let mut file =
            std::fs::File::create(&temporary).map_err(|error| format!("{relative}: {error}"))?;
        let result = file
            .write_all(safe.as_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|error| format!("{relative}: {error}"));
        if let Err(error) = result {
            std::fs::remove_file(&temporary).ok();
            return Err(error);
        }
        drop(file);
        std::fs::rename(&temporary, &target).map_err(|error| {
            std::fs::remove_file(&temporary).ok();
            format!("{relative}: {error}")
        })?;
        // fsync the DIRECTORY too, or the rename itself can be lost on power loss
        // while the file contents survive — the same reason the config saver does it.
        if let Ok(dir) = std::fs::File::open(parent) {
            dir.sync_all().ok();
        }
    }

    let note = match redacted {
        0 => String::new(),
        1 => " (1 credential redacted)".into(),
        many => format!(" ({many} credentials redacted)"),
    };
    Ok(format!(
        "wrote {} bytes to {relative}{note}; it will be indexed on the next wiki pass",
        safe.len()
    ))
}

/// Recall end to end on the embedded vector store (`addons.vector: sqlite`): a fake
/// embedder, the SQLite store filled the way the indexers fill it, and the same
/// `recall_fast` the prompt hook calls. No Qdrant is configured, reachable or needed.
#[cfg(test)]
mod sqlite_vector_tests {
    use super::*;
    use axum::{Json, Router, routing::post};
    use engram_models::OpenAiCompatibleClient;
    use engram_vector::{IndexPoint, VectorStore, WikiPoint};

    const DIM: u32 = 4;

    /// The fake embedding model: a word picks a direction, so "similar" is decided by
    /// the test and not by a model. Note `pachyderm` and `elephant` share a direction
    /// while sharing no word, which is what makes the vector leg the only way to link
    /// them.
    fn direction(text: &str) -> [f32; 4] {
        let text = text.to_lowercase();
        if text.contains("pachyderm") || text.contains("elephant") {
            [1.0, 0.0, 0.0, 0.0]
        } else if text.contains("gateway") {
            [0.0, 1.0, 0.0, 0.0]
        } else {
            [0.0, 0.0, 1.0, 0.0]
        }
    }

    async fn fake_embedder() -> u16 {
        let app = Router::new().route(
            "/v1/embeddings",
            post(|Json(body): Json<serde_json::Value>| async move {
                let input = body["input"].as_str().unwrap_or_default().to_string();
                Json(serde_json::json!({"data": [{"embedding": direction(&input)}]}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        port
    }

    struct Fixture {
        dir: PathBuf,
        config_path: PathBuf,
        config: Config,
    }

    /// An install selecting the sqlite store. `qdrant_url` points at a port nothing
    /// listens on, so any attempt to use Qdrant would surface in `legs["vector"]`.
    fn install(tag: &str, port: u16, extra: &str) -> Fixture {
        let dir = scratch_root().join(format!(
            "engram-hybrid-sqlitevec-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::remove_dir_all(&dir).ok();
        let store = dir.join("projects/-test/memory");
        std::fs::create_dir_all(&store).unwrap();
        for (file, name, body) in [
            (
                "reference_pachyderm.md",
                "pachyderm-notes",
                "A pachyderm lives in the zoo.",
            ),
            (
                "reference_gateway.md",
                "gateway-notes",
                "The gateway resolves through unbound.",
            ),
            ("reference_misc.md", "misc-notes", "Nothing in particular."),
        ] {
            std::fs::write(
                store.join(file),
                format!(
                    "---\nname: {name}\ndescription: d\nmetadata:\n  type: reference\n---\n{body}\n"
                ),
            )
            .unwrap();
        }
        let yaml = format!(
            "graph: {{backend: sqlite}}\n\
             addons: {{vector: sqlite}}\n\
             vector_store: {{enabled: true, url: 'http://127.0.0.1:1'{extra}}}\n\
             embed: {{provider: llama_cpp, url: 'http://127.0.0.1:{port}/v1', model: m, dim: {DIM}}}\n"
        );
        let config_path = dir.join("engram.yaml");
        std::fs::write(&config_path, &yaml).unwrap();
        let config = Config::load(&config_path).unwrap();
        Fixture {
            dir,
            config_path,
            config,
        }
    }

    /// What `engram-index` does for each memory: embed, then upsert.
    async fn index_memories(fixture: &Fixture) {
        let config = &fixture.config;
        let tenant = Tenant::resolve(config, None).unwrap();
        let store =
            VectorStore::connect(config, &fixture.config_path, &tenant, Corpus::Memory).unwrap();
        store.ensure(config.embed.dim, false).await.unwrap();
        let embeddings = OpenAiCompatibleClient::new(config.embed_endpoint()).unwrap();
        let space = config.embedding_space_id();
        for (file, text) in [
            ("reference_pachyderm.md", "A pachyderm lives in the zoo."),
            (
                "reference_gateway.md",
                "The gateway resolves through unbound.",
            ),
            ("reference_misc.md", "Nothing in particular."),
        ] {
            let vector = embeddings
                .embedding(&config.embed.model, &config.document_text(text))
                .await
                .unwrap();
            store
                .upsert(IndexPoint {
                    file,
                    name: file,
                    description: "d",
                    memory_type: "reference",
                    slug: "-test",
                    tenant: tenant.graph_group(),
                    sha: "sha",
                    space: &space,
                    vector,
                })
                .await
                .unwrap();
        }
    }

    /// The hook's recall finds a memory by meaning alone, from the embedded store.
    #[tokio::test]
    async fn the_hook_recall_finds_a_memory_by_meaning_from_the_sqlite_store() {
        let port = fake_embedder().await;
        let fixture = install("meaning", port, "");
        index_memories(&fixture).await;
        assert_eq!(
            Config::load(&fixture.config_path)
                .unwrap()
                .vector_selection()
                .addon,
            Ok(engram_addons::VectorAddon::Sqlite)
        );

        // "elephant" shares no word with the pachyderm memory
        let output = recall_fast(
            &fixture.config_path,
            &legacy_tenant_for(&fixture.config),
            "-test",
            "where is the elephant",
            3,
        )
        .await
        .expect("fast recall");
        assert_eq!(output.legs["vector"], "ok", "{:?}", output.legs);
        let first = output.results.first().expect("a result");
        assert_eq!(first.file, "reference_pachyderm.md", "{:?}", output.results);
        assert!(first.sources.iter().any(|s| s == "vector"), "{first:?}");
        let cosine = first.cosine.expect("the vector leg scored it");
        assert!((cosine - 1.0).abs() < 1e-4, "{cosine}");

        // the file is where the registry says, and Qdrant was never needed
        assert!(
            fixture.dir.join("index/vector-engram_memory.db").is_file(),
            "{:?}",
            std::fs::read_dir(fixture.dir.join("index")).map(|d| d.count())
        );
        std::fs::remove_dir_all(&fixture.dir).ok();
    }

    /// `vector_store.recall.threshold` is the floor of the cosine, as on Qdrant: the
    /// weak hits do not vote, and the leg says how weak an unscored memory can be.
    #[tokio::test]
    async fn the_cosine_floor_applies_to_the_sqlite_store() {
        let port = fake_embedder().await;
        let fixture = install("floor", port, ", recall: {threshold: 0.5}");
        index_memories(&fixture).await;
        let output = recall_fast(
            &fixture.config_path,
            &legacy_tenant_for(&fixture.config),
            "-test",
            "elephant",
            3,
        )
        .await
        .unwrap();
        let voted: Vec<&str> = output
            .results
            .iter()
            .filter(|hit| hit.sources.iter().any(|s| s == "vector"))
            .map(|hit| hit.file.as_str())
            .collect();
        assert_eq!(voted, ["reference_pachyderm.md"], "{:?}", output.results);
        std::fs::remove_dir_all(&fixture.dir).ok();
    }

    /// An install that has never been indexed answers from its other legs, reports the
    /// vector leg as answering with nothing, and creates no file by being asked.
    #[tokio::test]
    async fn a_never_indexed_sqlite_store_is_an_empty_leg_and_creates_nothing() {
        let port = fake_embedder().await;
        let fixture = install("unindexed", port, "");
        let output = recall_fast(
            &fixture.config_path,
            &legacy_tenant_for(&fixture.config),
            "-test",
            "gateway unbound",
            3,
        )
        .await
        .unwrap();
        assert_eq!(output.legs["vector"], "ok", "{:?}", output.legs);
        assert_eq!(
            output.results.first().map(|hit| hit.file.as_str()),
            Some("reference_gateway.md"),
            "the keyword leg still answers"
        );
        assert!(
            !fixture
                .dir
                .join("index")
                .join("vector-engram_memory.db")
                .exists(),
            "a recall created the vector store"
        );
        std::fs::remove_dir_all(&fixture.dir).ok();
    }

    /// An add-on name this binary does not know is a vector leg that says so; the
    /// config loads and recall keeps answering.
    #[tokio::test]
    async fn an_unknown_vector_add_on_turns_the_leg_off_with_a_hint() {
        let port = fake_embedder().await;
        let fixture = install("unknown", port, "");
        let yaml = std::fs::read_to_string(&fixture.config_path)
            .unwrap()
            .replace("vector: sqlite", "vector: pgvector");
        std::fs::write(&fixture.config_path, yaml).unwrap();
        let output = recall_fast(
            &fixture.config_path,
            &legacy_tenant_for(&fixture.config),
            "-test",
            "gateway unbound",
            3,
        )
        .await
        .unwrap();
        let leg = &output.legs["vector"];
        assert!(leg.contains("unknown vector add-on 'pgvector'"), "{leg}");
        assert!(leg.contains("known: qdrant, sqlite"), "{leg}");
        assert!(
            output.legs["keyword"].starts_with("ok"),
            "{:?}",
            output.legs
        );
        assert!(!output.results.is_empty());
        std::fs::remove_dir_all(&fixture.dir).ok();
    }

    /// The default is unchanged: nothing says `addons.vector`, so the store is Qdrant,
    /// and a recall against an address nothing serves reports a transport error rather
    /// than quietly using a local file.
    #[tokio::test]
    async fn without_addons_vector_the_store_is_still_qdrant() {
        let port = fake_embedder().await;
        let fixture = install("default", port, "");
        let yaml = std::fs::read_to_string(&fixture.config_path)
            .unwrap()
            .replace("addons: {vector: sqlite}\n", "");
        std::fs::write(&fixture.config_path, yaml).unwrap();
        let output = recall_fast(
            &fixture.config_path,
            &legacy_tenant_for(&fixture.config),
            "-test",
            "gateway unbound",
            3,
        )
        .await
        .unwrap();
        assert_ne!(output.legs["vector"], "ok", "{:?}", output.legs);
        assert!(
            !output.legs["vector"].contains("add-on"),
            "{:?}",
            output.legs
        );
        assert!(
            !fixture.dir.join("index/vector-engram_memory.db").exists(),
            "Qdrant was configured, so no vector file may appear"
        );
        std::fs::remove_dir_all(&fixture.dir).ok();
    }

    fn legacy_tenant_for(config: &Config) -> Tenant {
        Tenant::resolve(config, None).unwrap()
    }

    /// The wiki's vector leg reads chunks from the embedded store, and a hit is answered
    /// from the stored text although the page is not on disk (an unmounted vault).
    #[tokio::test]
    async fn wiki_search_uses_the_sqlite_chunks() {
        let port = fake_embedder().await;
        let dir = scratch_root().join(format!(
            "engram-hybrid-sqlitewiki-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::remove_dir_all(&dir).ok();
        let vault = dir.join("vault");
        std::fs::create_dir_all(vault.join("Runbooks")).unwrap();
        std::fs::write(
            vault.join("Runbooks/Gateway.md"),
            "# Gateway\n\nThe gateway resolves.\n",
        )
        .unwrap();
        let yaml = format!(
            "addons: {{vector: sqlite}}\n\
             vector_store: {{enabled: true, url: 'http://127.0.0.1:1'}}\n\
             embed: {{provider: llama_cpp, url: 'http://127.0.0.1:{port}/v1', model: m, dim: {DIM}}}\n\
             tenants:\n  t:\n    slugs: ['-t']\n    vault: {}\n",
            vault.display()
        );
        let config_path = dir.join("engram.yaml");
        std::fs::write(&config_path, &yaml).unwrap();
        let config = Config::load(&config_path).unwrap();
        let tenant = Tenant::resolve(&config, Some("t")).unwrap();

        let store = VectorStore::connect(&config, &config_path, &tenant, Corpus::Wiki).unwrap();
        store.ensure(DIM, false).await.unwrap();
        let space = config.embedding_space_id();
        store
            .upsert_chunks(&[WikiPoint {
                tenant: tenant.graph_group(),
                path: "Zoo/Animals.md",
                title: "Animals",
                heading_path: "Animals > Large",
                index: 0,
                count: 1,
                tags: &[],
                text: "The pachyderm enclosure is on the north side.",
                sha: "sha",
                space: &space,
                source_mtime: 0,
                vector: direction("pachyderm").to_vec(),
            }])
            .await
            .unwrap();
        assert!(dir.join("index/vector-engram_wiki__t.db").is_file());

        let out = wiki_search(&config_path, &tenant, "elephant", 5)
            .await
            .unwrap();
        assert_eq!(out.legs["vector"], "ok", "{:?}", out.legs);
        let hit = out
            .results
            .iter()
            .find(|hit| hit.path == "Zoo/Animals.md")
            .unwrap_or_else(|| panic!("the chunk was not found: {:?}", out.results));
        assert!(hit.sources.iter().any(|s| s == "vector"), "{hit:?}");
        assert!(hit.text.contains("north side"), "{}", hit.text);
        std::fs::remove_dir_all(&dir).ok();
    }
}
