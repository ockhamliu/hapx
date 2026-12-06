// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Reproducible analysis of a JSONL report.
//!
//! The recorder writes raw cases; this module turns one report (or an old and
//! a new report) into the numbers judges: per-method P50/P95/P99/
//! max, failures/timeouts/empty answers, the full >30 ms list, the
//! cold/hot/edited and per-file first-access groups, and the owner's two
//! reporting scopes:
//!
//! * **absolute** — hot local/import/member references, hover, definition and
//!   completion are held to one absolute 30 ms end-to-end threshold;
//! * **relative to the official backend** — SDK references, cold/first
//!   requests and workspace/symbol are compared with the official server's P95
//!   (hapx P95 must not exceed twice the official P95) and are never folded
//!   into the absolute count.
//!
//! Every classification rule below is a deterministic function of the recorded
//! case; the report keeps both scopes and the exception rows so a reader can
//! re-derive them. A case set comparison (`--against`) checks stable case IDs
//! across two reports: duplicates, missing, extra and identity mismatches.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::File,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{coords::SourcePosition, performance::percentile};

/// The analysis report schema.
pub const ANALYSIS_SCHEMA: &str = "hapx-debug/analysis";
/// The analysis report version.
pub const ANALYSIS_VERSION: u32 = 1;
/// The owner-frozen absolute threshold for hot local interaction.
pub const DEFAULT_ABSOLUTE_THRESHOLD_MS: f64 = 30.0;
/// The owner-frozen relative allowance against the official backend.
pub const DEFAULT_RELATIVE_FACTOR: f64 = 2.0;
/// How many identity rows a report and a set comparison keep as samples.
pub const SAMPLE_LIMIT: usize = 50;

/// Inputs of one analysis.
#[derive(Debug, Clone)]
pub struct AnalysisOptions {
    /// The report to analyze.
    pub input: PathBuf,
    /// An older recording whose case IDs must equal the input's.
    pub against: Option<PathBuf>,
    pub absolute_threshold_ms: f64,
    pub relative_factor: f64,
}

impl AnalysisOptions {
    pub fn new(input: PathBuf) -> Self {
        Self {
            input,
            against: None,
            absolute_threshold_ms: DEFAULT_ABSOLUTE_THRESHOLD_MS,
            relative_factor: DEFAULT_RELATIVE_FACTOR,
        }
    }
}

/// The complete analysis report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalysisReport {
    pub schema: String,
    pub version: u32,
    pub input: PathBuf,
    pub run: RunFacts,
    pub counts: Counts,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub denominators: Option<Value>,
    pub thresholds: Thresholds,
    /// The two owner scopes plus the descriptive phase/access groups.
    pub groups: Vec<GroupReport>,
    pub relative_comparison: Vec<RelativeMethodStats>,
    pub over_threshold: OverThresholdReport,
    pub exceptions: Vec<ExceptionRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub case_sets: Option<CaseSetReport>,
}

/// What the report header named.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunFacts {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference_machine: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_manifest: Option<Value>,
}

/// Status counts over the final line of every case ID.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Counts {
    pub lines: u64,
    pub result_records: u64,
    pub cases: u64,
    pub duplicate_case_ids: u64,
    pub completed: u64,
    pub empty_answers: u64,
    pub error: u64,
    pub timeout: u64,
    pub cancelled: u64,
    pub unsupported: u64,
    pub not_run: u64,
}

/// The thresholds the report applied.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Thresholds {
    pub absolute_ms: f64,
    pub relative_factor: f64,
    pub source: String,
}

/// One named sample group.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupReport {
    pub name: String,
    pub description: String,
    pub samples: u64,
    pub empty_answers: u64,
    pub methods: Vec<MethodStats>,
}

/// A method's distribution inside one group.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MethodStats {
    pub method: String,
    pub samples: u64,
    pub empty_answers: u64,
    pub p50_ms: Option<f64>,
    pub p95_ms: Option<f64>,
    pub p99_ms: Option<f64>,
    pub max_ms: Option<f64>,
    pub over_threshold: u64,
}

/// The hapx/official comparison of one method in the relative scope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelativeMethodStats {
    pub method: String,
    pub hapx_samples: u64,
    pub hapx_p95_ms: Option<f64>,
    pub official_samples: u64,
    pub official_p95_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ratio: Option<f64>,
    /// `within_relative`, `exceeds_relative`, `insufficient_samples` or
    /// `official_unavailable`.
    pub status: String,
}

