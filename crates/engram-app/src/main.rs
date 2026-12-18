use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use clap::Parser;
use engram_addons::{AddonKind, GraphAddon};
use engram_config::{Config, ModelProfile, recommended_embedders};
use engram_hybrid::observe;
use engram_hybrid::recall;
use engram_models::OpenAiCompatibleClient;
use engram_vector::{Corpus, VectorStore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    net::SocketAddr,
    os::fd::AsRawFd,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

// The registry's `compiled` flag for the ONNX embed add-on must equal the Cargo
// feature this crate was built with. `embed-onnx` forwards to engram-addons, so
// the two only diverge if someone enables `engram-addons/embed-onnx` directly
// (`--features engram-addons/embed-onnx`); that now fails to compile instead of
// reporting an add-on this build does not contain.
const _: () = assert!(engram_addons::embed::ONNX.compiled == cfg!(feature = "embed-onnx"));

mod addons_cmd;
mod connected;

#[derive(Parser)]
struct Args {
    /// Path to engram.yaml. Resolved via engram-paths when omitted, so this binary
    /// works for any user instead of only the root-owned install it was written on.
    #[arg(long, env = "ENGRAM_CONFIG", global = true)]
    config: Option<PathBuf>,
    #[arg(long, default_value = "127.0.0.1:8787")]
    bind: SocketAddr,
    /// The agent identity this server serves. Required on an install that
    /// defines tenants.
    ///
    /// One identity per process, like the MCP server: an operator wanting to
    /// inspect two tenants runs two instances or uses the CLI. A per-request
    /// tenant parameter would turn a loopback dashboard into a way to read any
    /// identity's memories over HTTP, which is not a trade this endpoint needs
    /// to make.
    #[arg(long, env = "ENGRAM_TENANT")]
    tenant: Option<String>,
    /// Without a subcommand this binary serves, as it always has.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Inspect the add-ons this binary was built with.
    Addons {
        #[command(subcommand)]
        action: AddonsCommand,
    },
}

#[derive(clap::Subcommand)]
enum AddonsCommand {
    /// List every add-on, whether it is built in, and which the config selects.
    List {
        /// One JSON document instead of a table.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone)]
struct AppState {
    config: PathBuf,
    /// The requested tenant NAME, resolved against the config on each request
    /// rather than at startup — the config is reloaded per request, so an
    /// operator adding a `tenants:` block does not have to restart the server to
    /// have it take effect.
    tenant: Option<String>,
    /// The `prometheus` observe add-on's view of the recall telemetry log: a byte offset
    /// and cumulative counters, advanced by each scrape of `/metrics`.
    metrics: Arc<std::sync::Mutex<observe::metrics::Reader>>,
}

#[derive(Serialize)]
struct ModelStatus {
    role: String,
    provider: String,
    endpoint: String,
    configured_model: String,
    expected_dimension: Option<u32>,
    observed_model: Option<String>,
    observed_dimension: Option<usize>,
    index_compatible: Option<bool>,
    /// Whether this provider was actually contacted.
    ///
    /// Without it, a client cannot distinguish "healthy" from "never checked": an
    /// endpoint we decline to probe has no error, and Atlas rendered
    /// `endpoint && !error` as a green badge for a server nothing had spoken to.
    probed: bool,
    error: Option<String>,
}

#[derive(Serialize)]
struct StatusResponse {
    config_version: u32,
    models: Vec<ModelStatus>,
}

#[derive(serde::Deserialize)]
struct RecallQuery {
    q: String,
    slug: Option<String>,
    k: Option<usize>,
}

#[derive(Clone, Deserialize, Serialize)]
struct EditableConfig {
    backend: String,
    graph: GraphEdit,
    llama_cpp: LlamaCppEdit,
    embed: EmbedEdit,
}

#[derive(Clone, Deserialize, Serialize)]
struct LlamaCppEdit {
    url: String,
    model: String,
    /// `serde(default)` plus a lenient number reader: a browser `<input
    /// type="number">` yields a STRING, which used to fail deserialization with a
    /// 422 before any validation ran, so the field the user edited was the one that
    /// broke the save.
    #[serde(deserialize_with = "lenient_u64")]
    timeout_seconds: u64,
}

#[derive(Clone, Deserialize, Serialize)]
struct EmbedEdit {
    provider: String,
    url: String,
    model: String,
    #[serde(deserialize_with = "lenient_u32")]
    dim: u32,
    /// Editable because asymmetric embedding models are unusable without them and
    /// the UI previously had no way to set them.
    #[serde(default)]
    query_prefix: String,
    #[serde(default)]
    document_prefix: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct GraphEdit {
    backend: String,
}

/// Accept `600` or `"600"`. See [`LlamaCppEdit::timeout_seconds`].
fn lenient_u64<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    use serde::de::Error;
    match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Number(number) => number
            .as_u64()
            .ok_or_else(|| D::Error::custom("must be a non-negative whole number")),
        serde_json::Value::String(text) => text
            .trim()
            .parse()
            .map_err(|_| D::Error::custom("must be a whole number")),
        _ => Err(D::Error::custom("must be a number")),
    }
}

fn lenient_u32<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    use serde::de::Error;
    u32::try_from(lenient_u64(deserializer)?).map_err(|_| D::Error::custom("value too large"))
}

#[derive(Deserialize)]
struct EditRequest {
    config: EditableConfig,
}

#[derive(Deserialize)]
struct SaveRequest {
    revision: String,
    config: EditableConfig,
    /// The canonical name of the graph add-on being switched TO. A save that changes
    /// the add-on is refused (400) unless this equals the target; an unchanged
    /// selection needs no confirmation.
    #[serde(default)]
    confirm_graph_switch: Option<String>,
}

/// One graph add-on the editor may offer.
#[derive(Serialize)]
struct GraphAddonOption {
    name: &'static str,
    summary: &'static str,
    /// Whether THIS binary contains it.
    compiled: bool,
    selected: bool,
    /// The Cargo feature `install.sh` rebuilds with; `None` = always built.
    feature: Option<&'static str>,
}

#[derive(Serialize)]
struct EditorResponse {
    path: String,
    revision: String,
    config: serde_json::Value,
    editable: EditableConfig,
    graph_addons: Vec<GraphAddonOption>,
    read_only: bool,
}

/// A change of graph add-on, as the editor reports it.
#[derive(Clone, Debug, PartialEq, Serialize)]
struct GraphSwitch {
    from: String,
    to: String,
}

#[derive(Serialize)]
struct ValidationResponse {
    valid: bool,
    config: EditableConfig,
    requires_reindex: bool,
    /// `null` when the graph add-on is unchanged.
    graph_switch: Option<GraphSwitch>,
    warnings: Vec<String>,
}

#[derive(Serialize)]
struct SaveResponse {
    ok: bool,
    revision: String,
    backup: String,
    requires_reindex: bool,
    restart_required: bool,
    warnings: Vec<String>,
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let config = engram_paths::config_path(args.config);
    // Handled before the token is read: this inspects the build and the config and
    // binds nothing, so it must work on a machine that has never started the server.
    if let Some(Command::Addons {
        action: AddonsCommand::List { json },
    }) = args.command
    {
        use std::io::Write;
        let report = addons_cmd::addons_report(&config);
        let text = if json {
            format!("{}\n", addons_cmd::render_json(&report))
        } else {
            addons_cmd::render_human(&report)
        };
        if let Err(error) = std::io::stdout().write_all(text.as_bytes()) {
            eprintln!("engram-app: could not write the add-ons list: {error}");
            std::process::exit(1);
        }
        return;
    }
    let token = match api_token() {
        Ok(token) => Arc::new(token),
        Err(error) => {
            eprintln!("engram-app: {error}");
            std::process::exit(1);
        }
    };
    let app = Router::new()
        .route("/healthz", get(|| async { StatusCode::NO_CONTENT }))
        .route("/api/v1/status", get(status))
        .route("/api/v1/models/recommended", get(recommended_models))
        .route("/api/v1/index/status", get(index_status))
        .route("/api/v1/config", get(full_config))
        .route("/api/v1/config/editor", get(editor).put(save_editor))
        .route("/api/v1/config/editor/validate", post(validate_editor))
        .route("/api/v1/recall", get(recall_api))
        .route("/metrics", get(metrics))
        .with_state(Arc::new(AppState {
            config,
            tenant: args.tenant,
            metrics: Arc::new(std::sync::Mutex::new(observe::metrics::Reader::new(
                observe::observe_dir(),
            ))),
        }))
        .layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let token = token.clone();
                async move {
                    let header = request
                        .headers()
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok());
                    if request.uri().path() == "/healthz" || authorized(header, &token) {
                        next.run(request).await
                    } else {
                        (StatusCode::UNAUTHORIZED, "missing or wrong bearer token").into_response()
                    }
                }
            },
        ));
    // A bind failure is an operator problem, not a bug: the usual cause is an
    // older copy of this service still holding the port, and `unwrap()` reported
    // it as a panic with a bare `Os { code: 98 }`, which reads like a crash.
    let listener = match tokio::net::TcpListener::bind(args.bind).await {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("engram-app: could not bind {}: {error}", args.bind);
            if error.kind() == std::io::ErrorKind::AddrInUse {
                eprintln!(
                    "engram-app: something is already listening there — check for an \
                     earlier engram-app (ss -ltnp | grep {})",
                    args.bind.port()
                );
            }
            std::process::exit(1);
        }
    };
    if let Err(error) = axum::serve(listener, app).await {
        eprintln!("engram-app: server stopped: {error}");
        std::process::exit(1);
    }
}

