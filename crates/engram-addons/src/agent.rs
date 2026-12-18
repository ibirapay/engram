//! The agent clients engram serves: recall, the memory MCP tools and the harvest of
//! their transcripts. Descriptors only, with no trait, no Cargo feature and no config
//! selection: the installer wires each client it finds (`--codex` / `--no-codex`,
//! `integrations/hermes`, `integrations/opencode`), and every Rust binary they call is
//! in every build.

use crate::{AddonDescriptor, AddonKind};

const fn client(name: &'static str, summary: &'static str) -> AddonDescriptor {
    AddonDescriptor {
        kind: AddonKind::Agent,
        name,
        summary,
        contract_version: 0,
        capabilities: &[],
        services: &[],
        install_deps: &[],
        feature: None,
        compiled: true,
        aliases: &[],
    }
}

pub const CLAUDE_CODE: AddonDescriptor = client(
    "claude_code",
    "Claude Code: engram-mcp, the prompt recall hook, skills and transcript harvest",
);
pub const CODEX: AddonDescriptor = client(
    "codex",
    "OpenAI Codex CLI: engram-mcp --nearest-store and the recall hook (engram_codex.py)",
);
pub const HERMES: AddonDescriptor = client(
    "hermes",
    "Hermes agent: the recall hook and SOUL notes (integrations/hermes)",
);
pub const OPENCODE: AddonDescriptor = client(
    "opencode",
    "opencode: the recall plugin, skills and commands (integrations/opencode)",
);
