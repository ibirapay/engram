use super::metrics::{Metrics, Reader, render};
use super::*;
use crate::ResultItem;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "engram-observe-{label}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn item(file: &str, name: &str, cosine: Option<f64>) -> ResultItem {
    ResultItem {
        file: file.into(),
        name: name.into(),
        description: format!("description of {name}"),
        sources: vec!["keyword".into()],
        facts: vec![format!("a fact about {name}")],
        cosine,
        cosine_at_most: None,
        rerank_score: None,
    }
}

fn output(legs: &[(&str, &str)], results: Vec<ResultItem>) -> Output {
    Output {
        query: "the prompt text".into(),
        results,
        facts: vec!["a graph fact".into()],
        neighbours: Vec::new(),
        legs: legs
            .iter()
            .map(|(leg, text)| (leg.to_string(), text.to_string()))
            .collect::<HashMap<_, _>>(),
        rerank_dropped: Vec::new(),
        rerank_ms: None,
        trace: RecallTrace {
            mode: "fast",
            keyword: LegTrace { ms: 12, hits: 8 },
            vector: LegTrace { ms: 1000, hits: 0 },
            graph: LegTrace { ms: 40, hits: 3 },
            fused: 4,
            scored: 1,
            total_ms: 1003,
            log: true,
        },
    }
}

fn observation(output: Option<&Output>) -> Observation<'_> {
    Observation {
        source: Source::Hook,
        tenant: Some("work"),
        slug: "-root",
        prompt_chars: 812,
        outcome: Outcome::Ok,
        output,
        floor: Some(FloorCounts {
            min_cosine: 0.45,
            mode: "shadow",
            kept: 0,
            dropped: 1,
            unknown: 3,
        }),
        injected: 3,
        injected_facts: 2,
        total_ms: 1010,
        budget_ms: Some(2500),
    }
}

/// The texts every producer in `lib.rs` writes, and what the classifier makes of each:
/// the mapping the log, Atlas and the metrics all rest on.
#[test]
fn leg_texts_map_to_a_status_and_a_closed_reason() {
    use LegStatus as S;
    let cases: &[(&str, S, Option<&str>)] = &[
        ("ok", S::Ok, None),
        (
            "ok (scanned the store: the keyword index is not current; it is updated after this answer)",
            S::Ok,
            None,
        ),
        (crate::FAST_FACTS_OK, S::Ok, None),
        (crate::GRAPHITI_LEG_OK, S::Ok, None),
        ("disabled", S::Disabled, None),
        (crate::GRAPHITI_LEG_DISABLED, S::Disabled, None),
        (crate::LEG_NO_TOKENS, S::Skipped, None),
        (crate::LEG_GRAPH_NOT_BUILT, S::Skipped, None),
        (
            "fast: the graphiti add-on scopes by tenant only; untenanted, its facts serve only the pinned store",
            S::Skipped,
            None,
        ),
        (
            "timed out after 1600ms; the local legs still ran",
            S::Timeout,
            Some("timeout"),
        ),
        (
            "timed out after 2400ms; the other legs still ran",
            S::Timeout,
            Some("timeout"),
        ),
        (
            "fast: timed out after 1000ms; the local legs still ran",
            S::Timeout,
            Some("timeout"),
        ),
        (
            "graphiti: timed out after 300ms",
            S::Timeout,
            Some("timeout"),
        ),
        (
            "error sending request for url (http://127.0.0.1:1/v1/embeddings)",
            S::Error,
            Some("unreachable"),
        ),
        (
            "native degraded — facts: database is locked",
            S::Error,
            Some("degraded"),
        ),
        (
            "unknown graph add-on 'kuzu' (known: sqlite, neo4j, graphiti)",
            S::Error,
            Some("addon"),
        ),
        (
            "fast: sqlite error: no such table",
            S::Error,
            Some("database"),
        ),
        ("something nobody has seen before", S::Error, Some("other")),
        ("", S::Error, Some("other")),
    ];
    for (text, status, reason) in cases {
        assert_eq!(
            classify_leg(text),
            (*status, *reason),
            "classify_leg({text:?})"
        );
    }
}

