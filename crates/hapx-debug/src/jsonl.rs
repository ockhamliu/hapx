// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The versioned JSONL transport.
//!
//! # One object per line
//!
//! Every line is a complete JSON object with `schema`, `schemaVersion` and
//! `type`. Four record types exist:
//!
//! * `run` — the frozen configuration, identities, plan denominators, budgets
//!   and cost estimate, written before the first request;
//! * `session` — spawn, initialize, first usable answer, restart, crash,
//!   shutdown and exit events, each with a monotonic offset;
//! * `result` — one planned case and its terminal status, exact parameters,
//!   complete wire answer or error, and timings;
//! * `summary` — the complete denominator, separated status counts, verdicts
//!   and latency distributions.
//!
//! There is no Markdown, HTML or `summary.json`: the summary is a JSONL record
//! like every other one. stdout and `--output FILE` carry the same bytes.
//!
//! # Persistence before progress
//!
//! [`JsonlWriter`] flushes after every line and turns any write error into a
//! hard error. A case is counted as complete only after its line is durable;
//! if a line cannot be written the run stops rather than claiming progress that
//! is not on disk.
//!
//! # Resume and half-written tails
//!
//! [`load`] reads a previous report. A final line without a terminating newline
//! is a **half-written tail**: it is not parsed, its byte count is reported, and
//! [`open_resume`] truncates it before appending, so a crash cannot splice a
//! fragment into the next run. A newline-terminated line that is not valid JSON
//! is corruption, not a tail, and is an error.

use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    coords::{
        ProtocolEncoding, ProtocolEncodingChoice, ProtocolPosition, SourcePoint, SourcePosition,
    },
    identity::{BinaryIdentity, FileIdentity, IdeIdentity},
    inventory::Exclusion,
    machine::MachineIdentity,
    plan::{Denominators, PlanManifest},
};

/// The schema family name.
pub const SCHEMA: &str = "hapx-debug/lsp";
/// The schema version. Every record carries it; readers refuse other versions.
pub const SCHEMA_VERSION: u32 = 2;
/// How many slowest cases a latency summary names.
pub const TOP_N: usize = 10;

/// The current wall-clock time in Unix milliseconds.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// The envelope every line shares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Envelope {
    pub schema: String,
    pub schema_version: u32,
}

impl Default for Envelope {
    fn default() -> Self {
        Self {
            schema: SCHEMA.to_owned(),
            schema_version: SCHEMA_VERSION,
        }
    }
}

fn default_mode() -> String {
    "native".to_owned()
}

fn default_backend() -> String {
    "native".to_owned()
}

fn default_code_action_context() -> String {
    "empty".to_owned()
}

/// One line of the report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Record {
    // Every variant is boxed so one Record-sized allocation cannot dominate
    // buffers that hold a run header, a session event or a summary.
    Run(Box<RunRecord>),
    Session(Box<SessionRecord>),
    Result(Box<ResultRecord>),
    Summary(Box<SummaryRecord>),
}

impl Record {
    pub fn run_id(&self) -> Option<&str> {
        match self {
            Record::Run(run) => Some(&run.run_id),
            Record::Session(session) => Some(&session.run_id),
            Record::Result(result) => Some(&result.run_id),
            Record::Summary(summary) => Some(&summary.run_id),
        }
    }
}

/// Identity of the tool that wrote the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInfo {
    pub name: String,
    pub version: String,
}

impl ToolInfo {
    pub fn current() -> Self {
        Self {
            name: env!("CARGO_PKG_NAME").to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }
}

/// The frozen project and selection facts of a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRecord {
    pub root: PathBuf,
    pub canonical_root: PathBuf,
    pub fingerprint: String,
    pub total_files: u64,
    pub selected_files: u64,
    pub selection_fingerprint: String,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub explicit_files: Vec<String>,
    pub excluded: Vec<Exclusion>,
}

/// The toolchain facts hapx resolved for `--compare`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolchainRecord {
    pub name: String,
    pub kind: String,
    pub version: String,
    pub root: PathBuf,
    pub sdk: String,
    pub sdk_root: PathBuf,
    pub node: PathBuf,
    pub ace_server_entry: PathBuf,
}

/// Whether comparison was requested and what became of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CompareStatus {
    NotRequested,
    Requested {
        /// Identity of the Node executable that runs the official server.
        official_node: Option<Box<BinaryIdentity>>,
        /// Identity of the official server entry script.
        official_entry: Option<Box<FileIdentity>>,
        official_command: Vec<String>,
        failure: Option<String>,
    },
}

/// The plan facts that make a run reproducible.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanRecord {
    pub version: String,
    pub edit_plan: String,
    pub methods: Vec<String>,
    /// Raw `--method` values (with query) for resume comparison.
    #[serde(default)]
    pub method_requests: Vec<String>,
    pub unsupported_methods: Vec<String>,
    /// Explicit request coordinates in canonical root-relative form.
    #[serde(default)]
    pub points: Vec<SourcePoint>,
    /// The hashed coordinate manifest this plan replays, when one was used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub point_file: Option<PlanManifest>,
    /// `empty` or `diagnostic`: where range-method diagnostics come from.
    #[serde(default = "default_code_action_context")]
    pub code_action_context: String,
    pub denominators: Denominators,
    pub seed: u64,
}

/// The explicit budgets of a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetRecord {
    pub timeout_ms: u64,
    pub request_budget: Option<u64>,
    pub file_budget: Option<u64>,
    pub max_response_bytes: u64,
    pub max_restarts: u32,
}

