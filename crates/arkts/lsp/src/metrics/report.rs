//! The memory/object time-series report: one source, three forms.
//!
//! The ignored report test collects [`Sample`]s — one [`RuntimeStats`] document
//! per phase boundary — and this module turns them into the three artifacts a
//! reader consumes:
//!
//! * `samples.jsonl` — one JSON object per sample, the raw time series;
//! * `summary.json` — the per-phase peaks and totals, for a tool;
//! * `report.html` — a self-contained page for a human.
//!
//! All three are rendered from the same in-memory [`Report`], so they cannot
//! disagree; nothing here reads a file, takes a clock or touches a host. The
//! test owns the IO, the fixture and the process; this module owns the shape.
//!
//! # What a comparison may assert
//!
//! [`baseline_of`] captures a run's fixed inputs and its phase peaks.
//! [`compare`] refuses a baseline whose **schema version, workload hash, level,
//! interval, platform or mode set** differs, because such a comparison would be
//! between two different measurements. When the inputs match it reports every
//! delta and produces a [`Violation`] only for a field an explicit [`Budgets`]
//! value names: wall time, RSS and heap move with the machine, while an object
//! or cache ceiling is stable enough to assert — and only when asked.
//!
//! # Missing readings stay missing
//!
//! Every numeric field is read through [`Metric::value`]. A field that was not
//! read, or that the platform refused, becomes a `None` peak plus an entry in
//! [`PhaseSummary::unavailable`] carrying the document's own reason — never a
//! `0`, which would claim a measurement nobody took.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::metrics::contract::{Metric, RuntimeStats};

/// The report format's version. A comparison across versions is refused.
pub const REPORT_SCHEMA_VERSION: u32 = 1;

/// The raw time series, one JSON object per line.
pub const SAMPLES_FILE: &str = "samples.jsonl";
/// The aggregated peaks and totals.
pub const SUMMARY_FILE: &str = "summary.json";
/// The self-contained page.
pub const HTML_FILE: &str = "report.html";

/// Which producer collected a sample.
///
/// The distinction is part of the report, not decoration: the library producer
/// runs the metrics contract in-process, where the process readings describe the
/// **test binary** and are therefore reported unavailable with that reason,
/// while the process producer samples a real `hapx` session whose RSS and
/// heap readings are the `process:hapx` ones the contract names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Producer {
    /// An in-process run of the library's own phases.
    Library,
    /// A real `hapx serve lsp --experimental` session over stdio.
    Process,
}

impl Producer {
    /// Every producer, in report order.
    pub const ALL: &'static [Producer] = &[Producer::Library, Producer::Process];

    /// The stable spelling used in documents and file names.
    pub const fn name(self) -> &'static str {
        match self {
            Producer::Library => "library",
            Producer::Process => "process",
        }
    }
}

/// One collected document, tagged with the cell it belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sample {
    /// Which producer collected it.
    pub producer: Producer,
    /// The session mode the collection ran under (`off`, `basic`, `detailed`).
    pub mode: String,
    /// The phase boundary it was taken at.
    pub phase: String,
    /// Its index inside that cell, in collection order.
    pub index: u32,
    /// The document itself.
    pub stats: RuntimeStats,
}

/// The run's fixed inputs: what a comparison must match, and what a reader needs
/// to interpret the numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunMeta {
    /// [`REPORT_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// The report's own name, so a summary file identifies itself.
    pub report: String,
    /// The commit the binary was built from, when the environment names one.
    pub commit: String,
    /// `debug` or `release`, from the crate's compile-time profile.
    pub build_profile: String,
    /// The OS the run happened on.
    pub os: String,
    /// The architecture the run happened on.
    pub arch: String,
    /// The level every sample was collected at.
    pub level: String,
    /// The session sampling interval, in milliseconds.
    pub interval_ms: u64,
    /// The session modes the run covered, in run order.
    pub modes: Vec<String>,
    /// The producers the run covered.
    pub producers: Vec<String>,
    /// A human name for the workload.
    pub workload: String,
    /// The workload's canonical hash: the comparison's identity.
    pub workload_hash: String,
    /// Source files in the workload.
    pub workload_files: usize,
    /// Damaged files in the workload.
    pub workload_damaged: usize,
    /// Source bytes in the workload.
    pub workload_bytes: usize,
    /// The `source` strings of the process readings the run installed.
    pub process_sources: BTreeMap<String, String>,
    /// Free-form notes about this run's inputs and limits.
    pub notes: Vec<String>,
    /// When the run started, in milliseconds since the Unix epoch.
    pub started_ms: u64,
}

/// One cell's peaks and totals: one producer, one mode, one phase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseSummary {
    /// Which producer collected it.
    pub producer: Producer,
    /// The session mode.
    pub mode: String,
    /// The phase.
    pub phase: String,
    /// Documents collected in this cell.
    pub samples: u32,
    /// Highest `instances_live` per lifecycle class, by the class's stable name.
    pub live_peak: BTreeMap<String, u64>,
    /// The last `instances_live` per class: what the phase ended holding, which
    /// is what makes a hold-then-release pair visible in the aggregate.
    pub live_last: BTreeMap<String, u64>,
    /// Instances created over the cell, summed per class.
    pub created_total: BTreeMap<String, u64>,
    /// Instances finally released over the cell, summed per class.
    pub dropped_total: BTreeMap<String, u64>,
    /// Highest parse-cache entry count.
    pub cache_entries_peak: Option<u64>,
    /// Highest parse-cache accounted bytes.
    pub cache_bytes_peak: Option<u64>,
    /// Highest parse-cache eviction counter.
    pub cache_evictions_peak: Option<u64>,
    /// Highest published-file count.
    pub published_files_peak: Option<u64>,
    /// Highest resident set size.
    pub rss_peak: Option<u64>,
    /// Highest allocator in-use bytes.
    pub heap_in_use_peak: Option<u64>,
    /// Highest counted live bytes.
    pub heap_tracked_live_peak: Option<u64>,
    /// The largest counted-heap high-water mark observed.
    pub heap_tracked_peak_max: Option<u64>,
    /// Sum of the request pool's pending gauge over the cell, or `None` when
    /// the gauge was not read (its reason is in [`Self::unavailable`]).
    pub requests_pending_total: Option<u64>,
    /// Every field this cell could not read: its path and the document's reason.
    pub unavailable: BTreeMap<String, String>,
}

