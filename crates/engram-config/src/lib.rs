//! The typed view of `engram.yaml`.
//!
//! Only part of the file is modelled — the rest stays in the YAML and is preserved
//! verbatim on save — but everything the Rust binaries *act on* has to be here.
//! Fields that were missing caused real failures rather than mere omissions:
//! `local_enabled` is the documented master kill-switch and was ignored; the
//! `api_key` entries were in the shipped example and dropped, so authenticated
//! model and Qdrant Cloud calls went out unauthenticated; `recall.inject` was
//! parsed by the Python hook and hard-coded in the Rust one.

mod secret;
pub use secret::Secret;

pub use engram_addons::ObserveAddon;
use engram_addons::{GraphAddon, RerankAddon, SyncMode, VectorAddon, WikiMode};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, path::Path};
use thiserror::Error;
use url::Url;

/// Graphiti's historical single group, shared by every memory inserted before
/// tenancy. Reserved: a tenant with this name would read every unmigrated fact.
pub const LEGACY_GRAPH_GROUP: &str = "canonical";

pub const CONFIG_VERSION: u32 = 1;

/// Embedding providers implemented by the Rust crates. Anything else is a valid
/// engram configuration that the *Python* path has to serve — see
/// [`Config::rust_embedding_supported`].
pub const RUST_EMBED_PROVIDERS: [&str; 2] = ["llama_cpp", "openai"];

/// [`Config::embedding_space_id`] of the reference configuration
/// `{provider: llama_cpp, url: http://127.0.0.1:8081/v1, model: bge-m3, dim: 1024}`,
/// pinned so Rust and `bin/engram_llm.py` cannot drift apart. See the test
/// `embedding_space_id_matches_the_python_implementation`.
pub const PINNED_EMBEDDING_SPACE_ID: &str = "b941b4f74fc6de19";

/// The languages a `languages:` list may name.
///
/// This is the set the keyword ranking has function-word tables for — a language
/// outside it would be ranked with no idea which of its words are grammar, which is
/// how a prompt about one thing starts matching another. Adding a language here
/// means adding its stopword table in `engram-retrieval` first, not editing this
/// list.
pub const SUPPORTED_LANGUAGES: &[&str] = &["pt-BR", "en"];

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Config {
    #[serde(default)]
    pub config_version: u32,
    /// The master switch. False means "do no automated memory work", and it
    /// outranks `vector_store.enabled` and everything else.
    #[serde(default = "default_true")]
    pub local_enabled: bool,
    #[serde(default = "default_backend")]
    pub backend: String,
    #[serde(default)]
    pub llama_cpp: LlamaCpp,
    #[serde(default)]
    pub embed: Embed,
    #[serde(default)]
    pub vector_store: VectorStore,
    #[serde(default)]
    pub graph: Graph,
    /// Which optional pieces this install selects. Absent on every config written
    /// before 2.0; see [`Addons`].
    #[serde(default, skip_serializing_if = "Addons::is_empty")]
    pub addons: Addons,
    #[serde(default)]
    pub recall: Recall,
    /// The `rerank:` block: where the cross-encoder lives and how many candidates it
    /// scores. Read only when `addons.rerank` selects an add-on; see [`Rerank`].
    #[serde(default, skip_serializing_if = "Rerank::is_default")]
    pub rerank: Rerank,
    /// The languages the stores under this config are written in.
    ///
    /// Declared, never detected: no part of recall looks at a prompt's language,
    /// because a per-query guess would be a new way to be wrong on every prompt.
    /// The first entry is the store's MOTHER TONGUE; the rest are lateral languages.
    ///
    /// The rule this enforces, and why: the embedding model bridges English only, so
    /// a store with no English text in it has no vector leg — the terms that carry
    /// across are names, identifiers and technical words. A store whose mother tongue
    /// is not English must therefore list `en` alongside it. See `check_languages`.
    ///
    /// Empty — the state every config written before this key existed is in — means
    /// undeclared: nothing is enforced and recall behaves exactly as it did.
    #[serde(default)]
    pub languages: Vec<String>,
    /// Agent identities, each owning one Obsidian vault and a set of memory
    /// stores. See [`Config::tenancy_enabled`] for what an EMPTY map means —
    /// it is load-bearing, not a degenerate case.
    ///
    /// A `BTreeMap` rather than a `HashMap` so the daemon's per-tenant loop and
    /// every error message that lists tenants are deterministically ordered.
    #[serde(default)]
    pub tenants: BTreeMap<String, TenantConfig>,
}

/// The `addons:` block of `engram.yaml`.
///
/// Nothing under `addons:` can make a config unloadable: a graph add-on this binary
/// does not know loads and is reported by [`Config::graph_selection`], a wiki value
/// that is not a mode loads with the wiki off and is reported by
/// [`Config::wiki_problem`], and keys it does not know are kept in
/// [`Addons::unknown`]. That is what lets a config written by a later 2.x still load
/// here, and is why this type has a hand-written `Deserialize` (a derive would drop
/// the unknown names, and `deny_unknown_fields` would turn them into a failed load
/// for recall, the hook and the MCP server). `addons.graph` and `addons.vector` stay
/// strictly typed (a non-string does not load); `addons.wiki` is deliberately not.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Addons {
    /// `sqlite`, `neo4j` or `graphiti`; the legacy spellings `native` and
    /// `graphiti_compat` are accepted as aliases. Not checked at load time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graph: Option<String>,
    /// `qdrant` or `sqlite`: which store serves the vector leg when
    /// `vector_store.enabled` is on. Absent means `qdrant`. Not checked at load time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vector: Option<String>,
    /// `addons.wiki` as written, kept verbatim so a save round-trips it. `None` is
    /// absent or null. Any YAML value loads; [`Config::wiki_selection`] reads it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wiki: Option<serde_yaml::Value>,
    /// `addons.rerank` as written, kept verbatim so a save round-trips it. Like the
    /// wiki, any YAML value loads and [`Config::rerank_selection`] reads it: a name this
    /// binary does not know leaves reranking off and is reported, never a failed load
    /// (an unloadable config turns the whole prompt hook off).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rerank: Option<serde_yaml::Value>,
    /// `addons.observe` as written, kept verbatim so a save round-trips it. `None` is
    /// absent or null. Any YAML value loads; [`Config::observe_selection`] reads it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observe: Option<serde_yaml::Value>,
    /// `addons.sync` as written, kept verbatim so a save round-trips it. `None` is
    /// absent or null. Any YAML value loads; [`Config::sync_selection`] reads it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync: Option<serde_yaml::Value>,
    /// Keys under `addons:` this binary does not know, sorted. Reported, never fatal.
    #[serde(skip)]
    pub unknown: Vec<String>,
}

impl Addons {
    /// True when the block holds nothing: absent, `{}` or null.
    pub fn is_empty(&self) -> bool {
        self.graph.is_none()
            && self.wiki.is_none()
            && self.rerank.is_none()
            && self.observe.is_none()
            && self.vector.is_none()
            && self.wiki.is_none()
            && self.sync.is_none()
            && self.unknown.is_empty()
    }
}

impl<'de> Deserialize<'de> for Addons {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        // `addons:` with nothing after it is null, which is the empty block.
        let Some(mut map) =
            Option::<BTreeMap<String, serde_yaml::Value>>::deserialize(deserializer)?
        else {
            return Ok(Self::default());
        };
        // A null `graph` means unset; any other non-string is a type error, like
        // every other typed key.
        let graph = match map.remove("graph") {
            None | Some(serde_yaml::Value::Null) => None,
            Some(serde_yaml::Value::String(value)) => Some(value),
            Some(_) => return Err(D::Error::custom("addons.graph must be a string")),
        };
        // `vector` is typed like `graph`: null is unset, a non-string is a type error,
        // and an unknown name loads and is reported by `vector_selection`.
        let vector = match map.remove("vector") {
            None | Some(serde_yaml::Value::Null) => None,
            Some(serde_yaml::Value::String(value)) => Some(value),
            Some(_) => return Err(D::Error::custom("addons.vector must be a string")),
        };
        // `wiki` takes any value: an unrecognised one is reported, never a load error.
        let wiki = match map.remove("wiki") {
            None | Some(serde_yaml::Value::Null) => None,
            Some(value) => Some(value),
        };
        let rerank = match map.remove("rerank") {
            None | Some(serde_yaml::Value::Null) => None,
            Some(value) => Some(value),
        };
        // `observe` takes any value too: a name this build does not know is reported
        // and ignored, never a load error.
        let observe = match map.remove("observe") {
            None | Some(serde_yaml::Value::Null) => None,
            Some(value) => Some(value),
        };
        // `sync` likewise: any value loads, an unrecognised one is reported.
        let sync = match map.remove("sync") {
            None | Some(serde_yaml::Value::Null) => None,
            Some(value) => Some(value),
        };
        Ok(Self {
            graph,
            vector,
            wiki,
            rerank,
            observe,
            sync,
            unknown: map.into_keys().collect(),
        })
    }
}

/// Where [`Config::graph_selection`] found its answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphSource {
    /// `ENGRAM_GRAPH_BACKEND`.
    Env,
    /// `addons.graph`.
    Addons,
    /// `graph.backend`, when it names something other than the default.
    GraphBackend,
    /// Nothing selected anything. `graph.backend: sqlite` lands here too: it is the
    /// field's default, so it cannot be told from an absent `graph:` block.
    Default,
}

/// The graph add-on a config (plus the environment) selects.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphSelection {
    /// `Err(raw)` is a name this binary does not know.
    pub addon: Result<GraphAddon, String>,
    /// The value as written, trimmed. `native` stays `native` here even though it
    /// resolves to `neo4j`, so a refusal can repeat the operator's own spelling.
    pub raw: String,
    pub source: GraphSource,
}

/// Where [`Config::vector_selection`] found its answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorSource {
    /// `addons.vector`, with a value.
    Addons,
    /// Absent, null or blank: nothing was said, so the store is Qdrant as before 2.1.
    Default,
}

/// The vector add-on a config selects.
#[derive(Clone, Debug, PartialEq)]
pub struct VectorSelection {
    /// `Err(raw)` is a name this binary does not know.
    pub addon: Result<VectorAddon, String>,
    /// The value as written, trimmed.
    pub raw: String,
    pub source: VectorSource,
}

impl VectorSelection {
    /// Why this selection cannot be opened, or `None` when it can: the operator hint for
    /// an unknown name, shared by recall, the indexers and `engram-app addons list`.
    pub fn refusal(&self) -> Option<String> {
        let Err(raw) = &self.addon else { return None };
        Some(format!(
            "unknown vector add-on '{raw}' (known: {}); set addons.vector: sqlite or \
             addons.vector: qdrant. The vector leg is off until then",
            VectorAddon::ALL.map(VectorAddon::name).join(", ")
        ))
    }
}

/// Where [`Config::wiki_selection`] found its answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WikiSource {
    /// `addons.wiki`, with a value.
    Addons,
    /// Absent, null or a blank string: nothing was said.
    Default,
}

/// What `addons.wiki` says. The wiki is one install-wide switch; whether a tenant is
/// served is [`Config::wiki_tenants`].
#[derive(Clone, Debug, PartialEq)]
pub struct WikiSelection {
    /// `Err(raw)` is a value that is not a mode.
    pub mode: Result<WikiMode, String>,
    /// The canonical word (`auto`, `true`, `false`) whenever the value is recognised,
    /// so every reader prints the same text whichever YAML parser read the file;
    /// otherwise the trimmed text, a number as text, or `(a list)` / `(a mapping)`.
    pub raw: String,
    pub source: WikiSource,
}

/// Where [`Config::rerank_selection`] found its answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RerankSource {
    /// `addons.rerank`, with a value.
    Addons,
    /// Absent, null or a blank string: nothing was said.
    Default,
}

/// What `addons.rerank` says.
#[derive(Clone, Debug, PartialEq)]
pub struct RerankSelection {
    /// `Err(raw)` is a value that names no rerank add-on.
    pub addon: Result<RerankAddon, String>,
    /// The canonical word whenever the value is recognised (YAML `false` is `none`),
    /// otherwise the trimmed text, a number as text, or `(a list)` / `(a mapping)`.
    pub raw: String,
    pub source: RerankSource,
}

/// Whether recall reranks, resolved from `addons.rerank` and the `rerank:` block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RerankState {
    /// `none`: recall is exactly what it was.
    Off,
    /// An add-on is selected and has a URL.
    On,
    /// Selected, but it cannot run; the text says why. Recall is not reranked and
    /// reports the text in `legs.rerank`.
    Broken(String),
}

/// What `addons.observe` says: which observe add-ons are on.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ObserveSelection {
    /// The add-ons that are on, in registry order, without duplicates.
    pub enabled: Vec<ObserveAddon>,
    /// Entries that are not an observe add-on, as written (trimmed; a non-string entry
    /// as its text, `(a mapping)` and the like). Ignored, and reported by
    /// [`Config::observe_problem`].
    pub unknown: Vec<String>,
    /// `addons.observe` had a value (anything but absent, null or blank).
    pub source: ObserveSource,
}

impl ObserveSelection {
    pub fn has(&self, addon: ObserveAddon) -> bool {
        self.enabled.contains(&addon)
    }
}

/// Where [`Config::observe_selection`] found its answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ObserveSource {
    /// `addons.observe`, with a value.
    Addons,
    /// Absent, null or a blank string: nothing was said, and nothing is on.
    #[default]
    Default,
}

/// Where [`Config::sync_selection`] found its answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncSource {
    /// `addons.sync`, with a value.
    Addons,
    /// Absent, null or a blank string: nothing was said, so sync is off.
    Default,
}

/// What `addons.sync` says.
#[derive(Clone, Debug, PartialEq)]
pub struct SyncSelection {
    /// `Err(raw)` is a value that is not a mode.
    pub mode: Result<SyncMode, String>,
    /// The canonical word (`none`, `git`) whenever the value is recognised, so every
    /// reader prints the same text whichever YAML parser read the file; otherwise the
    /// trimmed text, a number as text, `true`, or `(a list)` / `(a mapping)`.
    pub raw: String,
    pub source: SyncSource,
}

/// One agent identity: which memory stores it owns, and which vault it reads.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct TenantConfig {
    /// The memory stores (`projects/<slug>/memory`) this tenant owns. A slug
    /// may belong to exactly one tenant — see [`Config::validate`].
    #[serde(default)]
    pub slugs: Vec<String>,
    /// Absolute path to this tenant's Obsidian vault.
    ///
    /// Optional: a tenant may own memory stores and no vault at all. That is
    /// not a placeholder for the sake of it — it is the state every tenant is
    /// in during the migration, before any vault exists, and the tenant model
    /// has to be usable then.
    #[serde(default)]
    pub vault: String,
    /// The one subtree of the vault an agent may write to, relative to the
    /// vault root. Everything else is read-only to the agent.
    #[serde(default = "default_agent_subtree")]
    pub agent_subtree: String,
    /// Opt-in LLM fact extraction over wiki sections.
    ///
    /// Off by default because the cost is one generation call per section of
    /// every page, repeated whenever a page changes. Structural indexing
    /// (`[[links]]`, headings, tags) is pure parsing and always on.
    #[serde(default)]
    pub extract_facts: bool,
    /// This tenant's languages, overriding `Config::languages` for the stores it
    /// owns. A store's language is a property of the store, and a tenant is what
    /// owns stores — so two tenants under one config may declare different mother
    /// tongues. Same rule enforced, with the tenant named in the error.
    #[serde(default)]
    pub languages: Vec<String>,
}

