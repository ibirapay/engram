//! The `prometheus` observe add-on: Prometheus text derived from the recall telemetry.
//!
//! Why the log and not in-process counters: the recalls worth counting happen in
//! other processes. The prompt hook is a one-shot process per prompt and the MCP
//! server one per session, so a counter inside `engram-app` (the only long-lived
//! process, which serves `/metrics`) would see none of them. The telemetry file is
//! the one place every recall already lands, so the endpoint reads it back: a
//! [`Reader`] keeps a byte offset into `recall.jsonl` and folds each new line into
//! cumulative counters, so a scrape costs the lines written since the last one.
//!
//! The counters are cumulative since the process started and the first scrape folds in
//! what the retained log (`recall.jsonl.1` and `recall.jsonl`) already holds, so they
//! are monotonic and a restart is an ordinary counter reset to Prometheus. A line
//! written in the instant a rotation happens, between two scrapes, can be missed;
//! scrape more often than the log rotates (it holds tens of thousands of recalls).

use super::{LEGS, LegStatus, log_path};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;

/// Upper bounds of the latency histograms, in milliseconds.
pub const BUCKETS_MS: [u64; 11] = [5, 10, 25, 50, 100, 250, 500, 1000, 2500, 5000, 15_000];

/// The most one refresh reads. A larger backlog is folded in over several scrapes.
const MAX_READ: u64 = 16 << 20;

/// The label values a line may carry. Anything else is `other`, so a corrupt or newer
/// line cannot grow the number of series.
const SOURCES: [&str; 3] = ["hook", "mcp", "api"];
const MODES: [&str; 2] = ["fast", "full"];
const OUTCOMES: [&str; 3] = ["ok", "timeout", "error"];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Histogram {
    /// Observations per bucket (not cumulative); the last slot is `+Inf`.
    buckets: [u64; BUCKETS_MS.len() + 1],
    sum_ms: u64,
    count: u64,
}

impl Histogram {
    fn observe(&mut self, ms: u64) {
        let slot = BUCKETS_MS
            .iter()
            .position(|bound| ms <= *bound)
            .unwrap_or(BUCKETS_MS.len());
        self.buckets[slot] += 1;
        self.sum_ms = self.sum_ms.saturating_add(ms);
        self.count += 1;
    }
}

/// Everything the endpoint reports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Metrics {
    /// (source, mode, outcome) -> recalls.
    pub recalls: BTreeMap<(String, String, String), u64>,
    /// (leg, status) -> recalls.
    pub legs: BTreeMap<(String, String), u64>,
    /// leg -> latency of the recalls where it ran (ok, timeout or error).
    pub leg_ms: BTreeMap<String, Histogram>,
    /// source -> the caller's total latency.
    pub recall_ms: BTreeMap<String, Histogram>,
    pub injected: u64,
    pub injected_facts: u64,
    /// kept, dropped, unknown.
    pub floor: [u64; 3],
    pub parse_errors: u64,
}

fn closed<'a>(value: Option<&'a str>, allowed: &[&'a str]) -> &'a str {
    value
        .and_then(|value| allowed.iter().copied().find(|each| *each == value))
        .unwrap_or("other")
}

impl Metrics {
    /// Fold one log line in. A line that is not a telemetry record counts as a parse
    /// error and changes nothing else.
    pub fn ingest_line(&mut self, line: &str) {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            self.parse_errors += 1;
            return;
        };
        if record.get("v").and_then(Value::as_u64).is_none() {
            self.parse_errors += 1;
            return;
        }
        let text = |key: &str| record.get(key).and_then(Value::as_str);
        let number = |value: Option<&Value>| value.and_then(Value::as_u64).unwrap_or(0);
        let source = closed(text("source"), &SOURCES);
        let key = (
            source.to_string(),
            closed(text("mode"), &MODES).to_string(),
            closed(text("outcome"), &OUTCOMES).to_string(),
        );
        *self.recalls.entry(key).or_default() += 1;
        if let Some(legs) = record.get("legs").and_then(Value::as_object) {
            for name in LEGS {
                let Some(leg) = legs.get(name) else { continue };
                let Some(status) = leg
                    .get("status")
                    .and_then(Value::as_str)
                    .and_then(|status| LegStatus::ALL.into_iter().find(|s| s.name() == status))
                else {
                    continue;
                };
                *self
                    .legs
                    .entry((name.to_string(), status.name().to_string()))
                    .or_default() += 1;
                // Only a leg that ran has a latency worth a histogram.
                if matches!(
                    status,
                    LegStatus::Ok | LegStatus::Timeout | LegStatus::Error
                ) {
                    self.leg_ms
                        .entry(name.to_string())
                        .or_default()
                        .observe(number(leg.get("ms")));
                }
            }
        }
        self.recall_ms
            .entry(source.to_string())
            .or_default()
            .observe(number(record.get("total_ms")));
        self.injected += number(record.get("injected"));
        self.injected_facts += number(record.get("injected_facts"));
        if let Some(floor) = record.get("floor").filter(|floor| floor.is_object()) {
            for (slot, key) in ["kept", "dropped", "unknown"].into_iter().enumerate() {
                self.floor[slot] += number(floor.get(key));
            }
        }
    }
}