async fn recommended_models() -> Json<Vec<engram_config::RecommendedEmbedder>> {
    Json(recommended_embedders())
}

#[derive(Serialize)]
struct IndexStatus {
    enabled: bool,
    /// The vector add-on serving the index (`qdrant`, `sqlite`); the name as written
    /// when it is not one this binary knows.
    vector_addon: String,
    local_enabled: bool,
    collection: String,
    dimension: u32,
    embedding_space: String,
    points: Option<u64>,
    error: Option<String>,
}

async fn index_status(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let config = match Config::load(&state.config) {
        Ok(config) => config,
        Err(error) => return (StatusCode::UNPROCESSABLE_ENTITY, error.to_string()).into_response(),
    };
    // The same resolution `recall_api` uses, so the two endpoints cannot
    // disagree about which identity this server serves. Resolving directly
    // through `Tenant::resolve` here made /index/status refuse on a tenanted
    // install while /recall worked — one process, two answers.
    let tenant = match engram_tenant::resolve_tenant(
        &config,
        state.tenant.as_deref(),
        &engram_paths::resolve_slug(None),
        None,
    ) {
        Ok(tenant) => tenant,
        Err(error) => return (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
    };
    // local_enabled is the documented master switch: with it off there is no index
    // work at all, whatever vector_store says.
    let mut status = IndexStatus {
        enabled: config.local_enabled && config.vector_store.enabled,
        vector_addon: config.vector_selection().raw,
        local_enabled: config.local_enabled,
        collection: tenant.memory_collection().to_string(),
        dimension: config.embed.dim,
        embedding_space: config.embedding_space_id(),
        points: None,
        error: None,
    };
    if status.enabled {
        match VectorStore::connect(&config, &state.config, &tenant, Corpus::Memory) {
            Ok(store) => match store.count(None).await {
                Ok(points) => status.points = Some(points),
                Err(error) => status.error = Some(error.to_string()),
            },
            Err(error) => status.error = Some(error.to_string()),
        }
    }
    (StatusCode::OK, Json(status)).into_response()
}

async fn editor(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let revision = match revision(&state.config) {
        Ok(revision) => revision,
        Err(error) => return (StatusCode::UNPROCESSABLE_ENTITY, error).into_response(),
    };
    match Config::load(&state.config) {
        Ok(config) => (
            StatusCode::OK,
            Json(EditorResponse {
                path: state.config.display().to_string(),
                revision,
                editable: editable(&config),
                graph_addons: graph_addon_options(&state.config),
                config: redacted_file(&state.config).unwrap_or(serde_json::Value::Null),
                read_only: false,
            }),
        )
            .into_response(),
        Err(error) => (StatusCode::UNPROCESSABLE_ENTITY, error.to_string()).into_response(),
    }
}

async fn validate_editor(
    State(state): State<Arc<AppState>>,
    Json(request): Json<EditRequest>,
) -> impl IntoResponse {
    match validate_edit(&state.config, request.config) {
        Ok(validated) => (
            StatusCode::OK,
            Json(ValidationResponse {
                valid: true,
                config: validated.edit,
                requires_reindex: validated.requires_reindex,
                graph_switch: validated.graph.switch,
                warnings: validated.graph.warnings,
            }),
        )
            .into_response(),
        Err(error) => (StatusCode::BAD_REQUEST, error).into_response(),
    }
}

async fn save_editor(
    State(state): State<Arc<AppState>>,
    Json(request): Json<SaveRequest>,
) -> impl IntoResponse {
    // Everything from here to the rename happens under an exclusive lock. The
    // revision check used to sit outside it, so two concurrent saves could both
    // pass the check and the second would silently discard the first.
    let _lock = match ConfigLock::acquire(&state.config) {
        Ok(lock) => lock,
        Err(error) => return (StatusCode::SERVICE_UNAVAILABLE, error).into_response(),
    };
    match revision(&state.config) {
        Ok(current) if current != request.revision => {
            return (
                StatusCode::CONFLICT,
                "configuration changed on disk; reload before saving",
            )
                .into_response();
        }
        Err(error) => return (StatusCode::UNPROCESSABLE_ENTITY, error).into_response(),
        Ok(_) => {}
    }
    // Report WHY a save was rejected. This used to collapse to "invalid
    // configuration", so Save gave no hint where Validate would have explained it.
    let validated = match validate_edit(&state.config, request.config) {
        Ok(result) => result,
        Err(error) => return (StatusCode::BAD_REQUEST, error).into_response(),
    };
    // Checked here, on the server, after the revision check and under the lock: a
    // client that skips the confirmation box cannot switch the graph add-on.
    if let Err(error) = require_confirmation(
        validated.graph.switch.as_ref(),
        request.confirm_graph_switch.as_deref(),
    ) {
        return (StatusCode::BAD_REQUEST, error).into_response();
    }
    match write_edit(&state.config, &validated.edit, validated.graph.write) {
        Ok(backup) => (
            StatusCode::OK,
            Json(SaveResponse {
                ok: true,
                revision: revision(&state.config).unwrap_or_default(),
                backup,
                requires_reindex: validated.requires_reindex,
                restart_required: true,
                warnings: validated.graph.warnings,
            }),
        )
            .into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error).into_response(),
    }
}

fn editable(config: &Config) -> EditableConfig {
    EditableConfig {
        backend: config.backend.clone(),
        llama_cpp: LlamaCppEdit {
            url: config.llama_cpp.url.clone(),
            model: config.llama_cpp.model.clone(),
            timeout_seconds: config.llama_cpp.timeout_seconds,
        },
        embed: EmbedEdit {
            provider: config.embed.provider.clone(),
            url: config.embed.url.clone(),
            model: config.embed.model.clone(),
            dim: config.embed.dim,
            query_prefix: config.embed.query_prefix.clone(),
            document_prefix: config.embed.document_prefix.clone(),
        },
        graph: GraphEdit {
            backend: shown_graph(&config.graph_selection_from(None)),
        },
    }
}

/// The selection as the editor shows it: the canonical add-on name when this binary
/// knows the spelling (`graphiti_compat` shows as `graphiti`), the raw value otherwise.
fn shown_graph(selection: &engram_config::GraphSelection) -> String {
    match &selection.addon {
        Ok(addon) => addon.name().to_string(),
        Err(raw) => raw.clone(),
    }
}

/// The graph add-ons the editor can offer, from the same report `engram-app addons
/// list` prints. `selected` follows the FILE, not `ENGRAM_GRAPH_BACKEND`: the editor
/// edits the file.
fn graph_addon_options(config: &Path) -> Vec<GraphAddonOption> {
    let report = addons_cmd::addons_report_with(config, None);
    report
        .addons
        .iter()
        .filter(|row| row.descriptor.kind == AddonKind::Graph)
        .map(|row| GraphAddonOption {
            name: row.descriptor.name,
            summary: row.descriptor.summary,
            compiled: row.descriptor.compiled,
            selected: row.selected.unwrap_or(false),
            feature: row.descriptor.feature,
        })
        .collect()
}

/// What a request for a graph add-on resolves to, against the config on disk.
#[derive(Debug, PartialEq)]
struct GraphPlan {
    /// `None`: the add-on is unchanged, and no graph key is written.
    switch: Option<GraphSwitch>,
    warnings: Vec<String>,
    write: Option<GraphWrite>,
}

/// Where and what a changed selection is written.
#[derive(Clone, Copy, Debug, PartialEq)]
struct GraphWrite {
    addon: GraphAddon,
    /// `addons.graph` is the key the readers use (non-blank). Otherwise `graph.backend`.
    in_addons: bool,
    /// A non-default `graph.backend` exists beside the live `addons.graph`: it is
    /// rewritten too, in its legacy spelling, so the two keys keep resolving equal.
    rewrite_backend: bool,
}

impl GraphWrite {
    /// The candidate config this write produces, which `Config::validate` then sees:
    /// `graphiti_compat` under `graph.backend`, never `graphiti`.
    fn apply(self, config: &mut Config) {
        if self.in_addons {
            config.addons.graph = Some(self.addon.name().to_string());
            if self.rewrite_backend {
                config.graph.backend = self.addon.graph_backend_value().to_string();
            }
        } else {
            config.graph.backend = self.addon.graph_backend_value().to_string();
        }
    }
}

