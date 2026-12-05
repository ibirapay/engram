use clap::Parser;
use engram_hybrid::observe;
use engram_hybrid::recall;
use serde_json::{Value, json};
use std::{
    io::{BufRead, Write},
    path::{Path, PathBuf},
};

#[derive(Parser)]
struct Args {
    #[arg(long, env = "ENGRAM_CONFIG")]
    config: Option<PathBuf>,
    /// Default store for calls that do not name one. Resolved from the environment
    /// and the session's working directory when omitted.
    // allow_hyphen_values because EVERY engram slug starts with '-' (it is a
    // path with separators replaced), so clap read `--slug -home-alice` as a
    // missing value followed by an unknown flag. The documented invocation was
    // unusable as typed.
    #[arg(long, allow_hyphen_values = true)]
    slug: Option<String>,
    /// The agent identity this server serves, fixed for the life of the process.
    /// Required on an install that defines tenants.
    #[arg(long, env = "ENGRAM_TENANT")]
    tenant: Option<String>,
    /// Derive the default store from the deepest ancestor of the launch
    /// directory that holds a known store, rather than the directory itself.
    /// For clients that launch the server wherever a session happens to run
    /// (Codex), not in a directory that is itself a store.
    #[arg(long)]
    nearest_store: bool,
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let config = engram_paths::config_path(args.config);
    // An MCP server is started by the client inside the project directory, so the
    // cwd-derived store is the right default; "-root" was correct on one machine.
    //
    // Resolved once, here, and fatally: a server that started without knowing
    // its identity would have to decide per call, and the only safe answer then
    // is to refuse every call — better to not come up at all, where the client
    // surfaces the error to the operator.
    // Resolve the IDENTITY here, fatally; defer the STORE to the tools that
    // need one.
    //
    // Resolving both up front was wrong: the wiki tools are vault operations
    // keyed on the tenant and use no slug at all, yet a tenant owning several
    // memory stores with none matching the launch directory made the whole
    // server refuse to start — so `wiki_search` was unavailable because
    // `memory_recall` could not have picked a default. A slug failure now
    // surfaces only on the tool that needs a slug.
    //
    // The identity still follows the launch directory's store when --tenant is
    // absent, so one global registration serves every identity on the host.
    let loaded = engram_config::Config::load(&config);
    let launch_dir = std::env::current_dir().ok().map(|dir| match &loaded {
        Ok(loaded) if args.nearest_store => {
            engram_tenant::nearest_store_dir(loaded, &config, &dir).unwrap_or(dir)
        }
        _ => dir,
    });
    let derived = engram_paths::resolve_slug_in(None, launch_dir.as_deref());
    let tenant = match loaded
        .as_ref()
        .map_err(|e| e.to_string())
        .and_then(|loaded| {
            engram_tenant::resolve_tenant(
                loaded,
                args.tenant.as_deref(),
                &derived,
                args.slug.as_deref(),
            )
            .map_err(|e| e.to_string())
        }) {
        Ok(tenant) => tenant,
        Err(error) => {
            eprintln!("engram-mcp: {error}");
            std::process::exit(2);
        }
    };
    // What the config that resolved the tenant says about the wiki. It is the
    // fallback for `tools/list` when the config cannot be reloaded.
    let at_start = loaded
        .as_ref()
        .map(|loaded| listing(loaded, &tenant))
        .unwrap_or(Listing {
            wiki: false,
            graphiti: false,
            neo4j: false,
            fused: false,
        });
    let default_slug = args.slug.clone().unwrap_or(derived);
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    for line in stdin.lock().lines().map_while(Result::ok) {
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(id) = request.get("id") else {
            continue;
        };
        let response = match request
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "initialize" => ok(
                id,
                json!({"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"engram-rust","version":"0.1.0"}}),
            ),
            // Reloaded on every listing, so a switch changed in engram.yaml shows up
            // the next time a client asks. A config that does not load keeps what
            // the session started with: one transient parse error must not take the
            // tools away for the rest of the session.
            "tools/list" => ok(
                id,
                tool_list(
                    engram_config::Config::load(&config)
                        .map(|reloaded| listing(&reloaded, &tenant))
                        .unwrap_or(at_start),
                ),
            ),
            "tools/call" => {
                call(
                    id,
                    request.get("params").unwrap_or(&Value::Null),
                    &config,
                    &tenant,
                    &default_slug,
                )
                .await
            }
            _ => err(id, -32601, "method not found"),
        };
        let _ = writeln!(stdout, "{response}");
        let _ = stdout.flush();
    }
}

/// The wiki tools, which are listed and served only where the wiki is on.
const WIKI_TOOLS: [&str; 3] = ["wiki_search", "wiki_fetch", "wiki_write"];

/// What `tools/list` advertises: the two recall tools always, the wiki tools where
/// the wiki is on for this tenant, and a `memory_recall` description that says what
/// the selected graph add-on does to a recall.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Listing {
    wiki: bool,
    /// Graphiti answers recalls on this install: it is selected and built in, which
    /// is exactly when `engram-hybrid` suppresses the local legs.
    graphiti: bool,
    /// The Neo4j add-on is the graph leg: selected and built in.
    neo4j: bool,
    /// With `graphiti`: `recall.graphiti_fuse` makes Graphiti's ranking one voter
    /// among the local legs instead of the whole answer.
    fused: bool,
}