/// Reads `recall.jsonl` incrementally into a [`Metrics`].
pub struct Reader {
    dir: PathBuf,
    started: bool,
    /// (device, inode) of the file the offset refers to.
    identity: Option<(u64, u64)>,
    offset: u64,
    metrics: Metrics,
}

impl Reader {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            started: false,
            identity: None,
            offset: 0,
            metrics: Metrics::default(),
        }
    }

    /// Fold in whatever was appended since the last call, and return the totals. The
    /// first call also folds in the previous generation (`recall.jsonl.1`).
    pub fn refresh(&mut self) -> &Metrics {
        use std::os::unix::fs::MetadataExt;
        if !self.started {
            self.started = true;
            let previous = self.dir.join("recall.jsonl.1");
            if let Ok(mut file) = std::fs::File::open(previous) {
                let mut text = String::new();
                if file
                    .by_ref()
                    .take(MAX_READ)
                    .read_to_string(&mut text)
                    .is_ok()
                {
                    // The tail of a capped read may be a partial line; a parse error.
                    for line in text.lines().filter(|line| !line.trim().is_empty()) {
                        self.metrics.ingest_line(line);
                    }
                }
            }
        }
        let path = log_path(&self.dir);
        let Ok(mut file) = std::fs::File::open(&path) else {
            return &self.metrics;
        };
        let Ok(meta) = file.metadata() else {
            return &self.metrics;
        };
        let identity = (meta.dev(), meta.ino());
        // Rotated (another file) or truncated: start the new file from its beginning.
        if self.identity != Some(identity) || meta.len() < self.offset {
            self.identity = Some(identity);
            self.offset = 0;
        }
        if meta.len() <= self.offset || file.seek(SeekFrom::Start(self.offset)).is_err() {
            return &self.metrics;
        }
        let mut bytes = Vec::new();
        if file.take(MAX_READ).read_to_end(&mut bytes).is_err() {
            return &self.metrics;
        }
        // Only complete lines: a writer may be mid-append.
        let Some(end) = bytes.iter().rposition(|byte| *byte == b'\n') else {
            return &self.metrics;
        };
        for line in String::from_utf8_lossy(&bytes[..end]).lines() {
            if !line.trim().is_empty() {
                self.metrics.ingest_line(line);
            }
        }
        self.offset += end as u64 + 1;
        &self.metrics
    }
}

fn seconds(ms: u64) -> String {
    format!("{}", ms as f64 / 1000.0)
}

fn histogram(
    out: &mut String,
    name: &str,
    label: &str,
    series: &BTreeMap<String, Histogram>,
    wanted: &[&str],
) {
    for value in wanted {
        let empty = Histogram::default();
        let hist = series.get(*value).unwrap_or(&empty);
        let mut cumulative = 0;
        for (slot, bound) in BUCKETS_MS.iter().enumerate() {
            cumulative += hist.buckets[slot];
            out.push_str(&format!(
                "{name}_bucket{{{label}=\"{value}\",le=\"{}\"}} {cumulative}\n",
                seconds(*bound)
            ));
        }
        out.push_str(&format!(
            "{name}_bucket{{{label}=\"{value}\",le=\"+Inf\"}} {}\n",
            hist.count
        ));
        out.push_str(&format!(
            "{name}_sum{{{label}=\"{value}\"}} {}\n{name}_count{{{label}=\"{value}\"}} {}\n",
            seconds(hist.sum_ms),
            hist.count
        ));
    }
}

