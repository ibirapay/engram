//! The real binaries with a fake rerank server: `engram-recall-hook` (what a prompt
//! injects, and the line it logs) and `engram-mcp` `memory_recall` (what the tool
//! returns). The server is an axum router on a loopback port; nothing here reaches the
//! operator's install, services or a real reranker.

use axum::{Router, extract::State, routing::post};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

struct Root(PathBuf);

impl Root {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        // tmpfs when the box has one: the hook's keyword index is SQLite, and an fsync
        // stall on a busy disk-backed /tmp outlasts the keyword leg's deadline.
        let shm = std::path::Path::new("/dev/shm");
        let base = if shm.is_dir() {
            shm.to_path_buf()
        } else {
            std::env::temp_dir()
        };
        let dir = base.join(format!(
            "engram-rerank-e2e-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir.canonicalize().unwrap())
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// How the fake answers: the score of each document (by the name its text starts with)
/// and how long it waits first.
#[derive(Clone)]
struct Behaviour {
    scores: Vec<(&'static str, f64)>,
    delay: Duration,
}

struct Fake {
    url: String,
    calls: Arc<Mutex<u32>>,
    _runtime: tokio::runtime::Runtime,
}

fn fake(behaviour: Behaviour) -> Fake {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let calls = Arc::new(Mutex::new(0));
    let state = (behaviour, calls.clone());
    let app = Router::new()
        .route(
            "/v1/rerank",
            post(
                |State((behaviour, calls)): State<(Behaviour, Arc<Mutex<u32>>)>,
                 axum::Json(body): axum::Json<Value>| async move {
                    *calls.lock().unwrap() += 1;
                    tokio::time::sleep(behaviour.delay).await;
                    let results: Vec<Value> = body["documents"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .enumerate()
                        .map(|(index, document)| {
                            let name = document.as_str().unwrap().split(' ').next().unwrap();
                            let score = behaviour
                                .scores
                                .iter()
                                .find(|(marker, _)| *marker == name)
                                .map_or(-50.0, |(_, score)| *score);
                            json!({"index": index, "relevance_score": score})
                        })
                        .collect();
                    axum::Json(json!({"results": results}))
                },
            ),
        )
        .with_state(state);
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    runtime.spawn(async move { axum::serve(listener, app).await.unwrap() });
    Fake {
        url: format!("http://127.0.0.1:{port}"),
        calls,
        _runtime: runtime,
    }
}

const SLUG: &str = "-proj";
const PROMPT: &str = "how does the gateway resolve names for the lab";

/// A store of four memories matching "gateway"; BM25 prefers a over b over c over d.
/// `yaml` is the rest of engram.yaml. Returns (home, config).
fn install(root: &Root, yaml: &str) -> (PathBuf, PathBuf) {
    let home = root.0.join("home");
    let store = root.0.join("projects").join(SLUG).join("memory");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    for (name, body) in [
        ("a", "gateway gateway gateway gateway resolves names"),
        ("b", "gateway gateway gateway routes traffic"),
        ("c", "gateway gateway answers questions"),
        ("d", "gateway once"),
    ] {
        std::fs::write(
            store.join(format!("{name}.md")),
            format!("---\nname: {name}\ndescription: note {name}\n---\n{body}\n"),
        )
        .unwrap();
    }
    let config = root.0.join("engram.yaml");
    std::fs::write(
        &config,
        format!("graph: {{backend: sqlite}}\nvector_store: {{enabled: false}}\n{yaml}\n"),
    )
    .unwrap();
    (home, config)
}

struct Hook {
    stdout: String,
    elapsed: Duration,
    log: Vec<Value>,
}

/// Run the prompt hook once. The floor log is read back from the throwaway home.
fn hook(root: &Root, home: &Path, config: &Path) -> Hook {
    let mut child = Command::new(env!("CARGO_BIN_EXE_engram-recall-hook"))
        .args(["--config"])
        .arg(config)
        .args(["--slug", SLUG])
        .env_clear()
        .env("HOME", home)
        .env("ENGRAM_BIN", home)
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let payload = json!({"prompt": PROMPT, "session_id": "s1", "cwd": root.0.join("x")});
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    let started = Instant::now();
    let output = child.wait_with_output().unwrap();
    let elapsed = started.elapsed();
    let log = std::fs::read_to_string(home.join("logs/rust-recall-inject/floor.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    Hook {
        stdout: String::from_utf8(output.stdout).unwrap(),
        elapsed,
        log,
    }
}

/// The memory names a hook injected, in order.
fn injected(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter_map(|line| line.strip_prefix("- "))
        .filter_map(|line| line.split(':').next())
        .map(String::from)
        .collect()
}

const WANTS_D_THEN_C: &[(&str, f64)] = &[("d", 9.0), ("c", 4.0), ("b", -1.0), ("a", -3.0)];

#[test]
fn the_hook_injects_the_reranked_top_k_and_logs_what_the_reranker_did() {
    let server = fake(Behaviour {
        scores: WANTS_D_THEN_C.to_vec(),
        delay: Duration::ZERO,
    });
    let root = Root::new("hook-rerank");
    let (home, config) = install(
        &root,
        &format!(
            "recall: {{inject: {{k: 2}}}}\naddons: {{rerank: llama_cpp}}\nrerank: {{url: '{}'}}\n",
            server.url
        ),
    );
    let out = hook(&root, &home, &config);
    assert_eq!(injected(&out.stdout), ["d", "c"], "{}", out.stdout);
    assert_eq!(*server.calls.lock().unwrap(), 1);

    // the reranker alone asks for a log line (no min_cosine is set)
    assert_eq!(out.log.len(), 1, "{:?}", out.log);
    let line = &out.log[0];
    assert_eq!(line["mode"], "off");
    assert!(line["floor"].is_null());
    assert_eq!(line["legs"]["rerank"], "ok");
    assert_eq!(line["rerank"]["k"], 2);
    assert!(line["rerank"]["ms"].is_number());
    let files: Vec<&str> = line["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["file"].as_str().unwrap())
        .collect();
    assert_eq!(files, ["d.md", "c.md", "b.md", "a.md"]);
    let injected_flags: Vec<bool> = line["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["injected"].as_bool().unwrap())
        .collect();
    assert_eq!(injected_flags, [true, true, false, false]);
    assert_eq!(line["items"][0]["rerank_score"], 9.0);
    assert!(line["items"][0]["decision"].is_null());
}

#[test]
fn the_floor_applies_to_the_pool_before_k_and_the_log_shows_both() {
    // `min_score` drops inside recall and is reported; the enforced cosine floor then
    // runs over the pool (the vector leg is off, so every cosine is unknown and kept)
    // and `k` is taken last.
    let server = fake(Behaviour {
        scores: WANTS_D_THEN_C.to_vec(),
        delay: Duration::ZERO,
    });
    let root = Root::new("hook-floor");
    let (home, config) = install(
        &root,
        &format!(
            "recall: {{inject: {{k: 3, min_cosine: 0.4, floor_mode: enforce}}}}\n\
             addons: {{rerank: llama_cpp}}\nrerank: {{url: '{}', min_score: 0}}\n",
            server.url
        ),
    );
    let out = hook(&root, &home, &config);
    // min_score 0 drops b (-1) and a (-3)
    assert_eq!(injected(&out.stdout), ["d", "c"], "{}", out.stdout);
    let line = &out.log[0];
    assert_eq!(line["mode"], "enforce");
    assert_eq!(line["floor"], 0.4);
    assert_eq!(line["rerank"]["dropped"].as_array().unwrap().len(), 2);
    assert_eq!(line["rerank"]["dropped"][0]["file"], "b.md");
    assert_eq!(line["items"][0]["decision"], "unknown");
}

#[test]
fn off_topic_prompts_inject_nothing_when_every_candidate_is_below_min_score() {
    let server = fake(Behaviour {
        scores: vec![],
        delay: Duration::ZERO,
    });
    let root = Root::new("hook-offtopic");
    let (home, config) = install(
        &root,
        &format!(
            "addons: {{rerank: llama_cpp}}\nrerank: {{url: '{}', min_score: -10}}\n",
            server.url
        ),
    );
    let out = hook(&root, &home, &config);
    assert_eq!(out.stdout, "", "nothing relevant, nothing injected");
    assert_eq!(out.log[0]["rerank"]["dropped"].as_array().unwrap().len(), 4);
}

#[test]
fn a_stalled_reranker_costs_the_hook_its_deadline_not_its_injection() {
    let server = fake(Behaviour {
        scores: WANTS_D_THEN_C.to_vec(),
        delay: Duration::from_secs(30),
    });
    let root = Root::new("hook-stall");
    let (home, config) = install(
        &root,
        &format!(
            "recall: {{inject: {{k: 2, timeout_ms: 1500}}}}\naddons: {{rerank: llama_cpp}}\n\
             rerank: {{url: '{}', timeout_ms: 20000}}\n",
            server.url
        ),
    );
    let out = hook(&root, &home, &config);
    // the fused order, within the budget
    assert_eq!(injected(&out.stdout), ["a", "b"], "{}", out.stdout);
    // The recall budget is 1500ms and the rerank deadline stops 300ms short of it. The
    // process start and exit are outside that budget, and a loaded box adds to them:
    // what is pinned is that the 20s `rerank.timeout_ms` and the 30s stall do not apply.
    assert!(
        out.elapsed < Duration::from_millis(2500),
        "{:?}",
        out.elapsed
    );
    let waited: u64 = out.log[0]["elapsed_ms"].as_u64().unwrap();
    assert!(
        waited < 1500,
        "the recall itself stayed inside inject.timeout_ms: {waited}ms"
    );
    let why = out.log[0]["legs"]["rerank"].as_str().unwrap();
    assert!(why.starts_with("fallback: timed out after "), "{why}");
    assert_eq!(out.log[0]["items"][0]["rerank_score"], Value::Null);
}

#[test]
fn without_the_add_on_the_hook_is_what_it_was_and_logs_nothing() {
    let server = fake(Behaviour {
        scores: WANTS_D_THEN_C.to_vec(),
        delay: Duration::ZERO,
    });
    let root = Root::new("hook-off");
    // a rerank: block alone selects nothing
    let (home, config) = install(
        &root,
        &format!(
            "recall: {{inject: {{k: 2}}}}\nrerank: {{url: '{}'}}\n",
            server.url
        ),
    );
    let out = hook(&root, &home, &config);
    assert_eq!(injected(&out.stdout), ["a", "b"], "{}", out.stdout);
    assert!(out.log.is_empty(), "{:?}", out.log);
    assert!(!home.join("logs/rust-recall-inject/floor.jsonl").exists());
    assert_eq!(*server.calls.lock().unwrap(), 0);
}

/// `memory_recall` over stdio: the reranked order and `rerank_score` reach the tool result.
#[test]
fn mcp_memory_recall_returns_the_reranked_results() {
    let server = fake(Behaviour {
        scores: WANTS_D_THEN_C.to_vec(),
        delay: Duration::ZERO,
    });
    let root = Root::new("mcp");
    let (home, config) = install(
        &root,
        &format!(
            "addons: {{rerank: llama_cpp}}\nrerank: {{url: '{}'}}\n",
            server.url
        ),
    );
    let ask = |k: u64| -> Value {
        let mut child = Command::new(env!("CARGO_BIN_EXE_engram-mcp"))
            .arg("--config")
            .arg(&config)
            .env_clear()
            .env("HOME", &home)
            .current_dir(&home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "memory_recall",
            "arguments": {"q": "gateway", "slug": SLUG, "k": k}}});
        writeln!(stdin, "{call}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        drop(stdin);
        let mut rest = String::new();
        stdout.read_to_string(&mut rest).ok();
        child.wait().ok();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_ne!(reply["result"]["isError"], json!(true), "{reply}");
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    let output = ask(3);
    let files: Vec<&str> = output["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["file"].as_str().unwrap())
        .collect();
    assert_eq!(files, ["d.md", "c.md", "b.md"]);
    assert_eq!(output["results"][0]["rerank_score"], 9.0);
    assert_eq!(output["legs"]["rerank"], "ok");
    assert_eq!(output["results"].as_array().unwrap().len(), 3);
}