impl Default for TenantConfig {
    fn default() -> Self {
        Self {
            slugs: Vec::new(),
            vault: String::new(),
            agent_subtree: default_agent_subtree(),
            extract_facts: false,
            languages: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct LlamaCpp {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub max_tokens: u32,
    #[serde(default)]
    pub api_key: Secret,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Embed {
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub model: String,
    #[serde(default = "default_dimension")]
    pub dim: u32,
    /// Asymmetric models (bge, e5, nomic) need these, and applying them to only one
    /// side indexes documents and queries into different sub-spaces.
    #[serde(default)]
    pub query_prefix: String,
    #[serde(default)]
    pub document_prefix: String,
    #[serde(default)]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub api_key: Secret,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct VectorStore {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_qdrant_url")]
    pub url: String,
    #[serde(default = "default_collection")]
    pub collection: String,
    /// Base name for the wiki corpus, kept separate from `collection` because
    /// the two hold different shapes: one point per memory file versus many
    /// chunks per wiki document. Both are suffixed per tenant.
    #[serde(default = "default_wiki_collection")]
    pub wiki_collection: String,
    #[serde(default)]
    pub timeout_seconds: u64,
    /// Qdrant Cloud. Sent as the `api-key` header.
    #[serde(default)]
    pub api_key: Secret,
    /// `vector_store.recall` — read by the Python side for years; the Rust
    /// path parsed none of it, so a documented relevance floor silently did
    /// nothing here.
    #[serde(default)]
    pub recall: VectorRecall,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct VectorRecall {
    /// Minimum cosine for a vector hit to count at all. 0.0 = no floor
    /// (the historical behaviour). `default_k` from the yaml is not modelled:
    /// nothing reads it in any leg.
    #[serde(default)]
    pub threshold: f64,
    /// Minimum cosine for a wiki chunk, sent to Qdrant as `score_threshold`. Unset
    /// (the default) sends none, which is the historical behaviour: `threshold`
    /// above never applied to the wiki. A set value is honoured as written, `0`
    /// included; a value that is not finite (`.nan`, `.inf`) counts as unset.
    #[serde(default)]
    pub wiki_threshold: Option<f64>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Graph {
    /// `sqlite` (the default): the graph is a local file, `<engram home>/index/graph.db`.
    ///
    /// This key keeps its 1.9.x vocabulary (`sqlite`, `native`, `graphiti_compat`) so
    /// a config written by 2.0 still loads on older binaries. The 2.0 names `neo4j`
    /// and `graphiti` are valid only under `addons.graph` and in
    /// `ENGRAM_GRAPH_BACKEND`; readers go through [`Config::graph_selection`].
    ///
    /// `native` (Neo4j) and `graphiti_compat` (Graphiti) were removed in 1.5.0. They
    /// still LOAD, because `validate()` runs on every load and `engram-graph-to-sqlite`
    /// must be able to read an old config to migrate it; the graph leg and the sync
    /// refuse to run on them and say how to migrate ([`Graph::is_legacy`]).
    #[serde(default = "default_graph_backend")]
    pub backend: String,
    #[serde(default = "default_neo4j_uri")]
    pub neo4j_uri: String,
    #[serde(default = "default_neo4j_database")]
    pub neo4j_database: String,
    #[serde(default = "default_neo4j_user")]
    pub neo4j_user: String,
    /// Normally left unset: the installer writes the password to `graph/.env`.
    /// [`Graph::credentials`] reads both.
    #[serde(default)]
    pub neo4j_password: Secret,
    /// An explicit HTTPS transaction endpoint, required for a non-loopback Neo4j
    /// because basic-auth credentials must not cross a network in plaintext.
    #[serde(default)]
    pub neo4j_http_url: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Recall {
    #[serde(default = "default_true")]
    pub scope_to_slug: bool,
    /// Ceiling for one recall, used to bound the Graphiti child process.
    ///
    /// Distinct from `inject.timeout_ms`: that is the per-PROMPT budget the hook
    /// enforces on top of this, and it is deliberately much shorter (a prompt that
    /// waits is a worse outcome than a prompt without recall). An explicit CLI,
    /// MCP or API call is allowed to wait — real Graphiti recall measures ~4s on a
    /// populated graph, so sharing the hook's 2.5s would have made every one of
    /// those calls fail.
    #[serde(default = "default_recall_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub hybrid: Hybrid,
    #[serde(default)]
    pub inject: Inject,
    /// With the Graphiti add-on, fuse Graphiti's ranking with the keyword and vector
    /// legs (RRF, `hybrid.weights`) instead of returning Graphiti's order alone.
    ///
    /// Graphiti only knows a memory once its episode is extracted (~40 s each, capped
    /// per daemon run), so a new or edited memory is invisible to Graphiti-only recall
    /// until then. Fused, the local legs find it meanwhile, and a failed Graphiti leg
    /// degrades to the local legs (reported in `legs.graph`) instead of failing the
    /// recall. Off by default: the add-on's documented contract is Graphiti's order.
    #[serde(default)]
    pub graphiti_fuse: bool,
    /// With the Graphiti add-on, how the files of a recall are ordered: `count` (the
    /// default, the pre-2.1 order) ranks a file by how many facts name it; `best` by
    /// its best (lowest) edge rank, ties by fact count. A string, read through
    /// [`Recall::graphiti_file_rank_best`]: an unknown word means `count` instead of
    /// a failed load (an unloadable config turns the hook off).
    #[serde(default)]
    pub graphiti_file_rank: String,
    /// `recall.vector`: how the vector leg phrases its query.
    #[serde(default)]
    pub vector: RecallVector,
    /// At most this many chunks of one wiki page in a `wiki_search` answer; the
    /// answer is backfilled from deeper candidates so it still has `k` hits when the
    /// vault allows. `0` (the default) = no cap.
    #[serde(default)]
    pub wiki_max_chunks_per_page: usize,
}

/// `recall.vector`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct RecallVector {
    /// The longest query (in characters) the vector leg sends to the embedder; the
    /// keyword leg always sees the whole prompt. `0` (the default) = no cap. A longer
    /// query is cut at a word boundary (see [`Config::embed_query_text`]).
    #[serde(default)]
    pub max_query_chars: usize,
}

impl Recall {
    /// Whether `recall.graphiti_file_rank` asks for the best-edge-rank order.
    pub fn graphiti_file_rank_best(&self) -> bool {
        self.graphiti_file_rank.trim() == "best"
    }
}

impl Default for Recall {
    fn default() -> Self {
        Self {
            scope_to_slug: true,
            timeout_ms: default_recall_timeout_ms(),
            hybrid: Hybrid::default(),
            inject: Inject::default(),
            graphiti_fuse: false,
            graphiti_file_rank: String::new(),
            vector: RecallVector::default(),
            wiki_max_chunks_per_page: 0,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Hybrid {
    #[serde(default = "default_k_rrf")]
    pub k_rrf: f64,
    #[serde(default = "default_k")]
    pub default_k: usize,
    /// Per-leg RRF weights, e.g. `{graph: 1.0, vector: 1.0, keyword: 0.8}`.
    #[serde(default)]
    pub weights: BTreeMap<String, f64>,
}

/// `recall.inject` — the prompt hook's budget. The hook runs on EVERY prompt, so
/// these are the numbers that decide whether a stalled backend delays the user.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Inject {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_inject_k")]
    pub k: usize,
    #[serde(default = "default_max_facts")]
    pub max_facts: usize,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    /// Relevance floor for injected memories: the cosine similarity between the
    /// prompt and the memory, from the vector leg the hook already runs. `0` (the
    /// default) turns the floor off. RRF fuses by rank only, so without a floor the
    /// hook injects `k` memories on nearly every prompt, related or not.
    #[serde(default)]
    pub min_cosine: f64,
    /// What the floor does: `shadow` (default) logs what it would drop to
    /// `logs/rust-recall-inject/floor.jsonl` and injects as before; `enforce` drops
    /// those memories (and logs). A memory whose score is unknown (the vector leg
    /// failed or timed out, or it is not indexed yet) is always kept.
    ///
    /// A string, read through [`Inject::floor`]: an enum would make a typo here a
    /// deserialization error, and an unloadable config turns the whole hook off.
    #[serde(default)]
    pub floor_mode: String,
}

/// `recall.inject.floor_mode`, resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FloorMode {
    Shadow,
    Enforce,
}

impl Inject {
    /// The relevance floor, when one is configured: `min_cosine` strictly between 0
    /// and 1 (anything else, including a percentage typed as `45`, is off rather
    /// than a floor that drops everything), and the mode, where only the exact word
    /// `enforce` enforces.
    pub fn floor(&self) -> Option<(f64, FloorMode)> {
        let floor = self.min_cosine;
        (floor > 0.0 && floor < 1.0).then(|| {
            let mode = match self.floor_mode.trim() {
                "enforce" => FloorMode::Enforce,
                _ => FloorMode::Shadow,
            };
            (floor, mode)
        })
    }
}

/// `rerank:` — the cross-encoder behind `addons.rerank: llama_cpp`.
///
/// Every key has a default that keeps today's behaviour (nothing is reranked until
/// `addons.rerank` selects an add-on), and the numeric ones are read through the
/// accessors, which turn a nonsense value (`0`, a NaN) into the default rather than a
/// reranker that scores nothing.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Rerank {
    /// The rerank server: its base URL (`http://host:8082`, `.../v1`) or the full
    /// `.../v1/rerank` endpoint. Empty (the default) means none.
    #[serde(default)]
    pub url: String,
    /// The model name sent in the request (`bge-reranker-v2-m3`). Servers that serve
    /// one model ignore it (llama-server); hosted ones need it. Omitted when empty.
    #[serde(default)]
    pub model: String,
    /// Sent as `Authorization: Bearer` when set.
    #[serde(default)]
    pub api_key: Secret,
    /// How many of the fused results are reranked. Default 12.
    #[serde(default = "default_rerank_candidates")]
    pub candidates: usize,
    /// The rerank call's own deadline, in milliseconds. In the prompt hook it is also
    /// capped by what is left of `recall.inject.timeout_ms`. Default 800.
    #[serde(default = "default_rerank_timeout_ms")]
    pub timeout_ms: u64,
    /// Drop reranked candidates scoring below this. Unset (the default) drops
    /// nothing. The scale is the server's own: llama-server returns raw logits
    /// (negative for an unrelated pair), Jina-style servers 0..1.
    #[serde(default)]
    pub min_score: Option<f64>,
    /// The cap on each candidate's text, in characters. The text is what the vector
    /// indexer embeds (name, description and the start of the body). Default 1800.
    #[serde(default = "default_rerank_doc_chars")]
    pub doc_chars: usize,
}

impl Default for Rerank {
    fn default() -> Self {
        Self {
            url: String::new(),
            model: String::new(),
            api_key: Secret::default(),
            candidates: default_rerank_candidates(),
            timeout_ms: default_rerank_timeout_ms(),
            min_score: None,
            doc_chars: default_rerank_doc_chars(),
        }
    }
}

/// Most candidates one call may carry: more costs latency the hook cannot afford.
pub const RERANK_MAX_CANDIDATES: usize = 50;
/// The shortest candidate text worth scoring.
pub const RERANK_MIN_DOC_CHARS: usize = 200;

impl Rerank {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// `candidates`, 1 to [`RERANK_MAX_CANDIDATES`]; `0` is the default.
    pub fn candidates(&self) -> usize {
        match self.candidates {
            0 => default_rerank_candidates(),
            count => count.min(RERANK_MAX_CANDIDATES),
        }
    }

    /// `timeout_ms` as a duration; `0` is the default.
    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(match self.timeout_ms {
            0 => default_rerank_timeout_ms(),
            ms => ms,
        })
    }

    /// `doc_chars`, at least [`RERANK_MIN_DOC_CHARS`]; `0` is the default.
    pub fn doc_chars(&self) -> usize {
        match self.doc_chars {
            0 => default_rerank_doc_chars(),
            chars => chars.max(RERANK_MIN_DOC_CHARS),
        }
    }

    /// `min_score` when it is a number (a YAML `.nan` is no threshold).
    pub fn min_score(&self) -> Option<f64> {
        self.min_score.filter(|score| score.is_finite())
    }

    /// The configured URL, trimmed.
    pub fn endpoint_url(&self) -> &str {
        self.url.trim()
    }
}

fn default_rerank_candidates() -> usize {
    12
}
fn default_rerank_timeout_ms() -> u64 {
    800
}
fn default_rerank_doc_chars() -> usize {
    1800
}

fn default_true() -> bool {
    true
}
fn default_backend() -> String {
    "ollama".into()
}
fn default_dimension() -> u32 {
    768
}
fn default_graph_backend() -> String {
    "sqlite".into()
}
fn default_neo4j_uri() -> String {
    "bolt://127.0.0.1:7687".into()
}
fn default_neo4j_database() -> String {
    "neo4j".into()
}
fn default_neo4j_user() -> String {
    "neo4j".into()
}
fn default_qdrant_url() -> String {
    "http://127.0.0.1:6333".into()
}
fn default_collection() -> String {
    "engram_memory".into()
}
fn default_wiki_collection() -> String {
    "engram_wiki".into()
}
fn default_k_rrf() -> f64 {
    60.0
}
fn default_k() -> usize {
    6
}
fn default_inject_k() -> usize {
    4
}
fn default_max_facts() -> usize {
    6
}
fn default_timeout_ms() -> u64 {
    2500
}
fn default_agent_subtree() -> String {
    "_agent".into()
}
fn default_recall_timeout_ms() -> u64 {
    15_000
}

impl Default for Embed {
    fn default() -> Self {
        Self {
            provider: String::new(),
            url: String::new(),
            model: String::new(),
            dim: default_dimension(),
            query_prefix: String::new(),
            document_prefix: String::new(),
            timeout_seconds: 0,
            api_key: Secret::default(),
        }
    }
}

impl Default for VectorStore {
    fn default() -> Self {
        Self {
            enabled: false,
            url: default_qdrant_url(),
            collection: default_collection(),
            wiki_collection: default_wiki_collection(),
            timeout_seconds: 0,
            api_key: Secret::default(),
            recall: VectorRecall::default(),
        }
    }
}

impl Default for Graph {
    fn default() -> Self {
        Self {
            backend: default_graph_backend(),
            neo4j_uri: default_neo4j_uri(),
            neo4j_database: default_neo4j_database(),
            neo4j_user: default_neo4j_user(),
            neo4j_password: Secret::default(),
            neo4j_http_url: String::new(),
        }
    }
}

impl Default for Hybrid {
    fn default() -> Self {
        Self {
            k_rrf: default_k_rrf(),
            default_k: default_k(),
            weights: BTreeMap::new(),
        }
    }
}

impl Default for Inject {
    fn default() -> Self {
        Self {
            enabled: true,
            k: default_inject_k(),
            max_facts: default_max_facts(),
            timeout_ms: default_timeout_ms(),
            min_cosine: 0.0,
            floor_mode: String::new(),
        }
    }
}

impl Graph {
    /// A backend value from before 1.5.0 (`native`, `graphiti_compat`). Config still
    /// loads with it; the readers and writers of the graph do not run on it.
    pub fn is_legacy(backend: &str) -> bool {
        backend != "sqlite"
    }

    /// What to tell the operator when the graph is asked for on a legacy backend.
    pub fn legacy_message(backend: &str) -> String {
        format!(
            "graph.backend: {backend} was removed in 1.5.0. Copy the graph once with \
             `engram-graph-to-sqlite`, then set graph.backend: sqlite"
        )
    }
}

/// Resolved Neo4j connection details, including the password from `graph/.env`.
#[derive(Clone, Debug)]
pub struct GraphCredentials {
    pub uri: String,
    pub database: String,
    pub user: String,
    pub password: Secret,
    pub http_url: Option<String>,
}

impl Graph {
    /// Resolve Neo4j credentials the way the rest of the system does.
    ///
    /// Precedence per field: environment (`NEO4J_URI`, `NEO4J_DATABASE`,
    /// `NEO4J_USER`, `NEO4J_PASSWORD`, `NEO4J_HTTP_URL`), then `engram.yaml`, then
    /// the installer-managed `graph/.env` for the password. The user was previously
    /// hard-coded to `"neo4j"` and the password read from the environment only,
    /// which fails under the standard installer layout where it lives in
    /// `graph/.env`.
    pub fn credentials(&self) -> GraphCredentials {
        let env = |key: &str| {
            std::env::var(key)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let password = env("NEO4J_PASSWORD")
            .or_else(|| self.neo4j_password.present().map(str::to_string))
            .or_else(password_from_graph_env)
            .unwrap_or_default();
        let http_url = env("NEO4J_HTTP_URL").or_else(|| {
            let configured = self.neo4j_http_url.trim();
            (!configured.is_empty()).then(|| configured.to_string())
        });
        GraphCredentials {
            uri: env("NEO4J_URI").unwrap_or_else(|| self.neo4j_uri.clone()),
            database: env("NEO4J_DATABASE").unwrap_or_else(|| self.neo4j_database.clone()),
            user: env("NEO4J_USER").unwrap_or_else(|| self.neo4j_user.clone()),
            password: Secret::new(password),
            http_url,
        }
    }
}

/// Parse `NEO4J_PASSWORD=` out of `<graph dir>/.env`, which `install.sh` writes
/// with mode 600. Mirrors `bin/memory_recall.py::_neo4j_password`.
fn password_from_graph_env() -> Option<String> {
    let text = fs::read_to_string(engram_paths::graph_dir().join(".env")).ok()?;
    for line in text.lines() {
        let line = line
            .trim()
            .strip_prefix("export ")
            .unwrap_or(line.trim())
            .trim();
        if let Some(value) = line.strip_prefix("NEO4J_PASSWORD=") {
            let value = value.trim().trim_matches('"').trim_matches('\'').trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct ModelProfile {
    pub role: &'static str,
    pub provider: String,
    pub endpoint: String,
    pub model: String,
    pub expected_dimension: Option<u32>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct RecommendedEmbedder {
    pub id: &'static str,
    pub label: &'static str,
    pub dimension: u32,
    pub use_case: &'static str,
}

pub fn recommended_embedders() -> Vec<RecommendedEmbedder> {
    vec![
        RecommendedEmbedder {
            id: "bge-m3",
            label: "BGE-M3",
            dimension: 1024,
            use_case: "Current multilingual baseline.",
        },
        RecommendedEmbedder {
            id: "qwen3-embedding-0.6b",
            label: "Qwen3-Embedding-0.6B",
            dimension: 1024,
            use_case: "Alternative to benchmark for semantic precision.",
        },
        RecommendedEmbedder {
            id: "embeddinggemma-300m",
            label: "EmbeddingGemma-300M",
            dimension: 768,
            use_case: "Compact multilingual deployment.",
        },
        RecommendedEmbedder {
            id: "nomic-embed-text-v1.5",
            label: "Nomic Embed Text v1.5",
            dimension: 768,
            use_case: "Established lightweight local option.",
        },
    ]
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("could not read config: {0}")]
    Read(#[from] std::io::Error),
    #[error("could not parse YAML: {0}")]
    Parse(#[from] serde_yaml::Error),
    #[error("{0}")]
    Invalid(String),
}

impl Config {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let mut config: Self = serde_yaml::from_str(&fs::read_to_string(path)?)?;
        if config.config_version == 0 {
            config.config_version = CONFIG_VERSION;
        }
        config.validate()?;
        Ok(config)
    }

    /// The graph add-on this install selects, reading `ENGRAM_GRAPH_BACKEND`.
    pub fn graph_selection(&self) -> GraphSelection {
        self.graph_selection_from(std::env::var("ENGRAM_GRAPH_BACKEND").ok().as_deref())
    }

    /// [`Config::graph_selection`] with the environment value passed in, so tests need
    /// no process environment.
    ///
    /// Precedence: `env` (non-empty after trimming), then `addons.graph` (likewise),
    /// then `graph.backend`, then `sqlite`. `native` resolves to `neo4j` and
    /// `graphiti_compat` to `graphiti` wherever they appear; matching is exact after
    /// trimming, with no case folding. This never fails: an unknown name comes back as
    /// `addon: Err(raw)`.
    pub fn graph_selection_from(&self, env: Option<&str>) -> GraphSelection {
        let present = |value: &str| {
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_string())
        };
        let (raw, source) = if let Some(raw) = env.and_then(present) {
            (raw, GraphSource::Env)
        } else if let Some(raw) = self.addons.graph.as_deref().and_then(present) {
            (raw, GraphSource::Addons)
        } else if let Some(raw) = present(&self.graph.backend).filter(|raw| raw != "sqlite") {
            (raw, GraphSource::GraphBackend)
        } else {
            (GraphAddon::DEFAULT.name().to_string(), GraphSource::Default)
        };
        GraphSelection {
            addon: GraphAddon::parse(&raw).ok_or_else(|| raw.clone()),
            raw,
            source,
        }
    }

    /// The vector add-on this install selects: `addons.vector` (non-empty after
    /// trimming), else `qdrant`. Pure and never fails: an unknown name comes back as
    /// `addon: Err(raw)`, with the hint in [`VectorSelection::refusal`].
    ///
    /// This picks the STORE; whether there is a vector leg at all is still
    /// `vector_store.enabled`. There is no environment override.
    pub fn vector_selection(&self) -> VectorSelection {
        let written = self
            .addons
            .vector
            .as_deref()
            .map(str::trim)
            .filter(|raw| !raw.is_empty());
        let (raw, source) = match written {
            Some(raw) => (raw.to_string(), VectorSource::Addons),
            None => (
                VectorAddon::DEFAULT.name().to_string(),
                VectorSource::Default,
            ),
        };
        VectorSelection {
            addon: VectorAddon::parse(&raw).ok_or_else(|| raw.clone()),
            raw,
            source,
        }
    }

    /// What `addons.wiki` selects. Pure and never fails: a value that is not a mode
    /// comes back as `mode: Err(raw)` and the wiki is off everywhere.
    ///
    /// A boolean is the word `true` / `false`; a string is trimmed and read against
    /// the word table of [`WikiMode::parse`] (the YAML 1.1 boolean words, because
    /// serde_yaml reads an unquoted `yes` as a string where PyYAML reads a boolean);
    /// absent, null and a blank string are the default, `auto`.
    pub fn wiki_selection(&self) -> WikiSelection {
        use serde_yaml::Value;
        let known = |mode: WikiMode| WikiSelection {
            mode: Ok(mode),
            raw: mode.name().to_string(),
            source: WikiSource::Addons,
        };
        let unknown = |raw: String| WikiSelection {
            mode: Err(raw.clone()),
            raw,
            source: WikiSource::Addons,
        };
        match &self.addons.wiki {
            None | Some(Value::Null) => WikiSelection {
                mode: Ok(WikiMode::DEFAULT),
                raw: WikiMode::DEFAULT.name().to_string(),
                source: WikiSource::Default,
            },
            Some(Value::Bool(true)) => known(WikiMode::On),
            Some(Value::Bool(false)) => known(WikiMode::Off),
            Some(Value::String(text)) if text.trim().is_empty() => WikiSelection {
                mode: Ok(WikiMode::DEFAULT),
                raw: WikiMode::DEFAULT.name().to_string(),
                source: WikiSource::Default,
            },
            Some(Value::String(text)) => match WikiMode::parse(text) {
                Some(mode) => known(mode),
                None => unknown(text.trim().to_string()),
            },
            Some(Value::Number(number)) => unknown(number.to_string()),
            Some(Value::Sequence(_)) => unknown("(a list)".to_string()),
            Some(Value::Mapping(_)) => unknown("(a mapping)".to_string()),
            Some(Value::Tagged(_)) => unknown("(a tagged value)".to_string()),
        }
    }

    /// What `addons.observe` selects. Pure and never fails.
    ///
    /// The value is a SET of add-on names, and the default is the empty set (today's
    /// behaviour: no telemetry, no `/metrics`). Spellings: a YAML list
    /// (`[log, prometheus]`), one name or a comma-separated string (`log,prometheus`),
    /// and for none: absent, null, `[]`, a blank string, `false`, or one of
    /// [`engram_addons::observe::NONE_WORD`]. A name that is not an observe add-on
    /// (including `true`, a number or a mapping) is listed in `unknown` and ignored;
    /// the names beside it still apply.
    pub fn observe_selection(&self) -> ObserveSelection {
        use serde_yaml::Value;
        // PyYAML reads `yes` / `off` as booleans; both parsers report them so.
        let describe_str = |text: &str| -> String {
            match engram_addons::observe::yaml11_bool(text) {
                Some(flag) => flag.to_string(),
                None => text.trim().to_string(),
            }
        };
        let describe = |value: &Value| -> String {
            match value {
                Value::String(text) => describe_str(text),
                Value::Bool(flag) => flag.to_string(),
                Value::Number(number) => number.to_string(),
                Value::Null => "null".to_string(),
                Value::Sequence(_) => "(a list)".to_string(),
                Value::Mapping(_) => "(a mapping)".to_string(),
                Value::Tagged(_) => "(a tagged value)".to_string(),
            }
        };
        let mut entries: Vec<String> = Vec::new();
        let source = match &self.addons.observe {
            None | Some(Value::Null) => return ObserveSelection::default(),
            Some(Value::Bool(false)) => ObserveSource::Addons,
            Some(Value::String(text)) if text.trim().is_empty() => {
                return ObserveSelection::default();
            }
            Some(Value::String(text)) => {
                let nothing = text.trim() == engram_addons::observe::NONE_WORD
                    || engram_addons::observe::yaml11_bool(text) == Some(false);
                if !nothing {
                    entries.extend(
                        text.split(',')
                            .map(str::trim)
                            .filter(|name| !name.is_empty())
                            .map(describe_str),
                    );
                }
                ObserveSource::Addons
            }
            Some(Value::Sequence(items)) => {
                entries.extend(items.iter().map(describe));
                ObserveSource::Addons
            }
            Some(other) => {
                entries.push(describe(other));
                ObserveSource::Addons
            }
        };
        let mut selection = ObserveSelection {
            source,
            ..ObserveSelection::default()
        };
        for entry in entries {
            match ObserveAddon::parse(&entry) {
                Some(addon) => {
                    if !selection.enabled.contains(&addon) {
                        selection.enabled.push(addon);
                    }
                }
                None if !selection.unknown.contains(&entry) => selection.unknown.push(entry),
                None => {}
            }
        }
        selection
            .enabled
            .sort_by_key(|addon| ObserveAddon::ALL.iter().position(|each| each == addon));
        selection
    }

    /// Why `addons.observe` does not do what it asks, or `None`: a name that is not an
    /// observe add-on, or `prometheus` without `log` (the metrics are derived from the
    /// log, so there would be nothing to report). The texts are the Python twin's, byte
    /// for byte (`tests/fixtures/observe_cases.json`).
    pub fn observe_problem(&self) -> Option<String> {
        let selection = self.observe_selection();
        if !selection.unknown.is_empty() {
            let names: Vec<String> = selection
                .unknown
                .iter()
                .map(|name| format!("'{name}'"))
                .collect();
            return Some(format!(
                "addons.observe: unrecognised {} (use log, prometheus, or none); {} ignored",
                names.join(", "),
                if names.len() == 1 {
                    "it is"
                } else {
                    "they are"
                }
            ));
        }
        (selection.has(ObserveAddon::Prometheus) && !selection.has(ObserveAddon::Log)).then(|| {
            "addons.observe has prometheus without log: /metrics is derived from the recall \
             log, so it has nothing to report"
                .to_string()
        })
    }

    /// What `addons.sync` selects. Pure and never fails: a value that is not a mode
    /// comes back as `mode: Err(raw)` and sync is off. A boolean `false` is `none`; a
    /// boolean `true` is not a mode (`git` is the only way to turn it on). Absent, null
    /// and a blank string are the default, `none`. The block's other keys (`remote`,
    /// ...) are read by `bin/engram_sync.py`, not here.
    pub fn sync_selection(&self) -> SyncSelection {
        use serde_yaml::Value;
        let known = |mode: SyncMode| SyncSelection {
            mode: Ok(mode),
            raw: mode.name().to_string(),
            source: SyncSource::Addons,
        };
        let unknown = |raw: String| SyncSelection {
            mode: Err(raw.clone()),
            raw,
            source: SyncSource::Addons,
        };
        let default = || SyncSelection {
            mode: Ok(SyncMode::DEFAULT),
            raw: SyncMode::DEFAULT.name().to_string(),
            source: SyncSource::Default,
        };
        match &self.addons.sync {
            None | Some(Value::Null) => default(),
            Some(Value::Bool(false)) => known(SyncMode::None),
            Some(Value::Bool(true)) => unknown("true".to_string()),
            Some(Value::String(text)) if text.trim().is_empty() => default(),
            Some(Value::String(text)) => match SyncMode::parse(text) {
                Some(mode) => known(mode),
                None => unknown(SyncMode::unknown_text(text)),
            },
            Some(Value::Number(number)) => unknown(number.to_string()),
            Some(Value::Sequence(_)) => unknown("(a list)".to_string()),
            Some(Value::Mapping(_)) => unknown("(a mapping)".to_string()),
            Some(Value::Tagged(_)) => unknown("(a tagged value)".to_string()),
        }
    }

    /// Why sync cannot do what `addons.sync` asks, or `None`: a value that is not a
    /// mode. The text is pinned by the shared fixture (`sync_cases`) and is the Python
    /// twin's, byte for byte.
    pub fn sync_problem(&self) -> Option<String> {
        match self.sync_selection().mode {
            Err(raw) => Some(format!(
                "addons.sync: unrecognised value '{raw}' (use none or git); \
                 sync is off until it is fixed"
            )),
            Ok(_) => None,
        }
    }

    /// The tenants the wiki is on for, in name order: the mode is not off AND the
    /// tenant declares a non-blank `vault:`. Empty on an untenanted install and for a
    /// value that is not a mode. An existing but empty vault directory counts.
    pub fn wiki_tenants(&self) -> Vec<&str> {
        let Ok(mode) = self.wiki_selection().mode else {
            return Vec::new();
        };
        self.tenants
            .iter()
            .filter(|(_, tenant)| mode.enabled_for(!tenant.vault.trim().is_empty()))
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// Why the wiki cannot do what `addons.wiki` asks, or `None`: a value that is not
    /// a mode, or `true` while no tenant declares a vault. `auto` with no vault is
    /// silent. The texts are pinned by the shared fixture (`wiki_cases`) and are the
    /// Python twin's, byte for byte.
    pub fn wiki_problem(&self) -> Option<String> {
        match self.wiki_selection().mode {
            Err(raw) => Some(format!(
                "addons.wiki: unrecognised value '{raw}' (use auto, true or false); \
                 the wiki is off until it is fixed"
            )),
            Ok(WikiMode::On)
                if !self
                    .tenants
                    .values()
                    .any(|tenant| !tenant.vault.trim().is_empty()) =>
            {
                Some(
                    "addons.wiki is true but no tenant declares a vault, so the wiki has \
                     nothing to serve"
                        .to_string(),
                )
            }
            Ok(_) => None,
        }
    }

    /// What `addons.rerank` selects. Pure and never fails: a value that names no add-on
    /// comes back as `addon: Err(raw)` and reranking is off.
    ///
    /// A string is trimmed and read exactly (`none`, `llama_cpp`); YAML `false` is
    /// `none`; absent, null and a blank string are the default, `none`.
    pub fn rerank_selection(&self) -> RerankSelection {
        use serde_yaml::Value;
        let known = |addon: RerankAddon| RerankSelection {
            addon: Ok(addon),
            raw: addon.name().to_string(),
            source: RerankSource::Addons,
        };
        let unknown = |raw: String| RerankSelection {
            addon: Err(raw.clone()),
            raw,
            source: RerankSource::Addons,
        };
        let default = || RerankSelection {
            addon: Ok(RerankAddon::DEFAULT),
            raw: RerankAddon::DEFAULT.name().to_string(),
            source: RerankSource::Default,
        };
        match &self.addons.rerank {
            None | Some(Value::Null) => default(),
            Some(Value::Bool(false)) => known(RerankAddon::None),
            Some(Value::Bool(true)) => unknown("true".to_string()),
            Some(Value::String(text)) if text.trim().is_empty() => default(),
            Some(Value::String(text)) => match RerankAddon::parse(text) {
                Some(addon) => known(addon),
                None => unknown(text.trim().to_string()),
            },
            Some(Value::Number(number)) => unknown(number.to_string()),
            Some(Value::Sequence(_)) => unknown("(a list)".to_string()),
            Some(Value::Mapping(_)) => unknown("(a mapping)".to_string()),
            Some(Value::Tagged(_)) => unknown("(a tagged value)".to_string()),
        }
    }

    /// Why `addons.rerank` cannot do what it asks, or `None`: a name no add-on has, or
    /// `llama_cpp` with no `rerank.url`. The texts are pinned by the shared fixture
    /// (`tests/fixtures/addon_rerank.json`) and are the Python twin's, byte for byte.
    pub fn rerank_problem(&self) -> Option<String> {
        match self.rerank_selection().addon {
            Err(raw) => Some(format!(
                "addons.rerank: unknown rerank add-on '{raw}' (known: {}); \
                 reranking is off until it is fixed",
                RerankAddon::ALL.map(RerankAddon::name).join(", ")
            )),
            Ok(RerankAddon::LlamaCpp) if self.rerank.endpoint_url().is_empty() => Some(
                "addons.rerank is llama_cpp but rerank.url is not set; reranking is off \
                 until it is"
                    .to_string(),
            ),
            Ok(_) => None,
        }
    }

    /// Whether recall reranks: [`RerankState::On`] only for a selected add-on with a URL.
    pub fn rerank_state(&self) -> RerankState {
        match (self.rerank_selection().addon, self.rerank_problem()) {
            (_, Some(problem)) => RerankState::Broken(problem),
            (Ok(RerankAddon::LlamaCpp), None) => RerankState::On,
            _ => RerankState::Off,
        }
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.embed.dim == 0 {
            return Err(ConfigError::Invalid(
                "embed.dim must be greater than zero".into(),
            ));
        }
        if !self.embed.url.is_empty() {
            endpoint(&self.embed.url, "embed.url")?;
        }
        if !self.llama_cpp.url.is_empty() {
            endpoint(&self.llama_cpp.url, "llama_cpp.url")?;
        }
        if !self.vector_store.url.is_empty() {
            endpoint(&self.vector_store.url, "vector_store.url")?;
        }
        if !self.rerank.endpoint_url().is_empty() {
            endpoint(self.rerank.endpoint_url(), "rerank.url")?;
        }
        // `embed_endpoint()` documents a fallback to `llama_cpp.url`, so require
        // the *effective* endpoint rather than `embed.url` specifically —
        // rejecting an empty `embed.url` outright contradicted the fallback and
        // made the documented single-endpoint setup unloadable.
        // Through embed_provider() so the check is case-insensitive and sees
        // the same provider the embedding call will actually use.
        if self.embed_provider() == "llama_cpp" && self.embed_endpoint().is_empty() {
            return Err(ConfigError::Invalid(
                "embed.url (or llama_cpp.url) is required for llama_cpp/openai embeddings".into(),
            ));
        }
        if !matches!(
            self.graph.backend.as_str(),
            "sqlite" | "native" | "graphiti_compat"
        ) {
            return Err(ConfigError::Invalid(
                "graph.backend must be sqlite (native and graphiti_compat were removed in 1.5.0)"
                    .into(),
            ));
        }
        // Deliberately NOT rejected here: `graph.backend: native` without the
        // endpoints the Rust sync needs.
        //
        // That check lived here briefly and was a mistake. `validate()` runs on
        // every load, so it did not merely warn about an unwritable index — it
        // made the config unloadable for every Rust consumer, including read-only
        // recall against an already-populated native index, the parity evaluator,
        // and `ENGRAM_GRAPH_BACKEND=graphiti_compat`, which could no longer rescue
        // the install because validation happens before the override is read. A
        // load-time error is the wrong severity for a condition that only affects
        // the nightly writer; the daemon reports it at task time, where the
        // operator can act on it and nothing else breaks.
        // See `task_graph` in daemon/engram-daemon.py.
        if !self.graph.neo4j_http_url.is_empty() {
            endpoint(&self.graph.neo4j_http_url, "graph.neo4j_http_url")?;
        }
        self.validate_tenants()?;
        self.validate_languages()?;
        Ok(())
    }

    /// Whether this install uses tenancy at all.
    ///
    /// An empty `tenants:` map is not a degenerate case, it is the upgrade
    /// path: every existing `engram.yaml` has no such block, and those installs
    /// must keep working exactly as before (slug-scoped, no tenant required).
    /// Once an operator declares even one tenant, `--tenant` becomes mandatory
    /// on every binary — including when only one tenant exists, because
    /// "obviously the only one" is precisely the kind of default that makes a
    /// cross-tenant read possible later.
    pub fn tenancy_enabled(&self) -> bool {
        !self.tenants.is_empty()
    }

    /// Which tenant owns `slug`, if tenancy is in use.
    pub fn tenant_of_slug(&self, slug: &str) -> Option<&str> {
        self.tenants
            .iter()
            .find(|(_, tenant)| tenant.slugs.iter().any(|owned| owned == slug))
            .map(|(name, _)| name.as_str())
    }

    /// Configured slugs that no tenant claims — what the migration has to get
    /// an answer for before it can run.
    pub fn unassigned_slugs<'a>(&self, present: &[&'a str]) -> Vec<&'a str> {
        present
            .iter()
            .copied()
            .filter(|slug| self.tenant_of_slug(slug).is_none())
            .collect()
    }

    /// The languages declared for the store `slug` lives in: its tenant's list if
    /// that tenant declares one, otherwise the config-level list. Empty means
    /// undeclared, and an undeclared store is ranked the way it always was — this
    /// is a declaration the operator makes, not a default this program invents.
    pub fn languages_for_slug(&self, slug: &str) -> &[String] {
        self.tenant_of_slug(slug)
            .and_then(|name| self.tenants.get(name))
            .filter(|tenant| !tenant.languages.is_empty())
            .map(|tenant| tenant.languages.as_slice())
            .unwrap_or(self.languages.as_slice())
    }

    /// A declared language list has to be one this recall can actually use, and it
    /// has to carry the lateral language the vector leg depends on. Both checks are
    /// only made when a list exists: an install that has not declared anything is
    /// not being told it is wrong.
    fn check_languages(&self, path: &str, languages: &[String]) -> Result<(), ConfigError> {
        if languages.is_empty() {
            return Ok(());
        }
        // EXACT spellings, no trimming and no case-insensitive match. The point is
        // that what a consumer reads out of `languages_for_slug` is what was checked:
        // a lenient check that accepts " PT-br " and hands back " PT-br " just moves
        // the bug to the first `== "pt-BR"` comparison.
        for tag in languages {
            if !SUPPORTED_LANGUAGES.contains(&tag.as_str()) {
                return Err(ConfigError::Invalid(format!(
                    "{path} lists '{tag}', and this build has no function-word table for it. \
                     Supported: {} (exactly these spellings).",
                    SUPPORTED_LANGUAGES.join(", ")
                )));
            }
        }
        let mother = languages[0].to_lowercase();
        if mother != "en" && !languages.iter().any(|tag| tag == "en") {
            return Err(ConfigError::Invalid(format!(
                "{path}: a store whose mother tongue is '{mother}' must also list \"en\". \
                 The embedding model bridges English only, so a store with no English text \
                 in it has no vector leg — the words that carry across are names, \
                 identifiers and technical terms."
            )));
        }
        Ok(())
    }

    fn validate_languages(&self) -> Result<(), ConfigError> {
        self.check_languages("languages", &self.languages)?;
        // "Undeclared" is meant for a config written before this key existed. Once the
        // operator has declared it for ANY identity, an identity left undeclared is not
        // inheriting a default — it is the owner's rule ("every identity declares a
        // mother tongue") broken quietly, and the first consumer would rank that store
        // as undeclared without anyone being told.
        let declared_anywhere =
            !self.languages.is_empty() || self.tenants.values().any(|t| !t.languages.is_empty());
        for (name, tenant) in &self.tenants {
            let path = format!("tenants.{name}.languages");
            self.check_languages(&path, &tenant.languages)?;
            if declared_anywhere && self.languages.is_empty() && tenant.languages.is_empty() {
                return Err(ConfigError::Invalid(format!(
                    "{path} declares nothing while another identity does: every identity \
                     declares a mother tongue. Set it here, or once in the top-level \
                     `languages:` for every store this config owns."
                )));
            }
        }
        Ok(())
    }

    fn validate_tenants(&self) -> Result<(), ConfigError> {
        let invalid = |message: String| ConfigError::Invalid(message);
        // slug -> the tenant that claimed it first, so a duplicate names both.
        let mut owners: BTreeMap<&str, &str> = BTreeMap::new();
        let mut vaults: BTreeMap<std::path::PathBuf, &str> = BTreeMap::new();
        for (name, tenant) in &self.tenants {
            if name.trim().is_empty() {
                return Err(invalid("a tenant name may not be empty".into()));
            }
            // Lowercase alphanumerics and dashes only. The name becomes a Qdrant
            // collection suffix and a Neo4j property value, both case-sensitive:
            // allowing `Work` and `work` would make two tenants that look like
            // one in every log line and config listing.
            if let Some(bad) = name
                .chars()
                .find(|ch| !ch.is_ascii_lowercase() && !ch.is_ascii_digit() && *ch != '-')
            {
                return Err(invalid(format!(
                    "tenant '{name}' contains {bad:?}; names may use only lowercase letters, digits and '-'"
                )));
            }
            if name == LEGACY_GRAPH_GROUP {
                return Err(invalid(format!(
                    "tenant name '{name}' is reserved: it is the legacy shared graph group, \
                     so that tenant would read every unmigrated identity's facts"
                )));
            }
            if tenant.slugs.is_empty() && tenant.vault.trim().is_empty() {
                return Err(invalid(format!(
                    "tenant '{name}' owns no slugs and has no vault; it would never serve anything"
                )));
            }
            for slug in &tenant.slugs {
                let slug = slug.trim();
                if slug.is_empty() {
                    return Err(invalid(format!("tenant '{name}' lists an empty slug")));
                }
                if !engram_paths::is_store_component(slug) {
                    return Err(invalid(format!(
                        "tenant '{name}' slug '{slug}' must be one directory name \
                         (no '/', '\\', '.' or '..')"
                    )));
                }
                // THE isolation rule. Two tenants sharing a store is exactly the
                // cross-tenant read this whole model exists to prevent, so it is
                // a config error rather than a last-writer-wins resolution.
                if let Some(first) = owners.insert(slug, name) {
                    return Err(invalid(format!(
                        "slug '{slug}' is claimed by both '{first}' and '{name}'; \
                         a memory store belongs to exactly one tenant"
                    )));
                }
            }
            let vault = tenant.vault.trim();
            if !vault.is_empty() {
                if !Path::new(vault).is_absolute() {
                    return Err(invalid(format!(
                        "tenant '{name}' vault must be an absolute path, got '{vault}'"
                    )));
                }
                // Compared as real paths: `/v` vs `/v/work`, or two names for one
                // directory via a symlink, would let one tenant index the other's
                // files. It must exist now: a path validated before it exists can
                // later be created as a symlink into another tenant's vault.
                let real = Path::new(vault).canonicalize().map_err(|error| {
                    invalid(format!(
                        "tenant '{name}' vault '{vault}' must be an existing directory: {error}"
                    ))
                })?;
                for (other, first) in &vaults {
                    if real.starts_with(other) || other.starts_with(&real) {
                        return Err(invalid(format!(
                            "vault '{vault}' overlaps the vault of '{first}' ({}); \
                             tenant vaults must be disjoint directories",
                            other.display()
                        )));
                    }
                }
                vaults.insert(real, name);
            }
            let subtree = tenant.agent_subtree.trim();
            if subtree.is_empty() {
                return Err(invalid(format!(
                    "tenant '{name}' agent_subtree may not be empty; \
                     it is the only place an agent may write"
                )));
            }
            // A subtree that escapes the vault would make the write boundary
            // meaningless, so reject the shape outright rather than relying on
            // the runtime check in engram-tenant to catch it every time.
            if Path::new(subtree).is_absolute()
                || subtree
                    .split(['/', '\\'])
                    .any(|part| part == ".." || part == "~")
            {
                return Err(invalid(format!(
                    "tenant '{name}' agent_subtree '{subtree}' must be a relative path \
                     inside the vault, with no '..'"
                )));
            }
        }
        Ok(())
    }

    /// The effective embedding provider, matching `engram_llm._embed_provider`:
    /// an explicit `embed.provider` wins (with `openai` an alias for `llama_cpp`),
    /// otherwise Ollama when generating via Ollama, else the CPU fastembed path.
    ///
    /// Case-insensitive, because `engram_llm._embed_provider` lowercases before
    /// matching. Matching case-sensitively here made `provider: OpenAI` resolve to
    /// `llama_cpp` in Python and `fastembed` in Rust — two different embedding
    /// spaces, two different fingerprints, and an index each side believed the
    /// other had corrupted.
    pub fn embed_provider(&self) -> &'static str {
        match self.embed.provider.trim().to_ascii_lowercase().as_str() {
            "openai" | "llama_cpp" => "llama_cpp",
            "ollama" => "ollama",
            "fastembed" => "fastembed",
            _ if self.backend.trim().eq_ignore_ascii_case("ollama") => "ollama",
            _ => "fastembed",
        }
    }

    /// Whether the Rust indexer and native graph sync can serve this config.
    ///
    /// They implement exactly one embedding transport: an OpenAI-compatible
    /// `/v1/embeddings` endpoint. The daemon and save hook used to prefer the Rust
    /// binary whenever it merely existed, so an Ollama or FastEmbed install — both
    /// fully supported configurations — had its indexing routed to a binary that
    /// could not perform it. Callers gate on this and fall back to Python.
    pub fn rust_embedding_supported(&self) -> bool {
        RUST_EMBED_PROVIDERS.contains(&self.embed_provider()) && !self.embed_endpoint().is_empty()
    }

    /// Whether the Rust native graph sync can perform *fact extraction* here.
    ///
    /// Separate from [`Config::rust_embedding_supported`] because the two halves
    /// of a native sync use different services and a config can satisfy one and
    /// not the other: gating on embeddings alone let the sync run with no
    /// generation endpoint at all and fail on the URL parse.
    ///
    /// The requirement is exactly `llama_cpp.url`, which is what the sync's
    /// reasoning client is built from — NOT `backend`. Requiring
    /// `backend: llama_cpp`/`openai` as well looked stricter and was simply wrong:
    /// `backend` selects the *pipeline's* generation backend (the Python
    /// harvest/distill path), while the Rust sync has always used `llama_cpp.url`
    /// directly. A perfectly ordinary `backend: ollama` install with an
    /// OpenAI-compatible `llama_cpp.url` alongside it was working, and that gate
    /// declared it unserviceable.
    pub fn rust_reasoning_supported(&self) -> bool {
        !self.llama_cpp.url.trim().is_empty()
    }

    /// Whether the Rust native graph sync can serve this config at all: it needs
    /// both legs.
    pub fn rust_native_sync_supported(&self) -> bool {
        self.rust_embedding_supported() && self.rust_reasoning_supported()
    }

    /// Where embeddings are requested: `embed.url`, else the generation endpoint.
    pub fn embed_endpoint(&self) -> &str {
        if self.embed.url.is_empty() {
            &self.llama_cpp.url
        } else {
            &self.embed.url
        }
    }

    pub fn embed_timeout_seconds(&self) -> u64 {
        match (self.embed.timeout_seconds, self.llama_cpp.timeout_seconds) {
            (0, 0) => 90,
            (0, fallback) => fallback,
            (configured, _) => configured,
        }
    }

    /// An identity for the embedding space, so a model swap invalidates the index.
    ///
    /// Freshness used to hash only memory content. Switching to a different model
    /// of the SAME dimension therefore left every stored vector looking current:
    /// the UI warned about reindexing, but an ordinary run still skipped every
    /// record, leaving two models' vectors mixed in one collection. Anything that
    /// changes what a vector *means* has to be in here.
    pub fn embedding_space_id(&self) -> String {
        let mut hasher = Sha256::new();
        for part in [
            self.embed_provider(),
            self.embed_endpoint(),
            self.embed.model.as_str(),
            self.embed.query_prefix.as_str(),
            self.embed.document_prefix.as_str(),
        ] {
            hasher.update(part.as_bytes());
            hasher.update([0u8]);
        }
        hasher.update(self.embed.dim.to_le_bytes());
        format!("{:x}", hasher.finalize())[..16].to_string()
    }

    /// Prefix a document before indexing it.
    pub fn document_text(&self, text: &str) -> String {
        format!("{}{}", self.embed.document_prefix, text)
    }

    /// Prefix a query before searching with it.
    pub fn query_text(&self, text: &str) -> String {
        format!("{}{}", self.embed.query_prefix, text)
    }

    /// The text the vector leg sends to the embedder for `query`: the query prefix,
    /// then the query cut to `recall.vector.max_query_chars` ([`truncate_query`]).
    /// The prefix is not counted against the cap. Use this for recall's embedding
    /// only; the keyword leg and the logs keep the whole prompt.
    pub fn embed_query_text(&self, query: &str) -> String {
        self.query_text(truncate_query(query, self.recall.vector.max_query_chars))
    }

    pub fn profiles(&self) -> Vec<ModelProfile> {
        let generation = ModelProfile {
            role: "reasoning",
            provider: self.backend.clone(),
            endpoint: self.llama_cpp.url.clone(),
            model: self.llama_cpp.model.clone(),
            expected_dimension: None,
        };
        let embedding = ModelProfile {
            role: "embedding",
            provider: self.embed.provider.clone(),
            endpoint: self.embed_endpoint().to_string(),
            model: self.embed.model.clone(),
            expected_dimension: Some(self.embed.dim),
        };
        vec![generation, embedding]
    }
}

/// `text` cut to at most `max_chars` characters, on a word boundary when the cut would
/// split a word, and never inside a UTF-8 sequence (the cut is counted in `char`s).
/// The head is kept: a prompt states its request first. `0`, or a text that already
/// fits, comes back whole. Trailing whitespace is trimmed from a cut text. When the
/// first `max_chars` characters hold no whitespace at all (one long token), the cut
/// is made at `max_chars` exactly.
pub fn truncate_query(text: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return text;
    }
    let Some((cut, _)) = text.char_indices().nth(max_chars) else {
        return text; // at most `max_chars` characters
    };
    let head = &text[..cut];
    // Cutting exactly before whitespace already ends on a word.
    let on_boundary = text[cut..].chars().next().is_some_and(char::is_whitespace);
    let kept = if on_boundary {
        head
    } else {
        head.rfind(char::is_whitespace)
            .map_or(head, |space| &head[..space])
    };
    // A text that starts with a long token after blanks must not become empty.
    match kept.trim_end() {
        "" => head,
        kept => kept,
    }
}

fn endpoint(value: &str, name: &str) -> Result<(), ConfigError> {
    let parsed = Url::parse(value)
        .map_err(|_| ConfigError::Invalid(format!("{name} must be an absolute HTTP(S) URL")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ConfigError::Invalid(format!("{name} must use HTTP(S)")));
    }
    // Credentials belong in `api_key`, which is wrapped in `Secret` and redacted
    // on every serialization path. A URL carrying userinfo
    // (`https://user:pass@host/v1`) smuggles a password past all of that: the
    // endpoint is published verbatim by /api/v1/status and the model editor.
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ConfigError::Invalid(format!(
            "{name} must not embed credentials in the URL; use the matching api_key instead"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fixtures name vaults like `/vaults/work`; validation now requires them to
    /// exist, so create each under a private temp root and point the YAML there.
    fn real_vaults(yaml: &str) -> String {
        let root = std::env::temp_dir().join(format!("engram-test-vaults-{}", std::process::id()));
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

    #[test]
    fn llama_cpp_embedding_profile_keeps_its_space() {
        let config: Config = serde_yaml::from_str("backend: llama_cpp\nllama_cpp: {url: http://ai/v1, model: qwen}\nembed: {provider: llama_cpp, url: http://embed/v1, model: bge-m3, dim: 1024}\n").unwrap();
        config.validate().unwrap();
        assert_eq!(config.profiles()[1].expected_dimension, Some(1024));
        assert_eq!(config.profiles()[1].endpoint, "http://embed/v1");
    }

    #[test]
    fn llama_cpp_embeddings_require_an_endpoint() {
        let config: Config =
            serde_yaml::from_str("embed: {provider: llama_cpp, model: bge-m3, dim: 1024}\n")
                .unwrap();
        assert!(config.validate().is_err());
    }

    /// #55 — every identity declares a mother tongue; if it is not English, English
    /// has to be listed as lateral. Enforced when declared, silent when not: the
    /// rule is what an operator commits to, not a default this program invents for
    /// a store it cannot see.
    #[test]
    fn a_declared_mother_tongue_must_carry_english_as_lateral() {
        let load = |yaml: &str| -> Result<Config, ConfigError> {
            let config: Config = serde_yaml::from_str(yaml).unwrap();
            config.validate()?;
            Ok(config)
        };

        // The state every engram.yaml written before this key exists is in.
        let undeclared = load("embed: {url: http://ai/v1, model: m}\n").unwrap();
        assert!(undeclared.languages.is_empty());
        assert!(undeclared.languages_for_slug("-anything").is_empty());

        // English as the mother tongue needs no lateral language.
        assert!(load("languages: [en]\n").is_ok());
        // pt-BR with English lateral is the shape this house runs on.
        let declared = load("languages: [pt-BR, en]\n").unwrap();
        assert_eq!(
            declared.languages_for_slug("-anything"),
            ["pt-BR".to_string(), "en".to_string()]
        );

        // A mother tongue with no English in the store: no vector leg at all.
        for yaml in ["languages: [pt-BR]\n", "languages: [pt-BR, pt-BR]\n"] {
            let error = load(yaml).expect_err("a mother tongue without en must not load");
            assert!(
                error.to_string().contains("must also list \"en\""),
                "the error has to say what is missing: {error}"
            );
        }

        // A language this build cannot rank. Saying so at load time is the point:
        // the alternative is quietly ranking German prompts with a Portuguese list.
        let unsupported = load("languages: [de]\n").expect_err("de has no function words here");
        let message = unsupported.to_string();
        assert!(message.contains("'de'"), "{message}");
        for tag in SUPPORTED_LANGUAGES {
            assert!(
                message.contains(tag),
                "must name what IS supported: {message}"
            );
        }

        // Exact spellings, on purpose: a check that accepted "PT-br" would hand that
        // exact string to the first consumer that compares it against "pt-BR".
        let misspelled = load("languages: [PT-br, EN]\n").expect_err("tags are exact");
        assert!(
            misspelled.to_string().contains("'PT-br'"),
            "must name the tag as written: {misspelled}"
        );

        // Per tenant: the override is what that tenant's stores get, and the error
        // names the tenant rather than a bare path.
        let tenants = load(
            "languages: [pt-BR, en]\n\
             tenants:\n  work:\n    slugs: ['-work']\n    languages: [en]\n  \
             home:\n    slugs: ['-home']\n",
        )
        .unwrap();
        assert_eq!(tenants.languages_for_slug("-work"), ["en".to_string()]);
        assert_eq!(
            tenants.languages_for_slug("-home"),
            ["pt-BR".to_string(), "en".to_string()],
            "a tenant that declares nothing inherits the config-level list"
        );
        let broken = load("tenants:\n  work:\n    slugs: ['-work']\n    languages: [pt-BR]\n")
            .expect_err("the tenant's own list is held to the same rule");
        assert!(
            broken.to_string().contains("tenants.work.languages"),
            "the error has to name which tenant: {broken}"
        );

        // Declaring it for one identity may not leave another undeclared: that is the
        // rule broken quietly, and the first consumer would rank `home` as undeclared
        // without anyone being told.
        let partial = load(
            "tenants:\n  work:\n    slugs: ['-work']\n    languages: [en]\n  \
             home:\n    slugs: ['-home']\n",
        )
        .expect_err("one identity may not declare while another declares nothing");
        assert!(
            partial.to_string().contains("tenants.home.languages"),
            "and it has to name the identity that is missing: {partial}"
        );
        // The same config made valid: a top-level declaration covers everyone who
        // says nothing of their own.
        assert!(
            load(
                "languages: [pt-BR, en]\n\
             tenants:\n  work:\n    slugs: ['-work']\n  home:\n    slugs: ['-home']\n"
            )
            .is_ok()
        );
    }

    #[test]
    fn catalog_includes_the_bge_m3_baseline() {
        assert!(
            recommended_embedders()
                .iter()
                .any(|item| item.id == "bge-m3" && item.dimension == 1024)
        );
    }

    /// An install with no `graph:` block gets the SQLite graph. A config that still
    /// says `native` or `graphiti_compat` loads (the migration tool needs it to) but
    /// is reported as legacy.
    #[test]
    fn a_missing_graph_block_is_sqlite_and_old_values_are_legacy() {
        let config: Config = serde_yaml::from_str("backend: ollama\n").unwrap();
        assert_eq!(config.graph.backend, "sqlite");
        for old in ["native", "graphiti_compat"] {
            let config: Config =
                serde_yaml::from_str(&format!("backend: ollama\ngraph: {{backend: {old}}}\n"))
                    .unwrap();
            assert!(config.validate().is_ok(), "{old} must still load");
            assert!(Graph::is_legacy(&config.graph.backend));
        }
        assert!(!Graph::is_legacy("sqlite"));
        assert!(config.local_enabled, "the master switch defaults on");
        assert!(config.recall.inject.enabled);
        assert_eq!(config.recall.inject.timeout_ms, 2500);
        assert_eq!(config.recall.inject.k, 4);
    }

    #[test]
    fn the_injection_floor_is_off_unless_a_sane_cosine_is_set() {
        let floor = |yaml: &str| {
            serde_yaml::from_str::<Config>(yaml)
                .unwrap()
                .recall
                .inject
                .floor()
        };
        assert_eq!(floor("backend: ollama\n"), None);
        for off in ["0", "-0.2", "1", "45"] {
            assert_eq!(
                floor(&format!("recall: {{inject: {{min_cosine: {off}}}}}\n")),
                None,
                "{off}"
            );
        }
        assert_eq!(
            floor("recall: {inject: {min_cosine: 0.45}}\n"),
            Some((0.45, FloorMode::Shadow))
        );
        assert_eq!(
            floor("recall: {inject: {min_cosine: 0.45, floor_mode: enforce}}\n"),
            Some((0.45, FloorMode::Enforce))
        );
        // A typo is shadow, not an unloadable config.
        assert_eq!(
            floor("recall: {inject: {min_cosine: 0.45, floor_mode: enforced}}\n"),
            Some((0.45, FloorMode::Shadow))
        );
        assert!(
            !serde_yaml::from_str::<Config>("backend: ollama\n")
                .unwrap()
                .recall
                .graphiti_fuse
        );
    }

    fn from_yaml(yaml: &str) -> Config {
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        config.validate().expect("the config must load");
        config
    }

    fn source_name(source: GraphSource) -> &'static str {
        match source {
            GraphSource::Env => "env",
            GraphSource::Addons => "addons",
            GraphSource::GraphBackend => "graph_backend",
            GraphSource::Default => "default",
        }
    }

    fn alias_fixture() -> serde_json::Value {
        serde_json::from_str(include_str!("../../../tests/fixtures/addon_aliases.json")).unwrap()
    }

    /// `install.sh` writes a fresh engram.yaml from the shipped example. It must load,
    /// and it must select the built-in graph by name rather than by default or by a
    /// legacy backend (the example used to say `graphiti_compat`).
    #[test]
    fn the_shipped_example_selects_sqlite() {
        let config = from_yaml(include_str!("../../../engram.yaml.example"));
        assert_eq!(config.addons.graph.as_deref(), Some("sqlite"));
        assert!(config.addons.unknown.is_empty(), "{:?}", config.addons);
        assert_eq!(
            config.graph.backend, "sqlite",
            "the example sets no graph.backend"
        );
        // The wiki switch ships as `auto` (written, not defaulted): on only where a
        // tenant declares a vault, and the example declares none.
        let wiki = config.wiki_selection();
        assert_eq!(wiki.mode, Ok(WikiMode::Auto));
        assert_eq!(wiki.raw, "auto");
        assert_eq!(wiki.source, WikiSource::Addons);
        assert_eq!(config.wiki_problem(), None);
        assert!(config.wiki_tenants().is_empty());
        let selection = config.graph_selection_from(None);
        assert_eq!(selection.addon, Ok(GraphAddon::Sqlite));
        assert_eq!(selection.source, GraphSource::Addons);
        // ... and the environment still overrides it.
        let selection = config.graph_selection_from(Some("graphiti"));
        assert_eq!(selection.addon, Ok(GraphAddon::Graphiti));
        assert_eq!(selection.source, GraphSource::Env);
    }

    /// The file every install has today: no `addons:` block, so nothing changes.
    #[test]
    fn no_addons_block_changes_nothing() {
        let config = from_yaml("backend: ollama\n");
        assert!(config.addons.is_empty());
        assert_eq!(config.addons, Addons::default());
        let selection = config.graph_selection_from(None);
        assert_eq!(selection.addon, Ok(GraphAddon::Sqlite));
        assert_eq!(selection.raw, "sqlite");
        assert_eq!(selection.source, GraphSource::Default);
        for rendered in [
            serde_json::to_string(&config).unwrap(),
            serde_yaml::to_string(&config).unwrap(),
        ] {
            assert!(
                !rendered.contains("addons"),
                "unexpected addons in {rendered}"
            );
        }
        assert_eq!(config.graph.backend, "sqlite", "graph.backend is untouched");
    }

    /// The precedence rule and the alias table are pinned by one fixture that the
    /// Python helper reads too.
    #[test]
    fn selection_cases_match_the_shared_fixture() {
        let fixture = alias_fixture();
        let cases = fixture["selection_cases"].as_array().unwrap();
        assert!(!cases.is_empty());
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let config = from_yaml(case["yaml"].as_str().unwrap());
            let selection = config.graph_selection_from(case["env"].as_str());
            assert_eq!(
                selection.raw,
                case["expected_raw"].as_str().unwrap(),
                "{name}"
            );
            assert_eq!(
                selection.addon.as_ref().ok().map(|addon| addon.name()),
                case["expected_addon"].as_str(),
                "{name}"
            );
            if let Err(raw) = &selection.addon {
                assert_eq!(raw, &selection.raw, "{name}");
            }
            assert_eq!(
                source_name(selection.source),
                case["expected_source"].as_str().unwrap(),
                "{name}"
            );
        }
    }

    /// Every name the fixture rejects must stay unresolved through the config path
    /// (an empty or blank value is "unset" and falls through instead).
    #[test]
    fn rejected_spellings_never_select_an_addon() {
        for spelling in alias_fixture()["rejected_spellings"].as_array().unwrap() {
            let spelling = spelling.as_str().unwrap();
            let config = from_yaml(&format!(
                "backend: ollama\naddons: {{graph: {}}}\n",
                serde_json::to_string(spelling).unwrap()
            ));
            let selection = config.graph_selection_from(None);
            if spelling.trim().is_empty() {
                assert_eq!(selection.source, GraphSource::Default, "{spelling:?}");
                assert_eq!(selection.addon, Ok(GraphAddon::Sqlite), "{spelling:?}");
            } else {
                assert_eq!(selection.addon, Err(spelling.to_string()), "{spelling:?}");
            }
        }
    }

    /// `graph.backend` keeps its 1.9.x vocabulary, so a 2.0-written config still loads
    /// on 1.9.x and `pre-2.0-local`. The new names live under `addons.graph`.
    #[test]
    fn graph_backend_still_rejects_names_outside_the_1_9_vocabulary() {
        for new in ["graphiti", "neo4j", "Native", "kuzu", ""] {
            let config: Config =
                serde_yaml::from_str(&format!("backend: ollama\ngraph: {{backend: '{new}'}}\n"))
                    .unwrap();
            assert!(
                config.validate().is_err(),
                "graph.backend: {new:?} must not load"
            );
        }
        for old in ["sqlite", "native", "graphiti_compat"] {
            from_yaml(&format!("backend: ollama\ngraph: {{backend: {old}}}\n"));
        }
        // ...and the same names are fine under addons.graph.
        for new in ["graphiti", "neo4j", "sqlite"] {
            from_yaml(&format!("backend: ollama\naddons: {{graph: {new}}}\n"));
        }
    }

    #[test]
    fn an_unknown_addons_graph_value_loads_and_is_reported() {
        let config = from_yaml("backend: ollama\naddons: {graph: kuzu}\n");
        assert_eq!(config.addons.graph.as_deref(), Some("kuzu"));
        let selection = config.graph_selection_from(None);
        assert_eq!(selection.addon, Err("kuzu".to_string()));
        assert_eq!(selection.source, GraphSource::Addons);
        // an unknown environment value is just as non-fatal
        let selection = config.graph_selection_from(Some("memgraph"));
        assert_eq!(selection.addon, Err("memgraph".to_string()));
        assert_eq!(selection.source, GraphSource::Env);
    }

    #[test]
    fn unknown_keys_under_addons_load_and_are_listed() {
        let config = from_yaml(
            "backend: ollama\naddons: {wiki: auto, graph: neo4j, llm: {a: 1}, grph: graphiti}\n",
        );
        assert_eq!(config.addons.graph.as_deref(), Some("neo4j"));
        // `wiki` is a known key now: it is read, not listed as unknown.
        assert_eq!(config.addons.unknown, ["grph", "llm"]);
        assert_eq!(
            config.addons.wiki,
            Some(serde_yaml::Value::String("auto".into()))
        );
        assert!(!config.addons.is_empty());
        // a misspelt key selects nothing
        assert_eq!(
            config.graph_selection_from(None).addon,
            Ok(GraphAddon::Neo4j)
        );
        let misspelt = from_yaml("backend: ollama\naddons: {grph: graphiti}\n");
        assert_eq!(misspelt.addons.graph, None);
        assert_eq!(misspelt.addons.unknown, ["grph"]);
        assert_eq!(
            misspelt.graph_selection_from(None).source,
            GraphSource::Default
        );
    }

    fn wiki_source_name(source: WikiSource) -> &'static str {
        match source {
            WikiSource::Addons => "addons",
            WikiSource::Default => "default",
        }
    }

    /// `addons.observe` is a set of names; the rows are the ones tests/test_observe_config.py
    /// reads against `engram_addons.py`.
    #[test]
    fn observe_cases_match_the_shared_fixture() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/fixtures/observe_cases.json"))
                .unwrap();
        let strings = |value: &serde_json::Value| -> Vec<String> {
            value
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item.as_str().unwrap().to_string())
                .collect()
        };
        let cases = fixture["cases"].as_array().unwrap();
        assert!(cases.len() >= 20);
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let config = from_yaml(case["yaml"].as_str().unwrap());
            let selection = config.observe_selection();
            let enabled: Vec<String> = selection
                .enabled
                .iter()
                .map(|addon| addon.name().to_string())
                .collect();
            assert_eq!(enabled, strings(&case["expected_enabled"]), "{name}");
            assert_eq!(
                selection.unknown,
                strings(&case["expected_unknown"]),
                "{name}"
            );
            let source = match selection.source {
                ObserveSource::Addons => "addons",
                ObserveSource::Default => "default",
            };
            assert_eq!(source, case["expected_source"].as_str().unwrap(), "{name}");
            assert_eq!(
                config.observe_problem().as_deref(),
                case["expected_problem"].as_str(),
                "{name}"
            );
        }
    }

    /// Off unless asked, and asking never makes a config unloadable.
    #[test]
    fn observe_defaults_to_nothing_and_round_trips() {
        let config = from_yaml("backend: ollama\n");
        assert_eq!(config.observe_selection(), ObserveSelection::default());
        assert!(!config.observe_selection().has(ObserveAddon::Log));
        assert_eq!(config.observe_problem(), None);
        let config = from_yaml("backend: ollama\naddons: {observe: [log, prometheus]}\n");
        assert!(!config.addons.is_empty());
        assert!(config.addons.unknown.is_empty(), "observe is a known key");
        let rendered = serde_yaml::to_string(&config).unwrap();
        assert!(rendered.contains("observe"), "{rendered}");
        let again: Config = serde_yaml::from_str(&rendered).unwrap();
        assert_eq!(again.observe_selection(), config.observe_selection());
    }

    /// The word table, the problem texts and the per-tenant result are pinned by the
    /// rows tests/test_addons_config.py reads against `engram_addons.py`.
    #[test]
    fn wiki_cases_match_the_shared_fixture() {
        let fixture = alias_fixture();
        let cases = fixture["wiki_cases"].as_array().unwrap();
        assert!(cases.len() >= 30, "{}", cases.len());
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let config = from_yaml(&real_vaults(case["yaml"].as_str().unwrap()));
            let selection = config.wiki_selection();
            assert_eq!(
                selection.raw,
                case["expected_raw"].as_str().unwrap(),
                "{name}"
            );
            assert_eq!(
                selection.mode.as_ref().ok().map(|mode| mode.name()),
                case["expected_mode"].as_str(),
                "{name}"
            );
            if let Err(raw) = &selection.mode {
                assert_eq!(raw, &selection.raw, "{name}");
            }
            assert_eq!(
                wiki_source_name(selection.source),
                case["expected_source"].as_str().unwrap(),
                "{name}"
            );
            let expected: Vec<&str> = case["expected_tenants"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tenant| tenant.as_str().unwrap())
                .collect();
            assert_eq!(config.wiki_tenants(), expected, "{name}");
            assert_eq!(
                config.wiki_problem().as_deref(),
                case["expected_problem"].as_str(),
                "{name}"
            );
        }
    }

    fn rerank_fixture() -> serde_json::Value {
        serde_json::from_str(include_str!("../../../tests/fixtures/addon_rerank.json")).unwrap()
    }

    #[test]
    fn rerank_cases_match_the_shared_fixture() {
        let fixture = rerank_fixture();
        let cases = fixture["cases"].as_array().unwrap();
        assert!(cases.len() >= 15, "{}", cases.len());
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let config = from_yaml(case["yaml"].as_str().unwrap());
            let selection = config.rerank_selection();
            assert_eq!(
                selection.raw,
                case["expected_raw"].as_str().unwrap(),
                "{name}"
            );
            assert_eq!(
                selection.addon.as_ref().ok().map(|addon| addon.name()),
                case["expected_addon"].as_str(),
                "{name}"
            );
            if let Err(raw) = &selection.addon {
                assert_eq!(raw, &selection.raw, "{name}");
            }
            assert_eq!(
                match selection.source {
                    RerankSource::Addons => "addons",
                    RerankSource::Default => "default",
                },
                case["expected_source"].as_str().unwrap(),
                "{name}"
            );
            assert_eq!(
                config.rerank_problem().as_deref(),
                case["expected_problem"].as_str(),
                "{name}"
            );
            // the state is the problem or the selection, nothing else
            match (config.rerank_problem(), selection.addon) {
                (Some(problem), _) => {
                    assert_eq!(
                        config.rerank_state(),
                        RerankState::Broken(problem),
                        "{name}"
                    )
                }
                (None, Ok(RerankAddon::LlamaCpp)) => {
                    assert_eq!(config.rerank_state(), RerankState::On, "{name}")
                }
                (None, _) => assert_eq!(config.rerank_state(), RerankState::Off, "{name}"),
            }
        }
    }