/// What the long run is expected to cost before it starts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CostEstimate {
    pub cases: u64,
    /// Cases times the number of sessions (one, two when comparing).
    pub worst_case_requests: u64,
    pub worst_case_seconds: f64,
    pub estimated_disk_bytes: u64,
    pub assumptions: Vec<String>,
}

/// Resume facts carried by the second run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeRecord {
    pub enabled: bool,
    pub previous_run_id: Option<String>,
    pub previously_completed: u64,
    pub skipped: u64,
    pub truncated_tail_bytes: u64,
}

/// Shard coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShardRecord {
    pub index: u32,
    pub count: u32,
}

impl ShardRecord {
    pub fn single() -> Self {
        Self { index: 1, count: 1 }
    }

    /// Whether this shard owns `ordinal` (0-based).
    ///
    /// The split is by ordinal modulo shard count, so reassembling all shards
    /// by `runId` restores the original ordinal order and every case appears
    /// exactly once.
    pub fn contains(&self, ordinal: u64) -> bool {
        ordinal % u64::from(self.count) == u64::from(self.index) - 1
    }
}

/// Where the JSONL went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputRecord {
    pub mode: String,
    pub path: Option<PathBuf>,
    pub lines_written: u64,
}

/// One language-server backend of a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackendRecord {
    /// `native` (hapx itself) or `official` (the toolchain language server).
    pub kind: String,
    pub program: PathBuf,
    /// The exact command line, including the program as its first element.
    pub command: Vec<String>,
    pub cwd: PathBuf,
    pub identity: BinaryIdentity,
    /// The official server entry script, when this backend is official.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry: Option<FileIdentity>,
    /// The vendor readiness notification waited on, for the official backend.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ready_method: Option<String>,
}

/// The run header.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRecord {
    #[serde(flatten)]
    pub envelope: Envelope,
    pub run_id: String,
    pub tool: ToolInfo,
    pub generated_at_ms: u64,
    /// `native`, `official` or `compare`.
    #[serde(default = "default_mode")]
    pub mode: String,
    /// Every backend this run resolves, in execution order. A failed-start
    /// report can resolve fewer backends than its mode would otherwise start.
    #[serde(default)]
    pub backends: Vec<BackendRecord>,
    pub project: ProjectRecord,
    /// The reference machine and measured-build identity, when one was checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_machine: Option<MachineIdentity>,
    /// The DevEco/SDK/IDE identity resolved for this invocation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ide: Option<IdeIdentity>,
    pub toolchain: Option<ToolchainRecord>,
    pub compare: CompareStatus,
    pub negotiation: NegotiationRecord,
    pub client_capabilities: Value,
    pub plan: PlanRecord,
    pub budget: BudgetRecord,
    pub cost: CostEstimate,
    pub resume: ResumeRecord,
    pub shard: ShardRecord,
    pub output: OutputRecord,
    pub notes: Vec<String>,
}

/// The negotiated position encoding and what the client offered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NegotiationRecord {
    pub client_offered: Vec<String>,
    #[serde(flatten)]
    pub choice: ProtocolEncodingChoice,
}

/// A server session event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRecord {
    #[serde(flatten)]
    pub envelope: Envelope,
    pub run_id: String,
    /// `hapx` or `official`: which process the event belongs to.
    pub server: String,
    pub session: u32,
    /// `spawn`, `initialize`, `initialized`, `first_usable`, `ready`, `restart`,
    /// `crash`, `timeout`, `shutdown` or `exit`.
    pub event: String,
    /// Milliseconds since the run started.
    pub at_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// The terminal status of one case. These are mutually exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultStatus {
    Completed,
    Error,
    Timeout,
    Cancelled,
    Unsupported,
    NotRun,
    Excluded,
}

impl ResultStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ResultStatus::Completed => "completed",
            ResultStatus::Error => "error",
            ResultStatus::Timeout => "timeout",
            ResultStatus::Cancelled => "cancelled",
            ResultStatus::Unsupported => "unsupported",
            ResultStatus::NotRun => "not_run",
            ResultStatus::Excluded => "excluded",
        }
    }

    pub fn is_attempted(self) -> bool {
        matches!(
            self,
            ResultStatus::Completed
                | ResultStatus::Error
                | ResultStatus::Timeout
                | ResultStatus::Cancelled
        )
    }
}

/// A JSON-RPC error, with its origin separated from the wire fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireError {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<i64>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    /// `server`, `driver`, `timeout`, `crash`, `budget`, `cancelled` or
    /// `unsupported`.
    pub source: String,
}

/// Timing phases of one case, when the driver could separate them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Phases {
    pub write_ms: f64,
    pub wait_ms: f64,
    pub parse_ms: f64,
}

