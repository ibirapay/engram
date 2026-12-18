//! The real binary: `engram-wiki-index` refuses while the wiki is off, with exit 4.
//!
//! The gate runs right after the tenant resolves, before the switches and the embedding
//! provider are checked and before any Qdrant client is built. Every config here has
//! `vector_store.enabled: false`, so an index run that got past the gate would stop with
//! exit 1 and "vector_store.enabled is false": exit 4 therefore proves the gate came
//! first, and exit 1 for the on-cells proves it let them through. Nothing opens a port,
//! and the environment is cleared with `HOME` a temp directory.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const EXIT_WIKI_OFF: i32 = 4;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "engram-wiki-index-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir.canonicalize().unwrap())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Write `engram.yaml` with the given `addons.wiki` scalar (none for no `addons:`
/// block) and tenants `home` (a vault) and `bare` (no vault), then run the indexer.
fn index(wiki: Option<&str>, tenant: Option<&str>, extra: &[&str]) -> Output {
    let root = TempDir::new("run");
    let vault = root.0.join("vault");
    std::fs::create_dir_all(&vault).unwrap();
    let mut text = String::from("vector_store:\n  enabled: false\n");
    if let Some(wiki) = wiki {
        text.push_str(&format!("addons:\n  wiki: {wiki}\n"));
    }
    text.push_str(&format!(
        "tenants:\n  home:\n    slugs: ['-home']\n    vault: {}\n  bare:\n    slugs: ['-bare']\n",
        vault.display()
    ));
    let config: &Path = &root.0.join("engram.yaml");
    std::fs::write(config, text).unwrap();
    let home = root.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_engram-wiki-index"));
    command
        .arg("--config")
        .arg(config)
        .env_clear()
        .env("HOME", &home);
    if let Some(tenant) = tenant {
        command.arg("--tenant").arg(tenant);
    }
    command
        .args(extra)
        .output()
        .expect("engram-wiki-index runs")
}

fn code(output: &Output) -> i32 {
    output.status.code().expect("exited, not killed")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn the_gate_maps_to_exit_4_before_any_other_check() {
    let cases: [(Option<&str>, &str, &str); 6] = [
        (Some("false"), "home", "switched off"),
        (Some("off"), "home", "switched off"),
        (Some("maybe"), "home", "not a wiki mode"),
        (Some("[1]"), "home", "not a wiki mode"),
        (Some("true"), "bare", "has no vault configured"),
        (None, "bare", "has no vault configured"),
    ];
    for (wiki, tenant, reason) in cases {
        let output = index(wiki, Some(tenant), &[]);
        assert_eq!(
            code(&output),
            EXIT_WIKI_OFF,
            "{wiki:?} {tenant}: {}",
            stderr(&output)
        );
        let message = stderr(&output);
        assert!(message.contains(reason), "{wiki:?} {tenant}: {message}");
        assert!(
            !message.contains("vector_store.enabled"),
            "{wiki:?} {tenant} reached the switch checks: {message}"
        );
    }
}

#[test]
fn a_switched_off_wiki_refuses_rebuild_and_dry_run_too() {
    for flags in [
        &["--rebuild"][..],
        &["--dry-run"],
        &["--rebuild", "--dry-run"],
    ] {
        let output = index(Some("false"), Some("home"), flags);
        assert_eq!(
            code(&output),
            EXIT_WIKI_OFF,
            "{flags:?}: {}",
            stderr(&output)
        );
    }
}

#[test]
fn an_untenanted_run_is_refused() {
    // A config that declares no tenants serves the legacy identity, which has no vault.
    let root = TempDir::new("legacy");
    let config = root.0.join("engram.yaml");
    std::fs::write(&config, "vector_store:\n  enabled: false\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_engram-wiki-index"))
        .arg("--config")
        .arg(&config)
        .env_clear()
        .env("HOME", &root.0)
        .output()
        .expect("engram-wiki-index runs");
    assert_eq!(code(&output), EXIT_WIKI_OFF, "{}", stderr(&output));
    assert!(
        stderr(&output).contains("declares no tenants"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_wiki_on_tenant_passes_the_gate() {
    for wiki in [None, Some("auto"), Some("true"), Some("yes")] {
        let output = index(wiki, Some("home"), &[]);
        // Past the gate it meets the next check, which this config fails on purpose.
        assert_eq!(code(&output), 1, "{wiki:?}: {}", stderr(&output));
        assert!(
            stderr(&output).contains("vector_store.enabled is false"),
            "{wiki:?}: {}",
            stderr(&output)
        );
    }
}
