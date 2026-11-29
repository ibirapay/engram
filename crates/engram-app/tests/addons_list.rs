//! The real binary: `engram-app addons list` must work with no config and no API token.

use std::process::Command;

fn run(args: &[&str]) -> std::process::Output {
    let home = std::env::temp_dir().join(format!("engram-addons-list-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_engram-app"))
        .args(args)
        .env_clear()
        .env("HOME", &home)
        .output()
        .expect("engram-app runs");
    std::fs::remove_dir_all(&home).ok();
    output
}

#[test]
fn addons_list_json_runs_without_a_config_or_a_token() {
    let output = run(&[
        "--config",
        "/nonexistent/engram.yaml",
        "addons",
        "list",
        "--json",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["registry_version"], 1);
    let sqlite = json["addons"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["kind"] == "graph" && row["name"] == "sqlite")
        .expect("a sqlite row");
    assert_eq!(sqlite["compiled"], true);
    assert_eq!(json["config"]["loaded"], false);
    // A missing config reports no wiki, but the row is there and built.
    assert!(json["config"]["wiki"].is_null());
    let wiki = json["addons"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["kind"] == "wiki" && row["name"] == "vault")
        .expect("a wiki row");
    assert_eq!(wiki["compiled"], true);
    assert!(wiki["selected"].is_null());
}

#[test]
fn addons_list_prints_a_table_by_default() {
    let output = run(&["addons", "list"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.starts_with("KIND"), "{text}");
    assert!(text.contains("sqlite"), "{text}");
}