/// The one rule for a requested graph add-on, shared by validate and save.
///
/// * the same value as the file has, or a spelling that resolves to the same add-on
///   (including an unbuilt or unknown current value): unchanged, nothing is written;
/// * an unknown name, or an add-on this binary lacks that no feature builds (no row is
///   like that today): refused;
/// * an add-on this binary lacks but a feature builds (graphiti or neo4j on a default
///   build): a switch, with a warning that it takes effect after `install.sh` rebuilds;
/// * any other: a switch.
fn plan_graph(current: &Config, requested: &str) -> Result<GraphPlan, String> {
    let requested = requested.trim();
    let selection = current.graph_selection_from(None);
    let unchanged = GraphPlan {
        switch: None,
        warnings: Vec::new(),
        write: None,
    };
    if requested == selection.raw {
        return Ok(unchanged);
    }
    let Some(target) = GraphAddon::parse(requested) else {
        let known: Vec<&str> = GraphAddon::ALL.iter().map(|a| a.name()).collect();
        return Err(format!(
            "unknown graph add-on '{requested}' (known: {})",
            known.join(", ")
        ));
    };
    if selection.addon == Ok(target) {
        return Ok(unchanged);
    }
    let mut warnings = Vec::new();
    if !target.is_compiled() {
        match target.descriptor().feature {
            None => {
                return Err(format!(
                    "graph add-on '{}' is not available in this engram version",
                    target.name()
                ));
            }
            Some(feature) => warnings.push(format!(
                "'{}' is not built into this engram: the change takes effect after install.sh \
                 rebuilds with feature `{feature}`; until then the graph leg is off",
                target.name()
            )),
        }
    }
    let in_addons = current
        .addons
        .graph
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty());
    let write = GraphWrite {
        addon: target,
        in_addons,
        rewrite_backend: in_addons && !matches!(current.graph.backend.trim(), "" | "sqlite"),
    };
    Ok(GraphPlan {
        switch: Some(GraphSwitch {
            from: shown_graph(&selection),
            to: target.name().to_string(),
        }),
        warnings,
        write: Some(write),
    })
}

/// A switch needs `confirm_graph_switch` to name the add-on being switched to.
fn require_confirmation(switch: Option<&GraphSwitch>, confirm: Option<&str>) -> Result<(), String> {
    match switch {
        Some(switch) if confirm.map(str::trim) != Some(switch.to.as_str()) => Err(format!(
            "switching the graph add-on from '{}' to '{}' needs confirmation: \
             send confirm_graph_switch: \"{}\"",
            switch.from, switch.to, switch.to
        )),
        _ => Ok(()),
    }
}

/// A validated edit: the normalised fields, whether the embedding space moved, and
/// what the graph selection does.
struct Validated {
    edit: EditableConfig,
    requires_reindex: bool,
    graph: GraphPlan,
}

fn validate_edit(path: &Path, mut edit: EditableConfig) -> Result<Validated, String> {
    let current = Config::load(path).map_err(|error| error.to_string())?;
    edit.backend = edit.backend.trim().to_string();
    edit.llama_cpp.url = edit.llama_cpp.url.trim_end_matches('/').to_string();
    edit.embed.url = edit.embed.url.trim_end_matches('/').to_string();
    edit.llama_cpp.model = edit.llama_cpp.model.trim().to_string();
    edit.embed.model = edit.embed.model.trim().to_string();
    edit.embed.provider = edit.embed.provider.trim().to_lowercase();
    // Trimmed, not case-folded: an unchanged unknown value is sent back exactly as
    // shown and must still compare equal to the file.
    edit.graph.backend = edit.graph.backend.trim().to_string();
    if !matches!(
        edit.backend.as_str(),
        "ollama" | "claude" | "ccg" | "llama_cpp"
    ) {
        return Err("unsupported backend".into());
    }
    if !matches!(
        edit.embed.provider.as_str(),
        "" | "ollama" | "fastembed" | "llama_cpp" | "openai"
    ) {
        return Err("unsupported embedding provider".into());
    }
    let graph = plan_graph(&current, &edit.graph.backend)?;
    if let Some(switch) = &graph.switch {
        edit.graph.backend = switch.to.clone();
    } else {
        edit.graph.backend = shown_graph(&current.graph_selection_from(None));
    }
    if edit.embed.dim == 0 || edit.llama_cpp.timeout_seconds == 0 {
        return Err("embedding dimension and timeout must be positive".into());
    }
    let mut candidate = Config {
        backend: edit.backend.clone(),
        llama_cpp: engram_config::LlamaCpp {
            url: edit.llama_cpp.url.clone(),
            model: edit.llama_cpp.model.clone(),
            timeout_seconds: edit.llama_cpp.timeout_seconds,
            ..current.llama_cpp.clone()
        },
        embed: engram_config::Embed {
            provider: edit.embed.provider.clone(),
            url: edit.embed.url.clone(),
            model: edit.embed.model.clone(),
            dim: edit.embed.dim,
            query_prefix: edit.embed.query_prefix.clone(),
            document_prefix: edit.embed.document_prefix.clone(),
            ..current.embed.clone()
        },
        ..current.clone()
    };
    if let Some(write) = graph.write {
        write.apply(&mut candidate);
    }
    candidate.validate().map_err(|error| error.to_string())?;
    // Reindex is required whenever the embedding SPACE changes, which is more than
    // the four fields previously compared — a prefix change silently moves every
    // query into a different region of the space.
    let reindex = candidate.embedding_space_id() != current.embedding_space_id();
    Ok(Validated {
        edit,
        requires_reindex: reindex,
        graph,
    })
}

/// A content hash of the config, used for optimistic concurrency.
///
/// This used to swallow read errors into `""`. A client that also sent `""` then
/// passed the equality check, so an unreadable config disabled the protection
/// entirely; it is now an error.
fn revision(path: &Path) -> Result<String, String> {
    fs::read(path)
        .map(|bytes| format!("{:x}", Sha256::digest(bytes))[..16].to_string())
        .map_err(|error| format!("could not read {}: {error}", path.display()))
}

/// An exclusive lock around the read-validate-write sequence.
///
/// `flock(2)` on a persistent sibling lockfile, held by the kernel.
///
/// Two earlier designs were wrong in the same way. `O_EXCL` plus an
/// unlink-if-old stale breaker races with its own cure — A sees an old lock, its
/// owner exits, B creates a fresh one, and A's unlink deletes *B's* lock, putting
/// two writers in the critical section. Adding an owner token and re-reading it
/// before the unlink narrows that window but cannot close it: read-then-unlink is
/// still two syscalls with no atomicity between them, in acquire and in `Drop`
/// alike.
///
/// `flock` has no such window. Ownership lives in the kernel, not in the
/// directory entry, so there is nothing to check-then-act on; the lock is
/// released automatically when the fd closes, including on crash or `SIGKILL`,
/// which removes the need for a staleness heuristic at all. The lockfile is never
/// unlinked, so no process can delete a file another process holds.
#[derive(Debug)]
struct ConfigLock {
    /// Held only for its side effect: closing this file releases the flock,
    /// which is why there is no `Drop` impl and nothing to unlink.
    _file: fs::File,
}

impl ConfigLock {
    /// How long to wait for a concurrent save before reporting contention.
    /// Comfortably longer than a legitimate save (read, validate, fsync, rename).
    const WAIT: Duration = Duration::from_secs(10);
    const POLL: Duration = Duration::from_millis(20);

    fn acquire(config: &Path) -> Result<Self, String> {
        Self::acquire_within(config, Self::WAIT)
    }

