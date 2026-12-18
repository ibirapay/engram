//! The wiki add-on: a markdown vault per tenant, searched, fetched and written
//! through the MCP server.
//!
//! The wiki is a MODE kind, not a selection kind: `addons.wiki` is one install-wide
//! switch (`auto`, `true` or `false`) and the result is resolved per tenant, so the
//! row's `name` is an id, not a config value. The code is always built (`engram-wiki`
//! depends on nothing optional), so there is no Cargo feature.
//!
//! The row's services say what the add-on needs to RUN, not what it needs to be
//! useful: Qdrant serves the wiki index and the vector leg, and keyword search works
//! without it. The editor (SilverBullet) is an install dependency, not a service:
//! the compose file describes it.
//!
//! `tests/fixtures/addon_aliases.json` (`wiki_modes`, `wiki_footprint`, `wiki_cases`)
//! pins the word table and the footprint; `bin/engram_addons.py` is the Python twin.

use crate::{AddonDescriptor, AddonKind, Capability, InstallDep, Service};

/// What `addons.wiki` says. `Auto` and `On` resolve identically per tenant; they
/// differ only in that `On` with no vault anywhere is a reported problem.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WikiMode {
    Auto,
    On,
    Off,
}

impl WikiMode {
    /// What an absent `addons.wiki` means.
    pub const DEFAULT: WikiMode = WikiMode::Auto;

    /// The canonical word, which is also the `raw` a recognised value reports.
    pub const fn name(self) -> &'static str {
        match self {
            WikiMode::Auto => "auto",
            WikiMode::On => "true",
            WikiMode::Off => "false",
        }
    }

    /// A mode word, after trimming. The boolean words are exactly PyYAML's YAML 1.1
    /// set, because PyYAML reads an unquoted `yes` as a boolean and serde_yaml as a
    /// string: both sides must accept the words either way. Case-sensitive apart from
    /// the three spellings each word has; `Auto` and `y` are not modes.
    pub fn parse(value: &str) -> Option<WikiMode> {
        match value.trim() {
            "auto" => Some(WikiMode::Auto),
            "true" | "True" | "TRUE" | "yes" | "Yes" | "YES" | "on" | "On" | "ON" => {
                Some(WikiMode::On)
            }
            "false" | "False" | "FALSE" | "no" | "No" | "NO" | "off" | "Off" | "OFF" => {
                Some(WikiMode::Off)
            }
            _ => None,
        }
    }

    /// Whether a tenant is served: the switch is not off AND it declares a vault.
    pub const fn enabled_for(self, has_vault: bool) -> bool {
        match self {
            WikiMode::Auto | WikiMode::On => has_vault,
            WikiMode::Off => false,
        }
    }
}

/// The wiki row. Capabilities are always listed: the code is always built.
pub const VAULT: AddonDescriptor = AddonDescriptor {
    kind: AddonKind::Wiki,
    name: "vault",
    summary: "Markdown vault per tenant (Obsidian-compatible): MCP search, fetch and agent notes; optional SilverBullet editor",
    contract_version: 0,
    capabilities: &[
        Capability::ScopeTenant,
        Capability::WikiSearch,
        Capability::WikiFetch,
        Capability::WikiWrite,
    ],
    services: &[Service {
        name: "qdrant",
        config_key: "vector_store.url",
    }],
    install_deps: &[InstallDep::Compose {
        file: "silverbullet/docker-compose.yml",
    }],
    feature: None,
    compiled: true,
    aliases: &[],
};