/// `memory_recall` as upstream 1.9.2 describes it: every leg runs and is fused.
const RECALL_DESCRIPTION: &str =
    "Primary memory recall: keyword index, vector search and the SQLite graph, fused.";

/// The same fusion where the native graph lives in Neo4j (the `neo4j` add-on).
const RECALL_DESCRIPTION_NEO4J: &str =
    "Primary memory recall: keyword index, vector search and the Neo4j graph, fused.";

/// `memory_recall` as `pre-2.0-local` describes it, true where the Graphiti add-on
/// answers: the keyword and vector legs are suppressed and Graphiti's order is
/// returned (`engram_hybrid`'s `graphiti_mode`).
const RECALL_DESCRIPTION_GRAPHITI: &str = "Primary memory recall. Uses the configured graph backend; Graphiti compatibility preserves Graphiti ordering exactly.";

/// The Graphiti add-on with `recall.graphiti_fuse`: Graphiti's ranking is fused with
/// the local legs, so the exact-order claim above would be false.
const RECALL_DESCRIPTION_GRAPHITI_FUSED: &str =
    "Primary memory recall: keyword index, vector search and the Graphiti graph, fused.";

/// The listing `config` calls for, for the tenant this process resolved at startup.
/// The wiki is listed exactly where [`engram_tenant::Tenant::wiki_gate`] would serve it.
fn listing(config: &engram_config::Config, tenant: &engram_tenant::Tenant) -> Listing {
    Listing {
        wiki: tenant.wiki_gate(config).is_ok(),
        graphiti: graphiti_answers(
            &config.graph_selection(),
            engram_addons::GraphAddon::Graphiti.is_compiled(),
        ),
        neo4j: engram_addons::GraphAddon::Neo4j.is_compiled()
            && config.graph_selection().addon == Ok(engram_addons::GraphAddon::Neo4j),
        fused: config.recall.graphiti_fuse,
    }
}

/// Whether the Graphiti add-on answers recalls: selected, and built into this binary.
/// The same two conditions as `engram-hybrid`'s `graphiti_mode`, so the description
/// is false in neither build: a binary without the add-on runs the local legs
/// whatever the config selects.
fn graphiti_answers(selection: &engram_config::GraphSelection, compiled: bool) -> bool {
    compiled && selection.addon == Ok(engram_addons::GraphAddon::Graphiti)
}

/// Whether the wiki may be served right now, judged on the config as it is on disk.
/// An `Err` is the reason, in words that say what to change.
fn wiki_gate(config: &Path, tenant: &engram_tenant::Tenant) -> Result<(), String> {
    let config = engram_config::Config::load(config)
        .map_err(|error| format!("the config does not load: {error}"))?;
    tenant.wiki_gate(&config).map_err(|off| off.to_string())
}

