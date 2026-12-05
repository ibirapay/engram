//! Where engram lives, resolved exactly once and exactly like the Python side.
//!
//! Every Rust binary used to carry its own `/root/.claude` clap default and its own
//! `"-root"` slug literal. That is correct on precisely one machine — the host this
//! crate was written on, where the service runs as root — and silently wrong
//! everywhere else: another user got the wrong config, the wrong graph environment
//! and an empty memory store, with no error, because an empty store is also what a
//! store with no matches looks like.
//!
//! The precedence below mirrors `bin/memory_recall.py::resolve_slug` and
//! `bin/memory_lib.sh::memory_slug` line for line. That is the point: the Python
//! writer and the Rust reader must agree on which store they are talking about, or
//! the daemon indexes one store while recall searches another.

use std::path::{Path, PathBuf};

/// `~/.claude` — the engram home, holding `engram.yaml`, `projects/`, `graph/`.
///
/// `ENGRAM_BIN` overrides it (the installer writes that into the daemon
/// environment), then `$HOME/.claude`.
pub fn engram_home() -> PathBuf {
    if let Some(dir) = non_empty_env("ENGRAM_BIN") {
        return PathBuf::from(dir);
    }
    home_dir().join(".claude")
}

/// The active `engram.yaml`: an explicit `--config` wins, then `ENGRAM_CONFIG`,
/// then `<engram home>/engram.yaml`.
pub fn config_path(cli: Option<PathBuf>) -> PathBuf {
    if let Some(path) = cli {
        return path;
    }
    if let Some(path) = non_empty_env("ENGRAM_CONFIG") {
        return PathBuf::from(path);
    }
    engram_home().join("engram.yaml")
}

/// The graph directory — Graphiti's venv, `.env` and `memory_graph_recall.py`.
pub fn graph_dir() -> PathBuf {
    if let Some(dir) = non_empty_env("ENGRAM_GRAPH") {
        return PathBuf::from(dir);
    }
    engram_home().join("graph")
}

/// The interpreter that runs the Graphiti add-on's Python (`memory_graph_recall.py`
/// and the writer): `ENGRAM_GRAPH_PYTHON` when non-empty, else the add-on venv at
/// `<graph dir>/venv/bin/python`. There is deliberately no `python3` fallback: the
/// add-on's packages live in that venv and nowhere else.
pub fn graph_python() -> PathBuf {
    graph_python_in(non_empty_env("ENGRAM_GRAPH_PYTHON"), &graph_dir())
}

/// [`graph_python`] with the override and the graph directory passed in.
fn graph_python_in(override_: Option<String>, graph_dir: &Path) -> PathBuf {
    match override_ {
        Some(python) => PathBuf::from(python),
        None => graph_dir.join("venv/bin/python"),
    }
}

/// The vector directory — the Qdrant-side venv and helpers.
pub fn vector_dir() -> PathBuf {
    if let Some(dir) = non_empty_env("ENGRAM_VECTOR") {
        return PathBuf::from(dir);
    }
    engram_home().join("vector")
}

/// Which memory store to use, in the same order as `memory_recall.py`:
/// explicit flag, `CLAUDE_MEMORY_SLUG`, the operator pin in `engram.env`, then a
/// slugified `$HOME`.
///
/// `resolve_slug_in_cwd` adds the Claude-Code-project step for binaries that
/// genuinely run inside a session; a daemon job has an arbitrary cwd, so it must
/// not guess from one.
pub fn resolve_slug(cli: Option<&str>) -> String {
    resolve(cli, None)
}

/// `resolve_slug` plus the cwd-derived project store, for binaries invoked from
/// inside a Claude Code session (the recall hook, the MCP server) where the
/// working directory IS the project whose memories are wanted.
pub fn resolve_slug_in_cwd(cli: Option<&str>) -> String {
    let cwd = std::env::current_dir().ok();
    resolve(cli, cwd.as_deref())
}

/// As [`resolve_slug_in_cwd`], but for a caller that is *told* the directory.
///
/// A hook's process cwd is not necessarily the session's project directory —
/// Claude Code passes the session `cwd` in the hook payload, which is what
/// `bin/hooks/memory-recall-inject.py` uses. Deriving it from
/// `std::env::current_dir()` instead made the Rust hook resolve a different store
/// than its Python sibling whenever the two differed, and a store that does not
/// exist injects nothing at all, silently.
pub fn resolve_slug_in(cli: Option<&str>, cwd: Option<&Path>) -> String {
    match cwd {
        Some(dir) => resolve(cli, Some(dir)),
        None => resolve_slug_in_cwd(cli),
    }
}

