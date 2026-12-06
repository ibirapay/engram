//! The `UserPromptSubmit` hook: inject the memories matching each prompt.
//!
//! This runs before EVERY prompt the user sends, which sets the rules it has to
//! play by. It must fail open, it must respect its own enable switch, and it must
//! never outlast its budget — the recall call it makes was previously unbounded, so
//! a stalled Neo4j delayed the prompt indefinitely rather than being abandoned.

use clap::Parser;
use engram_config::{Config, FloorMode};
use engram_hybrid::observe::{self, FloorCounts, Observation, Outcome, Source};
use engram_hybrid::{Output, ResultItem, recall_fast_pool};
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    io::{BufRead, Read},
    path::{Path, PathBuf},
    time::Duration,
};

/// Session dedup state older than this is swept. Matches
/// `bin/hooks/memory-recall-inject.py`, which has always done this; the Rust hook
/// accumulated one file per session forever.
const STATE_TTL: Duration = Duration::from_secs(7 * 86_400);

/// Prompts shorter than this are not worth a recall round trip.
const MIN_PROMPT: usize = 25;

#[derive(Parser)]
struct Args {
    #[arg(long, env = "ENGRAM_CONFIG")]
    config: Option<PathBuf>,
    // allow_hyphen_values because EVERY engram slug starts with '-' (it is a
    // path with separators replaced), so clap read `--slug -home-alice` as a
    // missing value followed by an unknown flag. The documented invocation was
    // unusable as typed.
    #[arg(long, allow_hyphen_values = true)]
    slug: Option<String>,
    /// The agent identity to inject memories for. Required on an install that
    /// defines tenants; without it this hook injects nothing and says so on
    /// stderr rather than guessing which identity the session belongs to.
    #[arg(long, env = "ENGRAM_TENANT")]
    tenant: Option<String>,
    /// Resolve the store from the deepest ancestor of the session `cwd` that
    /// holds a known store, instead of the cwd itself. For clients with no
    /// per-directory memory of their own (Codex), whose sessions run in project
    /// subdirectories that are not stores.
    #[arg(long)]
    nearest_store: bool,
    /// Inject nothing into a session nobody is typing into. Codex runs its
    /// hooks for `codex exec` too — review gates, advisors, other agents — and
    /// says which kind of session it is only in the transcript's first record.
    #[arg(long)]
    interactive_only: bool,
}

#[derive(Deserialize)]
struct Prompt {
    prompt: String,
    session_id: Option<String>,
    /// The session's working directory, as the client (Claude Code, Codex)
    /// supplies it.
    cwd: Option<String>,
    transcript_path: Option<String>,
}

fn main() {
    let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    runtime.block_on(run());
    // Not a plain drop: dropping a runtime waits for its blocking tasks, and a recall
    // leg that outlived its deadline (a keyword index stuck on a slow disk) would hold
    // the hook, and with it the prompt, until SQLite returned. The output is written.
    runtime.shutdown_background();
}

