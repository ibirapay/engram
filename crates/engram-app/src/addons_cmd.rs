//! `engram-app addons list [--json]`: what this binary was built with, and which of
//! it the config selects.
//!
//! The report is a pure function of the config path and one environment value, so it
//! needs no API token, binds nothing, and still answers when the config is missing or
//! invalid (the failure is part of the report, not an error of the command).

use engram_addons::{ADDONS, AddonDescriptor, AddonKind, GraphAddon, REGISTRY_VERSION};
use engram_config::{Config, GraphSelection, GraphSource};
use serde::Serialize;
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
    /// `true`/`false` on graph rows when a config loaded; `null` otherwise, and on
    /// every kind that has no selection key yet.
    pub selected: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct ConfigReport {
    pub path: String,
    pub loaded: bool,
    pub error: Option<String>,
    /// `null` when no config loaded.
    pub graph: Option<GraphReport>,
    /// Keys under `addons:` this binary does not know.
    pub unknown_keys: Vec<String>,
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
    let loaded = Config::load(config_path);
    let (graph, unknown_keys, error) = match &loaded {
        Ok(config) => {
            let selection = config.graph_selection_from(env);
            (
                Some(graph_report(config, &selection)),
                config.addons.unknown.clone(),
                None,
            )
        }
        Err(error) => (None, Vec::new(), Some(error.to_string())),
    };
    let selected_graph = graph
        .as_ref()
        .map(|report| report.addon.clone().unwrap_or_default());
    let addons = ADDONS
        .iter()
        .map(|descriptor| AddonRow {
            descriptor,
            selected: match (descriptor.kind, &selected_graph) {
                (AddonKind::Graph, Some(name)) => Some(descriptor.name == name),
                _ => None,
            },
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
            unknown_keys,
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
        assert!(report.addons.iter().all(|row| row.selected.is_none()));
        let json = json_of(&report);
        assert_eq!(json["config"]["loaded"], false);
        assert!(json["config"]["graph"].is_null());
        assert_eq!(json["config"]["unknown_keys"], serde_json::json!([]));
        assert_eq!(row(&json, "graph", "sqlite")["compiled"], true);
        let human = render_human(&report);
        assert!(human.contains("config not loaded"), "{human}");
        assert!(human.contains("sqlite"), "{human}");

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
                .all(|row| row["selected"] != true)
        );
        assert!(render_human(&report).contains("unknown graph add-on 'kuzu'"));
        for p in [path, legacy, unknown] {
            fs::remove_dir_all(p.parent().unwrap()).ok();
        }
    }

    #[test]
    fn the_table_lists_every_row_with_its_columns() {
        let path = config("table", "backend: ollama\n");
        let human = render_human(&addons_report_with(&path, None));
        fs::remove_dir_all(path.parent().unwrap()).ok();
        let lines: Vec<&str> = human.lines().collect();
        assert!(lines[0].starts_with("KIND"), "{human}");
        for column in ["NAME", "BUILT", "SELECTED", "CONTRACT", "CAPABILITIES"] {
            assert!(lines[0].contains(column), "{human}");
        }
        assert_eq!(lines.len(), 1 + ADDONS.len(), "{human}");
        assert!(
            lines.iter().any(|line| line.starts_with("graph")
                && line.contains("sqlite")
                && line.contains("yes")),
            "{human}"
        );
    }
}
