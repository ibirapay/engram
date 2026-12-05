//! The real binary: `engram-graph-copy` between SQLite files.
//!
//! The Neo4j and Graphiti ends are exercised against a real server by
//! `crates/engram-graph/tests/conformance.rs`; here the command's own rules are
//! checked: the copy is verified, the source is never written, and every refusal
//! (no slug, a foreign slug, the same file, an empty source, a missing source, an
//! unbuilt destination) exits 1 with its reason. Every run is sandboxed: the
//! environment is cleared and `HOME` is a temp directory.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use engram_graph::NativeTriple;
use engram_graph::sqlite::SqliteGraph;
use engram_tenant::GraphScope;
use serde_json::Value;

/// homelab owns `-root` (populated) and `-srv-a` (empty); bbhost owns `-srv-b`.
const TENANTS: &str = "tenants:\n  \
     homelab:\n    slugs: ['-root', '-srv-a']\n  \
     bbhost:\n    slugs: ['-srv-b']\n";

struct Sandbox(PathBuf);

impl Sandbox {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "engram-graph-copy-cli-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(dir.join("home")).unwrap();
        std::fs::create_dir_all(dir.join("engram")).unwrap();
        std::fs::write(dir.join("engram").join("engram.yaml"), TENANTS).unwrap();
        let sandbox = Self(dir);
        populate(&sandbox.source());
        sandbox
    }

    fn source(&self) -> PathBuf {
        self.0.join("engram").join("index").join("graph.db")
    }

    fn other(&self) -> PathBuf {
        self.0.join("copy.db")
    }

    fn run(&self, argv: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_engram-graph-copy"))
            .arg("--config")
            .arg(self.0.join("engram").join("engram.yaml"))
            .args(argv)
            .env_clear()
            .env("HOME", self.0.join("home"))
            .output()
            .expect("engram-graph-copy runs")
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// homelab/-root: a.md (committed, a fact with a vector, a triple) and b.md (a
/// fact, never committed); bbhost/-srv-b: d.md.
fn populate(db: &Path) {
    let graph = SqliteGraph::open(db).unwrap();
    for (tenant, slug, file) in [
        ("homelab", "-root", "a.md"),
        ("homelab", "-root", "b.md"),
        ("bbhost", "-srv-b", "d.md"),
    ] {
        let scope = GraphScope::unchecked(tenant, slug);
        graph
            .upsert_memory(&scope, file, "n", "d", "corpo", 1)
            .unwrap();
        graph
            .replace_facts(&scope, file, &[format!("{file} runs on gateway")])
            .unwrap();
        graph
            .replace_triples(
                &scope,
                file,
                &[NativeTriple {
                    subject: "gateway".into(),
                    relation: "hosts".into(),
                    object: file.into(),
                    confidence: 0.9,
                    temporal: "current".into(),
                }],
            )
            .unwrap();
    }
    let root = GraphScope::unchecked("homelab", "-root");
    graph
        .set_fact_embeddings(&root, "a.md", &[("a.md runs on gateway", vec![0.5, -0.25])])
        .unwrap();
    graph
        .mark_memory_current(&root, "a.md", "sha", "space")
        .unwrap();
}

fn report(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "exit {:?}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is not one JSON document ({error}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

fn refusal(output: &Output) -> String {
    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_copy_is_verified_and_the_source_is_not_written() {
    let sandbox = Sandbox::new("copy");
    let before = std::fs::read(sandbox.source()).unwrap();
    let other = sandbox.other();
    let output = sandbox.run(&[
        "--from",
        "sqlite",
        "--to",
        "sqlite",
        "--slug",
        "-root",
        "--to-db",
        other.to_str().unwrap(),
        "--json",
    ]);
    let report = report(&output);
    assert_eq!(report["tenant"], "homelab");
    assert_eq!(report["source"], report["destination"]);
    assert_eq!(report["source"]["memories"], 2);
    assert_eq!(report["source"]["facts"], 2);
    assert_eq!(report["source"]["facts_embedded"], 1);
    assert_eq!(report["source"]["triples"], 2);
    assert_eq!(std::fs::read(sandbox.source()).unwrap(), before);
    // Only the named store was copied.
    let copy = SqliteGraph::open_read_only(&other).unwrap();
    assert_eq!(copy.counts().unwrap().memories, 2);
    let root = GraphScope::unchecked("homelab", "-root");
    assert_eq!(copy.synced_files(&root).unwrap().len(), 1);
}

#[test]
fn text_output_names_both_ends_and_the_verification() {
    let sandbox = Sandbox::new("text");
    let other = sandbox.other();
    let output = sandbox.run(&[
        "--from",
        "sqlite",
        "--to",
        "sqlite",
        "--slug",
        "-root",
        "--to-db",
        other.to_str().unwrap(),
    ]);
    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("sqlite homelab/-root: 2 memories, 2 facts (1 embedded), 2 triples"));
    assert!(text.contains("verified: the destination's manifest equals the source's"));
}

#[test]
fn a_dry_run_writes_nothing() {
    let sandbox = Sandbox::new("dry");
    let other = sandbox.other();
    let output = sandbox.run(&[
        "--from",
        "sqlite",
        "--to",
        "sqlite",
        "--slug",
        "-root",
        "--to-db",
        other.to_str().unwrap(),
        "--dry-run",
        "--json",
    ]);
    let report = report(&output);
    assert_eq!(report["dry_run"], true);
    assert!(report.get("destination").is_none());
    assert!(!other.exists());
}

#[test]
fn every_refusal_exits_1_with_its_reason() {
    let sandbox = Sandbox::new("refusals");
    let other = sandbox.other();
    let other = other.to_str().unwrap();
    let source = sandbox.source();
    let source = source.to_str().unwrap();
    let base = ["--from", "sqlite", "--to", "sqlite"];
    let with = |extra: &[&str]| -> Vec<String> {
        base.iter()
            .chain(extra)
            .map(|arg| arg.to_string())
            .collect()
    };
    let run = |argv: Vec<String>| {
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        refusal(&sandbox.run(&argv))
    };

    assert!(run(with(&["--to-db", other])).contains("--slug is required"));
    // bbhost's store, asked for as homelab.
    let foreign = run(with(&[
        "--slug", "-srv-b", "--tenant", "homelab", "--to-db", other,
    ]));
    assert!(foreign.contains("-srv-b"), "{foreign}");
    assert!(run(with(&["--slug", "-root"])).contains("would write the source"));
    assert!(run(with(&["--slug", "-root", "--to-db", source])).contains("would write the source"));
    let empty = run(with(&["--slug", "-srv-a", "--to-db", other]));
    assert!(empty.contains("--allow-empty"), "{empty}");
    let missing = sandbox.0.join("missing.db");
    let gone = run(with(&[
        "--slug",
        "-root",
        "--from-db",
        missing.to_str().unwrap(),
        "--to-db",
        other,
    ]));
    assert!(gone.contains("no graph file"), "{gone}");
    assert!(!missing.exists());
    assert!(
        run(with(&[
            "--slug",
            "-root",
            "--to-db",
            other,
            "--keep-embeddings"
        ]))
        .contains("--from graphiti only")
    );
    // Nothing above wrote a destination.
    assert!(!sandbox.other().exists());
}

#[test]
fn allow_empty_copies_an_empty_store() {
    let sandbox = Sandbox::new("empty");
    let other = sandbox.other();
    let report = report(&sandbox.run(&[
        "--from",
        "sqlite",
        "--to",
        "sqlite",
        "--slug",
        "-srv-a",
        "--to-db",
        other.to_str().unwrap(),
        "--allow-empty",
        "--json",
    ]));
    assert_eq!(report["destination"]["memories"], 0);
}

#[test]
fn an_unbuilt_neo4j_destination_is_refused_before_any_read() {
    if cfg!(feature = "neo4j") {
        return;
    }
    let sandbox = Sandbox::new("unbuilt");
    let text = refusal(&sandbox.run(&["--from", "sqlite", "--to", "neo4j", "--slug", "-root"]));
    assert!(text.contains("rebuild with the `neo4j` feature"), "{text}");
}