#[test]
fn a_line_carries_the_documented_fields() {
    let out = output(
        &[
            ("keyword", "ok"),
            ("vector", "timed out after 1000ms; the local legs still ran"),
            ("graph", "fast facts"),
        ],
        vec![item("a.md", "alpha", Some(0.5)), item("b.md", "beta", None)],
    );
    let line = build_record(&observation(Some(&out)), 1_733_400_000);
    assert_eq!(line["v"], 1);
    assert_eq!(line["ts"], 1_733_400_000u64);
    assert_eq!(line["source"], "hook");
    assert_eq!(line["mode"], "fast");
    assert_eq!(line["outcome"], "ok");
    assert_eq!(line["tenant"], "work");
    assert_eq!(line["slug"], "-root");
    assert_eq!(line["prompt_chars"], 812);
    assert_eq!(
        line["legs"]["keyword"],
        serde_json::json!({"status": "ok", "ms": 12, "hits": 8})
    );
    assert_eq!(
        line["legs"]["vector"],
        serde_json::json!({"status": "timeout", "ms": 1000, "hits": 0, "reason": "timeout"})
    );
    assert_eq!(line["legs"]["graph"]["status"], "ok");
    assert_eq!(line["fused"], 4);
    assert_eq!(line["results"], 2);
    assert_eq!(line["scored"], 1);
    assert_eq!(
        line["floor"],
        serde_json::json!({"min_cosine": 0.45, "mode": "shadow", "kept": 0, "dropped": 1, "unknown": 3})
    );
    assert_eq!(line["injected"], 3);
    assert_eq!(line["injected_facts"], 2);
    assert_eq!(line["total_ms"], 1010);
    assert_eq!(line["budget_ms"], 2500);

    // an untenanted install, no floor, no budget (an MCP recall)
    let mut mcp = observation(Some(&out));
    mcp.source = Source::Mcp;
    mcp.tenant = None;
    mcp.floor = None;
    mcp.budget_ms = None;
    let line = build_record(&mcp, 1);
    assert_eq!(line["source"], "mcp");
    assert!(line["tenant"].is_null());
    assert!(line["floor"].is_null());
    assert!(line["budget_ms"].is_null());
}

#[test]
fn a_leg_that_wrote_nothing_did_not_run_and_a_timeout_has_no_legs() {
    let out = output(&[("keyword", "ok")], Vec::new());
    let line = build_record(&observation(Some(&out)), 1);
    assert_eq!(line["legs"]["vector"]["status"], "skipped");
    assert_eq!(line["legs"]["graph"]["status"], "skipped");

    // The hook's own budget ran out: no output, so no per-leg figures.
    let mut timed_out = observation(None);
    timed_out.outcome = Outcome::Timeout;
    timed_out.injected = 0;
    timed_out.injected_facts = 0;
    let line = build_record(&timed_out, 1);
    assert_eq!(line["outcome"], "timeout");
    assert_eq!(line["legs"], serde_json::json!({}));
    assert_eq!(line["mode"], "fast");
    assert_eq!(line["results"], 0);

    let mut failed = observation(None);
    failed.outcome = Outcome::Error;
    failed.source = Source::Api;
    let line = error_record(&failed, "could not read the memory store at /x: no", 1);
    assert_eq!(line["outcome"], "error");
    assert_eq!(line["error"], "store");
    assert_eq!(line["mode"], "full");
}

/// The line is counts and closed words. Neither the prompt, nor anything a memory says,
/// nor the text of an error (which can echo the query) reaches it.
#[test]
fn no_prompt_or_memory_text_reaches_a_line() {
    let prompt = "zebra-quartz-prompt-secret how do I rotate the vault key";
    let out = output(
        &[
            (
                "keyword",
                "fts5: syntax error near \"zebra-quartz-prompt-secret\"",
            ),
            (
                "vector",
                "error sending request for url (http://h/zebra-quartz-prompt-secret)",
            ),
            (
                "graph",
                "fast: cypher failed for zebra-quartz-prompt-secret",
            ),
        ],
        vec![item("mem-file-zebra.md", "memory-name-zebra", Some(0.9))],
    );
    let mut obs = observation(Some(&out));
    obs.prompt_chars = prompt.chars().count();
    let rendered = [
        build_record(&obs, 1).to_string(),
        error_record(&obs, &format!("failed on {prompt}"), 1).to_string(),
    ];
    for line in rendered {
        for leaked in [
            "zebra-quartz-prompt-secret",
            "rotate the vault key",
            "memory-name-zebra",
            "mem-file-zebra",
            "description of",
            "a fact about",
            "a graph fact",
            "the prompt text",
        ] {
            assert!(!line.contains(leaked), "{leaked:?} leaked into {line}");
        }
        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["prompt_chars"], prompt.chars().count());
        // every leg reason is from the closed vocabulary
        for leg in LEGS {
            let reason = parsed["legs"][leg]["reason"].as_str().unwrap();
            assert!(
                [
                    "timeout",
                    "unreachable",
                    "auth",
                    "addon",
                    "degraded",
                    "store",
                    "http",
                    "database",
                    "embedding",
                    "other"
                ]
                .contains(&reason),
                "{reason}"
            );
        }
    }
}