/// One case's outcome.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultRecord {
    #[serde(flatten)]
    pub envelope: Envelope,
    pub run_id: String,
    pub case_id: String,
    pub ordinal: u64,
    pub session: u32,
    pub request_id: Option<Value>,
    pub attempt: u32,
    pub method: String,
    pub granularity: String,
    /// `native` or `official`: which backend produced this answer.
    #[serde(default = "default_backend")]
    pub backend: String,
    pub status: ResultStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_version: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_position: Option<SourcePosition>,
    /// Exclusive end of a range-granular request, in source scalars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_end: Option<SourcePosition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_position: Option<ProtocolPosition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoding: Option<ProtocolEncoding>,
    pub params: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// The versioned normalization of `result` for ordered-set methods. Raw
    /// answers are never replaced by this value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub normalized_result: Option<Value>,
    /// Whether a normalized answer exists; `normalizedResult: null` with this
    /// flag true is the normalization of a completed null answer.
    #[serde(default)]
    pub normalized_result_present: bool,
    /// The normalization contract applied to `normalizedResult`. Missing in a
    /// v2 result line written before normalization was recorded.
    #[serde(default)]
    pub normalization_version: String,
    /// Whether this completed answer carries no substantive result (JSON null,
    /// `[]`, an empty completion list or an empty diagnostic report). Empty is
    /// a completed answer but is excluded from performance samples.
    #[serde(default)]
    pub empty_answer: bool,
    /// Whether the protocol carried a `result` member at all.
    ///
    /// `result: null` with `resultPresent: true` is a completed answer whose
    /// value is JSON `null`; `resultPresent: false` means there was no answer
    /// (error, timeout, cancellation, unsupported). JSON `null` alone cannot
    /// distinguish the two.
    pub result_present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<WireError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
    /// `cold`, `hot` or `edited` for the latency phase split.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phases: Option<Phases>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compare: Option<CompareRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edit: Option<EditRecord>,
    /// The diagnostic request that supplied this code action's context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_preface: Option<DiagnosticPreface>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_bytes: Option<u64>,
}

/// The deterministic edit that preceded a case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditRecord {
    pub kind: String,
    pub text: String,
    pub insert_at: SourcePosition,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replace_end: Option<SourcePosition>,
    pub query_at: SourcePosition,
}

/// The `textDocument/diagnostic` request whose items became a code action's
/// `context.diagnostics`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticPreface {
    /// `completed`, or the terminal status of the preface request.
    pub status: String,
    /// How many `textDocument/diagnostic` requests this context issued.
    ///
    /// A stale answer is retried with a fresh request, so this value is greater
    /// than one when the inputs moved while the preface was being computed.
    #[serde(default)]
    pub attempts: u64,
    /// `fetched` for the diagnostic report requested by this code action.
    pub fetch: String,
    /// Items the diagnostic report carried.
    pub items: u64,
    /// Items that overlap the code action's requested range and were injected.
    pub context_items: u64,
    /// Diagnostic codes of the injected items, so a non-empty context is
    /// visible without re-reading the full diagnostic answer.
    pub context_codes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<WireError>,
}

/// The official server's answer and the comparison verdict.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompareRecord {
    /// `compared`, `official_failed`, `official_timeout`, `official_not_run`.
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub official_result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hapx_normalized: Option<Value>,
    #[serde(default)]
    pub hapx_normalized_present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub official_normalized: Option<Value>,
    #[serde(default)]
    pub official_normalized_present: bool,
    /// Whether the official response carried a `result` member (which may be
    /// JSON `null`).
    pub official_result_present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub official_error: Option<WireError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub official_duration_ms: Option<f64>,
    /// The encoding the official server negotiated; its `character` offsets can
    /// differ from the measured server's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub official_encoding: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_equal: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub normalized_equal: Option<bool>,
    /// `agree`, `normalized_agree`, `disagree`, `reference_failed` or
    /// `inconclusive`.
    pub verdict: String,
    /// The normalization contract applied before `normalizedEqual`. Missing in
    /// a v2 comparison written before normalization was recorded.
    #[serde(default)]
    pub normalization_version: String,
    pub divergences: Vec<Divergence>,
}

/// One normalized-answer difference.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Divergence {
    /// RFC 6901 JSON pointer into the answer.
    pub path: String,
    /// `missing`, `extra`, `type` or `value`.
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hapx: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub official: Option<Value>,
}

/// Counts of mutually exclusive terminal statuses.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusCounts {
    pub completed: u64,
    /// Completed answers with no substantive result; also inside `completed`.
    pub empty_answers: u64,
    pub error: u64,
    pub timeout: u64,
    pub cancelled: u64,
    pub unsupported: u64,
    pub not_run: u64,
    pub excluded: u64,
    pub total_results: u64,
    pub compared: u64,
    pub agree: u64,
    pub normalized_agree: u64,
    pub disagree: u64,
    pub reference_failed: u64,
}

/// A pass/fail/not-evaluated judgment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Verdict {
    /// `passed`, `failed`, `inconclusive` or `not_evaluated`.
    pub status: String,
    pub detail: String,
}

impl Verdict {
    pub fn new(status: &str, detail: impl Into<String>) -> Self {
        Self {
            status: status.to_owned(),
            detail: detail.into(),
        }
    }
}

/// The slowest cases of one method.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopCase {
    pub case_id: String,
    pub ordinal: u64,
    pub method: String,
    pub duration_ms: f64,
}

/// How many samples exceeded a threshold.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OverThreshold {
    pub threshold_ms: f64,
    pub count: u64,
    pub ratio: f64,
}

/// A latency distribution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LatencyRecord {
    pub count: u64,
    pub p50_ms: Option<f64>,
    pub p95_ms: Option<f64>,
    pub p99_ms: Option<f64>,
    pub max_ms: Option<f64>,
    pub top_n: Vec<TopCase>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub over_threshold: Option<OverThreshold>,
}

/// The frozen thresholds a latency verdict uses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Thresholds {
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub completion_compute_p50_ms: f64,
    pub minimum_samples: u64,
    pub source: String,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            p95_ms: 80.0,
            p99_ms: 150.0,
            completion_compute_p50_ms: 16.0,
            minimum_samples: 20,
            source: "/ stage targets; compute requires a server trace".to_owned(),
        }
    }
}

