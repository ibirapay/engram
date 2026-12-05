//! The store-sync add-on: an off-box, versioned copy of the memory stores in a git
//! remote (`bin/engram_sync.py`, run by the daemon's `sync` task).
//!
//! Sync is a SELECTION kind with an off word: `addons.sync` is `none` (the default) or
//! `git`, and `git` needs a `sync:` block with at least a `remote`. The code is
//! Python (`bin/engram_sync.py`), always installed, so the row has no Cargo feature and
//! is always `compiled`; whether it runs is the config's business. A value that is not
//! a mode loads with sync off and is reported ([`SyncMode::parse`] returning `None`),
//! like an unknown `addons.graph`, never a load error.
//!
//! `tests/fixtures/addon_aliases.json` (`sync_modes`, `sync_cases`) pins the word table
//! and the problem text; `bin/engram_addons.py` is the Python twin.

use crate::{AddonDescriptor, AddonKind};

/// What `addons.sync` says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SyncMode {
    /// Nothing is copied off the box. What an absent `addons.sync` means.
    None,
    /// The stores are mirrored into a git repository and pushed to `sync.remote`.
    Git,
}

impl SyncMode {
    /// What an absent `addons.sync` means: today's behaviour, no copy.
    pub const DEFAULT: SyncMode = SyncMode::None;

    /// The canonical word, which is also the `raw` a recognised value reports.
    pub const fn name(self) -> &'static str {
        match self {
            SyncMode::None => "none",
            SyncMode::Git => "git",
        }
    }

    /// A mode word, after trimming. `none` is the off word; the YAML 1.1 false words
    /// (`false`, `no`, `off`) are accepted for it because PyYAML reads an unquoted
    /// `off` as a boolean and serde_yaml as a string, and both sides must agree.
    /// Case-sensitive apart from the three spellings each boolean word has.
    pub fn parse(value: &str) -> Option<SyncMode> {
        match value.trim() {
            "none" | "false" | "False" | "FALSE" | "no" | "No" | "NO" | "off" | "Off" | "OFF" => {
                Some(SyncMode::None)
            }
            "git" => Some(SyncMode::Git),
            _ => None,
        }
    }

    /// The `raw` text of a value that is not a mode. The YAML 1.1 true words read as
    /// the boolean `true` in PyYAML, so they are reported as that word on both sides.
    pub fn unknown_text(value: &str) -> String {
        match value.trim() {
            "true" | "True" | "TRUE" | "yes" | "Yes" | "YES" | "on" | "On" | "ON" => {
                "true".to_string()
            }
            other => other.to_string(),
        }
    }
}

/// The git row. It serves nothing a binary calls (no capabilities), needs no service
/// (a git remote is reached by the user's own `git` and ssh config) and installs
/// nothing: `bin/engram_sync.py` is placed with the other scripts.
pub const GIT: AddonDescriptor = AddonDescriptor {
    kind: AddonKind::Sync,
    name: "git",
    summary: "Off-box copy of the memory stores in a git remote, with a safe restore (addons.sync: git)",
    contract_version: 0,
    capabilities: &[],
    services: &[],
    install_deps: &[],
    feature: None,
    compiled: true,
    aliases: &[],
};