/// The advertised tools.
///
/// Every tool is read-only except `wiki_write`, and says so: Codex's `writes`
/// approval mode runs tools annotated `readOnlyHint` without a prompt, and for a
/// tool that is not read-only it prompts in an interactive session and refuses
/// under `codex exec`. So a recall tool that loses the annotation makes every recall
/// prompt (or fail), and `wiki_write` must keep `readOnlyHint: false` so the host
/// asks before a note is written. Kept in a function so a test can hold the
/// annotations in place.
///
/// An install without a wiki lists exactly the two recall tools 1.9.2 listed (same
/// names, descriptions and schemas, plus the Codex read-only annotations that 1.9.2
/// lacks): upstream removed the wiki tools until a host has a vault. A
/// Graphiti install with a vault lists exactly what `pre-2.0-local` listed.
fn tool_list(listing: Listing) -> Value {
    let recall = if listing.graphiti && listing.fused {
        RECALL_DESCRIPTION_GRAPHITI_FUSED
    } else if listing.graphiti {
        RECALL_DESCRIPTION_GRAPHITI
    } else if listing.neo4j {
        RECALL_DESCRIPTION_NEO4J
    } else {
        RECALL_DESCRIPTION
    };
    let mut tools = vec![
        json!({"name":"memory_recall","description":recall,"inputSchema":{"type":"object","properties":{"q":{"type":"string"},"slug":{"type":"string"},"k":{"type":"integer","minimum":1,"maximum":20}},"required":["q"]},"annotations":{"readOnlyHint":true,"openWorldHint":false}}),
        json!({"name":"memory_recall_hybrid","description":"Alias for memory_recall, retained for existing callers.","inputSchema":{"type":"object","properties":{"q":{"type":"string"},"slug":{"type":"string"},"k":{"type":"integer","minimum":1,"maximum":20}},"required":["q"]},"annotations":{"readOnlyHint":true,"openWorldHint":false}}),
    ];
    if listing.wiki {
        tools.extend([
            json!({"name":"wiki_search","description":"Search this agent's Obsidian vault. Returns matching SECTIONS with their breadcrumb and path; use wiki_fetch to read the surrounding document.","inputSchema":{"type":"object","properties":{"q":{"type":"string"},"k":{"type":"integer","minimum":1,"maximum":20}},"required":["q"]},"annotations":{"readOnlyHint":true,"openWorldHint":false}}),
            json!({"name":"wiki_fetch","description":"Read a vault document, or one of its sections, within a character budget. Use after wiki_search to get full context rather than a fragment.","inputSchema":{"type":"object","properties":{"path":{"type":"string","description":"vault-relative path, as returned by wiki_search"},"heading":{"type":"string","description":"optional section name to narrow to"},"max_chars":{"type":"integer","minimum":500,"maximum":200000}},"required":["path"]},"annotations":{"readOnlyHint":true,"openWorldHint":false}}),
            json!({"name":"wiki_write","description":"File a note into this agent's own writable area of the vault. Only paths under the agent subtree are permitted; curated pages are read-only. Markdown only. Credentials are redacted before the file is written.","inputSchema":{"type":"object","properties":{"path":{"type":"string","description":"vault-relative path under the agent subtree, ending in .md"},"content":{"type":"string"},"mode":{"type":"string","enum":["create","append","replace"],"description":"create (default) refuses to overwrite; append adds; replace overwrites"}},"required":["path","content"]},"annotations":{"readOnlyHint":false,"destructiveHint":true,"openWorldHint":false}}),
        ]);
    }
    json!({ "tools": tools })
}