/// `scored` counts the results the line reports, never a wider pool (a reranker's
/// candidates): the summary divides it by `results`.
#[test]
fn scored_counts_the_reported_results() {
    let mut out = output(
        &[("keyword", "ok")],
        vec![
            item("a.md", "a", Some(0.7)),
            item("b.md", "b", None),
            item("c.md", "c", Some(0.5)),
        ],
    );
    out.trace.scored = 12;
    let line = build_record(&observation(Some(&out)), 1);
    assert_eq!(line["results"], 3);
    assert_eq!(line["scored"], 2);
}

/// Rotation and the append share one lock: a held lock drops the line instead of
/// racing another writer's rotation.
#[test]
fn a_contended_log_lock_drops_the_line() {
    let dir = scratch("lock");
    std::fs::create_dir_all(&dir).unwrap();
    let held = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("recall.jsonl.lock"))
        .unwrap();
    held.lock().unwrap();
    append(&dir, &serde_json::json!({"v": 1}));
    assert!(!log_path(&dir).exists());
    held.unlock().unwrap();
    append(&dir, &serde_json::json!({"v": 1}));
    assert_eq!(
        std::fs::read_to_string(log_path(&dir)).unwrap(),
        "{\"v\":1}\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn prompt_length_counts_characters_not_bytes() {
    let prompt = "ação de memória — 日本語";
    assert!(prompt.len() > prompt.chars().count());
    let mut obs = observation(None);
    obs.prompt_chars = prompt.chars().count();
    assert_eq!(build_record(&obs, 1)["prompt_chars"], 21);
}

#[test]
fn off_writes_nothing_and_on_writes_one_private_line() {
    let dir = scratch("onoff").join("observe");
    let obs = observation(None);
    record_in(&dir, false, &obs);
    record_error_in(&dir, false, &obs, "boom");
    assert!(
        !dir.exists() && !dir.parent().unwrap().exists(),
        "the disabled add-on created {}",
        dir.display()
    );

    record_in(&dir, true, &obs);
    let log = log_path(&dir);
    let text = std::fs::read_to_string(&log).unwrap();
    assert_eq!(text.lines().count(), 1);
    assert!(text.ends_with('\n'));
    let line: Value = serde_json::from_str(text.trim()).unwrap();
    assert_eq!(line["v"], 1);
    assert_eq!(
        std::fs::metadata(&log).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    record_in(&dir, true, &obs);
    assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2);
    std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
}

#[test]
fn the_log_rotates_once_past_the_cap() {
    let dir = scratch("rotate").join("observe");
    let obs = observation(None);
    record_in(&dir, true, &obs);
    let log = log_path(&dir);
    std::fs::write(&log, vec![b'x'; (LOG_MAX_BYTES + 1) as usize]).unwrap();
    record_in(&dir, true, &obs);
    let fresh = std::fs::read_to_string(&log).unwrap();
    assert_eq!(fresh.lines().count(), 1, "{fresh}");
    let old = dir.join("recall.jsonl.1");
    assert_eq!(std::fs::metadata(&old).unwrap().len(), LOG_MAX_BYTES + 1);
    assert_eq!(
        std::fs::metadata(&log).unwrap().permissions().mode() & 0o777,
        0o600
    );
    std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
}