fn resolve(cli: Option<&str>, cwd: Option<&Path>) -> String {
    if let Some(slug) = cli.map(str::trim).filter(|s| !s.is_empty()) {
        return slug.to_string();
    }
    if let Some(slug) = non_empty_env("CLAUDE_MEMORY_SLUG") {
        return slug;
    }
    if let Some(slug) = env_file_slug(&engram_home().join("engram.env")) {
        return slug;
    }
    if let Some(dir) = cwd {
        return slugify(dir);
    }
    slugify(&home_dir())
}

/// `/home/u/proj` -> `-home-u-proj`, the naming Claude Code uses for project dirs.
/// The operator's store pin in `<engram home>/engram.env`, if any. The legacy
/// Graphiti graph is one unscoped group built from this store.
pub fn pinned_slug() -> Option<String> {
    env_file_slug(&engram_home().join("engram.env"))
}

pub fn slugify(path: &Path) -> String {
    path.to_string_lossy().replace('/', "-")
}

/// The deepest directory at or above `dir` whose slug `known` accepts.
///
/// Claude Code keeps a memory store per project directory, so its session cwd
/// IS a store. A client with no per-directory memory of its own (Codex) runs
/// sessions anywhere — `/srv/work/api/src` belongs to the `/srv/work` store, but
/// slugifies to a store that does not exist, so recall found nothing. Walking up
/// to the nearest store the install knows gives such a session the project it
/// is working inside.
///
/// `dir` itself may match any store, exactly as a Claude Code session there
/// would. An ANCESTOR must be a project-shaped directory: never `$HOME` or a
/// single-component path (`/root`, `/tmp`, `/srv`). Those are catch-alls — a
/// store claimed at `$HOME` would otherwise adopt every unclaimed project under
/// it, so a work checkout nobody assigned would silently read the home store,
/// where Claude Code in the same directory is refused.
pub fn nearest_store_dir(dir: &Path, known: impl Fn(&str) -> bool) -> Option<PathBuf> {
    let home = home_dir();
    dir.ancestors()
        .enumerate()
        .filter(|(depth, ancestor)| {
            *depth == 0 || (normal_components(ancestor) >= 2 && *ancestor != home.as_path())
        })
        .map(|(_, ancestor)| ancestor)
        .filter(|ancestor| ancestor.parent().is_some())
        .find(|ancestor| known(&slugify(ancestor)))
        .map(Path::to_path_buf)
}

fn normal_components(path: &Path) -> usize {
    path.components()
        .filter(|part| matches!(part, std::path::Component::Normal(_)))
        .count()
}

/// `<config dir>/projects/<slug>/memory` — the canonical markdown store.
/// A slug is joined onto `projects/` as a directory name, so it must be exactly
/// one ordinary path component: anything else (`..`, `/abs`, `a/b`) would make a
/// store path that leaves the projects root and reads someone else's memories.
pub fn is_store_component(slug: &str) -> bool {
    !slug.is_empty() && slug != "." && slug != ".." && !slug.contains(['/', '\\', '\0'])
}

pub fn store_dir(config: &Path, slug: &str) -> PathBuf {
    config
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .join("projects")
        .join(slug)
        .join("memory")
}

/// The SQLite native graph (`graph.backend: sqlite`): `<engram home>/index/graph.db`
/// next to the config, or `ENGRAM_GRAPH_DB`. One file for every slug and tenant, which
/// the tables scope by column.
pub fn graph_db_path(config: &Path) -> PathBuf {
    if let Some(path) = non_empty_env("ENGRAM_GRAPH_DB") {
        return PathBuf::from(path);
    }
    config
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .join("index")
        .join("graph.db")
}

/// The SQLite vector store for one collection (`addons.vector: sqlite`):
/// `<engram home>/index/vector-<collection>.db`, next to the config.
///
/// One file per tenant and corpus, because the collection name IS the tenant boundary
/// (see `engram_tenant::Tenant::memory_collection`): reaching another identity's
/// vectors means naming its file, not forgetting a filter. The collection is
/// percent-encoded byte by byte (everything but `A-Z a-z 0-9 _ . ~ -` becomes `%XX`),
/// which is `urllib.parse.quote(name, safe="")`, so the Python side computes the same
/// name; it is also injective, so two collections can never share a file. The pairs in
/// `tests/fixtures/addon_aliases.json` (`vector_db_names`) pin both implementations.
pub fn vector_db_path(config: &Path, collection: &str) -> PathBuf {
    config
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .join("index")
        .join(vector_db_name(collection))
}