    /// Nothing changes for a config that never mentions reranking, and an `addons:`
    /// block that does is kept as written when the config is saved.
    #[test]
    fn rerank_defaults_keep_todays_behaviour_and_round_trip() {
        let config = from_yaml("backend: ollama\n");
        assert_eq!(config.rerank_state(), RerankState::Off);
        assert!(config.rerank.is_default());
        assert_eq!(config.rerank.candidates(), 12);
        assert_eq!(
            config.rerank.timeout(),
            std::time::Duration::from_millis(800)
        );
        assert_eq!(config.rerank.doc_chars(), 1800);
        assert_eq!(config.rerank.min_score(), None);
        // defaults are not written back out: a save leaves the file as it was
        let saved = serde_yaml::to_string(&config).unwrap();
        assert!(!saved.contains("rerank"), "{saved}");
        assert!(config.addons.is_empty());

        let config = from_yaml(
            "backend: ollama\naddons: {rerank: llama_cpp}\n\
             rerank: {url: 'http://127.0.0.1:8082', model: m, candidates: 8, timeout_ms: 300, \
             min_score: -2.5, doc_chars: 900, api_key: sekrit}\n",
        );
        assert_eq!(config.rerank_state(), RerankState::On);
        assert_eq!(config.rerank.candidates(), 8);
        assert_eq!(
            config.rerank.timeout(),
            std::time::Duration::from_millis(300)
        );
        assert_eq!(config.rerank.doc_chars(), 900);
        assert_eq!(config.rerank.min_score(), Some(-2.5));
        let saved = serde_yaml::to_string(&config).unwrap();
        assert!(saved.contains("rerank: llama_cpp"), "{saved}");
        assert!(saved.contains("min_score: -2.5"), "{saved}");
        assert!(!saved.contains("sekrit"), "the api key never serialises");
        assert!(!format!("{:?}", config.rerank).contains("sekrit"));
    }