/// The latency section: distributions, thresholds and the compute statement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LatencyVerdict {
    pub status: String,
    pub samples: u64,
    /// Completed answers excluded from the distributions as empty.
    pub empty_samples: u64,
    pub overall: LatencyRecord,
    pub per_method: BTreeMap<String, LatencyRecord>,
    /// Cold (first usable), hot (repeated) and edited (prefix overlay) samples
    /// summarized separately; a cold sample has no statistical meaning on its
    /// own and is reported as such.
    pub by_phase: BTreeMap<String, LatencyRecord>,
    /// Wall time the driver spent writing and parsing, so protocol latency is
    /// not confused with the tool's own overhead.
    pub driver_ms: f64,
    /// Wall time spent waiting for responses, summed over cases.
    pub protocol_ms: f64,
    pub thresholds: Thresholds,
    /// `inconclusive` without a server trace: protocol round trips are not
    /// compute time.
    pub compute: Verdict,
    pub detail: String,
}

/// Session lifecycle timings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    pub count: u32,
    pub restarts: u32,
    pub spawn_ms: f64,
    pub initialize_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_usable_ms: Option<f64>,
    pub ready: Verdict,
    pub clean_exits: u32,
    pub crashes: u32,
    pub timeouts: u32,
}

impl Default for SessionSummary {
    fn default() -> Self {
        Self {
            count: 0,
            restarts: 0,
            spawn_ms: 0.0,
            initialize_ms: 0.0,
            first_usable_ms: None,
            ready: Verdict::new("unavailable", "no session started"),
            clean_exits: 0,
            crashes: 0,
            timeouts: 0,
        }
    }
}

/// Budget consumption at the end of a run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetConsumption {
    pub stopped: bool,
    pub reason: Option<String>,
    pub requests_used: u64,
    pub files_selected: u64,
    /// Files dropped by `--budget-files`; their exclusion is still recorded in
    /// `run.project.excluded` and this count keeps it visible in the summary.
    pub files_excluded: u64,
}

/// The layered performance report. Correctness, coverage and latency stay
/// independent; these budgets never share one verdict.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerformanceReport {
    pub budgets: PerformanceBudgets,
}

/// The separately judged performance budgets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerformanceBudgets {
    pub hot_completion_compute: ComputedBudget,
    pub ready_interaction: ReadyInteractionBudget,
    pub references_completion: ReferencesBudget,
    pub cold_preparation: ColdPreparationBudget,
}

/// Completion compute cannot be measured without a server trace; the observed
/// round trip is reported next to the inconclusive verdict.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputedBudget {
    /// `inconclusive` (no trace) or `unavailable`.
    pub status: String,
    pub reason: String,
    pub observed_round_trip_p50_ms: Option<f64>,
    pub observed_round_trip_p95_ms: Option<f64>,
}

/// Ordinary ready interaction: hot hover/definition/completion only. References
/// and cold work are deliberately excluded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadyInteractionBudget {
    pub status: String,
    /// Hot completed samples with a substantive answer.
    pub samples: u64,
    /// All hot completed samples (substantive + empty).
    pub completed_samples: u64,
    pub empty_samples: u64,
    pub p95_ms: Option<f64>,
    pub p99_ms: Option<f64>,
    pub thresholds: Thresholds,
    pub detail: String,
}

/// References is a separate contract; its budget is not frozen yet, so this
/// budget can never pass or fail an 80 ms target.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferencesBudget {
    pub status: String,
    pub reason: String,
    /// Completed references answers excluded as empty.
    pub empty_samples: u64,
    pub latency: LatencyRecord,
}

/// Cold preparation is reported from session timings; no frozen budget exists.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColdPreparationBudget {
    pub status: String,
    pub reason: String,
    pub initialize_ms: f64,
    pub first_usable_ms: Option<f64>,
}

/// The run summary record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SummaryRecord {
    #[serde(flatten)]
    pub envelope: Envelope,
    pub run_id: String,
    /// `complete`, `partial` or `failed`.
    pub status: String,
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default = "default_backend")]
    pub backend: String,
    pub denominators: Denominators,
    pub counts: StatusCounts,
    pub correctness: Verdict,
    pub coverage: Verdict,
    pub latency: LatencyVerdict,
    pub performance: PerformanceReport,
    /// Sessions of the measured server.
    pub sessions: SessionSummary,
    /// Sessions of the official server, when `--compare` replayed the plan.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub official_sessions: Option<SessionSummary>,
    pub budget: BudgetConsumption,
    /// Supporting `textDocument/diagnostic` requests issued for code actions;
    /// they are not planned cases but they are measured requests.
    #[serde(default)]
    pub diagnostic_preface_requests: u64,
    pub input_changed: bool,
    /// Wall time spent re-walking and hashing the full frozen inventory after
    /// the measured pass, before any official replay.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inventory_recheck_ms: Option<f64>,
    pub resume: ResumeRecord,
    pub shard: ShardRecord,
    pub output: OutputRecord,
    pub elapsed_ms: f64,
    pub notes: Vec<String>,
}

/// Where a JSONL report is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputTarget {
    Stdout,
    File(PathBuf),
}

impl OutputTarget {
    pub fn mode(&self) -> &'static str {
        match self {
            OutputTarget::Stdout => "stdout",
            OutputTarget::File(_) => "file",
        }
    }

    pub fn path(&self) -> Option<&Path> {
        match self {
            OutputTarget::Stdout => None,
            OutputTarget::File(path) => Some(path),
        }
    }
}

/// A JSONL writer that flushes every line.
pub struct JsonlWriter {
    sink: Box<dyn Write>,
    target: OutputTarget,
    lines: u64,
}

