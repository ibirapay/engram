//! `engram-app addons list [--json]`: what this binary was built with, and which of
//! it the config selects.
//!
//! The report is a pure function of the config path and one environment value, so it
//! needs no API token, binds nothing, and still answers when the config is missing or
//! invalid (the failure is part of the report, not an error of the command).

use crate::connected::{self, ClientPaths};
use engram_addons::{
    ADDONS, AddonDescriptor, AddonKind, GraphAddon, ObserveAddon, REGISTRY_VERSION, embed,
};
use engram_config::{
    Config, GraphSelection, GraphSource, ObserveSource, RerankSource, RerankState, SyncSource,
    VectorSource, WikiSource,
};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Serialize)]
pub struct AddonsReport {
    pub registry_version: u32,
    pub addons: Vec<AddonRow>,
    pub config: ConfigReport,
}

/// A registry row plus whether the config selects it.
#[derive(Debug, Serialize)]
pub struct AddonRow {
    #[serde(flatten)]
    pub descriptor: &'static AddonDescriptor,
    /// When a config loaded: `true`/`false` on graph rows, on the wiki row (the wiki
    /// is on for at least one tenant), on llm rows (the top-level `backend:` names it),
    /// on the vector rows (the one `addons.vector` names, and only while
    /// `vector_store.enabled` is on: with the vector leg off nothing serves it, so both
    /// are `false`), on the embed provider rows (the effective `embed.provider`) and on
    /// the sync row (`addons.sync` is `git`). `null` otherwise: the `onnx` row, which no
    /// key selects, and the agent kind (see [`AddonRow::connected`]).
    pub selected: Option<bool>,
    /// Agent rows only (`null` elsewhere): whether engram is wired into the client,
    /// read from its config files (see [`crate::connected`]). `true` = every piece the
    /// installer wires is there, `false` = the client is installed and one is missing,
    /// `null` = no config for the client was found.
    pub connected: Option<bool>,
    /// Agent rows only: each piece (`mcp`, `hook`, `plugin`) and whether it is present.
    /// `null` for the other kinds and when `connected` is `null`.
    pub wiring: Option<BTreeMap<&'static str, bool>>,
}

#[derive(Debug, Serialize)]
pub struct ConfigReport {
    pub path: String,
    pub loaded: bool,
    pub error: Option<String>,
    /// `null` when no config loaded.
    pub graph: Option<GraphReport>,
    /// `null` when no config loaded.
    pub vector: Option<VectorReport>,
    /// `null` when no config loaded.
    pub wiki: Option<WikiReport>,
    /// `null` when no config loaded.
    pub rerank: Option<RerankReport>,
    pub observe: Option<ObserveReport>,
    /// Keys under `addons:` this binary does not know.
    pub unknown_keys: Vec<String>,
    /// `null` when no config loaded.
    pub sync: Option<SyncReport>,
}