    /// A nonsense number is the default or the nearest sane value, never a reranker
    /// that scores nothing; a bad URL is a load error like every other endpoint.
    #[test]
    fn rerank_numbers_are_clamped_and_the_url_is_validated() {
        let config =
            from_yaml("rerank: {candidates: 0, timeout_ms: 0, doc_chars: 0, min_score: .nan}\n");
        assert_eq!(config.rerank.candidates(), 12);
        assert_eq!(
            config.rerank.timeout(),
            std::time::Duration::from_millis(800)
        );
        assert_eq!(config.rerank.doc_chars(), 1800);
        assert_eq!(config.rerank.min_score(), None);
        let config = from_yaml("rerank: {candidates: 5000, doc_chars: 5}\n");
        assert_eq!(config.rerank.candidates(), RERANK_MAX_CANDIDATES);
        assert_eq!(config.rerank.doc_chars(), RERANK_MIN_DOC_CHARS);

        for bad in ["not a url", "ftp://host/x", "http://user:pw@host:1"] {
            let config: Config =
                serde_yaml::from_str(&format!("rerank: {{url: '{bad}'}}\n")).unwrap();
            assert!(config.validate().is_err(), "{bad}");
        }
        // the reranker's own url may be a bare host:port: no /v1 is required here
        from_yaml("rerank: {url: 'http://127.0.0.1:8082'}\n");
    }