impl JsonlWriter {
    /// Open `target` for writing. A file is created (or truncated).
    pub fn create(target: OutputTarget) -> Result<JsonlWriter> {
        let sink: Box<dyn Write> = match &target {
            OutputTarget::Stdout => Box::new(std::io::stdout()),
            OutputTarget::File(path) => {
                let file = File::create(path)
                    .with_context(|| format!("cannot create the report {}", path.display()))?;
                Box::new(BufWriter::new(file))
            }
        };
        Ok(JsonlWriter {
            sink,
            target,
            lines: 0,
        })
    }

    pub fn target(&self) -> &OutputTarget {
        &self.target
    }

    pub fn lines_written(&self) -> u64 {
        self.lines
    }

    /// Write one record, flush it, and only then count it.
    pub fn write(&mut self, record: &Record) -> Result<()> {
        serde_json::to_writer(&mut self.sink, record).context("cannot serialize a JSONL record")?;
        self.sink
            .write_all(b"\n")
            .context("cannot write the JSONL line terminator")?;
        self.sink
            .flush()
            .context("cannot flush the JSONL record; it is not durable")?;
        self.lines += 1;
        Ok(())
    }

    pub fn output(&self) -> OutputRecord {
        OutputRecord {
            mode: self.target.mode().to_owned(),
            path: self.target.path().map(Path::to_path_buf),
            lines_written: self.lines,
        }
    }
}

/// A report read back from disk.
#[derive(Debug, Clone)]
pub struct Loaded {
    pub records: Vec<Record>,
    /// Bytes of a final line that had no terminating newline.
    pub truncated_tail_bytes: u64,
    pub complete_lines: u64,
}

/// Read a report, ignoring a half-written final line and refusing corruption.
pub fn load(path: &Path) -> Result<Loaded> {
    let mut bytes = Vec::new();
    File::open(path)
        .with_context(|| format!("cannot open the report {}", path.display()))?
        .read_to_end(&mut bytes)
        .with_context(|| format!("cannot read the report {}", path.display()))?;
    let complete_end = match bytes.iter().rposition(|byte| *byte == b'\n') {
        Some(position) => position + 1,
        None => 0,
    };
    let truncated_tail_bytes = (bytes.len() - complete_end) as u64;
    let mut records = Vec::new();
    let mut complete_lines = 0u64;
    for (line_number, line) in bytes[..complete_end]
        .split(|byte| *byte == b'\n')
        .enumerate()
    {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let record = serde_json::from_slice(line).with_context(|| {
            format!(
                "{}: line {} is not a schema-v{SCHEMA_VERSION} JSONL record",
                path.display(),
                line_number + 1
            )
        })?;
        complete_lines += 1;
        records.push(record);
    }
    Ok(Loaded {
        records,
        truncated_tail_bytes,
        complete_lines,
    })
}

/// What a previous report contributes to a resumed run.
#[derive(Debug, Clone)]
pub struct ResumeState {
    pub run: Option<RunRecord>,
    pub run_id: Option<String>,
    pub completed: BTreeMap<String, ResultRecord>,
    /// Every result record in the report, including unsupported/not-run.
    pub records: BTreeMap<String, ResultRecord>,
    /// Every case ID with a result line, including unsupported/not-run.
    pub result_ids: std::collections::BTreeSet<String>,
    pub lines: u64,
    pub truncated_tail_bytes: u64,
}

/// Read `path` and collect the facts a resumed run needs.
///
/// The last `run` record wins (a resumed report writes a new run header), and
/// every previously attempted case is remembered so it is not requested twice.
pub fn load_resume(path: &Path) -> Result<ResumeState> {
    let loaded = load(path)?;
    let mut run = None;
    let mut run_id = None;
    let mut completed = BTreeMap::new();
    let mut records = BTreeMap::new();
    let mut result_ids = std::collections::BTreeSet::new();
    for record in loaded.records {
        match record {
            Record::Run(record) => {
                run_id = Some(record.run_id.clone());
                run = Some(*record);
            }
            Record::Result(record) => {
                result_ids.insert(record.case_id.clone());
                if record.status.is_attempted() {
                    completed.insert(record.case_id.clone(), (*record).clone());
                }
                records.insert(record.case_id.clone(), *record);
            }
            Record::Session(_) | Record::Summary(_) => {}
        }
    }
    Ok(ResumeState {
        run,
        run_id,
        completed,
        records,
        result_ids,
        lines: loaded.complete_lines,
        truncated_tail_bytes: loaded.truncated_tail_bytes,
    })
}

/// Open `path` for appending, truncating a half-written tail first.
///
/// The truncation is what makes append safe after a crash: a fragment without a
/// newline is removed so the next record starts at a line boundary.
pub fn open_resume(path: &Path) -> Result<(JsonlWriter, ResumeState)> {
    let state = load_resume(path)?;
    let mut file = reopen_for_append(path)
        .with_context(|| format!("cannot reopen the report {} for resume", path.display()))?;
    if state.truncated_tail_bytes > 0 {
        let length = file.metadata()?.len();
        file.set_len(length - state.truncated_tail_bytes)?;
    }
    file.seek(SeekFrom::End(0))?;
    let sink: Box<dyn Write> = Box::new(BufWriter::new(file));
    Ok((
        JsonlWriter {
            sink,
            target: OutputTarget::File(path.to_path_buf()),
            lines: state.lines,
        },
        state,
    ))
}

