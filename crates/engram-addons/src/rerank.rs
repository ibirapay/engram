//! The rerank add-on: a cross-encoder that re-scores the fused recall candidates.
//!
//! A SELECTION kind with an off state: `addons.rerank` is `none` (the default: recall
//! is exactly what it was) or `llama_cpp`. The one row, `llama_cpp`, is named for the
//! server it was written against (`llama-server --reranking`) but speaks the
//! Jina/Cohere-style `POST <url>/v1/rerank` shape that other rerank servers expose too
//! (the accepted reply shapes are in CONFIG.md and `engram-models`). The code is always
//! built (`engram-models` and `engram-hybrid` depend on nothing optional), so there is
//! no Cargo feature. The server is the operator's: the row names it as a service, and
//! nothing here starts one.
//!
//! `tests/fixtures/addon_aliases.json` (`rerank_cases`) pins the selection words and
//! the problem texts; `bin/engram_addons.py` is the Python twin.

use crate::{AddonDescriptor, AddonKind, Capability, Service};
use serde::Serialize;

/// The version of the rerank kind's HTTP contract: the request body and the reply
/// shapes `engram_models::rerank` accepts. Bump it, and only it, for a change a server
/// that worked before would not survive.
pub const RERANK_CONTRACT_VERSION: u32 = 1;

/// What `addons.rerank` selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RerankAddon {
    /// No reranking: recall is the fused order, byte for byte.
    None,
    LlamaCpp,
}

impl RerankAddon {
    pub const ALL: [RerankAddon; 2] = [RerankAddon::None, RerankAddon::LlamaCpp];
    /// What an absent `addons.rerank` means.
    pub const DEFAULT: RerankAddon = RerankAddon::None;

    /// The canonical config value.
    pub const fn name(self) -> &'static str {
        match self {
            RerankAddon::None => "none",
            RerankAddon::LlamaCpp => "llama_cpp",
        }
    }

    /// A canonical name, after trimming. Case-sensitive: `None` is not `none`.
    pub fn parse(value: &str) -> Option<RerankAddon> {
        let value = value.trim();
        RerankAddon::ALL
            .into_iter()
            .find(|addon| addon.name() == value)
    }

    /// The registry row, or `None` for the off state (it has no row).
    pub fn descriptor(self) -> Option<&'static AddonDescriptor> {
        match self {
            RerankAddon::None => None,
            RerankAddon::LlamaCpp => Some(&LLAMA_CPP),
        }
    }
}

pub const LLAMA_CPP: AddonDescriptor = AddonDescriptor {
    kind: AddonKind::Rerank,
    name: RerankAddon::LlamaCpp.name(),
    summary: "Cross-encoder rerank of the fused recall candidates over HTTP: llama-server --reranking (bge-reranker-v2-m3) or another /v1/rerank server",
    contract_version: RERANK_CONTRACT_VERSION,
    capabilities: &[Capability::Rerank, Capability::ScoreThreshold],
    services: &[Service {
        name: "rerank-server",
        config_key: "rerank.url",
    }],
    install_deps: &[],
    feature: None,
    compiled: true,
    aliases: &[],
};
