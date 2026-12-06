//! Recall telemetry: the `log` observe add-on.
//!
//! One JSON line per recall, appended to `<log dir>/observe/recall.jsonl` when
//! `addons.observe` lists `log`. The point is to see a recall that SILENTLY degrades:
//! the hook's vector leg timed out on most long prompts for weeks and the only trace
//! was a shadow-floor log full of "unknown" decisions. This file says, per recall and
//! per leg, whether it answered, how long it took and how many hits it returned.
//!
//! What a line holds, and what it never does: counts, durations, closed-set status and
//! reason words, the tenant name and the store slug, and the prompt's LENGTH IN
//! CHARACTERS. Never the prompt, a memory's name, description or body, a fact, a file
//! name, or the text of an error (an error can echo the query: an FTS5 syntax error
//! names the token it choked on). Leg statuses come from [`classify_leg`], which turns
//! the free-text `legs` strings of an [`crate::Output`] into a status and a reason from
//! a fixed vocabulary.
//!
//! Writing is best effort and cheap, because the hook calls it on every prompt: one
//! `write(2)` of one line to an `O_APPEND` file (no fsync), after the injection has
//! been printed, with every error swallowed. The file is mode 0600 and rotates to
//! `recall.jsonl.1` past [`LOG_MAX_BYTES`], so the log holds between one and two
//! generations (about 16 MiB, tens of thousands of recalls).
//!
//! The `prometheus` add-on reads this file back ([`metrics`]); Atlas reads it too
//! (`atlas/atlas_api.py`, `GET /api/atlas/recall-health`). Both parse the schema
//! below, so a field is only ever added, and [`SCHEMA_VERSION`] bumps for a change a
//! reader cannot ignore.
//!
//! ```text
//! {"v":1,"ts":1733400000,"source":"hook","mode":"fast","outcome":"ok",
//!  "tenant":"work","slug":"-root","prompt_chars":812,
//!  "legs":{"keyword":{"status":"ok","ms":12,"hits":8},
//!          "vector":{"status":"timeout","ms":1000,"hits":0,"reason":"timeout"},
//!          "graph":{"status":"ok","ms":40,"hits":3}},
//!  "fused":4,"results":4,"scored":0,
//!  "floor":{"min_cosine":0.45,"mode":"shadow","kept":0,"dropped":0,"unknown":4},
//!  "injected":3,"injected_facts":2,"total_ms":1003,"budget_ms":2500}
//! ```

pub mod metrics;

use crate::Output;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The `v` of every line.
pub const SCHEMA_VERSION: u32 = 1;

/// The log rotates to `recall.jsonl.1` once it is larger than this.
pub const LOG_MAX_BYTES: u64 = 8 << 20;

/// The recall legs a line reports, in the order they are written.
pub const LEGS: [&str; 3] = ["keyword", "vector", "graph"];

/// Who ran the recall.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The prompt hook (`engram-recall-hook`): fast mode, under a budget.
    Hook,
    /// The MCP server's `memory_recall` / `memory_recall_hybrid`.
    Mcp,
    /// `GET /api/v1/recall` on `engram-app`.
    Api,
}

impl Source {
    pub const fn name(self) -> &'static str {
        match self {
            Source::Hook => "hook",
            Source::Mcp => "mcp",
            Source::Api => "api",
        }
    }
}

/// How one leg of one recall went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegStatus {
    /// It answered (possibly with no hits).
    Ok,
    /// It hit its own deadline.
    Timeout,
    /// It failed, or answered degraded.
    Error,
    /// It did not run because there was nothing for it to do (no usable tokens, the
    /// graph is not built yet, a scope it must not serve).
    Skipped,
    /// It is switched off (`vector_store.enabled: false`, or Graphiti's own ordering
    /// replaced it).
    Disabled,
}

impl LegStatus {
    pub const ALL: [LegStatus; 5] = [
        LegStatus::Ok,
        LegStatus::Timeout,
        LegStatus::Error,
        LegStatus::Skipped,
        LegStatus::Disabled,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            LegStatus::Ok => "ok",
            LegStatus::Timeout => "timeout",
            LegStatus::Error => "error",
            LegStatus::Skipped => "skipped",
            LegStatus::Disabled => "disabled",
        }
    }
}