/// A write that cannot happen (the directory is a file) is swallowed.
#[test]
fn a_failing_write_is_swallowed() {
    let base = scratch("fail");
    std::fs::create_dir_all(&base).unwrap();
    let blocker = base.join("observe");
    std::fs::write(&blocker, "not a directory").unwrap();
    record_in(&blocker, true, &observation(None));
    record_in(
        Path::new("/proc/engram-no-such/observe"),
        true,
        &observation(None),
    );
    assert_eq!(
        std::fs::read_to_string(&blocker).unwrap(),
        "not a directory"
    );
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn the_observe_dir_follows_engram_log_dir() {
    // Read-only: this must not set the process environment (the tests share it).
    let dir = observe_dir();
    assert!(dir.ends_with("observe"), "{}", dir.display());
    match std::env::var("ENGRAM_LOG_DIR")
        .ok()
        .filter(|value| !value.trim().is_empty())
    {
        Some(logs) => assert_eq!(dir, PathBuf::from(logs).join("observe")),
        None => assert_eq!(dir, engram_paths::engram_home().join("logs/observe")),
    }
}

fn line(source: &str, vector: (&str, u64), total: u64, unknown: u64) -> String {
    serde_json::json!({
        "v": 1, "ts": 1, "source": source, "mode": "fast", "outcome": "ok",
        "tenant": null, "slug": "-root", "prompt_chars": 40,
        "legs": {
            "keyword": {"status": "ok", "ms": 3, "hits": 2},
            "vector": {"status": vector.0, "ms": vector.1, "hits": 0},
            "graph": {"status": "disabled", "ms": 0, "hits": 0}
        },
        "fused": 2, "results": 2, "scored": 0,
        "floor": {"min_cosine": 0.45, "mode": "shadow", "kept": 0, "dropped": 0, "unknown": unknown},
        "injected": 2, "injected_facts": 1, "total_ms": total, "budget_ms": 2500
    })
    .to_string()
}

#[test]
fn metrics_count_legs_latencies_and_the_floor() {
    let mut metrics = Metrics::default();
    metrics.ingest_line(&line("hook", ("timeout", 1000), 1010, 2));
    metrics.ingest_line(&line("hook", ("ok", 30), 40, 0));
    metrics.ingest_line(&line("mcp", ("error", 7), 9, 0));
    metrics.ingest_line("not json at all");
    metrics.ingest_line("{\"no_version\": true}");
    let text = render(&metrics, true);

    for expected in [
        "# TYPE engram_recalls_total counter",
        "engram_recalls_total{source=\"hook\",mode=\"fast\",outcome=\"ok\"} 2",
        "engram_recalls_total{source=\"mcp\",mode=\"fast\",outcome=\"ok\"} 1",
        "engram_recall_leg_total{leg=\"vector\",status=\"timeout\"} 1",
        "engram_recall_leg_total{leg=\"vector\",status=\"ok\"} 1",
        "engram_recall_leg_total{leg=\"vector\",status=\"error\"} 1",
        "engram_recall_leg_total{leg=\"graph\",status=\"disabled\"} 3",
        "engram_recall_leg_total{leg=\"keyword\",status=\"skipped\"} 0",
        "# TYPE engram_recall_leg_duration_seconds histogram",
        // vector ran three times: 1000 ms, 30 ms, 7 ms
        "engram_recall_leg_duration_seconds_bucket{leg=\"vector\",le=\"0.01\"} 1",
        "engram_recall_leg_duration_seconds_bucket{leg=\"vector\",le=\"0.05\"} 2",
        "engram_recall_leg_duration_seconds_bucket{leg=\"vector\",le=\"1\"} 3",
        "engram_recall_leg_duration_seconds_bucket{leg=\"vector\",le=\"+Inf\"} 3",
        "engram_recall_leg_duration_seconds_sum{leg=\"vector\"} 1.037",
        "engram_recall_leg_duration_seconds_count{leg=\"vector\"} 3",
        // a disabled graph leg has no latency to report
        "engram_recall_leg_duration_seconds_count{leg=\"graph\"} 0",
        "engram_recall_duration_seconds_count{source=\"hook\"} 2",
        "engram_recall_duration_seconds_count{source=\"api\"} 0",
        "engram_recall_injected_memories_total 6",
        "engram_recall_injected_facts_total 3",
        "engram_recall_floor_total{decision=\"unknown\"} 2",
        "engram_observe_log_parse_errors_total 2",
        "engram_observe_log_enabled 1",
    ] {
        assert!(
            text.lines().any(|line| line == expected),
            "missing {expected:?} in:\n{text}"
        );
    }
    assert!(
        render(&metrics, false)
            .lines()
            .any(|line| line == "engram_observe_log_enabled 0")
    );
}

/// The text format: every sample belongs to a family that has HELP and TYPE, names and
/// labels are legal, values are numbers, and buckets are cumulative and end at +Inf.
#[test]
fn the_exposition_is_valid_prometheus_text() {
    let mut metrics = Metrics::default();
    metrics.ingest_line(&line("hook", ("timeout", 1000), 1010, 2));
    metrics.ingest_line(&line("api", ("ok", 80), 90, 0));
    for text in [render(&metrics, true), render(&Metrics::default(), false)] {
        assert!(text.ends_with('\n'));
        let mut typed: HashMap<String, String> = HashMap::new();
        let mut helped = Vec::new();
        for row in text.lines() {
            if let Some(rest) = row.strip_prefix("# HELP ") {
                helped.push(rest.split(' ').next().unwrap().to_string());
            } else if let Some(rest) = row.strip_prefix("# TYPE ") {
                let mut parts = rest.split(' ');
                let (name, kind) = (parts.next().unwrap(), parts.next().unwrap());
                assert!(["counter", "gauge", "histogram"].contains(&kind), "{row}");
                typed.insert(name.to_string(), kind.to_string());
            } else {
                assert!(!row.starts_with('#') && !row.is_empty(), "{row:?}");
                let (series, value) = row.rsplit_once(' ').expect(row);
                value.parse::<f64>().unwrap_or_else(|_| panic!("{row}"));
                let name = series.split('{').next().unwrap();
                assert!(
                    name.chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == ':'),
                    "{row}"
                );
                let family = ["_bucket", "_sum", "_count"]
                    .iter()
                    .find_map(|suffix| name.strip_suffix(suffix))
                    .filter(|family| typed.get(*family).is_some_and(|kind| kind == "histogram"))
                    .unwrap_or(name);
                assert!(typed.contains_key(family), "no # TYPE for {row}");
                assert!(
                    helped.iter().any(|name| name == family),
                    "no # HELP for {row}"
                );
                if let Some(labels) = series
                    .strip_prefix(name)
                    .and_then(|rest| rest.strip_prefix('{'))
                {
                    assert!(labels.ends_with('}'), "{row}");
                    for pair in labels.trim_end_matches('}').split("\",") {
                        let (key, quoted) = pair.split_once("=\"").expect(row);
                        assert!(
                            key.chars()
                                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                        );
                        assert!(
                            !quoted.trim_end_matches('"').contains(['"', '\\', '\n']),
                            "{row}"
                        );
                    }
                }
            }
        }
        // buckets are cumulative within one series
        let mut previous: Option<(String, f64)> = None;
        for row in text.lines().filter(|row| row.contains("_bucket{")) {
            let (series, value) = row.rsplit_once(' ').unwrap();
            let value: f64 = value.parse().unwrap();
            let group = series.rsplit_once(",le=").unwrap().0.to_string();
            if let Some((last_group, last)) = &previous
                && *last_group == group
            {
                assert!(value >= *last, "{row} is not cumulative");
            }
            previous = Some((group, value));
        }
        assert!(text.contains("le=\"+Inf\""));
    }
}