/// The aggregate: a report's inputs and its per-cell peaks, without the raw
/// series (which `samples.jsonl` already carries).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    /// The run's fixed inputs.
    pub meta: RunMeta,
    /// One summary per (producer, mode, phase) cell, in first-seen order.
    pub phases: Vec<PhaseSummary>,
}

/// One run: its inputs, its samples and their aggregation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// The run's fixed inputs.
    pub meta: RunMeta,
    /// Every collected document, in collection order.
    pub samples: Vec<Sample>,
    /// One summary per (producer, mode, phase) cell, in first-seen order.
    pub phases: Vec<PhaseSummary>,
}

impl Report {
    /// Aggregate `samples` for `meta` into a report: one cell per
    /// (producer, mode, phase), in first-seen order.
    pub fn assemble(meta: RunMeta, samples: Vec<Sample>) -> Report {
        let mut order: Vec<(Producer, String, String)> = Vec::new();
        let mut cells: BTreeMap<(Producer, String, String), PhaseSummary> = BTreeMap::new();
        for sample in &samples {
            let key = (sample.producer, sample.mode.clone(), sample.phase.clone());
            if !cells.contains_key(&key) {
                order.push(key.clone());
                cells.insert(key.clone(), PhaseSummary::empty(key.clone()));
            }
            if let Some(cell) = cells.get_mut(&key) {
                cell.absorb(&sample.stats);
            }
        }
        let phases = order
            .into_iter()
            .filter_map(|key| cells.remove(&key))
            .collect();
        Report {
            meta,
            samples,
            phases,
        }
    }
}

impl PhaseSummary {
    fn empty((producer, mode, phase): (Producer, String, String)) -> PhaseSummary {
        PhaseSummary {
            producer,
            mode,
            phase,
            samples: 0,
            live_peak: BTreeMap::new(),
            live_last: BTreeMap::new(),
            created_total: BTreeMap::new(),
            dropped_total: BTreeMap::new(),
            cache_entries_peak: None,
            cache_bytes_peak: None,
            cache_evictions_peak: None,
            published_files_peak: None,
            rss_peak: None,
            heap_in_use_peak: None,
            heap_tracked_live_peak: None,
            heap_tracked_peak_max: None,
            requests_pending_total: None,
            unavailable: BTreeMap::new(),
        }
    }

    /// Fold one document into this cell.
    fn absorb(&mut self, stats: &RuntimeStats) {
        self.samples += 1;
        for class in &stats.lifecycle.classes {
            let (Some(created), Some(dropped), Some(live)) = (
                class.instances_created.value(),
                class.instances_dropped.value(),
                class.instances_live.value(),
            ) else {
                // A census class always has these; a structural class says why
                // it does not, and that reason is recorded once per field.
                for (field, metric) in [
                    ("instances_created", &class.instances_created),
                    ("instances_dropped", &class.instances_dropped),
                    ("instances_live", &class.instances_live),
                ] {
                    if let Some(reason) = metric.reason.as_deref() {
                        self.unavailable
                            .entry(format!("lifecycle.{}.{field}", class.class))
                            .or_insert_with(|| reason.to_owned());
                    }
                }
                continue;
            };
            let entry = self.live_peak.entry(class.class.clone()).or_insert(live);
            *entry = (*entry).max(live);
            self.live_last.insert(class.class.clone(), live);
            *self.created_total.entry(class.class.clone()).or_default() += created;
            *self.dropped_total.entry(class.class.clone()).or_default() += dropped;
        }
        peak(&mut self.cache_entries_peak, &stats.parse_cache.entries);
        peak(
            &mut self.cache_bytes_peak,
            &stats.parse_cache.accounted_bytes,
        );
        peak(&mut self.cache_evictions_peak, &stats.parse_cache.evictions);
        peak(&mut self.published_files_peak, &stats.vfs.published_files);
        peak(&mut self.rss_peak, &stats.process.rss_bytes);
        peak(&mut self.heap_in_use_peak, &stats.process.heap_in_use_bytes);
        peak(
            &mut self.heap_tracked_live_peak,
            &stats.process.heap_tracked_live_bytes,
        );
        peak(
            &mut self.heap_tracked_peak_max,
            &stats.process.heap_tracked_peak_bytes,
        );
        match stats.requests.pending.value() {
            Some(value) => {
                self.requests_pending_total =
                    Some(self.requests_pending_total.unwrap_or(0) + value);
            }
            None => {
                // The gauge was not read: record why, so the total stays absent
                // rather than collapsing into a zero the report never measured.
                if let Some(reason) = stats.requests.pending.reason.as_deref() {
                    self.unavailable
                        .entry("requests.pending".to_owned())
                        .or_insert_with(|| reason.to_owned());
                }
            }
        }
        for (field, metric) in process_fields(stats) {
            if let Some(reason) = metric.reason.as_deref() {
                self.unavailable
                    .entry(field.to_owned())
                    .or_insert_with(|| reason.to_owned());
            }
        }
    }
}