/// The measured side of one leg: how long it ran inside the recall, and how many hits
/// it returned (files, plus facts for the graph leg).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LegTrace {
    pub ms: u64,
    pub hits: usize,
}

/// What a recall measured about itself, carried on [`crate::Output`] (never serialised
/// with it). Filled by every recall, whether or not telemetry is on: it is a handful of
/// integers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecallTrace {
    /// `fast` (the hook's recall) or `full`.
    pub mode: &'static str,
    pub keyword: LegTrace,
    pub vector: LegTrace,
    pub graph: LegTrace,
    /// Files that survived the fusion, before they were read from disk.
    pub fused: usize,
    /// Results that carry a cosine (the vector leg scored them).
    pub scored: usize,
    /// The recall's own wall time.
    pub total_ms: u64,
    /// `addons.observe` lists `log`: the caller should write a line.
    pub log: bool,
}

impl RecallTrace {
    fn leg(&self, name: &str) -> LegTrace {
        match name {
            "keyword" => self.keyword,
            "vector" => self.vector,
            _ => self.graph,
        }
    }
}

/// The relevance floor's verdicts for one recall (the hook's, when `min_cosine` is set).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FloorCounts {
    pub min_cosine: f64,
    /// `shadow` or `enforce`.
    pub mode: &'static str,
    pub kept: usize,
    pub dropped: usize,
    pub unknown: usize,
}

/// How the recall as a whole ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// It answered (legs may still have failed: see `legs`).
    Ok,
    /// The caller's overall budget ran out before it answered (the hook's
    /// `recall.inject.timeout_ms`); there are no per-leg figures.
    Timeout,
    /// It failed outright (unreadable store, tenant refusal, config).
    Error,
}

impl Outcome {
    pub const fn name(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Timeout => "timeout",
            Outcome::Error => "error",
        }
    }
}

/// Everything one line is built from.
pub struct Observation<'a> {
    pub source: Source,
    /// The tenant's name; `None` on an install with no tenants.
    pub tenant: Option<&'a str>,
    pub slug: &'a str,
    /// The prompt's length in characters. The prompt itself is never recorded.
    pub prompt_chars: usize,
    pub outcome: Outcome,
    /// The recall's output, when it answered.
    pub output: Option<&'a Output>,
    pub floor: Option<FloorCounts>,
    /// Memories and facts the caller actually put in front of the model.
    pub injected: usize,
    pub injected_facts: usize,
    /// Wall time the caller saw, including everything around the recall.
    pub total_ms: u64,
    /// The caller's budget, when it has one (the hook).
    pub budget_ms: Option<u64>,
}

impl<'a> Observation<'a> {
    /// The observation of a full recall that handed its whole answer to the caller (the
    /// MCP tools and the HTTP API): `Ok` when there is an output, else `Error`; the
    /// injected counts are what the answer holds; no floor and no budget.
    pub fn answered(
        source: Source,
        tenant: Option<&'a str>,
        slug: &'a str,
        prompt_chars: usize,
        output: Option<&'a Output>,
        total_ms: u64,
    ) -> Self {
        Self {
            source,
            tenant,
            slug,
            prompt_chars,
            outcome: if output.is_some() {
                Outcome::Ok
            } else {
                Outcome::Error
            },
            output,
            floor: None,
            injected: output.map_or(0, |output| output.results.len()),
            injected_facts: output.map_or(0, |output| output.facts.len()),
            total_ms,
            budget_ms: None,
        }
    }
}

/// A leg's status and, when it is not a plain success, why, from a fixed vocabulary.
///
/// `text` is the leg's entry in [`Output::legs`]; it is read, never copied. Anything
/// not recognised as ok, disabled, skipped or timed out is an error, so a new failure
/// text is reported as one rather than as success.
pub fn classify_leg(text: &str) -> (LegStatus, Option<&'static str>) {
    let text = text.trim();
    if text == "ok"
        || text.starts_with("ok ")
        || text == crate::FAST_FACTS_OK
        || text == crate::GRAPHITI_LEG_OK
    {
        return (LegStatus::Ok, None);
    }
    if text.starts_with("disabled") {
        return (LegStatus::Disabled, None);
    }
    if text == crate::LEG_NO_TOKENS
        || text == crate::LEG_GRAPH_NOT_BUILT
        || text.contains(crate::SCOPE_REFUSAL_MARK)
    {
        return (LegStatus::Skipped, None);
    }
    if text.contains(crate::TIMED_OUT) {
        return (LegStatus::Timeout, Some("timeout"));
    }
    (LegStatus::Error, Some(error_reason(text)))
}