/// The file name [`vector_db_path`] uses.
pub fn vector_db_name(collection: &str) -> String {
    let mut name = String::from("vector-");
    for byte in collection.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'~' | b'-') {
            name.push(byte as char);
        } else {
            name.push_str(&format!("%{byte:02X}"));
        }
    }
    name.push_str(".db");
    name
}

/// Where the persistent keyword index for `slug` lives: `<engram home>/index/`, next
/// to the config. NOT inside the store: the store is mirrored and scanned as Markdown,
/// and this file is derived and rebuildable.
pub fn keyword_index_path(config: &Path, slug: &str) -> PathBuf {
    let safe: String = slug
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    config
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .join("index")
        .join(format!("keyword-{safe}.db"))
}

/// Read `CLAUDE_MEMORY_SLUG` out of an `engram.env`-style file.
///
/// The file is shell-sourced by `memory_lib.sh`; [`parse_env_pin`] implements a
/// strict allow-list grammar for it. A missing or unreadable file is simply "no
/// pin", never an error. A file with any line outside the grammar means no pin
/// too, with one warning on stderr per process (this crate has no other logging
/// path).
fn env_file_slug(path: &Path) -> Option<String> {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let bytes = std::fs::read(path).ok()?;
    let parsed = match String::from_utf8(bytes) {
        Ok(text) => parse_env_pin(&text),
        Err(_) => Err("not UTF-8".to_string()),
    };
    match parsed {
        Ok(slug) => slug,
        Err(problem) => {
            if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!(
                    "engram: ignoring CLAUDE_MEMORY_SLUG in {}: {problem} (treated as no pin)",
                    path.display()
                );
            }
            None
        }
    }
}

const PIN_VAR: &str = "CLAUDE_MEMORY_SLUG";

fn is_blank(c: char) -> bool {
    c == ' ' || c == '\t'
}

/// The VALUE part of one `NAME=<rest>` assignment; `Err` names why the
/// subset cannot represent it. Mirrors `_pin_value` in `bin/engram_tenant.py`.
fn parse_pin_value(rest: &str) -> Result<String, &'static str> {
    if rest.chars().any(|c| (c < ' ' && c != '\t') || c == '\x7f') {
        return Err("control character");
    }
    let (value, tail) = if let Some(quote) = rest.chars().next().filter(|c| matches!(c, '"' | '\''))
    {
        let inner = &rest[1..];
        let end = inner.find(quote).ok_or("unterminated quote")?;
        let (value, tail) = (&inner[..end], &inner[end + 1..]);
        if quote == '"' && value.contains(['$', '`', '\\']) {
            return Err("expansion or backslash inside double quotes");
        }
        if !tail.is_empty() && !tail.starts_with(is_blank) {
            return Err("quoted value glued to more text");
        }
        (value, tail)
    } else {
        let end = rest.find(is_blank).unwrap_or(rest.len());
        let (value, tail) = (&rest[..end], &rest[end..]);
        if value.contains([
            '$', '`', '\\', '"', '\'', ';', '&', '|', '<', '>', '(', ')', '{', '~',
        ]) {
            return Err("shell metacharacter in unquoted value");
        }
        (value, tail)
    };
    let tail = tail.trim_start_matches(is_blank);
    if !tail.is_empty() && !tail.starts_with('#') {
        return Err("extra words after the value");
    }
    Ok(value.to_string())
}

/// Length of the leading shell identifier `[A-Za-z_][A-Za-z0-9_]*` of `s` (0 if none).
fn name_len(s: &str) -> usize {
    match s.chars().next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return 0,
    }
    s.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(s.len())
}

/// Names bash itself owns. Assigning the first six in a sourced file aborts a `set -e`
/// shell (readonly), and `POSIXLY_CORRECT=<anything>` silently switches it to POSIX
/// mode, so an assignment to one makes the whole file unsupported. A bare `export NAME`
/// sets nothing and stays supported. Twin: `_PIN_RESERVED` in `bin/engram_tenant.py`.
const SHELL_RESERVED: [&str; 7] = [
    "UID",
    "EUID",
    "PPID",
    "SHELLOPTS",
    "BASHOPTS",
    "BASH_VERSINFO",
    "POSIXLY_CORRECT",
];

