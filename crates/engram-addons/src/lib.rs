//! The add-on registry: a closed, in-tree, const table of the optional pieces an
//! engram build can contain (graph backends, the embed server, the wiki, ...).
//!
//! Rows are always present, so an add-on that is not built in stays listable (the
//! refusal hint and `engram-app addons list` need that). Cargo features decide two
//! things: `compiled`, and the row's `capabilities`. `feature`, `services` and
//! `install_deps` say how to GET an add-on whose code is in this source tree, so they
//! are listed whether or not this binary contains it; `capabilities` say what THIS
//! binary serves, so they are empty while `compiled` is false and `supports()` stays
//! truthful. A row with no `feature` that is not compiled would have no services,
//! install_deps or capabilities at all (no row is like that today). The crate is a
//! leaf: it has no engram dependencies, and a Cargo feature declared here is
//! forwarded only by the crates that implement the add-on.
//!
//! `tests/fixtures/addon_aliases.json` pins the graph names, the legacy aliases and
//! the selection precedence, the wiki mode words and footprint and the sync mode words;
//! `bin/engram_addons.py` is its Python twin.

use serde::{Serialize, Serializer};

pub mod agent;
pub mod embed;
pub mod graph;
pub mod llm;
pub mod observe;
pub mod rerank;
pub mod sync;
pub mod vector;
pub mod wiki;

pub use graph::{GRAPH_CONTRACT_VERSION, GraphAddon};
pub use observe::ObserveAddon;
pub use rerank::{RERANK_CONTRACT_VERSION, RerankAddon};
pub use sync::SyncMode;
pub use vector::VectorAddon;
pub use wiki::WikiMode;

/// Schema version of `engram-app addons list --json`.
pub const REGISTRY_VERSION: u32 = 1;

/// What kind of piece an add-on is. `graph`, `vector` and `wiki` have real seams
/// (traits, a config switch); `llm` and `agent` are descriptors only, listed so
/// `addons list` shows the whole build, until a kind has a second implementation.
/// `rerank` is a selection kind with an off state (`addons.rerank: none`).
/// `observe` is a set kind (`addons.observe` lists the ones that are on).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AddonKind {
    Graph,
    Embed,
    Wiki,
    Vector,
    Llm,
    Agent,
    Rerank,
    Observe,
    Sync,
}

impl AddonKind {
    pub const fn name(self) -> &'static str {
        match self {
            AddonKind::Graph => "graph",
            AddonKind::Embed => "embed",
            AddonKind::Wiki => "wiki",
            AddonKind::Vector => "vector",
            AddonKind::Llm => "llm",
            AddonKind::Agent => "agent",
            AddonKind::Rerank => "rerank",
            AddonKind::Observe => "observe",
            AddonKind::Sync => "sync",
        }
    }
}

/// A named thing an add-on can do. The strings are part of the `addons list --json`
/// output, so they are fixed by `name()` and nowhere else.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Capability {
    /// Isolates by (tenant, slug).
    ScopeSlug,
    /// Isolates by tenant only: a graph add-on's `group_id` (every store of a tenant
    /// shares one graph), or a wiki's per-tenant vault.
    ScopeTenant,
    /// `GraphRead::facts_for_tokens`, the per-prompt fast path.
    FactLookup,
    /// `GraphRead::keyword_files` and `semantic_files`.
    FileRecall,
    /// The Rust sync protocol (`GraphWrite`).
    NativeWrite,
    /// The `WriterStatus` trait.
    WriterStatus,
    /// `GraphRead::stats`.
    Stats,
    /// `GraphRead::neighbors`.
    Neighbors,
    /// `GraphRead::evidence`: per file, whether the graph holds it and which
    /// entities it names.
    Evidence,
    /// Graphiti's own search (`g.search`): the recall mode and `memory_search_facts`.
    FactSearch,
    /// Entities are named nodes shared by the memories of one store (an exact-name
    /// merge within a store). One tenant group may hold several nodes with the same
    /// name, one per store, and reads return the union of their facts.
    EntityResolution,
    /// `LINKS_TO` / `MENTIONS` traversal, feeding the recall output's `neighbours`.
    MultiHop,
    /// Edges carry `valid_at` / `invalid_at` and reads honour them. The restored writer
    /// never sets `invalid_at`, so supersession is not detected on its own.
    Temporal,
    /// The `wiki_search` MCP tool: keyword and vector search over a tenant's vault.
    WikiSearch,
    /// The `wiki_fetch` MCP tool: one page or section of a tenant's vault.
    WikiFetch,
    /// The `wiki_write` MCP tool: a note under the tenant's agent subtree.
    WikiWrite,
    /// Re-scores the fused recall candidates with a cross-encoder and reorders them
    /// (`results[].rerank_score`).
    Rerank,
    /// Drops reranked candidates scoring below `rerank.min_score`.
    ScoreThreshold,
}