/// The process readings, by their report path.
fn process_fields(stats: &RuntimeStats) -> [(&'static str, &Metric); 4] {
    [
        ("process.rss_bytes", &stats.process.rss_bytes),
        (
            "process.heap_in_use_bytes",
            &stats.process.heap_in_use_bytes,
        ),
        (
            "process.heap_tracked_live_bytes",
            &stats.process.heap_tracked_live_bytes,
        ),
        (
            "process.heap_tracked_peak_bytes",
            &stats.process.heap_tracked_peak_bytes,
        ),
    ]
}

/// Raise `slot` to the metric's value; a metric with no value leaves it alone.
fn peak(slot: &mut Option<u64>, metric: &Metric) {
    let Some(value) = metric.value() else {
        return;
    };
    let current = (*slot).map_or(value, |current| current.max(value));
    *slot = Some(current);
}

/// A baseline's identity: exactly the inputs a comparison must match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineMeta {
    /// [`REPORT_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// The build profile (`debug` or `release`) the baseline was taken with.
    ///
    /// Part of the identity, not a note: debug and release builds differ in
    /// codegen and in the `debug_assertions`-gated paths the repository really
    /// has, so a debug baseline is not comparable to a release run and the
    /// comparison must refuse rather than print deltas.
    pub build_profile: String,
    /// The workload's canonical hash.
    pub workload_hash: String,
    /// The level every sample was collected at.
    pub level: String,
    /// The session sampling interval, in milliseconds.
    pub interval_ms: u64,
    /// The OS the baseline was taken on.
    pub os: String,
    /// The architecture the baseline was taken on.
    pub arch: String,
    /// The session modes the baseline covered, in run order.
    pub modes: Vec<String>,
}

/// A run's identity and its phase peaks, as a file a later run can compare to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Baseline {
    /// What a comparison must match.
    pub meta: BaselineMeta,
    /// The peaks, one per (producer, mode, phase) cell.
    pub phases: Vec<PhaseSummary>,
}

/// Why a baseline cannot be compared to a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BaselineMismatch {
    /// The report format moved.
    SchemaVersion { baseline: u32, current: u32 },
    /// A different build profile produced it.
    BuildProfile { baseline: String, current: String },
    /// A different workload was measured.
    Workload { baseline: String, current: String },
    /// A different collection level was used.
    Level { baseline: String, current: String },
    /// A different sampling interval was used.
    Interval { baseline: u64, current: u64 },
    /// A different platform produced it.
    Platform { baseline: String, current: String },
    /// A different set of session modes was covered.
    Modes {
        baseline: Vec<String>,
        current: Vec<String>,
    },
}

impl fmt::Display for BaselineMismatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BaselineMismatch::SchemaVersion { baseline, current } => write!(
                formatter,
                "the baseline was written by report schema {baseline}, this run writes {current}"
            ),
            BaselineMismatch::BuildProfile { baseline, current } => write!(
                formatter,
                "the baseline was built as {baseline}, this run is a {current} build"
            ),
            BaselineMismatch::Workload { baseline, current } => write!(
                formatter,
                "the baseline measured workload {baseline}, this run measured {current}"
            ),
            BaselineMismatch::Level { baseline, current } => write!(
                formatter,
                "the baseline was collected at level {baseline}, this run at {current}"
            ),
            BaselineMismatch::Interval { baseline, current } => write!(
                formatter,
                "the baseline sampled every {baseline} ms, this run every {current} ms"
            ),
            BaselineMismatch::Platform { baseline, current } => write!(
                formatter,
                "the baseline was taken on {baseline}, this run on {current}"
            ),
            BaselineMismatch::Modes { baseline, current } => write!(
                formatter,
                "the baseline covered modes {baseline:?}, this run covered {current:?}"
            ),
        }
    }
}

impl std::error::Error for BaselineMismatch {}

/// Capture `report` as a baseline.
pub fn baseline_of(report: &Report) -> Baseline {
    Baseline {
        meta: BaselineMeta {
            schema_version: report.meta.schema_version,
            build_profile: report.meta.build_profile.clone(),
            workload_hash: report.meta.workload_hash.clone(),
            level: report.meta.level.clone(),
            interval_ms: report.meta.interval_ms,
            os: report.meta.os.clone(),
            arch: report.meta.arch.clone(),
            modes: report.meta.modes.clone(),
        },
        phases: report.phases.clone(),
    }
}

/// Refuse a baseline whose inputs differ from `meta`.
pub fn check_compatible(baseline: &Baseline, meta: &RunMeta) -> Result<(), BaselineMismatch> {
    if baseline.meta.schema_version != meta.schema_version {
        return Err(BaselineMismatch::SchemaVersion {
            baseline: baseline.meta.schema_version,
            current: meta.schema_version,
        });
    }
    if baseline.meta.build_profile != meta.build_profile {
        return Err(BaselineMismatch::BuildProfile {
            baseline: baseline.meta.build_profile.clone(),
            current: meta.build_profile.clone(),
        });
    }
    if baseline.meta.workload_hash != meta.workload_hash {
        return Err(BaselineMismatch::Workload {
            baseline: baseline.meta.workload_hash.clone(),
            current: meta.workload_hash.clone(),
        });
    }
    if baseline.meta.level != meta.level {
        return Err(BaselineMismatch::Level {
            baseline: baseline.meta.level.clone(),
            current: meta.level.clone(),
        });
    }
    if baseline.meta.interval_ms != meta.interval_ms {
        return Err(BaselineMismatch::Interval {
            baseline: baseline.meta.interval_ms,
            current: meta.interval_ms,
        });
    }
    let baseline_platform = format!("{}/{}", baseline.meta.os, baseline.meta.arch);
    let current_platform = format!("{}/{}", meta.os, meta.arch);
    if baseline_platform != current_platform {
        return Err(BaselineMismatch::Platform {
            baseline: baseline_platform,
            current: current_platform,
        });
    }
    if baseline.meta.modes != meta.modes {
        return Err(BaselineMismatch::Modes {
            baseline: baseline.meta.modes.clone(),
            current: meta.modes.clone(),
        });
    }
    Ok(())
}

