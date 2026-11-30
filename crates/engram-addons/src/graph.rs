//! Graph add-ons: where the knowledge graph lives.

use crate::{AddonDescriptor, AddonKind, Capability, InstallDep, Service};
use serde::Serialize;

/// The version of the graph kind's out-of-process JSON contract. Every graph row
/// takes its `contract_version` from this constant. A reply from an out-of-process
/// add-on is checked against it by `engram_graph::check_contract`.
pub const GRAPH_CONTRACT_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphAddon {
    Sqlite,
    Neo4j,
    Graphiti,
}

impl GraphAddon {
    pub const ALL: [GraphAddon; 3] = [GraphAddon::Sqlite, GraphAddon::Neo4j, GraphAddon::Graphiti];
    pub const DEFAULT: GraphAddon = GraphAddon::Sqlite;

    /// The canonical config value.
    pub const fn name(self) -> &'static str {
        match self {
            GraphAddon::Sqlite => "sqlite",
            GraphAddon::Neo4j => "neo4j",
            GraphAddon::Graphiti => "graphiti",
        }
    }

    /// Whether this build contains the add-on: SQLite always, the others when their
    /// Cargo feature is on.
    pub const fn is_compiled(self) -> bool {
        match self {
            GraphAddon::Sqlite => true,
            GraphAddon::Neo4j => cfg!(feature = "neo4j"),
            GraphAddon::Graphiti => cfg!(feature = "graphiti"),
        }
    }

    /// The spelling `graph.backend` takes for this add-on: its first legacy alias,
    /// else its name. `Config::validate` accepts only `sqlite`, `native` and
    /// `graphiti_compat` under that key, so the editor writes this and never the
    /// canonical `neo4j` / `graphiti` there.
    pub fn graph_backend_value(self) -> &'static str {
        let row = self.descriptor();
        row.aliases.first().copied().unwrap_or(row.name)
    }

    pub fn descriptor(self) -> &'static AddonDescriptor {
        match self {
            GraphAddon::Sqlite => &SQLITE,
            GraphAddon::Neo4j => &NEO4J,
            GraphAddon::Graphiti => &GRAPHITI,
        }
    }

    /// A canonical name or a row alias, after trimming. Case-sensitive: `Native` is
    /// not `native`.
    pub fn parse(value: &str) -> Option<GraphAddon> {
        let value = value.trim();
        GraphAddon::ALL.into_iter().find(|addon| {
            let row = addon.descriptor();
            row.name == value || row.aliases.contains(&value)
        })
    }

    pub fn supports(self, capability: Capability) -> bool {
        self.descriptor().supports(capability)
    }
}

pub const SQLITE: AddonDescriptor = AddonDescriptor {
    kind: AddonKind::Graph,
    name: GraphAddon::Sqlite.name(),
    summary: "Built-in SQLite graph (graph.db), written by the Rust sync",
    contract_version: GRAPH_CONTRACT_VERSION,
    capabilities: &[
        Capability::ScopeSlug,
        Capability::FactLookup,
        Capability::FileRecall,
        Capability::NativeWrite,
        Capability::WriterStatus,
        Capability::Stats,
        Capability::Neighbors,
        Capability::Evidence,
    ],
    services: &[],
    install_deps: &[],
    feature: None,
    compiled: GraphAddon::Sqlite.is_compiled(),
    aliases: &[],
};

/// What a build with the `neo4j` feature serves: everything SQLite does, over the
/// same model. Absent otherwise, as for Graphiti.
#[cfg(feature = "neo4j")]
const NEO4J_CAPABILITIES: &[Capability] = &[
    Capability::ScopeSlug,
    Capability::FactLookup,
    Capability::FileRecall,
    Capability::NativeWrite,
    Capability::WriterStatus,
    Capability::Stats,
    Capability::Neighbors,
    Capability::Evidence,
];
#[cfg(not(feature = "neo4j"))]
const NEO4J_CAPABILITIES: &[Capability] = &[];

/// The native graph in a Neo4j server, for a graph shared by several hosts. The
/// model and the recall are SQLite's (the conformance suite pins them equal); the
/// server is the operator's, reached over its HTTP transaction endpoint.
pub const NEO4J: AddonDescriptor = AddonDescriptor {
    kind: AddonKind::Graph,
    name: GraphAddon::Neo4j.name(),
    summary: "engram's own graph in a Neo4j server (the legacy `native` backend), for a shared, networked graph; same recall as sqlite",
    contract_version: GRAPH_CONTRACT_VERSION,
    capabilities: NEO4J_CAPABILITIES,
    services: &[Service {
        name: "neo4j",
        config_key: "graph.neo4j_uri",
    }],
    install_deps: &[],
    feature: Some("neo4j"),
    compiled: GraphAddon::Neo4j.is_compiled(),
    aliases: &["native"],
};

/// What a build with the `graphiti` feature serves. Absent otherwise: capabilities
/// describe this binary, not the add-on in the abstract.
#[cfg(feature = "graphiti")]
const GRAPHITI_CAPABILITIES: &[Capability] = &[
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
#[cfg(not(feature = "graphiti"))]
const GRAPHITI_CAPABILITIES: &[Capability] = &[];

/// The Graphiti add-on: a Python writer and recall script over Neo4j, read natively
/// over Neo4j's HTTP endpoint. `feature`, `services` and `install_deps` are listed in
/// every build (how to get it); `capabilities` only when it is compiled (what this
/// binary serves).
pub const GRAPHITI: AddonDescriptor = AddonDescriptor {
    kind: AddonKind::Graph,
    name: GraphAddon::Graphiti.name(),
    summary: "Graphiti knowledge graph in Neo4j (the legacy `graphiti_compat` backend): Python writer and recall, scoped by tenant group",
    contract_version: GRAPH_CONTRACT_VERSION,
    capabilities: GRAPHITI_CAPABILITIES,
    services: &[Service {
        name: "neo4j",
        config_key: "graph.neo4j_uri",
    }],
    install_deps: &[
        InstallDep::UvVenv {
            dir: "graph/venv",
            requirements: "graph/requirements.txt",
        },
        InstallDep::Compose {
            file: "graph/docker-compose.yml",
        },
    ],
    feature: Some("graphiti"),
    compiled: GraphAddon::Graphiti.is_compiled(),
    aliases: &["graphiti_compat"],
};