    fn acquire_within(config: &Path, wait: Duration) -> Result<Self, String> {
        let path = config.with_extension("yaml.lock");
        // Opened, never removed: the file is just a handle for the kernel lock.
        //
        // Group/other-writable, unlike the config itself. The file holds no
        // content — all the state is the kernel's — so there is nothing to
        // protect, and because it is persistent a restrictive mode outlives
        // whoever created it: once the config changes hands to a service user,
        // that user can own the config and the directory and still not be able to
        // open a lockfile left by the old owner.
        //
        // `OpenOptions::mode` is not enough on its own — it is masked by the
        // process umask, so the usual `0022` turns `0666` into `0644` and the
        // lockout is unchanged. The mode is therefore set explicitly, through the
        // open file descriptor rather than the path: a path-based `chmod` races
        // with anything that replaces the entry between create and chmod, and
        // would then re-permission the wrong file.
        let file = match fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o666)
            .open(&path)
        {
            Ok(file) => {
                // As the creator, failing to widen the mode is a real failure, not
                // a detail to swallow: the lock would be acquired at the very mode
                // this exists to avoid, and the next owner is locked out with no
                // sign of why.
                file.set_permissions(fs::Permissions::from_mode(0o666))
                    .map_err(|error| {
                        format!("could not set the mode on {}: {error}", path.display())
                    })?;
                file
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let file = fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .map_err(|error| {
                        format!(
                            "could not open the config lock {}: {error}. If it was left by \
                         another user, remove it — it carries no state.",
                            path.display()
                        )
                    })?;
                // Migrate a lockfile created before this mode was used. Best
                // effort by necessity — it may belong to another user, in which
                // case we could still open it and the lock works regardless.
                let _ = file.set_permissions(fs::Permissions::from_mode(0o666));
                file
            }
            Err(error) => {
                return Err(format!("could not create {}: {error}", path.display()));
            }
        };
        let deadline = SystemTime::now() + wait;
        loop {
            // SAFETY: a valid fd owned by `file` for the duration of the call.
            let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if locked == 0 {
                return Ok(Self { _file: file });
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::WouldBlock {
                return Err(format!("could not lock configuration: {error}"));
            }
            if SystemTime::now() >= deadline {
                return Err("configuration is locked by another save; try again".into());
            }
            std::thread::sleep(Self::POLL);
        }
    }

    /// Whether the lock is contended, probed through a *separate* open file
    /// description — for tests, which cannot observe a kernel lock on disk.
    ///
    /// `flock` locks are held per open file description, not per process, so this
    /// probe conflicts with a live `ConfigLock` exactly as another process's would.
    /// It is still a weaker claim than a true cross-process test: it demonstrates
    /// the mechanism, not a second `execve`.
    #[cfg(test)]
    fn is_contended(config: &Path) -> Result<bool, String> {
        let path = config.with_extension("yaml.lock");
        let file = fs::File::options()
            .write(true)
            .open(&path)
            .map_err(|error| format!("could not open {}: {error}", path.display()))?;
        // SAFETY: a valid fd owned by `file` for the duration of both calls.
        unsafe {
            if libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 {
                libc::flock(file.as_raw_fd(), libc::LOCK_UN);
                return Ok(false);
            }
        }
        // Only contention means "held"; anything else is a real failure and must
        // not be reported as a healthy lock.
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::WouldBlock {
            Ok(true)
        } else {
            Err(format!("probe failed: {error}"))
        }
    }
}

// Dropping the File closes the fd, which releases the flock. No unlink, so there
// is no way to delete a lock another process is holding.

fn write_edit(
    path: &Path,
    edit: &EditableConfig,
    graph: Option<GraphWrite>,
) -> Result<String, String> {
    let metadata = fs::metadata(path).map_err(|error| error.to_string())?;
    let mode = metadata.permissions().mode();
    let bytes = fs::read(path).map_err(|error| error.to_string())?;
    let mut raw: serde_yaml::Value =
        serde_yaml::from_slice(&bytes).map_err(|error| error.to_string())?;
    let root = raw
        .as_mapping_mut()
        .ok_or("configuration must be a YAML mapping")?;
    root.insert("backend".into(), edit.backend.clone().into());
    // Merge per section, leaving every key we do not model — including the api_key
    // entries, which the edit payload deliberately has no field for — untouched.
    // Except: a key is bound to its endpoint. If the edit moves `url`, the old key
    // is dropped rather than sent to the new host, otherwise anyone who can reach
    // this endpoint could repoint the URL and collect the credential. Set the key
    // for a new endpoint in engram.yaml by hand.
    for (section, values) in [
        ("llama_cpp", serde_yaml::to_value(&edit.llama_cpp)),
        ("embed", serde_yaml::to_value(&edit.embed)),
    ] {
        let section_map = root
            .entry(section.into())
            .or_insert_with(|| serde_yaml::Value::Mapping(Default::default()))
            .as_mapping_mut()
            .ok_or("configuration section must be a mapping")?;
        let values = values.map_err(|error| error.to_string())?;
        let values = values.as_mapping().ok_or("invalid edit")?;
        let url = |map: &serde_yaml::Mapping| {
            map.get("url")
                .and_then(|v| v.as_str())
                .map(|u| u.trim_end_matches('/').to_string())
        };
        if values.contains_key("url") && url(section_map) != url(values) {
            section_map.remove("api_key");
        }
        for (key, value) in values {
            section_map.insert(key.clone(), value.clone());
        }
    }

    // The graph selection is written on a CHANGE only; an unchanged selection touches
    // no graph key, so a box on an unbuilt or legacy-spelt add-on saves its other
    // fields without rewriting how the file names it. A change goes where the config
    // keeps it: `addons.graph` when that key is what the readers use (the canonical
    // name), `graph.backend` otherwise (the legacy spelling, the only one
    // `Config::validate` accepts there). Writing `graph.backend` under a live
    // `addons.graph` would change nothing, because `addons.graph` wins; writing
    // `addons.graph` into a file that never had one would stop v1.9.x and
    // `pre-2.0-local` from seeing the edit. A non-default `graph.backend` beside a
    // live `addons.graph` is rewritten too, so the two keys keep resolving equal.
    if let Some(write) = graph {
        let backend = write.addon.graph_backend_value();
        if write.in_addons {
            root.get_mut("addons")
                .and_then(|addons| addons.as_mapping_mut())
                .ok_or("addons must be a mapping")?
                .insert("graph".into(), write.addon.name().into());
            if write.rewrite_backend {
                root.get_mut("graph")
                    .and_then(|graph| graph.as_mapping_mut())
                    .ok_or("graph must be a mapping")?
                    .insert("backend".into(), backend.into());
            }
        } else {
            root.entry("graph".into())
                .or_insert_with(|| serde_yaml::Value::Mapping(Default::default()))
                .as_mapping_mut()
                .ok_or("configuration section must be a mapping")?
                .insert("backend".into(), backend.into());
        }
    }

    let parent = path.parent().ok_or("configuration path has no parent")?;
    let unique = unique_suffix();
    let backup_dir = parent.join("backups/config");
    fs::create_dir_all(&backup_dir).map_err(|error| error.to_string())?;
    // Unique to the nanosecond and the pid. Second-granularity names collided
    // between concurrent saves, and the Python fallback wrote a different naming
    // scheme into the same directory.
    let backup = backup_dir.join(format!("engram.yaml.{unique}.bak"));
    write_private(&backup, &bytes, mode)?;

    let temp = parent.join(format!(
        "{}.{unique}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    let rendered = serde_yaml::to_string(&raw).map_err(|error| error.to_string())?;
    write_private(&temp, rendered.as_bytes(), mode)?;
    fs::rename(&temp, path).map_err(|error| {
        let _ = fs::remove_file(&temp);
        error.to_string()
    })?;
    // fsync the directory too: without it the rename itself can be lost on a crash,
    // leaving no config where there used to be a valid one.
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(backup.display().to_string())
}

/// Write, preserving the source mode, and fsync before returning.
fn write_private(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .map_err(|error| format!("could not create {}: {error}", path.display()))?;
    file.write_all(bytes).map_err(|error| error.to_string())?;
    file.sync_all().map_err(|error| error.to_string())?;
    // create_new honours the umask, so set the mode explicitly as well.
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|e| e.to_string())
}

fn unique_suffix() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!(
        "{}.{:09}.{}",
        now.as_secs(),
        now.subsec_nanos(),
        std::process::id()
    )
}

/// The whole config file, with secret-looking values masked.
///
/// Atlas shows this under a "Full configuration / Secrets redacted" heading. The
/// typed `Config` is neither: it models about six of the file's twenty-odd
/// sections, and nothing redacted anything on this path. Serving the real file
/// through the shared detector makes both halves of that label true.
fn redacted_file(path: &Path) -> Option<serde_json::Value> {
    let text = fs::read_to_string(path).ok()?;
    let (masked, _) = engram_secrets::redact(&text);
    let value: serde_yaml::Value = serde_yaml::from_str(&masked).ok()?;
    serde_json::to_value(value).ok()
}

async fn full_config(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    // Load first, so an invalid config still reports as invalid rather than being
    // echoed back as if it were fine.
    if let Err(error) = Config::load(&state.config) {
        return (StatusCode::UNPROCESSABLE_ENTITY, error.to_string()).into_response();
    }
    match redacted_file(&state.config) {
        Some(value) => (StatusCode::OK, Json(value)).into_response(),
        None => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "could not read configuration".to_string(),
        )
            .into_response(),
    }
}

async fn status(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let config = match Config::load(&state.config) {
        Ok(config) => config,
        Err(error) => return (StatusCode::UNPROCESSABLE_ENTITY, error.to_string()).into_response(),
    };
    let mut models = Vec::new();
    for profile in config.profiles() {
        models.push(probe(&config, profile).await);
    }
    (
        StatusCode::OK,
        Json(StatusResponse {
            config_version: config.config_version,
            models,
        }),
    )
        .into_response()
}

