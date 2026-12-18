//! Whether engram is wired into each agent client: the `connected` field of an
//! `agent` row in `engram-app addons list --json`.
//!
//! Read-only and cheap: a handful of small config files are read and looked at for the
//! entries `install.sh` (and `bin/engram_codex.py`) write. Nothing is run, written or
//! printed from them: only key names and the name of an engram hook binary are
//! matched, and the result is booleans, so a token sitting in the same file (the
//! `.claude.json` holds OAuth state) never leaves it.
//!
//! `connected` is `true` when every piece the installer wires for the client is
//! present, `false` when the client is installed and any piece is missing (`wiring`
//! says which), and `null` when none of the client's config could be found (not
//! installed here, or the process looks at another HOME). A client whose file cannot be
//! parsed counts as missing that piece.

use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The most any one config file is read: `.claude.json` grows with every project
/// opened, but a file past this is not one to parse on a dashboard request.
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// The hook binaries and scripts that mean "engram's recall hook".
const RECALL_HOOK_MARKERS: [&str; 2] = ["engram-recall-hook", "memory-recall-inject.py"];

/// What the answer for one client is.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Connection {
    pub connected: Option<bool>,
    /// Each piece the installer wires, and whether it is there. Empty when
    /// `connected` is `null`.
    pub wiring: BTreeMap<&'static str, bool>,
}

/// Where each client keeps its config: everything the detection reads comes from
/// here, so tests pass temp directories and never touch the process environment.
#[derive(Debug, Clone, Default)]
pub struct ClientPaths {
    pub home: PathBuf,
    /// `CLAUDE_CONFIG_DIR`: Claude Code's config directory, and the home of its
    /// `.claude.json`, when set.
    pub claude_config_dir: Option<PathBuf>,
    /// The directory `engram.yaml` lives in (`install.sh` merges the Claude Code hooks
    /// into `settings.json` there).
    pub engram_home: Option<PathBuf>,
    pub codex_home: Option<PathBuf>,
    pub hermes_home: Option<PathBuf>,
    pub xdg_config_home: Option<PathBuf>,
}

impl ClientPaths {
    /// From the process environment (`HOME`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`,
    /// `HERMES_HOME`, `XDG_CONFIG_HOME`) and the directory of `engram.yaml`. An empty
    /// variable counts as unset.
    pub fn from_process(config_path: &Path) -> Self {
        let var = |name: &str| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        Self {
            home: var("HOME").unwrap_or_default(),
            claude_config_dir: var("CLAUDE_CONFIG_DIR"),
            engram_home: config_path
                .parent()
                .filter(|dir| !dir.as_os_str().is_empty())
                .map(Path::to_path_buf),
            codex_home: var("CODEX_HOME"),
            hermes_home: var("HERMES_HOME"),
            xdg_config_home: var("XDG_CONFIG_HOME"),
        }
    }

    fn codex_dir(&self) -> PathBuf {
        self.codex_home
            .clone()
            .unwrap_or_else(|| self.home.join(".codex"))
    }

    fn hermes_dir(&self) -> PathBuf {
        self.hermes_home
            .clone()
            .unwrap_or_else(|| self.home.join(".hermes"))
    }

    fn opencode_dir(&self) -> PathBuf {
        self.xdg_config_home
            .clone()
            .unwrap_or_else(|| self.home.join(".config"))
            .join("opencode")
    }

    /// Directories a Claude Code `settings.json` may sit in, without repeats: the
    /// config dir the client was pointed at, the directory of `engram.yaml` (where the
    /// installer merged the hooks), and `~/.claude`.
    fn claude_settings_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        for dir in self
            .claude_config_dir
            .iter()
            .chain(self.engram_home.iter())
            .cloned()
            .chain(std::iter::once(self.home.join(".claude")))
        {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        dirs
    }

    /// The user-scope `.claude.json` files: `claude mcp add --scope user` writes the
    /// one in `CLAUDE_CONFIG_DIR` when that is set, else `~/.claude.json`.
    fn claude_json_files(&self) -> Vec<PathBuf> {
        let mut files = Vec::new();
        if let Some(dir) = &self.claude_config_dir {
            files.push(dir.join(".claude.json"));
        }
        files.push(self.home.join(".claude.json"));
        files
    }
}