/// The Prometheus text exposition (version 0.0.4) for `metrics`. `log_enabled` is
/// whether the `log` add-on is on, so an empty page can be told from a switched-off one.
pub fn render(metrics: &Metrics, log_enabled: bool) -> String {
    let mut out = String::new();
    out.push_str("# HELP engram_observe_log_enabled 1 when the log observe add-on is on (recall telemetry is being written).\n");
    out.push_str("# TYPE engram_observe_log_enabled gauge\n");
    out.push_str(&format!(
        "engram_observe_log_enabled {}\n",
        u8::from(log_enabled)
    ));

    out.push_str("# HELP engram_recalls_total Recalls in the telemetry log, by who ran them, the mode and how they ended.\n");
    out.push_str("# TYPE engram_recalls_total counter\n");
    for ((source, mode, outcome), count) in &metrics.recalls {
        out.push_str(&format!(
            "engram_recalls_total{{source=\"{source}\",mode=\"{mode}\",outcome=\"{outcome}\"}} {count}\n"
        ));
    }

    out.push_str("# HELP engram_recall_leg_total Recalls by leg and how the leg went (ok, timeout, error, skipped, disabled).\n");
    out.push_str("# TYPE engram_recall_leg_total counter\n");
    for leg in LEGS {
        for status in LegStatus::ALL {
            let count = metrics
                .legs
                .get(&(leg.to_string(), status.name().to_string()))
                .copied()
                .unwrap_or(0);
            out.push_str(&format!(
                "engram_recall_leg_total{{leg=\"{leg}\",status=\"{}\"}} {count}\n",
                status.name()
            ));
        }
    }

    out.push_str("# HELP engram_recall_leg_duration_seconds How long a recall leg ran, for the recalls where it ran.\n");
    out.push_str("# TYPE engram_recall_leg_duration_seconds histogram\n");
    histogram(
        &mut out,
        "engram_recall_leg_duration_seconds",
        "leg",
        &metrics.leg_ms,
        &LEGS,
    );

    out.push_str(
        "# HELP engram_recall_duration_seconds The caller's total recall latency, by who ran it.\n",
    );
    out.push_str("# TYPE engram_recall_duration_seconds histogram\n");
    histogram(
        &mut out,
        "engram_recall_duration_seconds",
        "source",
        &metrics.recall_ms,
        &["hook", "mcp", "api"],
    );

    out.push_str(
        "# HELP engram_recall_injected_memories_total Memories put in front of the model.\n",
    );
    out.push_str("# TYPE engram_recall_injected_memories_total counter\n");
    out.push_str(&format!(
        "engram_recall_injected_memories_total {}\n",
        metrics.injected
    ));
    out.push_str(
        "# HELP engram_recall_injected_facts_total Graph facts put in front of the model.\n",
    );
    out.push_str("# TYPE engram_recall_injected_facts_total counter\n");
    out.push_str(&format!(
        "engram_recall_injected_facts_total {}\n",
        metrics.injected_facts
    ));

    out.push_str("# HELP engram_recall_floor_total Relevance floor verdicts per recalled memory (recalls with recall.inject.min_cosine set).\n");
    out.push_str("# TYPE engram_recall_floor_total counter\n");
    for (slot, decision) in ["kept", "dropped", "unknown"].into_iter().enumerate() {
        out.push_str(&format!(
            "engram_recall_floor_total{{decision=\"{decision}\"}} {}\n",
            metrics.floor[slot]
        ));
    }

    out.push_str(
        "# HELP engram_observe_log_parse_errors_total Telemetry log lines that were not records.\n",
    );
    out.push_str("# TYPE engram_observe_log_parse_errors_total counter\n");
    out.push_str(&format!(
        "engram_observe_log_parse_errors_total {}\n",
        metrics.parse_errors
    ));
    out
}