/// The explicit ceilings a run may assert.
///
/// Every field is `None` by default, which is what makes "no budgets means no
/// assertion" structural: a comparison without budgets reports deltas and can
/// never fail. Wall time and RSS are deliberately not assertable by any budget
/// here — only object and cache ceilings, plus the counted heap the binary
/// itself maintains, are stable enough to name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Budgets {
    /// Highest live objects any lifecycle class may reach.
    pub max_live_objects: Option<u64>,
    /// Highest parse-cache entry count.
    pub max_cache_entries: Option<u64>,
    /// Highest parse-cache accounted bytes.
    pub max_cache_bytes: Option<u64>,
    /// Highest counted live bytes.
    pub max_heap_tracked_live_bytes: Option<u64>,
}

impl Budgets {
    /// Whether any ceiling was configured.
    pub const fn is_empty(&self) -> bool {
        self.max_live_objects.is_none()
            && self.max_cache_entries.is_none()
            && self.max_cache_bytes.is_none()
            && self.max_heap_tracked_live_bytes.is_none()
    }
}

/// One field's baseline, current and delta for one cell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparisonRow {
    /// The producer.
    pub producer: Producer,
    /// The session mode.
    pub mode: String,
    /// The phase.
    pub phase: String,
    /// The field's report path.
    pub field: String,
    /// The baseline reading, when the field was read there.
    pub baseline: Option<u64>,
    /// This run's reading, when the field was read here.
    pub current: Option<u64>,
    /// `current - baseline`, when both exist.
    pub delta: Option<i64>,
}

/// A configured ceiling that was exceeded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Violation {
    /// The producer.
    pub producer: Producer,
    /// The session mode.
    pub mode: String,
    /// The phase.
    pub phase: String,
    /// The field's report path.
    pub field: String,
    /// The configured ceiling.
    pub budget: u64,
    /// What was observed.
    pub observed: u64,
    /// A sentence a report can quote.
    pub message: String,
}

/// A comparison's rows and violations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comparison {
    /// Every comparable field, in cell then field order.
    pub rows: Vec<ComparisonRow>,
    /// The configured ceilings that were exceeded.
    pub violations: Vec<Violation>,
}

impl Comparison {
    /// Whether nothing exceeded a configured ceiling.
    pub fn is_clean(&self) -> bool {
        self.violations.is_empty()
    }
}

/// Compare `report` to `baseline`, refusing a mismatch and asserting only the
/// ceilings [`Budgets`] names.
pub fn compare(
    baseline: &Baseline,
    report: &Report,
    budgets: &Budgets,
) -> Result<Comparison, BaselineMismatch> {
    check_compatible(baseline, &report.meta)?;
    let mut rows = Vec::new();
    let mut violations = Vec::new();
    for current in &report.phases {
        let Some(previous) = baseline.phases.iter().find(|cell| {
            cell.producer == current.producer
                && cell.mode == current.mode
                && cell.phase == current.phase
        }) else {
            continue;
        };
        for (field, before, after) in comparable_fields(previous, current) {
            let delta = match (before, after) {
                (Some(before), Some(after)) => Some(
                    i64::try_from(after).unwrap_or(i64::MAX)
                        - i64::try_from(before).unwrap_or(i64::MAX),
                ),
                _ => None,
            };
            rows.push(ComparisonRow {
                producer: current.producer,
                mode: current.mode.clone(),
                phase: current.phase.clone(),
                field: field.to_owned(),
                baseline: before,
                current: after,
                delta,
            });
        }
        for (field, observed, budget) in [
            (
                "live.objects.peak",
                current.live_peak.values().copied().max(),
                budgets.max_live_objects,
            ),
            (
                "parse_cache.entries",
                current.cache_entries_peak,
                budgets.max_cache_entries,
            ),
            (
                "parse_cache.accounted_bytes",
                current.cache_bytes_peak,
                budgets.max_cache_bytes,
            ),
            (
                "process.heap_tracked_live_bytes",
                current.heap_tracked_live_peak,
                budgets.max_heap_tracked_live_bytes,
            ),
        ] {
            let (Some(observed), Some(budget)) = (observed, budget) else {
                continue;
            };
            if observed > budget {
                violations.push(Violation {
                    producer: current.producer,
                    mode: current.mode.clone(),
                    phase: current.phase.clone(),
                    field: field.to_owned(),
                    budget,
                    observed,
                    message: format!(
                        "{} {} {}: {field} peaked at {observed}, above the configured budget {budget}",
                        current.producer.name(),
                        current.mode,
                        current.phase
                    ),
                });
            }
        }
    }
    Ok(Comparison { rows, violations })
}