/// The connection of the agent client `name`, or `None` for a name that is not one.
pub fn detect(name: &str, paths: &ClientPaths) -> Option<Connection> {
    match name {
        "claude_code" => Some(claude_code(paths)),
        "codex" => Some(codex(paths)),
        "hermes" => Some(hermes(paths)),
        "opencode" => Some(opencode(paths)),
        _ => None,
    }
}

fn verdict(installed: bool, wiring: BTreeMap<&'static str, bool>) -> Connection {
    if !installed {
        return Connection {
            connected: None,
            wiring: BTreeMap::new(),
        };
    }
    Connection {
        connected: Some(wiring.values().all(|present| *present)),
        wiring,
    }
}

fn read(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn read_json(path: &Path) -> Option<serde_json::Value> {
    serde_json::from_str(&read(path)?).ok()
}

/// Whether a Claude-Code-shaped `hooks.<event>` (a list of groups, each with a `hooks`
/// list of handlers with a `command`) has a handler whose command contains a marker.
fn json_hook_present(root: &serde_json::Value, event: &str, markers: &[&str]) -> bool {
    root.pointer(&format!("/hooks/{event}"))
        .and_then(serde_json::Value::as_array)
        .is_some_and(|groups| {
            groups.iter().any(|group| {
                group
                    .get("hooks")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|handlers| {
                        handlers.iter().any(|handler| {
                            handler
                                .get("command")
                                .and_then(serde_json::Value::as_str)
                                .is_some_and(|command| {
                                    markers.iter().any(|marker| command.contains(marker))
                                })
                        })
                    })
            })
        })
}

/// Claude Code: the `engram-rust` MCP server in the user-scope `.claude.json`, and the
/// recall hook in a `settings.json`.
fn claude_code(paths: &ClientPaths) -> Connection {
    let settings: Vec<serde_json::Value> = paths
        .claude_settings_dirs()
        .iter()
        .filter_map(|dir| read_json(&dir.join("settings.json")))
        .collect();
    let claude_json: Vec<serde_json::Value> = paths
        .claude_json_files()
        .iter()
        .filter_map(|file| read_json(file))
        .collect();
    let installed = paths
        .claude_settings_dirs()
        .iter()
        .any(|dir| dir.join("settings.json").is_file())
        || paths.claude_json_files().iter().any(|file| file.is_file());
    verdict(
        installed,
        BTreeMap::from([
            (
                "mcp",
                claude_json.iter().any(|value| {
                    value
                        .pointer("/mcpServers/engram-rust")
                        .is_some_and(|entry| !entry.is_null())
                }),
            ),
            (
                "hook",
                settings.iter().any(|value| {
                    json_hook_present(value, "UserPromptSubmit", &RECALL_HOOK_MARKERS)
                }),
            ),
        ]),
    )
}

/// Codex: the `[mcp_servers.engram-rust]` table `codex mcp add` writes to
/// `config.toml`, and the prompt hook in `hooks.json` (`bin/engram_codex.py`).
fn codex(paths: &ClientPaths) -> Connection {
    let dir = paths.codex_dir();
    let mcp = read(&dir.join("config.toml")).is_some_and(|toml| {
        toml.lines().any(|line| {
            let line = line.trim();
            ["engram-rust", "\"engram-rust\""].iter().any(|name| {
                let table = format!("[mcp_servers.{name}");
                line.strip_prefix(&table)
                    .is_some_and(|rest| rest.starts_with(']') || rest.starts_with('.'))
            })
        })
    });
    let hook = read_json(&dir.join("hooks.json"))
        .is_some_and(|value| json_hook_present(&value, "UserPromptSubmit", &RECALL_HOOK_MARKERS));
    verdict(dir.is_dir(), BTreeMap::from([("mcp", mcp), ("hook", hook)]))
}