/// Every route but /healthz reads or rewrites memories and config, so every route
/// needs the shared token. A loopback bind is not a barrier on its own: a web page
/// can DNS-rebind its own name to 127.0.0.1. Same file and format as
/// `bin/engram_api.py`, so either server may be the one that creates it.
fn api_token() -> Result<String, String> {
    let path = std::env::var_os("ENGRAM_API_TOKEN_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| engram_paths::engram_home().join("engram-api.token"));
    if !path.exists() {
        // Written privately, then link()ed into place: a concurrent reader sees a
        // complete token or none, never an empty file.
        let mut bytes = [0u8; 32];
        fs::File::open("/dev/urandom")
            .and_then(|mut urandom| std::io::Read::read_exact(&mut urandom, &mut bytes))
            .map_err(|error| format!("could not read /dev/urandom: {error}"))?;
        let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let temp = path.with_file_name(format!(
            ".engram-api.token.{}.{}",
            std::process::id(),
            unique_suffix()
        ));
        write_private(&temp, format!("{token}\n").as_bytes(), 0o600)?;
        let linked = fs::hard_link(&temp, &path);
        fs::remove_file(&temp).ok();
        if let Err(error) = linked
            && error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(format!("could not create {}: {error}", path.display()));
        }
    }
    let token = fs::read_to_string(&path)
        .map_err(|error| format!("could not read {}: {error}", path.display()))?
        .trim()
        .to_string();
    if token.len() < 32 {
        return Err(format!(
            "{} is too short; delete it and restart to regenerate",
            path.display()
        ));
    }
    Ok(token)
}

/// `Authorization: Bearer <token>`, compared without an early exit.
fn authorized(header: Option<&str>, token: &str) -> bool {
    let Some(supplied) = header.and_then(|value| value.strip_prefix("Bearer ")) else {
        return false;
    };
    supplied.len() == token.len()
        && supplied
            .bytes()
            .zip(token.bytes())
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
}

/// A slug names one directory under `projects/`; anything that could leave it
/// (`..`, a separator) would let `?slug=` search arbitrary markdown on disk.
fn valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug != "."
        && slug != ".."
        && slug
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

async fn recall_api(
    Query(query): Query<RecallQuery>,
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    // A `-root` default made this endpoint search a store that only exists on one
    // machine; resolve it the same way every other entry point does.
    if let Some(slug) = query.slug.as_deref().map(str::trim)
        && !slug.is_empty()
        && !valid_slug(slug)
    {
        return (StatusCode::BAD_REQUEST, "invalid slug").into_response();
    }
    //
    // Derive::Environment, not Cwd: a service's working directory says nothing
    // about which project a request is about.
    let resolved = match engram_tenant::resolve_for_cli(
        &state.config,
        state.tenant.as_deref(),
        query.slug.as_deref(),
        engram_tenant::Derive::Environment,
    ) {
        Ok(resolved) => resolved,
        Err(error) => return (StatusCode::BAD_REQUEST, error).into_response(),
    };
    let started = std::time::Instant::now();
    let recalled = recall(
        &state.config,
        &resolved.tenant,
        &resolved.slug,
        &query.q,
        query.k.unwrap_or(6).clamp(1, 20),
    )
    .await;
    // Telemetry (`addons.observe: [log]`), written after the answer exists.
    let observation = |output| {
        observe::Observation::answered(
            observe::Source::Api,
            resolved.tenant.name(),
            &resolved.slug,
            query.q.chars().count(),
            output,
            started.elapsed().as_millis() as u64,
        )
    };
    match recalled {
        Ok(output) => {
            observe::record(output.trace.log, &observation(Some(&output)));
            (StatusCode::OK, Json(output)).into_response()
        }
        Err(error) => {
            observe::record_error(
                observe::log_enabled(&state.config),
                &observation(None),
                &error,
            );
            (StatusCode::SERVICE_UNAVAILABLE, error.to_string()).into_response()
        }
    }
}

/// `GET /metrics`: the recall telemetry as Prometheus text (the `prometheus` observe
/// add-on). Behind the same bearer token as every other route except `/healthz`: it
/// exposes recall volumes and failure rates for this install, and a scraper sends the
/// token with `authorization: {credentials_file: .../engram-api.token}`. The add-on
/// is read from the config on every request, like the wiki gate: switched off, the
/// route answers 404 and says how to turn it on.
async fn metrics(State(state): State<Arc<AppState>>) -> axum::response::Response {
    let config = match Config::load(&state.config) {
        Ok(config) => config,
        Err(error) => return (StatusCode::UNPROCESSABLE_ENTITY, error.to_string()).into_response(),
    };
    let selection = config.observe_selection();
    if !selection.has(engram_config::ObserveAddon::Prometheus) {
        return (
            StatusCode::NOT_FOUND,
            "the prometheus add-on is off: set `addons: {observe: [log, prometheus]}` in engram.yaml\n",
        )
            .into_response();
    }
    let log_on = selection.has(engram_config::ObserveAddon::Log);
    // Reads the lines appended since the last scrape: blocking file I/O.
    let reader = state.metrics.clone();
    let body = tokio::task::spawn_blocking(move || {
        let mut reader = reader
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        observe::metrics::render(reader.refresh(), log_on)
    })
    .await;
    match body {
        Ok(body) => (
            StatusCode::OK,
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            )],
            body,
        )
            .into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
    }
}

