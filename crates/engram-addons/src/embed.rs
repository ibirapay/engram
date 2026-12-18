//! The local ONNX embedding server (`engram-embed`).

use crate::{AddonDescriptor, AddonKind};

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