impl Capability {
    pub const fn name(self) -> &'static str {
        match self {
            Capability::ScopeSlug => "scope:slug",
            Capability::ScopeTenant => "scope:tenant",
            Capability::FactLookup => "fact_lookup",
            Capability::FileRecall => "file_recall",
            Capability::NativeWrite => "native_write",
            Capability::WriterStatus => "writer_status",
            Capability::Stats => "stats",
            Capability::Neighbors => "neighbors",
            Capability::Evidence => "evidence",
            Capability::FactSearch => "fact_search",
            Capability::EntityResolution => "entity_resolution",
            Capability::MultiHop => "multi_hop",
            Capability::Temporal => "temporal",
            Capability::WikiSearch => "wiki_search",
            Capability::WikiFetch => "wiki_fetch",
            Capability::WikiWrite => "wiki_write",
            Capability::Rerank => "rerank",
            Capability::ScoreThreshold => "score_threshold",
        }
    }
}

impl Serialize for Capability {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

/// A long-running dependency an add-on needs, and the config key that locates it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Service {
    pub name: &'static str,
    pub config_key: &'static str,
}

/// Something the installer must provide for an add-on. The variant set is owned by
/// the phase that first has a row using it: the graphiti row (phase 3) uses both.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InstallDep {
    /// A uv-managed venv built from a requirements FILE (no package pins in Rust).
    UvVenv {
        dir: &'static str,
        requirements: &'static str,
    },
    Compose {
        file: &'static str,
    },
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct AddonDescriptor {
    pub kind: AddonKind,
    /// The row id within its kind. For a selection kind (graph) it is also the
    /// canonical config value; the wiki is a mode kind, so `wiki/vault` is an id only
    /// (as `embed/onnx` is).
    pub name: &'static str,
    pub summary: &'static str,
    /// The kind's out-of-process JSON contract version; 0 = none.
    pub contract_version: u32,
    pub capabilities: &'static [Capability],
    pub services: &'static [Service],
    pub install_deps: &'static [InstallDep],
    /// The Cargo feature that builds it; `None` = always built, or not buildable yet.
    pub feature: Option<&'static str>,
    pub compiled: bool,
    /// Legacy config spellings that resolve to this row.
    pub aliases: &'static [&'static str],
}

impl AddonDescriptor {
    pub fn supports(&self, capability: Capability) -> bool {
        self.capabilities.contains(&capability)
    }
}