/// Hermes: the `engram` MCP server under `mcp_servers:` and the `pre_llm_call` hook
/// in `config.yaml`.
fn hermes(paths: &ClientPaths) -> Connection {
    let dir = paths.hermes_dir();
    let config: Option<serde_yaml::Value> =
        read(&dir.join("config.yaml")).and_then(|text| serde_yaml::from_str(&text).ok());
    let mcp = config.as_ref().is_some_and(|config| {
        config
            .get("mcp_servers")
            .and_then(serde_yaml::Value::as_mapping)
            .is_some_and(|servers| {
                servers
                    .keys()
                    .filter_map(serde_yaml::Value::as_str)
                    .any(|name| name == "engram" || name == "engram-rust")
            })
    });
    let hook = config.as_ref().is_some_and(|config| {
        config
            .get("hooks")
            .and_then(|hooks| hooks.get("pre_llm_call"))
            .and_then(serde_yaml::Value::as_sequence)
            .is_some_and(|hooks| {
                hooks.iter().any(|hook| {
                    hook.get("command")
                        .and_then(serde_yaml::Value::as_str)
                        .is_some_and(|command| {
                            command.contains("hermes-recall-hook")
                                || command.contains("engram-recall-hook")
                        })
                })
            })
    });
    verdict(dir.is_dir(), BTreeMap::from([("mcp", mcp), ("hook", hook)]))
}