const NOT_GRAMMAR: &str = "not a blank line, a comment, NAME=VALUE or export NAME";

/// Classify one `engram.env` line against the allow-list grammar documented on
/// [`parse_env_pin`]: `Ok(Some((name, value)))` for an assignment, `Ok(None)` for a
/// blank line, a full-line comment or a bare `export NAME...`, `Err(why)` for
/// anything else. Mirrors `_env_line` in `bin/engram_tenant.py`.
fn parse_env_line(line: &str) -> Result<Option<(&str, String)>, &'static str> {
    let mut body = line.trim_start_matches(is_blank);
    if body.is_empty() || body.starts_with('#') {
        return Ok(None);
    }
    if body.chars().any(|c| (c < ' ' && c != '\t') || c == '\x7f') {
        return Err("control character");
    }
    let mut exported = false;
    if let Some(after) = body.strip_prefix("export")
        && after.starts_with(is_blank)
    {
        exported = true;
        body = after.trim_start_matches(is_blank);
        if let Some(after) = body.strip_prefix("--")
            && after.starts_with(is_blank)
        {
            body = after.trim_start_matches(is_blank);
        }
    }
    let n = name_len(body);
    if n == 0 {
        return Err(NOT_GRAMMAR);
    }
    let (name, mut rest) = body.split_at(n);
    if let Some(value) = rest.strip_prefix('=') {
        if SHELL_RESERVED.contains(&name) {
            return Err("assignment to a shell-reserved variable");
        }
        return parse_pin_value(value).map(|v| Some((name, v)));
    }
    if !exported {
        return Err(NOT_GRAMMAR);
    }
    // Bare `export NAME [NAME...] [# comment]`: sets nothing, changes no value.
    while !rest.is_empty() {
        if !rest.starts_with(is_blank) {
            return Err("unsupported text after export NAME");
        }
        rest = rest.trim_start_matches(is_blank);
        if rest.is_empty() || rest.starts_with('#') {
            break;
        }
        let n = name_len(rest);
        if n == 0 {
            return Err("unsupported text after export NAME");
        }
        rest = &rest[n..];
    }
    Ok(None)
}