/// Every add-on this crate knows, in a fixed order.
pub static ADDONS: &[AddonDescriptor] = &[
    graph::SQLITE,
    graph::NEO4J,
    graph::GRAPHITI,
    embed::ONNX,
    wiki::VAULT,
    vector::QDRANT,
    llm::OLLAMA,
    llm::LLAMA_CPP,
    llm::CLAUDE,
    llm::CCG,
    agent::CLAUDE_CODE,
    agent::CODEX,
    agent::HERMES,
    agent::OPENCODE,
    embed::LLAMA_CPP,
    embed::OLLAMA,
    embed::FASTEMBED,
    rerank::LLAMA_CPP,
    observe::LOG,
    observe::PROMETHEUS,
    vector::SQLITE,
    sync::GIT,
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn fixture() -> serde_json::Value {
        serde_json::from_str(include_str!("../../../tests/fixtures/addon_aliases.json")).unwrap()
    }

    #[test]
    fn ids_are_unique() {
        let mut ids = BTreeSet::new();
        for row in ADDONS {
            assert!(
                ids.insert((row.kind.name(), row.name)),
                "duplicate add-on {}/{}",
                row.kind.name(),
                row.name
            );
        }
        // within one kind a name and an alias never collide either
        let mut spellings = BTreeSet::new();
        for row in ADDONS {
            for spelling in std::iter::once(&row.name).chain(row.aliases) {
                assert!(
                    spellings.insert((row.kind.name(), *spelling)),
                    "{}/{spelling} is spelt by two rows",
                    row.kind.name()
                );
            }
        }
        assert_eq!(ids.len(), ADDONS.len());
    }

    /// What the editor writes under `graph.backend`: the only three spellings
    /// `Config::validate` accepts there.
    #[test]
    fn graph_backend_value_is_the_legacy_spelling() {
        let values: Vec<&str> = GraphAddon::ALL
            .iter()
            .map(|a| a.graph_backend_value())
            .collect();
        assert_eq!(values, ["sqlite", "native", "graphiti_compat"]);
        for addon in GraphAddon::ALL {
            assert_eq!(GraphAddon::parse(addon.graph_backend_value()), Some(addon));
        }
    }

    /// `bin/engram_addons.py` `GRAPH_CONTRACT_VERSION` is the producer's copy of
    /// this number (`memory_graph_recall.py --json-full` echoes it); the shared
    /// fixture pins both.
    #[test]
    fn the_contract_version_matches_the_shared_fixture() {
        assert_eq!(
            fixture()["graph_contract_version"].as_u64(),
            Some(u64::from(GRAPH_CONTRACT_VERSION))
        );
    }

    /// Driven by the table the Python twin reads.
    #[test]
    fn aliases_resolve_and_never_shadow_a_canonical_name() {
        let table = fixture();
        let names: Vec<&str> = table["graph_addons"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let ours: Vec<&str> = GraphAddon::ALL.iter().map(|a| a.name()).collect();
        assert_eq!(
            ours, names,
            "registry and fixture list the same graph add-ons"
        );

        let aliases = table["graph_aliases"].as_object().unwrap();
        let registry_aliases: BTreeSet<&str> = GraphAddon::ALL
            .iter()
            .flat_map(|a| a.descriptor().aliases.iter().copied())
            .collect();
        let fixture_aliases: BTreeSet<&str> = aliases.keys().map(String::as_str).collect();
        assert_eq!(registry_aliases, fixture_aliases);

        for (alias, canonical) in aliases {
            let canonical = canonical.as_str().unwrap();
            assert!(
                !names.contains(&alias.as_str()),
                "alias {alias} shadows a canonical name"
            );
            let resolved = GraphAddon::parse(alias).expect(alias);
            assert_eq!(resolved.name(), canonical, "{alias}");
            assert!(
                resolved.descriptor().aliases.contains(&alias.as_str()),
                "{alias} is declared by the row it resolves to"
            );
        }
        for name in &names {
            assert_eq!(GraphAddon::parse(name).unwrap().name(), *name);
        }

        // matching trims and is otherwise exact: no case folding, no near-misses
        for rejected in table["rejected_spellings"].as_array().unwrap() {
            let rejected = rejected.as_str().unwrap();
            assert_eq!(GraphAddon::parse(rejected), None, "{rejected:?}");
        }
        for case in table["selection_cases"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let raw = case["expected_raw"].as_str().unwrap();
            let expected = case["expected_addon"].as_str();
            assert_eq!(
                GraphAddon::parse(raw).map(GraphAddon::name),
                expected,
                "{name}: raw {raw:?}"
            );
        }
    }

    #[test]
    fn capability_names_are_stable_strings() {
        let expected = [
            (Capability::ScopeSlug, "scope:slug"),
            (Capability::FactLookup, "fact_lookup"),
            (Capability::FileRecall, "file_recall"),
            (Capability::NativeWrite, "native_write"),
            (Capability::WriterStatus, "writer_status"),
            (Capability::Stats, "stats"),
            (Capability::Neighbors, "neighbors"),
            (Capability::Evidence, "evidence"),
            (Capability::ScopeTenant, "scope:tenant"),
            (Capability::FactSearch, "fact_search"),
            (Capability::EntityResolution, "entity_resolution"),
            (Capability::MultiHop, "multi_hop"),
            (Capability::Temporal, "temporal"),
            (Capability::WikiSearch, "wiki_search"),
            (Capability::WikiFetch, "wiki_fetch"),
            (Capability::WikiWrite, "wiki_write"),
            (Capability::Rerank, "rerank"),
            (Capability::ScoreThreshold, "score_threshold"),
        ];
        for (capability, name) in expected {
            assert_eq!(capability.name(), name);
            assert_eq!(
                serde_json::to_value(capability).unwrap(),
                serde_json::Value::String(name.to_string())
            );
        }
        assert_eq!(AddonKind::Graph.name(), "graph");
        assert_eq!(AddonKind::Embed.name(), "embed");
        assert_eq!(AddonKind::Wiki.name(), "wiki");
        assert_eq!(
            serde_json::to_value(AddonKind::Wiki).unwrap(),
            serde_json::json!("wiki")
        );
        assert_eq!(
            serde_json::to_value(AddonKind::Embed).unwrap(),
            serde_json::json!("embed")
        );
    }

    #[test]
    fn each_compiled_graph_row_declares_exactly_one_scope_capability() {
        let mut compiled = 0;
        for addon in GraphAddon::ALL {
            let row = addon.descriptor();
            assert_eq!(row.compiled, addon.is_compiled(), "{}", row.name);
            if row.compiled {
                compiled += 1;
                let scopes = [Capability::ScopeSlug, Capability::ScopeTenant]
                    .into_iter()
                    .filter(|scope| row.supports(*scope))
                    .count();
                assert_eq!(scopes, 1, "{}", row.name);
            }
        }
        assert!(compiled >= 1, "sqlite is always built");
        assert!(GraphAddon::DEFAULT.is_compiled());
        assert_eq!(GraphAddon::DEFAULT, GraphAddon::Sqlite);
        let sqlite = GraphAddon::Sqlite.descriptor();
        assert_eq!(
            sqlite.capabilities,
            [
                Capability::ScopeSlug,
                Capability::FactLookup,
                Capability::FileRecall,
                Capability::NativeWrite,
                Capability::WriterStatus,
                Capability::Stats,
                Capability::Neighbors,
                Capability::Evidence,
            ]
        );
        assert!(GraphAddon::Sqlite.supports(Capability::Stats));
        assert!(GraphAddon::Sqlite.supports(Capability::Evidence));
        // Capabilities describe this binary: Graphiti serves them only when built.
        assert_eq!(
            GraphAddon::Graphiti.supports(Capability::Stats),
            cfg!(feature = "graphiti")
        );
        assert_eq!(
            GraphAddon::Graphiti.supports(Capability::ScopeTenant),
            cfg!(feature = "graphiti")
        );
        assert!(!GraphAddon::Graphiti.supports(Capability::ScopeSlug));
        // Graphiti is written by its own Python writer, never through the Rust sync.
        assert!(!GraphAddon::Graphiti.supports(Capability::NativeWrite));
        assert!(!GraphAddon::Graphiti.supports(Capability::FileRecall));
    }

    /// Compared with `cfg!`, never a literal: `cargo test -p engram-graph` builds the
    /// registry without the feature.
    #[test]
    fn embed_onnx_tracks_the_cargo_feature() {
        assert_eq!(embed::ONNX.compiled, cfg!(feature = "embed-onnx"));
        assert_eq!(embed::ONNX.feature, Some("embed-onnx"));
        assert_eq!(embed::ONNX.kind, AddonKind::Embed);
        assert_eq!(embed::ONNX.contract_version, 0);
    }

    /// The row rule: `feature`, `services` and `install_deps` say how to get an add-on
    /// whose code is in this tree (listed in every build); `capabilities` say what this
    /// binary serves (empty unless compiled). A row with no feature that is not
    /// compiled has nothing.
    #[test]
    fn an_unbuilt_row_serves_nothing_and_names_how_to_build_it() {
        for row in ADDONS {
            if row.kind == AddonKind::Graph {
                assert_eq!(row.contract_version, GRAPH_CONTRACT_VERSION, "{}", row.name);
            }
            if !row.compiled {
                assert!(row.capabilities.is_empty(), "{}", row.name);
                if row.feature.is_none() {
                    assert!(row.services.is_empty(), "{}", row.name);
                    assert!(row.install_deps.is_empty(), "{}", row.name);
                }
            }
        }
        assert!(embed::ONNX.capabilities.is_empty());
        // Neo4j is built by its feature, and serves SQLite's capabilities when it is.
        assert_eq!(GraphAddon::Neo4j.is_compiled(), cfg!(feature = "neo4j"));
        assert_eq!(graph::NEO4J.compiled, GraphAddon::Neo4j.is_compiled());
        assert_eq!(graph::NEO4J.feature, Some("neo4j"));
        if cfg!(feature = "neo4j") {
            assert_eq!(graph::NEO4J.capabilities, graph::SQLITE.capabilities);
        }

        // Graphiti's footprint is the shared fixture's, whether or not it is built.
        let fixture = fixture();
        let footprint = &fixture["graphiti_footprint"];
        let row = GraphAddon::Graphiti.descriptor();
        assert_eq!(row.feature, footprint["feature"].as_str());
        assert_eq!(row.compiled, cfg!(feature = "graphiti"));
        assert_eq!(GraphAddon::Graphiti.is_compiled(), row.compiled);
        assert_eq!(row.services.len(), 1);
        assert_eq!(
            Some(row.services[0].name),
            footprint["service"]["name"].as_str()
        );
        assert_eq!(
            Some(row.services[0].config_key),
            footprint["service"]["config_key"].as_str()
        );
        assert_eq!(row.install_deps.len(), 2);
        match row.install_deps[0] {
            InstallDep::UvVenv { dir, requirements } => {
                assert_eq!(Some(dir), footprint["venv_dir"].as_str());
                assert_eq!(Some(requirements), footprint["requirements"].as_str());
            }
            other => panic!("the first install dep is the venv, got {other:?}"),
        }
        match row.install_deps[1] {
            InstallDep::Compose { file } => {
                assert_eq!(Some(file), footprint["compose_file"].as_str());
            }
            other => panic!("the second install dep is the compose file, got {other:?}"),
        }
        let served = [
            Capability::ScopeTenant,
            Capability::FactLookup,
            Capability::WriterStatus,
            Capability::Stats,
            Capability::Neighbors,
            Capability::Evidence,
            Capability::FactSearch,
            Capability::EntityResolution,
            Capability::MultiHop,
            Capability::Temporal,
        ];
        if cfg!(feature = "graphiti") {
            assert_eq!(row.capabilities, served);
        } else {
            assert!(row.capabilities.is_empty());
        }
    }

    #[test]
    fn the_registry_serialises_with_the_documented_shape() {
        let rows = serde_json::to_value(ADDONS).unwrap();
        let sqlite = &rows[0];
        assert_eq!(sqlite["kind"], "graph");
        assert_eq!(sqlite["name"], "sqlite");
        assert_eq!(sqlite["compiled"], true);
        assert_eq!(sqlite["feature"], serde_json::Value::Null);
        assert_eq!(sqlite["contract_version"], 1);
        assert_eq!(sqlite["aliases"], serde_json::json!([]));
        assert_eq!(
            sqlite["capabilities"],
            serde_json::json!([
                "scope:slug",
                "fact_lookup",
                "file_recall",
                "native_write",
                "writer_status",
                "stats",
                "neighbors",
                "evidence"
            ])
        );
        assert_eq!(rows[1]["aliases"], serde_json::json!(["native"]));
        assert_eq!(rows[1]["feature"], "neo4j");
        assert_eq!(rows[1]["compiled"], cfg!(feature = "neo4j"));
        assert_eq!(
            rows[1]["services"],
            serde_json::json!([{"name": "neo4j", "config_key": "graph.neo4j_uri"}])
        );
        assert_eq!(
            rows[1]["capabilities"].as_array().unwrap().len(),
            if cfg!(feature = "neo4j") { 8 } else { 0 }
        );
        assert_eq!(rows[2]["aliases"], serde_json::json!(["graphiti_compat"]));
        assert_eq!(rows[2]["feature"], "graphiti");
        assert_eq!(rows[2]["compiled"], cfg!(feature = "graphiti"));
        assert_eq!(
            rows[2]["services"],
            serde_json::json!([{"name": "neo4j", "config_key": "graph.neo4j_uri"}])
        );
        assert_eq!(rows[2]["install_deps"][0]["type"], "uv_venv");
        assert_eq!(rows[2]["install_deps"][1]["type"], "compose");
        assert_eq!(
            rows[2]["capabilities"].as_array().unwrap().len(),
            if cfg!(feature = "graphiti") { 10 } else { 0 }
        );
        assert_eq!(rows[3]["kind"], "embed");
        assert_eq!(rows[3]["feature"], "embed-onnx");
        assert_eq!(rows[4]["kind"], "wiki");
        assert_eq!(rows[4]["name"], "vault");
        assert_eq!(rows[4]["compiled"], true);
        assert_eq!(rows[4]["feature"], serde_json::Value::Null);
        assert_eq!(rows[4]["contract_version"], 0);
        assert_eq!(rows[4]["aliases"], serde_json::json!([]));
        assert_eq!(
            rows[4]["capabilities"],
            serde_json::json!(["scope:tenant", "wiki_search", "wiki_fetch", "wiki_write"])
        );
        assert_eq!(
            rows[4]["services"],
            serde_json::json!([{"name": "qdrant", "config_key": "vector_store.url"}])
        );
        assert_eq!(
            rows[4]["install_deps"],
            serde_json::json!([{"type": "compose", "file": "silverbullet/docker-compose.yml"}])
        );
        assert_eq!(REGISTRY_VERSION, 1);
    }

    /// The wiki row is the shared fixture's footprint, in every build: the code is
    /// always built, so it is `compiled` with its capabilities and no Cargo feature.
    #[test]
    fn the_wiki_row_matches_the_shared_footprint() {
        let fixture = fixture();
        let footprint = &fixture["wiki_footprint"];
        let row = &wiki::VAULT;
        assert_eq!(row.kind, AddonKind::Wiki);
        assert_eq!(row.name, "vault");
        assert!(row.compiled);
        assert_eq!(row.feature, None);
        assert_eq!(row.contract_version, 0);
        assert!(row.aliases.is_empty());
        assert!(
            ADDONS
                .iter()
                .any(|candidate| candidate.kind == AddonKind::Wiki)
        );
        let capabilities: Vec<&str> = row.capabilities.iter().map(|c| c.name()).collect();
        let expected: Vec<&str> = footprint["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap())
            .collect();
        assert_eq!(capabilities, expected);
        // qdrant only (D14): the editor is an install dependency, not a service
        assert_eq!(row.services.len(), 1);
        assert_eq!(
            Some(row.services[0].name),
            footprint["service"]["name"].as_str()
        );
        assert_eq!(
            Some(row.services[0].config_key),
            footprint["service"]["config_key"].as_str()
        );
        assert_eq!(row.install_deps.len(), 1);
        match row.install_deps[0] {
            InstallDep::Compose { file } => {
                assert_eq!(Some(file), footprint["compose_file"].as_str());
            }
            other => panic!("the install dep is the compose file, got {other:?}"),
        }
        assert_eq!(footprint["binary"], "engram-wiki-index");
    }

    /// `wiki_modes` is the word table both parsers share.
    #[test]
    fn the_wiki_word_table_matches_the_shared_fixture() {
        let fixture = fixture();
        let modes = &fixture["wiki_modes"];
        let names: Vec<&str> = modes["names"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap())
            .collect();
        let ours: Vec<&str> = [WikiMode::Auto, WikiMode::On, WikiMode::Off]
            .iter()
            .map(|mode| mode.name())
            .collect();
        assert_eq!(ours, names);
        assert_eq!(WikiMode::DEFAULT.name(), modes["default"].as_str().unwrap());
        assert_eq!(WikiMode::DEFAULT, WikiMode::Auto);
        let words = modes["words"].as_object().unwrap();
        assert_eq!(words.len(), names.len());
        for (canonical, spellings) in words {
            for word in spellings.as_array().unwrap() {
                let word = word.as_str().unwrap();
                assert_eq!(
                    WikiMode::parse(word).map(WikiMode::name),
                    Some(canonical.as_str()),
                    "{word:?}"
                );
                // matching trims
                assert_eq!(
                    WikiMode::parse(&format!("  {word}\t")),
                    WikiMode::parse(word),
                    "{word:?}"
                );
            }
        }
        for word in modes["rejected"].as_array().unwrap() {
            let word = word.as_str().unwrap();
            assert_eq!(WikiMode::parse(word), None, "{word:?}");
        }
    }

    /// Auto and true resolve identically per tenant; false is off; no vault is off.
    #[test]
    fn a_mode_serves_only_a_tenant_with_a_vault() {
        for (mode, vault, on) in [
            (WikiMode::Auto, true, true),
            (WikiMode::Auto, false, false),
            (WikiMode::On, true, true),
            (WikiMode::On, false, false),
            (WikiMode::Off, true, false),
            (WikiMode::Off, false, false),
        ] {
            assert_eq!(mode.enabled_for(vault), on, "{mode:?} vault={vault}");
        }
    }

    /// The descriptor-only kinds: always built, no feature, no contract, no
    /// capabilities (nothing in the code dispatches on them yet).
    #[test]
    fn the_descriptor_only_kinds_are_listed_and_claim_nothing() {
        let rows: Vec<(&str, &str)> = ADDONS
            .iter()
            .filter(|row| {
                matches!(
                    row.kind,
                    AddonKind::Vector | AddonKind::Llm | AddonKind::Agent
                )
            })
            .map(|row| (row.kind.name(), row.name))
            .collect();
        assert_eq!(
            rows,
            [
                ("vector", "qdrant"),
                ("llm", "ollama"),
                ("llm", "llama_cpp"),
                ("llm", "claude"),
                ("llm", "ccg"),
                ("agent", "claude_code"),
                ("agent", "codex"),
                ("agent", "hermes"),
                ("agent", "opencode"),
                // appended in 2.1, after the rows 2.0 listed
                ("vector", "sqlite"),
            ]
        );
        for row in ADDONS.iter().filter(|row| {
            matches!(
                row.kind,
                AddonKind::Vector | AddonKind::Llm | AddonKind::Agent
            )
        }) {
            assert!(row.compiled, "{}", row.name);
            assert_eq!(row.feature, None, "{}", row.name);
            assert_eq!(row.contract_version, 0, "{}", row.name);
            assert!(row.capabilities.is_empty(), "{}", row.name);
            assert!(row.aliases.is_empty(), "{}", row.name);
        }
        assert_eq!(
            serde_json::to_value(vector::QDRANT).unwrap()["services"],
            serde_json::json!([{"name": "qdrant", "config_key": "vector_store.url"}])
        );
        assert_eq!(
            serde_json::to_value(vector::QDRANT).unwrap()["install_deps"],
            serde_json::json!([{"type": "compose", "file": "vector/docker-compose.yml"}])
        );
        // the embedded store runs nothing and installs nothing
        assert_eq!(
            serde_json::to_value(vector::SQLITE).unwrap()["services"],
            serde_json::json!([])
        );
        assert_eq!(
            serde_json::to_value(vector::SQLITE).unwrap()["install_deps"],
            serde_json::json!([])
        );
        assert_eq!(llm::LLAMA_CPP.services[0].config_key, "llama_cpp.url");
        assert_eq!(llm::OLLAMA.services[0].config_key, "ollama.host");
        assert_eq!(
            serde_json::to_value(AddonKind::Llm).unwrap(),
            serde_json::json!("llm")
        );
        assert_eq!(AddonKind::Vector.name(), "vector");
        assert_eq!(AddonKind::Agent.name(), "agent");
    }

    /// The embed rows are the shared fixture's provider list, then `onnx` stays the
    /// server row no config key selects.
    #[test]
    fn the_embed_provider_rows_match_the_shared_fixture() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/fixtures/embed_providers.json"))
                .unwrap();
        let providers: Vec<&str> = ADDONS
            .iter()
            .filter(|row| embed::is_provider(row))
            .map(|row| row.name)
            .collect();
        let names: Vec<&str> = fixture["embed_providers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap())
            .collect();
        assert_eq!(providers, names);
        // onnx is an embed row too, but not a provider
        assert!(!embed::is_provider(&embed::ONNX));
        assert_eq!(
            ADDONS
                .iter()
                .filter(|row| row.kind == AddonKind::Embed)
                .count(),
            names.len() + 1
        );
        let aliases = fixture["embed_aliases"].as_object().unwrap();
        for row in ADDONS.iter().filter(|row| embed::is_provider(row)) {
            let ours: Vec<&str> = row.aliases.to_vec();
            let theirs: Vec<&str> = aliases
                .iter()
                .filter(|(_, target)| target.as_str() == Some(row.name))
                .map(|(alias, _)| alias.as_str())
                .collect();
            assert_eq!(ours, theirs, "{}", row.name);
            // descriptor-only: always built, no feature, no contract, nothing served
            assert!(row.compiled, "{}", row.name);
            assert_eq!(row.feature, None, "{}", row.name);
            assert_eq!(row.contract_version, 0, "{}", row.name);
            assert!(row.capabilities.is_empty(), "{}", row.name);
        }
        assert_eq!(embed::LLAMA_CPP.services[0].config_key, "embed.url");
        assert_eq!(embed::OLLAMA.services[0].config_key, "ollama.host");
        assert!(embed::FASTEMBED.services.is_empty());
    }

    /// `rerank` is a selection kind with an off state: `none` has no row, `llama_cpp`
    /// is always built (no Cargo feature) and serves what the pipeline uses.
    #[test]
    fn the_rerank_row_and_its_selection_words() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/fixtures/addon_rerank.json"))
                .unwrap();
        let table = &fixture["rerank_addons"];
        let names: Vec<&str> = table["names"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap())
            .collect();
        let ours: Vec<&str> = RerankAddon::ALL.iter().map(|addon| addon.name()).collect();
        assert_eq!(ours, names);
        assert_eq!(
            RerankAddon::DEFAULT.name(),
            table["default"].as_str().unwrap()
        );
        assert_eq!(RerankAddon::DEFAULT, RerankAddon::None);
        for name in &names {
            assert_eq!(RerankAddon::parse(name).unwrap().name(), *name);
            // matching trims
            assert_eq!(
                RerankAddon::parse(&format!("  {name}\t")),
                RerankAddon::parse(name)
            );
        }
        for rejected in table["rejected"].as_array().unwrap() {
            let rejected = rejected.as_str().unwrap();
            assert_eq!(RerankAddon::parse(rejected), None, "{rejected:?}");
        }

        assert!(RerankAddon::None.descriptor().is_none());
        let row = RerankAddon::LlamaCpp.descriptor().unwrap();
        assert_eq!(row.kind, AddonKind::Rerank);
        assert_eq!(row.name, "llama_cpp");
        assert!(row.compiled);
        assert_eq!(row.feature, None);
        assert_eq!(row.contract_version, RERANK_CONTRACT_VERSION);
        assert_eq!(
            row.contract_version,
            u32::try_from(fixture["rerank_contract_version"].as_u64().unwrap()).unwrap()
        );
        assert!(row.supports(Capability::Rerank));
        assert!(row.supports(Capability::ScoreThreshold));
        assert!(row.aliases.is_empty() && row.install_deps.is_empty());
        assert_eq!(row.services.len(), 1);
        assert_eq!(row.services[0].config_key, "rerank.url");
        // appended after the 2.0 rows, so no earlier row moved
        let at = ADDONS
            .iter()
            .position(|r| r.kind == AddonKind::Rerank)
            .unwrap();
        assert!(
            at > ADDONS
                .iter()
                .rposition(|r| r.kind == AddonKind::Agent)
                .unwrap()
        );
        assert_eq!(
            serde_json::to_value(row).unwrap()["capabilities"],
            serde_json::json!(["rerank", "score_threshold"])
        );
        assert_eq!(AddonKind::Rerank.name(), "rerank");
        assert_eq!(
            serde_json::to_value(AddonKind::Rerank).unwrap(),
            serde_json::json!("rerank")
        );
    }

    /// The vector names are the shared fixture's, and matching trims and is exact.
    #[test]
    fn the_vector_names_match_the_shared_fixture() {
        let table = fixture();
        let names: Vec<&str> = table["vector_addons"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let ours: Vec<&str> = VectorAddon::ALL.iter().map(|a| a.name()).collect();
        assert_eq!(ours, names);
        assert_eq!(
            VectorAddon::DEFAULT.name(),
            table["vector_default"].as_str().unwrap()
        );
        for name in &names {
            assert_eq!(VectorAddon::parse(name).unwrap().name(), *name);
            assert_eq!(
                VectorAddon::parse(&format!(" {name}\t")),
                VectorAddon::parse(name)
            );
        }
        for rejected in table["vector_rejected_spellings"].as_array().unwrap() {
            let rejected = rejected.as_str().unwrap();
            assert_eq!(VectorAddon::parse(rejected), None, "{rejected:?}");
        }
        for addon in VectorAddon::ALL {
            let row = addon.descriptor();
            assert_eq!(row.kind, AddonKind::Vector);
            assert_eq!(row.name, addon.name());
            assert!(row.compiled && row.feature.is_none());
        }
    }

    /// The sync row is listed in every build, last, and `addons.sync` words are the
    /// shared fixture's.
    #[test]
    fn the_sync_row_and_word_table_match_the_shared_fixture() {
        let last = ADDONS.last().unwrap();
        assert_eq!((last.kind.name(), last.name), ("sync", "git"));
        assert!(last.compiled);
        assert_eq!(last.feature, None);
        assert_eq!(last.contract_version, 0);
        assert!(last.capabilities.is_empty() && last.aliases.is_empty());
        assert!(last.services.is_empty() && last.install_deps.is_empty());
        assert_eq!(
            serde_json::to_value(AddonKind::Sync).unwrap(),
            serde_json::json!("sync")
        );
        // the pre-existing rows keep their positions: new rows are appended
        assert_eq!((ADDONS[0].kind.name(), ADDONS[0].name), ("graph", "sqlite"));
        let opencode = ADDONS
            .iter()
            .position(|row| (row.kind.name(), row.name) == ("agent", "opencode"))
            .unwrap();
        assert!(opencode < ADDONS.len() - 1);

        let modes = &fixture()["sync_modes"];
        let names: Vec<&str> = modes["names"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap())
            .collect();
        let ours: Vec<&str> = [SyncMode::None, SyncMode::Git]
            .iter()
            .map(|mode| mode.name())
            .collect();
        assert_eq!(ours, names);
        assert_eq!(SyncMode::DEFAULT.name(), modes["default"].as_str().unwrap());
        for (canonical, spellings) in modes["words"].as_object().unwrap() {
            for word in spellings.as_array().unwrap() {
                let word = word.as_str().unwrap();
                assert_eq!(
                    SyncMode::parse(word).map(SyncMode::name),
                    Some(canonical.as_str()),
                    "{word:?}"
                );
                assert_eq!(
                    SyncMode::parse(&format!("  {word}\t")),
                    SyncMode::parse(word),
                    "{word:?}"
                );
            }
        }
        for word in modes["rejected"].as_array().unwrap() {
            let word = word.as_str().unwrap();
            assert_eq!(SyncMode::parse(word), None, "{word:?}");
        }
    }

    #[test]
    fn install_deps_serialise_with_a_type_tag() {
        let dep = InstallDep::UvVenv {
            dir: "graph/venv",
            requirements: "graph/requirements.txt",
        };
        assert_eq!(
            serde_json::to_value(dep).unwrap(),
            serde_json::json!({"type": "uv_venv", "dir": "graph/venv", "requirements": "graph/requirements.txt"})
        );
        assert_eq!(
            serde_json::to_value(InstallDep::Compose { file: "c.yml" }).unwrap(),
            serde_json::json!({"type": "compose", "file": "c.yml"})
        );
    }

    #[test]
    fn the_observe_rows_are_always_built_and_off_by_default() {
        let rows: Vec<(&str, &str)> = ADDONS
            .iter()
            .filter(|row| row.kind == AddonKind::Observe)
            .map(|row| (row.kind.name(), row.name))
            .collect();
        assert_eq!(rows, [("observe", "log"), ("observe", "prometheus")]);
        for addon in ObserveAddon::ALL {
            let row = addon.descriptor();
            assert_eq!(row.name, addon.name());
            assert!(row.compiled && row.feature.is_none() && row.capabilities.is_empty());
            assert_eq!(ObserveAddon::parse(addon.name()), Some(addon));
            assert_eq!(
                ObserveAddon::parse(&format!(" {}\t", addon.name())),
                Some(addon)
            );
        }
        // exact: no case folding, no near-misses, no alias for a legacy name
        for rejected in ["Log", "PROMETHEUS", "logs", "metrics", "", "none"] {
            assert_eq!(ObserveAddon::parse(rejected), None, "{rejected:?}");
        }
        assert_eq!(
            serde_json::to_value(AddonKind::Observe).unwrap(),
            serde_json::json!("observe")
        );
    }
}