async fn run() {
    let args = Args::parse();
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        return;
    }
    let Ok(payload) = serde_json::from_str::<Prompt>(&input) else {
        return;
    };
    let prompt = payload.prompt.trim();
    if prompt.len() < MIN_PROMPT || matches!(prompt.chars().next(), Some('/' | '!')) {
        return;
    }

    if args.interactive_only
        && payload
            .transcript_path
            .as_deref()
            .is_some_and(|path| automated_session(Path::new(path)))
    {
        return;
    }

    let config_path = engram_paths::config_path(args.config);
    // The hook runs inside a Claude Code session, so the session's project
    // directory IS the project whose memories are wanted — and that is the `cwd`
    // in the payload, not the hook process's own working directory, which is
    // whatever the harness happened to launch it in. The Python hook has always
    // used the payload value; reading current_dir() here resolved a different
    // store, and a store that does not exist injects nothing, silently. The slug
    // was hard-wired to "-root" before that.
    let config = Config::load(&config_path);
    let session_dir = payload
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from);
    let session_dir = match (&config, session_dir) {
        (Ok(config), Some(dir)) if args.nearest_store => {
            Some(engram_tenant::nearest_store_dir(config, &config_path, &dir).unwrap_or(dir))
        }
        (_, dir) => dir,
    };
    let derived = engram_paths::resolve_slug_in(args.slug.as_deref(), session_dir.as_deref());

    // recall.inject was read by the Python hook and ignored here: `enabled` had no
    // effect and `k` was the literal 4. A config that cannot be read leaves the
    // documented defaults in place rather than disabling recall.
    let inject = config
        .as_ref()
        .map(|config| config.recall.inject.clone())
        .unwrap_or_default();
    // `addons.observe: [log]`: one telemetry line per recall. Read here, while the
    // config is still in hand; a config that does not load has it off.
    let observe_on = config.as_ref().is_ok_and(|config| {
        config
            .observe_selection()
            .has(engram_config::ObserveAddon::Log)
    });
    if !inject.enabled {
        return;
    }

    // Resolve the identity before recalling anything.
    //
    // This hook is fail-open everywhere else — a missing config or a slow
    // backend simply injects nothing, because delaying the user's prompt is
    // worse than omitting context. A tenant failure is fail-open in the same
    // direction, and that is also the SAFE direction: injecting nothing costs
    // the user some context, while injecting another identity's memories is the
    // single outcome the tenant model exists to prevent.
    //
    // Unlike the other failures this one is reported on stderr. Everything here
    // is silent by design, and silence would hide the one mistake an operator is
    // likely to make while setting tenants up: registering this hook without
    // `--tenant`, which would otherwise look exactly like "no relevant
    // memories" forever. Hook stderr surfaces in Claude Code's debug output.
    let (tenant, slug) = match config
        .map_err(|error| error.to_string())
        .and_then(|config| {
            // The identity follows the session's store, derived from the
            // PAYLOAD cwd. This hook is registered once in settings.json and has
            // to serve every identity on the host, so a fixed --tenant could
            // serve one. A session in a directory no tenant claims injects
            // nothing and says so, rather than borrowing another identity.
            let tenant = engram_tenant::resolve_tenant(
                &config,
                args.tenant.as_deref(),
                &derived,
                args.slug.as_deref(),
            )
            .map_err(|error| error.to_string())?;
            let slug = tenant
                .choose_slug(args.slug.as_deref(), &derived)
                .map_err(|error| error.to_string())?;
            Ok((tenant, slug))
        }) {
        Ok(resolved) => resolved,
        Err(error) => {
            eprintln!("engram-recall-hook: not injecting: {error}");
            return;
        }
    };

    let session = payload
        .session_id
        .filter(|value| {
            !value.is_empty()
                && value
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        })
        .unwrap_or_else(|| "default".into());
    // `.parent().unwrap()` panicked on a parentless --config and silently wrote to
    // ./logs for a relative one.
    let state_dir = engram_paths::engram_home()
        .join("logs")
        .join("rust-recall-inject");
    let state_path = state_dir.join(format!("{session}.json"));
    let tenant_name = tenant.name().map(str::to_string);
    let prompt_chars = prompt.chars().count();
    sweep_stale_state(&state_dir);
    let mut seen = load_seen(&state_path);

    // Fail open ON THE DEADLINE. Waiting for the call to return eventually is the
    // same as having no timeout from the user's point of view.
    //
    // recall_fast, not recall: the full path adds the graph's keyword and semantic
    // legs, which this per-prompt budget does not need. The `_pool` form: with a
    // reranker (`addons.rerank`) it returns the reranked candidates, so the floor below
    // can drop a memory and the next candidate takes its place; without one it is
    // exactly `k` results, as before. Either way `k` is applied after the floor.
    let k = inject.k.max(1);
    let budget = Duration::from_millis(inject.timeout_ms.max(250));
    let started = std::time::Instant::now();
    let recalled = tokio::time::timeout(
        budget,
        recall_fast_pool(&config_path, &tenant, &slug, prompt, k),
    )
    .await;
    let elapsed = started.elapsed();
    let floor = inject.floor();
    // The telemetry line, minus what is decided after the recall (see `observe::complete`).
    let observation = |outcome, output, floor| Observation {
        source: Source::Hook,
        tenant: tenant_name.as_deref(),
        slug: &slug,
        prompt_chars,
        outcome,
        output,
        floor,
        injected: 0,
        injected_facts: 0,
        total_ms: elapsed.as_millis() as u64,
        budget_ms: Some(budget.as_millis() as u64),
    };
    let mut result = match recalled {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => {
            if let Some(floor) = floor {
                let record = floor_record(
                    &session,
                    &slug,
                    prompt,
                    Some(floor),
                    k,
                    elapsed,
                    Err(&error),
                );
                append_floor_log(&state_dir, &record);
            }
            observe::record_error(observe_on, &observation(Outcome::Error, None, None), &error);
            return;
        }
        Err(_) => {
            if let Some(floor) = floor {
                let reason = format!("timed out after {}ms", budget.as_millis());
                let record = floor_record(
                    &session,
                    &slug,
                    prompt,
                    Some(floor),
                    k,
                    elapsed,
                    Err(&reason),
                );
                append_floor_log(&state_dir, &record);
            }
            observe::record(observe_on, &observation(Outcome::Timeout, None, None));
            return;
        }
    };

    // The relevance floor runs BEFORE the per-session dedup: a memory it drops is not
    // marked seen, so it can still be injected later in the session when a prompt is
    // actually about it.
    let counts = floor.map(|floor| floor_counts(&result.results, floor));
    // Built while the output is whole; the injected counts are filled in at the exits.
    let line = observe_on.then(|| {
        observe::build_record(
            &observation(Outcome::Ok, Some(&result), counts),
            observe::now_secs(),
        )
    });
    let finish = |injected: usize, injected_facts: usize| {
        if let Some(line) = line {
            observe::complete(
                true,
                line,
                injected,
                injected_facts,
                started.elapsed().as_millis() as u64,
            );
        }
    };
    // The log is the floor's shadow log, and it also records what the reranker did
    // (`legs.rerank` exists only when `addons.rerank` is selected), so a reranker can be
    // evaluated with the floor off.
    if floor.is_some() || result.legs.contains_key("rerank") {
        let record = floor_record(&session, &slug, prompt, floor, k, elapsed, Ok(&result));
        append_floor_log(&state_dir, &record);
    }
    if let Some(floor) = floor
        && floor.1 == FloorMode::Enforce
    {
        result
            .results
            .retain(|item| floor_decision(item, floor.0) != Decision::Drop);
    }
    result.results.truncate(k);

    let facts = fresh_facts(&result.facts, &seen, inject.max_facts);
    let fresh = result
        .results
        .into_iter()
        .filter(|item| seen.insert(item.file.clone()))
        .collect::<Vec<_>>();
    if fresh.is_empty() && facts.is_empty() {
        finish(0, 0);
        return;
    }
    seen.extend(facts.iter().map(|fact| fact_key(fact)));
    let _ = std::fs::create_dir_all(&state_dir);
    let temp = state_path.with_extension(format!("json.{}.tmp", std::process::id()));
    if std::fs::write(&temp, serde_json::to_vec(&seen).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&temp, &state_path);
    } else {
        let _ = std::fs::remove_file(&temp);
    }

    println!("<relevant-memory>");
    for item in &fresh {
        println!("- {}: {}", item.name, item.description);
    }
    if !facts.is_empty() {
        println!("Graph facts (1-hop):");
        for fact in &facts {
            println!("- {fact}");
        }
    }
    println!("</relevant-memory>");
    // After the injection is written: telemetry never delays the answer.
    finish(fresh.len(), facts.len());
}

