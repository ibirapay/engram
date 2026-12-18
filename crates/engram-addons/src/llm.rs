//! The generation backends behind harvest, distill, the injection check and verify:
//! the values of the top-level `backend:` key. Descriptors only: the backends live in
//! `bin/engram_llm.py` (and `llama_cpp.url` also serves the Rust graph sync's
//! extraction), so there is no trait and no Cargo feature. A CLI backend has no
//! service: it runs a program, named by its own config key.

use crate::{AddonDescriptor, AddonKind, Service};

pub const OLLAMA: AddonDescriptor = AddonDescriptor {
    kind: AddonKind::Llm,
    name: "ollama",
    summary: "Ollama models on a GPU box, picked by `tier`",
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

pub const LLAMA_CPP: AddonDescriptor = AddonDescriptor {
    kind: AddonKind::Llm,
    name: "llama_cpp",
    summary: "Any OpenAI-compatible llama-server; also the Rust graph sync's extractor",
    contract_version: 0,
    capabilities: &[],
    services: &[Service {
        name: "llama-server",
        config_key: "llama_cpp.url",
    }],
    install_deps: &[],
    feature: None,
    compiled: true,
    aliases: &[],
};

pub const CLAUDE: AddonDescriptor = AddonDescriptor {
    kind: AddonKind::Llm,
    name: "claude",
    summary: "The `claude` CLI, headless (claude.bin); costs Claude usage",
    contract_version: 0,
    capabilities: &[],
    services: &[],
    install_deps: &[],
    feature: None,
    compiled: true,
    aliases: &[],
};

pub const CCG: AddonDescriptor = AddonDescriptor {
    kind: AddonKind::Llm,
    name: "ccg",
    summary: "Claude through cc-gateway (headless-safe)",
    contract_version: 0,
    capabilities: &[],
    services: &[],
    install_deps: &[],
    feature: None,
    compiled: true,
    aliases: &[],
};
