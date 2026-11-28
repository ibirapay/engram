//! The `UserPromptSubmit` hook: inject the memories matching each prompt.
//!
//! This runs before EVERY prompt the user sends, which sets the rules it has to
//! play by. It must fail open, it must respect its own enable switch, and it must
//! never outlast its budget — the recall call it makes was previously unbounded, so
//! a stalled Neo4j delayed the prompt indefinitely rather than being abandoned.

use clap::Parser;
use engram_config::Config;
use engram_hybrid::recall_fast;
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

#[tokio::main]
async fn main() {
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
    sweep_stale_state(&state_dir);
    let mut seen = load_seen(&state_path);

    // Fail open ON THE DEADLINE. Waiting for the call to return eventually is the
    // same as having no timeout from the user's point of view.
    //
    // recall_fast, not recall: the full path adds the graph's keyword and semantic
    // legs, which this per-prompt budget does not need.
    let budget = Duration::from_millis(inject.timeout_ms.max(250));
    let Ok(Ok(result)) = tokio::time::timeout(
        budget,
        recall_fast(&config_path, &tenant, &slug, prompt, inject.k.max(1)),
    )
    .await
    else {
        return;
    };

    let facts = fresh_facts(&result.facts, &seen, inject.max_facts);
    let fresh = result
        .results
        .into_iter()
        .filter(|item| seen.insert(item.file.clone()))
        .collect::<Vec<_>>();
    if fresh.is_empty() && facts.is_empty() {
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
}

/// Graph facts not yet injected this session, capped by recall.inject.max_facts.
///
/// From `result.facts`, which holds every fact: the fast leg's 1-hop facts are
/// not attributed to any memory, so printing only each item's `facts` dropped all
/// of them, and the hook injected memory names with no facts at all. Same section
/// and per-session dedup as hooks/memory-recall-inject.py.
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
