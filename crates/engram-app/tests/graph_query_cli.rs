//! The real binary: `engram-graph-query` over a SQLite graph.
//!
//! The documents are the golden fixture's (`tests/fixtures/graph_query_docs.json`, the
//! file the Python helper parses too). Each case with `"runner": "cli"` is run here as
//! `engram-graph-query --config <cfg> <argv...>` and must exit with the fixture's code
//! and print the fixture's document. The Graphiti cases run in the binary's own unit
//! tests, against a fake Cypher endpoint.
//!
//! Every run is sandboxed: the environment is cleared, `HOME` is a temp directory, and
//! the graph file lives beside a temp config. Nothing reads the operator's install.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use engram_graph::{GraphClient, NativeTriple};
use engram_tenant::GraphScope;
use serde_json::Value;

/// Two tenants: homelab owns `-root` and `-srv-a`, bbhost owns `-srv-b`.
const TENANTS: &str = "tenants:\n  \
     homelab:\n    slugs: ['-root', '-srv-a']\n    vault: /vaults/homelab\n  \
     bbhost:\n    slugs: ['-srv-b']\n    vault: /vaults/bbhost\n";

/// `neo4j` is refused with the not-built hint on a build without its feature.
const NEO4J: &str = "addons:\n  graph: neo4j\n";

/// What the writer stamps is the clock; the fixture holds this instead.
const SYNCED_AT: i64 = 1_700_000_000;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "engram-graph-query-cli-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture() -> Value {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/graph_query_docs.json"
    ))
    .unwrap();
    serde_json::from_str(&text).unwrap()
}

/// homelab/-root: a.md synced, b.md written but never committed; homelab/-srv-a: c.md
/// synced; bbhost/-srv-b: d.md synced. Every memory has one triple, Traefik hosting
/// the file's name.
fn populate(db: &Path) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let client = GraphClient::open(db).unwrap();
        for (tenant, slug, file, synced) in [
            ("homelab", "-root", "a.md", true),
            ("homelab", "-root", "b.md", false),
            ("homelab", "-srv-a", "c.md", true),
            ("bbhost", "-srv-b", "d.md", true),
        ] {
            let scope = GraphScope::unchecked(tenant, slug);
            client
                .upsert_native_memory(&scope, file, "n", "", "corpo", 1)
                .await
                .unwrap();
            let triple = NativeTriple {
                subject: "Traefik".into(),
                relation: "hosts".into(),
                object: file.into(),
                confidence: 0.95,
                temporal: "current".into(),
            };
            client
                .replace_native_triples(&scope, file, &[triple])
                .await
                .unwrap();
            if synced {
                client
                    .mark_native_memory_current(&scope, file, "sha", "space")
                    .await
                    .unwrap();
            }
        }
    });
}

/// A sandbox: a config directory and a throwaway HOME.
struct Sandbox {
    dir: TempDir,
}

impl Sandbox {
    /// `world` is `populated` (a graph.db with the data above) or `empty` (none).
    fn new(tag: &str, config: &str, world: &str) -> Self {
        let sandbox = Self {
            dir: TempDir::new(tag),
        };
        std::fs::create_dir_all(sandbox.home()).unwrap();
        std::fs::create_dir_all(sandbox.config_dir()).unwrap();
        if config != "missing" {
            std::fs::write(sandbox.config_path(), sandbox.real_vaults(config)).unwrap();
        }
        if world == "populated" {
            populate(&sandbox.config_dir().join("index").join("graph.db"));
        }
        sandbox
    }

    fn home(&self) -> PathBuf {
        self.dir.0.join("home")
    }

    /// `config` with every `vault: /v...` path moved under the sandbox (beside, not in,
    /// the config directory) and created: a tenant's vault must be an existing directory,
    /// and the fixtures' `/vaults/*` exist only on hosts that happen to have them.
    fn real_vaults(&self, config: &str) -> String {
        let mut out = String::new();
        for line in config.lines() {
            match line.split_once("vault: ") {
                Some((head, path)) if path.starts_with("/v") => {
                    let real = self.dir.0.join(path.trim_start_matches('/'));
                    std::fs::create_dir_all(&real).unwrap();
                    out += &format!("{head}vault: {}\n", real.display());
                }
                _ => out += &format!("{line}\n"),
            }
        }
        out
    }

    fn config_dir(&self) -> PathBuf {
        self.dir.0.join("engram")
    }

    fn config_path(&self) -> PathBuf {
        self.config_dir().join("engram.yaml")
    }

    fn run(&self, argv: &[&str], env: &[(&str, &str)]) -> Output {
        let config = self.config_path();
        Command::new(env!("CARGO_BIN_EXE_engram-graph-query"))
            .arg("--config")
            .arg(&config)
            .args(argv)
            .env_clear()
            .env("HOME", self.home())
            .envs(env.iter().copied())
            .output()
            .expect("engram-graph-query runs")
    }
}