/// Graph facts not yet injected this session, capped by recall.inject.max_facts.
///
/// From `result.facts`, which holds every fact: the fast leg's 1-hop facts are
/// not attributed to any memory, so printing only each item's `facts` dropped all
/// of them, and the hook injected memory names with no facts at all. Same section
/// and per-session dedup as hooks/memory-recall-inject.py.
/// What the relevance floor makes of one recalled memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decision {
    /// Scored at or above the floor.
    Keep,
    /// Scored below it, or bounded below it (indexed, outside the vector leg's window).
    Drop,
    /// No score and no bound: the vector leg failed or timed out, or the memory is not
    /// indexed. Kept, so a dead embedder or a fresh memory degrades to today's
    /// behaviour rather than to an empty injection.
    Unknown,
}

fn floor_decision(item: &ResultItem, floor: f64) -> Decision {
    match (item.cosine, item.cosine_at_most) {
        (Some(cosine), _) if cosine >= floor => Decision::Keep,
        (Some(_), _) => Decision::Drop,
        (None, Some(bound)) if bound < floor => Decision::Drop,
        _ => Decision::Unknown,
    }
}

/// What the floor makes of every recalled memory, for the telemetry line. Counted
/// whether the floor is in shadow or enforce mode, and before enforcement drops any.
fn floor_counts(items: &[ResultItem], (min_cosine, mode): (f64, FloorMode)) -> FloorCounts {
    let mut counts = FloorCounts {
        min_cosine,
        mode: match mode {
            FloorMode::Shadow => "shadow",
            FloorMode::Enforce => "enforce",
        },
        kept: 0,
        dropped: 0,
        unknown: 0,
    };
    for item in items {
        match floor_decision(item, min_cosine) {
            Decision::Keep => counts.kept += 1,
            Decision::Drop => counts.dropped += 1,
            Decision::Unknown => counts.unknown += 1,
        }
    }
    counts
}