/// The `(field, baseline, current)` triples two cells share.
fn comparable_fields(
    before: &PhaseSummary,
    after: &PhaseSummary,
) -> Vec<(&'static str, Option<u64>, Option<u64>)> {
    vec![
        (
            "parse_cache.entries",
            before.cache_entries_peak,
            after.cache_entries_peak,
        ),
        (
            "parse_cache.accounted_bytes",
            before.cache_bytes_peak,
            after.cache_bytes_peak,
        ),
        (
            "parse_cache.evictions",
            before.cache_evictions_peak,
            after.cache_evictions_peak,
        ),
        (
            "vfs.published_files",
            before.published_files_peak,
            after.published_files_peak,
        ),
        ("process.rss_bytes", before.rss_peak, after.rss_peak),
        (
            "process.heap_in_use_bytes",
            before.heap_in_use_peak,
            after.heap_in_use_peak,
        ),
        (
            "process.heap_tracked_live_bytes",
            before.heap_tracked_live_peak,
            after.heap_tracked_live_peak,
        ),
        (
            "live.objects.peak",
            before.live_peak.values().copied().max(),
            after.live_peak.values().copied().max(),
        ),
    ]
}

/// One sample per line, in collection order: the raw series.
pub fn samples_jsonl(samples: &[Sample]) -> Result<String, serde_json::Error> {
    let mut out = String::new();
    for sample in samples {
        out.push_str(&serde_json::to_string(sample)?);
        out.push('\n');
    }
    Ok(out)
}

/// The aggregation as JSON: the report's inputs and cells, without a second
/// copy of the raw series.
pub fn summary_json(report: &Report) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(&Summary {
        meta: report.meta.clone(),
        phases: report.phases.clone(),
    })
}

/// The self-contained page: inline CSS and inline SVG, no network, no script.
pub fn html(report: &Report) -> String {
    let meta = &report.meta;
    let mut out = String::with_capacity(16 * 1024);
    out.push_str("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n");
    out.push_str("<title>hapx memory report</title>\n<style>\n");
    out.push_str(
        "body{font:14px/1.5 -apple-system,system-ui,sans-serif;margin:2rem;max-width:70rem}\
         h1{font-size:1.4rem}h2{font-size:1.1rem;margin-top:1.6rem}\
         table{border-collapse:collapse;margin:.6rem 0;width:100%}\
         th,td{border:1px solid #ccc;padding:.2rem .5rem;text-align:right}\
         th:first-child,td:first-child{text-align:left}\
         .muted{color:#666}code{background:#f4f4f4;padding:0 .2rem}\
         svg{display:block;margin:.4rem 0}\n",
    );
    out.push_str("</style>\n</head>\n<body>\n");
    out.push_str("<h1>hapx runtime memory &amp; object report</h1>\n");
    out.push_str("<p class=\"muted\">One source: this page, <code>");
    out.push_str(SAMPLES_FILE);
    out.push_str("</code> and <code>");
    out.push_str(SUMMARY_FILE);
    out.push_str("</code> are rendered from the same collected documents.</p>\n");

    out.push_str("<h2>Run</h2>\n<table>\n");
    let rows: [(&str, String); 15] = [
        ("schema", meta.schema_version.to_string()),
        ("commit", meta.commit.clone()),
        ("profile", meta.build_profile.clone()),
        ("platform", format!("{}/{}", meta.os, meta.arch)),
        ("level", meta.level.clone()),
        ("interval", format!("{} ms", meta.interval_ms)),
        ("modes", meta.modes.join(", ")),
        ("producers", meta.producers.join(", ")),
        ("workload", meta.workload.clone()),
        ("workload hash", meta.workload_hash.clone()),
        ("files", meta.workload_files.to_string()),
        ("damaged", meta.workload_damaged.to_string()),
        ("bytes", meta.workload_bytes.to_string()),
        ("started", meta.started_ms.to_string()),
        ("samples", report.samples.len().to_string()),
    ];
    for (key, value) in rows {
        out.push_str("<tr><th>");
        out.push_str(key);
        out.push_str("</th><td>");
        out.push_str(&escape(&value));
        out.push_str("</td></tr>\n");
    }
    out.push_str("</table>\n");

    if !meta.process_sources.is_empty() {
        out.push_str("<h2>Process reading sources</h2>\n<table>\n");
        for (field, source) in &meta.process_sources {
            out.push_str("<tr><th>");
            out.push_str(&escape(field));
            out.push_str("</th><td>");
            out.push_str(&escape(source));
            out.push_str("</td></tr>\n");
        }
        out.push_str("</table>\n");
    }

    for producer in Producer::ALL {
        let cells: Vec<&PhaseSummary> = report
            .phases
            .iter()
            .filter(|cell| cell.producer == *producer)
            .collect();
        if cells.is_empty() {
            continue;
        }
        out.push_str("<h2>Producer <code>");
        out.push_str(producer.name());
        out.push_str("</code></h2>\n");
        out.push_str(
            "<table>\n<tr><th>mode</th><th>phase</th><th>samples</th><th>live objects (peak)</th>\
             <th>live objects (last)</th><th>created</th><th>dropped</th><th>cache entries</th>\
             <th>cache bytes</th><th>published files</th><th>RSS</th><th>heap in use</th>\
             <th>counted live</th></tr>\n",
        );
        for cell in &cells {
            out.push_str("<tr><td>");
            out.push_str(&escape(&cell.mode));
            out.push_str("</td><td>");
            out.push_str(&escape(&cell.phase));
            out.push_str("</td><td>");
            out.push_str(&cell.samples.to_string());
            out.push_str("</td><td>");
            out.push_str(&number(cell.live_peak.values().copied().max()));
            out.push_str("</td><td>");
            out.push_str(&number(cell.live_last.values().copied().max()));
            out.push_str("</td><td>");
            out.push_str(&number(cell.created_total.values().copied().max()));
            out.push_str("</td><td>");
            out.push_str(&number(cell.dropped_total.values().copied().max()));
            out.push_str("</td><td>");
            out.push_str(&number(cell.cache_entries_peak));
            out.push_str("</td><td>");
            out.push_str(&number(cell.cache_bytes_peak));
            out.push_str("</td><td>");
            out.push_str(&number(cell.published_files_peak));
            out.push_str("</td><td>");
            out.push_str(&number(cell.rss_peak));
            out.push_str("</td><td>");
            out.push_str(&number(cell.heap_in_use_peak));
            out.push_str("</td><td>");
            out.push_str(&number(cell.heap_tracked_live_peak));
            out.push_str("</td></tr>\n");
        }
        out.push_str("</table>\n");

        for cell in &cells {
            let series: Vec<u64> = report
                .samples
                .iter()
                .filter(|sample| {
                    sample.producer == cell.producer
                        && sample.mode == cell.mode
                        && sample.phase == cell.phase
                })
                .filter_map(|sample| {
                    sample
                        .stats
                        .lifecycle
                        .classes
                        .iter()
                        .filter_map(|class| class.instances_live.value())
                        .max()
                })
                .collect();
            out.push_str("<p class=\"muted\"><code>");
            out.push_str(&escape(&cell.mode));
            out.push(' ');
            out.push_str(&escape(&cell.phase));
            out.push_str("</code> live objects per sample</p>\n");
            out.push_str(&sparkline(&series));
        }

        let mut reasons: BTreeMap<&str, &str> = BTreeMap::new();
        for cell in &cells {
            for (field, reason) in &cell.unavailable {
                reasons.entry(field.as_str()).or_insert(reason.as_str());
            }
        }
        if !reasons.is_empty() {
            out.push_str("<h2>Unavailable readings</h2>\n<table>\n");
            for (field, reason) in reasons {
                out.push_str("<tr><th>");
                out.push_str(&escape(field));
                out.push_str("</th><td>");
                out.push_str(&escape(reason));
                out.push_str("</td></tr>\n");
            }
            out.push_str("</table>\n");
        }
    }

    if !meta.notes.is_empty() {
        out.push_str("<h2>Notes</h2>\n<ul>\n");
        for note in &meta.notes {
            out.push_str("<li>");
            out.push_str(&escape(note));
            out.push_str("</li>\n");
        }
        out.push_str("</ul>\n");
    }
    out.push_str(
        "<p class=\"muted\">Wall time, RSS and heap are display-only unless a run configured a \
         budget for them; object and cache ceilings are the default-assertable quantities. \
         A comparison also requires the same schema, workload hash, level, interval, platform \
         and mode set.</p>\n",
    );
    out.push_str("</body>\n</html>\n");
    out
}