/// The pin in the contents of an `engram.env`: `Ok(None)` for no pin,
/// `Err(why)` when the file is outside the supported grammar.
///
/// The file is shell-sourced by `memory_lib.sh`, but only a strict allow-list of
/// it is understood here. EVERY line must be one of
///
/// - (a) blank (only spaces/tabs);
/// - (b) a full-line comment (optional leading blanks, then `#`);
/// - (c) an assignment `[blanks][export[blanks][-- ]]NAME=VALUE[blanks][#comment]`,
///   `NAME` = `[A-Za-z_][A-Za-z0-9_]*`;
/// - (d) a bare export `[blanks]export[blanks][-- ]NAME[blanks NAME...][#comment]`
///   (no `=`).
///
/// An assignment (c) to a variable bash itself owns (`UID`, `EUID`, `PPID`, `SHELLOPTS`,
/// `BASHOPTS`, `BASH_VERSINFO`, `POSIXLY_CORRECT`) is refused with "assignment to a
/// shell-reserved variable": the first six abort a `set -e` shell and the last switches
/// it to POSIX mode. A bare export of those names (d) sets nothing and stays supported.
///
/// A line outside (a)-(d) (heredoc, `if`/`fi`, function, subshell, line
/// continuation, `&&`/`||`/`|` at a line end, an assignment whose quote is left
/// open, `return`/`exit`, `source`, `unset`, anything else) makes the WHOLE file
/// unsupported: no pin, and `Err` says which line and why. Otherwise the pin is
/// the VALUE of the LAST (c) line whose NAME is `CLAUDE_MEMORY_SLUG`; (d) lines
/// and assignments to other names never change it, an empty last value is no pin,
/// and mentions of the name in a comment are irrelevant. This agrees with real
/// bash on every supported file (`tests/fixtures/engram_env_pins.json`, also run
/// by the Python twin `engram_tenant.parse_env_pin`).
///
/// VALUE rules (bash semantics for the supported subset):
///
/// - `"..."` / `'...'` give the quoted content; inside double quotes `$`, a
///   backtick or a backslash is unsupported, so no escapes are interpreted;
/// - unquoted runs to the first space/tab; `#` is literal inside a word
///   (`-pin#x`) and starts a comment only after blanks (`-pin # c`);
/// - unsupported: command substitution, `$` expansion, backslashes, unterminated
///   quotes, quote concatenation, `; & | < > ( ) ~`, control characters (so a CRLF
///   file), and extra words after the value (`X=a b` runs `b` in bash and sets
///   nothing). `{` is refused even where bash keeps it literal (bare `X=-a{b}`)
///   because under `export` it brace-expands.
fn parse_env_pin(text: &str) -> Result<Option<String>, String> {
    let mut pin = None;
    for (index, line) in text.split('\n').enumerate() {
        match parse_env_line(line) {
            Ok(Some((PIN_VAR, value))) => pin = Some(value).filter(|v| !v.is_empty()),
            Ok(_) => {}
            Err(why) => return Err(format!("line {}: {why}", index + 1)),
        }
    }
    Ok(pin)
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn home_dir() -> PathBuf {
    non_empty_env("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard, OnceLock};

    /// The vector store's file name is the fixture's, which the Python twin reads too.
    #[test]
    fn the_vector_db_name_matches_the_shared_fixture() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/addon_aliases.json"
        ))
        .unwrap();
        let cases = fixture["vector_db_names"]["cases"].as_array().unwrap();
        assert!(cases.len() >= 6);
        for case in cases {
            let collection = case[0].as_str().unwrap();
            assert_eq!(vector_db_name(collection), case[1].as_str().unwrap());
        }
        assert_eq!(
            vector_db_path(Path::new("/home/a/.claude/engram.yaml"), "engram_memory__w"),
            Path::new("/home/a/.claude/index/vector-engram_memory__w.db")
        );
        assert_eq!(
            vector_db_path(Path::new("engram.yaml"), "engram_wiki"),
            Path::new("./index/vector-engram_wiki.db")
        );
        // injective: the encoded `%` keeps an encoded name from colliding with a raw one
        assert_ne!(vector_db_name("a b"), vector_db_name("a%20b"));
    }

    /// A hook is TOLD its project directory; it must not guess from its own cwd.
    ///
    /// Claude Code passes the session `cwd` in the hook payload, and the hook
    /// process's working directory is whatever the harness launched it in. The
    /// Python hook has always used the payload value. Reading `current_dir()`
    /// instead resolved a different store, and a store that does not exist
    /// injects nothing at all — silently, with exit 0, looking exactly like
    /// "no relevant memories".
    #[test]
    fn a_supplied_directory_beats_the_process_cwd() {
        let _guard = env_lock();
        // clear(), not just CLAUDE_MEMORY_SLUG: on a host with engram installed the
        // real ~/.claude/engram.env pin otherwise outranks the supplied directory.
        clear();
        let supplied = Path::new("/home/alice/projects/api");
        assert_eq!(
            resolve_slug_in(None, Some(supplied)),
            "-home-alice-projects-api"
        );
        // No directory supplied: fall back to deriving one, not to a panic or a
        // hard-coded store.
        assert_eq!(
            resolve_slug_in(None, None),
            resolve_slug_in_cwd(None),
            "an absent cwd must fall back to the cwd-derived slug"
        );
        // An explicit --slug still wins over both.
        assert_eq!(resolve_slug_in(Some("-pinned"), Some(supplied)), "-pinned");
    }

    /// A session in a project subdirectory resolves to the project's store and
    /// the deepest known one wins; catch-all ancestors (`$HOME`, single-component
    /// paths) are never adopted, though the session directory itself may be one.
    #[test]
    fn nearest_store_walks_up_to_project_stores_only() {
        let _g = env_lock();
        clear();
        let known = |slug: &str| {
            matches!(
                slug,
                "-srv" | "-srv-work" | "-srv-work-api" | "-home-tester" | "-home-tester-proj"
            )
        };
        let nearest = |dir: &str| nearest_store_dir(Path::new(dir), known);
        assert_eq!(nearest("/srv/work/api/src"), Some("/srv/work/api".into()));
        assert_eq!(nearest("/srv/work/web"), Some("/srv/work".into()));
        assert_eq!(
            nearest("/home/tester/proj/x"),
            Some("/home/tester/proj".into())
        );
        // catch-alls: only an exact match, never adopted from below
        assert_eq!(nearest("/srv"), Some("/srv".into()));
        assert_eq!(nearest("/srv/other"), None);
        assert_eq!(nearest("/home/tester"), Some("/home/tester".into()));
        assert_eq!(nearest("/home/tester/scratch"), None);
        assert_eq!(nearest("/opt/x"), None);
        // "/" slugifies to "-": never offered, even to a predicate that says yes.
        assert_eq!(nearest_store_dir(Path::new("/"), |_| true), None);
    }

    /// Env vars are process-global and cargo runs tests on threads, so every test
    /// that touches them has to take the same lock.
    fn env_lock() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn clear() {
        for key in [
            "ENGRAM_BIN",
            "ENGRAM_CONFIG",
            "ENGRAM_GRAPH",
            "ENGRAM_GRAPH_PYTHON",
            "ENGRAM_VECTOR",
            "CLAUDE_MEMORY_SLUG",
        ] {
            unsafe { std::env::remove_var(key) };
        }
        unsafe { std::env::set_var("HOME", "/home/tester") };
    }

    #[test]
    fn the_graph_interpreter_is_the_override_or_the_add_on_venv() {
        let dir = Path::new("/opt/engram/graph");
        assert_eq!(
            graph_python_in(None, dir),
            PathBuf::from("/opt/engram/graph/venv/bin/python")
        );
        assert_eq!(
            graph_python_in(Some("/srv/py/bin/python".into()), dir),
            PathBuf::from("/srv/py/bin/python")
        );

        let _g = env_lock();
        clear();
        assert_eq!(
            graph_python(),
            PathBuf::from("/home/tester/.claude/graph/venv/bin/python")
        );
        unsafe { std::env::set_var("ENGRAM_GRAPH", "/opt/g") };
        assert_eq!(graph_python(), PathBuf::from("/opt/g/venv/bin/python"));
        // an empty override is no override
        unsafe { std::env::set_var("ENGRAM_GRAPH_PYTHON", "  ") };
        assert_eq!(graph_python(), PathBuf::from("/opt/g/venv/bin/python"));
        unsafe { std::env::set_var("ENGRAM_GRAPH_PYTHON", "/x/python") };
        assert_eq!(graph_python(), PathBuf::from("/x/python"));
        clear();
    }

    #[test]
    fn the_pin_is_read_from_engram_env_only() {
        let _g = env_lock();
        clear();
        let dir = std::env::temp_dir().join("engram-paths-pin-test");
        std::fs::create_dir_all(&dir).unwrap();
        unsafe { std::env::set_var("ENGRAM_BIN", dir.to_str().unwrap()) };
        std::fs::remove_file(dir.join("engram.env")).ok();
        assert_eq!(pinned_slug(), None);
        // a session override is not the pin: the legacy graph was built from the file
        unsafe { std::env::set_var("CLAUDE_MEMORY_SLUG", "-session-override") };
        assert_eq!(pinned_slug(), None);
        std::fs::write(dir.join("engram.env"), "CLAUDE_MEMORY_SLUG=\"-pinned\"\n").unwrap();
        assert_eq!(pinned_slug().as_deref(), Some("-pinned"));
        std::fs::remove_dir_all(&dir).ok();
        clear();
    }

    /// The same table the Python twin and the real-bash test use.
    #[test]
    fn env_pin_parsing_matches_the_shared_fixture_table() {
        let table: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/fixtures/engram_env_pins.json"))
                .unwrap();
        let cases = table["cases"].as_array().unwrap();
        assert!(cases.len() >= 20);
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let env = case["env"].as_str().unwrap();
            let expected = case["expected"].as_str().map(str::to_string);
            let unsupported = case["unsupported"].as_bool().unwrap_or(false);
            if case.get("reserved").is_some() {
                assert!(unsupported, "{name}: a reserved row must be unsupported");
            }
            match parse_env_pin(env) {
                Ok(slug) => {
                    assert!(!unsupported, "{name}: unsupported row parsed as {slug:?}");
                    assert_eq!(slug, expected, "{name}");
                }
                Err(problem) => {
                    assert!(unsupported, "{name}: unexpected unsupported: {problem}");
                    assert_eq!(expected, None, "{name}");
                    if case.get("reserved").is_some() {
                        assert!(
                            problem.ends_with("assignment to a shell-reserved variable"),
                            "{name}: {problem}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn an_unsupported_pin_line_is_no_pin() {
        let _g = env_lock();
        clear();
        let dir = std::env::temp_dir().join("engram-paths-pin-unsupported-test");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("engram.env");
        std::fs::write(&file, "CLAUDE_MEMORY_SLUG=-good\nCLAUDE_MEMORY_SLUG=$(x)\n").unwrap();
        assert_eq!(env_file_slug(&file), None);
        std::fs::write(&file, "CLAUDE_MEMORY_SLUG=-pin   # my pin\n").unwrap();
        assert_eq!(env_file_slug(&file).as_deref(), Some("-pin"));
        std::fs::remove_dir_all(&dir).ok();
        clear();
    }

    #[test]
    fn a_non_utf8_env_file_is_no_pin() {
        let _g = env_lock();
        clear();
        let dir = std::env::temp_dir().join("engram-paths-pin-non-utf8-test");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("engram.env");
        std::fs::write(&file, b"CLAUDE_MEMORY_SLUG=-pin\n# caf\xe9\n").unwrap();
        assert_eq!(env_file_slug(&file), None);
        std::fs::remove_dir_all(&dir).ok();
        clear();
    }

    #[test]
    fn home_and_config_follow_the_environment_not_root() {
        let _g = env_lock();
        clear();
        assert_eq!(engram_home(), PathBuf::from("/home/tester/.claude"));
        assert_eq!(
            config_path(None),
            PathBuf::from("/home/tester/.claude/engram.yaml")
        );
        assert_eq!(graph_dir(), PathBuf::from("/home/tester/.claude/graph"));

        unsafe { std::env::set_var("ENGRAM_BIN", "/opt/engram") };
        assert_eq!(config_path(None), PathBuf::from("/opt/engram/engram.yaml"));
        assert_eq!(graph_dir(), PathBuf::from("/opt/engram/graph"));

        // an explicit flag outranks every environment variable
        unsafe { std::env::set_var("ENGRAM_CONFIG", "/etc/engram.yaml") };
        assert_eq!(config_path(None), PathBuf::from("/etc/engram.yaml"));
        assert_eq!(
            config_path(Some(PathBuf::from("/tmp/other.yaml"))),
            PathBuf::from("/tmp/other.yaml")
        );
        clear();
    }

    #[test]
    fn slug_precedence_matches_the_python_resolver() {
        let _g = env_lock();
        clear();
        let dir = std::env::temp_dir().join("engram-paths-slug-test");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("engram.env"),
            "export CLAUDE_MEMORY_SLUG=\"-pinned-store\"\n",
        )
        .unwrap();
        unsafe { std::env::set_var("ENGRAM_BIN", dir.to_str().unwrap()) };

        // 4. slugified $HOME is the last resort
        std::fs::remove_file(dir.join("engram.env")).unwrap();
        assert_eq!(resolve_slug(None), "-home-tester");

        // 3. the engram.env pin beats it
        std::fs::write(
            dir.join("engram.env"),
            "CLAUDE_MEMORY_SLUG='-pinned-store'\n",
        )
        .unwrap();
        assert_eq!(resolve_slug(None), "-pinned-store");

        // 2. the environment beats the pin
        unsafe { std::env::set_var("CLAUDE_MEMORY_SLUG", "-env-store") };
        assert_eq!(resolve_slug(None), "-env-store");

        // 1. an explicit flag beats everything
        assert_eq!(resolve_slug(Some("-flag-store")), "-flag-store");
        // ...but an empty flag is not a choice
        assert_eq!(resolve_slug(Some("  ")), "-env-store");

        std::fs::remove_dir_all(&dir).ok();
        clear();
    }

    #[test]
    fn store_dir_hangs_off_the_config_directory() {
        let _g = env_lock();
        clear();
        assert_eq!(
            store_dir(Path::new("/home/u/.claude/engram.yaml"), "-home-u-proj"),
            PathBuf::from("/home/u/.claude/projects/-home-u-proj/memory")
        );
        // a bare relative --config has no parent; that used to panic on unwrap()
        assert_eq!(
            store_dir(Path::new("engram.yaml"), "-s"),
            PathBuf::from("./projects/-s/memory")
        );
        clear();
    }
}