/// Characters of the (redacted) prompt kept in the floor log: enough to label the
/// prompt later, not a transcript.
const FLOOR_LOG_PROMPT_CHARS: usize = 300;

/// The floor log rotates to `floor.jsonl.1` past this size.
const FLOOR_LOG_MAX_BYTES: u64 = 4 << 20;

/// One floor-log line: what was recalled, each memory's score and the decision, the
/// legs' statuses and the elapsed time — the data for calibrating the floor and for
/// the hook's latency under load. Written in shadow and enforce mode alike.
///
/// `floor` is `None` when only the reranker asked for the line (`min_cosine` unset):
/// `floor` is then `null`, `mode` is `off` and every `decision` is `null`. With a
/// reranker the line also carries, per item, `rerank_score` and `injected` (whether the
/// memory is among the `k` the hook injects, before the per-session dedup), and a
/// `rerank` object with the call's `ms`, `k` and the candidates `min_score` `dropped`.
fn floor_record(
    session: &str,
    slug: &str,
    prompt: &str,
    floor: Option<(f64, FloorMode)>,
    k: usize,
    elapsed: Duration,
    result: Result<&Output, &str>,
) -> serde_json::Value {
    let prompt: String = engram_secrets::redact(prompt)
        .0
        .chars()
        .take(FLOOR_LOG_PROMPT_CHARS)
        .collect();
    let mut record = serde_json::json!({
        "ts": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_secs())
            .unwrap_or_default(),
        "session": session,
        "slug": slug,
        "prompt": prompt,
        "floor": floor.map(|(floor, _)| floor),
        "mode": match floor.map(|(_, mode)| mode) {
            Some(FloorMode::Shadow) => "shadow",
            Some(FloorMode::Enforce) => "enforce",
            None => "off",
        },
        "elapsed_ms": elapsed.as_millis() as u64,
    });
    match result {
        Ok(output) => {
            record["legs"] = serde_json::json!(output.legs);
            record["facts"] = serde_json::json!(output.facts.len());
            let reranked = output.legs.contains_key("rerank");
            let enforcing = matches!(floor, Some((_, FloorMode::Enforce)));
            let mut eligible = 0;
            record["items"] = output
                .results
                .iter()
                .map(|item| {
                    let decision = floor.map(|(floor, _)| floor_decision(item, floor));
                    let mut entry = serde_json::json!({
                        "file": item.file,
                        "sources": item.sources,
                        "cosine": item.cosine,
                        "cosine_at_most": item.cosine_at_most,
                        "decision": decision.map(|decision| format!("{decision:?}").to_lowercase()),
                    });
                    if reranked {
                        let kept = !(enforcing && decision == Some(Decision::Drop));
                        eligible += usize::from(kept);
                        entry["rerank_score"] = serde_json::json!(item.rerank_score);
                        entry["injected"] = serde_json::json!(kept && eligible <= k);
                    }
                    entry
                })
                .collect();
            if reranked {
                record["rerank"] = serde_json::json!({
                    "ms": output.rerank_ms,
                    "k": k,
                    "dropped": output.rerank_dropped,
                });
            }
        }
        Err(error) => record["error"] = serde_json::json!(error),
    }
    record
}