/// The full >threshold case listing, by method and sampled in the report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OverThresholdReport {
    pub threshold_ms: f64,
    pub count: u64,
    pub by_method: BTreeMap<String, u64>,
    pub sample: Vec<CaseRow>,
}

/// One case identity row for a breach or an exception.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaseRow {
    pub case_id: String,
    pub ordinal: u64,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_position: Option<SourcePosition>,
    pub phase: String,
    pub duration_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

/// One relative-scope exception that needs a recorded reason.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExceptionRow {
    pub method: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hapx_p95_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub official_p95_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ratio: Option<f64>,
    pub impact: String,
}

/// The stable-case-ID set comparison between two recordings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaseSetReport {
    pub expected: PathBuf,
    pub actual: PathBuf,
    pub expected_records: u64,
    pub actual_records: u64,
    pub expected_unique: u64,
    pub actual_unique: u64,
    pub expected_duplicates: u64,
    pub actual_duplicates: u64,
    pub missing_count: u64,
    pub extra_count: u64,
    pub identity_mismatch_count: u64,
    pub missing: Vec<CaseIdentity>,
    pub extra: Vec<CaseIdentity>,
    pub identity_mismatches: Vec<IdentityMismatch>,
    pub equal: bool,
}

/// One case's identity, independent of its answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaseIdentity {
    pub case_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_position: Option<SourcePosition>,
}

/// The same case ID carrying different method/file/position in two reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdentityMismatch {
    pub case_id: String,
    pub expected: CaseIdentity,
    pub actual: CaseIdentity,
}

/// One analyzed case before grouping.
#[derive(Debug, Clone)]
struct CaseSample {
    case_id: String,
    ordinal: u64,
    method: String,
    file: Option<String>,
    source_position: Option<SourcePosition>,
    phase: String,
    status: String,
    duration_ms: Option<f64>,
    empty: bool,
    session: u32,
    /// For references: whether any returned location is outside the project.
    /// `None` when the report does not say; kept instead of the whole answer so
    /// a multi-gigabyte report stays streamable.
    result_external: Option<bool>,
    official_duration_ms: Option<f64>,
    scope: GroupKind,
    /// `first_access` or `repeat`: the first request that touches this file
    /// in this session.
    access: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupKind {
    Absolute,
    Relative,
    Other,
}

impl GroupKind {
    fn as_str(self) -> &'static str {
        match self {
            GroupKind::Absolute => "absolute",
            GroupKind::Relative => "relative",
            GroupKind::Other => "other",
        }
    }
}

impl CaseSample {
    fn completed_timed(&self) -> bool {
        self.status == "completed" && self.duration_ms.is_some()
    }
}

/// Analyze one report, optionally checking its stable case IDs against another.
pub fn analyze(options: &AnalysisOptions) -> Result<AnalysisReport> {
    let (samples, run, counts, denominators) = read_report(&options.input)?;
    let mut samples = samples;
    for sample in &mut samples {
        sample.scope = classify(sample);
    }
    let mut groups = Vec::new();
    for (name, description) in [
        (
            "absolute",
            "hot local/import/member references, hover, definition and completion; absolute 30 ms",
        ),
        (
            "relative",
            "SDK references, cold/first requests and workspace/symbol; compared with the official P95",
        ),
        (
            "other",
            "edited (index-updated) requests, document methods and code actions; descriptive only",
        ),
        ("cold", "first usable answer of a session"),
        ("hot", "repeated requests after the first usable answer"),
        (
            "edited",
            "requests preceded by a deterministic document edit",
        ),
        (
            "first_access",
            "first request that touches a file in a session",
        ),
        (
            "repeat",
            "later requests on a file already touched in a session",
        ),
    ] {
        let selected: Vec<&CaseSample> = match name {
            "absolute" => samples
                .iter()
                .filter(|s| s.scope == GroupKind::Absolute)
                .collect(),
            "relative" => samples
                .iter()
                .filter(|s| s.scope == GroupKind::Relative)
                .collect(),
            "other" => samples
                .iter()
                .filter(|s| s.scope == GroupKind::Other)
                .collect(),
            "cold" | "hot" | "edited" => samples.iter().filter(|s| s.phase == name).collect(),
            "first_access" | "repeat" => samples.iter().filter(|s| s.access == name).collect(),
            _ => unreachable!("group name comes from the fixed table"),
        };
        groups.push(group_report(
            name,
            description,
            &selected,
            options.absolute_threshold_ms,
        ));
    }
    let relative_comparison = relative_comparison(&samples, options.relative_factor);
    let exceptions = exception_rows(&relative_comparison);
    let over = over_threshold(&samples, options.absolute_threshold_ms);
    let case_sets = match &options.against {
        Some(against) => Some(compare_case_sets(against, &options.input)?),
        None => None,
    };
    Ok(AnalysisReport {
        schema: ANALYSIS_SCHEMA.to_owned(),
        version: ANALYSIS_VERSION,
        input: options.input.clone(),
        run,
        counts,
        denominators,
        thresholds: Thresholds {
            absolute_ms: options.absolute_threshold_ms,
            relative_factor: options.relative_factor,
            source: "owner decision 2026-11-21: absolute 30 ms for hot local interaction; SDK/ \
                     cold/workspace relative to the official P95 (hapx <= official x 2)"
                .to_owned(),
        },
        groups,
        relative_comparison,
        over_threshold: over,
        exceptions,
        case_sets,
    })
}