#[derive(Debug, Serialize)]
pub struct SyncReport {
    /// `none` or `git`; `null` for a value that is not a mode (sync is then off and
    /// `problem` says why).
    pub mode: Option<&'static str>,
    /// The canonical word whenever the value is recognised, else the trimmed text.
    pub raw: String,
    /// `addons` (a value was written) or `default`.
    pub source: &'static str,
    /// Why sync cannot do what `addons.sync` asks; `null` when nothing is wrong.
    pub problem: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct GraphReport {
    /// The canonical add-on name; `null` for a name this binary does not know.
    pub addon: Option<String>,
    /// The selecting value as written, trimmed.
    pub raw: String,
    /// `env`, `addons`, `graph_backend` or `default`.
    pub source: &'static str,
    /// A `graph.backend` that names another add-on than the one selected, because
    /// `addons.graph` or the environment overrides it. `graph.backend: sqlite` cannot
    /// be told from the default, so it is never reported.
    pub ignored_graph_backend: Option<String>,
    /// Why the selected add-on would be refused at runtime; `null` when it opens.
    #[serde(skip)]
    pub refusal: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct VectorReport {
    /// The canonical add-on name; `null` for a name this binary does not know.
    pub addon: Option<String>,
    /// The selecting value as written, trimmed (`qdrant` when nothing was written).
    pub raw: String,
    /// `addons` (a value was written) or `default`.
    pub source: &'static str,
    /// `vector_store.enabled`: whether there is a vector leg at all. The selection above
    /// only says which store serves it.
    pub enabled: bool,
    /// Why the selected add-on would be refused at runtime; `null` when it opens.
    #[serde(skip)]
    pub refusal: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct WikiReport {
    /// `auto`, `true` or `false`; `null` for a value that is not a mode (the wiki is
    /// then off everywhere and `problem` says why).
    pub mode: Option<&'static str>,
    /// The canonical word whenever the value is recognised, else the trimmed text
    /// (a number as text, `(a list)`, `(a mapping)`): the same text the installer's
    /// Python fallback prints.
    pub raw: String,
    /// `addons` (a value was written) or `default`.
    pub source: &'static str,
    /// The wiki is on for at least one tenant.
    pub effective: bool,
    /// Every tenant, by name: whether the wiki is on for it (a vault and a mode that
    /// is not off).
    pub tenants: BTreeMap<String, bool>,
    /// Why the wiki cannot do what `addons.wiki` asks; `null` when nothing is wrong.
    pub problem: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct RerankReport {
    /// The canonical add-on name (`none`, `llama_cpp`); `null` for a value that names
    /// no add-on (reranking is then off and `problem` says why).
    pub addon: Option<&'static str>,
    /// The canonical word whenever the value is recognised, else the trimmed text.
    pub raw: String,
    /// `addons` (a value was written) or `default`.
    pub source: &'static str,
    /// Recall reranks: an add-on is selected and `rerank.url` is set.
    pub effective: bool,
    /// How many fused results are reranked (`rerank.candidates`, as clamped).
    pub candidates: usize,
    /// `rerank.min_score`; `null` when unset.
    pub min_score: Option<f64>,
    /// Why the selected value cannot run; `null` when nothing is wrong.
    pub problem: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ObserveReport {
    /// The observe add-ons that are on (`log`, `prometheus`), in registry order.
    pub enabled: Vec<&'static str>,
    /// Entries of `addons.observe` that are not observe add-ons (ignored).
    pub unknown: Vec<String>,
    /// `addons` (a value was written) or `default`.
    pub source: &'static str,
    /// Why `addons.observe` does not do what it asks; `null` when nothing is wrong.
    pub problem: Option<String>,
}

fn source_name(source: GraphSource) -> &'static str {
    match source {
        GraphSource::Env => "env",
        GraphSource::Addons => "addons",
        GraphSource::GraphBackend => "graph_backend",
        GraphSource::Default => "default",
    }
}

/// The report for `config_path`, reading `ENGRAM_GRAPH_BACKEND` from the process.
pub fn addons_report(config_path: &Path) -> AddonsReport {
    addons_report_with(
        config_path,
        std::env::var("ENGRAM_GRAPH_BACKEND").ok().as_deref(),
    )
}

/// [`addons_report`] with the environment value passed in, so tests need no process
/// environment.
pub fn addons_report_with(config_path: &Path, env: Option<&str>) -> AddonsReport {
    addons_report_in(config_path, env, &ClientPaths::from_process(config_path))
}

/// [`addons_report_with`] with where the agent clients keep their config passed in too.
pub fn addons_report_in(
    config_path: &Path,
    env: Option<&str>,
    clients: &ClientPaths,
) -> AddonsReport {
    let loaded = Config::load(config_path);
    let (graph, vector, wiki, rerank, observe, sync, unknown_keys, error) = match &loaded {
        Ok(config) => {
            let selection = config.graph_selection_from(env);
            (
                Some(graph_report(config, &selection)),
                Some(vector_report(config)),
                Some(wiki_report(config)),
                Some(rerank_report(config)),
                Some(observe_report(config)),
                Some(sync_report(config)),
                config.addons.unknown.clone(),
                None,
            )
        }
        Err(error) => (
            None,
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            Some(error.to_string()),
        ),
    };
    let sync_on = sync.as_ref().map(|report| report.mode == Some("git"));
    let selected_graph = graph
        .as_ref()
        .map(|report| report.addon.clone().unwrap_or_default());
    let wiki_effective = wiki.as_ref().map(|report| report.effective);
    let rerank_addon = rerank.as_ref().map(|report| report.addon);
    let backend = loaded
        .as_ref()
        .ok()
        .map(|config| config.backend.trim().to_string());
    // The vector rows: the selected store, while there is a vector leg to serve.
    let vector_selected = vector
        .as_ref()
        .map(|report| (report.enabled, report.addon.clone().unwrap_or_default()));
    let embed_provider = loaded.as_ref().ok().map(|config| config.embed_provider());
    let addons = ADDONS
        .iter()
        .map(|descriptor| {
            let connection = (descriptor.kind == AddonKind::Agent)
                .then(|| connected::detect(descriptor.name, clients))
                .flatten();
            AddonRow {
                descriptor,
                selected: match (descriptor.kind, &selected_graph) {
                    (AddonKind::Graph, Some(name)) => Some(descriptor.name == name),
                    (AddonKind::Wiki, _) => wiki_effective,
                    (AddonKind::Llm, _) => backend.as_deref().map(|name| descriptor.name == name),
                    (AddonKind::Vector, _) => vector_selected
                        .as_ref()
                        .map(|(enabled, name)| *enabled && descriptor.name == name),
                    (AddonKind::Rerank, _) => {
                        rerank_addon.map(|addon| addon == Some(descriptor.name))
                    }
                    (AddonKind::Embed, _) if embed::is_provider(descriptor) => {
                        embed_provider.map(|name| descriptor.name == name)
                    }
                    (AddonKind::Observe, _) => observe.as_ref().map(|report| {
                        ObserveAddon::parse(descriptor.name)
                            .is_some_and(|addon| report.enabled.contains(&addon.name()))
                    }),
                    (AddonKind::Sync, _) => sync_on.map(|on| on && descriptor.name == "git"),
                    _ => None,
                },
                connected: connection.as_ref().and_then(|c| c.connected),
                wiring: connection
                    .filter(|c| c.connected.is_some())
                    .map(|c| c.wiring),
            }
        })
        .collect();
    AddonsReport {
        registry_version: REGISTRY_VERSION,
        addons,
        config: ConfigReport {
            path: config_path.display().to_string(),
            loaded: loaded.is_ok(),
            error,
            graph,
            vector,
            wiki,
            rerank,
            observe,
            unknown_keys,
            sync,
        },
    }
}

fn graph_report(config: &Config, selection: &GraphSelection) -> GraphReport {
    let selected = selection.addon.as_ref().ok().copied();
    let legacy = config.graph.backend.trim();
    let overridden = matches!(selection.source, GraphSource::Env | GraphSource::Addons);
    let ignored = (overridden
        && !legacy.is_empty()
        && legacy != GraphAddon::DEFAULT.name()
        && GraphAddon::parse(legacy) != selected)
        .then(|| legacy.to_string());
    GraphReport {
        addon: selected.map(|addon| addon.name().to_string()),
        raw: selection.raw.clone(),
        source: source_name(selection.source),
        ignored_graph_backend: ignored,
        refusal: engram_graph::selection_refusal(selection),
    }
}

fn rerank_report(config: &Config) -> RerankReport {
    let selection = config.rerank_selection();
    RerankReport {
        addon: selection.addon.as_ref().ok().map(|addon| addon.name()),
        raw: selection.raw,
        source: match selection.source {
            RerankSource::Addons => "addons",
            RerankSource::Default => "default",
        },
        effective: config.rerank_state() == RerankState::On,
        candidates: config.rerank.candidates(),
        min_score: config.rerank.min_score(),
        problem: config.rerank_problem(),
    }
}

fn vector_report(config: &Config) -> VectorReport {
    let selection = config.vector_selection();
    VectorReport {
        addon: selection
            .addon
            .as_ref()
            .ok()
            .map(|addon| addon.name().to_string()),
        source: match selection.source {
            VectorSource::Addons => "addons",
            VectorSource::Default => "default",
        },
        enabled: config.vector_store.enabled,
        refusal: selection.refusal(),
        raw: selection.raw,
    }
}

fn wiki_report(config: &Config) -> WikiReport {
    let selection = config.wiki_selection();
    let on = config.wiki_tenants();
    let tenants: BTreeMap<String, bool> = config
        .tenants
        .keys()
        .map(|name| (name.clone(), on.contains(&name.as_str())))
        .collect();
    WikiReport {
        mode: selection.mode.as_ref().ok().map(|mode| mode.name()),
        raw: selection.raw,
        source: match selection.source {
            WikiSource::Addons => "addons",
            WikiSource::Default => "default",
        },
        effective: !on.is_empty(),
        tenants,
        problem: config.wiki_problem(),
    }
}

fn observe_report(config: &Config) -> ObserveReport {
    let selection = config.observe_selection();
    ObserveReport {
        enabled: selection.enabled.iter().map(|addon| addon.name()).collect(),
        unknown: selection.unknown.clone(),
        source: match selection.source {
            ObserveSource::Addons => "addons",
            ObserveSource::Default => "default",
        },
        problem: config.observe_problem(),
    }
}

fn sync_report(config: &Config) -> SyncReport {
    let selection = config.sync_selection();
    SyncReport {
        mode: selection.mode.as_ref().ok().map(|mode| mode.name()),
        raw: selection.raw,
        source: match selection.source {
            SyncSource::Addons => "addons",
            SyncSource::Default => "default",
        },
        problem: config.sync_problem(),
    }
}

/// The one-line wiki summary: the mode, where it came from, and who it is on for.
fn wiki_line(wiki: &WikiReport) -> String {
    let head = format!("wiki: {} ({})", wiki.raw, wiki.source);
    let names = |on: bool| -> Vec<&str> {
        wiki.tenants
            .iter()
            .filter(|(_, state)| **state == on)
            .map(|(name, _)| name.as_str())
            .collect()
    };
    if wiki.mode.is_none() {
        return format!("{head}: off everywhere (not a mode)");
    }
    if wiki.tenants.is_empty() {
        return format!("{head}: off (no tenants)");
    }
    let (on, off) = (names(true), names(false));
    if wiki.mode == Some("false") {
        return format!("{head}: off for {}", off.join(", "));
    }
    let mut parts = Vec::new();
    if !on.is_empty() {
        parts.push(format!("on for {}", on.join(", ")));
    }
    if !off.is_empty() {
        parts.push(format!("off for {} (no vault)", off.join(", ")));
    }
    format!("{head}: {}", parts.join("; "))
}

/// The report as one pretty JSON document.
pub fn render_json(report: &AddonsReport) -> String {
    // The report holds only strings, numbers and options; serialising it cannot fail.
    serde_json::to_string_pretty(report).expect("an add-ons report serialises")
}

/// The report as a table plus one line per thing the operator should look at.
pub fn render_human(report: &AddonsReport) -> String {
    let yes_no = |value: bool| if value { "yes" } else { "no" };
    let mut rows = vec![[
        "KIND".to_string(),
        "NAME".into(),
        "BUILT".into(),
        "SELECTED".into(),
        "CONTRACT".into(),
        "CAPABILITIES".into(),
    ]];
    for row in &report.addons {
        let descriptor = row.descriptor;
        rows.push([
            descriptor.kind.name().to_string(),
            descriptor.name.to_string(),
            yes_no(descriptor.compiled).to_string(),
            row.selected.map_or("-", yes_no).to_string(),
            match descriptor.contract_version {
                0 => "-".to_string(),
                version => version.to_string(),
            },
            if descriptor.capabilities.is_empty() {
                "-".to_string()
            } else {
                descriptor
                    .capabilities
                    .iter()
                    .map(|capability| capability.name())
                    .collect::<Vec<_>>()
                    .join(",")
            },
        ]);
    }
    let widths: Vec<usize> = (0..5)
        .map(|column| rows.iter().map(|row| row[column].len()).max().unwrap_or(0))
        .collect();
    let mut out = String::new();
    for row in &rows {
        for (column, width) in widths.iter().enumerate() {
            out.push_str(&format!("{:<width$}  ", row[column]));
        }
        out.push_str(&row[5]);
        out.push('\n');
    }

    let config = &report.config;
    if let Some(error) = &config.error {
        out.push_str(&format!("config not loaded ({}): {error}\n", config.path));
    }
    if let Some(graph) = &config.graph {
        if let Some(hint) = &graph.refusal {
            out.push_str(&format!("selected graph add-on is not available: {hint}\n"));
        }
        if let Some(ignored) = &graph.ignored_graph_backend {
            let by = match graph.source {
                "env" => "ENGRAM_GRAPH_BACKEND",
                _ => "addons.graph",
            };
            out.push_str(&format!(
                "graph.backend '{ignored}' is ignored: {by} selects '{}'\n",
                graph.raw
            ));
        }
    }
    // Said only when the config said something (or the name is unknown): a default
    // install's table is what it was before the vector add-ons existed.
    if let Some(vector) = &config.vector
        && (vector.source == "addons" || vector.refusal.is_some())
    {
        out.push_str(&format!(
            "vector: {} ({}), {}\n",
            vector.raw,
            vector.source,
            if vector.enabled {
                "on (vector_store.enabled)"
            } else {
                "off (vector_store.enabled is false)"
            }
        ));
        if let Some(hint) = &vector.refusal {
            out.push_str(&format!(
                "selected vector add-on is not available: {hint}\n"
            ));
        }
    }
    if let Some(wiki) = &config.wiki {
        out.push_str(&wiki_line(wiki));
        out.push('\n');
        if let Some(problem) = &wiki.problem {
            out.push_str(&format!("{problem}\n"));
        }
    }
    for row in &report.addons {
        let (Some(connected), Some(wiring)) = (row.connected, &row.wiring) else {
            continue;
        };
        let missing: Vec<&str> = wiring
            .iter()
            .filter(|(_, present)| !**present)
            .map(|(piece, _)| *piece)
            .collect();
        out.push_str(&if connected {
            format!("agent {}: connected\n", row.descriptor.name)
        } else {
            format!(
                "agent {}: not connected (missing: {})\n",
                row.descriptor.name,
                missing.join(", ")
            )
        });
    }
    if let Some(rerank) = &config.rerank {
        // Silent while off and well: a default install prints exactly what it did.
        if rerank.addon != Some("none") || rerank.source != "default" {
            out.push_str(&format!(
                "rerank: {} ({}): {}\n",
                rerank.raw,
                rerank.source,
                if rerank.effective {
                    format!(
                        "on, the top {} candidates{}",
                        rerank.candidates,
                        rerank.min_score.map_or(String::new(), |score| format!(
                            ", dropping scores below {score}"
                        ))
                    )
                } else {
                    "off".to_string()
                }
            ));
        }
        if let Some(problem) = &rerank.problem {
            out.push_str(&format!("{problem}\n"));
        }
    }
    if let Some(observe) = &config.observe {
        if !observe.enabled.is_empty() {
            out.push_str(&format!("observe: {}\n", observe.enabled.join(", ")));
        }
        if let Some(problem) = &observe.problem {
            out.push_str(&format!("{problem}\n"));
        }
    }
    // Said only when `addons.sync` says something, so a default install's table is
    // exactly what it was.
    if let Some(sync) = config.sync.as_ref().filter(|sync| sync.source != "default") {
        out.push_str(&format!("sync: {} ({})\n", sync.raw, sync.source));
        if let Some(problem) = &sync.problem {
            out.push_str(&format!("{problem}\n"));
        }
    }
    for key in &config.unknown_keys {
        out.push_str(&format!(
            "unknown key under addons: '{key}' (this build does not use it)\n"
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn config(name: &str, body: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "engram-addons-cmd-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("engram.yaml");
        fs::write(&path, body).unwrap();
        path
    }

    fn row<'a>(json: &'a serde_json::Value, kind: &str, name: &str) -> &'a serde_json::Value {
        json["addons"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == kind && row["name"] == name)
            .unwrap_or_else(|| panic!("no {kind}/{name} row in {json}"))
    }

    /// Client config paths that hold nothing: a test must not read the HOME or the
    /// `CLAUDE_CONFIG_DIR` of whoever runs it.
    fn no_clients() -> ClientPaths {
        ClientPaths {
            home: std::env::temp_dir().join("engram-addons-cmd-no-clients"),
            ..ClientPaths::default()
        }
    }

    fn json_of(report: &AddonsReport) -> serde_json::Value {
        serde_json::from_str(&render_json(report)).unwrap()
    }

    /// No config, no token, no environment: the registry still answers.
    #[test]
    fn addons_list_needs_no_config_or_token() {
        let missing = std::env::temp_dir().join("engram-addons-cmd-absent/engram.yaml");
        let report = addons_report_with(&missing, None);
        assert!(!report.config.loaded);
        assert!(report.config.error.is_some());
        assert!(report.config.graph.is_none());
        assert!(report.config.wiki.is_none());
        assert!(report.addons.iter().all(|row| row.selected.is_none()));
        let json = json_of(&report);
        assert_eq!(json["config"]["loaded"], false);
        assert!(json["config"]["graph"].is_null());
        assert_eq!(json["config"]["unknown_keys"], serde_json::json!([]));
        assert_eq!(row(&json, "graph", "sqlite")["compiled"], true);
        let human = render_human(&report);
        assert!(human.contains("config not loaded"), "{human}");
        assert!(human.contains("sqlite"), "{human}");
        assert!(!human.contains("wiki:"), "{human}");

        // An invalid config is reported the same way, not raised.
        let path = config("invalid", "graph: {backend: kuzu}\n");
        let report = addons_report_with(&path, None);
        assert!(!report.config.loaded, "{:?}", report.config.error);
        fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn addons_list_json_has_the_registry_shape() {
        let path = config("shape", "backend: ollama\n");
        let json = json_of(&addons_report_with(&path, None));
        fs::remove_dir_all(path.parent().unwrap()).ok();

        assert_eq!(json["registry_version"], 1);
        let rows = json["addons"].as_array().unwrap();
        assert_eq!(rows.len(), ADDONS.len());
        for (row, descriptor) in rows.iter().zip(ADDONS) {
            for key in [
                "kind",
                "name",
                "summary",
                "contract_version",
                "compiled",
                "feature",
                "aliases",
                "selected",
                "capabilities",
                "services",
                "install_deps",
            ] {
                assert!(
                    row.get(key).is_some(),
                    "{}: no {key} in {row}",
                    descriptor.name
                );
            }
            assert_eq!(row["name"], descriptor.name);
            assert_eq!(row["compiled"], descriptor.compiled);
        }
        let sqlite = row(&json, "graph", "sqlite");
        assert_eq!(sqlite["compiled"], true);
        assert_eq!(sqlite["selected"], true);
        assert_eq!(sqlite["contract_version"], 1);
        assert_eq!(
            sqlite["capabilities"],
            serde_json::json!([
                "scope:slug",
                "fact_lookup",
                "file_recall",
                "native_write",
                "writer_status",
                "stats",
                "neighbors",
                "evidence"
            ])
        );
        assert_eq!(
            row(&json, "graph", "neo4j")["aliases"],
            serde_json::json!(["native"])
        );
        assert_eq!(row(&json, "graph", "neo4j")["selected"], false);
        // The graphiti row names how to get it in every build, and serves its ten
        // capabilities only when this binary has it.
        let graphiti = row(&json, "graph", "graphiti");
        assert_eq!(graphiti["feature"], "graphiti");
        assert_eq!(graphiti["compiled"], cfg!(feature = "graphiti"));
        assert_eq!(graphiti["services"][0]["name"], "neo4j");
        assert_eq!(graphiti["install_deps"].as_array().unwrap().len(), 2);
        assert_eq!(
            graphiti["capabilities"].as_array().unwrap().len(),
            if cfg!(feature = "graphiti") { 10 } else { 0 }
        );
        // Kinds with no selection key report null, not false.
        assert!(row(&json, "embed", "onnx")["selected"].is_null());
        assert!(row(&json, "agent", "codex")["selected"].is_null());
        // The descriptor-only kinds: `backend:` picks the llm row, the vector row is
        // `vector_store.enabled` (off by default).
        assert_eq!(row(&json, "llm", "ollama")["selected"], true);
        assert_eq!(row(&json, "llm", "llama_cpp")["selected"], false);
        assert_eq!(row(&json, "vector", "qdrant")["selected"], false);
        assert_eq!(row(&json, "vector", "sqlite")["selected"], false);
        assert_eq!(
            row(&json, "vector", "qdrant")["services"][0]["config_key"],
            "vector_store.url"
        );
        assert_eq!(
            row(&json, "vector", "sqlite")["services"],
            serde_json::json!([])
        );
        assert_eq!(
            row(&json, "vector", "sqlite")["install_deps"],
            serde_json::json!([])
        );
        assert_eq!(row(&json, "vector", "sqlite")["compiled"], true);
        let vector = &json["config"]["vector"];
        assert_eq!(vector["addon"], "qdrant");
        assert_eq!(vector["raw"], "qdrant");
        assert_eq!(vector["source"], "default");
        assert_eq!(vector["enabled"], false);
        assert_eq!(
            row(&json, "embed", "onnx")["compiled"],
            cfg!(feature = "embed-onnx")
        );
        let graph = &json["config"]["graph"];
        assert_eq!(graph["addon"], "sqlite");
        assert_eq!(graph["raw"], "sqlite");
        assert_eq!(graph["source"], "default");
        assert!(graph["ignored_graph_backend"].is_null());
        assert_eq!(json["config"]["loaded"], true);
        assert!(json["config"]["error"].is_null());
    }

    #[test]
    fn the_observe_rows_follow_addons_observe() {
        // Nothing written: both rows are built and neither is on.
        let path = config("observe-default", "backend: ollama\n");
        let report = addons_report_with(&path, None);
        let json = json_of(&report);
        fs::remove_dir_all(path.parent().unwrap()).ok();
        for name in ["log", "prometheus"] {
            let row = row(&json, "observe", name);
            assert_eq!(row["compiled"], true, "{name}");
            assert_eq!(row["selected"], false, "{name}");
        }
        assert_eq!(json["config"]["observe"]["enabled"], serde_json::json!([]));
        assert_eq!(json["config"]["observe"]["source"], "default");
        assert!(json["config"]["observe"]["problem"].is_null());
        assert_eq!(json["config"]["unknown_keys"], serde_json::json!([]));
        assert!(!render_human(&report).contains("observe:"));

        let path = config(
            "observe-log",
            "backend: ollama\naddons: {observe: [prometheus, log, bogus]}\n",
        );
        let report = addons_report_with(&path, None);
        let json = json_of(&report);
        fs::remove_dir_all(path.parent().unwrap()).ok();
        assert_eq!(row(&json, "observe", "log")["selected"], true);
        assert_eq!(row(&json, "observe", "prometheus")["selected"], true);
        assert_eq!(
            json["config"]["observe"]["enabled"],
            serde_json::json!(["log", "prometheus"])
        );
        assert_eq!(
            json["config"]["observe"]["unknown"],
            serde_json::json!(["bogus"])
        );
        assert_eq!(json["config"]["observe"]["source"], "addons");
        // `observe` is a known key: it is not listed as an unknown one
        assert_eq!(json["config"]["unknown_keys"], serde_json::json!([]));
        let human = render_human(&report);
        assert!(human.contains("observe: log, prometheus"), "{human}");
        assert!(human.contains("unrecognised 'bogus'"), "{human}");

        // no config: nothing is reported as selected
        let report = addons_report_with(Path::new("/nonexistent/engram.yaml"), None);
        assert!(report.config.observe.is_none());
        assert!(
            report
                .addons
                .iter()
                .filter(|row| row.descriptor.kind == AddonKind::Observe)
                .all(|row| row.selected.is_none())
        );
    }

    #[test]
    fn the_llm_and_vector_rows_follow_their_config_keys() {
        let path = config("llm", "backend: llama_cpp\nvector_store: {enabled: true}\n");
        let report = addons_report_with(&path, None);
        fs::remove_dir_all(path.parent().unwrap()).ok();
        let json = json_of(&report);
        let llm: Vec<(&str, bool)> = json["addons"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["kind"] == "llm")
            .map(|row| (row["name"].as_str().unwrap(), row["selected"] == true))
            .collect();
        assert_eq!(
            llm,
            [
                ("ollama", false),
                ("llama_cpp", true),
                ("claude", false),
                ("ccg", false)
            ]
        );
        assert_eq!(row(&json, "vector", "qdrant")["selected"], true);
        assert_eq!(row(&json, "vector", "sqlite")["selected"], false);
        let human = render_human(&report);
        assert!(
            human.lines().any(|line| line.starts_with("llm")
                && line.contains("llama_cpp")
                && line.contains("yes")),
            "{human}"
        );
    }

    /// `addons.vector` picks the store, `vector_store.enabled` decides whether there is
    /// a vector leg: a row is selected only when both say so.
    #[test]
    fn the_vector_rows_follow_addons_vector_and_the_enabled_switch() {
        let cases = [
            // (yaml, qdrant selected, sqlite selected, addon, source, enabled)
            (
                "backend: ollama\n",
                false,
                false,
                "qdrant",
                "default",
                false,
            ),
            (
                "vector_store: {enabled: true}\n",
                true,
                false,
                "qdrant",
                "default",
                true,
            ),
            (
                "addons: {vector: sqlite}\n",
                false,
                false,
                "sqlite",
                "addons",
                false,
            ),
            (
                "addons: {vector: sqlite}\nvector_store: {enabled: true}\n",
                false,
                true,
                "sqlite",
                "addons",
                true,
            ),
            (
                "addons: {vector: qdrant}\nvector_store: {enabled: true}\n",
                true,
                false,
                "qdrant",
                "addons",
                true,
            ),
        ];
        for (yaml, qdrant, sqlite, addon, source, enabled) in cases {
            let path = config("vector-rows", yaml);
            let report = addons_report_with(&path, None);
            let json = json_of(&report);
            let human = render_human(&report);
            fs::remove_dir_all(path.parent().unwrap()).ok();
            assert_eq!(row(&json, "vector", "qdrant")["selected"], qdrant, "{yaml}");
            assert_eq!(row(&json, "vector", "sqlite")["selected"], sqlite, "{yaml}");
            let vector = &json["config"]["vector"];
            assert_eq!(vector["addon"], addon, "{yaml}");
            assert_eq!(vector["source"], source, "{yaml}");
            assert_eq!(vector["enabled"], enabled, "{yaml}");
            // the table says it only when the config did
            assert_eq!(
                human.contains(&format!("vector: {addon} ({source}), ")),
                source == "addons",
                "{yaml}: {human}"
            );
            assert!(!human.contains("not available"), "{yaml}: {human}");
        }
    }

    /// An unknown value loads, selects nothing, and says what to write.
    #[test]
    fn an_unknown_vector_add_on_is_reported_with_the_hint() {
        let path = config(
            "vector-unknown",
            "addons: {vector: pgvector}\nvector_store: {enabled: true}\n",
        );
        let report = addons_report_with(&path, None);
        let json = json_of(&report);
        let human = render_human(&report);
        fs::remove_dir_all(path.parent().unwrap()).ok();
        assert!(report.config.loaded, "{:?}", report.config.error);
        assert!(json["config"]["vector"]["addon"].is_null());
        assert_eq!(json["config"]["vector"]["raw"], "pgvector");
        assert_eq!(row(&json, "vector", "qdrant")["selected"], false);
        assert_eq!(row(&json, "vector", "sqlite")["selected"], false);
        assert!(
            human.contains(
                "selected vector add-on is not available: unknown vector add-on 'pgvector' \
                 (known: qdrant, sqlite)"
            ),
            "{human}"
        );
    }

    #[test]
    fn addons_list_marks_the_selected_graph_and_reports_unknown_keys() {
        // An unbuilt add-on selected through addons.graph, a stale graph.backend that
        // names another one, and a key this build does not know.
        let path = config(
            "selected",
            "backend: ollama\naddons: {graph: graphiti, grph: x}\ngraph: {backend: native}\n",
        );
        let report = addons_report_with(&path, None);
        let json = json_of(&report);
        assert_eq!(row(&json, "graph", "graphiti")["selected"], true);
        assert_eq!(row(&json, "graph", "sqlite")["selected"], false);
        assert_eq!(json["config"]["graph"]["addon"], "graphiti");
        assert_eq!(json["config"]["graph"]["source"], "addons");
        assert_eq!(json["config"]["graph"]["ignored_graph_backend"], "native");
        assert_eq!(json["config"]["unknown_keys"], serde_json::json!(["grph"]));
        let human = render_human(&report);
        // Selected through addons.graph, so the add-on is available exactly when this
        // build has it.
        assert_eq!(
            human.contains("selected graph add-on is not available"),
            !cfg!(feature = "graphiti"),
            "{human}"
        );
        assert_eq!(
            human.contains("not built into this engram"),
            !cfg!(feature = "graphiti"),
            "{human}"
        );
        assert!(!human.contains("engram-graph-to-sqlite"), "{human}");
        assert!(
            human.contains("graph.backend 'native' is ignored"),
            "{human}"
        );
        assert!(
            human.contains("unknown key under addons: 'grph'"),
            "{human}"
        );

        // The environment beats the file and is named as the cause.
        let report = addons_report_with(&path, Some("sqlite"));
        let json = json_of(&report);
        assert_eq!(json["config"]["graph"]["source"], "env");
        assert_eq!(row(&json, "graph", "sqlite")["selected"], true);
        assert_eq!(json["config"]["graph"]["ignored_graph_backend"], "native");
        let human = render_human(&report);
        assert!(!human.contains("not available"), "{human}");
        assert!(human.contains("ENGRAM_GRAPH_BACKEND selects"), "{human}");

        // graph.backend alone is the selection, so nothing is ignored.
        let legacy = config("legacy", "backend: ollama\ngraph: {backend: native}\n");
        let json = json_of(&addons_report_with(&legacy, None));
        assert_eq!(row(&json, "graph", "neo4j")["selected"], true);
        assert_eq!(json["config"]["graph"]["raw"], "native");
        assert!(json["config"]["graph"]["ignored_graph_backend"].is_null());

        // A name this build does not know loads, selects nothing, and says why.
        let unknown = config("unknown", "backend: ollama\naddons: {graph: kuzu}\n");
        let report = addons_report_with(&unknown, None);
        let json = json_of(&report);
        assert!(json["config"]["graph"]["addon"].is_null());
        assert!(
            json["addons"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| row["kind"] == "graph")
                .all(|row| row["selected"] != true)
        );
        assert!(render_human(&report).contains("unknown graph add-on 'kuzu'"));
        for p in [path, legacy, unknown] {
            fs::remove_dir_all(p.parent().unwrap()).ok();
        }
    }

    /// The sync row follows `addons.sync`: off by default, on for `git`, and a value
    /// that is not a mode is reported without failing the load.
    #[test]
    fn the_sync_row_follows_addons_sync() {
        let off = config("sync-off", "backend: ollama\n");
        let report = addons_report_with(&off, None);
        let json = json_of(&report);
        assert_eq!(row(&json, "sync", "git")["selected"], false);
        assert_eq!(row(&json, "sync", "git")["compiled"], true);
        assert_eq!(
            json["config"]["sync"],
            serde_json::json!({"mode": "none", "raw": "none", "source": "default", "problem": null})
        );
        // a default install's table is unchanged: no sync line
        assert!(!render_human(&report).contains("sync:"));

        let on = config("sync-on", "backend: ollama\naddons: {sync: git}\n");
        let report = addons_report_with(&on, None);
        let json = json_of(&report);
        assert_eq!(row(&json, "sync", "git")["selected"], true);
        assert_eq!(json["config"]["sync"]["mode"], "git");
        assert_eq!(json["config"]["unknown_keys"], serde_json::json!([]));
        assert!(render_human(&report).contains("sync: git (addons)\n"));
        let human_row = render_human(&report);
        assert!(
            human_row.lines().any(|line| line.starts_with("sync")
                && line.contains("git")
                && line.contains("yes")),
            "{human_row}"
        );

        let bad = config("sync-bad", "backend: ollama\naddons: {sync: rsync}\n");
        let report = addons_report_with(&bad, None);
        let json = json_of(&report);
        assert!(json["config"]["sync"]["mode"].is_null());
        assert_eq!(row(&json, "sync", "git")["selected"], false);
        assert!(json["config"]["loaded"].as_bool().unwrap());
        let human = render_human(&report);
        assert!(
            human.contains("addons.sync: unrecognised value 'rsync' (use none or git)"),
            "{human}"
        );

        let missing = std::env::temp_dir().join("engram-addons-cmd-absent/engram.yaml");
        let json = json_of(&addons_report_with(&missing, None));
        assert!(json["config"]["sync"].is_null());
        assert!(row(&json, "sync", "git")["selected"].is_null());
        for p in [off, on, bad] {
            fs::remove_dir_all(p.parent().unwrap()).ok();
        }
    }

    /// A fixture case's YAML with its `/vaults/x` paths pointed at real directories
    /// under `root`, because `Config::load` requires a vault to exist.
    fn with_real_vaults(yaml: &str, root: &Path) -> String {
        let mut out = String::new();
        for line in yaml.lines() {
            match line.split_once("vault: ") {
                Some((head, path)) if path.starts_with("/v") => {
                    let real = root.join(path.trim_start_matches('/'));
                    fs::create_dir_all(&real).unwrap();
                    out += &format!("{head}vault: {}\n", real.display());
                }
                _ => out += &format!("{line}\n"),
            }
        }
        out
    }

    /// Every row of the shared fixture reports the same mode, raw text, source,
    /// per-tenant state and problem as the config model, in JSON and in the human
    /// text, and the wiki row's `selected` follows `effective`.
    #[test]
    fn addons_list_reports_the_wiki_mode_and_per_tenant_state() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/fixtures/addon_aliases.json"))
                .unwrap();
        let cases = fixture["wiki_cases"].as_array().unwrap();
        assert!(cases.len() >= 30, "{}", cases.len());
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let path = config("wiki-case", "");
            let root = path.parent().unwrap();
            fs::write(
                &path,
                with_real_vaults(case["yaml"].as_str().unwrap(), root),
            )
            .unwrap();
            let report = addons_report_with(&path, None);
            assert!(report.config.loaded, "{name}: {:?}", report.config.error);
            let json = json_of(&report);
            let wiki = &json["config"]["wiki"];
            assert_eq!(wiki["raw"], case["expected_raw"], "{name}");
            assert_eq!(wiki["mode"], case["expected_mode"], "{name}");
            assert_eq!(wiki["source"], case["expected_source"], "{name}");
            assert_eq!(wiki["problem"], case["expected_problem"], "{name}");
            let on: Vec<&str> = wiki["tenants"]
                .as_object()
                .unwrap()
                .iter()
                .filter(|(_, state)| **state == true)
                .map(|(tenant, _)| tenant.as_str())
                .collect();
            assert_eq!(
                serde_json::json!(on),
                case["expected_tenants"],
                "{name}: {wiki}"
            );
            let effective = !on.is_empty();
            assert_eq!(wiki["effective"], effective, "{name}");
            let row = row(&json, "wiki", "vault");
            assert_eq!(row["selected"], effective, "{name}");
            assert_eq!(row["compiled"], true, "{name}");

            let human = render_human(&report);
            assert!(
                human.contains(&format!(
                    "wiki: {} ({})",
                    case["expected_raw"].as_str().unwrap(),
                    case["expected_source"].as_str().unwrap()
                )),
                "{name}: {human}"
            );
            match case["expected_problem"].as_str() {
                Some(problem) => assert!(human.contains(problem), "{name}: {human}"),
                None => assert!(!human.contains("addons.wiki"), "{name}: {human}"),
            }
            fs::remove_dir_all(root).ok();
        }
    }

    /// The design's example: the mode, the source and one line naming who the wiki is
    /// on for and why it is off for the others.
    #[test]
    fn the_wiki_line_names_the_tenants_and_why() {
        let path = config("wiki-line", "");
        let root = path.parent().unwrap();
        let body = "backend: ollama\ntenants:\n  smoke:\n    slugs: [s]\n  homelab:\n    slugs: [h]\n    vault: /vaults/homelab\n";
        fs::write(&path, with_real_vaults(body, root)).unwrap();
        let report = addons_report_with(&path, None);
        let json = json_of(&report);
        assert_eq!(
            json["config"]["wiki"],
            serde_json::json!({
                "mode": "auto", "raw": "auto", "source": "default", "effective": true,
                "tenants": {"homelab": true, "smoke": false}, "problem": null
            })
        );
        let human = render_human(&report);
        assert!(
            human.contains("wiki: auto (default): on for homelab; off for smoke (no vault)\n"),
            "{human}"
        );
        assert!(
            human.lines().any(|line| line.starts_with("wiki")
                && line.contains("vault")
                && line.contains("wiki_fetch")),
            "{human}"
        );

        // Off by switch says so without blaming the vault; a stray value is off
        // everywhere and reported.
        fs::write(
            &path,
            with_real_vaults(&format!("addons: {{wiki: off}}\n{body}"), root),
        )
        .unwrap();
        let human = render_human(&addons_report_with(&path, None));
        assert!(
            human.contains("wiki: false (addons): off for homelab, smoke\n"),
            "{human}"
        );
        fs::write(
            &path,
            with_real_vaults(&format!("addons: {{wiki: maybe}}\n{body}"), root),
        )
        .unwrap();
        let human = render_human(&addons_report_with(&path, None));
        assert!(
            human.contains("wiki: maybe (addons): off everywhere (not a mode)\n"),
            "{human}"
        );
        assert!(human.contains("unrecognised value 'maybe'"), "{human}");
        fs::remove_dir_all(root).ok();
    }

    /// No config means no wiki claim at all: `null`, an unselected row, no line.
    #[test]
    fn a_missing_config_reports_no_wiki() {
        let missing = std::env::temp_dir().join("engram-addons-cmd-absent-wiki/engram.yaml");
        let report = addons_report_with(&missing, None);
        let json = json_of(&report);
        assert!(json["config"]["wiki"].is_null());
        assert!(row(&json, "wiki", "vault")["selected"].is_null());
        assert_eq!(row(&json, "wiki", "vault")["compiled"], true);
        let human = render_human(&report);
        assert!(!human.contains("wiki:"), "{human}");
        assert!(human.contains("config not loaded"), "{human}");
    }

    /// `true` while no tenant has a vault loads, selects nothing and says so; `auto`
    /// in the same config is silent.
    #[test]
    fn true_without_a_vault_is_a_problem() {
        let path = config(
            "wiki-true",
            "backend: ollama\naddons: {wiki: true}\ntenants:\n  a:\n    slugs: [s]\n",
        );
        let report = addons_report_with(&path, None);
        let json = json_of(&report);
        let wiki = &json["config"]["wiki"];
        assert_eq!(wiki["mode"], "true");
        assert_eq!(wiki["effective"], false);
        assert_eq!(wiki["tenants"], serde_json::json!({"a": false}));
        assert_eq!(
            wiki["problem"],
            "addons.wiki is true but no tenant declares a vault, so the wiki has nothing to serve"
        );
        assert_eq!(row(&json, "wiki", "vault")["selected"], false);
        let human = render_human(&report);
        assert!(human.contains("nothing to serve"), "{human}");
        assert!(human.contains("off for a (no vault)"), "{human}");

        fs::write(&path, "backend: ollama\ntenants:\n  a:\n    slugs: [s]\n").unwrap();
        let report = addons_report_with(&path, None);
        assert!(report.config.wiki.as_ref().unwrap().problem.is_none());
        assert!(!render_human(&report).contains("nothing to serve"));
        fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// The rerank row is listed, off and silent by default; selecting it reports the
    /// state, and an unknown value or a missing url says why nothing is reranked.
    #[test]
    fn the_rerank_add_on_is_listed_and_reported() {
        let path = config("rerank-default", "backend: ollama\n");
        let report = addons_report_with(&path, None);
        let json = json_of(&report);
        let row_ = row(&json, "rerank", "llama_cpp");
        assert_eq!(row_["selected"], false);
        assert_eq!(row_["compiled"], true);
        assert_eq!(
            row_["capabilities"],
            serde_json::json!(["rerank", "score_threshold"])
        );
        let rerank = &json["config"]["rerank"];
        assert_eq!(rerank["addon"], "none");
        assert_eq!(rerank["source"], "default");
        assert_eq!(rerank["effective"], false);
        assert!(rerank["problem"].is_null());
        assert!(!render_human(&report).contains("rerank:"));

        fs::write(
            &path,
            "backend: ollama\naddons: {rerank: llama_cpp}\n\
             rerank: {url: 'http://127.0.0.1:8082', candidates: 9, min_score: -1.5}\n",
        )
        .unwrap();
        let report = addons_report_with(&path, None);
        let json = json_of(&report);
        assert_eq!(row(&json, "rerank", "llama_cpp")["selected"], true);
        assert_eq!(json["config"]["rerank"]["effective"], true);
        assert_eq!(json["config"]["rerank"]["candidates"], 9);
        assert_eq!(json["config"]["rerank"]["min_score"], -1.5);
        let human = render_human(&report);
        assert!(
            human.contains(
                "rerank: llama_cpp (addons): on, the top 9 candidates, dropping scores below -1.5\n"
            ),
            "{human}"
        );

        fs::write(&path, "backend: ollama\naddons: {rerank: llama_cpp}\n").unwrap();
        let report = addons_report_with(&path, None);
        let human = render_human(&report);
        assert!(
            human.contains("rerank: llama_cpp (addons): off\n"),
            "{human}"
        );
        assert!(human.contains("rerank.url is not set"), "{human}");

        fs::write(&path, "backend: ollama\naddons: {rerank: cohere}\n").unwrap();
        let report = addons_report_with(&path, None);
        let json = json_of(&report);
        assert!(json["config"]["rerank"]["addon"].is_null());
        assert_eq!(json["config"]["rerank"]["raw"], "cohere");
        assert_eq!(row(&json, "rerank", "llama_cpp")["selected"], false);
        let human = render_human(&report);
        assert!(
            human.contains("unknown rerank add-on 'cohere' (known: none, llama_cpp)"),
            "{human}"
        );
        fs::remove_dir_all(path.parent().unwrap()).ok();

        // no config, no claim
        let missing = std::env::temp_dir().join("engram-addons-cmd-absent-rerank/engram.yaml");
        let json = json_of(&addons_report_with(&missing, None));
        assert!(json["config"]["rerank"].is_null());
        assert!(row(&json, "rerank", "llama_cpp")["selected"].is_null());
    }

    #[test]
    fn the_table_lists_every_row_with_its_columns() {
        let path = config("table", "backend: ollama\n");
        let human = render_human(&addons_report_in(&path, None, &no_clients()));
        fs::remove_dir_all(path.parent().unwrap()).ok();
        let lines: Vec<&str> = human.lines().collect();
        assert!(lines[0].starts_with("KIND"), "{human}");
        for column in ["NAME", "BUILT", "SELECTED", "CONTRACT", "CAPABILITIES"] {
            assert!(lines[0].contains(column), "{human}");
        }
        // The header, one line per row, then the wiki summary of a loaded config.
        assert_eq!(lines.len(), 2 + ADDONS.len(), "{human}");
        assert_eq!(
            lines[1 + ADDONS.len()],
            "wiki: auto (default): off (no tenants)",
            "{human}"
        );
        assert!(
            lines.iter().any(|line| line.starts_with("graph")
                && line.contains("sqlite")
                && line.contains("yes")),
            "{human}"
        );
    }

    /// The embed provider rows: `selected` follows the effective `embed.provider` (the
    /// registry's one answer, `Config::embed_provider`), and `onnx` is selected by nothing.
    #[test]
    fn the_embed_rows_follow_embed_provider() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/fixtures/embed_providers.json"))
                .unwrap();
        let clients = no_clients();
        for case in fixture["embed_cases"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let path = config("embed-case", case["yaml"].as_str().unwrap());
            let json = json_of(&addons_report_in(&path, None, &clients));
            fs::remove_dir_all(path.parent().unwrap()).ok();
            let expected = case["expected_provider"].as_str().unwrap();
            let selected: Vec<&str> = json["addons"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| row["kind"] == "embed" && row["selected"] == true)
                .map(|row| row["name"].as_str().unwrap())
                .collect();
            assert_eq!(selected, [expected], "{name}");
            assert!(row(&json, "embed", "onnx")["selected"].is_null(), "{name}");
        }
        // no config: nothing is selected, not even by default
        let missing = std::env::temp_dir().join("engram-addons-cmd-absent/engram.yaml");
        let json = json_of(&addons_report_in(&missing, None, &clients));
        for provider in ["llama_cpp", "ollama", "fastembed", "onnx"] {
            assert!(row(&json, "embed", provider)["selected"].is_null());
        }
        assert_eq!(
            row(&json, "embed", "llama_cpp")["aliases"],
            serde_json::json!(["openai"])
        );
        assert_eq!(
            row(&json, "embed", "ollama")["services"],
            serde_json::json!([{"name": "ollama", "config_key": "ollama.host"}])
        );
    }

    /// `connected` and `wiring` are on the agent rows only, read from the client paths
    /// given, and reach both outputs.
    #[test]
    fn agent_rows_report_whether_engram_is_wired_in() {
        let path = config("connected", "backend: ollama\n");
        let home = path.parent().unwrap().join("home");
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(
            home.join(".claude/settings.json"),
            r#"{"hooks": {"UserPromptSubmit": [{"hooks": [{"command": "/c/engram-recall-hook"}]}]}}"#,
        )
        .unwrap();
        fs::write(
            home.join(".claude.json"),
            r#"{"mcpServers": {"engram-rust": {}}}"#,
        )
        .unwrap();
        fs::create_dir_all(home.join(".codex")).unwrap();
        let clients = ClientPaths {
            home,
            ..ClientPaths::default()
        };
        let report = addons_report_in(&path, None, &clients);
        let json = json_of(&report);
        let claude = row(&json, "agent", "claude_code");
        assert_eq!(claude["connected"], true);
        assert_eq!(
            claude["wiring"],
            serde_json::json!({"hook": true, "mcp": true})
        );
        assert!(claude["selected"].is_null());
        let codex = row(&json, "agent", "codex");
        assert_eq!(codex["connected"], false);
        assert_eq!(
            codex["wiring"],
            serde_json::json!({"hook": false, "mcp": false})
        );
        let hermes = row(&json, "agent", "hermes");
        assert!(hermes["connected"].is_null() && hermes["wiring"].is_null());
        // every other kind carries the fields as null
        for row in json["addons"].as_array().unwrap() {
            if row["kind"] != "agent" {
                assert!(
                    row["connected"].is_null() && row["wiring"].is_null(),
                    "{row}"
                );
            }
        }
        let human = render_human(&report);
        assert!(human.contains("agent claude_code: connected"), "{human}");
        assert!(
            human.contains("agent codex: not connected (missing: hook, mcp)"),
            "{human}"
        );
        assert!(!human.contains("agent hermes"), "{human}");
        fs::remove_dir_all(path.parent().unwrap()).ok();
    }
}