/// Append one line, owner-only (it holds prompt text), rotating once past the cap.
/// Best effort: the log must never cost the prompt its injection.
fn append_floor_log(state_dir: &Path, record: &serde_json::Value) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let _ = std::fs::create_dir_all(state_dir);
    let path = state_dir.join("floor.jsonl");
    if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > FLOOR_LOG_MAX_BYTES) {
        let _ = std::fs::rename(&path, state_dir.join("floor.jsonl.1"));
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

fn fresh_facts(all: &[String], seen: &BTreeSet<String>, max: usize) -> Vec<String> {
    // Redacted before dedup and printing: facts reach the model verbatim, and
    // legacy/imported facts never passed the save-time secret guard.
    all.iter()
        .map(|fact| engram_secrets::redact(fact).0)
        .filter(|fact| !seen.contains(&fact_key(fact)))
        .take(max)
        .collect()
}

/// Facts share the session state with memory files; the prefix keeps them apart.
fn fact_key(fact: &str) -> String {
    format!("fact:{fact}")
}

/// Whether a Codex transcript's `session_meta` says no human is driving it:
/// `codex exec`, or a subagent / guardian-review thread. Anything unreadable or
/// unrecognised is treated as interactive, so a format change costs a skipped
/// filter rather than every prompt's recall.
fn automated_session(transcript: &Path) -> bool {
    let Ok(file) = std::fs::File::open(transcript) else {
        return false;
    };
    // The first record carries the full base instructions, so it is large, but
    // it is one line; the cap only guards against a file that is not JSONL.
    let mut first = String::new();
    if std::io::BufReader::new(file)
        .take(8 << 20)
        .read_line(&mut first)
        .is_err()
    {
        return false;
    }
    let Ok(record) = serde_json::from_str::<serde_json::Value>(&first) else {
        return false;
    };
    if record.get("type").and_then(|kind| kind.as_str()) != Some("session_meta") {
        return false;
    }
    let meta = &record["payload"];
    let interactive = matches!(
        meta.get("source").and_then(|source| source.as_str()),
        Some("cli" | "vscode")
    );
    let top_level = meta
        .get("thread_source")
        .and_then(|thread| thread.as_str())
        .is_none_or(|thread| thread == "user");
    !(interactive && top_level)
}

fn load_seen(path: &std::path::Path) -> BTreeSet<String> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Drop session state files older than [`STATE_TTL`]. Cheap, best-effort, and
/// never a reason to skip injection.
fn sweep_stale_state(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| std::time::SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age > STATE_TTL);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn unattributed_facts_are_injected_once_per_session() {
        let all = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let mut seen = BTreeSet::new();
        assert_eq!(fresh_facts(&all, &seen, 2), ["a", "b"]);
        seen.extend(["a", "b"].map(fact_key));
        seen.insert("b".into()); // a memory FILE named "b" must not hide fact "b"
        assert_eq!(fresh_facts(&all, &seen, 6), ["c"]);
        seen.insert(fact_key("c"));
        assert!(fresh_facts(&all, &seen, 6).is_empty());
    }

    fn item(file: &str, cosine: Option<f64>, cosine_at_most: Option<f64>) -> ResultItem {
        ResultItem {
            file: file.into(),
            name: file.into(),
            description: String::new(),
            sources: vec!["keyword".into()],
            facts: Vec::new(),
            cosine,
            cosine_at_most,
            rerank_score: None,
        }
    }

    #[test]
    fn the_floor_keeps_drops_and_never_guesses() {
        assert_eq!(
            floor_decision(&item("a", Some(0.62), None), 0.45),
            Decision::Keep
        );
        assert_eq!(
            floor_decision(&item("a", Some(0.45), None), 0.45),
            Decision::Keep
        );
        assert_eq!(
            floor_decision(&item("a", Some(0.31), None), 0.45),
            Decision::Drop
        );
        // Outside the window, under a bound that is itself below the floor.
        assert_eq!(
            floor_decision(&item("a", None, Some(0.30)), 0.45),
            Decision::Drop
        );
        // A bound above the floor says nothing.
        assert_eq!(
            floor_decision(&item("a", None, Some(0.50)), 0.45),
            Decision::Unknown
        );
        // No vector answer, or not indexed: kept.
        assert_eq!(
            floor_decision(&item("a", None, None), 0.45),
            Decision::Unknown
        );
    }

    #[test]
    fn floor_counts_tally_the_three_decisions() {
        let items = [
            item("keep.md", Some(0.7), None),
            item("drop.md", Some(0.2), None),
            item("bound.md", None, Some(0.1)),
            item("unknown.md", None, None),
            item("unknown2.md", None, Some(0.9)),
        ];
        let counts = floor_counts(&items, (0.45, FloorMode::Shadow));
        assert_eq!(
            (counts.kept, counts.dropped, counts.unknown),
            (1, 2, 2),
            "{counts:?}"
        );
        assert_eq!(counts.mode, "shadow");
        assert_eq!(counts.min_cosine, 0.45);
        assert_eq!(
            floor_counts(&[], (0.45, FloorMode::Enforce)).mode,
            "enforce"
        );
    }

    #[test]
    fn a_floor_record_carries_scores_decisions_and_a_redacted_prompt() {
        let output = Output {
            query: String::new(),
            results: vec![
                item("on.md", Some(0.6), None),
                item("off.md", Some(0.3), None),
            ],
            facts: vec!["f".into()],
            neighbours: Vec::new(),
            legs: [("vector".to_string(), "ok".to_string())].into(),
            ..Output::default()
        };
        let prompt = format!(
            "use api_key=sk-proj-abcdefghijklmnopqrstuvwxyz1234 then {}",
            "the gateway runs unbound. ".repeat(30)
        );
        let record = floor_record(
            "s1",
            "-root",
            &prompt,
            Some((0.45, FloorMode::Shadow)),
            4,
            Duration::from_millis(42),
            Ok(&output),
        );
        assert_eq!(record["mode"], "shadow");
        assert_eq!(record["elapsed_ms"], 42);
        assert_eq!(record["facts"], 1);
        assert_eq!(record["items"][0]["decision"], "keep");
        assert_eq!(record["items"][1]["decision"], "drop");
        assert_eq!(record["items"][1]["cosine"], 0.3);
        let logged = record["prompt"].as_str().unwrap();
        assert!(!logged.contains("sk-proj-"), "{logged}");
        assert_eq!(logged.chars().count(), FLOOR_LOG_PROMPT_CHARS);

        let failed = floor_record(
            "s1",
            "-root",
            "p",
            Some((0.45, FloorMode::Enforce)),
            4,
            Duration::from_millis(2500),
            Err("timed out after 2500ms"),
        );
        assert_eq!(failed["mode"], "enforce");
        assert_eq!(failed["error"], "timed out after 2500ms");
        assert!(failed.get("items").is_none());
    }

    /// With a reranker the floor sees the whole pool and `k` is taken after it: an
    /// enforced drop is replaced by the next candidate, and the line says which `k` the
    /// hook injects and what the reranker scored.
    #[test]
    fn a_reranked_record_marks_what_is_injected_after_the_floor() {
        let mut low = item("low.md", Some(0.2), None);
        low.rerank_score = Some(7.5);
        let mut mid = item("mid.md", Some(0.6), None);
        mid.rerank_score = Some(3.0);
        let mut high = item("high.md", Some(0.7), None);
        high.rerank_score = Some(-1.0);
        let output = Output {
            query: String::new(),
            results: vec![low, mid, high, item("tail.md", Some(0.9), None)],
            facts: Vec::new(),
            neighbours: Vec::new(),
            legs: [("rerank".to_string(), "ok".to_string())].into(),
            rerank_dropped: Vec::new(),
            rerank_ms: Some(31),
            ..Output::default()
        };
        let line = |floor| {
            floor_record(
                "s",
                "-p",
                "p",
                floor,
                2,
                Duration::from_millis(5),
                Ok(&output),
            )
        };
        let enforced = line(Some((0.45, FloorMode::Enforce)));
        let flags: Vec<bool> = enforced["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["injected"].as_bool().unwrap())
            .collect();
        assert_eq!(flags, [false, true, true, false]);
        assert_eq!(enforced["items"][0]["decision"], "drop");
        assert_eq!(enforced["items"][0]["rerank_score"], 7.5);
        assert_eq!(enforced["rerank"]["ms"], 31);
        assert_eq!(enforced["rerank"]["k"], 2);
        // shadow: nothing is dropped, so the first two are the injected ones
        let shadow = line(Some((0.45, FloorMode::Shadow)));
        assert_eq!(shadow["items"][0]["injected"], true);
        assert_eq!(shadow["items"][2]["injected"], false);
        // no floor at all: decisions are null, the rest is as above
        let none = line(None);
        assert_eq!(none["mode"], "off");
        assert!(none["floor"].is_null());
        assert!(none["items"][0]["decision"].is_null());
        assert_eq!(none["items"][1]["injected"], true);
        // a recall without a reranker has none of these keys
        let plain = Output {
            legs: HashMap::new(),
            ..output
        };
        let record = floor_record(
            "s",
            "-p",
            "p",
            Some((0.45, FloorMode::Shadow)),
            2,
            Duration::from_millis(5),
            Ok(&plain),
        );
        assert!(record.get("rerank").is_none());
        assert!(record["items"][0].get("rerank_score").is_none());
        assert!(record["items"][0].get("injected").is_none());
    }

    #[test]
    fn the_floor_log_is_owner_only_and_rotates() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("engram-hook-floor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        append_floor_log(&dir, &serde_json::json!({"n": 1}));
        append_floor_log(&dir, &serde_json::json!({"n": 2}));
        let log = dir.join("floor.jsonl");
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "{\"n\":1}\n{\"n\":2}\n"
        );
        assert_eq!(
            std::fs::metadata(&log).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::write(&log, vec![b'x'; (FLOOR_LOG_MAX_BYTES + 1) as usize]).unwrap();
        append_floor_log(&dir, &serde_json::json!({"n": 3}));
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "{\"n\":3}\n");
        assert!(dir.join("floor.jsonl.1").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn injected_facts_are_redacted() {
        let all = vec!["the key is api_key=sk-proj-abcdefghijklmnopqrstuvwxyz1234".to_string()];
        let out = fresh_facts(&all, &BTreeSet::new(), 6);
        assert_eq!(out.len(), 1);
        assert!(!out[0].contains("sk-proj-"), "{out:?}");
    }

    /// Write a transcript holding `contents`, and return its path. The
    /// directory is unique per call so parallel tests cannot collide.
    fn transcript(label: &str, contents: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("engram-hook-{}-{label}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rollout.jsonl");
        std::fs::write(&path, contents).unwrap();
        path
    }

    fn session_meta(payload: serde_json::Value) -> String {
        format!(
            "{}\n{}\n",
            serde_json::json!({"type":"session_meta","payload":payload}),
            serde_json::json!({"type":"event_msg","payload":{}})
        )
    }

    fn automated(label: &str, contents: &str) -> bool {
        let path = transcript(label, contents);
        let result = automated_session(&path);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        result
    }

    #[test]
    fn exec_and_subagent_sessions_are_automated() {
        use serde_json::json;
        assert!(automated("exec", &session_meta(json!({"source":"exec"}))));
        assert!(automated(
            "subagent-thread",
            &session_meta(json!({"source":"cli","thread_source":"subagent"}))
        ));
        assert!(automated(
            "guardian",
            &session_meta(json!({"source":"cli","thread_source":"guardian_review"}))
        ));
        // Codex records a spawned subagent's source as an object, not a string.
        assert!(automated(
            "subagent-source",
            &session_meta(json!({"source":{"subagent":{"parent":"x"}}}))
        ));
    }

    #[test]
    fn interactive_sessions_are_not_automated() {
        use serde_json::json;
        assert!(!automated("cli", &session_meta(json!({"source":"cli"}))));
        assert!(!automated(
            "cli-user",
            &session_meta(json!({"source":"cli","thread_source":"user"}))
        ));
        assert!(!automated(
            "vscode",
            &session_meta(json!({"source":"vscode"}))
        ));
    }

    /// An unreadable or unrecognised transcript fails OPEN: a format change
    /// costs the filter, not every prompt's recall.
    #[test]
    fn unreadable_or_unrecognised_transcripts_fail_open() {
        assert!(!automated_session(Path::new("/nonexistent/rollout.jsonl")));
        assert!(!automated("empty", ""));
        assert!(!automated("not-json", "this is not json\n"));
        assert!(!automated(
            "not-meta",
            "{\"type\":\"event_msg\",\"payload\":{\"source\":\"exec\"}}\n"
        ));
    }
}
