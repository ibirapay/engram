//! Read the knowledge graph for the Python side (Atlas, the API, the TUI): one JSON
//! document on stdout, whichever graph add-on the install selects.
//!
//! The caller names the stores (`--slug`, repeatable); this binary never derives a
//! store or a tenant from the working directory, `HOME`, the pin or the environment.
//! Each slug resolves to the tenant that owns it, so a call may span several tenants.
//! `--tenant` is only a cross-check, and it is a flag with no environment binding: this
//! is the one tool whose callers ask about several tenants at once, and an inherited
//! `ENGRAM_TENANT` would turn every other tenant's slug into a `foreign_slug`.
//!
//! The document's `contract` is `GRAPH_CONTRACT_VERSION`, the graph kind's out-of-process
//! contract. Additive keys do not bump it. Any bump must update
//! `tests/fixtures/graph_query_docs.json`.
//!
//! Exit codes (a non-zero exit still prints a document with `ok: false` and an
//! `error`, and repeats the message on stderr):
//!
//! * 0: every row answered.
//! * 2: the invocation is unusable (`usage`, `config`, `tenant`).
//! * 3: the selected add-on cannot answer (`addon_unavailable`, `unsupported`).
//! * 4: the document is complete but at least one row failed (`unowned_store`,
//!   `foreign_slug`, `invalid_slug`, `backend`, `timeout`, `contract`).
//! * 1: anything else.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use engram_addons::graph::GRAPH_CONTRACT_VERSION;
use engram_config::{Config, GraphSelection};
use engram_graph::{
    Capability, EvidenceState, FileEvidence, GraphAddon, GraphClient, GraphError, GraphStats,
    Neighbor, SyncedFile,
};
use engram_tenant::{GraphScope, TenantError, resolve_tenant};
use serde::Serialize;
use serde_json::{Map, Value};

const TOOL: &str = "engram-graph-query";

/// The most edges `neighbors` returns, whatever `--limit` asks for.
const MAX_NEIGHBORS: usize = 500;

/// Error kinds. The first three are invocation errors (exit 2), the next two are the
/// add-on's (exit 3), the rest are per-row (exit 4).
mod kind {
    pub const USAGE: &str = "usage";
    pub const CONFIG: &str = "config";
    pub const TENANT: &str = "tenant";
    pub const ADDON_UNAVAILABLE: &str = "addon_unavailable";
    pub const UNSUPPORTED: &str = "unsupported";
    pub const UNOWNED_STORE: &str = "unowned_store";
    pub const FOREIGN_SLUG: &str = "foreign_slug";
    pub const INVALID_SLUG: &str = "invalid_slug";
    pub const BACKEND: &str = "backend";
    pub const TIMEOUT: &str = "timeout";
    pub const CONTRACT: &str = "contract";
}

#[derive(Parser)]
#[command(name = "engram-graph-query", version)]
struct Args {
    /// Resolved by engram-paths when omitted, so this is not pinned to one host.
    #[arg(long, env = "ENGRAM_CONFIG", global = true)]
    config: Option<PathBuf>,
    /// Budget for the whole invocation, in milliseconds.
    #[arg(long, global = true, default_value_t = 10_000)]
    timeout_ms: u64,
    #[command(subcommand)]
    verb: Verb,
}

#[derive(clap::Args)]
struct ScopeArgs {
    /// A memory store to ask about; repeat for several. Every engram slug starts with
    /// '-', so `--slug=-root` is the safe spelling and `--slug -root` is accepted too.
    #[arg(long = "slug", required = true, allow_hyphen_values = true)]
    slugs: Vec<String>,
    /// Cross-check only: a slug owned by another tenant is a `foreign_slug` row. Flag
    /// only, deliberately not bound to ENGRAM_TENANT (see the module docs).
    #[arg(long)]
    tenant: Option<String>,
}

#[derive(Subcommand)]
enum Verb {
    /// Episode, entity and fact counts.
    Stats(ScopeArgs),
    /// Live relationships of one entity.
    Neighbors {
        #[command(flatten)]
        scope: ScopeArgs,
        #[arg(long, allow_hyphen_values = true)]
        entity: String,
        /// Clamped to 500.
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// The files the writer has fully committed.
    SyncedFiles(ScopeArgs),
    /// How far each file got into the graph, and the entities it holds.
    Evidence(ScopeArgs),
}

impl Verb {
    fn name(&self) -> &'static str {
        match self {
            Verb::Stats(_) => "stats",
            Verb::Neighbors { .. } => "neighbors",
            Verb::SyncedFiles(_) => "synced-files",
            Verb::Evidence(_) => "evidence",
        }
    }

    fn scope(&self) -> &ScopeArgs {
        match self {
            Verb::Stats(scope) | Verb::SyncedFiles(scope) | Verb::Evidence(scope) => scope,
            Verb::Neighbors { scope, .. } => scope,
        }
    }