/// opencode: an `"engram…"` server in `opencode.json`/`.jsonc` (the installer's own
/// match, so a JSONC file with comments is fine), and the recall plugin.
fn opencode(paths: &ClientPaths) -> Connection {
    let dir = paths.opencode_dir();
    let key = regex::Regex::new(r#""engram[a-z-]*"\s*:"#).expect("a fixed pattern");
    let mcp = std::fs::read_dir(&dir).ok().is_some_and(|entries| {
        entries.filter_map(Result::ok).any(|entry| {
            let name = entry.file_name();
            name.to_string_lossy().starts_with("opencode.json")
                && read(&entry.path()).is_some_and(|text| key.is_match(&text))
        })
    });
    let plugin = std::fs::read_dir(dir.join("plugins"))
        .ok()
        .is_some_and(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".ts"))
                .any(|entry| {
                    entry.file_name() == "engram-recall.ts"
                        || read(&entry.path())
                            .is_some_and(|text| text.contains("engram-recall-hook"))
                })
        });
    verdict(
        dir.is_dir(),
        BTreeMap::from([("mcp", mcp), ("plugin", plugin)]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A throwaway HOME, so no test reads the real one.
    struct Home(PathBuf);

    impl Home {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "engram-connected-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn put(&self, relative: &str, body: &str) {
            let path = self.0.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        fn paths(&self) -> ClientPaths {
            ClientPaths {
                home: self.0.clone(),
                ..ClientPaths::default()
            }
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    fn wiring(connection: &Connection) -> Vec<(&'static str, bool)> {
        connection.wiring.iter().map(|(k, v)| (*k, *v)).collect()
    }

    #[test]
    fn a_client_that_is_not_installed_is_null_not_false() {
        let home = Home::new("none");
        for name in ["claude_code", "codex", "hermes", "opencode"] {
            let got = detect(name, &home.paths()).unwrap();
            assert_eq!(got.connected, None, "{name}");
            assert!(got.wiring.is_empty(), "{name}");
        }
        assert_eq!(detect("emacs", &home.paths()), None);
    }

    #[test]
    fn claude_code_needs_the_mcp_server_and_the_recall_hook() {
        let home = Home::new("claude");
        // installed, nothing wired
        home.put(".claude/settings.json", r#"{"hooks": {"Stop": []}}"#);
        let got = detect("claude_code", &home.paths()).unwrap();
        assert_eq!(got.connected, Some(false));
        assert_eq!(wiring(&got), [("hook", false), ("mcp", false)]);

        // the hook alone: still not connected, and it says which half is missing
        home.put(
            ".claude/settings.json",
            r#"{"hooks": {"UserPromptSubmit": [{"hooks": [
                {"type": "command", "command": "/home/u/.claude/rust/engram-recall-hook"}]}]}}"#,
        );
        let got = detect("claude_code", &home.paths()).unwrap();
        assert_eq!(got.connected, Some(false));
        assert_eq!(wiring(&got), [("hook", true), ("mcp", false)]);

        // both: the MCP entry sits in ~/.claude.json next to unrelated secrets
        home.put(
            ".claude.json",
            r#"{"oauthAccount": {"accessToken": "sk-ant-oat01-SECRET"},
                "mcpServers": {"engram-rust": {"command": "/x/engram-mcp"}}}"#,
        );
        let got = detect("claude_code", &home.paths()).unwrap();
        assert_eq!(got.connected, Some(true));
        let json = serde_json::to_string(&got).unwrap();
        assert!(
            !json.contains("SECRET") && !json.contains("sk-ant"),
            "{json}"
        );
        assert_eq!(
            json,
            r#"{"connected":true,"wiring":{"hook":true,"mcp":true}}"#
        );

        // another server's name is not ours, and a hook for another event is not it
        home.put(".claude.json", r#"{"mcpServers": {"engram-graph": {}}}"#);
        home.put(
            ".claude/settings.json",
            r#"{"hooks": {"Stop": [{"hooks": [{"command": "engram-recall-hook"}]}]}}"#,
        );
        let got = detect("claude_code", &home.paths()).unwrap();
        assert_eq!(wiring(&got), [("hook", false), ("mcp", false)]);

        // a settings.json that is not JSON counts as nothing wired, not a failure
        home.put(".claude/settings.json", "{ not json");
        let got = detect("claude_code", &home.paths()).unwrap();
        assert_eq!(got.connected, Some(false));
    }

    #[test]
    fn claude_code_honours_claude_config_dir_and_the_engram_home() {
        let home = Home::new("claude-dir");
        let mut paths = home.paths();
        paths.claude_config_dir = Some(home.0.join("ccg"));
        // a ccg shell: both files live under CLAUDE_CONFIG_DIR
        home.put(
            "ccg/settings.json",
            r#"{"hooks": {"UserPromptSubmit": [{"hooks": [{"command": "/b/engram-recall-hook"}]}]}}"#,
        );
        home.put("ccg/.claude.json", r#"{"mcpServers": {"engram-rust": {}}}"#);
        assert_eq!(detect("claude_code", &paths).unwrap().connected, Some(true));
        // without the variable, the same files are invisible: ~/.claude is not there
        assert_eq!(
            detect("claude_code", &home.paths()).unwrap().connected,
            None
        );
        // the installer's hooks sit next to engram.yaml, wherever that is
        let mut paths = home.paths();
        paths.engram_home = Some(home.0.join("elsewhere"));
        home.put(
            "elsewhere/settings.json",
            r#"{"hooks": {"UserPromptSubmit": [{"hooks": [{"command": "/b/engram-recall-hook --x"}]}]}}"#,
        );
        home.put(".claude.json", r#"{"mcpServers": {"engram-rust": {}}}"#);
        assert_eq!(detect("claude_code", &paths).unwrap().connected, Some(true));
    }

    #[test]
    fn codex_reads_config_toml_and_hooks_json_under_codex_home() {
        let home = Home::new("codex");
        let mut paths = home.paths();
        home.put(".codex/config.toml", "model = \"x\"\n");
        let got = detect("codex", &paths).unwrap();
        assert_eq!(got.connected, Some(false));
        assert_eq!(wiring(&got), [("hook", false), ("mcp", false)]);

        home.put(
            ".codex/config.toml",
            "model = \"x\"\n\n[mcp_servers.engram-rust]\ncommand = \"/x/engram-mcp\"\n\
             [mcp_servers.engram-rust.env]\nTOKEN = \"SECRET\"\n",
        );
        home.put(
            ".codex/hooks.json",
            r#"{"hooks": {"UserPromptSubmit": [{"hooks": [
                {"type": "command", "command": "'/x/rust/engram-recall-hook' --config c", "timeout": 10}]}]}}"#,
        );
        let got = detect("codex", &paths).unwrap();
        assert_eq!(got.connected, Some(true), "{got:?}");
        assert!(!serde_json::to_string(&got).unwrap().contains("SECRET"));

        // a table that merely starts with the name is another server
        home.put(
            ".codex/config.toml",
            "[mcp_servers.engram-rust-old]\ncommand = \"x\"\n",
        );
        assert_eq!(wiring(&detect("codex", &paths).unwrap())[1], ("mcp", false));
        // quoted table names are the same server
        home.put(
            ".codex/config.toml",
            "[mcp_servers.\"engram-rust\"]\ncommand = \"x\"\n",
        );
        assert_eq!(wiring(&detect("codex", &paths).unwrap())[1], ("mcp", true));

        // CODEX_HOME moves it all
        paths.codex_home = Some(home.0.join("other-codex"));
        assert_eq!(detect("codex", &paths).unwrap().connected, None);
    }

    #[test]
    fn hermes_reads_mcp_servers_and_the_pre_llm_call_hook() {
        let home = Home::new("hermes");
        home.put(".hermes/config.yaml", "model: m\n");
        let got = detect("hermes", &home.paths()).unwrap();
        assert_eq!(got.connected, Some(false));
        home.put(
            ".hermes/config.yaml",
            "mcp_servers:\n  engram:\n    command: /x/engram-mcp\n    env: {TOKEN: SECRET}\n\
             hooks:\n  pre_llm_call:\n    - command: /x/hermes-recall-hook.py --slug s\n      timeout: 20\n",
        );
        let got = detect("hermes", &home.paths()).unwrap();
        assert_eq!(got.connected, Some(true));
        assert!(!serde_json::to_string(&got).unwrap().contains("SECRET"));
        // another MCP server only
        home.put(
            ".hermes/config.yaml",
            "mcp_servers:\n  other: {command: x}\nhooks:\n  pre_llm_call: []\n",
        );
        let got = detect("hermes", &home.paths()).unwrap();
        assert_eq!(wiring(&got), [("hook", false), ("mcp", false)]);
        // HERMES_HOME
        let mut paths = home.paths();
        paths.hermes_home = Some(home.0.join("profile"));
        assert_eq!(detect("hermes", &paths).unwrap().connected, None);
        home.put(
            "profile/config.yaml",
            "mcp_servers:\n  engram-rust: {command: x}\nhooks:\n  pre_llm_call:\n    - command: engram-recall-hook\n",
        );
        assert_eq!(detect("hermes", &paths).unwrap().connected, Some(true));
    }

    #[test]
    fn opencode_reads_its_json_and_plugins_under_xdg_config_home() {
        let home = Home::new("opencode");
        home.put(".config/opencode/opencode.json", r#"{"mcp": {}}"#);
        let got = detect("opencode", &home.paths()).unwrap();
        assert_eq!(got.connected, Some(false));
        assert_eq!(wiring(&got), [("mcp", false), ("plugin", false)]);
        // the installer's own match: a JSONC file with comments is read as text
        home.put(
            ".config/opencode/opencode.jsonc",
            "// servers\n{\"mcp\": {\"engram\": {\"type\": \"local\", \"command\": [\"/x/engram-mcp\"]}}}",
        );
        home.put(
            ".config/opencode/plugins/engram-recall.ts",
            "export default {}",
        );
        let got = detect("opencode", &home.paths()).unwrap();
        assert_eq!(got.connected, Some(true), "{got:?}");
        // a differently named plugin that runs the hook counts too
        fs::remove_file(home.0.join(".config/opencode/plugins/engram-recall.ts")).unwrap();
        home.put(
            ".config/opencode/plugins/mine.ts",
            "spawnSync('engram-recall-hook')",
        );
        assert_eq!(
            detect("opencode", &home.paths()).unwrap().connected,
            Some(true)
        );
        // XDG_CONFIG_HOME
        let mut paths = home.paths();
        paths.xdg_config_home = Some(home.0.join("xdg"));
        assert_eq!(detect("opencode", &paths).unwrap().connected, None);
    }
}