/// A closed vocabulary for why a leg failed. The text is only ever matched, never
/// stored: it can echo the prompt.
fn error_reason(text: &str) -> &'static str {
    let lower = text.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| lower.contains(needle));
    if has(&[
        "error sending request",
        "connection",
        "connect",
        "refused",
        "dns",
        "unreachable",
        "broken pipe",
    ]) {
        "unreachable"
    } else if has(&[
        "unauthorized",
        "forbidden",
        "401",
        "403",
        "api key",
        "api-key",
    ]) {
        "auth"
    } else if has(&["not built", "unknown graph add-on", "add-on"]) {
        "addon"
    } else if has(&["degraded"]) {
        "degraded"
    } else if has(&["memory store", "no such file"]) {
        "store"
    } else if has(&["status", "http"]) {
        "http"
    } else if has(&["sqlite", "database", "neo4j", "cypher", "bolt", "locked"]) {
        "database"
    } else if has(&["embedding", "dimension", "model"]) {
        "embedding"
    } else {
        "other"
    }
}

/// A closed code for an overall failure (a recall that returned `Err`, or the hook's
/// own refusals). The error text can name paths and echo input, so it is matched, not
/// kept.
pub fn error_code(text: &str) -> &'static str {
    let lower = text.to_ascii_lowercase();
    if lower.contains("timed out") {
        "timeout"
    } else if lower.contains("memory store") || lower.contains("not own") {
        "store"
    } else if lower.contains("tenant") {
        "tenant"
    } else if lower.contains("config") || lower.contains("yaml") {
        "config"
    } else if lower.contains("graphiti") {
        "graphiti"
    } else {
        "other"
    }
}

/// The line for one recall. Pure: no clock except `now`, no I/O.
pub fn build_record(observation: &Observation<'_>, now_secs: u64) -> Value {
    let trace = observation.output.map(|output| &output.trace);
    let mut legs = serde_json::Map::new();
    if let Some(output) = observation.output {
        for name in LEGS {
            let measured = output.trace.leg(name);
            let mut leg = serde_json::Map::new();
            let (status, reason) = match output.legs.get(name) {
                Some(text) => classify_leg(text),
                // A leg that wrote no status did not run.
                None => (LegStatus::Skipped, None),
            };
            leg.insert("status".into(), json!(status.name()));
            leg.insert("ms".into(), json!(measured.ms));
            leg.insert("hits".into(), json!(measured.hits));
            if let Some(reason) = reason {
                leg.insert("reason".into(), json!(reason));
            }
            legs.insert(name.into(), Value::Object(leg));
        }
    }
    json!({
        "v": SCHEMA_VERSION,
        "ts": now_secs,
        "source": observation.source.name(),
        "mode": trace.map_or(
            if observation.source == Source::Hook { "fast" } else { "full" },
            |trace| trace.mode,
        ),
        "outcome": observation.outcome.name(),
        "tenant": observation.tenant,
        "slug": observation.slug,
        "prompt_chars": observation.prompt_chars,
        "legs": legs,
        "fused": trace.map_or(0, |trace| trace.fused),
        "results": observation.output.map_or(0, |output| output.results.len()),
        // Counted over the same results as `results`: with a reranker the trace saw the
        // whole candidate pool, and a pool-wide count over a k-wide denominator gave the
        // summary negative unscored rates.
        "scored": observation.output.map_or(0, |output| {
            output.results.iter().filter(|item| item.cosine.is_some()).count()
        }),
        "floor": observation.floor.map(|floor| json!({
            "min_cosine": floor.min_cosine,
            "mode": floor.mode,
            "kept": floor.kept,
            "dropped": floor.dropped,
            "unknown": floor.unknown,
        })),
        "injected": observation.injected,
        "injected_facts": observation.injected_facts,
        "total_ms": observation.total_ms,
        "budget_ms": observation.budget_ms,
    })
}