fn config_for(name: &str) -> &'static str {
    match name {
        "tenants" => TENANTS,
        "neo4j" => NEO4J,
        "missing" => "missing",
        other => panic!("fixture names an unknown config '{other}'"),
    }
}

fn document(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is not one JSON document ({error}): {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// Replace every `synced_at` that is a number with [`SYNCED_AT`].
fn pin_clock(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, inner) in map.iter_mut() {
                if key == "synced_at" && inner.is_number() {
                    *inner = Value::from(SYNCED_AT);
                } else {
                    pin_clock(inner);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(pin_clock),
        _ => {}
    }
}

/// Replace `<config>` in a fixture's strings with the sandbox's config path.
fn fill_placeholders(value: &mut Value, config: &Path) {
    match value {
        Value::String(text) => *text = text.replace("<config>", &config.display().to_string()),
        Value::Object(map) => map
            .values_mut()
            .for_each(|inner| fill_placeholders(inner, config)),
        Value::Array(items) => items
            .iter_mut()
            .for_each(|inner| fill_placeholders(inner, config)),
        _ => {}
    }
}

#[test]
fn the_documents_equal_the_golden_fixture() {
    let fixture = fixture();
    assert_eq!(
        fixture["contract"],
        u64::from(engram_addons::graph::GRAPH_CONTRACT_VERSION),
        "a bump of GRAPH_CONTRACT_VERSION must update tests/fixtures/graph_query_docs.json"
    );
    let mut ran = 0;
    for case in fixture["cases"].as_array().unwrap() {
        if case["runner"] != "cli" {
            continue;
        }
        // A case about an add-on this build lacks does not apply to a build with it.
        if case["unless_feature"] == "neo4j" && cfg!(feature = "neo4j") {
            continue;
        }
        let name = case["name"].as_str().unwrap();
        let sandbox = Sandbox::new(
            "golden",
            config_for(case["config"].as_str().unwrap_or("tenants")),
            case["world"].as_str().unwrap_or("populated"),
        );
        let argv: Vec<&str> = case["argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap())
            .collect();
        let output = sandbox.run(&argv, &[]);
        let mut expected = case["document"].clone();
        fill_placeholders(&mut expected, &sandbox.config_path());
        let mut actual = document(&output);
        pin_clock(&mut actual);
        assert_eq!(
            actual,
            expected,
            "{name}: actual document was\n{}",
            serde_json::to_string_pretty(&actual).unwrap()
        );
        assert_eq!(
            output.status.code(),
            case["exit"].as_i64().map(|code| code as i32),
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        // Every failure repeats its message on stderr.
        if case["exit"] != 0 {
            let message = expected["error"]["message"].as_str().unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains(message), "{name}: stderr was {stderr}");
        } else {
            assert!(output.stderr.is_empty(), "{name}");
        }
        ran += 1;
    }
    assert!(ran >= 8, "the fixture must carry the sqlite documents");
}

#[test]
fn the_fixture_covers_every_verb_and_exit_code_for_both_add_ons() {
    let fixture = fixture();
    let cases = fixture["cases"].as_array().unwrap();
    for addon in ["sqlite", "graphiti"] {
        for verb in ["stats", "neighbors", "synced-files", "evidence"] {
            assert!(
                cases
                    .iter()
                    .any(|case| case["addon"] == addon && case["document"]["verb"] == verb),
                "no {addon} {verb} document in the fixture"
            );
        }
    }
    for exit in [0, 2, 3, 4] {
        assert!(cases.iter().any(|case| case["exit"] == exit), "exit {exit}");
    }
}

#[test]
fn a_missing_graph_db_answers_empty_and_creates_nothing() {
    let sandbox = Sandbox::new("nodb", TENANTS, "empty");
    for verb in ["stats", "synced-files", "evidence"] {
        let output = sandbox.run(&[verb, "--slug=-root", "--slug=-srv-b"], &[]);
        assert_eq!(output.status.code(), Some(0), "{verb}");
        let doc = document(&output);
        assert_eq!(doc["ok"], true, "{verb}");
        assert_eq!(doc["rows"].as_array().unwrap().len(), 2, "{verb}");
    }
    let output = sandbox.run(&["neighbors", "--slug=-root", "--entity=traefik"], &[]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(document(&output)["rows"][0]["edges"], serde_json::json!([]));

    let created: Vec<String> = std::fs::read_dir(sandbox.config_dir())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(created, ["engram.yaml"], "no index directory, no graph.db");
    assert!(
        std::fs::read_dir(sandbox.home()).unwrap().next().is_none(),
        "nothing was written under HOME either"
    );
}

#[test]
fn engram_tenant_in_the_environment_does_not_narrow_a_multi_tenant_call() {
    let sandbox = Sandbox::new("envtenant", TENANTS, "populated");
    let argv = ["stats", "--slug=-root", "--slug=-srv-b"];
    let plain = document(&sandbox.run(&argv, &[]));
    assert_eq!(plain["ok"], true);
    for tenant in ["homelab", "bbhost", "nobody"] {
        let output = sandbox.run(&argv, &[("ENGRAM_TENANT", tenant)]);
        assert_eq!(output.status.code(), Some(0), "ENGRAM_TENANT={tenant}");
        assert_eq!(document(&output), plain, "ENGRAM_TENANT={tenant}");
    }
    // The flag still cross-checks.
    let output = sandbox.run(
        &["stats", "--tenant=homelab", "--slug=-root", "--slug=-srv-b"],
        &[("ENGRAM_TENANT", "bbhost")],
    );
    assert_eq!(output.status.code(), Some(4));
    let doc = document(&output);
    assert_eq!(doc["rows"][0]["ok"], true);
    assert_eq!(doc["rows"][1]["error"]["kind"], "foreign_slug");
}

#[test]
fn a_usage_error_prints_a_document_and_exits_2() {
    let sandbox = Sandbox::new("usage", TENANTS, "empty");
    for argv in [
        &["stats"][..],
        &["frobnicate", "--slug=-root"][..],
        &["neighbors", "--slug=-root"][..],
        &["stats", "--slug=-root", "--timeout-ms", "soon"][..],
        &["neighbors", "--slug=-root", "--entity="][..],
    ] {
        let output = sandbox.run(argv, &[]);
        assert_eq!(output.status.code(), Some(2), "{argv:?}");
        let doc = document(&output);
        assert_eq!(doc["ok"], false, "{argv:?}");
        assert_eq!(doc["error"]["kind"], "usage", "{argv:?}");
        assert!(!output.stderr.is_empty(), "{argv:?}");
    }
}

#[test]
fn help_and_version_still_print_and_exit_0() {
    let sandbox = Sandbox::new("help", TENANTS, "empty");
    for flag in ["--help", "--version"] {
        let output = sandbox.run(&[flag], &[]);
        assert_eq!(output.status.code(), Some(0), "{flag}");
        assert!(
            serde_json::from_slice::<Value>(&output.stdout).is_err(),
            "{flag} prints text, not a document"
        );
    }
}

#[test]
fn the_flags_may_follow_the_verb_and_a_slug_may_be_spelled_either_way() {
    let sandbox = Sandbox::new("flags", TENANTS, "populated");
    let config = sandbox.config_path();
    let config = config.to_str().unwrap();
    let spaced = Command::new(env!("CARGO_BIN_EXE_engram-graph-query"))
        .args([
            "stats",
            "--slug",
            "-root",
            "--slug",
            "-srv-b",
            "--timeout-ms",
            "5000",
            "--config",
            config,
        ])
        .env_clear()
        .env("HOME", sandbox.home())
        .output()
        .unwrap();
    assert_eq!(spaced.status.code(), Some(0));
    let joined = sandbox.run(
        &[
            "stats",
            "--slug=-root",
            "--slug=-srv-b",
            "--timeout-ms=5000",
        ],
        &[],
    );
    assert_eq!(document(&spaced), document(&joined));
}

const GRAPHITI: &str = "addons:\n  graph: graphiti\n";

/// A build without the feature has no Graphiti reads: the selection is refused with the
/// not-built hint before any row is asked, and nothing is opened.
#[cfg(not(feature = "graphiti"))]
#[test]
fn a_graphiti_selection_without_the_feature_exits_3() {
    let sandbox = Sandbox::new("nographiti", &format!("{GRAPHITI}{TENANTS}"), "empty");
    for verb in ["stats", "synced-files", "evidence"] {
        let output = sandbox.run(&[verb, "--slug=-root"], &[]);
        assert_eq!(output.status.code(), Some(3), "{verb}");
        let doc = document(&output);
        assert_eq!(doc["error"]["kind"], "addon_unavailable");
        assert_eq!(doc["addon"], "graphiti");
        assert!(
            doc["error"]["message"]
                .as_str()
                .unwrap()
                .contains("not built into this engram")
        );
    }
}

/// With the feature, a connect failure (here no Neo4j password anywhere) is a `backend`
/// error on every owned row, and an unowned row keeps its own kind.
#[cfg(feature = "graphiti")]
#[test]
fn a_graphiti_connect_failure_fails_every_owned_row_as_backend() {
    let sandbox = Sandbox::new("nopassword", &format!("{GRAPHITI}{TENANTS}"), "empty");
    let output = sandbox.run(&["stats", "--slug=-root", "--slug=-nobody"], &[]);
    assert_eq!(output.status.code(), Some(4));
    let doc = document(&output);
    assert_eq!(doc["addon"], "graphiti");
    assert_eq!(doc["granularity"], "tenant");
    assert_eq!(doc["rows"][0]["error"]["kind"], "backend");
    assert_eq!(doc["rows"][0]["group"], "homelab");
    assert_eq!(doc["rows"][1]["error"]["kind"], "unowned_store");
}
