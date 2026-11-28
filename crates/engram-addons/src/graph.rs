//! Graph add-ons: where the knowledge graph lives.

use crate::{AddonDescriptor, AddonKind, Capability};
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

    /// Whether this build contains the add-on. The unbuilt rows flip to
    /// `cfg!(feature = "...")` in the phase that implements them.
    pub const fn is_compiled(self) -> bool {
        match self {
            GraphAddon::Sqlite => true,
            GraphAddon::Neo4j | GraphAddon::Graphiti => false,
        }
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
    ],
    services: &[],
    install_deps: &[],
    feature: None,
    compiled: GraphAddon::Sqlite.is_compiled(),
    aliases: &[],
};

pub const NEO4J: AddonDescriptor = AddonDescriptor {
    kind: AddonKind::Graph,
    name: GraphAddon::Neo4j.name(),
    summary: "Neo4j / memgraph over Bolt (the legacy `native` backend); not built into this engram",
    contract_version: GRAPH_CONTRACT_VERSION,
    capabilities: &[],
    services: &[],
    install_deps: &[],
    feature: None,
    compiled: GraphAddon::Neo4j.is_compiled(),
    aliases: &["native"],
};

pub const GRAPHITI: AddonDescriptor = AddonDescriptor {
    kind: AddonKind::Graph,
    name: GraphAddon::Graphiti.name(),
    summary: "Graphiti knowledge graph (the legacy `graphiti_compat` backend); not built into this engram",
    contract_version: GRAPH_CONTRACT_VERSION,
    capabilities: &[],
    services: &[],
    install_deps: &[],
    feature: None,
    compiled: GraphAddon::Graphiti.is_compiled(),
    aliases: &["graphiti_compat"],
};