/// The line for a recall that failed outright, with a closed `error` code.
pub fn error_record(observation: &Observation<'_>, error: &str, now_secs: u64) -> Value {
    let mut record = build_record(observation, now_secs);
    record["error"] = json!(error_code(error));
    record
}

/// The telemetry directory: `<log dir>/observe`. The log directory is
/// `ENGRAM_LOG_DIR` (the one the Python tools and the daemon use) when set, else
/// `<engram home>/logs`, where the hook's floor log already lives.
pub fn observe_dir() -> PathBuf {
    let base = std::env::var("ENGRAM_LOG_DIR")
        .ok()
        .map(|dir| dir.trim().to_string())
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| engram_paths::engram_home().join("logs"));
    base.join("observe")
}

/// The telemetry file inside `dir`.
pub fn log_path(dir: &Path) -> PathBuf {
    dir.join("recall.jsonl")
}

/// Append one line to the telemetry log in `dir`, rotating once past the cap.
/// Best effort by construction: it returns nothing, and a failure of any step (no
/// directory, a full disk, a read-only mount) is dropped, so telemetry can never cost
/// a recall its answer or add a failure mode to the hook. No fsync, one `write`, under
/// a lock shared with every other writer (see below).
pub fn append(dir: &Path, record: &Value) {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if !dir.is_dir() {
        let _ = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir);
    }
    let path = log_path(dir);
    // Rotation and the append run under one interprocess lock, taken without waiting:
    // two recalls finishing together would otherwise both see the oversized file, and
    // the second rename would replace the generation the first just kept. A contended
    // lock is retried for at most ~20 ms (it is held for one rename and one write, but a
    // concurrent fork can briefly carry the descriptor until its exec), then the line is
    // dropped (best effort) rather than delay the hook any further.
    let Ok(lock) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(dir.join("recall.jsonl.lock"))
    else {
        return;
    };
    let mut attempts = 0;
    while lock.try_lock().is_err() {
        attempts += 1;
        if attempts > 20 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > LOG_MAX_BYTES) {
        let _ = std::fs::rename(&path, dir.join("recall.jsonl.1"));
    }
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)
    else {
        return;
    };
    let mut line = record.to_string();
    line.push('\n');
    let _ = file.write_all(line.as_bytes());
}

/// Finish a line built before the caller knew what it would inject: set the injected
/// counts and the caller's total latency, then write it (when `enabled`). The hook
/// builds its line while it still owns the recall's output and completes it at each
/// of its exits.
pub fn complete(
    enabled: bool,
    mut record: Value,
    injected: usize,
    injected_facts: usize,
    total_ms: u64,
) {
    if enabled {
        record["injected"] = json!(injected);
        record["injected_facts"] = json!(injected_facts);
        record["total_ms"] = json!(total_ms);
        append(&observe_dir(), &record);
    }
}

/// Record one observation in `dir` when `enabled` (the `log` add-on is on). When it is
/// off nothing is touched: no directory, no file.
pub fn record_in(dir: &Path, enabled: bool, observation: &Observation<'_>) {
    if enabled {
        append(dir, &build_record(observation, now_secs()));
    }
}

/// [`record_in`] for a recall that failed outright, with a closed `error` code.
pub fn record_error_in(dir: &Path, enabled: bool, observation: &Observation<'_>, error: &str) {
    if enabled {
        append(dir, &error_record(observation, error, now_secs()));
    }
}

/// Record one observation in the default telemetry directory ([`observe_dir`]).
pub fn record(enabled: bool, observation: &Observation<'_>) {
    if enabled {
        record_in(&observe_dir(), true, observation);
    }
}

/// Record a failed recall in the default telemetry directory.
pub fn record_error(enabled: bool, observation: &Observation<'_>, error: &str) {
    if enabled {
        record_error_in(&observe_dir(), true, observation, error);
    }
}

/// Whether `addons.observe` in the config at `path` lists `log`. For the paths where no
/// recall output carries the answer (a recall that failed). A config that does not load
/// is off.
pub fn log_enabled(config_path: &Path) -> bool {
    engram_config::Config::load(config_path).is_ok_and(|config| {
        config
            .observe_selection()
            .has(engram_config::ObserveAddon::Log)
    })
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
