//! The vector store: Qdrant, holding the memory collection (`engram_memory__<tenant>`)
//! and the wiki chunks. A descriptor only: there is one implementation, so no trait
//! and no Cargo feature (the code, `engram-vector` and `vector/*.py`, is always
//! built). `vector_store.enabled` switches it on; `vector_store.provider` has one
//! value, `qdrant`.

use crate::{AddonDescriptor, AddonKind, InstallDep, Service};

pub const QDRANT: AddonDescriptor = AddonDescriptor {
    kind: AddonKind::Vector,
    name: "qdrant",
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
    compiled: true,
    aliases: &[],
};