/// Note what is NOT a tool argument: the tenant.
///
/// It is fixed for the life of the process, from `--tenant` on the command line
/// the client launched. Exposing it in a tool schema would let the model choose
/// its own identity and read another agent's memories simply by asking — the
/// one thing the tenant boundary exists to prevent. `slug` IS exposed, and is
/// therefore validated against the tenant on every call.
async fn call(
    id: &Value,
    params: &Value,
    config: &Path,
    tenant: &engram_tenant::Tenant,
    default_slug: &str,
) -> Value {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let arguments = params.get("arguments").unwrap_or(&Value::Null);
    match name {
        "memory_recall" | "memory_recall_hybrid" => {}
        // The gate runs on every call, against the config as it is now, so
        // `addons.wiki: false` (or a removed or moved vault) stops the tools
        // without a restart. A refusal is a tool result the model can read, as
        // the tenant refusals below are; it is not a protocol error.
        wiki if WIKI_TOOLS.contains(&wiki) => {
            if let Err(reason) = wiki_gate(config, tenant) {
                return tool_error(id, format!("{wiki} is not available: {reason}"));
            }
            return match wiki {
                "wiki_search" => wiki_search_tool(id, arguments, config, tenant).await,
                "wiki_fetch" => wiki_fetch_tool(id, arguments, tenant),
                _ => wiki_write_tool(id, arguments, tenant),
            };
        }
        _ => return err(id, -32602, "unknown tool"),
    }
    let Some(query) = arguments
        .get("q")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    else {
        return err(id, -32602, "q is required");
    };
    // The model supplied this, so it is checked rather than trusted: a slug
    // belonging to another identity is refused, and the refusal is returned to
    // the model as a tool error so it can correct itself.
    let requested = arguments
        .get("slug")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|slug| !slug.is_empty());
    let slug = match tenant.choose_slug(requested, default_slug) {
        Ok(slug) => slug,
        Err(error) => {
            return ok(
                id,
                json!({"content":[{"type":"text","text":error.to_string()}],"isError":true}),
            );
        }
    };
    let k = arguments
        .get("k")
        .and_then(Value::as_u64)
        .unwrap_or(6)
        .clamp(1, 20) as usize;
    let started = std::time::Instant::now();
    let recalled = recall(config, tenant, &slug, query, k).await;
    // Telemetry (`addons.observe: [log]`): counts and closed words, written after the
    // answer exists and never failing the call.
    let observation = |output| {
        observe::Observation::answered(
            observe::Source::Mcp,
            tenant.name(),
            &slug,
            query.chars().count(),
            output,
            started.elapsed().as_millis() as u64,
        )
    };
    match recalled {
        Ok(result) => {
            observe::record(result.trace.log, &observation(Some(&result)));
            ok(
                id,
                json!({"content":[{"type":"text","text":serde_json::to_string(&result).unwrap()}]}),
            )
        }
        Err(error) => {
            observe::record_error(observe::log_enabled(config), &observation(None), &error);
            ok(
                id,
                json!({"content":[{"type":"text","text":error}],"isError":true}),
            )
        }
    }
}
fn ok(id: &Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}
fn err(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

/// Search the vault. Note the absent `tenant` argument — see `call`.
async fn wiki_search_tool(
    id: &Value,
    arguments: &Value,
    config: &Path,
    tenant: &engram_tenant::Tenant,
) -> Value {
    let Some(query) = arguments
        .get("q")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    else {
        return err(id, -32602, "q is required");
    };
    let k = arguments
        .get("k")
        .and_then(Value::as_u64)
        .unwrap_or(6)
        .clamp(1, 20) as usize;
    match engram_hybrid::wiki_search(config, tenant, query, k).await {
        Ok(result) => tool_text(id, serde_json::to_string(&result).unwrap_or_default()),
        Err(error) => tool_error(id, error),
    }
}

/// Read a document or section.
///
/// The default budget is deliberately generous: this tool exists BECAUSE a
/// truncated fragment is what the memory path already gives for a long document,
/// and the point of a wiki is to hand an LLM the whole relevant page.
fn wiki_fetch_tool(id: &Value, arguments: &Value, tenant: &engram_tenant::Tenant) -> Value {
    let Some(path) = arguments
        .get("path")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    else {
        return err(id, -32602, "path is required");
    };
    let heading = arguments
        .get("heading")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let max_chars = arguments
        .get("max_chars")
        .and_then(Value::as_u64)
        .unwrap_or(24_000)
        .clamp(500, 200_000) as usize;
    match engram_hybrid::wiki_fetch(tenant, path.trim(), heading, max_chars) {
        Ok(text) => tool_text(id, text),
        Err(error) => tool_error(id, error),
    }
}

fn tool_text(id: &Value, text: String) -> Value {
    ok(id, json!({"content":[{"type":"text","text":text}]}))
}

fn tool_error(id: &Value, error: String) -> Value {
    ok(
        id,
        json!({"content":[{"type":"text","text":error}],"isError":true}),
    )
}

/// File a note into the agent subtree.
///
/// Every guard lives in `engram_hybrid::wiki_write`, not here: this is one of
/// several callers, and a check at the MCP boundary only would be absent from
/// the others.
fn wiki_write_tool(id: &Value, arguments: &Value, tenant: &engram_tenant::Tenant) -> Value {
    let Some(path) = arguments
        .get("path")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    else {
        return err(id, -32602, "path is required");
    };
    let Some(content) = arguments.get("content").and_then(Value::as_str) else {
        return err(id, -32602, "content is required");
    };
    let mode = match engram_hybrid::WriteMode::parse(
        arguments.get("mode").and_then(Value::as_str).unwrap_or(""),
    ) {
        Ok(mode) => mode,
        Err(error) => return tool_error(id, error),
    };
    match engram_hybrid::wiki_write(tenant, path, content, mode) {
        Ok(report) => tool_text(id, report),
        Err(error) => tool_error(id, error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `tools/list` with the wiki off: 1.9.2's two recall tools (names, descriptions,
    /// schemas) plus the Codex `annotations`, which 1.9.2 does not serialise.
    const LIST_WITHOUT_WIKI: &str = r#"{"tools":[{"annotations":{"openWorldHint":false,"readOnlyHint":true},"description":"Primary memory recall: keyword index, vector search and the SQLite graph, fused.","inputSchema":{"properties":{"k":{"maximum":20,"minimum":1,"type":"integer"},"q":{"type":"string"},"slug":{"type":"string"}},"required":["q"],"type":"object"},"name":"memory_recall"},{"annotations":{"openWorldHint":false,"readOnlyHint":true},"description":"Alias for memory_recall, retained for existing callers.","inputSchema":{"properties":{"k":{"maximum":20,"minimum":1,"type":"integer"},"q":{"type":"string"},"slug":{"type":"string"}},"required":["q"],"type":"object"},"name":"memory_recall_hybrid"}]}"#;

    /// The three wiki tools exactly as the `pre-2.0-local` server serialised them,
    /// names, descriptions, schemas and annotations.
    const WIKI_TOOLS_PRE_2_0: &str = r#"[{"annotations":{"openWorldHint":false,"readOnlyHint":true},"description":"Search this agent's Obsidian vault. Returns matching SECTIONS with their breadcrumb and path; use wiki_fetch to read the surrounding document.","inputSchema":{"properties":{"k":{"maximum":20,"minimum":1,"type":"integer"},"q":{"type":"string"}},"required":["q"],"type":"object"},"name":"wiki_search"},{"annotations":{"openWorldHint":false,"readOnlyHint":true},"description":"Read a vault document, or one of its sections, within a character budget. Use after wiki_search to get full context rather than a fragment.","inputSchema":{"properties":{"heading":{"description":"optional section name to narrow to","type":"string"},"max_chars":{"maximum":200000,"minimum":500,"type":"integer"},"path":{"description":"vault-relative path, as returned by wiki_search","type":"string"}},"required":["path"],"type":"object"},"name":"wiki_fetch"},{"annotations":{"destructiveHint":true,"openWorldHint":false,"readOnlyHint":false},"description":"File a note into this agent's own writable area of the vault. Only paths under the agent subtree are permitted; curated pages are read-only. Markdown only. Credentials are redacted before the file is written.","inputSchema":{"properties":{"content":{"type":"string"},"mode":{"description":"create (default) refuses to overwrite; append adds; replace overwrites","enum":["create","append","replace"],"type":"string"},"path":{"description":"vault-relative path under the agent subtree, ending in .md","type":"string"}},"required":["path","content"],"type":"object"},"name":"wiki_write"}]"#;

    /// `tools/list` as the `pre-2.0-local` server serialised it, all five tools:
    /// what a Graphiti install with a vault listed before 2.0 and must list now.
    const LIST_PRE_2_0_LOCAL: &str = r#"{"tools":[{"annotations":{"openWorldHint":false,"readOnlyHint":true},"description":"Primary memory recall. Uses the configured graph backend; Graphiti compatibility preserves Graphiti ordering exactly.","inputSchema":{"properties":{"k":{"maximum":20,"minimum":1,"type":"integer"},"q":{"type":"string"},"slug":{"type":"string"}},"required":["q"],"type":"object"},"name":"memory_recall"},{"annotations":{"openWorldHint":false,"readOnlyHint":true},"description":"Alias for memory_recall, retained for existing callers.","inputSchema":{"properties":{"k":{"maximum":20,"minimum":1,"type":"integer"},"q":{"type":"string"},"slug":{"type":"string"}},"required":["q"],"type":"object"},"name":"memory_recall_hybrid"},{"annotations":{"openWorldHint":false,"readOnlyHint":true},"description":"Search this agent's Obsidian vault. Returns matching SECTIONS with their breadcrumb and path; use wiki_fetch to read the surrounding document.","inputSchema":{"properties":{"k":{"maximum":20,"minimum":1,"type":"integer"},"q":{"type":"string"}},"required":["q"],"type":"object"},"name":"wiki_search"},{"annotations":{"openWorldHint":false,"readOnlyHint":true},"description":"Read a vault document, or one of its sections, within a character budget. Use after wiki_search to get full context rather than a fragment.","inputSchema":{"properties":{"heading":{"description":"optional section name to narrow to","type":"string"},"max_chars":{"maximum":200000,"minimum":500,"type":"integer"},"path":{"description":"vault-relative path, as returned by wiki_search","type":"string"}},"required":["path"],"type":"object"},"name":"wiki_fetch"},{"annotations":{"destructiveHint":true,"openWorldHint":false,"readOnlyHint":false},"description":"File a note into this agent's own writable area of the vault. Only paths under the agent subtree are permitted; curated pages are read-only. Markdown only. Credentials are redacted before the file is written.","inputSchema":{"properties":{"content":{"type":"string"},"mode":{"description":"create (default) refuses to overwrite; append adds; replace overwrites","enum":["create","append","replace"],"type":"string"},"path":{"description":"vault-relative path under the agent subtree, ending in .md","type":"string"}},"required":["path","content"],"type":"object"},"name":"wiki_write"}]}"#;

    const OFF: Listing = Listing {
        wiki: false,
        graphiti: false,
        neo4j: false,
        fused: false,
    };
    const ON: Listing = Listing {
        wiki: true,
        graphiti: false,
        neo4j: false,
        fused: false,
    };
    const GRAPHITI: Listing = Listing {
        wiki: false,
        graphiti: true,
        neo4j: false,
        fused: false,
    };
    const GRAPHITI_WITH_WIKI: Listing = Listing {
        wiki: true,
        graphiti: true,
        neo4j: false,
        fused: false,
    };

    /// A fused Graphiti install says it fuses; nothing else in the list changes.
    #[test]
    fn a_fused_graphiti_install_describes_the_fusion() {
        let fused = Listing {
            fused: true,
            ..GRAPHITI
        };
        let listed = tool_list(fused);
        assert_eq!(
            listed["tools"][0]["description"],
            json!(RECALL_DESCRIPTION_GRAPHITI_FUSED)
        );
        let mut expected = tool_list(GRAPHITI);
        expected["tools"][0]["description"] = json!(RECALL_DESCRIPTION_GRAPHITI_FUSED);
        assert_eq!(listed, expected);
        // `fused` means nothing without Graphiti.
        assert_eq!(tool_list(Listing { fused: true, ..OFF }), tool_list(OFF));
    }

    /// A Neo4j install says its graph is Neo4j; nothing else in the list changes.
    #[test]
    fn a_neo4j_install_names_its_graph_and_changes_nothing_else() {
        let neo4j = Listing {
            wiki: false,
            graphiti: false,
            neo4j: true,
            fused: false,
        };
        let listed = tool_list(neo4j);
        assert_eq!(
            listed["tools"][0]["description"],
            "Primary memory recall: keyword index, vector search and the Neo4j graph, fused."
        );
        let mut as_sqlite = listed.clone();
        as_sqlite["tools"][0]["description"] = json!(RECALL_DESCRIPTION);
        assert_eq!(as_sqlite.to_string(), LIST_WITHOUT_WIKI);
    }

    #[test]
    fn an_install_without_a_vault_lists_only_the_two_recall_tools() {
        assert_eq!(tool_list(OFF).to_string(), LIST_WITHOUT_WIKI);
    }

    #[test]
    fn the_wiki_tools_are_the_pre_2_0_tools_byte_for_byte() {
        let listed = tool_list(ON);
        let tools = listed["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "memory_recall",
                "memory_recall_hybrid",
                "wiki_search",
                "wiki_fetch",
                "wiki_write"
            ]
        );
        // The recall tools are untouched by the wiki being on.
        let recall = json!({ "tools": tools[..2] });
        assert_eq!(recall.to_string(), LIST_WITHOUT_WIKI);
        assert_eq!(
            Value::Array(tools[2..].to_vec()).to_string(),
            WIKI_TOOLS_PRE_2_0
        );
    }

    #[test]
    fn a_graphiti_install_with_a_vault_lists_exactly_the_pre_2_0_local_tools() {
        assert_eq!(
            tool_list(GRAPHITI_WITH_WIKI).to_string(),
            LIST_PRE_2_0_LOCAL
        );
    }

    #[test]
    fn graphiti_changes_only_the_memory_recall_description() {
        for (plain, graphiti) in [(OFF, GRAPHITI), (ON, GRAPHITI_WITH_WIKI)] {
            let mut plain = tool_list(plain);
            let graphiti = tool_list(graphiti);
            let tools = plain["tools"].as_array_mut().unwrap();
            assert_eq!(tools[0]["name"], json!("memory_recall"));
            assert_eq!(tools[0]["description"], json!(RECALL_DESCRIPTION));
            assert_eq!(
                graphiti["tools"][0]["description"],
                json!(RECALL_DESCRIPTION_GRAPHITI)
            );
            tools[0]["description"] = json!(RECALL_DESCRIPTION_GRAPHITI);
            assert_eq!(plain, graphiti);
        }
    }

    #[test]
    fn graphiti_without_a_vault_lists_the_two_recall_tools_with_its_description() {
        let list = tool_list(GRAPHITI);
        let tools = list["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(
            tools[0]["description"],
            json!(
                "Primary memory recall. Uses the configured graph backend; Graphiti compatibility preserves Graphiti ordering exactly."
            )
        );
        assert_eq!(
            tools[1]["description"],
            json!("Alias for memory_recall, retained for existing callers.")
        );
    }

    fn selection(yaml: &str, env: Option<&str>) -> engram_config::GraphSelection {
        serde_yaml::from_str::<engram_config::Config>(yaml)
            .expect("a config")
            .graph_selection_from(env)
    }

    #[test]
    fn the_description_follows_the_selection_and_whether_it_is_built_in() {
        let graphiti = "addons:\n  graph: graphiti\n";
        for (yaml, env, selected) in [
            ("", None, false),
            ("addons:\n  graph: sqlite\n", None, false),
            ("addons:\n  graph: neo4j\n", None, false),
            ("addons:\n  graph: nonsense\n", None, false),
            (graphiti, None, true),
            // The spellings the registry resolves, and the environment switch.
            ("addons:\n  graph: graphiti_compat\n", None, true),
            ("graph:\n  backend: graphiti\n", None, true),
            ("", Some("graphiti"), true),
            (graphiti, Some("sqlite"), false),
        ] {
            let selection = selection(yaml, env);
            assert_eq!(
                graphiti_answers(&selection, true),
                selected,
                "{yaml:?} {env:?}"
            );
            // A binary without the add-on runs the local legs whatever is selected,
            // so the 1.9.2 text is the true one there.
            assert!(!graphiti_answers(&selection, false), "{yaml:?} {env:?}");
        }
    }

    #[test]
    fn only_wiki_write_is_not_read_only() {
        for listing in [OFF, ON, GRAPHITI, GRAPHITI_WITH_WIKI] {
            let list = tool_list(listing);
            let tools = list["tools"].as_array().expect("tools array");
            assert!(!tools.is_empty());
            for tool in tools {
                let name = tool["name"].as_str().expect("tool name");
                assert!(
                    name.starts_with("memory_") || WIKI_TOOLS.contains(&name),
                    "unexpected tool {name}"
                );
                assert_eq!(
                    tool["annotations"]["readOnlyHint"],
                    json!(name != "wiki_write"),
                    "{name}: readOnlyHint"
                );
                assert_eq!(
                    tool["annotations"]["openWorldHint"],
                    json!(false),
                    "{name} must carry openWorldHint=false"
                );
            }
        }
    }

    #[test]
    fn wiki_write_alone_is_marked_destructive() {
        let list = tool_list(ON);
        for tool in list["tools"].as_array().unwrap() {
            let name = tool["name"].as_str().unwrap();
            assert_eq!(
                tool["annotations"]
                    .get("destructiveHint")
                    .and_then(Value::as_bool),
                (name == "wiki_write").then_some(true),
                "{name}"
            );
        }
    }
}
