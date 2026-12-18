//! Vector add-ons: where the embeddings live.
//!
//! Two stores serve the same contract (`engram_vector`'s `MemoryVectors` and
//! `WikiVectors`): Qdrant, a server for a shared or large index, and SQLite, an
//! embedded file that needs no service. `vector_store.enabled` still decides whether
//! there is a vector leg at all; `addons.vector` decides which store serves it.

use crate::{AddonDescriptor, AddonKind, InstallDep, Service};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VectorAddon {
    Qdrant,
    Sqlite,
}

impl VectorAddon {
    pub const ALL: [VectorAddon; 2] = [VectorAddon::Qdrant, VectorAddon::Sqlite];
    /// What an install that never wrote `addons.vector` runs: Qdrant, as before 2.1.
    pub const DEFAULT: VectorAddon = VectorAddon::Qdrant;

    /// The canonical config value.
    pub const fn name(self) -> &'static str {
        match self {
            VectorAddon::Qdrant => "qdrant",
            VectorAddon::Sqlite => "sqlite",
        }
    }

    /// Both stores are always built: neither has a Cargo feature.
    pub const fn is_compiled(self) -> bool {
        true
    }

    pub fn descriptor(self) -> &'static AddonDescriptor {
        match self {
            VectorAddon::Qdrant => &QDRANT,
            VectorAddon::Sqlite => &SQLITE,
        }
    }

    /// A canonical name, after trimming. Case-sensitive: `SQLite` is not `sqlite`.
    pub fn parse(value: &str) -> Option<VectorAddon> {
        let value = value.trim();
        VectorAddon::ALL
            .into_iter()
            .find(|addon| addon.descriptor().name == value)
    }
}

pub const QDRANT: AddonDescriptor = AddonDescriptor {
    kind: AddonKind::Vector,
    name: VectorAddon::Qdrant.name(),
    summary: "Qdrant vector index: the vector leg of recall and the wiki chunks (vector_store.enabled)",
    contract_version: 0,
    capabilities: &[],
    services: &[Service {
        name: "qdrant",
        config_key: "vector_store.url",
    }],
    install_deps: &[InstallDep::Compose {
        file: "vector/docker-compose.yml",
    }],
    feature: None,
    compiled: VectorAddon::Qdrant.is_compiled(),
    aliases: &[],
};

/// The embedded store: one SQLite file per tenant and corpus under `<engram home>/index/`,
/// brute-force cosine over f32 BLOBs. No service, no venv, no container.
pub const SQLITE: AddonDescriptor = AddonDescriptor {
    kind: AddonKind::Vector,
    name: VectorAddon::Sqlite.name(),
    summary: "Embedded SQLite vector store (index/vector-*.db): no Qdrant needed, for stores of up to a few thousand vectors",
    contract_version: 0,
    capabilities: &[],
    services: &[],
    install_deps: &[],
    feature: None,
    compiled: VectorAddon::Sqlite.is_compiled(),
    aliases: &[],
};
