//! The observe add-ons: recall telemetry and a metrics endpoint.
//!
//! `observe` is a SET kind: `addons.observe` lists zero or more of these names, and
//! each one is switched on independently (`graph` selects exactly one, `wiki` is one
//! three-way mode). The default is the empty set, so an install that never mentions
//! it does what it did before: no telemetry file, no `/metrics`.
//!
//! * `log` writes one JSON line per recall to `<log dir>/observe/recall.jsonl`
//!   (`engram-hybrid`'s `observe` module owns the line format);
//! * `prometheus` serves `GET /metrics` on the `engram-app` HTTP API, derived from
//!   that log.
//!
//! Both are plain code in every build, so there is no Cargo feature and no service.
//! `tests/fixtures/observe_cases.json` pins the word table the two config parsers
//! share; `bin/engram_addons.py` is the Python twin.

use crate::{AddonDescriptor, AddonKind};

/// One observe add-on, as `addons.observe` spells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ObserveAddon {
    Log,
    Prometheus,
}

impl ObserveAddon {
    pub const ALL: [ObserveAddon; 2] = [ObserveAddon::Log, ObserveAddon::Prometheus];

    pub const fn name(self) -> &'static str {
        match self {
            ObserveAddon::Log => "log",
            ObserveAddon::Prometheus => "prometheus",
        }
    }

    /// A canonical name, after trimming. Exact: no case folding, no aliases.
    pub fn parse(value: &str) -> Option<ObserveAddon> {
        Self::ALL
            .into_iter()
            .find(|addon| addon.name() == value.trim())
    }

    pub const fn descriptor(self) -> &'static AddonDescriptor {
        match self {
            ObserveAddon::Log => &LOG,
            ObserveAddon::Prometheus => &PROMETHEUS,
        }
    }
}

/// The word `addons.observe` accepts for "nothing selected", besides an empty list,
/// null, a blank string and a false boolean (`false`, and the YAML 1.1 words `no` and
/// `off`: PyYAML reads them as booleans and serde_yaml as strings, so both parsers map
/// them the same way, see [`yaml11_bool`]).
pub const NONE_WORD: &str = "none";

/// The YAML 1.1 boolean words, exactly PyYAML's set (the same table `WikiMode::parse`
/// uses): `Some(true)` for the true words, `Some(false)` for the false words.
pub fn yaml11_bool(text: &str) -> Option<bool> {
    match text.trim() {
        "true" | "True" | "TRUE" | "yes" | "Yes" | "YES" | "on" | "On" | "ON" => Some(true),
        "false" | "False" | "FALSE" | "no" | "No" | "NO" | "off" | "Off" | "OFF" => Some(false),
        _ => None,
    }
}

pub const LOG: AddonDescriptor = AddonDescriptor {
    kind: AddonKind::Observe,
    name: "log",
    summary: "Recall telemetry: one JSON line per recall (leg status, latency, hit and floor counts; never prompt or memory text) in logs/observe/recall.jsonl",
    contract_version: 0,
    capabilities: &[],
    services: &[],
    install_deps: &[],
    feature: None,
    compiled: true,
    aliases: &[],
};

pub const PROMETHEUS: AddonDescriptor = AddonDescriptor {
    kind: AddonKind::Observe,
    name: "prometheus",
    summary: "GET /metrics in Prometheus text format on the engram HTTP API, derived from the recall telemetry log (bearer token required)",
    contract_version: 0,
    capabilities: &[],
    services: &[],
    install_deps: &[],
    feature: None,
    compiled: true,
    aliases: &[],
};
