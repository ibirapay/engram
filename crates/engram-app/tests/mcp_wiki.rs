//! The real binary: `engram-mcp` over stdio, with the wiki tools.
//!
//! Each test runs the server as a child process against a temp config and temp vault
//! directories, with the environment cleared and `HOME` a temp directory. The vector
//! store is off, so the keyword leg answers alone and nothing opens a port. Nothing here
//! reads the operator's install or a real vault.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

const WIKI: [&str; 3] = ["wiki_search", "wiki_fetch", "wiki_write"];

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "engram-mcp-wiki-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // Canonical, so a path the test builds is the one the server resolves.
        Self(dir.canonicalize().unwrap())
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn dir(&self, name: &str) -> PathBuf {
        let dir = self.path(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An `engram.yaml` with the given `addons.wiki` value (a YAML scalar, or `None` for no
/// `addons:` block) and the given tenant blocks.
fn config_text(wiki: Option<&str>, tenants: &str) -> String {
    let mut text = String::from("vector_store:\n  enabled: false\n");
    if let Some(wiki) = wiki {
        text.push_str(&format!("addons:\n  wiki: {wiki}\n"));
    }
    text.push_str(tenants);
    text
}

/// One tenant block. `vault` is omitted for `None`.
fn tenant_block(name: &str, slug: &str, vault: Option<&Path>) -> String {
    let mut text = format!("  {name}:\n    slugs: ['{slug}']\n");
    if let Some(vault) = vault {
        text.push_str(&format!("    vault: {}\n", vault.display()));
    }
    text
}

fn tenants(blocks: &[String]) -> String {
    format!("tenants:\n{}", blocks.concat())
}

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Mcp {
    /// Start the server. `tenant` is `--tenant`; `None` serves an untenanted install.
    fn start(root: &TempDir, config: &Path, tenant: Option<&str>) -> Self {
        let home = root.dir("home");
        let mut command = Command::new(env!("CARGO_BIN_EXE_engram-mcp"));
        command
            .arg("--config")
            .arg(config)
            .env_clear()
            .env("HOME", &home)
            .current_dir(&home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(tenant) = tenant {
            command.arg("--tenant").arg(tenant);
        }
        let mut child = command.spawn().expect("engram-mcp starts");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        writeln!(self.stdin, "{line}").unwrap();
        self.stdin.flush().unwrap();
        let mut reply = String::new();
        let read = self.stdout.read_line(&mut reply).unwrap();
        assert!(read > 0, "engram-mcp closed its output on {method}");
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["id"], json!(id));
        reply
    }

    fn tool_names(&mut self) -> Vec<String> {
        let reply = self.request("tools/list", Value::Null);
        reply["result"]["tools"]
            .as_array()
            .expect("a tools array")
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_string())
            .collect()
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name": name, "arguments": arguments}))
    }

    /// The text of a tool result, and whether it is an error result. Panics on a
    /// protocol error, which none of these calls expect.
    fn text(&mut self, name: &str, arguments: Value) -> (String, bool) {
        let reply = self.call(name, arguments);
        let result = reply
            .get("result")
            .unwrap_or_else(|| panic!("{name}: a protocol error: {reply}"));
        (
            result["content"][0]["text"].as_str().unwrap().to_string(),
            result["isError"] == json!(true),
        )
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn recall_only() -> Vec<String> {
    vec!["memory_recall".into(), "memory_recall_hybrid".into()]
}

fn all_five() -> Vec<String> {
    let mut names = recall_only();
    names.extend(WIKI.map(String::from));
    names
}

/// One tenant, `alpha`, with a vault holding one page.
struct Single {
    root: TempDir,
    config: PathBuf,
    vault: PathBuf,
}

fn single(tag: &str) -> Single {
    let root = TempDir::new(tag);
    let vault = root.dir("vault-alpha");
    std::fs::write(
        vault.join("runbook.md"),
        "# Runbook\n\n## Restart\n\nRestart the zebrafish gateway with the maintenance script.\n",
    )
    .unwrap();
    let config = root.path("engram.yaml");
    std::fs::write(
        &config,
        config_text(None, &tenants(&[tenant_block("alpha", "-a", Some(&vault))])),
    )
    .unwrap();
    Single {
        root,
        config,
        vault,
    }
}

#[test]
fn a_vaulted_tenant_lists_and_serves_the_wiki_tools() {
    let env = single("serve");
    let mut mcp = Mcp::start(&env.root, &env.config, Some("alpha"));
    assert_eq!(mcp.tool_names(), all_five());

    let (text, is_error) = mcp.text("wiki_search", json!({"q": "zebrafish gateway"}));
    assert!(!is_error, "{text}");
    let found: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(found["results"][0]["path"], "runbook.md", "{text}");

    let (text, is_error) = mcp.text("wiki_fetch", json!({"path": "runbook.md"}));
    assert!(!is_error, "{text}");
    assert!(text.contains("zebrafish"), "{text}");

    let (text, is_error) = mcp.text(
        "wiki_write",
        json!({"path": "_agent/note.md", "content": "# Note\n\nfiled by the agent\n"}),
    );
    assert!(!is_error, "{text}");
    assert!(env.vault.join("_agent/note.md").is_file());
}

#[test]
fn an_install_without_a_vault_lists_only_the_recall_tools() {
    let root = TempDir::new("novault");
    let config = root.path("engram.yaml");
    std::fs::write(
        &config,
        config_text(None, &tenants(&[tenant_block("alpha", "-a", None)])),
    )
    .unwrap();
    let mut mcp = Mcp::start(&root, &config, Some("alpha"));
    assert_eq!(mcp.tool_names(), recall_only());
}

/// Every cell of the gate's table that is off, each in its own server process: the
/// listing is the two recall tools, every wiki call is a tool error naming the tool and
/// the reason, and no file appears in the vault.
#[test]
fn wiki_calls_are_refused_while_off_and_write_nothing() {
    struct Cell {
        name: &'static str,
        wiki: Option<&'static str>,
        vault: bool,
        tenanted: bool,
        reason: &'static str,
    }
    let cells = [
        Cell {
            name: "false",
            wiki: Some("false"),
            vault: true,
            tenanted: true,
            reason: "addons.wiki: false",
        },
        Cell {
            name: "off-word",
            wiki: Some("'off'"),
            vault: true,
            tenanted: true,
            reason: "addons.wiki: false",
        },
        Cell {
            name: "unknown",
            wiki: Some("maybe"),
            vault: true,
            tenanted: true,
            reason: "not a wiki mode",
        },
        Cell {
            name: "auto-no-vault",
            wiki: None,
            vault: false,
            tenanted: true,
            reason: "has no vault configured",
        },
        Cell {
            name: "true-no-vault",
            wiki: Some("true"),
            vault: false,
            tenanted: true,
            reason: "has no vault configured",
        },
        Cell {
            name: "untenanted",
            wiki: None,
            vault: false,
            tenanted: false,
            reason: "declares no tenants",
        },
    ];
    for cell in cells {
        let root = TempDir::new(cell.name);
        let vault = root.dir("vault");
        let config = root.path("engram.yaml");
        let block = if cell.tenanted {
            tenants(&[tenant_block(
                "alpha",
                "-a",
                cell.vault.then_some(vault.as_path()),
            )])
        } else {
            String::new()
        };
        std::fs::write(&config, config_text(cell.wiki, &block)).unwrap();
        let mut mcp = Mcp::start(&root, &config, cell.tenanted.then_some("alpha"));
        assert_eq!(mcp.tool_names(), recall_only(), "{}", cell.name);
        for (tool, arguments) in [
            ("wiki_search", json!({"q": "anything"})),
            ("wiki_fetch", json!({"path": "page.md"})),
            (
                "wiki_write",
                json!({"path": "_agent/n.md", "content": "text"}),
            ),
            // The gate runs before argument checks: a call with no arguments is
            // refused as unavailable, not as malformed.
            ("wiki_search", json!({})),
        ] {
            let (text, is_error) = mcp.text(tool, arguments);
            assert!(is_error, "{}: {tool}: {text}", cell.name);
            assert!(
                text.starts_with(&format!("{tool} is not available: ")),
                "{}: {text}",
                cell.name
            );
            assert!(text.contains(cell.reason), "{}: {text}", cell.name);
        }
        assert_eq!(
            std::fs::read_dir(&vault).unwrap().count(),
            0,
            "{}: the vault is untouched",
            cell.name
        );
    }
}

#[test]
fn an_off_switch_is_honoured_without_a_restart() {
    let env = single("switch");
    let tenant = tenant_block("alpha", "-a", Some(&env.vault));
    let mut mcp = Mcp::start(&env.root, &env.config, Some("alpha"));
    assert_eq!(mcp.tool_names(), all_five());
    let note = json!({"path": "_agent/n.md", "content": "text"});
    assert!(!mcp.text("wiki_write", note.clone()).1);
    std::fs::remove_file(env.vault.join("_agent/n.md")).unwrap();

    // addons.wiki: false.
    std::fs::write(
        &env.config,
        config_text(Some("false"), &tenants(std::slice::from_ref(&tenant))),
    )
    .unwrap();
    assert_eq!(mcp.tool_names(), recall_only());
    for tool in WIKI {
        let (text, is_error) = mcp.text(tool, note.clone());
        assert!(is_error && text.contains("addons.wiki: false"), "{text}");
    }
    assert!(!env.vault.join("_agent").join("n.md").exists());

    // Back on: the same process serves again.
    std::fs::write(
        &env.config,
        config_text(None, &tenants(std::slice::from_ref(&tenant))),
    )
    .unwrap();
    assert_eq!(mcp.tool_names(), all_five());
    assert!(!mcp.text("wiki_write", note.clone()).1);
    std::fs::remove_file(env.vault.join("_agent/n.md")).unwrap();

    // The tenant's vault removed.
    std::fs::write(
        &env.config,
        config_text(None, &tenants(&[tenant_block("alpha", "-a", None)])),
    )
    .unwrap();
    assert_eq!(mcp.tool_names(), recall_only());
    let (text, is_error) = mcp.text("wiki_search", json!({"q": "zebrafish"}));
    assert!(
        is_error && text.contains("has no vault configured"),
        "{text}"
    );

    // The vault moved: the running session must not follow it.
    let moved = env.root.dir("vault-moved");
    std::fs::write(
        &env.config,
        config_text(None, &tenants(&[tenant_block("alpha", "-a", Some(&moved))])),
    )
    .unwrap();
    assert_eq!(mcp.tool_names(), recall_only());
    let (text, is_error) = mcp.text("wiki_write", note.clone());
    assert!(is_error && text.contains("start a new session"), "{text}");
    assert!(!moved.join("_agent").exists());

    // The tenant removed.
    std::fs::write(
        &env.config,
        config_text(None, &tenants(&[tenant_block("beta", "-b", None)])),
    )
    .unwrap();
    let (text, is_error) = mcp.text("wiki_fetch", json!({"path": "runbook.md"}));
    assert!(
        is_error && text.contains("no longer in engram.yaml"),
        "{text}"
    );

    // The recall tools are still listed through all of it.
    assert_eq!(mcp.tool_names(), recall_only());
}

#[test]
fn a_config_that_stops_loading_keeps_the_listing_and_refuses_calls() {
    let env = single("broken");
    let mut mcp = Mcp::start(&env.root, &env.config, Some("alpha"));
    assert_eq!(mcp.tool_names(), all_five());

    std::fs::write(&env.config, "tenants: [unterminated\n").unwrap();
    // The listing falls back to what the session started with...
    assert_eq!(mcp.tool_names(), all_five());
    // ...and every call is refused, because the gate cannot be evaluated.
    for tool in WIKI {
        let (text, is_error) = mcp.text(
            tool,
            json!({"q": "zebrafish", "path": "runbook.md", "content": "x"}),
        );
        assert!(
            is_error
                && text.starts_with(&format!(
                    "{tool} is not available: the config does not load"
                )),
            "{text}"
        );
    }
    assert!(!env.vault.join("_agent").exists());

    // Repaired: served again, no restart.
    std::fs::write(
        &env.config,
        config_text(
            None,
            &tenants(&[tenant_block("alpha", "-a", Some(&env.vault))]),
        ),
    )
    .unwrap();
    let (text, is_error) = mcp.text("wiki_search", json!({"q": "zebrafish"}));
    assert!(!is_error, "{text}");
}

#[test]
fn an_empty_vault_serves() {
    let root = TempDir::new("empty");
    let vault = root.dir("vault");
    let config = root.path("engram.yaml");
    std::fs::write(
        &config,
        config_text(None, &tenants(&[tenant_block("alpha", "-a", Some(&vault))])),
    )
    .unwrap();
    let mut mcp = Mcp::start(&root, &config, Some("alpha"));
    // An existing but empty vault is on.
    assert_eq!(mcp.tool_names(), all_five());

    let (text, is_error) = mcp.text("wiki_search", json!({"q": "anything at all"}));
    assert!(!is_error, "{text}");
    let found: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(found["results"], json!([]), "{text}");

    // The agent subtree does not exist yet; the first write creates it.
    assert!(!vault.join("_agent").exists());
    let (text, is_error) = mcp.text(
        "wiki_write",
        json!({"path": "_agent/sub/first.md", "content": "# First\n\nhello vault\n"}),
    );
    assert!(!is_error, "{text}");
    assert!(vault.join("_agent/sub/first.md").is_file());

    let (text, is_error) = mcp.text("wiki_search", json!({"q": "hello vault"}));
    assert!(!is_error, "{text}");
    let found: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(found["results"][0]["path"], "_agent/sub/first.md", "{text}");
}

#[test]
fn wiki_write_cannot_reach_another_tenants_vault() {
    let root = TempDir::new("cross");
    let alpha = root.dir("vault-alpha");
    let beta = root.dir("vault-beta");
    std::fs::write(
        beta.join("secret-plan.md"),
        "# Plan\n\nthe quokka migration is beta only\n",
    )
    .unwrap();
    std::fs::create_dir_all(alpha.join("_agent")).unwrap();
    #[cfg(unix)]
    {
        // A link inside alpha's own writable area that points into beta's vault.
        std::os::unix::fs::symlink(&beta, alpha.join("_agent/link")).unwrap();
        std::os::unix::fs::symlink(beta.join("secret-plan.md"), alpha.join("peek.md")).unwrap();
    }
    let config = root.path("engram.yaml");
    std::fs::write(
        &config,
        config_text(
            None,
            &tenants(&[
                tenant_block("alpha", "-a", Some(&alpha)),
                tenant_block("beta", "-b", Some(&beta)),
            ]),
        ),
    )
    .unwrap();
    let mut mcp = Mcp::start(&root, &config, Some("alpha"));
    assert_eq!(mcp.tool_names(), all_five());

    let before = std::fs::read_to_string(beta.join("secret-plan.md")).unwrap();
    let escapes = [
        "../vault-beta/_agent/x.md".to_string(),
        "_agent/../../vault-beta/_agent/x.md".to_string(),
        beta.join("_agent/x.md").display().to_string(),
        "_agent/link/_agent/x.md".to_string(),
        "_agent/link/secret-plan.md".to_string(),
    ];
    for path in &escapes {
        for mode in ["create", "append", "replace"] {
            let (text, is_error) = mcp.text(
                "wiki_write",
                json!({"path": path, "content": "overwritten", "mode": mode}),
            );
            assert!(is_error, "{path} ({mode}) was accepted: {text}");
        }
    }
    assert_eq!(
        std::fs::read_to_string(beta.join("secret-plan.md")).unwrap(),
        before
    );
    assert!(!beta.join("_agent").exists());

    // Nor can alpha read or find beta's pages.
    let (text, is_error) = mcp.text(
        "wiki_fetch",
        json!({"path": "../vault-beta/secret-plan.md"}),
    );
    assert!(is_error, "{text}");
    let (text, is_error) = mcp.text("wiki_fetch", json!({"path": "peek.md"}));
    assert!(
        is_error || !text.contains("quokka"),
        "a link out of the vault was followed: {text}"
    );
    let (text, is_error) = mcp.text("wiki_search", json!({"q": "quokka migration"}));
    assert!(!is_error, "{text}");
    let found: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(found["results"], json!([]), "{text}");

    // And the tenant is not a tool argument: naming beta changes nothing.
    let (text, is_error) = mcp.text(
        "wiki_write",
        json!({"path": "_agent/n.md", "content": "mine", "tenant": "beta"}),
    );
    assert!(!is_error, "{text}");
    assert!(alpha.join("_agent/n.md").is_file());
    assert!(!beta.join("_agent").exists());
}

#[test]
fn wiki_write_redacts_before_the_bytes_land() {
    let env = single("redact");
    let mut mcp = Mcp::start(&env.root, &env.config, Some("alpha"));
    let secret = "hunter2-is-a-long-password-value";
    for (mode, content) in [
        ("create", format!("# Creds\n\npassword: {secret}\n")),
        ("append", format!("token = {secret}ZZ\n")),
        ("replace", format!("api_key: {secret}!!\n")),
    ] {
        let (text, is_error) = mcp.text(
            "wiki_write",
            json!({"path": "_agent/creds.md", "content": content, "mode": mode}),
        );
        assert!(!is_error, "{mode}: {text}");
        let on_disk = std::fs::read_to_string(env.vault.join("_agent/creds.md")).unwrap();
        assert!(!on_disk.contains("hunter2"), "{mode}: {on_disk}");
        assert!(on_disk.contains("«redacted-secret»"), "{mode}: {on_disk}");
    }
    // No temp file is left behind.
    let names: Vec<String> = std::fs::read_dir(env.vault.join("_agent"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["creds.md"]);
}

#[test]
fn unknown_tools_are_still_method_errors() {
    let env = single("unknown");
    let mut mcp = Mcp::start(&env.root, &env.config, Some("alpha"));
    for name in ["wiki_delete", "wiki_list", "", "memory_write"] {
        let reply = mcp.call(name, json!({}));
        assert_eq!(reply["error"]["code"], -32602, "{name}: {reply}");
        assert_eq!(reply["error"]["message"], "unknown tool", "{name}");
    }
    // While the wiki is off too: an unknown name is not a refusal.
    std::fs::write(
        &env.config,
        config_text(
            Some("false"),
            &tenants(&[tenant_block("alpha", "-a", Some(&env.vault))]),
        ),
    )
    .unwrap();
    let reply = mcp.call("wiki_delete", json!({}));
    assert_eq!(reply["error"]["code"], -32602, "{reply}");
    // The recall tools keep their argument error.
    let reply = mcp.call("memory_recall", json!({}));
    assert_eq!(reply["error"]["code"], -32602, "{reply}");
}

/// With the wiki on, the wiki arguments are still checked once the gate has passed.
#[test]
fn wiki_arguments_are_checked_when_the_wiki_is_on() {
    let env = single("args");
    let mut mcp = Mcp::start(&env.root, &env.config, Some("alpha"));
    for (tool, arguments, message) in [
        ("wiki_search", json!({}), "q is required"),
        ("wiki_fetch", json!({}), "path is required"),
        (
            "wiki_write",
            json!({"path": "_agent/a.md"}),
            "content is required",
        ),
    ] {
        let reply = mcp.call(tool, arguments);
        assert_eq!(reply["error"]["code"], -32602, "{tool}: {reply}");
        assert_eq!(reply["error"]["message"], message, "{tool}");
    }
}

/// The `memory_recall` description a listing carries.
fn recall_description(mcp: &mut Mcp) -> String {
    let reply = mcp.request("tools/list", Value::Null);
    let tool = &reply["result"]["tools"][0];
    assert_eq!(tool["name"], "memory_recall");
    tool["description"].as_str().unwrap().to_string()
}

const UPSTREAM_RECALL: &str =
    "Primary memory recall: keyword index, vector search and the SQLite graph, fused.";
const GRAPHITI_RECALL: &str = "Primary memory recall. Uses the configured graph backend; Graphiti compatibility preserves Graphiti ordering exactly.";

/// `addons.graph` is the add-on the description follows, and a listing reads it afresh.
/// Graphiti's text appears only where Graphiti answers: selected and built in, which is
/// `engram-hybrid`'s condition for suppressing the local legs.
#[test]
fn memory_recall_describes_the_selected_graph_addon() {
    let env = single("recall-description");
    let tenants = tenants(&[tenant_block("alpha", "-a", Some(&env.vault))]);
    let with_graph = |graph: &str| {
        format!("vector_store:\n  enabled: false\naddons:\n  graph: {graph}\n{tenants}")
    };
    let graphiti_text = if cfg!(feature = "graphiti") {
        GRAPHITI_RECALL
    } else {
        UPSTREAM_RECALL
    };

    std::fs::write(&env.config, with_graph("graphiti")).unwrap();
    let mut mcp = Mcp::start(&env.root, &env.config, Some("alpha"));
    assert_eq!(recall_description(&mut mcp), graphiti_text);
    // A graphiti install with a vault still lists all five tools.
    assert_eq!(mcp.tool_names(), all_five());

    std::fs::write(&env.config, with_graph("sqlite")).unwrap();
    assert_eq!(recall_description(&mut mcp), UPSTREAM_RECALL);

    std::fs::write(&env.config, with_graph("graphiti")).unwrap();
    assert_eq!(recall_description(&mut mcp), graphiti_text);

    // A config that stops loading keeps what the session started with (graphiti here).
    std::fs::write(&env.config, "tenants: [unterminated\n").unwrap();
    assert_eq!(recall_description(&mut mcp), graphiti_text);
}

/// Nothing selected is upstream's text, with and without a vault.
#[test]
fn the_default_install_keeps_the_upstream_recall_description() {
    let env = single("recall-default");
    let mut mcp = Mcp::start(&env.root, &env.config, Some("alpha"));
    assert_eq!(recall_description(&mut mcp), UPSTREAM_RECALL);
}
