//! The real binary: `engram-app` serving `GET /metrics` (the `prometheus` observe
//! add-on) and writing the `api` telemetry line for `GET /api/v1/recall`.
//!
//! The server runs as a child process on a loopback port against a temp config and
//! store, with a temp API token and `ENGRAM_LOG_DIR` inside the temp directory. The
//! add-on is read from the config on every request, so one server covers the off, on
//! and half-on cases by rewriting the file. A raw HTTP/1.1 client keeps this free of
//! new dependencies.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TOKEN: &str = "test-token-0123456789-0123456789-0123456789";

struct Server {
    child: Child,
    port: u16,
    root: PathBuf,
}

struct Reply {
    status: u16,
    content_type: String,
    body: String,
}

impl Server {
    fn start(tag: &str, observe: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "engram-metrics-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let store = root.join("home/projects/-test/memory");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(
            store.join("note.md"),
            "---\nname: note\ndescription: d\n---\nQdrant holds the vectors.\n",
        )
        .unwrap();
        let root = root.canonicalize().unwrap();
        std::fs::write(root.join("token"), format!("{TOKEN}\n")).unwrap();
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let server = Self {
            child: Command::new(env!("CARGO_BIN_EXE_engram-app"))
                .arg("--config")
                .arg(root.join("home/engram.yaml"))
                .arg("--bind")
                .arg(format!("127.0.0.1:{port}"))
                .env_clear()
                .env("HOME", &root)
                .env("ENGRAM_BIN", root.join("home"))
                .env("ENGRAM_LOG_DIR", root.join("logs"))
                .env("ENGRAM_API_TOKEN_FILE", root.join("token"))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("engram-app starts"),
            port,
            root,
        };
        server.config(observe);
        let deadline = Instant::now() + Duration::from_secs(20);
        while server.get("/healthz", None).is_none() {
            assert!(Instant::now() < deadline, "engram-app did not come up");
            std::thread::sleep(Duration::from_millis(50));
        }
        server
    }

    fn config(&self, observe: &str) {
        std::fs::write(
            self.root.join("home/engram.yaml"),
            format!("vector_store:\n  enabled: false\n{observe}"),
        )
        .unwrap();
    }

    fn get(&self, path: &str, token: Option<&str>) -> Option<Reply> {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).ok()?;
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .ok()?;
        let auth = token
            .map(|token| format!("Authorization: Bearer {token}\r\n"))
            .unwrap_or_default();
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: localhost\r\n{auth}Connection: close\r\n\r\n"
        )
        .ok()?;
        let mut raw = String::new();
        stream.read_to_string(&mut raw).ok()?;
        let (head, body) = raw.split_once("\r\n\r\n")?;
        let status = head.split(' ').nth(1)?.parse().ok()?;
        let content_type = head
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-type:")
                    .map(|value| value.trim().to_string())
            })
            .unwrap_or_default();
        Some(Reply {
            status,
            content_type,
            body: body.to_string(),
        })
    }

    fn authed(&self, path: &str) -> Reply {
        self.get(path, Some(TOKEN)).expect("the server answers")
    }

    fn log_lines(&self) -> Vec<serde_json::Value> {
        std::fs::read_to_string(self.root.join("logs/observe/recall.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn metrics_need_the_token_and_the_add_on() {
    let server = Server::start("gate", "");
    // the same bearer token as every other route
    assert_eq!(server.get("/metrics", None).unwrap().status, 401);
    assert_eq!(server.get("/metrics", Some("wrong")).unwrap().status, 401);
    // authorised, but the add-on is off
    let off = server.authed("/metrics");
    assert_eq!(off.status, 404, "{}", off.body);
    assert!(off.body.contains("addons"), "{}", off.body);
    // a list that does not name it is off too
    server.config("addons:\n  observe: [log]\n");
    assert_eq!(server.authed("/metrics").status, 404);
    // /healthz is still open, as before
    assert_eq!(server.get("/healthz", None).unwrap().status, 204);
}

#[test]
fn recalls_over_the_api_are_logged_and_counted() {
    let server = Server::start("count", "addons:\n  observe: [log, prometheus]\n");
    let first = server.authed("/metrics");
    assert_eq!(first.status, 200, "{}", first.body);
    assert!(
        first.content_type.starts_with("text/plain; version=0.0.4"),
        "{}",
        first.content_type
    );
    assert!(first.body.contains("engram_observe_log_enabled 1"));
    assert!(first.body.contains("# TYPE engram_recalls_total counter"));
    assert!(
        !first.body.contains("engram_recalls_total{"),
        "no recalls yet"
    );

    let recall = server.authed("/api/v1/recall?q=qdrant%20vectors&slug=-test");
    assert_eq!(recall.status, 200, "{}", recall.body);
    let lines = server.log_lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["source"], "api");
    assert_eq!(lines[0]["mode"], "full");
    assert_eq!(lines[0]["outcome"], "ok");
    assert_eq!(lines[0]["prompt_chars"], "qdrant vectors".len());
    assert_eq!(lines[0]["legs"]["keyword"]["status"], "ok");
    assert_eq!(lines[0]["legs"]["vector"]["status"], "disabled");
    assert_eq!(lines[0]["injected"], 1);
    assert!(
        !serde_json::to_string(&lines[0]).unwrap().contains("qdrant"),
        "the prompt reached the log"
    );

    // the scrape folds in the new line, and only once
    for _ in 0..2 {
        let scrape = server.authed("/metrics");
        assert!(
            scrape
                .body
                .contains("engram_recalls_total{source=\"api\",mode=\"full\",outcome=\"ok\"} 1"),
            "{}",
            scrape.body
        );
        assert!(
            scrape
                .body
                .contains("engram_recall_leg_total{leg=\"keyword\",status=\"ok\"} 1")
        );
        assert!(
            scrape
                .body
                .contains("engram_recall_leg_total{leg=\"vector\",status=\"disabled\"} 1")
        );
    }
}

#[test]
fn prometheus_without_log_serves_an_empty_page_that_says_why() {
    let server = Server::start("nolog", "addons:\n  observe: [prometheus]\n");
    let scrape = server.authed("/metrics");
    assert_eq!(scrape.status, 200);
    assert!(scrape.body.contains("engram_observe_log_enabled 0"));
    // a recall writes nothing, so nothing is counted
    assert_eq!(
        server.authed("/api/v1/recall?q=qdrant&slug=-test").status,
        200
    );
    assert!(server.log_lines().is_empty());
    assert!(
        !server
            .authed("/metrics")
            .body
            .contains("engram_recalls_total{")
    );
}