/// Read a report into final-per-case samples and its header facts.
fn read_report(path: &Path) -> Result<(Vec<CaseSample>, RunFacts, Counts, Option<Value>)> {
    let file =
        File::open(path).with_context(|| format!("cannot read the report {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut run = RunFacts::default();
    let mut counts = Counts::default();
    let mut denominators = None;
    let mut samples: Vec<CaseSample> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .with_context(|| format!("cannot read a line of {}", path.display()))?;
        if read == 0 {
            break;
        }
        if line.trim().is_empty() {
            continue;
        }
        counts.lines += 1;
        let value: Value = serde_json::from_str(line.trim())
            .with_context(|| format!("{} line {} is not JSON", path.display(), counts.lines))?;
        match value.get("type").and_then(Value::as_str) {
            Some("run") => {
                run.run_id = string_field(&value, "runId");
                run.mode = string_field(&value, "mode");
                run.tool = value
                    .get("tool")
                    .and_then(|tool| tool.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                run.project_root = value
                    .get("project")
                    .and_then(|project| project.get("canonicalRoot"))
                    .and_then(Value::as_str)
                    .map(PathBuf::from);
                run.reference_machine = value.get("referenceMachine").cloned();
                run.plan_manifest = value
                    .get("plan")
                    .and_then(|plan| plan.get("pointFile"))
                    .cloned();
                denominators = value
                    .get("plan")
                    .and_then(|plan| plan.get("denominators"))
                    .cloned();
            }
            Some("result") => {
                counts.result_records += 1;
                let Some(sample) = case_sample(&value, run.project_root.as_deref()) else {
                    continue;
                };
                match index.get(&sample.case_id) {
                    Some(position) => {
                        counts.duplicate_case_ids += 1;
                        samples[*position] = sample;
                    }
                    None => {
                        index.insert(sample.case_id.clone(), samples.len());
                        samples.push(sample);
                    }
                }
            }
            _ => {}
        }
    }
    counts.cases = samples.len() as u64;
    mark_file_access(&mut samples);
    for sample in &samples {
        match sample.status.as_str() {
            "completed" => {
                counts.completed += 1;
                if sample.empty {
                    counts.empty_answers += 1;
                }
            }
            "error" => counts.error += 1,
            "timeout" => counts.timeout += 1,
            "cancelled" => counts.cancelled += 1,
            "unsupported" => counts.unsupported += 1,
            "not_run" => counts.not_run += 1,
            _ => {}
        }
    }
    Ok((samples, run, counts, denominators))
}

fn case_sample(value: &Value, project_root: Option<&Path>) -> Option<CaseSample> {
    let case_id = value.get("caseId").and_then(Value::as_str)?.to_owned();
    let method = value.get("method").and_then(Value::as_str)?.to_owned();
    let compare = value.get("compare");
    let method_value = value.get("method").and_then(Value::as_str)?;
    let result_external = (method_value == "textDocument/references")
        .then(|| references_external(value.get("result"), project_root))
        .flatten();
    let mut sample = CaseSample {
        case_id,
        ordinal: value.get("ordinal").and_then(Value::as_u64).unwrap_or(0),
        method,
        file: value.get("file").and_then(Value::as_str).map(str::to_owned),
        source_position: value
            .get("sourcePosition")
            .and_then(|position| serde_json::from_value(position.clone()).ok()),
        phase: value
            .get("phase")
            .and_then(Value::as_str)
            .unwrap_or("hot")
            .to_owned(),
        status: value
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        duration_ms: value.get("durationMs").and_then(Value::as_f64),
        empty: value
            .get("emptyAnswer")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        session: value.get("session").and_then(Value::as_u64).unwrap_or(0) as u32,
        result_external,
        official_duration_ms: compare
            .and_then(|compare| compare.get("officialDurationMs"))
            .and_then(Value::as_f64),
        scope: GroupKind::Other,
        access: "repeat".to_owned(),
    };
    sample.scope = GroupKind::Other;
    Some(sample)
}

/// Mark the first request that touches a file in a session. The sample vector
/// is in first-seen order, so ordinal order gives the chronological answer.
fn mark_file_access(samples: &mut [CaseSample]) {
    let mut order: Vec<usize> = (0..samples.len()).collect();
    order.sort_by_key(|index| samples[*index].ordinal);
    let mut seen: std::collections::HashSet<(u32, String)> = std::collections::HashSet::new();
    for index in order {
        let key = (
            samples[index].session,
            samples[index].file.clone().unwrap_or_default(),
        );
        if seen.insert(key) {
            samples[index].access = "first_access".to_owned();
        }
    }
}

fn classify(sample: &CaseSample) -> GroupKind {
    if sample.phase == "cold" {
        return GroupKind::Relative;
    }
    if sample.phase == "edited" {
        return GroupKind::Other;
    }
    match sample.method.as_str() {
        "workspace/symbol" => GroupKind::Relative,
        "textDocument/references" => match sample.result_external {
            Some(true) => GroupKind::Relative,
            Some(false) => GroupKind::Absolute,
            None => GroupKind::Other,
        },
        "textDocument/hover" | "textDocument/definition" | "textDocument/completion" => {
            GroupKind::Absolute
        }
        _ => GroupKind::Other,
    }
}

/// Whether a references answer touches a file outside the frozen project.
///
/// `None` means the report does not carry enough information (no project root
/// or a result shape that is not a location list), so the case stays
/// unclassified instead of being counted in either owner scope.
fn references_external(result: Option<&Value>, project_root: Option<&Path>) -> Option<bool> {
    let root = project_root?;
    let prefix = format!("file://{}", root.display());
    let locations = result?.as_array()?;
    Some(locations.iter().any(|location| {
        location
            .get("uri")
            .and_then(Value::as_str)
            .is_some_and(|uri| !uri.starts_with(&prefix))
    }))
}

fn group_report(
    name: &str,
    description: &str,
    samples: &[&CaseSample],
    threshold_ms: f64,
) -> GroupReport {
    let mut by_method: BTreeMap<&str, Vec<&CaseSample>> = BTreeMap::new();
    for sample in samples {
        by_method
            .entry(sample.method.as_str())
            .or_default()
            .push(sample);
    }
    let methods: Vec<MethodStats> = by_method
        .into_iter()
        .map(|(method, samples)| method_stats(method, &samples, threshold_ms))
        .collect();
    GroupReport {
        name: name.to_owned(),
        description: description.to_owned(),
        samples: samples
            .iter()
            .filter(|sample| sample.completed_timed())
            .count() as u64,
        empty_answers: samples.iter().filter(|sample| sample.empty).count() as u64,
        methods,
    }
}

fn method_stats(method: &str, samples: &[&CaseSample], threshold_ms: f64) -> MethodStats {
    let mut durations: Vec<f64> = samples
        .iter()
        .filter(|sample| sample.completed_timed())
        .filter_map(|sample| sample.duration_ms)
        .collect();
    durations.sort_by(f64::total_cmp);
    let over = durations
        .iter()
        .filter(|value| **value > threshold_ms)
        .count() as u64;
    MethodStats {
        method: method.to_owned(),
        samples: durations.len() as u64,
        empty_answers: samples.iter().filter(|sample| sample.empty).count() as u64,
        p50_ms: percentile(&durations, 50.0),
        p95_ms: percentile(&durations, 95.0),
        p99_ms: percentile(&durations, 99.0),
        max_ms: durations.last().copied(),
        over_threshold: over,
    }
}

fn relative_comparison(samples: &[CaseSample], factor: f64) -> Vec<RelativeMethodStats> {
    let mut hapx: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    let mut official: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    for sample in samples {
        if sample.scope != GroupKind::Relative || !sample.completed_timed() {
            continue;
        }
        let Some(duration) = sample.duration_ms else {
            continue;
        };
        hapx.entry(sample.method.as_str())
            .or_default()
            .push(duration);
        if let Some(official_duration) = sample.official_duration_ms {
            official
                .entry(sample.method.as_str())
                .or_default()
                .push(official_duration);
        }
    }
    let mut methods: Vec<&str> = hapx.keys().copied().collect();
    for method in official.keys() {
        if !hapx.contains_key(method) {
            methods.push(method);
        }
    }
    methods.sort_unstable();
    methods
        .into_iter()
        .map(|method| {
            let mut hapx_durations = hapx.remove(method).unwrap_or_default();
            hapx_durations.sort_by(f64::total_cmp);
            let mut official_durations = official.remove(method).unwrap_or_default();
            official_durations.sort_by(f64::total_cmp);
            let hapx_p95 = percentile(&hapx_durations, 95.0);
            let official_p95 = percentile(&official_durations, 95.0);
            let (status, ratio) = match (hapx_p95, official_p95) {
                (Some(hapx_p95), Some(official_p95)) => {
                    let ratio = hapx_p95 / official_p95.max(f64::MIN_POSITIVE);
                    let status = if ratio <= factor {
                        "within_relative"
                    } else {
                        "exceeds_relative"
                    };
                    (status, Some(ratio))
                }
                (Some(_), None) => ("official_unavailable", None),
                _ => ("insufficient_samples", None),
            };
            RelativeMethodStats {
                method: method.to_owned(),
                hapx_samples: hapx_durations.len() as u64,
                hapx_p95_ms: hapx_p95,
                official_samples: official_durations.len() as u64,
                official_p95_ms: official_p95,
                ratio,
                status: status.to_owned(),
            }
        })
        .collect()
}

fn exception_rows(comparison: &[RelativeMethodStats]) -> Vec<ExceptionRow> {
    comparison
        .iter()
        .filter(|stats| stats.status != "within_relative")
        .map(|stats| ExceptionRow {
            method: stats.method.clone(),
            reason: match stats.status.as_str() {
                "exceeds_relative" => "hapx P95 is above twice the official P95".to_owned(),
                "official_unavailable" => {
                    "no official timing was recorded for this method, so the relative criterion \
                     cannot be met"
                        .to_owned()
                }
                _ => "no comparable sample; the relative criterion is inconclusive".to_owned(),
            },
            hapx_p95_ms: stats.hapx_p95_ms,
            official_p95_ms: stats.official_p95_ms,
            ratio: stats.ratio,
            impact: "listed as an exception, not folded into the absolute 30 ms count".to_owned(),
        })
        .collect()
}

fn over_threshold(samples: &[CaseSample], threshold_ms: f64) -> OverThresholdReport {
    let mut breaches: Vec<&CaseSample> = samples
        .iter()
        .filter(|sample| sample.completed_timed())
        .filter(|sample| sample.duration_ms.unwrap_or(0.0) > threshold_ms)
        .collect();
    breaches.sort_by(|left, right| {
        right
            .duration_ms
            .unwrap_or(0.0)
            .total_cmp(&left.duration_ms.unwrap_or(0.0))
            .then_with(|| left.ordinal.cmp(&right.ordinal))
    });
    let mut by_method: BTreeMap<String, u64> = BTreeMap::new();
    for sample in &breaches {
        *by_method.entry(sample.method.clone()).or_default() += 1;
    }
    let sample = breaches
        .iter()
        .take(SAMPLE_LIMIT)
        .map(|sample| CaseRow {
            case_id: sample.case_id.clone(),
            ordinal: sample.ordinal,
            method: sample.method.clone(),
            file: sample.file.clone(),
            source_position: sample.source_position,
            phase: sample.phase.clone(),
            duration_ms: sample.duration_ms.unwrap_or(0.0),
            scope: Some(sample.scope.as_str().to_owned()),
        })
        .collect();
    OverThresholdReport {
        threshold_ms,
        count: breaches.len() as u64,
        by_method,
        sample,
    }
}

/// Write the full >30 ms list as JSONL, one case per line, so the report stays
/// a summary while the complete list stays machine-readable.
pub fn write_breaches(report: &AnalysisReport, path: &Path) -> Result<u64> {
    let (samples, _, _, _) = read_report(&report.input)?;
    let mut writer = std::io::BufWriter::new(
        File::create(path)
            .with_context(|| format!("cannot create the breach listing {}", path.display()))?,
    );
    let mut written = 0u64;
    for sample in &samples {
        if !sample.completed_timed() {
            continue;
        }
        let Some(duration) = sample.duration_ms else {
            continue;
        };
        if duration <= report.thresholds.absolute_ms {
            continue;
        }
        let row = CaseRow {
            case_id: sample.case_id.clone(),
            ordinal: sample.ordinal,
            method: sample.method.clone(),
            file: sample.file.clone(),
            source_position: sample.source_position,
            phase: sample.phase.clone(),
            duration_ms: duration,
            scope: Some(classify(sample).as_str().to_owned()),
        };
        serde_json::to_writer(&mut writer, &row)?;
        use std::io::Write as _;
        writer.write_all(b"\n")?;
        written += 1;
    }
    Ok(written)
}

/// Compare the stable case IDs of two recordings.
pub fn compare_case_sets(expected_path: &Path, actual_path: &Path) -> Result<CaseSetReport> {
    let (expected_records, expected_map, expected_duplicates) =
        read_case_identities(expected_path)?;
    let (actual_records, actual_map, actual_duplicates) = read_case_identities(actual_path)?;
    let expected_keys: BTreeSet<&String> = expected_map.keys().collect();
    let actual_keys: BTreeSet<&String> = actual_map.keys().collect();
    let missing_ids: Vec<&String> = expected_keys.difference(&actual_keys).copied().collect();
    let extra_ids: Vec<&String> = actual_keys.difference(&expected_keys).copied().collect();
    let mismatched_ids: Vec<&String> = expected_keys
        .intersection(&actual_keys)
        .copied()
        .filter(|case_id| expected_map[*case_id] != actual_map[*case_id])
        .collect();
    Ok(CaseSetReport {
        expected: expected_path.to_path_buf(),
        actual: actual_path.to_path_buf(),
        expected_records,
        actual_records,
        expected_unique: expected_keys.len() as u64,
        actual_unique: actual_keys.len() as u64,
        expected_duplicates,
        actual_duplicates,
        missing_count: missing_ids.len() as u64,
        extra_count: extra_ids.len() as u64,
        identity_mismatch_count: mismatched_ids.len() as u64,
        missing: missing_ids
            .iter()
            .take(SAMPLE_LIMIT)
            .map(|case_id| expected_map[*case_id].clone())
            .collect(),
        extra: extra_ids
            .iter()
            .take(SAMPLE_LIMIT)
            .map(|case_id| actual_map[*case_id].clone())
            .collect(),
        identity_mismatches: mismatched_ids
            .iter()
            .take(SAMPLE_LIMIT)
            .map(|case_id| IdentityMismatch {
                case_id: (*case_id).clone(),
                expected: expected_map[*case_id].clone(),
                actual: actual_map[*case_id].clone(),
            })
            .collect(),
        equal: missing_ids.is_empty()
            && extra_ids.is_empty()
            && mismatched_ids.is_empty()
            && expected_keys.len() == actual_keys.len(),
    })
}

/// Read every `caseId` identity, last line per ID, plus the duplicate count.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IdentityLine {
    #[serde(default)]
    case_id: Option<String>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    file: Option<String>,
    #[serde(default)]
    source_position: Option<SourcePosition>,
}

fn read_case_identities(path: &Path) -> Result<(u64, BTreeMap<String, CaseIdentity>, u64)> {
    let file = File::open(path)
        .with_context(|| format!("cannot read the recording {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut identities: BTreeMap<String, CaseIdentity> = BTreeMap::new();
    let mut records = 0u64;
    let mut duplicates = 0u64;
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .with_context(|| format!("cannot read a line of {}", path.display()))?;
        if read == 0 {
            break;
        }
        if line.trim().is_empty() {
            continue;
        }
        let line: IdentityLine = serde_json::from_str(line.trim())
            .with_context(|| format!("{} line {} is not JSON", path.display(), records + 1))?;
        let Some(case_id) = line.case_id else {
            continue;
        };
        records += 1;
        let identity = CaseIdentity {
            case_id: case_id.clone(),
            method: line.method,
            file: line.file,
            source_position: line.source_position,
        };
        if identities.insert(case_id, identity).is_some() {
            duplicates += 1;
        }
    }
    Ok((records, identities, duplicates))
}

fn string_field(value: &Value, field: &str) -> Option<String> {
    value.get(field).and_then(Value::as_str).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result_line(
        case_id: &str,
        method: &str,
        phase: &str,
        duration: f64,
        file: &str,
        official: Option<f64>,
    ) -> Value {
        serde_json::json!({
            "type": "result",
            "schema": "hapx-debug/lsp",
            "schemaVersion": 2,
            "caseId": case_id,
            "ordinal": duration as u64,
            "method": method,
            "status": "completed",
            "file": file,
            "sourcePosition": { "line": 1, "column": 1 },
            "phase": phase,
            "durationMs": duration,
            "emptyAnswer": false,
            "resultPresent": true,
            "result": [],
            "compare": official.map(|official| serde_json::json!({
                "status": "compared",
                "verdict": "agree",
                "officialDurationMs": official,
                "officialResultPresent": true,
            })),
        })
    }

    fn result_line_with_locations(
        case_id: &str,
        phase: &str,
        duration: f64,
        file: &str,
        official: Option<f64>,
        locations: Value,
    ) -> Value {
        let mut value = result_line(
            case_id,
            "textDocument/references",
            phase,
            duration,
            file,
            official,
        );
        value["result"] = locations;
        value
    }

    fn report(directory: &Path, lines: &[Value]) -> PathBuf {
        use std::io::Write as _;
        let digest = lines
            .iter()
            .map(|line| line.to_string())
            .collect::<String>();
        let hash = crate::identity::sha256_bytes(digest.as_bytes());
        let name = format!("report-{}.jsonl", &hash[..16]);
        let path = directory.join(name);
        let mut file = File::create(&path).unwrap();
        writeln!(
            file,
            "{}",
            serde_json::json!({
                "type": "run",
                "runId": "run-1",
                "mode": "compare",
                "tool": { "name": "hapx-debug", "version": "0.0.1" },
                "project": { "canonicalRoot": "/p" },
                "plan": { "pointFile": { "path": "positions.json", "sha256": "a" }, "denominators": { "totalCases": 6 } },
            })
        )
        .unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
        path
    }

    #[test]
    fn analysis_splits_the_two_owner_scopes_and_lists_absolute_breaches() {
        let directory = tempfile::tempdir().unwrap();
        let path = report(
            directory.path(),
            &[
                result_line(
                    "hover-hot",
                    "textDocument/hover",
                    "hot",
                    40.0,
                    "a.ets",
                    None,
                ),
                result_line(
                    "hover-hot-ok",
                    "textDocument/hover",
                    "hot",
                    5.0,
                    "a.ets",
                    None,
                ),
                result_line(
                    "cold-hover",
                    "textDocument/hover",
                    "cold",
                    500.0,
                    "a.ets",
                    None,
                ),
                result_line_with_locations(
                    "sdk-ref",
                    "hot",
                    900.0,
                    "a.ets",
                    Some(100.0),
                    serde_json::json!([{
                        "uri": "file:///sdk/ets/api/lib.d.ts",
                        "range": { "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 3 } },
                    }]),
                ),
                result_line_with_locations(
                    "local-ref",
                    "hot",
                    12.0,
                    "a.ets",
                    Some(10.0),
                    serde_json::json!([{
                        "uri": "file:///p/a.ets",
                        "range": { "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 3 } },
                    }]),
                ),
                result_line(
                    "symbol",
                    "workspace/symbol",
                    "hot",
                    5000.0,
                    "a.ets",
                    Some(50.0),
                ),
            ],
        );
        let mut options = AnalysisOptions::new(path);
        options.against = None;
        let analysis = analyze(&options).unwrap();
        let absolute = analysis
            .groups
            .iter()
            .find(|group| group.name == "absolute")
            .unwrap();
        assert_eq!(absolute.samples, 3, "hover x2 and the local references");
        // The >30 ms listing is the complete list across every scope; the two
        // owner scopes are what decide pass/fail.
        assert_eq!(analysis.over_threshold.count, 4);
        assert_eq!(analysis.over_threshold.sample[0].case_id, "symbol");
        assert_eq!(analysis.over_threshold.by_method["textDocument/hover"], 2);
        assert_eq!(
            analysis.over_threshold.sample[0].scope.as_deref(),
            Some("relative")
        );
        let relative = analysis
            .groups
            .iter()
            .find(|group| group.name == "relative")
            .unwrap();
        assert_eq!(
            relative.samples, 3,
            "cold hover, SDK references, workspace/symbol"
        );
        let comparison: BTreeMap<&str, &RelativeMethodStats> = analysis
            .relative_comparison
            .iter()
            .map(|stats| (stats.method.as_str(), stats))
            .collect();
        assert_eq!(
            comparison["textDocument/references"].status,
            "exceeds_relative"
        );
        let exceptions: Vec<&str> = analysis
            .exceptions
            .iter()
            .map(|exception| exception.method.as_str())
            .collect();
        assert!(exceptions.contains(&"textDocument/references"));
        assert!(exceptions.contains(&"workspace/symbol"));
        // A relative method with no official sample can be neither within nor
        // outside the relative criterion, so it is an explicit exception.
        assert!(exceptions.contains(&"textDocument/hover"));
    }

    #[test]
    fn case_id_sets_report_missing_extra_duplicates_and_identity_drift() {
        let directory = tempfile::tempdir().unwrap();
        let expected = report(
            directory.path(),
            &[
                result_line("a", "textDocument/hover", "hot", 1.0, "a.ets", None),
                result_line("b", "textDocument/hover", "hot", 1.0, "a.ets", None),
            ],
        );
        let actual = report(
            directory.path(),
            &[
                result_line("a", "textDocument/hover", "hot", 1.0, "a.ets", None),
                result_line("b", "textDocument/definition", "hot", 1.0, "a.ets", None),
                result_line("b", "textDocument/definition", "hot", 1.0, "a.ets", None),
                result_line("c", "textDocument/hover", "hot", 1.0, "a.ets", None),
            ],
        );
        let comparison = compare_case_sets(&expected, &actual).unwrap();
        assert_eq!(comparison.expected_unique, 2);
        assert_eq!(comparison.actual_unique, 3);
        assert_eq!(comparison.actual_duplicates, 1);
        assert_eq!(comparison.extra_count, 1);
        assert_eq!(comparison.missing_count, 0);
        assert_eq!(comparison.identity_mismatch_count, 1);
        assert!(!comparison.equal);
        assert_eq!(comparison.extra[0].case_id, "c");
        assert_eq!(comparison.identity_mismatches[0].case_id, "b");
    }

    #[test]
    fn identical_case_sets_are_equal() {
        let directory = tempfile::tempdir().unwrap();
        let lines = [
            result_line("a", "textDocument/hover", "hot", 1.0, "a.ets", None),
            result_line("b", "workspace/symbol", "hot", 1.0, "a.ets", None),
        ];
        let expected = report(directory.path(), &lines);
        let actual = report(directory.path(), &lines);
        let comparison = compare_case_sets(&expected, &actual).unwrap();
        assert!(comparison.equal, "{comparison:?}");
    }

    #[test]
    fn phases_and_first_access_are_recorded_separately() {
        let directory = tempfile::tempdir().unwrap();
        let path = report(
            directory.path(),
            &[
                result_line("one", "textDocument/hover", "cold", 1.0, "a.ets", None),
                result_line("two", "textDocument/hover", "hot", 2.0, "a.ets", None),
                result_line("three", "textDocument/hover", "edited", 3.0, "a.ets", None),
                result_line("four", "textDocument/hover", "hot", 4.0, "b.ets", None),
            ],
        );
        let analysis = analyze(&AnalysisOptions::new(path)).unwrap();
        let group = |name: &str| {
            analysis
                .groups
                .iter()
                .find(|group| group.name == name)
                .unwrap()
        };
        assert_eq!(group("cold").samples, 1);
        assert_eq!(group("hot").samples, 2);
        assert_eq!(group("edited").samples, 1);
        assert_eq!(group("first_access").samples, 2, "one per file");
        assert_eq!(group("repeat").samples, 2);
    }
}