#[test]
fn the_reader_folds_in_appended_lines_and_survives_rotation() {
    let dir = scratch("reader").join("observe");
    std::fs::create_dir_all(&dir).unwrap();
    let log = log_path(&dir);
    let hook_ok = ("hook".to_string(), "fast".to_string(), "ok".to_string());
    assert_eq!(
        *Reader::new(dir.clone()).refresh(),
        Metrics::default(),
        "no file yet"
    );
    let mut reader = Reader::new(dir.clone());

    // the previous generation is read once, at the start
    std::fs::write(
        dir.join("recall.jsonl.1"),
        format!("{}\n", line("hook", ("ok", 5), 6, 0)),
    )
    .unwrap();
    std::fs::write(&log, format!("{}\n", line("hook", ("ok", 5), 6, 0))).unwrap();
    assert_eq!(reader.refresh().recalls[&hook_ok], 2);
    // nothing new: nothing counted twice
    assert_eq!(reader.refresh().recalls[&hook_ok], 2);

    // a half-written line waits for its newline
    {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        let whole = line("hook", ("ok", 5), 6, 0);
        file.write_all(&whole.as_bytes()[..10]).unwrap();
        assert_eq!(reader.refresh().recalls[&hook_ok], 2);
        file.write_all(&whole.as_bytes()[10..]).unwrap();
        file.write_all(b"\n").unwrap();
    }
    assert_eq!(reader.refresh().recalls[&hook_ok], 3);

    // rotation: a new, smaller file replaces the log
    std::fs::rename(&log, dir.join("recall.jsonl.1")).unwrap();
    std::fs::write(&log, format!("{}\n", line("mcp", ("ok", 5), 6, 0))).unwrap();
    let metrics = reader.refresh();
    assert_eq!(
        metrics.recalls[&("mcp".into(), "fast".into(), "ok".into())],
        1
    );
    assert_eq!(metrics.recalls[&hook_ok], 3);
    assert_eq!(metrics.parse_errors, 0);
    std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
}

/// A label value the log invents never becomes a series.
#[test]
fn unknown_label_values_collapse_to_other() {
    let mut metrics = Metrics::default();
    let mut record: Value = serde_json::from_str(&line("hook", ("ok", 1), 2, 0)).unwrap();
    record["source"] = "evil\"}{".into();
    record["mode"] = "x".into();
    record["outcome"] = "y".into();
    record["legs"]["vector"]["status"] = "weird".into();
    metrics.ingest_line(&record.to_string());
    let text = render(&metrics, true);
    assert!(
        text.contains("engram_recalls_total{source=\"other\",mode=\"other\",outcome=\"other\"} 1"),
        "{text}"
    );
    assert!(!text.contains("evil"));
    assert!(!text.contains("weird"));
}
