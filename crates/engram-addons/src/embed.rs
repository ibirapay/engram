//! The embedding rows: the local ONNX embedding server (`engram-embed`), and one
//! descriptor-only row per `embed.provider` the config supports (`llama_cpp`,
//! `ollama`, `fastembed`). The providers live in `bin/engram_llm.py` and, for
//! `llama_cpp`, the Rust indexer; nothing here dispatches on them, so they have no
//! trait and no Cargo feature. Which one is selected is the config's
//! `Config::embed_provider()` (explicit `embed.provider`, else `ollama` when the
//! generation backend is `ollama`, else `fastembed`); `onnx` is selected by nothing.
//!
//! `tests/fixtures/embed_providers.json` pins the provider names, the `openai` alias
//! and the resolution cases; `bin/engram_addons.py` is its Python twin.

use crate::{AddonDescriptor, AddonKind, Service};

/// Built only with the `embed-onnx` feature. `engram-app` forwards it and pins the
/// two together with a const assertion.
pub const ONNX: AddonDescriptor = AddonDescriptor {
    kind: AddonKind::Embed,
    name: "onnx",
    summary: "Local ONNX embedding server (engram-embed, fastembed)",
    contract_version: 0,
    capabilities: &[],
    services: &[],
    install_deps: &[],
    feature: Some("embed-onnx"),
    compiled: cfg!(feature = "embed-onnx"),
    aliases: &[],
};

/// Whether `row` is an `embed.provider` value (as opposed to `onnx`, which no config
/// key selects).
pub fn is_provider(row: &AddonDescriptor) -> bool {
    row.kind == AddonKind::Embed && row.name != ONNX.name
}

/// Any OpenAI-compatible `/v1/embeddings` endpoint (llama-server, vLLM, ...). The one
/// transport the Rust indexer and the native graph sync speak.
pub const LLAMA_CPP: AddonDescriptor = AddonDescriptor {
    kind: AddonKind::Embed,
    name: "llama_cpp",
    summary: "OpenAI-compatible /v1/embeddings endpoint (llama-server); the provider the Rust indexer serves",
    contract_version: 0,
    capabilities: &[],
    services: &[Service {
        name: "llama-server",
        config_key: "embed.url",
    }],
    install_deps: &[],
    feature: None,
    compiled: true,
    aliases: &["openai"],
};

/// Ollama's embedding model. The default while the generation `backend` is `ollama`.
pub const OLLAMA: AddonDescriptor = AddonDescriptor {
    kind: AddonKind::Embed,
    name: "ollama",
    summary: "Ollama embedding model (embed.model); the default while backend is ollama",
    contract_version: 0,
    capabilities: &[],
    services: &[Service {
        name: "ollama",
        config_key: "ollama.host",
    }],
    install_deps: &[],
    feature: None,
    compiled: true,
    aliases: &[],
};

/// In-process CPU embedding from Python (`fastembed`, nomic-embed-text-v1.5): no
/// service. The default when the backend is not `ollama`.
pub const FASTEMBED: AddonDescriptor = AddonDescriptor {
    kind: AddonKind::Embed,
    name: "fastembed",
    summary: "In-process CPU embedding from Python (fastembed); no service",
    contract_version: 0,
    capabilities: &[],
    services: &[],
    install_deps: &[],
    feature: None,
    compiled: true,
    aliases: &[],
};