/// Open a JSONL file for appending, truncating a half-written tail first.
///
/// Unlike [`open_resume`], this is for the internal measured spool: it returns
/// every record it read so the caller can validate the plan and skip cases that
/// were already measured.
pub fn open_append(path: &Path) -> Result<(JsonlWriter, Loaded)> {
    let loaded = load(path)?;
    let mut file = reopen_for_append(path)
        .with_context(|| format!("cannot reopen {} for appending", path.display()))?;
    if loaded.truncated_tail_bytes > 0 {
        let length = file.metadata()?.len();
        file.set_len(length - loaded.truncated_tail_bytes)?;
    }
    file.seek(SeekFrom::End(0))?;
    let sink: Box<dyn Write> = Box::new(BufWriter::new(file));
    Ok((
        JsonlWriter {
            sink,
            target: OutputTarget::File(path.to_path_buf()),
            lines: loaded.complete_lines,
        },
        loaded,
    ))
}

fn reopen_for_append(path: &Path) -> std::io::Result<File> {
    let mut attempts = 0;
    loop {
        match OpenOptions::new().read(true).write(true).open(path) {
            Ok(mut file) => {
                file.seek(SeekFrom::End(0))?;
                return Ok(file);
            }
            Err(error)
                if cfg!(windows)
                    && error.kind() == std::io::ErrorKind::PermissionDenied
                    && attempts < 50 =>
            {
                attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Read a report line by line without materializing it.
///
/// Used by tests and by consumers that stream a large report.
pub fn stream<R: Read>(reader: R) -> Result<Vec<Result<Record>>> {
    let mut records = Vec::new();
    for line in BufReader::new(reader).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        records.push(
            serde_json::from_str(&line)
                .with_context(|| "a report line is not a schema JSONL record".to_owned()),
        );
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn envelope() -> Envelope {
        Envelope::default()
    }

    fn run_record(run_id: &str) -> RunRecord {
        use crate::{
            identity::{FileIdentity, Profile},
            inventory::Exclusion,
            plan::Denominators,
        };
        RunRecord {
            envelope: envelope(),
            run_id: run_id.to_owned(),
            tool: ToolInfo::current(),
            generated_at_ms: 1,
            mode: "native".to_owned(),
            backends: vec![BackendRecord {
                kind: "native".to_owned(),
                program: PathBuf::from("/bin/hapx"),
                command: vec!["/bin/hapx".to_owned(), "serve".to_owned()],
                cwd: PathBuf::from("/p"),
                identity: BinaryIdentity {
                    file: FileIdentity {
                        path: PathBuf::from("/bin/hapx"),
                        canonical: PathBuf::from("/bin/hapx"),
                        sha256: "abc".to_owned(),
                        size_bytes: 3,
                    },
                    version: Some("hapx 9".to_owned()),
                    version_source: "cli --version".to_owned(),
                    profile: Some(Profile::Debug),
                    profile_source: "path-inferred".to_owned(),
                },
                entry: None,
                ready_method: None,
            }],
            reference_machine: None,
            ide: None,
            project: ProjectRecord {
                root: PathBuf::from("/p"),
                canonical_root: PathBuf::from("/p"),
                fingerprint: "fp".to_owned(),
                total_files: 1,
                selected_files: 1,
                selection_fingerprint: "sfp".to_owned(),
                include: vec![],
                exclude: vec![],
                explicit_files: vec![],
                excluded: vec![Exclusion {
                    reason: "not-source".to_owned(),
                    count: 1,
                    samples: vec!["README.md".to_owned()],
                }],
            },
            toolchain: None,
            compare: CompareStatus::NotRequested,
            negotiation: NegotiationRecord {
                client_offered: vec!["utf-16".to_owned()],
                choice: ProtocolEncodingChoice {
                    encoding: ProtocolEncoding::Utf16,
                    source: "default".to_owned(),
                    server_value: None,
                },
            },
            client_capabilities: serde_json::json!({}),
            plan: PlanRecord {
                version: "hapx-lsp-plan-v2".to_owned(),
                edit_plan: "none".to_owned(),
                methods: vec!["textDocument/hover".to_owned()],
                method_requests: vec!["textDocument/hover".to_owned()],
                unsupported_methods: vec![],
                points: vec![SourcePoint::new("a.ets", SourcePosition::new(1, 2))],
                point_file: None,
                code_action_context: "empty".to_owned(),
                denominators: Denominators::default(),
                seed: 0,
            },
            budget: BudgetRecord {
                timeout_ms: 1000,
                request_budget: None,
                file_budget: None,
                max_response_bytes: 1024,
                max_restarts: 3,
            },
            cost: CostEstimate {
                cases: 1,
                worst_case_requests: 1,
                worst_case_seconds: 1.0,
                estimated_disk_bytes: 1024,
                assumptions: vec![],
            },
            resume: ResumeRecord::default(),
            shard: ShardRecord::single(),
            output: OutputRecord {
                mode: "file".to_owned(),
                path: Some(PathBuf::from("/tmp/report.jsonl")),
                lines_written: 0,
            },
            notes: vec![],
        }
    }

    fn result_record(run_id: &str, case_id: &str) -> ResultRecord {
        ResultRecord {
            envelope: envelope(),
            run_id: run_id.to_owned(),
            case_id: case_id.to_owned(),
            ordinal: 0,
            session: 1,
            request_id: Some(serde_json::json!(2)),
            attempt: 1,
            method: "textDocument/hover".to_owned(),
            granularity: "position".to_owned(),
            backend: "native".to_owned(),
            status: ResultStatus::Completed,
            file: Some("a.ets".to_owned()),
            document_version: Some(1),
            content_sha256: Some("abc".to_owned()),
            source_position: Some(SourcePosition::new(1, 2)),
            source_end: None,
            protocol_position: Some(ProtocolPosition {
                line: 0,
                character: 1,
            }),
            encoding: Some(ProtocolEncoding::Utf16),
            params: serde_json::json!({}),
            result: Some(serde_json::json!({ "contents": "hi" })),
            normalized_result: Some(serde_json::json!({ "contents": "hi" })),
            normalized_result_present: true,
            normalization_version: "unordered-collections-v1".to_owned(),
            empty_answer: false,
            result_present: true,
            error: None,
            duration_ms: Some(1.5),
            phase: Some("hot".to_owned()),
            phases: Some(Phases::default()),
            compare: None,
            edit: None,
            diagnostic_preface: None,
            reason: None,
            response_bytes: Some(42),
        }
    }

    fn summary_record(run_id: &str) -> SummaryRecord {
        SummaryRecord {
            envelope: envelope(),
            run_id: run_id.to_owned(),
            status: "complete".to_owned(),
            mode: "native".to_owned(),
            backend: "native".to_owned(),
            denominators: Denominators::default(),
            counts: StatusCounts::default(),
            correctness: Verdict::new("not_evaluated", "no compare"),
            coverage: Verdict::new("passed", "all cases attempted"),
            latency: LatencyVerdict {
                status: "inconclusive".to_owned(),
                samples: 0,
                empty_samples: 0,
                overall: LatencyRecord {
                    count: 0,
                    p50_ms: None,
                    p95_ms: None,
                    p99_ms: None,
                    max_ms: None,
                    top_n: vec![],
                    over_threshold: None,
                },
                per_method: BTreeMap::new(),
                by_phase: BTreeMap::new(),
                driver_ms: 0.0,
                protocol_ms: 0.0,
                thresholds: Thresholds::default(),
                compute: Verdict::new("inconclusive", "no server trace"),
                detail: String::new(),
            },
            performance: crate::performance::empty_report(),
            sessions: SessionSummary::default(),
            official_sessions: None,
            budget: BudgetConsumption::default(),
            diagnostic_preface_requests: 0,
            input_changed: false,
            inventory_recheck_ms: None,
            resume: ResumeRecord::default(),
            shard: ShardRecord::single(),
            output: OutputRecord {
                mode: "file".to_owned(),
                path: None,
                lines_written: 0,
            },
            elapsed_ms: 1.0,
            notes: vec![],
        }
    }

    #[test]
    fn all_four_record_types_round_trip_with_their_tag_and_version() {
        let run = run_record("r1");
        let result = result_record("r1", "c1");
        let summary = summary_record("r1");
        for record in [
            Record::Run(Box::new(run)),
            Record::Result(Box::new(result)),
            Record::Summary(Box::new(summary)),
            Record::Session(Box::new(SessionRecord {
                envelope: envelope(),
                run_id: "r1".to_owned(),
                server: "hapx".to_owned(),
                session: 1,
                event: "spawn".to_owned(),
                at_ms: 0.5,
                duration_ms: None,
                pid: Some(1),
                command: Some(vec!["hapx".to_owned()]),
                exit_code: None,
                reason: None,
                message: None,
            })),
        ] {
            let line = serde_json::to_string(&record).unwrap();
            let value: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(value["schema"], SCHEMA);
            assert_eq!(value["schemaVersion"], SCHEMA_VERSION);
            assert!(value["type"].is_string());
            let decoded: Record = serde_json::from_str(&line).unwrap();
            assert_eq!(decoded, record);
        }
    }

    #[test]
    fn an_explicit_null_result_is_distinct_from_no_result() {
        let mut record = result_record("r1", "null-answer");
        record.result = Some(Value::Null);
        record.result_present = true;
        let line = serde_json::to_string(&Record::Result(Box::new(record))).unwrap();
        let value: Value = serde_json::from_str(&line).unwrap();
        assert!(value["result"].is_null());
        assert_eq!(value["resultPresent"], true);
        let decoded: Record = serde_json::from_str(&line).unwrap();
        let Record::Result(decoded) = decoded else {
            panic!("a result record");
        };
        assert!(decoded.result_present);
        assert!(decoded.result.is_none());

        let mut absent = result_record("r1", "no-answer");
        absent.result = None;
        absent.result_present = false;
        let line = serde_json::to_string(&Record::Result(Box::new(absent))).unwrap();
        let value: Value = serde_json::from_str(&line).unwrap();
        assert!(value.get("result").is_none());
        assert_eq!(value["resultPresent"], false);
    }

    #[test]
    fn statuses_serialize_as_distinct_snake_case_names() {
        let names: Vec<&str> = [
            ResultStatus::Completed,
            ResultStatus::Error,
            ResultStatus::Timeout,
            ResultStatus::Cancelled,
            ResultStatus::Unsupported,
            ResultStatus::NotRun,
            ResultStatus::Excluded,
        ]
        .into_iter()
        .map(ResultStatus::as_str)
        .collect();
        let value = serde_json::to_value(names).unwrap();
        assert_eq!(
            value,
            serde_json::json!([
                "completed",
                "error",
                "timeout",
                "cancelled",
                "unsupported",
                "not_run",
                "excluded"
            ])
        );
        assert!(ResultStatus::Completed.is_attempted());
        assert!(!ResultStatus::NotRun.is_attempted());
    }

    #[test]
    fn shard_assignment_is_a_partition() {
        let shard = ShardRecord { index: 2, count: 3 };
        let owned: Vec<u64> = (0..9).filter(|ordinal| shard.contains(*ordinal)).collect();
        assert_eq!(owned, [1, 4, 7]);
        assert!(ShardRecord::single().contains(0));
    }

    #[test]
    fn writer_flushes_every_line_and_reader_skips_a_half_written_tail() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("report.jsonl");
        {
            let mut writer = JsonlWriter::create(OutputTarget::File(path.clone())).unwrap();
            writer
                .write(&Record::Run(Box::new(run_record("r1"))))
                .unwrap();
            writer
                .write(&Record::Result(Box::new(result_record("r1", "c1"))))
                .unwrap();
            assert_eq!(writer.lines_written(), 2);
        }
        // A crash leaves a fragment without a newline.
        let mut file = reopen_for_append(&path).unwrap();
        file.write_all(br#"{"schema":"hapx-debug/lsp","schemaVersion":1,"type":"resu"#)
            .unwrap();
        drop(file);

        let loaded = load(&path).unwrap();
        assert_eq!(loaded.complete_lines, 2);
        assert!(loaded.truncated_tail_bytes > 0);
        assert_eq!(loaded.records.len(), 2);

        let (mut writer, state) = open_resume(&path).unwrap();
        assert_eq!(state.truncated_tail_bytes, loaded.truncated_tail_bytes);
        writer
            .write(&Record::Summary(Box::new(summary_record("r1"))))
            .unwrap();
        drop(writer);
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.records.len(), 3);
        assert_eq!(loaded.truncated_tail_bytes, 0);
    }

    #[test]
    fn resume_collects_attempted_cases_only_and_keeps_the_last_run_header() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("report.jsonl");
        let mut writer = JsonlWriter::create(OutputTarget::File(path.clone())).unwrap();
        writer
            .write(&Record::Run(Box::new(run_record("r1"))))
            .unwrap();
        writer
            .write(&Record::Result(Box::new(result_record("r1", "c1"))))
            .unwrap();
        let mut not_run = result_record("r1", "c2");
        not_run.status = ResultStatus::NotRun;
        writer.write(&Record::Result(Box::new(not_run))).unwrap();
        writer
            .write(&Record::Run(Box::new(run_record("r2"))))
            .unwrap();
        writer
            .write(&Record::Result(Box::new(result_record("r2", "c3"))))
            .unwrap();
        drop(writer);

        let state = load_resume(&path).unwrap();
        assert_eq!(state.run_id.as_deref(), Some("r2"));
        assert_eq!(state.completed.len(), 2);
        assert!(state.completed.contains_key("c1"));
        assert!(state.completed.contains_key("c3"));
        assert!(!state.completed.contains_key("c2"));
    }

    struct FailingSink;

    impl Write for FailingSink {
        fn write(&mut self, _buffer: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(std::io::ErrorKind::StorageFull))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::from(std::io::ErrorKind::StorageFull))
        }
    }

    #[test]
    fn a_write_failure_is_returned_and_the_line_is_not_counted() {
        let mut writer = JsonlWriter {
            sink: Box::new(FailingSink),
            target: OutputTarget::Stdout,
            lines: 0,
        };
        let error = writer
            .write(&Record::Session(Box::new(SessionRecord {
                envelope: envelope(),
                run_id: "r1".to_owned(),
                server: "hapx".to_owned(),
                session: 1,
                event: "spawn".to_owned(),
                at_ms: 0.0,
                duration_ms: None,
                pid: None,
                command: None,
                exit_code: None,
                reason: None,
                message: None,
            })))
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("flush") || format!("{error:#}").contains("serialize")
        );
        assert_eq!(writer.lines_written(), 0);
    }

    #[test]
    fn a_pre_normalization_schema_v1_result_still_loads_for_resume() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("old-v1.jsonl");
        let run = serde_json::to_value(Record::Run(Box::new(run_record("r1")))).unwrap();
        let mut result =
            serde_json::to_value(Record::Result(Box::new(result_record("r1", "c1")))).unwrap();
        for field in [
            "normalizedResult",
            "normalizedResultPresent",
            "normalizationVersion",
        ] {
            result.as_object_mut().unwrap().remove(field);
        }
        result["compare"] = serde_json::json!({
            "status": "compared",
            "officialResult": null,
            "officialResultPresent": true,
            "officialDurationMs": 1.0,
            "officialEncoding": "utf-16",
            "rawEqual": true,
            "normalizedEqual": true,
            "verdict": "agree",
            "normalizationVersion": "unordered-collections-v1",
            "divergences": []
        });
        let text = format!("{run}\n{result}\n");
        std::fs::write(&path, text).unwrap();
        let state = load_resume(&path).unwrap();
        let record = state.records.get("c1").expect("the old result loads");
        assert!(!record.normalized_result_present);
        assert!(record.normalized_result.is_none());
        assert!(record.normalization_version.is_empty());
        let compare = record.compare.as_ref().expect("old compare loads");
        assert!(!compare.hapx_normalized_present);
        assert!(!compare.official_normalized_present);
        assert!(compare.hapx_normalized.is_none());
        assert_eq!(state.result_ids.len(), 1);
    }

    #[test]
    fn a_complete_line_that_is_not_a_record_is_corruption() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bad.jsonl");
        std::fs::write(&path, "{\"not\":\"a record\"}\n").unwrap();
        let error = load(&path).unwrap_err();
        assert!(format!("{error:#}").contains("line 1"));
    }

    #[test]
    fn stdout_and_file_targets_report_their_mode() {
        assert_eq!(OutputTarget::Stdout.mode(), "stdout");
        assert_eq!(
            OutputTarget::File(PathBuf::from("/tmp/r.jsonl")).mode(),
            "file"
        );
    }
}