    /// The capability the selected add-on must declare for this verb.
    fn capability(&self) -> Capability {
        match self {
            Verb::Stats(_) => Capability::Stats,
            Verb::Neighbors { .. } => Capability::Neighbors,
            Verb::SyncedFiles(_) => Capability::WriterStatus,
            Verb::Evidence(_) => Capability::Evidence,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct ErrorBody {
    kind: &'static str,
    message: String,
}

impl ErrorBody {
    fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    fn backend(message: impl Into<String>) -> Self {
        Self::new(kind::BACKEND, message)
    }

    fn from_graph(error: GraphError) -> Self {
        match &error {
            GraphError::ContractMismatch { .. } => Self::new(kind::CONTRACT, error.to_string()),
            GraphError::Request(request) if request.is_timeout() => {
                Self::new(kind::TIMEOUT, error.to_string())
            }
            _ => Self::backend(error.to_string()),
        }
    }
}

/// The one document this tool prints.
#[derive(Debug, Serialize)]
struct Document {
    contract: u32,
    tool: &'static str,
    verb: Option<&'static str>,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    addon: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    granularity: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rows: Option<Vec<Row>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    totals: Option<GraphStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<ErrorBody>,
}

impl Document {
    /// A document that answers nothing: the invocation or the add-on refused.
    fn refused(verb: Option<&'static str>, addon: Option<String>, error: ErrorBody) -> Self {
        Self {
            contract: GRAPH_CONTRACT_VERSION,
            tool: TOOL,
            verb,
            ok: false,
            addon,
            granularity: None,
            rows: None,
            totals: None,
            error: Some(error),
        }
    }
}

/// One store's answer. `body` carries the verb's own keys (`stats`, `edges`, `files`).
#[derive(Clone, Debug, Serialize)]
struct Row {
    slug: String,
    tenant: Option<String>,
    group: Option<String>,
    ok: bool,
    #[serde(flatten)]
    body: Map<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<ErrorBody>,
}

/// A store whose owner resolved.
#[derive(Debug)]
struct Owned {
    /// `None` is the legacy tenant (no `tenants:` block).
    tenant: Option<String>,
    scope: GraphScope,
}

/// One `--slug` as asked, with what became of it.
#[derive(Debug)]
struct Target {
    slug: String,
    owner: Result<Owned, ErrorBody>,
}

/// What the backend is asked, per distinct key: a tenant when the add-on scopes by
/// tenant and the verb reads counts or edges, a store otherwise.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Key {
    group: String,
    slug: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Granularity {
    Tenant,
    Slug,
}

impl Granularity {
    fn name(self) -> &'static str {
        match self {
            Granularity::Tenant => "tenant",
            Granularity::Slug => "slug",
        }
    }
}

/// Where the answers come from.
enum Source {
    /// Nothing to read: a SQLite install before its first sync (no `graph.db`), or no
    /// owned store to ask about. Every owned row answers empty and nothing is created.
    Empty,
    Client(Box<GraphClient>),
    /// The add-on could not be opened; every owned row carries this message.
    Unreachable(String),
}

/// What one backend call returned, before it becomes a row.
#[derive(Clone, Debug)]
enum Payload {
    Stats(GraphStats),
    Edges(Vec<Neighbor>),
    Files(Vec<SyncedFile>),
    Evidence(Vec<EvidenceFile>),
}

/// One file of an `evidence` row: the graph's evidence merged with the writer's.
#[derive(Clone, Debug, Serialize)]
struct EvidenceFile {
    file: String,
    state: EvidenceState,
    entities: Vec<String>,
    synced_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_sha256: Option<String>,
}

impl Payload {
    fn empty(verb: &Verb) -> Self {
        match verb {
            Verb::Stats(_) => Payload::Stats(GraphStats::default()),
            Verb::Neighbors { .. } => Payload::Edges(Vec::new()),
            Verb::SyncedFiles(_) => Payload::Files(Vec::new()),
            Verb::Evidence(_) => Payload::Evidence(Vec::new()),
        }
    }

    fn into_body(self, entity: Option<&str>) -> Map<String, Value> {
        fn json<T: Serialize>(value: &T) -> Value {
            serde_json::to_value(value).unwrap_or(Value::Null)
        }
        let mut body = Map::new();
        match self {
            Payload::Stats(stats) => {
                body.insert("stats".into(), json(&stats));
            }
            Payload::Edges(edges) => {
                body.insert("entity".into(), Value::String(entity.unwrap_or("").into()));
                body.insert("edges".into(), json(&edges));
            }
            Payload::Files(files) => {
                body.insert("files".into(), json(&files));
            }
            Payload::Evidence(files) => {
                body.insert("files".into(), json(&files));
            }
        }
        body
    }
}

/// The invocation's time budget. Every backend call gets what is left of it.
struct Clock {
    deadline: Instant,
    budget_ms: u128,
}

impl Clock {
    fn start(budget: Duration) -> Self {
        Self {
            deadline: Instant::now() + budget,
            budget_ms: budget.as_millis(),
        }
    }

    fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    fn expired(&self) -> ErrorBody {
        ErrorBody::new(
            kind::TIMEOUT,
            format!(
                "the graph did not answer within the {} ms budget",
                self.budget_ms
            ),
        )
    }

    /// Run `call` for at most what is left of the budget. A call that finds the budget
    /// already spent is not started. SQLite calls are synchronous, so the budget cannot
    /// interrupt one that is running; its 5 s busy timeout and the caller's subprocess
    /// timeout bound it instead.
    async fn within<T>(&self, call: impl Future<Output = T>) -> Result<T, ErrorBody> {
        let left = self.remaining();
        if left.is_zero() {
            return Err(self.expired());
        }
        tokio::time::timeout(left, call)
            .await
            .map_err(|_| self.expired())
    }

    async fn graph<T>(
        &self,
        call: impl Future<Output = Result<T, GraphError>>,
    ) -> Result<T, ErrorBody> {
        self.within(call).await?.map_err(ErrorBody::from_graph)
    }
}

/// Resolve every `--slug` to the tenant that owns it.
///
/// `Err` is an invocation error (the named tenant does not exist, or none is
/// configured); a slug that cannot be served is that row's own error.
fn scopes_for(
    config: &Config,
    tenant: Option<&str>,
    slugs: &[String],
) -> Result<Vec<Target>, ErrorBody> {
    let named = tenant.map(str::trim).filter(|name| !name.is_empty());
    if let Some(named) = named {
        engram_tenant::Tenant::resolve(config, Some(named))
            .map_err(|error| ErrorBody::new(kind::TENANT, error.to_string()))?;
    }
    let mut targets = Vec::with_capacity(slugs.len());
    for raw in slugs {
        let slug = raw.trim();
        let owner = if !engram_paths::is_store_component(slug) {
            Err(ErrorBody::new(
                kind::INVALID_SLUG,
                TenantError::InvalidSlug {
                    slug: slug.to_string(),
                }
                .to_string(),
            ))
        } else {
            match resolve_tenant(config, named, slug, Some(slug)).and_then(|resolved| {
                let scope = resolved.graph_scope(slug)?;
                Ok((resolved.name().map(str::to_string), scope))
            }) {
                Ok((tenant, scope)) => Ok(Owned { tenant, scope }),
                Err(error @ TenantError::UnownedStore { .. }) => {
                    Err(ErrorBody::new(kind::UNOWNED_STORE, error.to_string()))
                }
                Err(error @ TenantError::ForeignSlug { .. }) => {
                    Err(ErrorBody::new(kind::FOREIGN_SLUG, error.to_string()))
                }
                Err(error @ TenantError::InvalidSlug { .. }) => {
                    Err(ErrorBody::new(kind::INVALID_SLUG, error.to_string()))
                }
                Err(other) => return Err(ErrorBody::new(kind::TENANT, other.to_string())),
            }
        };
        targets.push(Target {
            slug: slug.to_string(),
            owner,
        });
    }
    Ok(targets)
}

/// The selected add-on, or why it cannot answer this verb. Checked once, before any
/// row: capabilities are static per add-on.
fn gate(selection: &GraphSelection, capability: Capability) -> Result<GraphAddon, ErrorBody> {
    if let Some(hint) = engram_graph::selection_refusal(selection) {
        return Err(ErrorBody::new(kind::ADDON_UNAVAILABLE, hint));
    }
    let addon = match &selection.addon {
        Ok(addon) => *addon,
        Err(raw) => {
            return Err(ErrorBody::new(
                kind::ADDON_UNAVAILABLE,
                format!("unknown graph add-on '{raw}'"),
            ));
        }
    };
    if !addon.supports(capability) {
        return Err(ErrorBody::new(
            kind::UNSUPPORTED,
            GraphError::Unsupported {
                addon: addon.name(),
                capability: capability.name(),
            }
            .to_string(),
        ));
    }
    Ok(addon)
}

fn granularity_of(addon: GraphAddon, verb: &Verb) -> Granularity {
    match verb {
        Verb::Stats(_) | Verb::Neighbors { .. } if !addon.supports(Capability::ScopeSlug) => {
            Granularity::Tenant
        }
        _ => Granularity::Slug,
    }
}

fn key_of(owned: &Owned, granularity: Granularity) -> Key {
    Key {
        group: owned.scope.tenant().to_string(),
        slug: match granularity {
            Granularity::Tenant => None,
            Granularity::Slug => Some(owned.scope.slug().to_string()),
        },
    }
}

/// Merge the graph's evidence with the writer's own record of each file.
fn merge_evidence(
    evidence: Vec<FileEvidence>,
    synced: Option<Vec<SyncedFile>>,
) -> Vec<EvidenceFile> {
    let synced: HashMap<String, SyncedFile> = synced
        .unwrap_or_default()
        .into_iter()
        .map(|file| (file.file.clone(), file))
        .collect();
    evidence
        .into_iter()
        .map(|item| {
            let writer = synced.get(&item.file);
            EvidenceFile {
                synced_at: writer.and_then(|file| file.synced_at),
                content_sha256: writer.and_then(|file| file.content_sha256.clone()),
                file: item.file,
                state: item.state,
                entities: item.entities,
            }
        })
        .collect()
}

fn sorted(mut files: Vec<SyncedFile>) -> Vec<SyncedFile> {
    files.sort_by(|a, b| a.file.cmp(&b.file));
    files
}

/// Ask the backend once per distinct key. Rows not reached before the budget ran out
/// come back as `timeout`.
async fn ask(
    client: &GraphClient,
    verb: &Verb,
    scopes: &[(Key, GraphScope)],
    clock: &Clock,
) -> Vec<(Key, Result<Payload, ErrorBody>)> {
    let mut answers = Vec::with_capacity(scopes.len());
    match verb {
        Verb::Stats(_) => {
            for (key, scope) in scopes {
                let answer = clock.graph(client.stats(scope)).await.map(Payload::Stats);
                answers.push((key.clone(), answer));
            }
        }
        Verb::Neighbors { entity, limit, .. } => {
            let limit = (*limit).min(MAX_NEIGHBORS);
            for (key, scope) in scopes {
                let answer = clock
                    .graph(client.neighbors(scope, entity, limit))
                    .await
                    .map(Payload::Edges);
                answers.push((key.clone(), answer));
            }
        }
        Verb::SyncedFiles(_) => {
            for (key, scope) in scopes {
                let answer = clock
                    .graph(client.synced_files(scope))
                    .await
                    .map(|files| Payload::Files(sorted(files)));
                answers.push((key.clone(), answer));
            }
        }
        Verb::Evidence(_) => {
            let asked: Vec<GraphScope> = scopes.iter().map(|(_, scope)| scope.clone()).collect();
            // One batch for every store: Graphiti sends one statement pair per tenant.
            match clock.within(client.evidence(&asked)).await {
                Err(error) => {
                    for (key, _) in scopes {
                        answers.push((key.clone(), Err(error.clone())));
                    }
                }
                Ok(batch) => {
                    let mut batch = batch.into_iter();
                    for (key, scope) in scopes {
                        let evidence = match batch.next() {
                            Some(result) => result.map_err(ErrorBody::from_graph),
                            None => Err(ErrorBody::backend(
                                "the graph answered fewer stores than were asked for",
                            )),
                        };
                        let answer = match evidence {
                            Err(error) => Err(error),
                            Ok(evidence) if client.supports(Capability::WriterStatus) => {
                                clock.graph(client.synced_files(scope)).await.map(|synced| {
                                    Payload::Evidence(merge_evidence(evidence, Some(synced)))
                                })
                            }
                            Ok(evidence) => Ok(Payload::Evidence(merge_evidence(evidence, None))),
                        };
                        answers.push((key.clone(), answer));
                    }
                }
            }
        }
    }
    answers
}

/// Build the document for `verb` over `targets`.
async fn answer(
    source: &Source,
    addon: GraphAddon,
    verb: &Verb,
    targets: Vec<Target>,
    budget: Duration,
) -> Document {
    let clock = Clock::start(budget);
    let granularity = granularity_of(addon, verb);

    // Distinct keys in first-seen order: a tenant-granular add-on is asked once per
    // tenant however many of its stores were named.
    let mut scopes: Vec<(Key, GraphScope)> = Vec::new();
    let mut seen: HashSet<Key> = HashSet::new();
    for target in &targets {
        if let Ok(owned) = &target.owner {
            let key = key_of(owned, granularity);
            if seen.insert(key.clone()) {
                scopes.push((key, owned.scope.clone()));
            }
        }
    }

    let answers: HashMap<Key, Result<Payload, ErrorBody>> = match source {
        Source::Empty => scopes
            .iter()
            .map(|(key, _)| (key.clone(), Ok(Payload::empty(verb))))
            .collect(),
        Source::Unreachable(message) => scopes
            .iter()
            .map(|(key, _)| (key.clone(), Err(ErrorBody::backend(message.clone()))))
            .collect(),
        Source::Client(client) => ask(client, verb, &scopes, &clock)
            .await
            .into_iter()
            .collect(),
    };

    // `totals` sums distinct scopes: per tenant when the add-on counts per tenant, per
    // store otherwise. Only rows that answered are in it.
    let mut totals = GraphStats::default();
    for (key, _) in &scopes {
        if let Some(Ok(Payload::Stats(stats))) = answers.get(key) {
            totals.episodes += stats.episodes;
            totals.entities += stats.entities;
            totals.facts += stats.facts;
        }
    }

    let entity = match verb {
        Verb::Neighbors { entity, .. } => Some(entity.as_str()),
        _ => None,
    };
    let rows: Vec<Row> = targets
        .into_iter()
        .map(|target| match target.owner {
            Err(error) => Row {
                slug: target.slug,
                tenant: None,
                group: None,
                ok: false,
                body: Map::new(),
                error: Some(error),
            },
            Ok(owned) => {
                let group = Some(owned.scope.tenant().to_string());
                let result = answers
                    .get(&key_of(&owned, granularity))
                    .cloned()
                    .unwrap_or_else(|| Err(ErrorBody::backend("the graph gave no answer")));
                match result {
                    Ok(payload) => Row {
                        slug: target.slug,
                        tenant: owned.tenant,
                        group,
                        ok: true,
                        body: payload.into_body(entity),
                        error: None,
                    },
                    Err(error) => Row {
                        slug: target.slug,
                        tenant: owned.tenant,
                        group,
                        ok: false,
                        body: Map::new(),
                        error: Some(error),
                    },
                }
            }
        })
        .collect();

    let failed: Vec<&Row> = rows.iter().filter(|row| !row.ok).collect();
    let error = failed.first().and_then(|first| {
        first.error.as_ref().map(|error| {
            ErrorBody::new(
                error.kind,
                format!(
                    "{} of {} rows failed; first, {}: {}",
                    failed.len(),
                    rows.len(),
                    first.slug,
                    error.message
                ),
            )
        })
    });
    Document {
        contract: GRAPH_CONTRACT_VERSION,
        tool: TOOL,
        verb: Some(verb.name()),
        ok: failed.is_empty(),
        addon: Some(addon.name().to_string()),
        granularity: Some(granularity.name()),
        rows: Some(rows),
        totals: matches!(verb, Verb::Stats(_)).then_some(totals),
        error,
    }
}

fn exit_code(doc: &Document) -> u8 {
    match &doc.error {
        None if doc.ok => 0,
        None => 1,
        Some(error) => match error.kind {
            kind::USAGE | kind::CONFIG | kind::TENANT => 2,
            kind::ADDON_UNAVAILABLE | kind::UNSUPPORTED => 3,
            kind::UNOWNED_STORE
            | kind::FOREIGN_SLUG
            | kind::INVALID_SLUG
            | kind::BACKEND
            | kind::TIMEOUT
            | kind::CONTRACT => 4,
            _ => 1,
        },
    }
}

/// Open what `selection` names, or say why every owned row will carry an error.
fn connect(
    selection: &GraphSelection,
    addon: GraphAddon,
    config: &Config,
    config_path: &std::path::Path,
    any_owned: bool,
) -> Source {
    if !any_owned {
        return Source::Empty;
    }
    // A SQLite install before its first sync has no graph.db. Opening it would create
    // the directory and the file, so a read-only tool answers empty instead.
    if addon == GraphAddon::Sqlite && !engram_paths::graph_db_path(config_path).exists() {
        return Source::Empty;
    }
    match GraphClient::connect_selected(selection, config, config_path) {
        Ok(client) => Source::Client(Box::new(client)),
        Err(error) => Source::Unreachable(error.to_string()),
    }
}

async fn run(args: &Args) -> Document {
    let started = Instant::now();
    let verb = &args.verb;
    let name = Some(verb.name());
    if let Verb::Neighbors { entity, .. } = verb
        && entity.trim().is_empty()
    {
        return Document::refused(
            name,
            None,
            ErrorBody::new(kind::USAGE, "--entity must not be empty"),
        );
    }
    let config_path = engram_paths::config_path(args.config.clone());
    let config = match Config::load(&config_path) {
        Ok(config) => config,
        Err(error) => {
            return Document::refused(
                name,
                None,
                ErrorBody::new(
                    kind::CONFIG,
                    format!("cannot load {}: {error}", config_path.display()),
                ),
            );
        }
    };
    let selection = config.graph_selection();
    let scope_args = verb.scope();
    let targets = match scopes_for(&config, scope_args.tenant.as_deref(), &scope_args.slugs) {
        Ok(targets) => targets,
        Err(error) => return Document::refused(name, None, error),
    };
    let addon = match gate(&selection, verb.capability()) {
        Ok(addon) => addon,
        Err(error) => {
            let named = selection
                .addon
                .as_ref()
                .map(|addon| addon.name().to_string())
                .unwrap_or_else(|raw| raw.clone());
            return Document::refused(name, Some(named), error);
        }
    };
    let any_owned = targets.iter().any(|target| target.owner.is_ok());
    let source = connect(&selection, addon, &config, &config_path, any_owned);
    let budget = Duration::from_millis(args.timeout_ms).saturating_sub(started.elapsed());
    answer(&source, addon, verb, targets, budget).await
}

fn emit(doc: &Document) -> ExitCode {
    match serde_json::to_string(doc) {
        Ok(text) => println!("{text}"),
        Err(error) => {
            eprintln!("{TOOL}: cannot serialise the document: {error}");
            return ExitCode::from(1);
        }
    }
    if let Some(error) = &doc.error {
        eprintln!("{TOOL}: {}", error.message);
    }
    ExitCode::from(exit_code(doc))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args = match Args::try_parse() {
        Ok(args) => args,
        // --help and --version print and exit 0 themselves.
        Err(error) if !error.use_stderr() => error.exit(),
        Err(error) => {
            let message = error.to_string();
            return emit(&Document::refused(
                None,
                None,
                ErrorBody::new(kind::USAGE, message.trim()),
            ));
        }
    };
    emit(&run(&args).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// A unique temp directory, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "engram-graph-query-{tag}-{}-{nanos}",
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

    const TENANTS: &str = "tenants:\n  \
         homelab:\n    slugs: ['-root', '-srv-a']\n    vault: /vaults/homelab\n  \
         bbhost:\n    slugs: ['-srv-b']\n    vault: /vaults/bbhost\n";

    fn config(yaml: &str) -> Config {
        let dir = TempDir::new("config");
        let path = dir.0.join("engram.yaml");
        std::fs::write(&path, real_vaults(yaml)).unwrap();
        Config::load(&path).unwrap()
    }

    /// `yaml` with every `vault: /v...` path moved under a per-process temp dir that
    /// exists: a tenant's vault must be an existing directory, and the fixtures' `/vaults/*`
    /// exist only on hosts that happen to have them.
    fn real_vaults(yaml: &str) -> String {
        let root = std::env::temp_dir().join(format!("engram-gq-vaults-{}", std::process::id()));
        let mut out = String::new();
        for line in yaml.lines() {
            match line.split_once("vault: ") {
                Some((head, path)) if path.starts_with("/v") => {
                    let real = root.join(path.trim_start_matches('/'));
                    std::fs::create_dir_all(&real).unwrap();
                    out += &format!("{head}vault: {}\n", real.display());
                }
                _ => out += &format!("{line}\n"),
            }
        }
        out
    }

    fn slugs(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    fn parse(argv: &[&str]) -> Args {
        let mut full = vec!["engram-graph-query"];
        full.extend_from_slice(argv);
        Args::try_parse_from(full).unwrap_or_else(|error| panic!("{error}"))
    }

    /// A SQLite graph with homelab/-root (one synced file, one markerless),
    /// homelab/-srv-a (one synced) and bbhost/-srv-b (one synced).
    async fn sqlite_client(dir: &TempDir) -> Result<GraphClient, GraphError> {
        let client = GraphClient::open(&dir.0.join("graph.db"))?;
        let triple = |subject: &str, object: &str| engram_graph::NativeTriple {
            subject: subject.into(),
            relation: "hosts".into(),
            object: object.into(),
            confidence: 0.95,
            temporal: "current".into(),
        };
        for (tenant, slug, file, synced) in [
            ("homelab", "-root", "a.md", true),
            ("homelab", "-root", "b.md", false),
            ("homelab", "-srv-a", "c.md", true),
            ("bbhost", "-srv-b", "d.md", true),
        ] {
            let scope = GraphScope::unchecked(tenant, slug);
            client
                .upsert_native_memory(&scope, file, "n", "", "corpo", 1)
                .await?;
            client
                .replace_native_triples(&scope, file, &[triple("Traefik", file)])
                .await?;
            if synced {
                client
                    .mark_native_memory_current(&scope, file, "sha", "space")
                    .await?;
            }
        }
        Ok(client)
    }

    async fn run_verb(
        source: &Source,
        addon: GraphAddon,
        config: &Config,
        argv: &[&str],
    ) -> Document {
        let args = parse(argv);
        let scope = args.verb.scope();
        let targets = scopes_for(config, scope.tenant.as_deref(), &scope.slugs)
            .unwrap_or_else(|error| panic!("{error:?}"));
        answer(source, addon, &args.verb, targets, Duration::from_secs(5)).await
    }

    fn fixture() -> Value {
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/graph_query_docs.json"
        ))
        .unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn golden(name: &str) -> Value {
        fixture()["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["name"] == name)
            .unwrap_or_else(|| panic!("no fixture case '{name}'"))["document"]
            .clone()
    }

    fn as_json(doc: &Document) -> Value {
        serde_json::to_value(doc).unwrap()
    }

    fn rows(doc: &Document) -> &[Row] {
        doc.rows.as_deref().expect("a document with rows")
    }

    #[test]
    fn the_slug_flag_takes_hyphenated_values_in_both_spellings() {
        for argv in [
            &["stats", "--slug", "-root", "--slug", "-srv-a"][..],
            &["stats", "--slug=-root", "--slug=-srv-a", "--tenant="][..],
        ] {
            let args = parse(argv);
            assert_eq!(args.verb.scope().slugs, slugs(&["-root", "-srv-a"]));
        }
        // The global flags may come after the verb.
        let args = parse(&["stats", "--slug=-root", "--timeout-ms", "250"]);
        assert_eq!(args.timeout_ms, 250);
        assert!(Args::try_parse_from(["engram-graph-query", "stats"]).is_err());
    }

    /// An owned slug's (tenant, group), or the kind of its refusal.
    type Outcome = Result<(Option<String>, String), &'static str>;

    #[test]
    fn scope_follows_the_slug_owner_and_refusals_are_row_errors() {
        let config = config(TENANTS);
        let targets = scopes_for(
            &config,
            None,
            &slugs(&["-root", "-srv-b", "-nobody", "a/b", "  -srv-a "]),
        )
        .unwrap();
        let outcome: Vec<(String, Outcome)> = targets
            .iter()
            .map(|target| {
                (
                    target.slug.clone(),
                    match &target.owner {
                        Ok(owned) => Ok((owned.tenant.clone(), owned.scope.tenant().to_string())),
                        Err(error) => Err(error.kind),
                    },
                )
            })
            .collect();
        assert_eq!(
            outcome,
            vec![
                (
                    "-root".into(),
                    Ok((Some("homelab".into()), "homelab".into()))
                ),
                (
                    "-srv-b".into(),
                    Ok((Some("bbhost".into()), "bbhost".into()))
                ),
                ("-nobody".into(), Err(kind::UNOWNED_STORE)),
                ("a/b".into(), Err(kind::INVALID_SLUG)),
                (
                    "-srv-a".into(),
                    Ok((Some("homelab".into()), "homelab".into()))
                ),
            ]
        );

        // --tenant is a cross-check: another tenant's slug is foreign, an unowned one
        // stays unowned.
        let targets = scopes_for(&config, Some("homelab"), &slugs(&["-root", "-srv-b"])).unwrap();
        assert!(targets[0].owner.is_ok());
        assert_eq!(
            targets[1].owner.as_ref().err().unwrap().kind,
            kind::FOREIGN_SLUG
        );
    }

    #[test]
    fn an_unknown_tenant_is_an_invocation_error() {
        let config = config(TENANTS);
        let error =
            scopes_for(&config, Some("nobody"), &slugs(&["-root"])).expect_err("unknown tenant");
        assert_eq!(error.kind, kind::TENANT);
        let doc = Document::refused(Some("stats"), None, error);
        assert_eq!(exit_code(&doc), 2);
        // A tenant on an install with none configured is the same mistake.
        let untenanted = self::config("backend: ollama\n");
        let error = scopes_for(&untenanted, Some("homelab"), &slugs(&["-root"]))
            .expect_err("no tenants configured");
        assert_eq!(error.kind, kind::TENANT);
    }

    #[test]
    fn an_untenanted_install_owns_every_slug_under_the_legacy_group() {
        let config = config("backend: ollama\n");
        let targets = scopes_for(&config, None, &slugs(&["-anything"])).unwrap();
        let owned = targets[0].owner.as_ref().expect("legacy owns it");
        assert_eq!(owned.tenant, None);
        assert_eq!(owned.scope.tenant(), "canonical");
    }

    #[tokio::test]
    async fn sqlite_stats_are_per_store_and_the_totals_sum_the_distinct_stores() -> TestResult {
        let dir = TempDir::new("stats");
        let source = Source::Client(Box::new(sqlite_client(&dir).await?));
        let config = config(TENANTS);
        let doc = run_verb(
            &source,
            GraphAddon::Sqlite,
            &config,
            &[
                "stats",
                "--slug=-root",
                "--slug=-srv-a",
                "--slug=-srv-b",
                "--slug=-root",
                "--slug=-nobody",
            ],
        )
        .await;
        assert_eq!(doc.granularity, Some("slug"));
        assert!(!doc.ok);
        assert_eq!(exit_code(&doc), 4);
        let counts: Vec<Option<i64>> = rows(&doc)
            .iter()
            .map(|row| {
                row.body
                    .get("stats")
                    .map(|stats| stats["episodes"].as_i64().unwrap())
            })
            .collect();
        assert_eq!(counts, [Some(2), Some(1), Some(1), Some(2), None]);
        // -root counted once although named twice: 2 + 1 + 1 episodes.
        assert_eq!(doc.totals.map(|totals| totals.episodes), Some(4));
        let last = rows(&doc).last().unwrap();
        assert_eq!(last.error.as_ref().unwrap().kind, kind::UNOWNED_STORE);
        assert_eq!((last.tenant.clone(), last.group.clone()), (None, None));
        // The top-level error repeats the first failed row's kind.
        assert_eq!(doc.error.as_ref().unwrap().kind, kind::UNOWNED_STORE);
        Ok(())
    }

    #[tokio::test]
    async fn the_other_verbs_answer_per_store_in_the_request_order() -> TestResult {
        let dir = TempDir::new("verbs");
        let source = Source::Client(Box::new(sqlite_client(&dir).await?));
        let config = config(TENANTS);

        let doc = run_verb(
            &source,
            GraphAddon::Sqlite,
            &config,
            &[
                "neighbors",
                "--slug=-srv-b",
                "--slug=-root",
                "--entity",
                "traefik",
            ],
        )
        .await;
        assert!(doc.ok);
        let edges: Vec<usize> = rows(&doc)
            .iter()
            .map(|row| row.body["edges"].as_array().unwrap().len())
            .collect();
        assert_eq!(edges, [1, 2]);
        assert_eq!(rows(&doc)[0].body["entity"], "traefik");

        let doc = run_verb(
            &source,
            GraphAddon::Sqlite,
            &config,
            &["synced-files", "--slug=-root", "--slug=-srv-a"],
        )
        .await;
        let files: Vec<Vec<&str>> = rows(&doc)
            .iter()
            .map(|row| {
                row.body["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|file| file["file"].as_str().unwrap())
                    .collect()
            })
            .collect();
        assert_eq!(files, [vec!["a.md"], vec!["c.md"]]);

        let doc = run_verb(
            &source,
            GraphAddon::Sqlite,
            &config,
            &["evidence", "--slug=-root"],
        )
        .await;
        let files = rows(&doc)[0].body["files"].as_array().unwrap();
        assert_eq!(files[0]["file"], "a.md");
        assert_eq!(files[0]["state"], "indexed");
        assert_eq!(files[0]["entities"], serde_json::json!(["Traefik", "a.md"]));
        assert!(files[0]["synced_at"].is_i64());
        assert_eq!(files[1]["state"], "partial");
        assert!(files[1]["synced_at"].is_null());
        Ok(())
    }

    #[tokio::test]
    async fn an_empty_source_answers_zeros_and_lists() {
        let config = config(TENANTS);
        let doc = run_verb(
            &Source::Empty,
            GraphAddon::Sqlite,
            &config,
            &["stats", "--slug=-root", "--slug=-srv-b"],
        )
        .await;
        assert!(doc.ok);
        assert_eq!(doc.totals, Some(GraphStats::default()));
        for verb in ["synced-files", "evidence"] {
            let doc = run_verb(
                &Source::Empty,
                GraphAddon::Sqlite,
                &config,
                &[verb, "--slug=-root"],
            )
            .await;
            assert!(doc.ok);
            assert_eq!(rows(&doc)[0].body["files"], serde_json::json!([]));
        }
    }

    #[tokio::test]
    async fn a_spent_budget_gives_timeout_rows_without_calling_the_backend() -> TestResult {
        let dir = TempDir::new("budget");
        let source = Source::Client(Box::new(sqlite_client(&dir).await?));
        let config = config(TENANTS);
        for verb in ["stats", "synced-files", "evidence"] {
            let args = parse(&[verb, "--slug=-root", "--slug=-srv-b"]);
            let scope = args.verb.scope();
            let targets = scopes_for(&config, None, &scope.slugs).unwrap();
            let doc = answer(
                &source,
                GraphAddon::Sqlite,
                &args.verb,
                targets,
                Duration::ZERO,
            )
            .await;
            assert!(!doc.ok, "{verb}");
            assert!(
                rows(&doc)
                    .iter()
                    .all(|row| row.error.as_ref().is_some_and(|e| e.kind == kind::TIMEOUT)),
                "{verb}"
            );
            assert_eq!(exit_code(&doc), 4);
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_unreachable_backend_fails_every_owned_row_as_backend() {
        let config = config(TENANTS);
        let doc = run_verb(
            &Source::Unreachable("no Neo4j password".into()),
            GraphAddon::Sqlite,
            &config,
            &["stats", "--slug=-root", "--slug=-nobody"],
        )
        .await;
        let kinds: Vec<&str> = rows(&doc)
            .iter()
            .map(|row| row.error.as_ref().unwrap().kind)
            .collect();
        assert_eq!(kinds, [kind::BACKEND, kind::UNOWNED_STORE]);
        assert_eq!(rows(&doc)[0].group.as_deref(), Some("homelab"));
        assert_eq!(exit_code(&doc), 4);
    }

    #[test]
    fn exit_codes_follow_the_error_kind() {
        let refused = |kind| Document::refused(None, None, ErrorBody::new(kind, "x"));
        for (kind, code) in [
            (kind::USAGE, 2),
            (kind::CONFIG, 2),
            (kind::TENANT, 2),
            (kind::ADDON_UNAVAILABLE, 3),
            (kind::UNSUPPORTED, 3),
            (kind::UNOWNED_STORE, 4),
            (kind::FOREIGN_SLUG, 4),
            (kind::INVALID_SLUG, 4),
            (kind::BACKEND, 4),
            (kind::TIMEOUT, 4),
            (kind::CONTRACT, 4),
            ("something_else", 1),
        ] {
            assert_eq!(exit_code(&refused(kind)), code, "{kind}");
        }
        let mut ok = Document::refused(None, None, ErrorBody::new(kind::USAGE, "x"));
        ok.ok = true;
        ok.error = None;
        assert_eq!(exit_code(&ok), 0);
        ok.ok = false;
        assert_eq!(exit_code(&ok), 1);
    }

    #[test]
    fn the_capability_gate_refuses_an_add_on_that_cannot_answer() {
        let selection = |yaml: &str| config(yaml).graph_selection_from(None);
        // neo4j without its feature: the registry row is empty and not compiled. With
        // it, neo4j declares every verb's capability, as sqlite does.
        for yaml in ["addons: {graph: neo4j}\n", "graph: {backend: native}\n"] {
            let answer = gate(&selection(yaml), Capability::Stats);
            if cfg!(feature = "neo4j") {
                assert!(answer.is_ok(), "{yaml}");
            } else {
                let error = answer.expect_err("neo4j is not built");
                assert_eq!(error.kind, kind::ADDON_UNAVAILABLE);
                // The legacy spelling keeps the 1.5.0 text, which names no add-on.
                assert!(
                    error.message.contains("neo4j")
                        || error.message.contains("graph.backend: native"),
                    "{}",
                    error.message
                );
            }
        }
        // sqlite declares every verb's capability.
        for capability in [
            Capability::Stats,
            Capability::Neighbors,
            Capability::WriterStatus,
            Capability::Evidence,
        ] {
            assert_eq!(
                gate(&selection("backend: ollama\n"), capability).ok(),
                Some(GraphAddon::Sqlite)
            );
        }
        let unsupported = Document::refused(
            Some("stats"),
            Some("sqlite".into()),
            ErrorBody::new(kind::UNSUPPORTED, "x"),
        );
        assert_eq!(exit_code(&unsupported), 3);
    }

    /// Without the feature a Graphiti selection is refused with the existing
    /// not-built hint, for every verb.
    #[cfg(not(feature = "graphiti"))]
    #[test]
    fn a_graphiti_selection_without_the_feature_exits_3() {
        let selection = config("addons: {graph: graphiti}\n").graph_selection_from(None);
        for verb in [
            Capability::Stats,
            Capability::Neighbors,
            Capability::WriterStatus,
            Capability::Evidence,
        ] {
            let error = gate(&selection, verb).expect_err("not built");
            assert_eq!(error.kind, kind::ADDON_UNAVAILABLE);
            assert!(error.message.contains("graphiti"), "{}", error.message);
            let doc = Document::refused(Some("stats"), Some("graphiti".into()), error);
            assert_eq!(exit_code(&doc), 3);
        }
    }

    /// The documents the fixture marks `runner: unit`, built from the same inputs.
    #[tokio::test]
    async fn the_error_documents_equal_the_golden_fixture() -> TestResult {
        let config = config(TENANTS);
        assert_eq!(
            fixture()["contract"],
            u64::from(GRAPH_CONTRACT_VERSION),
            "a bump of GRAPH_CONTRACT_VERSION must update tests/fixtures/graph_query_docs.json"
        );

        let usage = Document::refused(
            None,
            None,
            ErrorBody::new(
                kind::USAGE,
                "error: the following required arguments were not provided:\n  --slug <SLUGS>\n\n\
                 Usage: engram-graph-query stats --slug <SLUGS>",
            ),
        );
        assert_eq!(as_json(&usage), golden("usage error"));
        assert_eq!(exit_code(&usage), 2);

        let unsupported = Document::refused(
            Some("evidence"),
            Some("neo4j".into()),
            ErrorBody::new(
                kind::UNSUPPORTED,
                GraphError::Unsupported {
                    addon: "neo4j",
                    capability: Capability::Evidence.name(),
                }
                .to_string(),
            ),
        );
        assert_eq!(as_json(&unsupported), golden("verb unsupported"));
        assert_eq!(exit_code(&unsupported), 3);

        let backend = run_verb(
            &Source::Unreachable(
                "no Neo4j password (set NEO4J_PASSWORD or <graph dir>/.env)".into(),
            ),
            GraphAddon::Graphiti,
            &config,
            &["stats", "--slug=-root", "--slug=-srv-b"],
        )
        .await;
        assert_eq!(as_json(&backend), golden("backend rows"));
        assert_eq!(exit_code(&backend), 4);

        let dir = TempDir::new("timeout");
        let source = Source::Client(Box::new(sqlite_client(&dir).await?));
        let args = parse(&["synced-files", "--slug=-root"]);
        let targets = scopes_for(&config, None, &args.verb.scope().slugs).unwrap();
        let timeout = answer(
            &source,
            GraphAddon::Sqlite,
            &args.verb,
            targets,
            Duration::ZERO,
        )
        .await;
        assert_eq!(as_json(&timeout), golden("timeout row"));
        assert_eq!(exit_code(&timeout), 4);

        // No backend this tool reads answers with another contract today (the check
        // belongs to out-of-process add-ons), so the row is built from the mapping.
        let mismatch = ErrorBody::from_graph(GraphError::ContractMismatch {
            addon: "graphiti",
            expected: 1,
            found: "2".into(),
        });
        let first = format!("1 of 1 rows failed; first, -root: {}", mismatch.message);
        let contract = Document {
            contract: GRAPH_CONTRACT_VERSION,
            tool: TOOL,
            verb: Some("evidence"),
            ok: false,
            addon: Some("graphiti".into()),
            granularity: Some("slug"),
            rows: Some(vec![Row {
                slug: "-root".into(),
                tenant: Some("homelab".into()),
                group: Some("homelab".into()),
                ok: false,
                body: Map::new(),
                error: Some(mismatch.clone()),
            }]),
            totals: None,
            error: Some(ErrorBody::new(mismatch.kind, first)),
        };
        assert_eq!(as_json(&contract), golden("contract row"));
        assert_eq!(exit_code(&contract), 4);
        Ok(())
    }

    #[test]
    fn the_document_serialises_with_the_contract_and_no_empty_keys() {
        let doc = Document::refused(
            Some("stats"),
            None,
            ErrorBody::new(kind::CONFIG, "cannot load"),
        );
        assert_eq!(
            serde_json::to_value(&doc).unwrap(),
            serde_json::json!({
                "contract": GRAPH_CONTRACT_VERSION, "tool": "engram-graph-query",
                "verb": "stats", "ok": false,
                "error": {"kind": "config", "message": "cannot load"}
            })
        );
        let usage = Document::refused(None, None, ErrorBody::new(kind::USAGE, "x"));
        assert!(serde_json::to_value(&usage).unwrap()["verb"].is_null());
    }

    /// Graphiti documents: the fake Cypher endpoint, the writer state on disk and the
    /// golden fixture.
    #[cfg(feature = "graphiti")]
    mod graphiti {
        use std::sync::{Arc, Mutex};

        use axum::extract::State;
        use axum::http::StatusCode;
        use axum::routing::post;
        use axum::{Json, Router};
        use engram_graph::graphiti::GraphitiGraph;
        use engram_graph::neo4j::CypherHttp;

        use super::*;

        type Seen = Arc<Mutex<Vec<(String, Value)>>>;

        /// A fake Neo4j transaction endpoint answering by statement after `delay`.
        async fn fake(delay: Duration) -> (CypherHttp, Seen) {
            #[derive(Clone)]
            struct Fake {
                seen: Seen,
                delay: Duration,
            }
            fn data(rows: Value) -> Value {
                let data: Vec<Value> = rows
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|row| serde_json::json!({"row": row, "meta": []}))
                    .collect();
                serde_json::json!({"results": [{"columns": [], "data": data}], "errors": []})
            }
            async fn handle(
                State(fake): State<Fake>,
                Json(body): Json<Value>,
            ) -> (StatusCode, Json<Value>) {
                let statement = body["statements"][0]["statement"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                let parameters = body["statements"][0]["parameters"].clone();
                fake.seen
                    .lock()
                    .unwrap()
                    .push((statement.clone(), parameters.clone()));
                tokio::time::sleep(fake.delay).await;
                let tenant = parameters["tenant"].as_str().unwrap_or_default();
                let reply = if statement.contains("RETURN eps AS episodes") {
                    match tenant {
                        "homelab" => data(serde_json::json!([[3, 7, 5]])),
                        _ => data(serde_json::json!([[1, 2, 1]])),
                    }
                } else if statement.contains("RETURN r.name AS rel") {
                    data(serde_json::json!([[
                        "hosts",
                        "gateway",
                        "Traefik hosts gateway"
                    ]]))
                } else if statement.contains("RETURN e.uuid AS uuid") {
                    // ep-2 is in the writer state but not in the group.
                    data(serde_json::json!([["ep-1"], ["ep-3"]]))
                } else if statement.contains("RETURN a.name AS a") {
                    data(serde_json::json!([
                        ["Traefik", "gateway", ["ep-1"]],
                        ["Unbound", "Traefik", ["ep-3", "ep-1"]]
                    ]))
                } else {
                    data(serde_json::json!([]))
                };
                (StatusCode::OK, Json(reply))
            }
            let seen: Seen = Arc::default();
            let app = Router::new()
                .route("/db/neo4j/tx/commit", post(handle))
                .with_state(Fake {
                    seen: seen.clone(),
                    delay,
                });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!(
                "http://{}/db/neo4j/tx/commit",
                listener.local_addr().unwrap()
            );
            tokio::spawn(async move { axum::serve(listener, app).await });
            let cypher =
                CypherHttp::new(url, "u".into(), "p".into(), Some(Duration::from_secs(30)))
                    .unwrap();
            (cypher, seen)
        }

        /// Writer state: homelab's `-root` (ep-1, ep-2) and `-srv-a` (ep-3), bbhost's
        /// `-srv-b` (nothing inserted yet).
        fn state(dir: &TempDir) -> PathBuf {
            let state = dir.0.join("state");
            for (slug, insert, sync) in [
                (
                    "-root",
                    r#"{"done": {"a.md": "ep-1", "b.md": "ep-2"}}"#,
                    Some(r#"{"a.md": "aaa", "b.md": "bbb"}"#),
                ),
                ("-srv-a", r#"{"done": {"c.md": "ep-3"}}"#, None),
            ] {
                let store = state.join(slug);
                std::fs::create_dir_all(&store).unwrap();
                std::fs::write(store.join("insert_state.json"), insert).unwrap();
                if let Some(sync) = sync {
                    std::fs::write(store.join("sync_state.json"), sync).unwrap();
                }
            }
            state
        }

        async fn client(delay: Duration, dir: &TempDir) -> (Source, Seen) {
            let (cypher, seen) = fake(delay).await;
            let graph = GraphitiGraph::with_transport(cypher, state(dir));
            (Source::Client(Box::new(GraphClient::from(graph))), seen)
        }

        #[tokio::test]
        async fn graphiti_stats_run_once_per_tenant_and_the_totals_count_each_group_once()
        -> TestResult {
            let dir = TempDir::new("gstats");
            let (source, seen) = client(Duration::ZERO, &dir).await;
            let config = config(TENANTS);
            let doc = run_verb(
                &source,
                GraphAddon::Graphiti,
                &config,
                &["stats", "--slug=-root", "--slug=-srv-a", "--slug=-srv-b"],
            )
            .await;
            assert_eq!(doc.granularity, Some("tenant"));
            assert_eq!(seen.lock().unwrap().len(), 2, "one statement per tenant");
            // Both homelab stores carry the group's counts; the totals count it once.
            assert_eq!(doc.totals, Some(GraphStats::new(4, 9, 6)));
            assert_eq!(as_json(&doc), golden("graphiti stats"));
            Ok(())
        }

        #[tokio::test]
        async fn graphiti_documents_equal_the_golden_fixture() -> TestResult {
            let dir = TempDir::new("gdocs");
            let (source, seen) = client(Duration::ZERO, &dir).await;
            let config = config(TENANTS);
            let cases: [(&str, &[&str]); 3] = [
                (
                    "graphiti neighbors",
                    &[
                        "neighbors",
                        "--slug=-root",
                        "--slug=-srv-a",
                        "--entity=traefik",
                    ],
                ),
                (
                    "graphiti synced-files",
                    &["synced-files", "--slug=-root", "--slug=-srv-a"],
                ),
                (
                    "graphiti evidence",
                    &["evidence", "--slug=-root", "--slug=-srv-a"],
                ),
            ];
            for (name, argv) in cases {
                let doc = run_verb(&source, GraphAddon::Graphiti, &config, argv).await;
                assert_eq!(as_json(&doc), golden(name), "{name}");
            }
            // Tenant-granular neighbors asked once for homelab's two stores, and the
            // evidence of those two stores is one statement pair.
            let statements = seen.lock().unwrap().len();
            assert_eq!(statements, 1 + 2, "neighbors once, evidence one pair");
            Ok(())
        }

        #[tokio::test]
        async fn a_slow_endpoint_gives_timeout_rows_within_the_budget() -> TestResult {
            let dir = TempDir::new("gslow");
            let (source, _) = client(Duration::from_secs(10), &dir).await;
            let config = config(TENANTS);
            for argv in [
                &["stats", "--slug=-root", "--slug=-srv-b"][..],
                &["evidence", "--slug=-root", "--slug=-srv-a"][..],
            ] {
                let args = parse(argv);
                let scope = args.verb.scope();
                let targets = scopes_for(&config, None, &scope.slugs).unwrap();
                let started = Instant::now();
                let doc = answer(
                    &source,
                    GraphAddon::Graphiti,
                    &args.verb,
                    targets,
                    Duration::from_millis(300),
                )
                .await;
                assert!(started.elapsed() < Duration::from_secs(3), "{argv:?}");
                assert!(!doc.ok);
                assert!(
                    rows(&doc)
                        .iter()
                        .all(|row| row.error.as_ref().is_some_and(|e| e.kind == kind::TIMEOUT)),
                    "{argv:?}"
                );
                assert_eq!(exit_code(&doc), 4);
            }
            Ok(())
        }
    }
}