async fn probe(config: &Config, profile: ModelProfile) -> ModelStatus {
    let mut status = ModelStatus {
        role: profile.role.into(),
        provider: profile.provider.clone(),
        endpoint: profile.endpoint.clone(),
        configured_model: profile.model.clone(),
        expected_dimension: profile.expected_dimension,
        observed_model: None,
        observed_dimension: None,
        index_compatible: None,
        probed: false,
        error: None,
    };
    // Only OpenAI-compatible endpoints can be probed with this client. Everything
    // else is reported honestly as unprobed rather than as healthy.
    let openai_compatible = matches!(profile.provider.as_str(), "llama_cpp" | "openai")
        || (profile.role == "embedding" && config.embed_provider() == "llama_cpp");
    if !openai_compatible || profile.endpoint.is_empty() {
        return status;
    }
    status.probed = true;
    let key = if profile.role == "embedding" {
        config.embed.api_key.clone()
    } else {
        config.llama_cpp.api_key.clone()
    };
    match OpenAiCompatibleClient::new(profile.endpoint).map(|client| {
        client
            .with_api_key(key.present())
            .with_timeout(config.embed_timeout_seconds())
    }) {
        Ok(client) if profile.role == "embedding" => match client
            .probe(&profile.model, profile.expected_dimension)
            .await
        {
            Ok(report) => {
                status.observed_model = report.observed_model;
                status.observed_dimension = report.observed_dimension;
                status.index_compatible = report.index_compatible;
            }
            Err(error) => status.error = Some(error.to_string()),
        },
        Ok(client) => match client.models().await {
            Ok(models) => status.observed_model = models.into_iter().next(),
            Err(error) => status.error = Some(error.to_string()),
        },
        Err(error) => status.error = Some(error.to_string()),
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Locking is exclusive between independent opens, released on drop, and
    /// never deletes the lockfile.
    ///
    /// The lockfile is a handle for a kernel lock, not the lock itself. Two
    /// earlier designs tried to encode ownership in the directory entry and raced
    /// on check-then-unlink; there is nothing here to race on. Scope: `flock` is
    /// per open file description, so the probe here conflicts exactly as another
    /// process's would — but this is still an in-process demonstration of the
    /// mechanism, not a cross-process test.
    #[test]
    fn the_config_lock_is_exclusive_between_independent_opens() {
        let dir = std::env::temp_dir().join(format!("engram-lock-{}", unique_suffix()));
        fs::create_dir_all(&dir).unwrap();
        let config = dir.join("engram.yaml");
        fs::write(&config, "embed: {dim: 1024}\n").unwrap();
        let lock_path = config.with_extension("yaml.lock");

        let held = ConfigLock::acquire(&config).unwrap();
        assert!(ConfigLock::is_contended(&config).unwrap());

        // Genuinely group/other-writable, so a later service user can still open
        // the persistent lockfile. `OpenOptions::mode` alone does not achieve
        // this: the usual 0022 umask silently turns 0666 into 0644 and the
        // ownership-change lockout stays exactly as it was.
        let mode = fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o666,
            "lockfile mode is {mode:o}, umask was not overcome"
        );

        // A lockfile left at a restrictive mode by an earlier version is widened
        // on the next acquisition, so an upgraded install does not inherit the
        // lockout permanently.
        drop(held);
        fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600)).unwrap();
        let held = ConfigLock::acquire(&config).unwrap();
        let mode = fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o666,
            "an existing lockfile was not migrated ({mode:o})"
        );

        // A second acquisition does not succeed, waits out its window rather
        // than failing instantly, and gives up rather than hanging. Tested with
        // a short window so CI does not pay the production one.
        let window = Duration::from_millis(200);
        let waited = SystemTime::now();
        let error =
            ConfigLock::acquire_within(&config, window).expect_err("lock was not exclusive");
        let elapsed = waited.elapsed().unwrap();
        assert!(error.contains("locked by another save"), "{error}");
        assert!(elapsed >= window, "gave up early: {elapsed:?}");
        assert!(elapsed < window * 10, "did not give up: {elapsed:?}");
        // ...and the production window is long enough to outlast a real save.
        assert!(ConfigLock::WAIT >= Duration::from_secs(5));

        // Releasing hands it on, and the file survives — nothing unlinks it, so
        // no process can remove a lock another process holds.
        drop(held);
        assert!(lock_path.exists(), "the lockfile must persist");
        assert!(
            !ConfigLock::is_contended(&config).unwrap(),
            "drop must release the lock"
        );
        let next = ConfigLock::acquire(&config).expect("released lock is reusable");
        drop(next);
        let _ = fs::remove_dir_all(&dir);
    }

    fn edit() -> EditableConfig {
        EditableConfig {
            backend: "llama_cpp".into(),
            graph: GraphEdit {
                backend: "sqlite".into(),
            },
            llama_cpp: LlamaCppEdit {
                url: "http://ai/v1".into(),
                model: "qwen".into(),
                timeout_seconds: 600,
            },
            embed: EmbedEdit {
                provider: "llama_cpp".into(),
                url: "http://e/v1".into(),
                model: "bge-m3".into(),
                dim: 1024,
                query_prefix: String::new(),
                document_prefix: String::new(),
            },
        }
    }

    fn scratch(name: &str, body: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("engram-app-test-{name}-{}", unique_suffix()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("engram.yaml");
        fs::write(&path, body).unwrap();
        path
    }

    /// A browser number input sends a string. That used to 422 the whole save.
    #[test]
    fn numeric_editor_fields_accept_strings_from_the_browser() {
        let request: SaveRequest = serde_json::from_str(
            r#"{"revision":"abc","config":{"backend":"llama_cpp",
                "graph":{"backend":"sqlite"},
                "llama_cpp":{"url":"http://ai/v1","model":"q","timeout_seconds":"600"},
                "embed":{"provider":"llama_cpp","url":"http://e/v1","model":"bge-m3","dim":"1024"}}}"#,
        )
        .expect("string numbers must deserialize");
        assert_eq!(request.config.llama_cpp.timeout_seconds, 600);
        assert_eq!(request.config.embed.dim, 1024);

        // and real numbers still work
        let request: EditRequest = serde_json::from_str(
            r#"{"config":{"backend":"llama_cpp","graph":{"backend":"sqlite"},
                "llama_cpp":{"url":"http://ai/v1","model":"q","timeout_seconds":600},
                "embed":{"provider":"llama_cpp","url":"http://e/v1","model":"bge-m3","dim":1024}}}"#,
        )
        .unwrap();
        assert_eq!(request.config.embed.dim, 1024);

        // junk is still rejected, just with a message instead of a silent 422
        assert!(
            serde_json::from_str::<EditRequest>(
                r#"{"config":{"backend":"llama_cpp","graph":{"backend":"sqlite"},
                "llama_cpp":{"url":"http://ai/v1","model":"q","timeout_seconds":"soon"},
                "embed":{"provider":"llama_cpp","url":"http://e/v1","model":"bge-m3","dim":1024}}}"#
            )
            .is_err()
        );
    }

    #[test]
    fn a_prefix_change_requires_a_reindex() {
        let path = scratch(
            "prefix",
            "backend: llama_cpp\nllama_cpp: {url: 'http://ai/v1', model: qwen, timeout_seconds: 600}\nembed: {provider: llama_cpp, url: 'http://e/v1', model: bge-m3, dim: 1024}\n",
        );
        let reindex = validate_edit(&path, edit()).unwrap().requires_reindex;
        assert!(!reindex, "an unchanged embedding space needs no reindex");

        let mut changed = edit();
        changed.embed.query_prefix = "query: ".into();
        let reindex = validate_edit(&path, changed).unwrap().requires_reindex;
        assert!(reindex, "changing a prefix moves every query in the space");

        let mut changed = edit();
        changed.embed.model = "qwen3-embedding-0.6b".into();
        let reindex = validate_edit(&path, changed).unwrap().requires_reindex;
        assert!(
            reindex,
            "a same-dimension model swap still changes the space"
        );
        fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// The save path must leave credentials, comments-adjacent keys and unmodelled
    /// sections alone. The api_key below has no editor field at all; losing it would
    /// silently unauthenticate every model call.
    #[test]
    fn saving_preserves_unmodelled_keys_and_credentials() {
        let path = scratch(
            "preserve",
            "backend: llama_cpp\nlocal_enabled: true\n\
             llama_cpp: {url: 'http://ai/v1', model: qwen, timeout_seconds: 600, api_key: 'sk-keepme'}\n\
             embed: {provider: llama_cpp, url: 'http://e/v1', model: bge-m3, dim: 1024}\n\
             telegram: {bot_token: 'keep-this-too'}\n",
        );
        let mut next = edit();
        next.embed.dim = 768;
        write_edit(&path, &next, None).unwrap();

        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("sk-keepme"), "credential dropped: {saved}");
        assert!(
            saved.contains("keep-this-too"),
            "unmodelled section dropped: {saved}"
        );
        assert!(
            saved.contains("local_enabled"),
            "master switch dropped: {saved}"
        );
        let reloaded = Config::load(&path).unwrap();
        assert_eq!(reloaded.embed.dim, 768, "the edit did not apply");
        assert_eq!(reloaded.llama_cpp.api_key.present(), Some("sk-keepme"));
        fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn moving_an_endpoint_drops_its_credential() {
        let path = scratch(
            "repoint",
            "backend: llama_cpp\n\
             llama_cpp: {url: 'http://ai/v1/', model: qwen, timeout_seconds: 600, api_key: 'sk-llm'}\n\
             embed: {provider: llama_cpp, url: 'http://e/v1', model: bge-m3, dim: 1024, api_key: 'sk-emb'}\n",
        );
        // same endpoints (trailing slash aside): both keys survive
        write_edit(&path, &edit(), None).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(
            saved.contains("sk-llm") && saved.contains("sk-emb"),
            "{saved}"
        );

        let mut next = edit();
        next.llama_cpp.url = "http://attacker.example/v1".into();
        write_edit(&path, &next, None).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(
            !saved.contains("sk-llm"),
            "key followed the new host: {saved}"
        );
        assert!(
            saved.contains("sk-emb"),
            "unmoved endpoint lost its key: {saved}"
        );
        fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn the_token_is_created_private_once_then_reused() {
        let dir = std::env::temp_dir().join(format!("engram-token-{}", unique_suffix()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("engram-api.token");
        // the only test that touches this variable
        unsafe { std::env::set_var("ENGRAM_API_TOKEN_FILE", &path) };
        let first = api_token().unwrap();
        assert_eq!(first.len(), 64);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            api_token().unwrap(),
            first,
            "a second start must reuse the token"
        );
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            1,
            "temp file left behind"
        );
        fs::write(&path, "short\n").unwrap();
        assert!(
            api_token().is_err(),
            "a truncated token must not be accepted"
        );
        unsafe { std::env::remove_var("ENGRAM_API_TOKEN_FILE") };
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn only_the_token_and_store_slugs_get_through() {
        let token = "a".repeat(64);
        assert!(authorized(Some(&format!("Bearer {token}")), &token));
        for bad in [
            None,
            Some(""),
            Some("Bearer "),
            Some("Bearer aaaa"),
            Some("Basic aaaa"),
        ] {
            assert!(!authorized(bad, &token), "{bad:?}");
        }
        let near_miss = format!("Bearer {}b", "a".repeat(63));
        assert!(!authorized(Some(&near_miss), &token));

        assert!(valid_slug("-home-criptobro"));
        for bad in ["..", ".", "../../etc", "a/b", "-home-x/../y", ""] {
            assert!(!valid_slug(bad), "{bad}");
        }
    }

    #[test]
    fn an_unreadable_config_is_an_error_not_an_empty_revision() {
        let missing = std::env::temp_dir().join("engram-app-test-absent/engram.yaml");
        assert!(
            revision(&missing).is_err(),
            "a missing config must not hash to \"\", which any client could match"
        );
    }

    #[test]
    fn the_full_config_view_masks_secrets_across_every_section() {
        let path = scratch(
            "redact",
            "backend: llama_cpp\n\
             llama_cpp: {url: 'http://ai/v1', api_key: 'sk-abcdefghijklmnopqrstuv'}\n\
             telegram: {bot_token: '123456:AAEkjhsdfkjhsdfkjhsdfkjhsdfkjhsdfkjh'}\n",
        );
        let rendered = serde_json::to_string(&redacted_file(&path).unwrap()).unwrap();
        assert!(
            !rendered.contains("sk-abcdefghijklmnopqrstuv"),
            "{rendered}"
        );
        assert!(rendered.contains("backend"), "non-secret keys must survive");
        // and unmodelled sections are present, which the typed view dropped entirely
        assert!(rendered.contains("telegram"), "{rendered}");
        fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn no_subcommand_still_parses_as_the_server() {
        let args = Args::try_parse_from(["engram-app", "--bind", "127.0.0.1:9999"]).unwrap();
        assert!(args.command.is_none());
        assert_eq!(args.bind.port(), 9999);
        // `--config` is global, so it works on either side of the subcommand.
        for argv in [
            ["engram-app", "--config", "/x.yaml", "addons", "list"],
            ["engram-app", "addons", "list", "--config", "/x.yaml"],
        ] {
            let args = Args::try_parse_from(argv).unwrap();
            assert_eq!(args.config.as_deref(), Some(Path::new("/x.yaml")));
            assert!(matches!(
                args.command,
                Some(Command::Addons {
                    action: AddonsCommand::List { json: false }
                })
            ));
        }
    }

    /// The editor shows the selection as the canonical add-on name, saves an
    /// unchanged selection without writing any graph key, and writes a change where
    /// the config keeps it: the canonical name under `addons.graph`, the legacy
    /// spelling under `graph.backend`.
    #[test]
    fn the_editor_reads_and_writes_the_graph_selection_where_the_config_keeps_it() {
        let base = "backend: llama_cpp\n\
                    llama_cpp: {url: 'http://ai/v1', model: qwen, timeout_seconds: 600}\n\
                    embed: {provider: llama_cpp, url: 'http://e/v1', model: bge-m3, dim: 1024}\n";
        let read = |path: &Path| editable(&Config::load(path).unwrap()).graph.backend;
        let yaml = |path: &Path| -> serde_yaml::Value {
            serde_yaml::from_str(&fs::read_to_string(path).unwrap()).unwrap()
        };
        // validate, then write what the plan says, as a confirmed save does
        let save = |path: &Path, to: &str| -> Result<(Validated, String), String> {
            let mut next = edit();
            next.graph.backend = to.into();
            let validated = validate_edit(path, next)?;
            let confirm = validated.graph.switch.as_ref().map(|s| s.to.clone());
            require_confirmation(validated.graph.switch.as_ref(), confirm.as_deref())?;
            let backup = write_edit(path, &validated.edit, validated.graph.write)?;
            Ok((validated, backup))
        };

        // addons.graph in use and unchanged: shown as written, and the save writes
        // no graph key (neither addons.graph nor the graph.backend beside it).
        let path = scratch(
            "editor-addons",
            &format!("{base}addons: {{graph: sqlite}}\ngraph: {{backend: graphiti_compat}}\n"),
        );
        assert_eq!(read(&path), "sqlite", "addons.graph beats graph.backend");
        let (validated, _) = save(&path, "sqlite").unwrap();
        assert!(validated.graph.switch.is_none() && validated.graph.warnings.is_empty());
        let saved = yaml(&path);
        assert_eq!(saved["addons"]["graph"].as_str(), Some("sqlite"));
        assert_eq!(saved["graph"]["backend"].as_str(), Some("graphiti_compat"));
        fs::remove_dir_all(path.parent().unwrap()).ok();

        // addons.graph in use and changed: the canonical name goes there, and the
        // non-default graph.backend beside it is rewritten in its legacy spelling so
        // the two keys keep resolving equal. addons siblings survive.
        let path = scratch(
            "editor-addons-change",
            &format!(
                "{base}addons: {{graph: sqlite, future: 1}}\ngraph: {{backend: graphiti_compat}}\n"
            ),
        );
        let (validated, _) = save(&path, "graphiti_compat").unwrap();
        assert_eq!(
            validated.graph.switch,
            Some(GraphSwitch {
                from: "sqlite".into(),
                to: "graphiti".into()
            })
        );
        assert_eq!(validated.edit.graph.backend, "graphiti");
        let saved = yaml(&path);
        assert_eq!(saved["addons"]["graph"].as_str(), Some("graphiti"));
        assert_eq!(saved["addons"]["future"].as_i64(), Some(1));
        assert_eq!(saved["graph"]["backend"].as_str(), Some("graphiti_compat"));
        let reloaded = Config::load(&path).unwrap();
        assert_eq!(
            reloaded.graph_selection_from(None).addon,
            Ok(GraphAddon::Graphiti)
        );
        // ... and back: both keys follow.
        save(&path, "sqlite").unwrap();
        let saved = yaml(&path);
        assert_eq!(saved["addons"]["graph"].as_str(), Some("sqlite"));
        assert_eq!(saved["graph"]["backend"].as_str(), Some("sqlite"));
        fs::remove_dir_all(path.parent().unwrap()).ok();

        // A default (or absent) graph.backend beside addons.graph is left alone, and
        // graph.backend is never created.
        let path = scratch(
            "editor-addons-only",
            &format!("{base}addons: {{graph: sqlite}}\n"),
        );
        save(&path, "graphiti").unwrap();
        let saved = yaml(&path);
        assert_eq!(saved["addons"]["graph"].as_str(), Some("graphiti"));
        assert!(saved.get("graph").is_none(), "{saved:?}");
        fs::remove_dir_all(path.parent().unwrap()).ok();

        // Only graph.backend, unchanged: nothing is written under graph, and no
        // addons block appears.
        let path = scratch(
            "editor-legacy",
            &format!("{base}graph: {{backend: sqlite}}\n"),
        );
        assert_eq!(read(&path), "sqlite");
        save(&path, "sqlite").unwrap();
        let saved = yaml(&path);
        assert_eq!(saved["graph"]["backend"].as_str(), Some("sqlite"));
        assert!(saved.get("addons").is_none(), "{saved:?}");
        // Changed: the LEGACY spelling goes under graph.backend, never `graphiti`,
        // and still no addons block.
        save(&path, "graphiti").unwrap();
        let saved = yaml(&path);
        assert_eq!(saved["graph"]["backend"].as_str(), Some("graphiti_compat"));
        assert!(saved.get("addons").is_none(), "{saved:?}");
        assert_eq!(read(&path), "graphiti");
        fs::remove_dir_all(path.parent().unwrap()).ok();

        // No graph keys at all: unchanged writes none; a change creates graph.backend
        // (the key in use) and never addons.graph.
        let path = scratch("editor-none", base);
        assert_eq!(read(&path), "sqlite");
        save(&path, "sqlite").unwrap();
        let saved = yaml(&path);
        assert!(
            saved.get("graph").is_none() && saved.get("addons").is_none(),
            "{saved:?}"
        );
        save(&path, "graphiti").unwrap();
        let saved = yaml(&path);
        assert_eq!(saved["graph"]["backend"].as_str(), Some("graphiti_compat"));
        assert!(saved.get("addons").is_none());
        fs::remove_dir_all(path.parent().unwrap()).ok();

        // A blank addons.graph is not in use (the readers skip it), so a change goes
        // to graph.backend and the other keys under addons: survive.
        let path = scratch(
            "editor-blank",
            &format!("{base}addons: {{graph: '  ', future: 1}}\ngraph: {{backend: sqlite}}\n"),
        );
        save(&path, "graphiti").unwrap();
        let saved = yaml(&path);
        assert_eq!(saved["graph"]["backend"].as_str(), Some("graphiti_compat"));
        assert_eq!(saved["addons"]["future"].as_i64(), Some(1));
        assert_eq!(saved["addons"]["graph"].as_str(), Some("  "));
        fs::remove_dir_all(path.parent().unwrap()).ok();

        // The legacy spelling is shown as the canonical name, and sending either
        // spelling back is unchanged: accepted, nothing graph-related is written.
        let path = scratch(
            "editor-native",
            &format!("{base}graph: {{backend: native}}\n"),
        );
        assert_eq!(read(&path), "neo4j");
        for same in ["neo4j", "native"] {
            let (validated, _) = save(&path, same).unwrap();
            assert!(validated.graph.switch.is_none(), "{same}");
            assert_eq!(validated.edit.graph.backend, "neo4j");
            assert_eq!(yaml(&path)["graph"]["backend"].as_str(), Some("native"));
        }
        // Unchanged does not need the add-on to be built: the other fields save.
        let mut next = edit();
        next.graph.backend = read(&path);
        next.embed.dim = 768;
        let validated = validate_edit(&path, next).unwrap();
        write_edit(&path, &validated.edit, validated.graph.write).unwrap();
        let saved = yaml(&path);
        assert_eq!(saved["embed"]["dim"].as_i64(), Some(768));
        assert_eq!(saved["graph"]["backend"].as_str(), Some("native"));
        fs::remove_dir_all(path.parent().unwrap()).ok();

        // An unchanged legacy graphiti_compat shows as `graphiti` and saves quietly.
        let path = scratch(
            "editor-compat",
            &format!("{base}graph: {{backend: graphiti_compat}}\n"),
        );
        assert_eq!(read(&path), "graphiti");
        for same in ["graphiti", "graphiti_compat"] {
            let (validated, _) = save(&path, same).unwrap();
            assert!(validated.graph.switch.is_none() && validated.graph.warnings.is_empty());
            assert_eq!(
                yaml(&path)["graph"]["backend"].as_str(),
                Some("graphiti_compat")
            );
        }
        fs::remove_dir_all(path.parent().unwrap()).ok();

        // An unknown value already in the file (under addons.graph) is unchanged when
        // sent back exactly; any other spelling of it is an unknown target.
        let path = scratch(
            "editor-unknown",
            &format!("{base}addons: {{graph: Weird}}\n"),
        );
        assert_eq!(read(&path), "Weird");
        assert!(save(&path, "Weird").unwrap().0.graph.switch.is_none());
        for other in ["weird", ""] {
            let error = save(&path, other).err().expect(other);
            assert!(error.contains("unknown graph add-on"), "{other}: {error}");
        }
        fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// What `Config::validate` accepts under `graph.backend` is a closed set, so the
    /// candidate a switch is validated as must carry the legacy spelling there.
    #[test]
    fn a_switch_is_validated_as_the_config_it_would_write() {
        let path = scratch(
            "editor-candidate",
            "backend: llama_cpp\n\
             llama_cpp: {url: 'http://ai/v1', model: qwen, timeout_seconds: 600}\n\
             embed: {provider: llama_cpp, url: 'http://e/v1', model: bge-m3, dim: 1024}\n\
             graph: {backend: sqlite}\n",
        );
        let current = Config::load(&path).unwrap();
        let plan = plan_graph(&current, "graphiti").unwrap();
        let mut candidate = current.clone();
        plan.write.unwrap().apply(&mut candidate);
        assert_eq!(candidate.graph.backend, "graphiti_compat");
        candidate.validate().expect("graphiti_compat is accepted");
        fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// A switch needs `confirm_graph_switch` to name the TARGET; an unchanged
    /// selection needs none. This is the server-side half of the confirmation box.
    #[test]
    fn a_graph_switch_needs_the_confirmation_naming_the_target() {
        let switch = GraphSwitch {
            from: "sqlite".into(),
            to: "graphiti".into(),
        };
        assert!(require_confirmation(None, None).is_ok());
        assert!(require_confirmation(None, Some("graphiti")).is_ok());
        for wrong in [
            None,
            Some(""),
            Some("sqlite"),
            Some("graphiti_compat"),
            Some("Graphiti"),
        ] {
            let error = require_confirmation(Some(&switch), wrong).unwrap_err();
            assert!(error.contains("needs confirmation"), "{error}");
        }
        assert!(require_confirmation(Some(&switch), Some("graphiti")).is_ok());
        assert!(require_confirmation(Some(&switch), Some(" graphiti ")).is_ok());

        // the field is optional on the wire
        let request: SaveRequest = serde_json::from_str(
            r#"{"revision":"abc","config":{"backend":"llama_cpp","graph":{"backend":"sqlite"},
                "llama_cpp":{"url":"http://ai/v1","model":"q","timeout_seconds":600},
                "embed":{"provider":"llama_cpp","url":"http://e/v1","model":"bge-m3","dim":1024}}}"#,
        )
        .unwrap();
        assert_eq!(request.confirm_graph_switch, None);
        let request: SaveRequest = serde_json::from_str(
            r#"{"revision":"abc","confirm_graph_switch":"graphiti","config":{"backend":"llama_cpp",
                "graph":{"backend":"graphiti"},
                "llama_cpp":{"url":"http://ai/v1","model":"q","timeout_seconds":600},
                "embed":{"provider":"llama_cpp","url":"http://e/v1","model":"bge-m3","dim":1024}}}"#,
        )
        .unwrap();
        assert_eq!(request.confirm_graph_switch.as_deref(), Some("graphiti"));
    }

    /// Switching to an add-on whose code is in the tree but not in this binary is the
    /// upgrade path (`install.sh` rebuilds with the feature the selected row names):
    /// accepted, with a warning.
    #[cfg(not(feature = "graphiti"))]
    #[test]
    fn an_unbuilt_add_on_with_a_feature_is_accepted_with_a_warning() {
        let path = scratch(
            "editor-unbuilt",
            "backend: llama_cpp\n\
             llama_cpp: {url: 'http://ai/v1', model: qwen, timeout_seconds: 600}\n\
             embed: {provider: llama_cpp, url: 'http://e/v1', model: bge-m3, dim: 1024}\n",
        );
        let mut next = edit();
        next.graph.backend = "graphiti".into();
        let validated = validate_edit(&path, next).unwrap();
        assert_eq!(validated.graph.warnings.len(), 1);
        let warning = &validated.graph.warnings[0];
        assert!(
            warning.contains("install.sh") && warning.contains("feature `graphiti`"),
            "{warning}"
        );
        assert!(validated.graph.switch.is_some());
        fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[cfg(feature = "graphiti")]
    #[test]
    fn a_built_add_on_is_accepted_without_a_warning() {
        let path = scratch(
            "editor-built",
            "backend: llama_cpp\n\
             llama_cpp: {url: 'http://ai/v1', model: qwen, timeout_seconds: 600}\n\
             embed: {provider: llama_cpp, url: 'http://e/v1', model: bge-m3, dim: 1024}\n",
        );
        let mut next = edit();
        next.graph.backend = "graphiti".into();
        let validated = validate_edit(&path, next).unwrap();
        assert!(validated.graph.warnings.is_empty());
        assert!(validated.graph.switch.is_some());
        fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// Neo4j is a switch like any other add-on (with the rebuild warning when this
    /// binary lacks it), under either spelling; an unknown name is refused.
    #[test]
    fn neo4j_is_a_switch_and_an_unknown_name_is_refused() {
        let path = scratch(
            "editor-refused",
            "backend: llama_cpp\n\
             llama_cpp: {url: 'http://ai/v1', model: qwen, timeout_seconds: 600}\n\
             embed: {provider: llama_cpp, url: 'http://e/v1', model: bge-m3, dim: 1024}\n",
        );
        for target in ["neo4j", "native"] {
            let mut next = edit();
            next.graph.backend = target.into();
            let validated = validate_edit(&path, next).expect(target);
            assert_eq!(validated.graph.switch.as_ref().unwrap().to, "neo4j");
            let warned = validated
                .graph
                .warnings
                .iter()
                .any(|warning| warning.contains("feature `neo4j`"));
            assert_eq!(warned, !cfg!(feature = "neo4j"), "{target}");
        }
        for target in ["nonsense", "Graphiti", "SQLITE"] {
            let mut next = edit();
            next.graph.backend = target.into();
            let error = validate_edit(&path, next).err().expect(target);
            assert!(error.contains("unknown graph add-on"), "{target}: {error}");
        }
        fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// The editor offers the graph rows from the registry; `selected` follows the
    /// file, and the rows carry what the frontend needs to label an unbuilt one.
    #[test]
    fn the_editor_offers_the_graph_rows_from_the_registry() {
        let path = scratch(
            "editor-options",
            "backend: llama_cpp\n\
             llama_cpp: {url: 'http://ai/v1', model: qwen, timeout_seconds: 600}\n\
             embed: {provider: llama_cpp, url: 'http://e/v1', model: bge-m3, dim: 1024}\n\
             graph: {backend: graphiti_compat}\n",
        );
        let rows = graph_addon_options(&path);
        let names: Vec<&str> = rows.iter().map(|row| row.name).collect();
        assert_eq!(names, ["sqlite", "neo4j", "graphiti"], "graph rows only");
        let selected: Vec<&str> = rows.iter().filter(|r| r.selected).map(|r| r.name).collect();
        assert_eq!(selected, ["graphiti"]);
        let row = |name: &str| rows.iter().find(|r| r.name == name).unwrap();
        assert!(row("sqlite").compiled && row("sqlite").feature.is_none());
        assert_eq!(row("neo4j").feature, Some("neo4j"));
        assert_eq!(row("neo4j").compiled, cfg!(feature = "neo4j"));
        assert_eq!(row("graphiti").feature, Some("graphiti"));
        assert_eq!(row("graphiti").compiled, cfg!(feature = "graphiti"));
        let json = serde_json::to_value(row("graphiti")).unwrap();
        for key in ["name", "summary", "compiled", "selected", "feature"] {
            assert!(json.get(key).is_some(), "{key}");
        }
        fs::remove_dir_all(path.parent().unwrap()).ok();
    }
}