/// A value, or `unavailable` — never a fabricated zero.
fn number(value: Option<u64>) -> String {
    match value {
        Some(value) => value.to_string(),
        None => "unavailable".to_owned(),
    }
}

/// An inline, script-free polyline of `values`, or a note when there is none.
fn sparkline(values: &[u64]) -> String {
    if values.is_empty() {
        return "<p class=\"muted\">no samples</p>\n".to_owned();
    }
    let width = 600.0_f64;
    let height = 60.0_f64;
    let highest = values.iter().copied().max().unwrap_or(0).max(1) as f64;
    let step = if values.len() > 1 {
        width / (values.len() - 1) as f64
    } else {
        0.0
    };
    let mut points = String::new();
    for (index, value) in values.iter().enumerate() {
        let x = index as f64 * step;
        let y = height - (*value as f64 / highest) * height;
        if index > 0 {
            points.push(' ');
        }
        points.push_str(&format!("{x:.1},{y:.1}"));
    }
    format!(
        "<svg width=\"{width:.0}\" height=\"{height:.0}\" viewBox=\"0 0 {width:.0} {height:.0}\" \
         role=\"img\" aria-label=\"series, max {}\">\
         <polyline fill=\"none\" stroke=\"#333\" stroke-width=\"1.5\" points=\"{points}\"/></svg>\n",
        values.iter().copied().max().unwrap_or(0)
    )
}