    /// An `addons.rerank` of any shape loads: the config is never unloadable for it.
    #[test]
    fn any_addons_rerank_value_loads() {
        for value in ["3", "[a, b]", "{a: b}", "1.5", "true", "''", "~", "bogus"] {
            let config = from_yaml(&format!("addons: {{rerank: {value}}}\n"));
            assert!(matches!(
                config.rerank_state(),
                RerankState::Off | RerankState::Broken(_)
            ));
        }
        let config = from_yaml("addons: {rerank: bogus, future_key: 1}\n");
        assert_eq!(config.addons.unknown, ["future_key"]);
    }

    /// `addons.sync` is read from the same rows tests/test_addons_config.py reads against
    /// `engram_addons.py`.
    #[test]
    fn sync_cases_match_the_shared_fixture() {
        let fixture = alias_fixture();
        let cases = fixture["sync_cases"].as_array().unwrap();
        assert!(cases.len() >= 15, "{}", cases.len());
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let config = from_yaml(case["yaml"].as_str().unwrap());
            let selection = config.sync_selection();
            assert_eq!(
                selection.raw,
                case["expected_raw"].as_str().unwrap(),
                "{name}"
            );
            assert_eq!(
                selection.mode.as_ref().ok().map(|mode| mode.name()),
                case["expected_mode"].as_str(),
                "{name}"
            );
            if let Err(raw) = &selection.mode {
                assert_eq!(raw, &selection.raw, "{name}");
            }
            let source = match selection.source {
                SyncSource::Addons => "addons",
                SyncSource::Default => "default",
            };
            assert_eq!(source, case["expected_source"].as_str().unwrap(), "{name}");
            assert_eq!(
                config.sync_problem().as_deref(),
                case["expected_problem"].as_str(),
                "{name}"
            );
            // never a load error, never an unknown key
            assert!(config.addons.unknown.is_empty(), "{name}");
        }
    }

    /// The value is kept as written (a save round-trips it), and an absent or null
    /// key adds nothing to the rendered config.
    #[test]
    fn the_sync_value_round_trips_as_written() {
        for yaml in [
            "addons: {sync: git}\n",
            "addons: {sync: none}\n",
            "addons: {sync: off}\n",
            "addons: {sync: false}\n",
            "addons: {sync: [a]}\n",
            "addons: {graph: sqlite, wiki: auto, sync: git}\n",
        ] {
            let config = from_yaml(&format!("backend: ollama\n{yaml}"));
            assert!(config.addons.sync.is_some(), "{yaml}");
            assert!(!config.addons.is_empty(), "{yaml}");
            let rendered = serde_yaml::to_string(&config).unwrap();
            let again: Config = serde_yaml::from_str(&rendered).unwrap();
            assert_eq!(again.addons, config.addons, "{yaml}");
        }
        let absent = from_yaml("backend: ollama\naddons: {sync: null}\n");
        assert_eq!(absent.addons.sync, None);
        assert!(absent.addons.is_empty());
    }

    /// Unknown never fails the load: the config loads, the wiki is off everywhere
    /// and the problem is reported. A number, a list and a mapping load too, so a
    /// later 2.x can change the value's shape without taking recall down here.
    #[test]
    fn a_non_word_value_loads_with_the_wiki_off() {
        for (value, raw) in [
            ("3", "3"),
            ("[auto]", "(a list)"),
            ("{enabled: true}", "(a mapping)"),
            ("maybe", "maybe"),
            ("Auto", "Auto"),
        ] {
            let yaml = format!(
                "backend: ollama\naddons: {{wiki: {value}}}\ntenants:\n  t:\n    vault: /vaults/t\n"
            );
            let config = from_yaml(&real_vaults(&yaml));
            let selection = config.wiki_selection();
            assert_eq!(selection.mode, Err(raw.to_string()), "{value}");
            assert_eq!(selection.raw, raw, "{value}");
            assert_eq!(selection.source, WikiSource::Addons, "{value}");
            assert!(config.wiki_tenants().is_empty(), "{value}");
            let problem = config.wiki_problem().expect(value);
            assert!(problem.contains(raw), "{problem}");
            assert!(config.addons.unknown.is_empty(), "{value}");
        }
    }

    /// The value is kept as written, so a save round-trips it, and an absent or
    /// null key adds nothing to the rendered config.
    #[test]
    fn the_wiki_value_round_trips_as_written() {
        for yaml in [
            "addons: {wiki: yes}\n",
            "addons: {wiki: 'Off'}\n",
            "addons: {wiki: false}\n",
            "addons: {wiki: 3}\n",
            "addons: {wiki: [a, b]}\n",
            "addons: {graph: sqlite, wiki: auto}\n",
        ] {
            let config = from_yaml(&format!("backend: ollama\n{yaml}"));
            assert!(config.addons.wiki.is_some(), "{yaml}");
            assert!(!config.addons.is_empty(), "{yaml}");
            let rendered = serde_yaml::to_string(&config).unwrap();
            let again: Config = serde_yaml::from_str(&rendered).unwrap();
            assert_eq!(again.addons, config.addons, "{yaml}: {rendered}");
            assert_eq!(again.wiki_selection(), config.wiki_selection(), "{yaml}");
        }
        for yaml in ["addons: {wiki: ~}\n", "addons:\n  wiki:\n", "addons: {}\n"] {
            let config = from_yaml(&format!("backend: ollama\n{yaml}"));
            assert_eq!(config.addons.wiki, None, "{yaml}");
            assert!(config.addons.is_empty(), "{yaml}");
            assert!(
                !serde_yaml::to_string(&config).unwrap().contains("addons"),
                "{yaml}"
            );
        }
    }

    /// `addons.wiki` is the one typed-nothing key: it never makes a config
    /// unloadable, whatever it holds, while `addons.graph` still does.
    #[test]
    fn addons_wiki_accepts_any_yaml_value_but_graph_stays_typed() {
        for value in ["~", "3", "1.5", "[a]", "{a: 1}", "'x'", "true", "'  '"] {
            serde_yaml::from_str::<Config>(&format!("addons: {{wiki: {value}}}\n"))
                .unwrap_or_else(|error| panic!("{value}: {error}"));
        }
        assert!(serde_yaml::from_str::<Config>("addons: {graph: 3, wiki: auto}\n").is_err());
    }

    #[test]
    fn an_empty_or_null_addons_block_is_the_default() {
        for yaml in [
            "backend: ollama\naddons:\n",
            "backend: ollama\naddons: {}\n",
            "backend: ollama\naddons: ~\n",
            "backend: ollama\naddons: {graph: null}\n",
            "backend: ollama\n",
        ] {
            let config = from_yaml(yaml);
            assert_eq!(config.addons, Addons::default(), "{yaml:?}");
            assert_eq!(
                config.graph_selection_from(None).addon,
                Ok(GraphAddon::Sqlite),
                "{yaml:?}"
            );
        }
    }

    /// `addons.graph` is typed like every other key: a non-string is a parse error,
    /// not a silent default.
    #[test]
    fn a_non_string_addons_graph_is_a_type_error() {
        for yaml in [
            "addons: {graph: 3}\n",
            "addons: {graph: [sqlite]}\n",
            "addons: sqlite\n",
        ] {
            assert!(
                serde_yaml::from_str::<Config>(yaml).is_err(),
                "{yaml:?} must not parse"
            );
        }
    }

    /// The malformed `addons:` shapes the Python helper must report too: the same rows
    /// (tests/fixtures/addon_aliases.json `unloadable_cases`) are read by
    /// tests/test_addons_config.py against `engram_addons.config_error`.
    #[test]
    fn the_shared_unloadable_cases_do_not_load() {
        let fixture = alias_fixture();
        let cases = fixture["unloadable_cases"].as_array().unwrap();
        assert!(cases.len() >= 20, "{}", cases.len());
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let yaml = case["yaml"].as_str().unwrap();
            // Either serde refuses the shape or `validate()` refuses the value.
            let loaded = serde_yaml::from_str::<Config>(yaml)
                .map_err(|e| e.to_string())
                .and_then(|config| config.validate().map_err(|e| e.to_string()));
            assert!(loaded.is_err(), "{name}: {yaml:?} must not load");
        }
    }

    /// `addons.vector` is typed like `addons.graph`, and an unknown name loads.
    #[test]
    fn the_shared_vector_cases_select_and_the_unloadable_ones_do_not_load() {
        let fixture = alias_fixture();
        let cases = fixture["vector_selection_cases"].as_array().unwrap();
        assert!(cases.len() >= 8);
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let config = from_yaml(case["yaml"].as_str().unwrap());
            let selection = config.vector_selection();
            assert_eq!(
                selection.raw,
                case["expected_raw"].as_str().unwrap(),
                "{name}"
            );
            assert_eq!(
                selection.addon.as_ref().ok().map(|addon| addon.name()),
                case["expected_addon"].as_str(),
                "{name}"
            );
            let source = match selection.source {
                VectorSource::Addons => "addons",
                VectorSource::Default => "default",
            };
            assert_eq!(source, case["expected_source"].as_str().unwrap(), "{name}");
            assert_eq!(
                selection.refusal().is_some(),
                selection.addon.is_err(),
                "{name}"
            );
        }
        for case in fixture["vector_unloadable_cases"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let yaml = case["yaml"].as_str().unwrap();
            assert!(
                serde_yaml::from_str::<Config>(yaml).is_err(),
                "{name}: {yaml:?} must not load"
            );
        }
    }

    /// Nothing says anything about the vector store: it is Qdrant, as before 2.1, and the
    /// config file is not rewritten with a vector key.
    #[test]
    fn the_vector_store_defaults_to_qdrant_and_round_trips() {
        let config = from_yaml("backend: ollama\n");
        let selection = config.vector_selection();
        assert_eq!(selection.addon, Ok(VectorAddon::Qdrant));
        assert_eq!(selection.source, VectorSource::Default);
        assert!(!serde_yaml::to_string(&config).unwrap().contains("addons"));

        let config = from_yaml("backend: ollama\naddons: {graph: neo4j, vector: sqlite}\n");
        let again: Config = serde_yaml::from_str(&serde_yaml::to_string(&config).unwrap()).unwrap();
        assert_eq!(again.addons, config.addons);
        assert_eq!(again.vector_selection().addon, Ok(VectorAddon::Sqlite));
        assert!(config.addons.unknown.is_empty());
    }

    /// The hint names the value as written and the two that work.
    #[test]
    fn an_unknown_vector_add_on_loads_and_says_what_to_write() {
        let config = from_yaml("backend: ollama\naddons: {vector: pgvector}\n");
        let selection = config.vector_selection();
        assert_eq!(selection.addon, Err("pgvector".to_string()));
        let hint = selection.refusal().unwrap();
        assert!(hint.contains("unknown vector add-on 'pgvector'"), "{hint}");
        assert!(hint.contains("known: qdrant, sqlite"), "{hint}");
        assert!(hint.contains("addons.vector: sqlite"), "{hint}");
        // byte for byte the text the Python twin prints (tests/test_addons_config.py)
        let template = alias_fixture()["vector_unknown_hint"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(hint, template.replace("{raw}", "pgvector"));
    }

    #[test]
    fn addons_graph_round_trips_and_wins_over_graph_backend() {
        let config = from_yaml("addons: {graph: graphiti}\ngraph: {backend: native}\n");
        let rendered = serde_yaml::to_string(&config).unwrap();
        let again: Config = serde_yaml::from_str(&rendered).unwrap();
        assert_eq!(again.addons, config.addons);
        assert_eq!(
            config.graph.backend, "native",
            "the legacy key is kept as written"
        );
        let selection = config.graph_selection_from(None);
        assert_eq!(selection.addon, Ok(GraphAddon::Graphiti));
        assert_eq!(selection.source, GraphSource::Addons);
    }

    #[test]
    fn rust_indexing_is_only_claimed_for_providers_it_implements() {
        let openai: Config =
            serde_yaml::from_str("embed: {provider: llama_cpp, url: http://e/v1, dim: 1024}\n")
                .unwrap();
        assert!(openai.rust_embedding_supported());

        for yaml in [
            "embed: {provider: ollama, dim: 768}\n",
            "embed: {provider: fastembed, dim: 768}\n",
            // auto-selected: no provider named at all
            "backend: ollama\n",
            // llama_cpp with no endpoint cannot be served either
            "embed: {provider: llama_cpp, dim: 1024}\n",
        ] {
            let config: Config = serde_yaml::from_str(yaml).unwrap();
            assert!(
                !config.rust_embedding_supported(),
                "claimed support for {yaml:?} (provider {})",
                config.embed_provider()
            );
        }
    }

    #[test]
    fn embedding_space_changes_with_anything_that_changes_a_vector() {
        let base: Config = serde_yaml::from_str(
            "embed: {provider: llama_cpp, url: http://e/v1, model: bge-m3, dim: 1024}\n",
        )
        .unwrap();
        let id = base.embedding_space_id();

        // same dimension, different model — the case content hashing missed
        let other_model: Config = serde_yaml::from_str(
            "embed: {provider: llama_cpp, url: http://e/v1, model: qwen3-embedding-0.6b, dim: 1024}\n",
        )
        .unwrap();
        assert_ne!(id, other_model.embedding_space_id());

        for yaml in [
            "embed: {provider: llama_cpp, url: http://other/v1, model: bge-m3, dim: 1024}\n",
            "embed: {provider: llama_cpp, url: http://e/v1, model: bge-m3, dim: 768}\n",
            "embed: {provider: llama_cpp, url: http://e/v1, model: bge-m3, dim: 1024, query_prefix: 'query: '}\n",
            "embed: {provider: llama_cpp, url: http://e/v1, model: bge-m3, dim: 1024, document_prefix: 'passage: '}\n",
        ] {
            let changed: Config = serde_yaml::from_str(yaml).unwrap();
            assert_ne!(
                id,
                changed.embedding_space_id(),
                "space unchanged for {yaml:?}"
            );
        }

        // and it is stable for an identical configuration
        let same: Config = serde_yaml::from_str(
            "embed: {provider: openai, url: http://e/v1, model: bge-m3, dim: 1024}\n",
        )
        .unwrap();
        assert_eq!(id, same.embedding_space_id(), "openai aliases to llama_cpp");
    }

    /// The Rust and Python fingerprints must be byte-identical.
    ///
    /// Both implementations write freshness state for the SAME Qdrant collection,
    /// so if they disagreed each would see the other's records as belonging to a
    /// foreign space and re-embed everything on every run, forever. A literal
    /// digest pinned from both sides is the only form of this check that cannot
    /// drift: `tests/test_embed_space.py` asserts the same constant.
    /// Credentials belong in `api_key`, which is wrapped in `Secret`. A URL
    /// carrying userinfo smuggled a password past all of that — the endpoint is
    /// published verbatim by /api/v1/status and the model editor, so the one
    /// field guaranteed to be visible became a credential channel.
    #[test]
    fn urls_may_not_carry_credentials() {
        for yaml in [
            "embed: {provider: llama_cpp, url: 'https://user:pass@host/v1', dim: 1024}\n",
            "embed: {provider: llama_cpp, url: 'https://token@host/v1', dim: 1024}\n",
            "llama_cpp: {url: 'https://user:pass@host/v1'}\nembed: {dim: 1024}\n",
            "vector_store: {url: 'http://user:pass@host:6333'}\nembed: {dim: 1024}\n",
        ] {
            let config: Config = serde_yaml::from_str(yaml).unwrap();
            let error = config
                .validate()
                .expect_err(&format!("accepted credentials in {yaml:?}"));
            assert!(
                format!("{error}").contains("must not embed credentials"),
                "{error}"
            );
        }
        // the same URLs without userinfo are fine
        let clean: Config = serde_yaml::from_str(
            "embed: {provider: llama_cpp, url: 'https://host/v1', dim: 1024}\n",
        )
        .unwrap();
        clean.validate().unwrap();
    }

    /// Native sync needs an embedding endpoint AND a generation endpoint.
    ///
    /// Gating on embeddings alone let the sync run with no generation endpoint and
    /// fail on the URL parse. The requirement is `llama_cpp.url` specifically —
    /// what the sync's reasoning client is actually built from — and NOT
    /// `backend`, which selects the Python pipeline's generation backend. A first
    /// attempt at this gate required both and wrongly declared an ordinary
    /// `backend: ollama` install with an OpenAI-compatible `llama_cpp.url`
    /// unserviceable.
    #[test]
    fn native_sync_requires_an_endpoint_for_each_half() {
        let embed_ok = "embed: {provider: llama_cpp, url: 'http://e/v1', dim: 1024}";

        for backend in ["llama_cpp", "openai", "ollama", "claude"] {
            let config: Config = serde_yaml::from_str(&format!(
                "backend: {backend}\nllama_cpp: {{url: 'http://g/v1'}}\n{embed_ok}\n"
            ))
            .unwrap();
            assert!(
                config.rust_native_sync_supported(),
                "backend {backend:?} has both endpoints and must be serviceable:                  `backend` is the Python pipeline's generation choice, not the                  endpoint this sync extracts against"
            );
        }

        // No generation endpoint: the half that would fail on a URL parse.
        let no_generation: Config =
            serde_yaml::from_str(&format!("backend: llama_cpp\n{embed_ok}\n")).unwrap();
        assert!(!no_generation.rust_native_sync_supported());
        assert!(!no_generation.rust_reasoning_supported());
        assert!(
            no_generation.rust_embedding_supported(),
            "the embedding half alone is satisfied, which is why one check was not enough"
        );

        // No embedding endpoint Rust can use.
        let no_embedding: Config = serde_yaml::from_str(
            "backend: ollama\nllama_cpp: {url: 'http://g/v1'}\nembed: {provider: ollama, dim: 768}\n",
        )
        .unwrap();
        assert!(!no_embedding.rust_native_sync_supported());
        assert!(no_embedding.rust_reasoning_supported());
        assert!(!no_embedding.rust_embedding_supported());
    }

    /// An unwritable native index must not make the config unloadable.
    ///
    /// Rejecting it in `validate()` broke read-only recall against an existing
    /// native index, the parity evaluator, and the `ENGRAM_GRAPH_BACKEND` escape
    /// hatch — validation runs before the override is consulted. The daemon
    /// reports it at task time instead.
    #[test]
    fn a_native_backend_without_a_rust_writer_still_loads() {
        let config: Config = serde_yaml::from_str(
            "graph: {backend: native}\nbackend: ollama\nembed: {provider: ollama, dim: 768}\n",
        )
        .unwrap();
        config
            .validate()
            .expect("an unwritable native index is a daemon-time concern, not a load error");
        assert!(!config.rust_native_sync_supported());
    }

    #[test]
    fn provider_resolution_is_case_insensitive() {
        for spelling in ["openai", "OpenAI", "OPENAI", " llama_cpp ", "LLAMA_CPP"] {
            let config: Config = serde_yaml::from_str(&format!(
                "embed: {{provider: '{spelling}', url: 'http://e/v1', model: m, dim: 1024}}\n"
            ))
            .unwrap();
            assert_eq!(
                config.embed_provider(),
                "llama_cpp",
                "{spelling:?} did not resolve to llama_cpp"
            );
            assert!(config.rust_embedding_supported(), "{spelling:?}");
        }
        for spelling in ["Ollama", "OLLAMA"] {
            let config: Config =
                serde_yaml::from_str(&format!("embed: {{provider: '{spelling}', dim: 768}}\n"))
                    .unwrap();
            assert_eq!(config.embed_provider(), "ollama", "{spelling:?}");
        }
        // the generation backend too, for the reasoning gate
        let config: Config = serde_yaml::from_str(
            "backend: LLAMA_CPP\nllama_cpp: {url: 'http://g/v1'}\nembed: {dim: 1024}\n",
        )
        .unwrap();
        assert!(config.rust_reasoning_supported());
    }

    #[test]
    fn truncate_query_cuts_on_a_word_or_char_boundary() {
        // 0 and a fitting text are untouched
        assert_eq!(truncate_query("one two three", 0), "one two three");
        assert_eq!(truncate_query("one two three", 13), "one two three");
        assert_eq!(truncate_query("one two three", 99), "one two three");
        assert_eq!(truncate_query("", 5), "");
        // a cut inside a word backs up to the previous word
        assert_eq!(truncate_query("one two three", 10), "one two");
        // a cut exactly before a space keeps the whole word
        assert_eq!(truncate_query("one two three", 7), "one two");
        assert_eq!(truncate_query("one two  three", 8), "one two");
        // one long token, and blanks then a long token: cut at the char limit
        assert_eq!(truncate_query("abcdefghij", 4), "abcd");
        assert_eq!(truncate_query("  abcdefghij", 4), "  ab");
        // never inside a UTF-8 sequence: the limit counts chars, not bytes
        assert_eq!(truncate_query("ééééé", 3), "ééé");
        assert_eq!(truncate_query("日本語のテキスト", 4), "日本語の");
        assert_eq!(truncate_query("héllo wörld ünï", 9), "héllo");
        assert_eq!(truncate_query("a😀b😀c", 3), "a😀b");
    }

    #[test]
    fn embed_query_text_prefixes_and_caps_the_query() {
        let mut config: Config =
            serde_yaml::from_str("embed: {query_prefix: 'query: ', dim: 4}\n").unwrap();
        // the default is no cap, and `query_text` is untouched either way
        assert_eq!(config.recall.vector.max_query_chars, 0);
        assert_eq!(
            config.embed_query_text("one two three"),
            "query: one two three"
        );
        config.recall.vector.max_query_chars = 7;
        assert_eq!(config.embed_query_text("one two three"), "query: one two");
        assert_eq!(config.query_text("one two three"), "query: one two three");
        let parsed: Config =
            serde_yaml::from_str("recall:\n  vector:\n    max_query_chars: 300\n").unwrap();
        assert_eq!(parsed.recall.vector.max_query_chars, 300);
    }

    #[test]
    fn recall_2_1_keys_default_to_todays_behaviour() {
        let config: Config = serde_yaml::from_str("{}\n").unwrap();
        assert_eq!(config.recall.wiki_max_chunks_per_page, 0);
        assert!(!config.recall.graphiti_file_rank_best());
        assert_eq!(config.vector_store.recall.wiki_threshold, None);
        let config: Config = serde_yaml::from_str(
            "recall: {graphiti_file_rank: best, wiki_max_chunks_per_page: 2}\n\
             vector_store: {recall: {wiki_threshold: 0.4}}\n",
        )
        .unwrap();
        assert!(config.recall.graphiti_file_rank_best());
        assert_eq!(config.recall.wiki_max_chunks_per_page, 2);
        assert_eq!(config.vector_store.recall.wiki_threshold, Some(0.4));
        // an unknown word is `count`, not a load error
        for word in ["count", "", "Best", "worst", "best-ish"] {
            let config: Config =
                serde_yaml::from_str(&format!("recall: {{graphiti_file_rank: '{word}'}}\n"))
                    .unwrap();
            assert!(!config.recall.graphiti_file_rank_best(), "{word:?}");
        }
    }

    /// `embed_provider()` is the resolution `tests/fixtures/embed_providers.json` pins
    /// for the registry's `selected` column and for `bin/engram_addons.py`.
    #[test]
    fn embed_provider_resolution_matches_the_shared_fixture() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/fixtures/embed_providers.json"))
                .unwrap();
        let providers: Vec<&str> = fixture["embed_providers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap())
            .collect();
        for case in fixture["embed_cases"].as_array().unwrap() {
            let config: Config = serde_yaml::from_str(case["yaml"].as_str().unwrap()).unwrap();
            let expected = case["expected_provider"].as_str().unwrap();
            assert_eq!(config.embed_provider(), expected, "{}", case["name"]);
            assert!(providers.contains(&expected), "{}", case["name"]);
        }
        // every registry provider row is something embed_provider() can return
        for row in engram_addons::ADDONS
            .iter()
            .filter(|row| engram_addons::embed::is_provider(row))
        {
            assert!(providers.contains(&row.name), "{}", row.name);
        }
    }

    #[test]
    fn embedding_space_id_matches_the_python_implementation() {
        let config: Config = serde_yaml::from_str(
            "embed: {provider: llama_cpp, url: 'http://127.0.0.1:8081/v1', model: bge-m3, dim: 1024}\n",
        )
        .unwrap();
        assert_eq!(
            config.embedding_space_id(),
            PINNED_EMBEDDING_SPACE_ID,
            "fingerprint drifted from bin/engram_llm.py::embedding_space_id"
        );
    }

    #[test]
    fn prefixes_are_applied_per_side() {
        let config: Config = serde_yaml::from_str(
            "embed: {provider: llama_cpp, url: http://e/v1, dim: 1024, query_prefix: 'query: ', document_prefix: 'passage: '}\n",
        )
        .unwrap();
        assert_eq!(config.query_text("hello"), "query: hello");
        assert_eq!(config.document_text("hello"), "passage: hello");
    }

    /// The API serializes the config straight to the browser under a "secrets
    /// redacted" heading. This is that promise, enforced.
    #[test]
    fn credentials_never_appear_in_a_serialized_config() {
        let config: Config = serde_yaml::from_str(
            "llama_cpp: {url: 'http://ai/v1', api_key: 'sk-generation'}\n\
             embed: {provider: llama_cpp, url: 'http://e/v1', dim: 1024, api_key: 'sk-embed'}\n\
             vector_store: {enabled: true, url: 'https://q.cloud:6333', api_key: 'qdrant-cloud-key'}\n\
             graph: {backend: native, neo4j_password: 'neo-secret'}\n",
        )
        .unwrap();
        // they parsed...
        assert_eq!(config.embed.api_key.present(), Some("sk-embed"));
        assert_eq!(
            config.vector_store.api_key.present(),
            Some("qdrant-cloud-key")
        );

        // ...and they do not come back out
        for rendered in [
            serde_json::to_string(&config).unwrap(),
            serde_yaml::to_string(&config).unwrap(),
            format!("{config:?}"),
        ] {
            for secret in [
                "sk-generation",
                "sk-embed",
                "qdrant-cloud-key",
                "neo-secret",
            ] {
                assert!(!rendered.contains(secret), "leaked {secret} in {rendered}");
            }
        }
    }

    #[test]
    fn graph_credentials_prefer_the_environment_then_yaml() {
        let config: Config = serde_yaml::from_str(
            "graph: {backend: native, neo4j_uri: 'bolt://db:7687', neo4j_user: 'svc', neo4j_password: 'from-yaml'}\n",
        )
        .unwrap();
        let creds = config.graph.credentials();
        assert_eq!(creds.uri, "bolt://db:7687");
        assert_eq!(
            creds.user, "svc",
            "the user is no longer hard-coded to neo4j"
        );
        assert_eq!(creds.password.expose(), "from-yaml");
        assert_eq!(creds.http_url, None);
    }

    /// The upgrade path. Every `engram.yaml` in existence has no `tenants:`
    /// block, and those installs must keep working untouched — so an empty map
    /// means "tenancy off", never "no tenant matched".
    #[test]
    fn an_absent_tenants_block_leaves_tenancy_off() {
        let config: Config = serde_yaml::from_str("backend: ollama\n").unwrap();
        config.validate().unwrap();
        assert!(!config.tenancy_enabled());
        assert_eq!(config.tenant_of_slug("-root"), None);
    }

    /// The isolation rule, as a config error.
    ///
    /// Two tenants sharing a memory store IS the cross-tenant read the tenant
    /// model exists to prevent. Resolving it by last-writer-wins would produce
    /// exactly the leak, quietly, so it has to fail the load.
    #[test]
    fn a_memory_store_belongs_to_exactly_one_tenant() {
        let shared: Config = serde_yaml::from_str(
            "tenants:\n  work:\n    slugs: ['-root-a', '-root-shared']\n  \
             homelab:\n    slugs: ['-root-b', '-root-shared']\n",
        )
        .unwrap();
        let error = shared
            .validate()
            .expect_err("a shared slug must not load at all");
        let error = format!("{error}");
        assert!(error.contains("-root-shared"), "{error}");
        // and it must name BOTH claimants, or the operator cannot fix it
        assert!(
            error.contains("work") && error.contains("homelab"),
            "{error}"
        );

        // the same two tenants with disjoint stores are fine
        let clean: Config = serde_yaml::from_str(
            "tenants:\n  work:\n    slugs: ['-root-a']\n  homelab:\n    slugs: ['-root-b']\n",
        )
        .unwrap();
        clean.validate().unwrap();
        assert!(clean.tenancy_enabled());
        assert_eq!(clean.tenant_of_slug("-root-a"), Some("work"));
        assert_eq!(clean.tenant_of_slug("-root-b"), Some("homelab"));
        assert_eq!(clean.tenant_of_slug("-root-never-assigned"), None);
    }

    /// A shared vault is the same leak by the other door.
    #[test]
    fn a_vault_belongs_to_exactly_one_tenant() {
        let config: Config = serde_yaml::from_str(&real_vaults(
            "tenants:\n  work:\n    vault: /vaults/shared\n  homelab:\n    vault: /vaults/shared\n",
        ))
        .unwrap();
        let error = format!("{}", config.validate().unwrap_err());
        assert!(error.contains("overlaps"), "{error}");

        // nested: the outer tenant would index the inner one's files
        let nested: Config = serde_yaml::from_str(&real_vaults(
            "tenants:\n  work:\n    vault: /vaults\n  homelab:\n    vault: /vaults/home\n",
        ))
        .unwrap();
        let error = format!("{}", nested.validate().unwrap_err());
        assert!(error.contains("overlaps"), "{error}");

        // a symlink is the same directory under another name
        let root = std::env::temp_dir().join(format!("engram-vault-alias-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("real")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("alias")).unwrap();
        let aliased: Config = serde_yaml::from_str(&format!(
            "tenants:\n  work:\n    vault: {}\n  homelab:\n    vault: {}\n",
            root.join("real").display(),
            root.join("alias").display()
        ))
        .unwrap();
        let result = aliased.validate();
        // a vault that does not exist yet, under the alias
        let unborn: Config = serde_yaml::from_str(&format!(
            "tenants:\n  work:\n    vault: {}\n  homelab:\n    vault: {}\n",
            root.join("real/later").display(),
            root.join("alias/later/inner").display()
        ))
        .unwrap();
        let unborn = unborn.validate();
        let _ = fs::remove_dir_all(&root);
        assert!(format!("{}", result.unwrap_err()).contains("overlaps"));
        // a vault validated before it exists could later become a symlink into
        // another tenant's vault, so a missing one is refused outright
        assert!(format!("{}", unborn.unwrap_err()).contains("existing directory"));

        // siblings sharing a prefix are disjoint
        let siblings: Config = serde_yaml::from_str(&real_vaults(
            "tenants:\n  work:\n    vault: /vaults/work\n  homelab:\n    vault: /vaults/work2\n",
        ))
        .unwrap();
        siblings.validate().unwrap();
    }

    #[test]
    fn tenant_names_and_paths_are_constrained() {
        for (yaml, expect) in [
            // uppercase would make `Work` and `work` two tenants that read as one
            ("tenants:\n  Work:\n    slugs: ['-a']\n", "lowercase"),
            ("tenants:\n  wo rk:\n    slugs: ['-a']\n", "lowercase"),
            // a relative vault resolves against whatever cwd the binary had
            ("tenants:\n  work:\n    vault: vaults/work\n", "absolute"),
            // an empty tenant is a typo, not a configuration
            ("tenants:\n  work: {}\n", "never serve anything"),
            ("tenants:\n  work:\n    slugs: ['']\n", "empty slug"),
            // the legacy shared group: this tenant would read every unmigrated fact
            ("tenants:\n  canonical:\n    slugs: ['-a']\n", "reserved"),
            // a slug is joined onto projects/ as ONE directory name
            (
                "tenants:\n  work:\n    slugs: ['..']\n",
                "one directory name",
            ),
            (
                "tenants:\n  work:\n    slugs: ['../other']\n",
                "one directory name",
            ),
            (
                "tenants:\n  work:\n    slugs: ['/etc']\n",
                "one directory name",
            ),
            // a subtree that escapes the vault voids the write boundary
            (
                "tenants:\n  work:\n    vault: /v\n    agent_subtree: '../outside'\n",
                "relative path",
            ),
            (
                "tenants:\n  work:\n    vault: /v\n    agent_subtree: '/etc'\n",
                "relative path",
            ),
            (
                "tenants:\n  work:\n    vault: /v\n    agent_subtree: ''\n",
                "may not be empty",
            ),
        ] {
            let config: Config = serde_yaml::from_str(&real_vaults(yaml)).unwrap();
            let error = format!(
                "{}",
                config.validate().expect_err(&format!("accepted {yaml:?}"))
            );
            assert!(
                error.contains(expect),
                "for {yaml:?} wanted {expect:?}, got {error}"
            );
        }
    }

    #[test]
    fn the_agent_subtree_defaults_without_being_written_out() {
        let config: Config =
            serde_yaml::from_str(&real_vaults("tenants:\n  work:\n    vault: /vaults/work\n"))
                .unwrap();
        config.validate().unwrap();
        assert_eq!(config.tenants["work"].agent_subtree, "_agent");
        assert!(
            !config.tenants["work"].extract_facts,
            "LLM extraction over every section is opt-in"
        );
    }

    /// The migration must not guess which tenant an existing store belongs to.
    #[test]
    fn unassigned_slugs_are_reported_rather_than_adopted() {
        let config: Config =
            serde_yaml::from_str("tenants:\n  work:\n    slugs: ['-root-MJSV']\n").unwrap();
        config.validate().unwrap();
        assert_eq!(
            config.unassigned_slugs(&["-root-MJSV", "-root", "-root-bbhost"]),
            vec!["-root", "-root-bbhost"]
        );
        assert!(config.unassigned_slugs(&["-root-MJSV"]).is_empty());
    }

    #[test]
    fn embed_timeout_falls_back_to_the_generation_timeout() {
        let explicit: Config = serde_yaml::from_str(
            "embed: {dim: 1024, timeout_seconds: 30}\nllama_cpp: {timeout_seconds: 600}\n",
        )
        .unwrap();
        assert_eq!(explicit.embed_timeout_seconds(), 30);
        let inherited: Config =
            serde_yaml::from_str("llama_cpp: {timeout_seconds: 600}\n").unwrap();
        assert_eq!(inherited.embed_timeout_seconds(), 600);
        let neither: Config = serde_yaml::from_str("backend: ollama\n").unwrap();
        assert_eq!(neither.embed_timeout_seconds(), 90);
    }
}
