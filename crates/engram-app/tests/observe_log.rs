//! The real binary: `engram-recall-hook` and the `log` observe add-on.
//!
//! The hook runs as a child process against a temp config and store with the
//! environment cleared, the vector store off (so the keyword leg answers alone and
//! nothing opens a port) and `ENGRAM_LOG_DIR` pointing into the temp directory. Nothing
//! here reads the operator's install.

use serde_json::Value;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A word that appears in both the prompt and the memory, so the keyword leg finds it,
/// and that must therefore never reach the telemetry.
const SECRET_WORD: &str = "xylophonequartz";

struct Install {
    root: PathBuf,
}

impl Install {
    fn new(tag: &str, addons: &str) -> Self {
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
        let root = base.join(format!(
            "engram-observe-log-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let store = root.join("home/projects/-test/memory");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(
            store.join("project_note.md"),
            format!(
                "---\nname: the-{SECRET_WORD}-note\ndescription: about the {SECRET_WORD} gateway\n---\nThe {SECRET_WORD} gateway resolves names through unbound.\n"
            ),
        )
        .unwrap();
        std::fs::write(
            root.join("home/engram.yaml"),
            format!("vector_store:\n  enabled: false\n{addons}"),
        )
        .unwrap();
        Self {
            root: root.canonicalize().unwrap(),
        }
    }

    fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }

    /// Run the hook once for `session`; returns what it printed.
    fn prompt(&self, session: &str) -> String {
        let mut child = Command::new(env!("CARGO_BIN_EXE_engram-recall-hook"))
            .args(["--config"])
            .arg(self.root.join("home/engram.yaml"))
            .args(["--slug", "-test"])
            .env_clear()
            .env("HOME", &self.root)
            .env("ENGRAM_BIN", self.root.join("home"))
            .env("ENGRAM_LOG_DIR", self.logs())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the hook starts");
        let payload = serde_json::json!({
            "prompt": format!("how does the {SECRET_WORD} gateway resolve names today"),
            "session_id": session,
            "cwd": self.root.display().to_string(),
        });
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn lines(&self) -> Vec<Value> {
        let path = self.logs().join("observe/recall.jsonl");
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

impl Drop for Install {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn the_hook_writes_one_content_free_line_per_recall() {
    let install = Install::new("on", "addons:\n  observe: [log]\n");
    let printed = install.prompt("s1");
    assert!(printed.contains("<relevant-memory>"), "{printed}");
    assert!(printed.contains(SECRET_WORD), "the injection is unchanged");

    let lines = install.lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    let line = &lines[0];
    assert_eq!(line["v"], 1);
    assert_eq!(line["source"], "hook");
    assert_eq!(line["mode"], "fast");
    assert_eq!(line["outcome"], "ok");
    assert!(line["tenant"].is_null(), "an untenanted install");
    assert_eq!(line["slug"], "-test");
    assert_eq!(
        line["prompt_chars"],
        format!("how does the {SECRET_WORD} gateway resolve names today")
            .chars()
            .count()
    );
    assert_eq!(line["legs"]["keyword"]["status"], "ok", "{line}");
    assert_eq!(line["legs"]["keyword"]["hits"], 1);
    assert_eq!(line["legs"]["vector"]["status"], "disabled");
    // no graph.db in the temp install: nothing to ask, which is a skip
    assert_eq!(line["legs"]["graph"]["status"], "skipped", "{line}");
    assert_eq!(line["results"], 1);
    assert_eq!(line["injected"], 1);
    assert_eq!(line["budget_ms"], 2500);
    assert!(line["floor"].is_null(), "no recall.inject.min_cosine");
    assert!(line["total_ms"].as_u64().unwrap() < 2500);

    // the session already saw that memory: a second recall injects nothing, and says so
    let printed = install.prompt("s1");
    assert_eq!(printed, "");
    let lines = install.lines();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[1]["injected"], 0);
    assert_eq!(lines[1]["results"], 1, "{}", lines[1]);

    // owner-only, and not one word of the prompt or the memory in the file
    let log = install.logs().join("observe/recall.jsonl");
    assert_eq!(mode(&log), 0o600);
    let text = std::fs::read_to_string(&log).unwrap();
    for leaked in [SECRET_WORD, "gateway", "unbound", "project_note", "resolve"] {
        assert!(!text.contains(leaked), "{leaked:?} leaked into {text}");
    }
}

#[test]
fn off_by_default_the_hook_writes_no_file_and_prints_the_same() {
    let off = Install::new("off", "");
    let none = Install::new("none", "addons:\n  observe: none\n");
    let named = Install::new("empty", "addons:\n  observe: []\n");
    let on = Install::new("compare", "addons:\n  observe: [log]\n");
    let expected = on.prompt("s2");
    for install in [&off, &none, &named] {
        assert_eq!(install.prompt("s2"), expected, "the injection is the same");
        assert!(
            !install.logs().join("observe").exists(),
            "an install without addons.observe wrote telemetry"
        );
        assert!(install.lines().is_empty());
    }
    // prometheus alone does not write the log either: it only reads it
    let metrics_only = Install::new("prom", "addons:\n  observe: [prometheus]\n");
    assert_eq!(metrics_only.prompt("s2"), expected);
    assert!(!metrics_only.logs().join("observe").exists());
}