/// HTML-escape the five characters that change a document's meaning.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// A 64-bit FNV-1a hash of the workload descriptor, as 16 hex digits.
///
/// Pure and dependency-free: the hash is the comparison's identity, so it must
/// be stable across machines and runs, and a reader must be able to recompute it
/// from the descriptor in the report.
pub fn workload_hash(descriptor: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in descriptor.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::collect::{Gauges, assemble};
    use crate::metrics::contract::Level;

    fn meta(level: Level, workload: &str) -> RunMeta {
        let mut process_sources = BTreeMap::new();
        process_sources.insert("process.rss_bytes".to_owned(), "reader".to_owned());
        RunMeta {
            schema_version: REPORT_SCHEMA_VERSION,
            report: "memory_report".to_owned(),
            commit: "test".to_owned(),
            build_profile: "debug".to_owned(),
            os: "macos".to_owned(),
            arch: "aarch64".to_owned(),
            level: level.name().to_owned(),
            interval_ms: 500,
            modes: vec!["detailed".to_owned()],
            producers: vec!["library".to_owned(), "process".to_owned()],
            workload: workload.to_owned(),
            workload_hash: workload_hash(workload),
            workload_files: 16,
            workload_damaged: 1,
            workload_bytes: 4096,
            process_sources,
            notes: vec!["a note with <angle> & ampersand".to_owned()],
            started_ms: 1_700_000_000_000,
        }
    }

    fn sample(producer: Producer, phase: &str, index: u32, level: Level, revision: u64) -> Sample {
        let mut gauges = Gauges::test_fixture(level);
        gauges.revision = revision;
        Sample {
            producer,
            mode: level.name().to_owned(),
            phase: phase.to_owned(),
            index,
            stats: assemble(level, gauges),
        }
    }

    fn report() -> Report {
        let level = Level::Detailed;
        Report::assemble(
            meta(level, "corpus:2x8"),
            vec![
                sample(Producer::Library, "after_load", 0, level, 1),
                sample(Producer::Library, "after_load", 1, level, 1),
                sample(Producer::Library, "cache_clear", 0, level, 2),
                sample(Producer::Process, "session_loaded", 0, level, 1),
            ],
        )
    }

    #[test]
    fn the_jsonl_is_one_line_per_sample_and_round_trips() {
        let report = report();
        let jsonl = samples_jsonl(&report.samples).expect("serializes");
        let lines: Vec<&str> = jsonl.lines().collect();
        assert_eq!(lines.len(), report.samples.len());
        for (line, sample) in lines.iter().zip(&report.samples) {
            let parsed: Sample = serde_json::from_str(line).expect("one sample per line");
            assert_eq!(&parsed, sample);
        }
        assert!(jsonl.ends_with('\n'), "a JSONL file ends its last line");
    }

    #[test]
    fn the_summary_is_the_same_report_the_other_two_forms_come_from() {
        let report = report();
        let summary = summary_json(&report).expect("serializes");
        let parsed: Summary = serde_json::from_str(&summary).expect("round trips");
        assert_eq!(parsed.meta, report.meta);
        assert_eq!(parsed.phases, report.phases);
        let value: serde_json::Value = serde_json::from_str(&summary).expect("JSON");
        assert!(
            value.get("samples").is_none(),
            "the aggregate carries no top-level copy of the raw series: {summary}"
        );
        assert_eq!(parsed.phases.len(), 3, "three cells, in first-seen order");
        assert_eq!(parsed.meta.workload_hash, report.meta.workload_hash);
        // The aggregation is per cell: two samples folded into one.
        let after = parsed
            .phases
            .iter()
            .find(|cell| cell.phase == "after_load")
            .expect("the cell");
        assert_eq!(after.samples, 2);
        assert!(after.cache_entries_peak.is_some());
        // Every *census* class carries a live total; the structural class says
        // why it has none instead.
        let census = crate::metrics::lifecycle::LifecycleClass::ALL
            .iter()
            .filter(|class| {
                class.coverage() == crate::metrics::lifecycle::LifecycleCoverage::Census
            })
            .count();
        assert_eq!(after.live_peak.len(), census);
        assert_eq!(
            after.live_peak.len() + 1,
            crate::metrics::lifecycle::LifecycleClass::ALL.len()
        );
    }

    #[test]
    fn an_unread_field_is_unavailable_with_its_reason_and_never_zero() {
        // `off` reads nothing, so every process field carries the off reason.
        let level = Level::Off;
        let report = Report::assemble(
            meta(level, "corpus:2x8"),
            vec![sample(Producer::Library, "before_load", 0, level, 0)],
        );
        let cell = &report.phases[0];
        assert_eq!(cell.rss_peak, None, "no fabricated zero");
        assert_eq!(cell.heap_tracked_live_peak, None);
        assert_eq!(
            cell.requests_pending_total, None,
            "an unread request gauge is absent, not a zero the report never measured"
        );
        for field in [
            "process.rss_bytes",
            "process.heap_in_use_bytes",
            "process.heap_tracked_live_bytes",
            "process.heap_tracked_peak_bytes",
            "requests.pending",
        ] {
            let reason = cell
                .unavailable
                .get(field)
                .unwrap_or_else(|| panic!("{field} has a reason"));
            assert!(!reason.is_empty(), "{field}: {reason}");
        }
    }

    #[test]
    fn the_html_is_self_contained_escaped_and_deterministic() {
        let report = report();
        let page = html(&report);
        assert!(page.starts_with("<!DOCTYPE html>"), "a whole document");
        for external in ["http://", "https://", "src=", "<script", "href="] {
            assert!(
                !page.contains(external),
                "the page must not reach the network: {external}"
            );
        }
        for needle in [
            "after_load",
            "cache_clear",
            "session_loaded",
            "library",
            "process",
            report.meta.workload_hash.as_str(),
            "&lt;angle&gt; &amp; ampersand",
            "Unavailable readings",
        ] {
            assert!(page.contains(needle), "{needle} missing from the page");
        }
        assert_eq!(page, html(&report), "rendering is deterministic");
        // Two producers, so two sections with their own tables.
        assert_eq!(page.matches("Producer <code>").count(), 2);
    }

    #[test]
    fn a_cell_with_no_samples_still_renders_a_series_note() {
        let page = sparkline(&[]);
        assert!(page.contains("no samples"), "{page}");
        let one = sparkline(&[7]);
        assert!(one.contains("<svg"), "{one}");
        assert!(
            one.contains("0.0,0.0"),
            "a single point is a flat line: {one}"
        );
    }

    #[test]
    fn a_comparison_refuses_every_input_that_differs() {
        let report = report();
        let baseline = baseline_of(&report);

        // The matching run is accepted.
        assert_eq!(check_compatible(&baseline, &report.meta), Ok(()));

        let mutate = |change: &dyn Fn(&mut RunMeta)| {
            let mut other = report.meta.clone();
            change(&mut other);
            check_compatible(&baseline, &other)
        };
        assert!(matches!(
            mutate(&|meta| meta.schema_version += 1),
            Err(BaselineMismatch::SchemaVersion { .. })
        ));
        // Debug and release are behaviourally distinct builds in this
        // repository, so their baselines are not comparable.
        assert!(matches!(
            mutate(&|meta| meta.build_profile = "release".to_owned()),
            Err(BaselineMismatch::BuildProfile { .. })
        ));
        assert!(matches!(
            mutate(&|meta| meta.workload_hash = "other".to_owned()),
            Err(BaselineMismatch::Workload { .. })
        ));
        assert!(matches!(
            mutate(&|meta| meta.level = "deep".to_owned()),
            Err(BaselineMismatch::Level { .. })
        ));
        assert!(matches!(
            mutate(&|meta| meta.interval_ms = 5),
            Err(BaselineMismatch::Interval { .. })
        ));
        assert!(matches!(
            mutate(&|meta| meta.os = "linux".to_owned()),
            Err(BaselineMismatch::Platform { .. })
        ));
        assert!(matches!(
            mutate(&|meta| meta.modes = vec!["basic".to_owned()]),
            Err(BaselineMismatch::Modes { .. })
        ));
        // The refusal names both sides, so a reader can see what moved.
        let profiles = mutate(&|meta| meta.build_profile = "release".to_owned()).unwrap_err();
        let text = profiles.to_string();
        assert!(
            text.contains("release") && text.contains(&baseline.meta.build_profile),
            "{text}"
        );
        let refusal = mutate(&|meta| meta.workload_hash = "other".to_owned()).unwrap_err();
        let text = refusal.to_string();
        assert!(
            text.contains("other") && text.contains(&baseline.meta.workload_hash),
            "{text}"
        );
    }

    #[test]
    fn without_budgets_a_comparison_reports_deltas_and_can_never_fail() {
        let report = report();
        let baseline = baseline_of(&report);
        let comparison = compare(&baseline, &report, &Budgets::default()).expect("compatible");
        assert!(comparison.is_clean());
        assert!(!comparison.rows.is_empty(), "the fields are still reported");
        assert!(
            comparison.rows.iter().all(|row| row.delta == Some(0)),
            "the same run compared to itself has zero deltas: {:?}",
            comparison.rows
        );
    }

    #[test]
    fn a_configured_budget_is_the_only_way_a_comparison_fails() {
        let mut report = report();
        let baseline = baseline_of(&report);
        // Move the live object peak and the cache entry peak well past zero.
        for sample in &mut report.samples {
            if let Some(class) = sample.stats.lifecycle.classes.first_mut() {
                class.instances_live = Metric::measured(
                    9_999,
                    crate::metrics::contract::Unit::Count,
                    crate::metrics::contract::Quantity::Measured,
                    "test",
                    "test",
                    crate::metrics::contract::Cost::Constant,
                );
            }
        }
        report.phases = Report::assemble(report.meta.clone(), report.samples.clone()).phases;

        // No budgets: the very same drift is reported, not failed.
        let without = compare(&baseline, &report, &Budgets::default()).expect("compatible");
        assert!(without.is_clean(), "{:?}", without.violations);
        assert!(
            without
                .rows
                .iter()
                .any(|row| row.delta.is_some_and(|delta| delta > 0)),
            "the drift is visible in the rows"
        );

        // A budget below the observed peak is a violation, named with the cell.
        let budgets = Budgets {
            max_live_objects: Some(10),
            ..Budgets::default()
        };
        let with = compare(&baseline, &report, &budgets).expect("compatible");
        assert!(!with.is_clean());
        let violation = &with.violations[0];
        assert_eq!(violation.field, "live.objects.peak");
        assert_eq!(violation.budget, 10);
        assert_eq!(violation.observed, 9_999);
        for needle in ["library", "detailed", "after_load"] {
            assert!(
                violation.message.contains(needle),
                "{needle} missing from {}",
                violation.message
            );
        }
    }

    #[test]
    fn a_budget_that_is_not_exceeded_passes() {
        let report = report();
        let baseline = baseline_of(&report);
        let budgets = Budgets {
            max_live_objects: Some(u64::MAX),
            max_cache_entries: Some(u64::MAX),
            max_cache_bytes: Some(u64::MAX),
            max_heap_tracked_live_bytes: Some(u64::MAX),
        };
        assert!(!budgets.is_empty());
        let comparison = compare(&baseline, &report, &budgets).expect("compatible");
        assert!(comparison.is_clean());
    }

    #[test]
    fn the_workload_hash_is_stable_and_sensitive() {
        let hash = workload_hash("corpus:2x8/files=16/damaged=1/bytes=4096");
        assert_eq!(hash.len(), 16);
        assert!(hash.chars().all(|character| character.is_ascii_hexdigit()));
        assert_eq!(
            hash,
            workload_hash("corpus:2x8/files=16/damaged=1/bytes=4096")
        );
        assert_ne!(
            hash,
            workload_hash("corpus:2x8/files=16/damaged=1/bytes=4097")
        );
        // A known value, pinned so the function cannot be swapped silently.
        assert_eq!(workload_hash(""), "cbf29ce484222325");
        assert_eq!(workload_hash("a"), "af63dc4c8601ec8c");
    }
}
