// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Execute a frozen plan against one or two language servers and write JSONL.
//!
//! # Sequence
//!
//! 1. discovery: freeze the project, resolve the explicit request targets,
//!    inspect the backend binaries;
//! 2. plan: validate every explicit coordinate and build the pure request
//!    matrix before any service starts;
//! 3. session: start the selected backend through its public CLI and run the
//!    `initialize` handshake to learn the negotiated encoding and capabilities;
//! 4. resume check: refuse to append when the mode, plan or backend changed;
//! 5. execution: one request in flight at a time, a result line flushed before
//!    the next case, document overlays applied and reverted deterministically;
//! 6. comparison: in `compare` mode the official server replays the native
//!    pass after that process has exited, and each answer is joined to the
//!    native result;
//! 7. summary: mutually exclusive status counts, separate correctness/coverage/
//!    latency verdicts, and a `complete`/`partial`/`failed` status.
//!
//! # Modes
//!
//! `native` starts only the hapx server, `official` starts only the toolchain
//! server, and `compare` runs native first and the official server only after
//! native has exited. A single-end run still records the backend it used.
//!
//! # Refusals
//!
//! A changed file, a changed plan on resume, an unoffered position encoding, a
//! missing coordinate or a failed official startup is recorded as
//! `input_changed`, a resume refusal, a fatal note or a `reference_failed`
//! verdict — never as an empty answer. A backend that cannot be resolved or
//! started is named in the JSONL and in the non-zero exit status.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};

use crate::{
    coords::{LineIndex, ProtocolEncoding, ProtocolEncodingChoice, SourcePoint, SourcePosition},
    driver::{self, CallKind, Driver, DriverOptions, ServerCommand, Traffic},
    identity::{BinaryIdentity, FileIdentity, IdeIdentity, ProfileArgument, sha256_bytes},
    inventory::{Exclusion, Inventory, Selection},
    jsonl::{
        self, BackendRecord, BudgetConsumption, BudgetRecord, CompareRecord, CompareStatus,
        CostEstimate, DiagnosticPreface, EditRecord, Envelope, JsonlWriter, LatencyVerdict,
        NegotiationRecord, OutputRecord, OutputTarget, PlanRecord, ProjectRecord, Record,
        ResultRecord, ResultStatus, ResumeRecord, RunRecord, SessionRecord, SessionSummary,
        ShardRecord, StatusCounts, SummaryRecord, ToolInfo, ToolchainRecord, Verdict, WireError,
    },
    machine::{self, MachineIdentity, ReferenceMachineInput},
    manifest::CoordinateManifest,
    methods::{self, MethodRequest},
    performance::{self, Phase, Sample},
    plan::{self, CodeActionContextMode, EditPlanMode, LspPlan, PlannedCase, PlannedStatus},
};

/// Default per-request timeout.
pub const DEFAULT_TIMEOUT_MS: u64 = 10_000;
/// Default response budget; a larger response is a reported `error`, never a
/// silent truncation.
pub const DEFAULT_MAX_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;
/// Default session restart ceiling after crashes/timeouts.
pub const DEFAULT_MAX_RESTARTS: u32 = 3;
/// The documented answer-normalization contract.
pub const NORMALIZATION_VERSION: &str = "unordered-collections-and-diagnostic-tokens-v2";
/// The vendor readiness notification emitted by DevEco `standardIndex.js`.
pub const OFFICIAL_READY_METHOD: &str = "aceProject/onModuleInitFinish";
/// Default bounded wait for that notification.
pub const DEFAULT_OFFICIAL_READY_TIMEOUT_MS: u64 = 180_000;
/// The native-server arguments a debug run may append to its public command line.
pub const NATIVE_SERVER_ARGS: &[&str] = &["--experimental", "--persistent-index"];

/// Which backend(s) a run starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    Native,
    Official,
    Compare,
}

impl RunMode {
    pub fn as_str(self) -> &'static str {
        match self {
            RunMode::Native => "native",
            RunMode::Official => "official",
            RunMode::Compare => "compare",
        }
    }

    /// Whether this mode needs the resolved official toolchain.
    pub fn needs_official(self) -> bool {
        !matches!(self, RunMode::Native)
    }

    pub fn is_compare(self) -> bool {
        matches!(self, RunMode::Compare)
    }
}

/// Flags that belonged to the removed project scan.
///
/// They stay in the parsed configuration only so the run can refuse them with
/// a migration message before a backend starts; they never select a target.
#[derive(Debug, Clone, Default)]
pub struct LegacyFlags {
    pub scan: Option<String>,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
}

/// The official language server as hapx resolved it.
///
/// The CLI owns toolchain selection; this crate only executes the given
/// command and records the identity. `args` already contains the entry script
/// and the official server's own flags, in the order hapx chose.
#[derive(Debug, Clone)]
pub struct ToolchainLaunch {
    pub record: ToolchainRecord,
    pub program: PathBuf,
    pub args: Vec<String>,
}

/// Everything the caller decides before execution.
#[derive(Debug, Clone)]
pub struct RunConfig {
    pub project: PathBuf,
    /// Files named only by `--file`; they contribute document cases and may
    /// carry `--at` coordinates.
    pub files: Vec<PathBuf>,
    /// Self-contained `--point FILE:LINE:COL` bindings.
    pub points: Vec<SourcePoint>,
    /// `--at LINE:COL` values; they apply to the single named `--file`.
    pub at: Vec<SourcePosition>,
    /// `--point-file PATH`: replay this hashed coordinate manifest instead of
    /// naming thousands of `--point` arguments.
    pub point_file: Option<PathBuf>,
    /// The loaded coordinate manifest, when one is replayed.
    pub manifest: Option<CoordinateManifest>,
    /// Allow-listed arguments appended to the native server command line.
    pub server_args: Vec<String>,
    /// `empty` or `diagnostic` code-action context.
    pub code_action_context: CodeActionContextMode,
    /// The reference-machine declaration and its live comparison.
    pub reference_machine: Option<ReferenceMachineInput>,
    /// The DevEco/SDK/IDE identity resolved by the CLI.
    pub ide: Option<IdeIdentity>,
    /// Removed scan flags; present only for a migration error.
    pub legacy: LegacyFlags,
    pub methods: Vec<MethodRequest>,
    pub edit_plan: EditPlanMode,
    pub mode: RunMode,
    pub output: Option<PathBuf>,
    pub server: Option<PathBuf>,
    pub server_profile: ProfileArgument,
    pub timeout_ms: u64,
    pub request_budget: Option<u64>,
    pub file_budget: Option<u64>,
    pub resume: bool,
    pub shard: ShardRecord,
    pub max_response_bytes: u64,
    pub seed: u64,
    pub toolchain: Option<ToolchainLaunch>,
    /// Why the official toolchain could not be resolved. The run still writes a
    /// failed JSONL report instead of turning into an unexplained usage error.
    pub toolchain_failure: Option<String>,
    pub max_restarts: u32,
    /// Bound for the official vendor readiness notification.
    pub official_ready_timeout_ms: u64,
    /// Print the exact server commands to stderr before starting them.
    pub verbose: bool,
}

impl RunConfig {
    pub fn new(project: PathBuf) -> Self {
        Self {
            project,
            files: Vec::new(),
            points: Vec::new(),
            at: Vec::new(),
            point_file: None,
            manifest: None,
            server_args: Vec::new(),
            code_action_context: CodeActionContextMode::Empty,
            reference_machine: None,
            ide: None,
            legacy: LegacyFlags::default(),
            methods: Vec::new(),
            edit_plan: EditPlanMode::None,
            mode: RunMode::Native,
            output: None,
            server: None,
            server_profile: ProfileArgument::Auto,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            request_budget: None,
            file_budget: None,
            resume: false,
            shard: ShardRecord::single(),
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            seed: 0,
            toolchain: None,
            toolchain_failure: None,
            max_restarts: DEFAULT_MAX_RESTARTS,
            official_ready_timeout_ms: DEFAULT_OFFICIAL_READY_TIMEOUT_MS,
            verbose: false,
        }
    }
}

/// One backend process and the facts needed to start and record it.
#[derive(Debug, Clone)]
struct Backend {
    kind: BackendKind,
    command: ServerCommand,
    identity: BinaryIdentity,
    entry: Option<FileIdentity>,
    /// Wait for the vendor readiness notification before sending requests.
    wait_for_ready: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackendKind {
    Native,
    Official,
}

impl BackendKind {
    fn as_str(self) -> &'static str {
        match self {
            BackendKind::Native => "native",
            BackendKind::Official => "official",
        }
    }

    /// The label used by session events.
    fn session_server(self) -> &'static str {
        match self {
            BackendKind::Native => "hapx",
            BackendKind::Official => "official",
        }
    }
}

impl Backend {
    fn record(&self) -> BackendRecord {
        BackendRecord {
            kind: self.kind.as_str().to_owned(),
            program: self.command.program.clone(),
            command: self.command.line(),
            cwd: self.command.cwd.clone(),
            identity: self.identity.clone(),
            entry: self.entry.clone(),
            ready_method: self
                .wait_for_ready
                .then(|| OFFICIAL_READY_METHOD.to_owned()),
        }
    }
}

/// What the caller receives after the summary line is on disk.
#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub run_id: String,
    pub summary: SummaryRecord,
    pub report: Option<PathBuf>,
}

impl RunOutcome {
    /// Whether the run should make the process exit non-zero.
    pub fn failed(&self) -> bool {
        self.summary.status == "failed"
    }
}

/// A materialized document in one session.
#[derive(Debug, Clone)]
struct OpenDocument {
    version: i64,
    text: String,
    /// Hash of the current opened text, including an edit overlay.
    content_sha256: String,
}

struct OfficialSession {
    driver: Driver,
    encoding: ProtocolEncoding,
    opened: HashMap<String, OpenDocument>,
    opened_session: u32,
    /// Milliseconds from the run start to this driver's own clock origin, so
    /// official session events share the measured run's timeline.
    start_offset_ms: f64,
}

/// Where measured result records go before they are final.
///
/// A single-end run writes each result line immediately. A `--compare` run
/// deliberately spools the measured pass first: the official process must not
/// be resident while the measured latencies are taken, so measured results are
/// replayed after that process has exited and only then joined with the official
/// answers. The spool is a temporary file removed by [`Spool`]'s drop.
enum ResultOutput {
    Live,
    Spool(Spool),
}

impl ResultOutput {
    fn write(&mut self, writer: &mut JsonlWriter, record: &ResultRecord) -> Result<()> {
        match self {
            ResultOutput::Live => writer.write(&Record::Result(Box::new(record.clone()))),
            ResultOutput::Spool(spool) => spool.write(record),
        }
    }

    fn into_spool(self) -> Option<Spool> {
        match self {
            ResultOutput::Live => None,
            ResultOutput::Spool(spool) => Some(spool),
        }
    }
}

struct Spool {
    path: PathBuf,
    writer: Option<JsonlWriter>,
    persistent: bool,
}

impl Spool {
    fn create(persistent: bool, path: Option<PathBuf>) -> Result<Spool> {
        let path = path.unwrap_or_else(|| {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            std::env::temp_dir().join(format!(
                "hapx-debug-spool-{}-{stamp}.jsonl",
                std::process::id()
            ))
        });
        let writer = JsonlWriter::create(OutputTarget::File(path.clone()))?;
        Ok(Spool {
            path,
            writer: Some(writer),
            persistent,
        })
    }

    /// Open an existing spool for append, truncating a half-written tail.
    fn resume(path: PathBuf, writer: JsonlWriter) -> Spool {
        Spool {
            path,
            writer: Some(writer),
            persistent: true,
        }
    }

    fn write(&mut self, record: &ResultRecord) -> Result<()> {
        self.writer
            .as_mut()
            .expect("the spool is open while the measured pass runs")
            .write(&Record::Result(Box::new(record.clone())))
    }

    fn close(&mut self) {
        self.writer.take();
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        self.writer.take();
        if !self.persistent {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Execute the run.
pub fn run(mut config: RunConfig) -> Result<RunOutcome> {
    let started = Instant::now();
    let (inventory, selection) = load_plan_inputs(&mut config)?;
    let plan_config = |encoding| plan::PlanConfig {
        edit_plan: config.edit_plan,
        methods: config.methods.clone(),
        points: config.points.clone(),
        encoding,
        seed: config.seed,
        manifest: config
            .manifest
            .as_ref()
            .map(CoordinateManifest::plan_record),
        code_action_context: config.code_action_context,
    };
    // Coordinates, paths and the whole request matrix are validated here,
    // before any backend process exists.
    let provisional = plan::build(
        &inventory,
        &selection,
        &plan_config(ProtocolEncoding::Utf16),
    )?;

    let native = match config.mode {
        RunMode::Official => None,
        RunMode::Native | RunMode::Compare => Some(native_backend(&config, &inventory)?),
    };
    let (official, official_failure) = if config.mode.needs_official() {
        match &config.toolchain_failure {
            Some(failure) => (None, Some(failure.clone())),
            None => match official_backend(&config) {
                Ok(backend) => (Some(backend), None),
                Err(error) => (None, Some(format!("{error:#}"))),
            },
        }
    } else {
        (None, None)
    };
    if let Some(failure) = &official_failure {
        config.toolchain_failure = Some(failure.clone());
    }
    let mut backends: Vec<BackendRecord> = Vec::new();
    if let Some(native) = &native {
        backends.push(native.record());
    }
    if let Some(official) = &official {
        backends.push(official.record());
    }
    let compare_status = compare_status(&config.mode, official.as_ref(), &official_failure);
    let output_existed = config.output.as_ref().is_some_and(|path| path.exists());
    if config.mode.needs_official() && official.is_none() {
        // The selected backend could not be resolved. Never fall back to a
        // single-end success: write a run header and a failed summary, then let
        // the CLI exit non-zero.
        let failure = official_failure
            .clone()
            .unwrap_or_else(|| "the official toolchain was not supplied".to_owned());
        let prior = load_report_state(&config)?;
        let resume = validate_resume(
            &prior,
            None,
            &ResumeContext {
                config: &config,
                inventory: &inventory,
                backends: Some(&backends),
                compare_status: &compare_status,
                plan: &provisional,
                selection: &selection,
                output_existed,
            },
        )?;
        let mut writer = open_report(&config)?;
        let negotiation = NegotiationRecord {
            client_offered: ProtocolEncoding::ALL
                .iter()
                .map(|encoding| encoding.as_str().to_owned())
                .collect(),
            choice: ProtocolEncodingChoice {
                encoding: ProtocolEncoding::Utf16,
                source: "default".to_owned(),
                server_value: None,
            },
        };
        let run_record = build_run_record(RunRecordInput {
            config: &config,
            inventory: &inventory,
            selection: &selection,
            plan: &provisional,
            backends: &backends,
            compare: &compare_status,
            negotiation,
            resume: resume.clone(),
            output_path: writer.target().path().map(Path::to_path_buf),
            cost: cost_estimate(&provisional, &config),
            capabilities: Value::Null,
            notes: vec![format!(
                "the {} backend is unavailable: {failure}",
                required_backend(&config.mode)
            )],
        });
        writer.write(&Record::Run(Box::new(run_record)))?;
        let summary = failure_summary(
            &config,
            &provisional,
            BackendKind::Official,
            &mut writer,
            started,
            format!(
                "the {} backend is unavailable: {failure}",
                required_backend(&config.mode)
            ),
            resume.clone(),
        )?;
        return Ok(RunOutcome {
            run_id: provisional.run_id.clone(),
            summary,
            report: writer.target().path().map(Path::to_path_buf),
        });
    }
    let primary = match config.mode {
        RunMode::Official => official.clone().expect("checked above"),
        RunMode::Native | RunMode::Compare => native.clone().expect("resolved above"),
    };
    if config.verbose {
        eprintln!("Running {}", primary.command.line().join(" "));
        if let Some(official) = &official
            && official.kind != primary.kind
        {
            eprintln!("Running {}", official.command.line().join(" "));
        }
    }
    let mut driver_options = DriverOptions::new(
        inventory.canonical_root.clone(),
        Duration::from_millis(config.timeout_ms),
        config.max_restarts,
    );
    driver_options.client_capabilities = driver::client_capabilities();
    let opened = Driver::open(primary.command.clone(), driver_options);
    let (mut driver, initialize) = match opened {
        Ok(value) => value,
        Err(error) => {
            // On resume, append to the previous report instead of truncating it:
            // the failed initialize must not destroy already persisted results.
            let prior = load_report_state(&config)?;
            let failed_resume = validate_resume(
                &prior,
                None,
                &ResumeContext {
                    config: &config,
                    inventory: &inventory,
                    backends: Some(&backends),
                    compare_status: &compare_status,
                    plan: &provisional,
                    selection: &selection,
                    output_existed,
                },
            )?;
            let mut writer = open_report(&config)?;
            let reason = format!(
                "the {} backend failed to initialize: {error:#}",
                primary.kind.as_str()
            );
            let run_record = build_run_record(RunRecordInput {
                config: &config,
                inventory: &inventory,
                selection: &selection,
                plan: &provisional,
                backends: &backends,
                compare: &compare_status,
                negotiation: NegotiationRecord {
                    client_offered: ProtocolEncoding::ALL
                        .iter()
                        .map(|encoding| encoding.as_str().to_owned())
                        .collect(),
                    choice: ProtocolEncodingChoice {
                        encoding: ProtocolEncoding::Utf16,
                        source: "default".to_owned(),
                        server_value: None,
                    },
                },
                resume: failed_resume.clone(),
                output_path: writer.target().path().map(Path::to_path_buf),
                cost: cost_estimate(&provisional, &config),
                capabilities: Value::Null,
                notes: vec![reason.clone()],
            });
            writer.write(&Record::Run(Box::new(run_record)))?;
            let summary = failure_summary(
                &config,
                &provisional,
                primary.kind,
                &mut writer,
                started,
                reason,
                failed_resume,
            )?;
            return Err(error.context(format!(
                "the {} backend could not initialize (a failed-start summary was written: {})",
                primary.kind.as_str(),
                summary.status
            )));
        }
    };
    let encoding = initialize.encoding.encoding;
    let plan = plan::build(&inventory, &selection, &plan_config(encoding))?;
    let resume_state = load_report_state(&config)?;
    let mut resume = validate_resume(
        &resume_state,
        Some(plan.run_id.as_str()),
        &ResumeContext {
            config: &config,
            inventory: &inventory,
            backends: Some(&backends),
            compare_status: &compare_status,
            plan: &plan,
            selection: &selection,
            output_existed,
        },
    )?;
    let mut writer = open_report(&config)?;
    let session_server = primary.kind.session_server();
    let mut notes = plan_notes(&config, &plan, primary.kind);
    if encoding != ProtocolEncoding::Utf16 {
        notes.push(format!(
            "negotiated position encoding is {encoding} ({}), not the protocol default",
            initialize.encoding.source
        ));
    }
    if initialize.encoding.source == "unknown" {
        notes.push(format!(
            "the server reported an unoffered position encoding {:?}; positions use UTF-16",
            initialize.encoding.server_value
        ));
    }
    let finalized: std::collections::BTreeSet<String> = resume_state
        .records
        .iter()
        .filter(|(_, record)| record.status != ResultStatus::NotRun)
        .map(|(case_id, _)| case_id.clone())
        .collect();
    let cost = cost_estimate(&plan, &config);
    let negotiation = NegotiationRecord {
        client_offered: ProtocolEncoding::ALL
            .iter()
            .map(|encoding| encoding.as_str().to_owned())
            .collect(),
        choice: initialize.encoding.clone(),
    };
    let run_record = build_run_record(RunRecordInput {
        config: &config,
        inventory: &inventory,
        selection: &selection,
        plan: &plan,
        backends: &backends,
        compare: &compare_status,
        negotiation,
        resume: resume.clone(),
        output_path: writer.target().path().map(Path::to_path_buf),
        cost,
        capabilities: initialize.capabilities.clone(),
        notes: notes.clone(),
    });
    writer.write(&Record::Run(Box::new(run_record)))?;
    let mut session_events: Vec<driver::Event> = Vec::new();
    persist_events(
        &mut writer,
        &plan.run_id,
        session_server,
        driver.events(),
        &mut session_events,
    )?;

    let mut fatal = if initialize.encoding.source == "unknown" {
        Some(format!(
            "the server negotiated an unoffered encoding {:?}; planned positions are not valid",
            initialize.encoding.server_value
        ))
    } else {
        None
    };
    if primary.wait_for_ready && fatal.is_none() {
        fatal = settle_readiness(
            &mut driver,
            &mut writer,
            &plan.run_id,
            started,
            config.official_ready_timeout_ms,
            &mut session_events,
        )?;
    }

    let mut counts = StatusCounts::default();
    let mut samples: Vec<Sample> = Vec::new();
    let mut driver_ms = 0.0f64;
    let mut protocol_ms = 0.0f64;
    let mut requests_used = 0u64;
    let mut budget_stopped: Option<String> = None;
    let mut input_changed = false;
    let mut skipped_previous = 0u64;
    let mut opened_documents: HashMap<String, OpenDocument> = HashMap::new();
    let mut opened_session = driver.session_index();
    // Files whose `--edit-plan reindex` overlay is already applied in this
    // session (the overlay is kept for that file's later cases).
    let mut overlaid_files: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut diagnostic_preface_requests = 0u64;
    let mut texts: HashMap<String, String> = HashMap::new();
    let mut official_failure: Option<String> = None;
    let mut official_events: Vec<driver::Event> = Vec::new();
    let mut measured_skipped: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();
    let mut results = if config.mode.is_compare() {
        let spool_path = config
            .output
            .as_ref()
            .map(|output| measured_spool_path(output));
        let spool = match (&spool_path, config.resume) {
            (Some(path), true) if path.exists() => {
                let loaded = jsonl::load(path)?;
                for record in &loaded.records {
                    let Record::Result(record) = record else {
                        bail!("resume refused: the measured spool holds a non-result record");
                    };
                    if record.envelope.schema_version != jsonl::SCHEMA_VERSION {
                        bail!(
                            "resume refused: the measured spool uses schema version {}",
                            record.envelope.schema_version
                        );
                    }
                    if record.run_id != plan.run_id {
                        bail!(
                            "resume refused: the measured spool belongs to plan {}, not {}",
                            record.run_id,
                            plan.run_id
                        );
                    }
                }
                // `not_run` is not final: a higher budget must execute it. Drop
                // those records from the internal spool before appending so the
                // retried case has one measured record, not a stale duplicate.
                let kept: Vec<Record> = loaded
                    .records
                    .into_iter()
                    .filter(|record| match record {
                        Record::Result(result) => result.status != ResultStatus::NotRun,
                        _ => true,
                    })
                    .collect();
                let removed_not_run = kept.len() != loaded.complete_lines as usize;
                if removed_not_run {
                    let mut rewrite = JsonlWriter::create(OutputTarget::File(path.clone()))?;
                    for record in &kept {
                        rewrite.write(record)?;
                    }
                }
                let (writer, _) = jsonl::open_append(path)?;
                for record in &kept {
                    let Record::Result(record) = record else {
                        continue;
                    };
                    measured_skipped.insert(record.case_id.clone());
                    if !finalized.contains(&record.case_id) && config.shard.contains(record.ordinal)
                    {
                        add_status(&mut counts, record.status);
                        counts.total_results += 1;
                        if let Some(sample) = sample_from_record(record) {
                            samples.push(sample);
                        }
                    }
                }
                Spool::resume(path.clone(), writer)
            }
            _ => {
                if let Some(path) = &spool_path {
                    let _ = std::fs::remove_file(path);
                }
                Spool::create(config.output.is_some(), spool_path)?
            }
        };
        ResultOutput::Spool(spool)
    } else {
        ResultOutput::Live
    };
    let mut traffic = Traffic::default();
    let shard_cases: Vec<u64> = plan
        .cases
        .iter()
        .filter(|case| config.shard.contains(case.ordinal))
        .map(|case| case.ordinal)
        .collect();
    let shard_expected = shard_cases.len() as u64;

    // Count and time cases completed by an earlier report before this one
    // continues. They stay in the same denominator and are not requested again.
    if config.resume {
        for (case_id, record) in &resume_state.records {
            if record.status == ResultStatus::NotRun {
                continue;
            }
            if !plan.cases.iter().any(|case| &case.case_id == case_id) {
                continue;
            }
            if !config.shard.contains(record.ordinal) {
                continue;
            }
            add_status(&mut counts, record.status);
            if record.status == ResultStatus::Completed && record.empty_answer {
                counts.empty_answers += 1;
            }
            counts.total_results += 1;
            if let Some(compare) = &record.compare {
                account_compare(&mut counts, compare);
            }
            if let Some(sample) = sample_from_record(record) {
                samples.push(sample);
            }
            skipped_previous += 1;
        }
    }

    for index in 0..plan.cases.len() {
        let case = &plan.cases[index];
        if !config.shard.contains(case.ordinal) {
            continue;
        }
        if finalized.contains(&case.case_id) {
            continue;
        }
        if measured_skipped.contains(&case.case_id) {
            continue;
        }
        if let PlannedStatus::Unsupported(reason) = &case.status {
            let record = plain_result(
                &plan,
                case,
                primary.kind,
                ResultStatus::Unsupported,
                0,
                Some(reason.clone()),
            );
            counts.unsupported += 1;
            counts.total_results += 1;
            results.write(&mut writer, &record)?;
            continue;
        }
        if let Some(reason) = &fatal {
            write_not_run(
                &mut results,
                &mut writer,
                &plan,
                case,
                primary.kind,
                reason,
                &mut counts,
            )?;
            continue;
        }
        if let Some(reason) = &budget_stopped {
            write_not_run(
                &mut results,
                &mut writer,
                &plan,
                case,
                primary.kind,
                reason,
                &mut counts,
            )?;
            continue;
        }
        if let Some(budget) = config.request_budget
            && requests_used >= budget
        {
            let reason =
                format!("request budget {budget} exhausted after {requests_used} request(s)");
            budget_stopped = Some(reason.clone());
            write_not_run(
                &mut results,
                &mut writer,
                &plan,
                case,
                primary.kind,
                &reason,
                &mut counts,
            )?;
            continue;
        }

        // Every case starts from a live initialized session.
        if !driver.is_alive() {
            opened_documents.clear();
            overlaid_files.clear();
            match driver.restart() {
                Ok(info) => {
                    persist_events(
                        &mut writer,
                        &plan.run_id,
                        session_server,
                        driver.events(),
                        &mut session_events,
                    )?;
                    opened_session = driver.session_index();
                    if info.encoding.source == "unknown" || info.encoding.encoding != plan.encoding
                    {
                        fatal = Some(format!(
                            "restarted session negotiated {} (source {}) but the plan froze {}",
                            info.encoding.encoding, info.encoding.source, plan.encoding
                        ));
                        write_not_run(
                            &mut results,
                            &mut writer,
                            &plan,
                            case,
                            primary.kind,
                            fatal.as_ref().expect("just set"),
                            &mut counts,
                        )?;
                        continue;
                    }
                    if primary.wait_for_ready {
                        fatal = settle_readiness(
                            &mut driver,
                            &mut writer,
                            &plan.run_id,
                            started,
                            config.official_ready_timeout_ms,
                            &mut session_events,
                        )?;
                        if let Some(reason) = fatal.clone() {
                            write_not_run(
                                &mut results,
                                &mut writer,
                                &plan,
                                case,
                                primary.kind,
                                &reason,
                                &mut counts,
                            )?;
                            continue;
                        }
                    }
                }
                Err(error) => {
                    fatal = Some(format!(
                        "the {} backend session restart failed: {error:#}",
                        primary.kind.as_str()
                    ));
                    write_not_run(
                        &mut results,
                        &mut writer,
                        &plan,
                        case,
                        primary.kind,
                        fatal.as_ref().expect("just set"),
                        &mut counts,
                    )?;
                    continue;
                }
            }
        } else if opened_session != driver.session_index() {
            opened_documents.clear();
            overlaid_files.clear();
            opened_session = driver.session_index();
        }

        let document_version = match case.file.as_ref() {
            Some(file) => {
                let text = match load_text(&inventory, file, &mut texts) {
                    Ok(text) => text,
                    Err(error) => {
                        if format!("{error:#}").contains("input changed") {
                            input_changed = true;
                        }
                        fatal = Some(format!("{error:#}"));
                        write_not_run(
                            &mut results,
                            &mut writer,
                            &plan,
                            case,
                            primary.kind,
                            fatal.as_ref().expect("just set"),
                            &mut counts,
                        )?;
                        continue;
                    }
                };
                let uri = case.uri.as_ref().expect("file cases carry a uri");
                let language_id = language_id(file);
                if let Err(error) =
                    ensure_open(&mut driver, &mut opened_documents, uri, text, language_id)
                {
                    fatal = Some(format!("{error:#}"));
                    write_not_run(
                        &mut results,
                        &mut writer,
                        &plan,
                        case,
                        primary.kind,
                        fatal.as_ref().expect("just set"),
                        &mut counts,
                    )?;
                    continue;
                }
                match &case.edit {
                    Some(edit)
                        if plan.edit_plan == EditPlanMode::Reindex
                            && !overlaid_files.contains(file) =>
                    {
                        let position =
                            match LineIndex::new(text).resolve(edit.insert_at, plan.encoding) {
                                Ok(resolved) => resolved.protocol,
                                Err(error) => {
                                    fatal = Some(format!("{error:#}"));
                                    write_not_run(
                                        &mut results,
                                        &mut writer,
                                        &plan,
                                        case,
                                        primary.kind,
                                        fatal.as_ref().expect("just set"),
                                        &mut counts,
                                    )?;
                                    continue;
                                }
                            };
                        match apply_edit(
                            &mut driver,
                            &mut opened_documents,
                            uri,
                            position,
                            edit.replace_end_protocol,
                            &edit.text,
                            plan.encoding,
                        ) {
                            Ok(_) => {
                                overlaid_files.insert(file.clone());
                            }
                            Err(error) => {
                                fatal = Some(format!("{error:#}"));
                                write_not_run(
                                    &mut results,
                                    &mut writer,
                                    &plan,
                                    case,
                                    primary.kind,
                                    fatal.as_ref().expect("just set"),
                                    &mut counts,
                                )?;
                                continue;
                            }
                        }
                    }
                    Some(_) if plan.edit_plan == EditPlanMode::Reindex => {}
                    Some(edit) => {
                        let position =
                            match LineIndex::new(text).resolve(edit.insert_at, plan.encoding) {
                                Ok(resolved) => resolved.protocol,
                                Err(error) => {
                                    fatal = Some(format!("{error:#}"));
                                    write_not_run(
                                        &mut results,
                                        &mut writer,
                                        &plan,
                                        case,
                                        primary.kind,
                                        fatal.as_ref().expect("just set"),
                                        &mut counts,
                                    )?;
                                    continue;
                                }
                            };
                        match apply_edit(
                            &mut driver,
                            &mut opened_documents,
                            uri,
                            position,
                            edit.replace_end_protocol,
                            &edit.text,
                            plan.encoding,
                        ) {
                            Ok(_) => {}
                            Err(error) => {
                                fatal = Some(format!("{error:#}"));
                                write_not_run(
                                    &mut results,
                                    &mut writer,
                                    &plan,
                                    case,
                                    primary.kind,
                                    fatal.as_ref().expect("just set"),
                                    &mut counts,
                                )?;
                                continue;
                            }
                        }
                    }
                    None => {}
                };
                let document = opened_documents
                    .get(uri)
                    .expect("the current document was opened or edited");
                Some(document.version)
            }
            None => None,
        };

        // A diagnostic-driven code action first fetches the file's diagnostics
        // for this action and injects the items overlapping the requested range;
        // the frozen planned parameters and the case ID never include
        // execution-time diagnostics.
        let mut request_params = case.params.clone();
        let mut diagnostic_preface = None;
        if case.diagnostic_context {
            let Some(uri) = case.uri.as_deref() else {
                fatal = Some("a diagnostic-driven code action has no document URI".to_owned());
                write_not_run(
                    &mut results,
                    &mut writer,
                    &plan,
                    case,
                    primary.kind,
                    fatal.as_ref().expect("just set"),
                    &mut counts,
                )?;
                continue;
            };
            let fetch = fetch_diagnostics(
                &mut driver,
                &mut requests_used,
                DiagnosticFetchInput {
                    uri,
                    request_budget: config.request_budget,
                    max_response_bytes: config.max_response_bytes,
                },
            );
            diagnostic_preface_requests += fetch.attempts;
            if fetch.budget_stopped {
                let reason = fetch
                    .error
                    .as_ref()
                    .map(|error| error.message.clone())
                    .unwrap_or_else(|| {
                        "the diagnostic preface exhausted the request budget".to_owned()
                    });
                budget_stopped = Some(reason.clone());
                write_not_run(
                    &mut results,
                    &mut writer,
                    &plan,
                    case,
                    primary.kind,
                    &reason,
                    &mut counts,
                )?;
                continue;
            }
            if fetch.status != "completed" {
                let detail = fetch
                    .error
                    .as_ref()
                    .map(|error| error.message.clone())
                    .unwrap_or_else(|| fetch.status.clone());
                write_not_run(
                    &mut results,
                    &mut writer,
                    &plan,
                    case,
                    primary.kind,
                    &format!(
                        "the code-action diagnostic preface was {} after {} attempt(s): {detail}",
                        fetch.status, fetch.attempts
                    ),
                    &mut counts,
                )?;
                continue;
            }
            let context_items = diagnostics_for_range(&fetch.items, &case.params);
            let mut context_codes: Vec<String> = Vec::new();
            for item in &context_items {
                if let Some(code) = diagnostic_code(item)
                    && !context_codes.contains(&code)
                {
                    context_codes.push(code);
                }
            }
            if let Err(error) =
                methods::inject_code_action_diagnostics(&mut request_params, context_items.clone())
            {
                fatal = Some(format!("{error:#}"));
                write_not_run(
                    &mut results,
                    &mut writer,
                    &plan,
                    case,
                    primary.kind,
                    fatal.as_ref().expect("just set"),
                    &mut counts,
                )?;
                continue;
            }
            diagnostic_preface = Some(DiagnosticPreface {
                status: fetch.status,
                attempts: fetch.attempts,
                fetch: fetch.fetch.to_owned(),
                items: fetch.items.len() as u64,
                context_items: context_items.len() as u64,
                context_codes,
                request_id: fetch.request_id,
                duration_ms: fetch.duration_ms,
                result_id: fetch.result_id,
                error: fetch.error,
            });
        }
        let outcome = driver.request(&case.method, request_params.clone());
        persist_events(
            &mut writer,
            &plan.run_id,
            session_server,
            driver.events(),
            &mut session_events,
        )?;
        traffic
            .notifications
            .extend(driver.traffic().notifications.clone());
        traffic
            .server_requests
            .extend(driver.traffic().server_requests.clone());
        traffic.late_responses = driver.traffic().late_responses;
        if !matches!(outcome.kind, CallKind::NotSent { .. }) {
            requests_used += 1;
        }
        driver_ms += outcome.phases.write_ms + outcome.phases.parse_ms;
        protocol_ms +=
            (outcome.duration_ms - outcome.phases.write_ms - outcome.phases.parse_ms).max(0.0);

        let mut status = match &outcome.kind {
            CallKind::Result { .. } => ResultStatus::Completed,
            CallKind::Error { .. } | CallKind::Crashed { .. } => ResultStatus::Error,
            CallKind::Cancelled { .. } => ResultStatus::Cancelled,
            CallKind::Timeout { .. } => ResultStatus::Timeout,
            CallKind::NotSent { .. } => ResultStatus::NotRun,
        };
        let mut result = match &outcome.kind {
            CallKind::Result { result, .. } => Some(result.clone()),
            _ => None,
        };
        let mut error = match &outcome.kind {
            CallKind::Error { error, .. } => Some(error.clone()),
            CallKind::Cancelled { error } => error.clone(),
            CallKind::Timeout { reason } => Some(WireError {
                code: None,
                message: reason.clone(),
                data: None,
                source: "timeout".to_owned(),
            }),
            CallKind::Crashed { reason, exit_code } => Some(WireError {
                code: None,
                message: format!("{reason} (exit code {exit_code:?})"),
                data: None,
                source: "crash".to_owned(),
            }),
            CallKind::NotSent { reason } => Some(WireError {
                code: None,
                message: reason.clone(),
                data: None,
                source: "driver".to_owned(),
            }),
            CallKind::Result { .. } => None,
        };
        let mut reason = match &outcome.kind {
            CallKind::NotSent { reason } => Some(reason.clone()),
            CallKind::Timeout { reason } => Some(reason.clone()),
            CallKind::Crashed { reason, .. } => Some(reason.clone()),
            _ => None,
        };
        if let CallKind::Result {
            cancel_requested: true,
            ..
        } = outcome.kind
        {
            reason = Some("the server answered only after $/cancelRequest".to_owned());
        }
        if outcome.response_bytes > config.max_response_bytes {
            status = ResultStatus::Error;
            result = None;
            error = Some(WireError {
                code: None,
                message: format!(
                    "the response is {} bytes, above --max-response-bytes {}; it was not recorded \
                     and was not truncated",
                    outcome.response_bytes, config.max_response_bytes
                ),
                data: None,
                source: "budget".to_owned(),
            });
            reason = Some("response budget exceeded".to_owned());
        }
        let edited_phase = case.edit.is_some()
            || (plan.edit_plan == EditPlanMode::Reindex
                && case
                    .file
                    .as_ref()
                    .is_some_and(|file| overlaid_files.contains(file)));
        let phase = if status == ResultStatus::Completed && driver.note_first_usable().is_some() {
            Phase::Cold
        } else if edited_phase {
            Phase::Edited
        } else {
            Phase::Hot
        };
        let mut sample = Sample {
            case_id: case.case_id.clone(),
            ordinal: case.ordinal,
            method: case.method.clone(),
            phase,
            duration_ms: outcome.duration_ms,
            empty: false,
        };
        let edit_record = case.edit.as_ref().map(|edit| EditRecord {
            kind: edit.kind.to_owned(),
            text: edit.text.clone(),
            insert_at: edit.insert_at,
            replace_end: edit.replace_end,
            query_at: edit.query_at,
        });
        let result_present = result.is_some();
        let normalized_result = result
            .as_ref()
            .map(|value| crate::answers::normalize(&case.method, value));
        let empty_answer = status == ResultStatus::Completed
            && result
                .as_ref()
                .is_some_and(|value| crate::answers::is_empty_answer(&case.method, value));
        sample.empty = empty_answer;
        let record = ResultRecord {
            envelope: Envelope::default(),
            run_id: plan.run_id.clone(),
            case_id: case.case_id.clone(),
            ordinal: case.ordinal,
            session: outcome.session,
            request_id: Some(outcome.request_id.clone()),
            attempt: 1,
            method: case.method.clone(),
            granularity: case.granularity.as_str().to_owned(),
            backend: primary.kind.as_str().to_owned(),
            status,
            file: case.file.clone(),
            document_version,
            content_sha256: case.content_sha256.clone(),
            source_position: case.source_position,
            source_end: case.source_end,
            protocol_position: case.protocol_position,
            encoding: Some(plan.encoding),
            params: request_params,
            result,
            normalized_result,
            normalized_result_present: result_present,
            normalization_version: NORMALIZATION_VERSION.to_owned(),
            empty_answer,
            result_present,
            error,
            duration_ms: Some(outcome.duration_ms),
            phase: Some(phase.as_str().to_owned()),
            phases: Some(outcome.phases),
            compare: None,
            edit: edit_record,
            diagnostic_preface,
            reason,
            response_bytes: Some(outcome.response_bytes),
        };
        add_status(&mut counts, record.status);
        if record.status == ResultStatus::Completed && record.empty_answer {
            counts.empty_answers += 1;
        }
        counts.total_results += 1;
        // Only completed answers are latency samples: a timeout's duration is
        // the timeout itself, not a response time, and must not inflate P95.
        if record.status == ResultStatus::Completed {
            samples.push(sample);
        }
        results.write(&mut writer, &record)?;

        if case.edit.is_some()
            && plan.edit_plan != EditPlanMode::Reindex
            && let (Some(uri), Some(text)) = (
                &case.uri,
                case.file.as_ref().and_then(|file| texts.get(file)),
            )
            && let Err(error) = restore_document(&mut driver, &mut opened_documents, uri, text)
        {
            fatal = Some(format!(
                "the document could not be restored after an edit: {error:#}"
            ));
        }
    }

    if !driver.is_alive() && fatal.is_none() && budget_stopped.is_none() {
        // The last case may have killed the session after a terminal result;
        // restarting here is not needed, but the summary should say so.
        notes.push("the final measured session ended before shutdown".to_owned());
    }
    // The primary backend is shut down before the official process may even
    // start. In compare mode the native results are spooled here; they are
    // replayed and joined below, with no native server resident.
    driver.shutdown();
    persist_events(
        &mut writer,
        &plan.run_id,
        session_server,
        driver.events(),
        &mut session_events,
    )?;
    // The header already reported the report-known skipped cases; keep the two
    // records identical (the loop counts the same set after shard filtering).
    debug_assert_eq!(resume.skipped, skipped_previous);
    resume.skipped = skipped_previous;

    // The backend pass has finished and no official process may start until the
    // full frozen inventory has been re-checked. This walks every frozen file
    // again (not just the selected request targets), so config files that no
    // request opened are covered too.
    let recheck_started = Instant::now();
    let rechecked = Inventory::discover_excluding(&config.project, &tool_output_paths(&config));
    let inventory_recheck_ms = recheck_started.elapsed().as_secs_f64() * 1000.0;
    match rechecked {
        Ok(rechecked) if rechecked.fingerprint == inventory.fingerprint => {}
        Ok(_) => {
            input_changed = true;
            let detail = if config.mode.is_compare() {
                "the official replay was not started"
            } else {
                "results name the frozen snapshot that changed"
            };
            fatal = Some(format!(
                "input changed after the backend pass: the project fingerprint differs from the \
                 frozen snapshot; {detail}"
            ));
            notes.push("inventory recheck detected a changed project fingerprint".to_owned());
        }
        Err(error) => {
            input_changed = true;
            fatal = Some(format!(
                "input changed after the backend pass: the inventory recheck failed: {error:#}"
            ));
        }
    }
    let mut measured_spool_path: Option<PathBuf> = None;
    if let Some(mut spool) = results.into_spool() {
        measured_spool_path = Some(spool.path().to_path_buf());
        spool.close();
        // A resumed measured pass skips the file opens, so the official replay
        // must still be able to read the frozen text for every selected file.
        for relative in &selection.files {
            let _ = load_text(&inventory, relative, &mut texts)?;
        }
        if input_changed {
            finalize_without_official(
                &mut writer,
                spool.path(),
                &finalized,
                &config,
                &mut counts,
                &mut official_failure,
            )?;
        } else {
            let mut merge = MergeContext {
                writer: &mut writer,
                plan: &plan,
                config: &config,
                texts: &texts,
                counts: &mut counts,
                official_failure: &mut official_failure,
                official_events: &mut official_events,
                run_started: started,
            };
            merge_official(&mut merge, spool.path(), &finalized)?;
        }
    }
    let files_excluded_by_budget: u64 = selection
        .excluded
        .iter()
        .filter(|exclusion| exclusion.reason == "file-budget")
        .map(|exclusion| exclusion.count)
        .sum();
    let measured_sessions = session_summary(&session_events);
    let official_sessions = config
        .mode
        .is_compare()
        .then(|| session_summary(&official_events));
    let summary = build_summary(SummaryInput {
        config: &config,
        plan: &plan,
        backend: primary.kind,
        counts,
        samples: &samples,
        driver_ms,
        protocol_ms,
        requests_used,
        diagnostic_preface_requests,
        shard_expected,
        files_excluded_by_budget,
        budget_stopped,
        input_changed,
        inventory_recheck_ms: Some(inventory_recheck_ms),
        fatal: fatal.clone(),
        resume,
        official_failure,
        traffic,
        started,
        writer_lines: writer.lines_written(),
        notes,
        session_summary: measured_sessions,
        official_sessions,
    });
    writer.write(&Record::Summary(Box::new(summary.clone())))?;
    // A successful complete run has nothing left to resume; a partial/failed
    // run keeps the measured spool so `--resume` can finish it.
    if summary.status == "complete"
        && let Some(path) = &measured_spool_path
    {
        let _ = std::fs::remove_file(path);
    }
    Ok(RunOutcome {
        run_id: plan.run_id.clone(),
        summary,
        report: writer.target().path().map(Path::to_path_buf),
    })
}

/// The backend a mode requires beyond the native one, for failure messages.
fn required_backend(mode: &RunMode) -> &'static str {
    if mode.needs_official() {
        "official"
    } else {
        "native"
    }
}

/// Resolve `--at` coordinates into the single `--file` they belong to.
fn expand_at_points(config: &mut RunConfig) -> Result<()> {
    if config.at.is_empty() {
        return Ok(());
    }
    if config.files.len() != 1 {
        return Err(crate::usage_error(format!(
            "--at needs exactly one --file, but {} file(s) were named; use --point \
             FILE:LINE:COL to bind coordinates to several files",
            config.files.len()
        )));
    }
    let file = config.files[0].clone();
    for position in config.at.drain(..) {
        config.points.push(SourcePoint::new(file.clone(), position));
    }
    Ok(())
}

/// Load the coordinate manifest and replace the explicit point list with it.
///
/// A manifest is the one input that selects its files; mixing it with
/// `--point`/`--at` would make the replayed plan ambiguous, so that is refused
/// rather than merged silently. Every manifest entry is validated as a point by
/// the planner afterwards.
fn expand_point_file(config: &mut RunConfig) -> Result<()> {
    let Some(path) = config.point_file.clone() else {
        return Ok(());
    };
    if !config.points.is_empty() || !config.at.is_empty() {
        return Err(crate::usage_error(
            "--point-file replays a complete coordinate manifest and cannot be combined with \
             --point or --at; name the coordinates in the manifest only",
        ));
    }
    // A malformed manifest is a bad invocation, not a run failure: re-type it
    // so the CLI can exit with the usage code (the manifest contract already
    // calls these usage errors).
    let manifest =
        crate::manifest::load(&path).map_err(|error| crate::usage_error(format!("{error:#}")))?;
    for (relative, positions) in &manifest.entries {
        config.files.push(PathBuf::from(relative));
        for position in positions {
            config
                .points
                .push(SourcePoint::new(relative.clone(), *position));
        }
    }
    config.manifest = Some(manifest);
    Ok(())
}

/// Every manifest file must survive selection, and every selected file a
/// position/range method queries must be covered by the manifest.
///
/// This is what keeps a replayed denominator exact: no manifest coordinate is
/// dropped by `--budget-files`, and no selected file silently contributes zero
/// points.
fn validate_manifest_coverage(
    config: &RunConfig,
    inventory: &Inventory,
    selection: &Selection,
) -> Result<()> {
    let Some(manifest) = &config.manifest else {
        return Ok(());
    };
    let selected: std::collections::BTreeSet<&str> =
        selection.files.iter().map(String::as_str).collect();
    let mut manifest_relative = std::collections::BTreeSet::new();
    for file in manifest.entries.keys() {
        let relative = crate::inventory::resolve_relative(inventory, Path::new(file))
            .with_context(|| format!("the coordinate manifest names {file}"))?;
        if !selected.contains(relative.as_str()) {
            return Err(crate::usage_error(format!(
                "the coordinate manifest names {relative}, but it was not selected (a \
                 --budget-files limit can drop it); the replayed denominator would be incomplete"
            )));
        }
        manifest_relative.insert(relative);
    }
    let needs_coordinates = config.methods.iter().any(|request| {
        matches!(
            request.granularity(),
            Some(methods::Granularity::Position | methods::Granularity::Range)
        )
    });
    if needs_coordinates {
        for file in &selection.files {
            if !manifest_relative.contains(file) {
                return Err(crate::usage_error(format!(
                    "the coordinate manifest has no coordinates for selected file {file}; every \
                     selected file a position/range method queries must be in the manifest"
                )));
            }
        }
    }
    Ok(())
}

/// The shared discovery → selection step of `run` and `plan`.
fn load_plan_inputs(config: &mut RunConfig) -> Result<(Inventory, Selection)> {
    validate_legacy(config)?;
    expand_at_points(config)?;
    expand_point_file(config)?;
    if config.methods.is_empty() {
        config.methods = methods::defaults();
    }
    dedupe_methods(&mut config.methods);
    validate(config)?;
    let inventory = Inventory::discover_excluding(&config.project, &tool_output_paths(config))?;
    let mut targets = config.files.clone();
    targets.extend(config.points.iter().map(|point| point.file.clone()));
    let selection = Selection::explicit(&inventory, &targets, config.file_budget)
        .map_err(|error| crate::usage_error(format!("{error:#}")))?;
    validate_manifest_coverage(config, &inventory, &selection)?;
    Ok((inventory, selection))
}

/// The result of building the plan without starting a server.
#[derive(Debug, Clone)]
pub struct PlanOnlyOutcome {
    /// The machine-readable plan summary.
    pub report: Value,
    pub plan: LspPlan,
}

/// Build the frozen plan only; no backend is resolved or started.
///
/// This is how a coordinate manifest and its denominator are checked before a
/// multi-hour matrix run, and how a report's case IDs are produced for a set
/// comparison against an older recording.
pub fn plan_only(mut config: RunConfig) -> Result<PlanOnlyOutcome> {
    let (inventory, selection) = load_plan_inputs(&mut config)?;
    let plan = plan::build(
        &inventory,
        &selection,
        &plan::PlanConfig {
            edit_plan: config.edit_plan,
            methods: config.methods.clone(),
            points: config.points.clone(),
            encoding: ProtocolEncoding::Utf16,
            seed: config.seed,
            manifest: config
                .manifest
                .as_ref()
                .map(CoordinateManifest::plan_record),
            code_action_context: config.code_action_context,
        },
    )?;
    let report = json!({
        "schema": "hapx-debug/plan",
        "version": plan.version,
        "caseIdVersion": plan::CASE_ID_VERSION,
        "encoding": "utf-16",
        "encodingSource": "protocol default; no server was started to negotiate one",
        "runId": plan.run_id,
        "project": {
            "root": inventory.root.display().to_string(),
            "canonicalRoot": inventory.canonical_root.display().to_string(),
            "fingerprint": inventory.fingerprint,
            "totalFiles": inventory.files.len() as u64,
            "selectedFiles": selection.files.len() as u64,
            "selectionFingerprint": selection.fingerprint,
            "excluded": selection.excluded,
        },
        "pointFile": plan.manifest,
        "points": plan.points.len() as u64,
        "methods": plan.methods,
        "methodRequests": plan.method_requests,
        "unsupportedMethods": plan.unsupported_methods,
        "editPlan": plan.edit_plan.as_str(),
        "codeActionContext": plan.code_action_context.as_str(),
        "denominators": plan.denominators,
        "policy": {
            "positionCases": "one per explicit point and position method",
            "rangeCases": "one per distinct explicit coordinate line and range method",
            "documentCases": "one per selected file and document method",
            "workspaceCases": "one per workspace method",
        },
    });
    Ok(PlanOnlyOutcome { report, plan })
}

/// One JSON row per planned case, for a stable-case-ID set comparison.
pub fn case_id_rows(plan: &LspPlan) -> impl Iterator<Item = Value> + '_ {
    plan.cases.iter().map(|case| {
        json!({
            "type": "case",
            "caseId": case.case_id,
            "ordinal": case.ordinal,
            "method": case.method,
            "granularity": case.granularity.as_str(),
            "file": case.file,
            "sourcePosition": case.source_position,
            "sourceEnd": case.source_end,
            "contentSha256": case.content_sha256,
            "status": match &case.status {
                PlannedStatus::Scheduled => "scheduled",
                PlannedStatus::Unsupported(_) => "unsupported",
            },
        })
    })
}

/// Refuse the removed project-scan flags with their replacements.
fn validate_legacy(config: &RunConfig) -> Result<()> {
    if let Some(scan) = &config.legacy.scan {
        return Err(crate::usage_error(format!(
            "--scan {scan:?} was removed by : position methods now run only at explicit \
             coordinates. Pass --file FILE --at LINE:COL (repeatable) or --point FILE:LINE:COL, \
             and select document/workspace methods for file-wide coverage"
        )));
    }
    for (flag, values) in [
        ("--include", &config.legacy.include),
        ("--exclude", &config.legacy.exclude),
    ] {
        if let Some(value) = values.first() {
            return Err(crate::usage_error(format!(
                "{flag} {value:?} was removed by : request targets are named explicitly. \
                 Pass --file FILE for document-level coverage or --point FILE:LINE:COL for \
                 position/range requests"
            )));
        }
    }
    Ok(())
}

/// The native hapx server as the backend under test.
fn native_backend(config: &RunConfig, inventory: &Inventory) -> Result<Backend> {
    let server_path = match &config.server {
        Some(path) => path.clone(),
        None => std::env::current_exe().context("cannot resolve the current hapx binary")?,
    };
    let identity = BinaryIdentity::detect(&server_path, config.server_profile)
        .context("cannot identify the native backend binary")?;
    let mut args = vec![
        "serve".to_owned(),
        "lsp".to_owned(),
        "--experimental".to_owned(),
        "--project-path".to_owned(),
        inventory.canonical_root.display().to_string(),
    ];
    for arg in &config.server_args {
        if !args.contains(arg) {
            args.push(arg.clone());
        }
    }
    let command = ServerCommand {
        program: identity.file.canonical.clone(),
        args,
        cwd: inventory.canonical_root.clone(),
    };
    Ok(Backend {
        kind: BackendKind::Native,
        command,
        identity,
        entry: None,
        wait_for_ready: false,
    })
}

/// The official toolchain server, resolved by the CLI as plain launch facts.
fn official_backend(config: &RunConfig) -> Result<Backend> {
    let launch = config
        .toolchain
        .as_ref()
        .context("no official toolchain was supplied")?;
    let identity = BinaryIdentity::detect(&launch.program, ProfileArgument::Auto)
        .context("cannot identify the official Node executable")?;
    let entry = FileIdentity::read(&launch.record.ace_server_entry)
        .context("cannot identify the official language-server entry")?;
    let command = ServerCommand {
        program: launch.program.clone(),
        args: launch.args.clone(),
        cwd: config
            .project
            .canonicalize()
            .unwrap_or_else(|_| config.project.clone()),
    };
    Ok(Backend {
        kind: BackendKind::Official,
        command,
        identity,
        entry: Some(entry),
        wait_for_ready: true,
    })
}

fn compare_status(
    mode: &RunMode,
    official: Option<&Backend>,
    failure: &Option<String>,
) -> CompareStatus {
    if !mode.is_compare() {
        return CompareStatus::NotRequested;
    }
    CompareStatus::Requested {
        official_node: official.map(|backend| Box::new(backend.identity.clone())),
        official_entry: official
            .and_then(|backend| backend.entry.clone())
            .map(Box::new),
        official_command: official
            .map(|backend| backend.command.line())
            .unwrap_or_default(),
        failure: failure.clone(),
    }
}

struct ResumeContext<'a> {
    config: &'a RunConfig,
    inventory: &'a Inventory,
    /// The backends this invocation resolved; empty when a required backend
    /// could not be resolved for a failed-start report.
    backends: Option<&'a [BackendRecord]>,
    compare_status: &'a CompareStatus,
    plan: &'a LspPlan,
    selection: &'a Selection,
    output_existed: bool,
}

/// Validate a previous report before any new line is written.
///
/// Used by both the normal path (after initialize, with the fully rebuilt plan)
/// and the failed-start paths (where only a provisional plan exists). A failed
/// initialize must not be able to bypass mode/plan/identity checks and append a
/// new run header to an unrelated report.
fn validate_resume(
    prior: &jsonl::ResumeState,
    expected_run_id: Option<&str>,
    context: &ResumeContext<'_>,
) -> Result<ResumeRecord> {
    let config = context.config;
    if !config.resume {
        return Ok(ResumeRecord::default());
    }
    let Some(previous) = prior.run.as_ref() else {
        if context.output_existed {
            bail!(
                "resume refused: the report has no run header; re-run without --resume or \
                 restore the report from a complete run"
            );
        }
        return Ok(ResumeRecord {
            enabled: true,
            ..ResumeRecord::default()
        });
    };
    if previous.envelope.schema_version != jsonl::SCHEMA_VERSION {
        bail!(
            "resume refused: the report uses schema version {}, this tool writes {}; re-run \
             without --resume",
            previous.envelope.schema_version,
            jsonl::SCHEMA_VERSION
        );
    }
    if previous.mode != config.mode.as_str() {
        bail!(
            "resume refused: the report was written in {} mode, this invocation uses {} mode; \
             the backend and comparison semantics differ, so re-run without --resume or use the \
             original --mode",
            previous.mode,
            config.mode.as_str()
        );
    }
    if let Some(expected) = expected_run_id
        && (prior.run_id.as_deref() != Some(expected) || previous.run_id != expected)
    {
        bail!(
            "resume refused: the report belongs to plan {}, but this invocation reconstructs {}; \
             re-run without --resume or use the original flags",
            previous.run_id,
            expected
        );
    }
    let method_requests_match = if previous.plan.method_requests.is_empty() {
        // Pre-method_requests v2 report. A failed start has no rebuilt runId to
        // prove the query parameters, so it cannot safely resume: refuse and
        // ask for a fresh run (or proof from the old result params). The normal
        // path is safe because its runId already contains the request params.
        if expected_run_id.is_none() {
            bail!(
                "resume refused: the old report has no methodRequests, so a failed start cannot \
                 prove the --method query is unchanged; re-run without --resume or prove it from \
                 the old result params"
            );
        }
        previous.plan.methods == context.plan.methods
            && previous.plan.denominators.per_method == context.plan.denominators.per_method
            && previous.plan.denominators.total_cases == context.plan.denominators.total_cases
    } else {
        previous.plan.method_requests == context.plan.method_requests
    };
    if previous.plan.version != context.plan.version
        || !method_requests_match
        || previous.plan.methods != context.plan.methods
        || previous.plan.denominators.per_method != context.plan.denominators.per_method
        || previous.plan.denominators.total_cases != context.plan.denominators.total_cases
        || previous.plan.edit_plan != context.plan.edit_plan.as_str()
        || previous.plan.seed != config.seed
        || previous.plan.points != context.plan.points
        || previous.project.selection_fingerprint != context.selection.fingerprint
    {
        bail!(
            "resume refused: the plan changed (methods/queries/denominators/coordinates/edit \
             plan/seed/selection); re-run without --resume or use the original flags"
        );
    }
    if previous.tool.version != ToolInfo::current().version {
        bail!(
            "resume refused: the report was written by hapx-debug {}, this tool is {}; re-run \
             without --resume",
            previous.tool.version,
            ToolInfo::current().version
        );
    }
    if previous.project.canonical_root != context.inventory.canonical_root {
        bail!(
            "resume refused: the report measured project root {}, this invocation uses {}; use \
             the original --project or re-run without --resume",
            previous.project.canonical_root.display(),
            context.inventory.canonical_root.display()
        );
    }
    if previous.project.fingerprint != context.inventory.fingerprint {
        bail!(
            "resume refused: the project fingerprint changed (report {}, now {}); restore the \
             frozen project or re-run without --resume",
            previous.project.fingerprint,
            context.inventory.fingerprint
        );
    }
    // Every backend the previous run used must still be resolved with the same
    // binary and entry identity. A missing current backend is never treated as
    // a match.
    for previous_backend in &previous.backends {
        let required = match previous_backend.kind.as_str() {
            "native" => config.mode != RunMode::Official,
            "official" => config.mode.needs_official(),
            _ => false,
        };
        if !required {
            continue;
        }
        let Some(current_backend) = context.backends.and_then(|backends| {
            backends
                .iter()
                .find(|backend| backend.kind == previous_backend.kind)
        }) else {
            let reason = config
                .toolchain_failure
                .as_deref()
                .unwrap_or("the backend is not resolved in this invocation");
            bail!(
                "resume refused: the report used the {} backend, but this invocation cannot \
                 resolve it ({reason}); restore the backend or re-run without --resume",
                previous_backend.kind
            );
        };
        if previous_backend.identity.file.sha256 != current_backend.identity.file.sha256
            || previous_backend.identity.profile != current_backend.identity.profile
        {
            bail!(
                "resume refused: the {} backend binary changed (report sha256 {} profile {:?}, \
                 now sha256 {} profile {:?}); use the original backend or re-run without \
                 --resume",
                previous_backend.kind,
                previous_backend.identity.file.sha256,
                previous_backend.identity.profile,
                current_backend.identity.file.sha256,
                current_backend.identity.profile
            );
        }
        let previous_entry = previous_backend
            .entry
            .as_ref()
            .map(|entry| entry.sha256.as_str());
        let current_entry = current_backend
            .entry
            .as_ref()
            .map(|entry| entry.sha256.as_str());
        if previous_entry != current_entry {
            bail!(
                "resume refused: the {} backend entry changed; use the original backend or \
                 re-run without --resume",
                previous_backend.kind
            );
        }
    }
    if previous.shard != config.shard {
        bail!(
            "resume refused: the report is shard {}/{}, this invocation is {}/{}; resume with \
             the original --shard",
            previous.shard.index,
            previous.shard.count,
            config.shard.index,
            config.shard.count
        );
    }
    if config.mode.needs_official() {
        let previous_toolchain = previous.toolchain.as_ref();
        let current_toolchain = config.toolchain.as_ref().map(|launch| &launch.record);
        match (previous_toolchain, current_toolchain) {
            (Some(previous), Some(current)) => {
                for (field, previous_value, current_value) in [
                    ("name", previous.name.as_str(), current.name.as_str()),
                    (
                        "version",
                        previous.version.as_str(),
                        current.version.as_str(),
                    ),
                    ("SDK", previous.sdk.as_str(), current.sdk.as_str()),
                ] {
                    if previous_value != current_value {
                        bail!(
                            "resume refused: the official toolchain {field} changed (report \
                             {previous_value}, now {current_value}); use the original --toolchain \
                             or re-run without --resume"
                        );
                    }
                }
                if previous.root != current.root {
                    bail!(
                        "resume refused: the official toolchain root changed (report {}, now {}); \
                         use the original --toolchain or re-run without --resume",
                        previous.root.display(),
                        current.root.display()
                    );
                }
                for (name, previous_path, current_path) in [
                    ("node", &previous.node, &current.node),
                    (
                        "ace-server entry",
                        &previous.ace_server_entry,
                        &current.ace_server_entry,
                    ),
                    ("SDK root", &previous.sdk_root, &current.sdk_root),
                ] {
                    if previous_path != current_path {
                        bail!(
                            "resume refused: the official toolchain {name} changed (report {}, \
                             now {}); use the original --toolchain or re-run without --resume",
                            previous_path.display(),
                            current_path.display()
                        );
                    }
                }
            }
            (Some(_), None) => {
                let reason = config
                    .toolchain_failure
                    .as_deref()
                    .unwrap_or("no official toolchain was supplied");
                bail!(
                    "resume refused: the official backend cannot be resolved now: {reason}; \
                     restore the toolchain or re-run without --resume"
                );
            }
            (None, Some(_)) => bail!(
                "resume refused: the official toolchain identity was not recorded in the report; \
                 re-run without --resume"
            ),
            (None, None) => {}
        }
        if config.mode.is_compare() {
            match (&previous.compare, context.compare_status) {
                (
                    CompareStatus::Requested {
                        official_node: Some(previous_node),
                        official_entry: Some(previous_entry),
                        ..
                    },
                    CompareStatus::Requested {
                        official_node: Some(current_node),
                        official_entry: Some(current_entry),
                        ..
                    },
                ) => {
                    if previous_node.file.sha256 != current_node.file.sha256 {
                        bail!(
                            "resume refused: the official Node binary changed (report {}, now {}); \
                             use the original toolchain or re-run without --resume",
                            previous_node.file.sha256,
                            current_node.file.sha256
                        );
                    }
                    if previous_entry.sha256 != current_entry.sha256 {
                        bail!(
                            "resume refused: the official ace-server entry changed (report {}, \
                             now {}); use the original toolchain or re-run without --resume",
                            previous_entry.sha256,
                            current_entry.sha256
                        );
                    }
                }
                (
                    CompareStatus::Requested { .. },
                    CompareStatus::Requested {
                        failure: Some(reason),
                        ..
                    },
                ) => {
                    bail!(
                        "resume refused: the official toolchain cannot be resolved now: {reason}; \
                         restore the toolchain or re-run without --resume"
                    );
                }
                (CompareStatus::Requested { .. }, CompareStatus::Requested { .. }) => {
                    bail!(
                        "resume refused: the report and this invocation do not both record the \
                         official node/entry identity; re-run without --resume"
                    );
                }
                _ => {}
            }
        }
    }
    let finalized: std::collections::BTreeSet<&str> = prior
        .records
        .iter()
        .filter(|(_, record)| record.status != ResultStatus::NotRun)
        .map(|(case_id, _)| case_id.as_str())
        .collect();
    let skipped = finalized
        .iter()
        .filter(|case_id| {
            context
                .plan
                .cases
                .iter()
                .any(|case| case.case_id == **case_id && config.shard.contains(case.ordinal))
        })
        .count() as u64;
    Ok(ResumeRecord {
        enabled: true,
        previous_run_id: prior.run_id.clone(),
        skipped,
        truncated_tail_bytes: prior.truncated_tail_bytes,
        previously_completed: prior.completed.len() as u64,
    })
}

fn validate(config: &RunConfig) -> Result<()> {
    if !config.project.is_dir() {
        return Err(crate::usage_error(format!(
            "--project must be an existing directory: {}",
            config.project.display()
        )));
    }
    if config.timeout_ms == 0 {
        return Err(crate::usage_error("--timeout-ms must be greater than zero"));
    }
    if config.max_response_bytes == 0 {
        return Err(crate::usage_error(
            "--max-response-bytes must be greater than zero",
        ));
    }
    if config.max_restarts == 0 {
        return Err(crate::usage_error(
            "--max-restarts must be greater than zero",
        ));
    }
    if config.shard.count == 0 || config.shard.index == 0 || config.shard.index > config.shard.count
    {
        return Err(crate::usage_error(format!(
            "--shard {}:{} needs 1 <= I <= N",
            config.shard.index, config.shard.count
        )));
    }
    if config.resume && config.output.is_none() {
        return Err(crate::usage_error(
            "--resume needs --output: stdout cannot be appended to",
        ));
    }
    if config.mode == RunMode::Official && config.server.is_some() {
        return Err(crate::usage_error(
            "--server selects the native backend and cannot be combined with --mode official; \
             use --toolchain NAME to choose the official toolchain",
        ));
    }
    for arg in &config.server_args {
        if !NATIVE_SERVER_ARGS.contains(&arg.as_str()) {
            return Err(crate::usage_error(format!(
                "--server-arg {arg:?} is not allow-listed for the native server; supported: {}",
                NATIVE_SERVER_ARGS.join(", ")
            )));
        }
    }
    if config.edit_plan == EditPlanMode::Reindex && config.mode != RunMode::Native {
        return Err(crate::usage_error(
            "--edit-plan reindex keeps one document overlay per file, so it only runs in --mode              native; the official replay restarts from disk for every case",
        ));
    }
    if config.mode.needs_official()
        && config.toolchain.is_none()
        && config.toolchain_failure.is_none()
    {
        return Err(crate::usage_error(format!(
            "--mode {} needs a resolvable official toolchain",
            config.mode.as_str()
        )));
    }
    Ok(())
}

fn dedupe_methods(methods: &mut Vec<MethodRequest>) {
    let mut seen = std::collections::HashSet::new();
    methods.retain(|request| seen.insert(request.raw.clone()));
}

fn language_id(file: &str) -> &'static str {
    match Path::new(file)
        .extension()
        .and_then(|extension| extension.to_str())
    {
        Some("ets") => "ets",
        Some("ts") | Some("tsx") => "typescript",
        _ => "plaintext",
    }
}

/// Read the previous report without writing or truncating anything.
fn load_report_state(config: &RunConfig) -> Result<jsonl::ResumeState> {
    if !config.resume {
        return Ok(empty_resume());
    }
    match &config.output {
        Some(path) if path.exists() => jsonl::load_resume(path),
        _ => Ok(empty_resume()),
    }
}

/// Open the report only after resume validation has passed.
///
/// A resumed existing report is reopened for append, which truncates a
/// half-written tail; a refused resume never reaches this function.
fn open_report(config: &RunConfig) -> Result<JsonlWriter> {
    match (&config.output, config.resume) {
        (Some(path), true) if path.exists() => Ok(jsonl::open_resume(path)?.0),
        (Some(path), _) => JsonlWriter::create(OutputTarget::File(path.clone())),
        (None, false) => JsonlWriter::create(OutputTarget::Stdout),
        (None, true) => bail!("--resume needs --output"),
    }
}

fn tool_output_paths(config: &RunConfig) -> Vec<PathBuf> {
    match &config.output {
        Some(output) => vec![output.clone(), measured_spool_path(output)],
        None => Vec::new(),
    }
}

fn measured_spool_path(output: &Path) -> PathBuf {
    let mut path = output.as_os_str().to_os_string();
    path.push(".measured.jsonl");
    PathBuf::from(path)
}

fn empty_resume() -> jsonl::ResumeState {
    jsonl::ResumeState {
        run: None,
        run_id: None,
        completed: BTreeMap::new(),
        records: BTreeMap::new(),
        result_ids: std::collections::BTreeSet::new(),
        lines: 0,
        truncated_tail_bytes: 0,
    }
}

struct RunRecordInput<'a> {
    config: &'a RunConfig,
    inventory: &'a Inventory,
    selection: &'a Selection,
    plan: &'a LspPlan,
    backends: &'a [BackendRecord],
    compare: &'a CompareStatus,
    negotiation: NegotiationRecord,
    resume: ResumeRecord,
    output_path: Option<PathBuf>,
    cost: CostEstimate,
    capabilities: Value,
    notes: Vec<String>,
}

fn build_run_record(input: RunRecordInput<'_>) -> RunRecord {
    let RunRecordInput {
        config,
        inventory,
        selection,
        plan,
        backends,
        compare,
        negotiation,
        resume,
        output_path,
        cost,
        capabilities,
        notes,
    } = input;
    let missing_capabilities = capabilities == Value::Null;
    let mut excluded: Vec<Exclusion> = inventory.excluded.clone();
    excluded.extend(selection.excluded.iter().cloned());
    let mut notes = notes;
    if missing_capabilities {
        notes.push("initialize returned no capabilities object".to_owned());
    }
    let (reference_machine, ide) = environment_identity(config, backends);
    if let Some(machine) = &reference_machine
        && machine.status != "matched"
    {
        notes.push(format!(
            "reference machine identity is {}; see referenceMachine for the field-by-field checks",
            machine.status
        ));
        for note in machine.notes.iter().take(3) {
            notes.push(format!("reference machine: {note}"));
        }
    }
    if let Some(ide) = &ide
        && ide.status != "resolved"
    {
        notes.push(format!(
            "the DevEco/SDK/IDE identity is unavailable: {}",
            ide.error.as_deref().unwrap_or("no reason recorded")
        ));
    }
    RunRecord {
        envelope: Envelope::default(),
        run_id: plan.run_id.clone(),
        tool: ToolInfo::current(),
        generated_at_ms: jsonl::now_ms(),
        mode: config.mode.as_str().to_owned(),
        backends: backends.to_vec(),
        project: ProjectRecord {
            root: inventory.root.clone(),
            canonical_root: inventory.canonical_root.clone(),
            fingerprint: inventory.fingerprint.clone(),
            total_files: inventory.files.len() as u64,
            selected_files: selection.files.len() as u64,
            selection_fingerprint: selection.fingerprint.clone(),
            include: selection.include.clone(),
            exclude: selection.exclude.clone(),
            explicit_files: selection.explicit.clone(),
            excluded,
        },
        reference_machine,
        ide,
        toolchain: config
            .toolchain
            .as_ref()
            .map(|launch| launch.record.clone()),
        compare: compare.clone(),
        negotiation,
        client_capabilities: capabilities,
        plan: PlanRecord {
            version: plan.version.clone(),
            point_file: plan.manifest.clone(),
            code_action_context: plan.code_action_context.as_str().to_owned(),
            edit_plan: plan.edit_plan.as_str().to_owned(),
            methods: plan.methods.clone(),
            method_requests: plan.method_requests.clone(),
            unsupported_methods: plan.unsupported_methods.clone(),
            points: plan.points.clone(),
            denominators: plan.denominators.clone(),
            seed: plan.seed,
        },
        budget: BudgetRecord {
            timeout_ms: config.timeout_ms,
            request_budget: config.request_budget,
            file_budget: config.file_budget,
            max_response_bytes: config.max_response_bytes,
            max_restarts: config.max_restarts,
        },
        cost,
        resume,
        shard: config.shard,
        output: OutputRecord {
            mode: if output_path.is_some() {
                "file"
            } else {
                "stdout"
            }
            .to_owned(),
            path: output_path,
            lines_written: 0,
        },
        notes,
    }
}

/// Bind the run header to the reference machine and the measured binaries.
fn environment_identity(
    config: &RunConfig,
    backends: &[BackendRecord],
) -> (Option<MachineIdentity>, Option<IdeIdentity>) {
    let native = backends.iter().find(|backend| backend.kind == "native");
    let observation = machine::BuildObservation {
        measured_profile: native
            .and_then(|backend| backend.identity.profile)
            .map(|profile| profile.as_str().to_owned()),
        measured_version: native.and_then(|backend| backend.identity.version.clone()),
        measured_sha256: native.map(|backend| backend.identity.file.sha256.clone()),
        official_sha256: backends
            .iter()
            .find(|backend| backend.kind == "official")
            .map(|backend| backend.identity.file.sha256.clone()),
    };
    let host = machine::HostFacts::probe();
    (
        Some(machine::identity(
            config.reference_machine.as_ref(),
            &host,
            &observation,
        )),
        config.ide.clone(),
    )
}

fn cost_estimate(plan: &LspPlan, config: &RunConfig) -> CostEstimate {
    let sessions = if config.mode.is_compare() { 2 } else { 1 };
    let requests = plan.denominators.total_cases.saturating_mul(sessions);
    CostEstimate {
        cases: plan.denominators.total_cases,
        worst_case_requests: requests,
        worst_case_seconds: requests as f64 * config.timeout_ms as f64 / 1000.0,
        estimated_disk_bytes: requests.saturating_mul(config.max_response_bytes),
        assumptions: vec![
            format!(
                "each case is one request per backend; {} backend(s) when --mode {}",
                sessions,
                config.mode.as_str()
            ),
            "worst-case seconds assume every request hits --timeout-ms".to_owned(),
            "disk assumes every response reaches --max-response-bytes".to_owned(),
        ],
    }
}

fn plan_notes(config: &RunConfig, plan: &LspPlan, backend: BackendKind) -> Vec<String> {
    let mut notes = Vec::new();
    notes.push(format!(
        "request matrix: {} explicit coordinate(s), {} selected file(s); position methods run \
         once per coordinate and method, range methods once per distinct coordinate line, \
         document methods once per selected file and workspace methods once per method",
        plan.denominators.positions, plan.denominators.files
    ));
    if plan.deduplicated_points > 0 {
        notes.push(format!(
            "{} duplicate explicit coordinate(s) were de-duplicated",
            plan.deduplicated_points
        ));
    }
    notes.push(format!(
        "run mode is {}; the results were produced by the {} backend",
        config.mode.as_str(),
        backend.as_str()
    ));
    if plan.denominators.unsupported_cases > 0 {
        notes.push(format!(
            "{} method(s) have no adapter and stay in the denominator as unsupported: {}",
            plan.denominators.unsupported_cases,
            plan.unsupported_methods.join(", ")
        ));
    }
    if config.shard.count > 1 {
        notes.push(format!(
            "shard {}/{}: each shard executes ordinals congruent to index-1 modulo count",
            config.shard.index, config.shard.count
        ));
    }
    notes.push(
        "product/module selection = server-derived from the frozen project snapshot; the tool \
         does not override product, target, module or build-profile"
            .to_owned(),
    );
    notes.push(
        "build-profile/oh-package and other project configuration files are part of the \
         project fingerprint"
            .to_owned(),
    );
    if let Some(manifest) = &plan.manifest {
        notes.push(format!(
            "coordinate plan replayed from {} (sha256 {}, {} file(s), {} point(s)); every manifest \
             file was selected and every selected position/range target is covered",
            manifest.path.display(),
            manifest.sha256,
            manifest.files,
            manifest.points
        ));
    }
    if !config.server_args.is_empty() {
        notes.push(format!(
            "native server allow-listed arguments were appended: {}; the final command line is \
             recorded in backends[].command",
            config.server_args.join(" ")
        ));
    }
    if plan.code_action_context == CodeActionContextMode::Diagnostic {
        notes.push(
            "codeAction context comes from a textDocument/diagnostic preface for the same file; \
             the injected items are recorded in params.context.diagnostics and \
             diagnosticPreface, and the preface request count is in \
             summary.diagnosticPrefaceRequests"
                .to_owned(),
        );
    }
    if plan.edit_plan == EditPlanMode::Reindex {
        notes.push(format!(
            "edit plan reindex: each selected file receives one end-of-file insertion {:?} before \
             its first query and keeps it for the rest of that file's cases; those cases are \
             recorded in the edited phase",
            plan::REINDEX_EDIT_TEXT
        ));
    }
    notes.push("requests are strictly one in flight".to_owned());
    if config.mode.is_compare() {
        notes.push(
            "the native backend is shut down before the official server starts; the official \
             replay runs over the frozen plan after the native pass, with separate session \
             events and startup timings"
                .to_owned(),
        );
    } else if config.mode == RunMode::Official {
        notes.push(
            "only the official backend was started; no native result was requested".to_owned(),
        );
    }
    notes
}

fn load_text<'a>(
    inventory: &Inventory,
    file: &str,
    texts: &'a mut HashMap<String, String>,
) -> Result<&'a str> {
    if !texts.contains_key(file) {
        let entry = inventory
            .file(file)
            .with_context(|| format!("{file} is not in the frozen inventory"))?;
        let text = inventory.read_verified(entry)?;
        texts.insert(file.to_owned(), text);
    }
    Ok(texts.get(file).expect("inserted above").as_str())
}

fn ensure_open(
    driver: &mut Driver,
    opened: &mut HashMap<String, OpenDocument>,
    uri: &str,
    text: &str,
    language_id: &str,
) -> Result<i64> {
    if let Some(document) = opened.get(uri) {
        return Ok(document.version);
    }
    driver
        .notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": language_id,
                    "version": 1,
                    "text": text,
                }
            }),
        )
        .map_err(anyhow::Error::msg)?;
    opened.insert(
        uri.to_owned(),
        OpenDocument {
            version: 1,
            text: text.to_owned(),
            content_sha256: sha256_bytes(text.as_bytes()),
        },
    );
    Ok(1)
}

fn apply_edit(
    driver: &mut Driver,
    opened: &mut HashMap<String, OpenDocument>,
    uri: &str,
    insert_at: crate::coords::ProtocolPosition,
    replace_end: Option<crate::coords::ProtocolPosition>,
    text: &str,
    encoding: ProtocolEncoding,
) -> Result<i64> {
    let document = opened
        .get(uri)
        .with_context(|| format!("the edited document {uri} is not open"))?;
    let version = document.version + 1;
    let index = LineIndex::new(&document.text);
    let start = index.byte_offset_at(insert_at, encoding)?;
    let end = index.byte_offset_at(replace_end.unwrap_or(insert_at), encoding)?;
    if start > end {
        bail!("the planned edit starts after it ends");
    }
    let mut updated_text = document.text.clone();
    updated_text.replace_range(start..end, text);
    let content_sha256 = sha256_bytes(updated_text.as_bytes());
    driver
        .notify(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri, "version": version },
                "contentChanges": [{
                    "range": {
                        "start": { "line": insert_at.line, "character": insert_at.character },
                        "end": {
                            "line": replace_end.unwrap_or(insert_at).line,
                            "character": replace_end.unwrap_or(insert_at).character,
                        },
                    },
                    "text": text,
                }],
            }),
        )
        .map_err(anyhow::Error::msg)?;
    if let Some(document) = opened.get_mut(uri) {
        document.version = version;
        document.text = updated_text;
        document.content_sha256 = content_sha256;
    }
    Ok(version)
}

fn restore_document(
    driver: &mut Driver,
    opened: &mut HashMap<String, OpenDocument>,
    uri: &str,
    text: &str,
) -> Result<()> {
    let version = opened.get(uri).map_or(1, |document| document.version) + 1;
    driver
        .notify(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri, "version": version },
                "contentChanges": [{ "text": text }],
            }),
        )
        .map_err(anyhow::Error::msg)?;
    if let Some(document) = opened.get_mut(uri) {
        document.version = version;
        document.text = text.to_owned();
        document.content_sha256 = sha256_bytes(text.as_bytes());
    }
    Ok(())
}

/// What a code action needs from its diagnostic preface.
#[derive(Debug, Clone)]
struct DiagnosticFetch {
    /// `completed`, `error`, `timeout` or `cancelled`.
    status: String,
    /// Request count, including retries after a stale diagnostic answer.
    attempts: u64,
    /// The report was fetched for this action rather than reused.
    fetch: &'static str,
    items: Vec<Value>,
    result_id: Option<String>,
    request_id: Option<Value>,
    duration_ms: Option<f64>,
    error: Option<WireError>,
    /// Whether a request-budget reservation stopped the case before its action.
    budget_stopped: bool,
}

const MAX_DIAGNOSTIC_PREFACE_ATTEMPTS: u64 = 3;

struct DiagnosticFetchInput<'a> {
    uri: &'a str,
    request_budget: Option<u64>,
    max_response_bytes: u64,
}

/// Fetch the diagnostics a code-action context uses.
///
/// A diagnostic answer can be refused with LSP `ContentModified` while the
/// first project build publishes. Retrying is bounded and carries no guessed
/// context. Every code action fetches its own report because the protocol has
/// no acknowledgement that ties an earlier response to a later refresh.
fn fetch_diagnostics(
    driver: &mut Driver,
    requests_used: &mut u64,
    input: DiagnosticFetchInput<'_>,
) -> DiagnosticFetch {
    let DiagnosticFetchInput {
        uri,
        request_budget,
        max_response_bytes,
    } = input;
    let mut attempts = 0u64;
    let outcome = loop {
        if !diagnostic_budget_allows_attempt(request_budget, *requests_used) {
            return diagnostic_budget_stop(
                attempts,
                request_budget.expect("a stopped fetch has a finite budget"),
                *requests_used,
            );
        }
        let outcome = driver.request("textDocument/diagnostic", methods::diagnostic_params(uri));
        if !matches!(outcome.kind, CallKind::NotSent { .. }) {
            attempts += 1;
            *requests_used += 1;
        }
        if is_retryable_diagnostic_preface(&outcome.kind)
            && attempts < MAX_DIAGNOSTIC_PREFACE_ATTEMPTS
        {
            if !diagnostic_budget_allows_attempt(request_budget, *requests_used) {
                return diagnostic_budget_stop(
                    attempts,
                    request_budget.expect("a stopped fetch has a finite budget"),
                    *requests_used,
                );
            }
            continue;
        }
        break outcome;
    };
    // The supporting request obeys the same response budget as a planned case:
    // An oversized diagnostic report is an error, never silently truncated.
    if outcome.response_bytes > max_response_bytes
        && matches!(outcome.kind, CallKind::Result { .. })
    {
        let fetch = DiagnosticFetch {
            status: "error".to_owned(),
            attempts,
            fetch: "fetched",
            items: Vec::new(),
            result_id: None,
            request_id: Some(outcome.request_id.clone()),
            duration_ms: Some(outcome.duration_ms),
            error: Some(WireError {
                code: None,
                message: format!(
                    "the diagnostic preface response is {} bytes, above --max-response-bytes {}; it was not truncated",
                    outcome.response_bytes, max_response_bytes
                ),
                data: None,
                source: "budget".to_owned(),
            }),
            budget_stopped: false,
        };
        return fetch;
    }
    match &outcome.kind {
        CallKind::Result { result, .. } => {
            let (items, result_id) = diagnostic_items(result);
            DiagnosticFetch {
                status: "completed".to_owned(),
                attempts,
                fetch: "fetched",
                items,
                result_id,
                request_id: Some(outcome.request_id.clone()),
                duration_ms: Some(outcome.duration_ms),
                error: None,
                budget_stopped: false,
            }
        }
        CallKind::Error { error, .. } => DiagnosticFetch {
            status: "error".to_owned(),
            attempts,
            fetch: "fetched",
            items: Vec::new(),
            result_id: None,
            request_id: Some(outcome.request_id.clone()),
            duration_ms: Some(outcome.duration_ms),
            error: Some(error.clone()),
            budget_stopped: false,
        },
        CallKind::Cancelled { error } => DiagnosticFetch {
            status: "cancelled".to_owned(),
            attempts,
            fetch: "fetched",
            items: Vec::new(),
            result_id: None,
            request_id: Some(outcome.request_id.clone()),
            duration_ms: Some(outcome.duration_ms),
            error: error.clone(),
            budget_stopped: false,
        },
        CallKind::Timeout { reason } => DiagnosticFetch {
            status: "timeout".to_owned(),
            attempts,
            fetch: "fetched",
            items: Vec::new(),
            result_id: None,
            request_id: Some(outcome.request_id.clone()),
            duration_ms: Some(outcome.duration_ms),
            error: Some(WireError {
                code: None,
                message: reason.clone(),
                data: None,
                source: "timeout".to_owned(),
            }),
            budget_stopped: false,
        },
        CallKind::Crashed { reason, exit_code } => DiagnosticFetch {
            status: "error".to_owned(),
            attempts,
            fetch: "fetched",
            items: Vec::new(),
            result_id: None,
            request_id: Some(outcome.request_id.clone()),
            duration_ms: Some(outcome.duration_ms),
            error: Some(WireError {
                code: None,
                message: format!("{reason} (exit code {exit_code:?})"),
                data: None,
                source: "crash".to_owned(),
            }),
            budget_stopped: false,
        },
        CallKind::NotSent { reason } => DiagnosticFetch {
            status: "error".to_owned(),
            attempts,
            fetch: "fetched",
            items: Vec::new(),
            result_id: None,
            request_id: None,
            duration_ms: None,
            error: Some(WireError {
                code: None,
                message: reason.clone(),
                data: None,
                source: "driver".to_owned(),
            }),
            budget_stopped: false,
        },
    }
}

/// A diagnostic attempt is useful only when one action request remains after
/// it. The reservation applies equally to the first attempt and every retry.
fn diagnostic_budget_allows_attempt(request_budget: Option<u64>, requests_used: u64) -> bool {
    request_budget.is_none_or(|budget| budget.saturating_sub(requests_used) >= 2)
}

fn diagnostic_budget_stop(attempts: u64, budget: u64, requests_used: u64) -> DiagnosticFetch {
    DiagnosticFetch {
        status: "not_run".to_owned(),
        attempts,
        fetch: "fetched",
        items: Vec::new(),
        result_id: None,
        request_id: None,
        duration_ms: None,
        error: Some(WireError {
            code: None,
            message: format!(
                "request budget {budget} cannot reserve another diagnostic attempt and its code-action request after {requests_used} used request(s)"
            ),
            data: None,
            source: "budget".to_owned(),
        }),
        budget_stopped: true,
    }
}

fn is_retryable_diagnostic_preface(kind: &CallKind) -> bool {
    matches!(
        kind,
        CallKind::Error {
            error: WireError {
                code: Some(-32801),
                ..
            },
            ..
        }
    )
}

/// The items and optional result ID of a full document diagnostic report.
fn diagnostic_items(result: &Value) -> (Vec<Value>, Option<String>) {
    let result_id = result
        .get("resultId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let items = result
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .or_else(|| result.as_array().cloned())
        .unwrap_or_default();
    (items, result_id)
}

/// Diagnostics whose line range overlaps the code action's requested range.
fn diagnostics_for_range(items: &[Value], action_params: &Value) -> Vec<Value> {
    let Some(range) = action_params.get("range") else {
        return Vec::new();
    };
    let start_line = range
        .pointer("/start/line")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let end_line = range
        .pointer("/end/line")
        .and_then(Value::as_u64)
        .unwrap_or(start_line);
    items
        .iter()
        .filter(|item| {
            let Some(item_range) = item.get("range") else {
                return false;
            };
            let item_start = item_range
                .pointer("/start/line")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let item_end = item_range
                .pointer("/end/line")
                .and_then(Value::as_u64)
                .unwrap_or(item_start);
            item_start <= end_line && item_end >= start_line
        })
        .cloned()
        .collect()
}

/// A diagnostic item's code as a string, for a compact injected-context listing.
fn diagnostic_code(item: &Value) -> Option<String> {
    item.get("code").map(|code| match code {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    })
}

fn plain_result(
    plan: &LspPlan,
    case: &PlannedCase,
    backend: BackendKind,
    status: ResultStatus,
    session: u32,
    reason: Option<String>,
) -> ResultRecord {
    ResultRecord {
        envelope: Envelope::default(),
        run_id: plan.run_id.clone(),
        case_id: case.case_id.clone(),
        ordinal: case.ordinal,
        session,
        request_id: None,
        attempt: 1,
        method: case.method.clone(),
        granularity: case.granularity.as_str().to_owned(),
        backend: backend.as_str().to_owned(),
        status,
        file: case.file.clone(),
        document_version: None,
        content_sha256: case.content_sha256.clone(),
        source_position: case.source_position,
        source_end: case.source_end,
        protocol_position: case.protocol_position,
        encoding: Some(plan.encoding),
        params: case.params.clone(),
        result: None,
        normalized_result: None,
        normalized_result_present: false,
        normalization_version: NORMALIZATION_VERSION.to_owned(),
        empty_answer: false,
        result_present: false,
        error: None,
        duration_ms: None,
        phase: None,
        phases: None,
        compare: None,
        edit: None,
        diagnostic_preface: None,
        reason,
        response_bytes: None,
    }
}

fn write_not_run(
    results: &mut ResultOutput,
    writer: &mut JsonlWriter,
    plan: &LspPlan,
    case: &PlannedCase,
    backend: BackendKind,
    reason: &str,
    counts: &mut StatusCounts,
) -> Result<()> {
    let record = plain_result(
        plan,
        case,
        backend,
        ResultStatus::NotRun,
        0,
        Some(reason.to_owned()),
    );
    counts.not_run += 1;
    counts.total_results += 1;
    results.write(writer, &record)
}

fn add_status(counts: &mut StatusCounts, status: ResultStatus) {
    match status {
        ResultStatus::Completed => counts.completed += 1,
        ResultStatus::Error => counts.error += 1,
        ResultStatus::Timeout => counts.timeout += 1,
        ResultStatus::Cancelled => counts.cancelled += 1,
        ResultStatus::Unsupported => counts.unsupported += 1,
        ResultStatus::NotRun => counts.not_run += 1,
        ResultStatus::Excluded => counts.excluded += 1,
    }
}

fn sample_from_record(record: &ResultRecord) -> Option<Sample> {
    if record.status != ResultStatus::Completed {
        return None;
    }
    let duration_ms = record.duration_ms?;
    let phase = match record.phase.as_deref() {
        Some("cold") => Phase::Cold,
        Some("edited") => Phase::Edited,
        _ => Phase::Hot,
    };
    Some(Sample {
        case_id: record.case_id.clone(),
        ordinal: record.ordinal,
        method: record.method.clone(),
        phase,
        duration_ms,
        empty: record.status == ResultStatus::Completed && record.empty_answer,
    })
}

/// Persist session events and keep a copy for the summary.
struct VendorReady<'a> {
    writer: &'a mut JsonlWriter,
    run_id: &'a str,
    run_started: Instant,
    session: u32,
    duration_ms: f64,
}

impl VendorReady<'_> {
    fn write(self) -> Result<()> {
        self.writer.write(&Record::Session(Box::new(SessionRecord {
            envelope: Envelope::default(),
            run_id: self.run_id.to_owned(),
            server: "official".to_owned(),
            session: self.session,
            event: "vendor_ready".to_owned(),
            at_ms: self.run_started.elapsed().as_secs_f64() * 1000.0,
            duration_ms: Some(self.duration_ms),
            pid: None,
            command: None,
            exit_code: None,
            reason: Some(OFFICIAL_READY_METHOD.to_owned()),
            message: Some("vendor notification; not standard LSP".to_owned()),
        })))?;
        Ok(())
    }
}

/// Wait for the official backend's vendor readiness notification.
///
/// A timeout or early exit is returned as a failure reason; the driver is shut
/// down here so the caller only has to record the terminal `not_run` cases.
fn settle_readiness(
    driver: &mut Driver,
    writer: &mut JsonlWriter,
    run_id: &str,
    started: Instant,
    timeout_ms: u64,
    session_events: &mut Vec<driver::Event>,
) -> Result<Option<String>> {
    let session = driver.session_index();
    let ready =
        driver.wait_for_notification(OFFICIAL_READY_METHOD, Duration::from_millis(timeout_ms));
    match ready {
        Ok(duration_ms) => {
            persist_events(writer, run_id, "official", driver.events(), session_events)?;
            VendorReady {
                writer,
                run_id,
                run_started: started,
                session,
                duration_ms,
            }
            .write()?;
            Ok(None)
        }
        Err(reason) => {
            let reason = format!(
                "the official backend did not reach readiness ({OFFICIAL_READY_METHOD}) within                  {timeout_ms} ms: {reason}"
            );
            driver.shutdown();
            persist_events(writer, run_id, "official", driver.events(), session_events)?;
            Ok(Some(reason))
        }
    }
}

fn persist_events(
    writer: &mut JsonlWriter,
    run_id: &str,
    server: &str,
    events: Vec<driver::Event>,
    summary_log: &mut Vec<driver::Event>,
) -> Result<()> {
    persist_events_at(writer, run_id, server, events, summary_log, 0.0)
}

fn persist_events_at(
    writer: &mut JsonlWriter,
    run_id: &str,
    server: &str,
    events: Vec<driver::Event>,
    summary_log: &mut Vec<driver::Event>,
    offset_ms: f64,
) -> Result<()> {
    for event in events {
        summary_log.push(event.clone());
        writer.write(&Record::Session(Box::new(SessionRecord {
            envelope: Envelope::default(),
            run_id: run_id.to_owned(),
            server: server.to_owned(),
            session: event.session,
            event: event.kind,
            at_ms: event.at_ms + offset_ms,
            duration_ms: event.duration_ms,
            pid: event.pid,
            command: None,
            exit_code: event.exit_code,
            reason: event.reason,
            message: None,
        })))?;
    }
    Ok(())
}

/// Write the measured spool without starting the official server.
///
/// Used when the post-measurement inventory recheck found input drift: official
/// answers would mix two project snapshots, so every attempted case is marked
/// `reference_failed` (or left single-end) and no official process is started.
fn finalize_without_official(
    writer: &mut JsonlWriter,
    spool_path: &Path,
    finalized: &std::collections::BTreeSet<String>,
    config: &RunConfig,
    counts: &mut StatusCounts,
    official_failure: &mut Option<String>,
) -> Result<()> {
    let file = std::fs::File::open(spool_path)?;
    let reader = std::io::BufReader::new(file);
    for line in std::io::BufRead::lines(reader) {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let record: Record = serde_json::from_str(&line)?;
        let Record::Result(mut record) = record else {
            bail!("the measured spool holds a non-result record");
        };
        if finalized.contains(&record.case_id) {
            continue;
        }
        let hapx_value = if record.result_present {
            Some(record.result.clone().unwrap_or(Value::Null))
        } else {
            None
        };
        let normalized = if record.normalized_result_present {
            Some(record.normalized_result.clone().unwrap_or(Value::Null))
        } else {
            None
        };
        record.result = hapx_value;
        record.normalized_result = normalized;
        if config.mode.is_compare() && record.status.is_attempted() {
            let reason = official_failure.clone().unwrap_or_else(|| {
                "the project snapshot changed before the official replay".to_owned()
            });
            let compare = reference_failed_record(&reason, None, None);
            account_compare(counts, &compare);
            record.compare = Some(compare);
        }
        writer.write(&Record::Result(record))?;
    }
    Ok(())
}

struct MergeContext<'a> {
    writer: &'a mut JsonlWriter,
    plan: &'a LspPlan,
    config: &'a RunConfig,
    texts: &'a HashMap<String, String>,
    counts: &'a mut StatusCounts,
    official_failure: &'a mut Option<String>,
    official_events: &'a mut Vec<driver::Event>,
    run_started: Instant,
}

/// Replay the measured pass for the official server, then write final result
/// lines.
///
/// This is called only after the measured process has exited. The spool is
/// streamed line by line, so a large run does not have to hold every measured
/// answer in memory. Only attempted cases are sent to the official server;
/// unsupported/not-run records are written through unchanged.
fn merge_official(
    context: &mut MergeContext<'_>,
    spool_path: &Path,
    finalized: &std::collections::BTreeSet<String>,
) -> Result<()> {
    let mut official: Option<OfficialSession> = None;
    let file = std::fs::File::open(spool_path)
        .with_context(|| format!("cannot reopen the measured spool {}", spool_path.display()))?;
    let reader = std::io::BufReader::new(file);
    for line in std::io::BufRead::lines(reader) {
        let line = line.context("cannot read a measured spool line")?;
        if line.trim().is_empty() {
            continue;
        }
        let record: Record = serde_json::from_str(&line)
            .context("a measured spool line is not a schema JSONL record")?;
        let Record::Result(mut record) = record else {
            bail!("the measured spool holds a non-result record");
        };
        if finalized.contains(&record.case_id) {
            continue;
        }
        // The spool lost `Some(Value::Null)` to JSON; restore it from the
        // explicit presence flag before comparing or rewriting.
        let hapx_value = if record.result_present {
            Some(record.result.clone().unwrap_or(Value::Null))
        } else {
            None
        };
        if record.status.is_attempted() {
            let text = record
                .file
                .as_ref()
                .and_then(|file| context.texts.get(file))
                .map(String::as_str);
            let mut compare_context = CompareContext {
                official: &mut official,
                official_failure: context.official_failure,
                writer: context.writer,
                plan: context.plan,
                config: context.config,
                official_events: context.official_events,
                run_started: context.run_started,
            };
            let compare =
                compare_record_for(&mut compare_context, &record, hapx_value.as_ref(), text)?;
            if let Some(compare) = &compare {
                account_compare(context.counts, compare);
            }
            record.compare = compare;
        }
        record.result = hapx_value;
        if record.normalized_result_present {
            record.normalized_result =
                Some(record.normalized_result.clone().unwrap_or(Value::Null));
        }
        context.writer.write(&Record::Result(record))?;
    }
    if let Some(official) = official.as_mut() {
        official.driver.shutdown();
        persist_events_at(
            context.writer,
            &context.plan.run_id,
            "official",
            official.driver.events(),
            context.official_events,
            official.start_offset_ms,
        )?;
    }
    Ok(())
}

fn account_compare(counts: &mut StatusCounts, compare: &CompareRecord) {
    match compare.verdict.as_str() {
        "agree" => counts.agree += 1,
        "normalized_agree" => counts.normalized_agree += 1,
        "disagree" => counts.disagree += 1,
        "reference_failed" => counts.reference_failed += 1,
        _ => {}
    }
    if matches!(
        compare.verdict.as_str(),
        "agree" | "normalized_agree" | "disagree"
    ) {
        counts.compared += 1;
    }
}

struct CompareContext<'a> {
    official: &'a mut Option<OfficialSession>,
    official_failure: &'a mut Option<String>,
    writer: &'a mut JsonlWriter,
    plan: &'a LspPlan,
    config: &'a RunConfig,
    official_events: &'a mut Vec<driver::Event>,
    run_started: Instant,
}

/// Ask the official server the same measured question for one record.
fn compare_record_for(
    context: &mut CompareContext<'_>,
    record: &ResultRecord,
    hapx_value: Option<&Value>,
    text: Option<&str>,
) -> Result<Option<CompareRecord>> {
    if context.official_failure.is_some() {
        return Ok(Some(reference_failed_record(
            context
                .official_failure
                .as_deref()
                .unwrap_or("official server unavailable"),
            None,
            None,
        )));
    }
    if context.official.is_none() {
        let launch = context
            .config
            .toolchain
            .as_ref()
            .expect("validated that --compare has a toolchain");
        let command = ServerCommand {
            program: launch.program.clone(),
            args: launch.args.clone(),
            cwd: context
                .config
                .project
                .canonicalize()
                .unwrap_or_else(|_| context.config.project.clone()),
        };
        let options = DriverOptions::new(
            command.cwd.clone(),
            Duration::from_millis(context.config.timeout_ms),
            context.config.max_restarts,
        );
        let start_offset_ms = context.run_started.elapsed().as_secs_f64() * 1000.0;
        match Driver::open(command, options) {
            Ok((mut driver, info)) => {
                let events = driver.events();
                persist_events_at(
                    context.writer,
                    &context.plan.run_id,
                    "official",
                    events,
                    context.official_events,
                    start_offset_ms,
                )?;
                if info.encoding.source == "unknown" {
                    let reason = format!(
                        "the official server reported an unoffered position encoding {:?}",
                        info.encoding.server_value
                    );
                    *context.official_failure = Some(reason.clone());
                    return Ok(Some(reference_failed_record(&reason, None, None)));
                }
                let ready = driver.wait_for_notification(
                    OFFICIAL_READY_METHOD,
                    Duration::from_millis(context.config.official_ready_timeout_ms),
                );
                let events = driver.events();
                persist_events_at(
                    context.writer,
                    &context.plan.run_id,
                    "official",
                    events,
                    context.official_events,
                    start_offset_ms,
                )?;
                match ready {
                    Ok(duration_ms) => {
                        VendorReady {
                            writer: context.writer,
                            run_id: &context.plan.run_id,
                            run_started: context.run_started,
                            session: info.session,
                            duration_ms,
                        }
                        .write()?;
                    }
                    Err(reason) => {
                        let reason = format!(
                            "the official server did not reach readiness ({OFFICIAL_READY_METHOD}): \
                             {reason}"
                        );
                        *context.official_failure = Some(reason.clone());
                        driver.shutdown();
                        persist_events_at(
                            context.writer,
                            &context.plan.run_id,
                            "official",
                            driver.events(),
                            context.official_events,
                            start_offset_ms,
                        )?;
                        return Ok(Some(reference_failed_record(&reason, None, None)));
                    }
                }
                *context.official = Some(OfficialSession {
                    driver,
                    encoding: info.encoding.encoding,
                    opened: HashMap::new(),
                    opened_session: info.session,
                    start_offset_ms,
                });
            }
            Err(error) => {
                let reason = format!("the official server did not start: {error:#}");
                *context.official_failure = Some(reason.clone());
                return Ok(Some(reference_failed_record(&reason, None, None)));
            }
        }
    }
    let session = context.official.as_mut().expect("opened above");
    if !session.driver.is_alive() {
        match session.driver.restart() {
            Ok(info) => {
                let events = session.driver.events();
                persist_events_at(
                    context.writer,
                    &context.plan.run_id,
                    "official",
                    events,
                    context.official_events,
                    session.start_offset_ms,
                )?;
                if info.encoding.source == "unknown" {
                    let reason = format!(
                        "the restarted official session reported an unoffered position encoding {:?}",
                        info.encoding.server_value
                    );
                    *context.official_failure = Some(reason.clone());
                    return Ok(Some(reference_failed_record(&reason, None, None)));
                }
                match session.driver.wait_for_notification(
                    OFFICIAL_READY_METHOD,
                    Duration::from_millis(context.config.official_ready_timeout_ms),
                ) {
                    Ok(duration_ms) => {
                        VendorReady {
                            writer: context.writer,
                            run_id: &context.plan.run_id,
                            run_started: context.run_started,
                            session: info.session,
                            duration_ms,
                        }
                        .write()?;
                    }
                    Err(reason) => {
                        let reason = format!(
                            "the restarted official server did not reach readiness \
                             ({OFFICIAL_READY_METHOD}): {reason}"
                        );
                        *context.official_failure = Some(reason.clone());
                        session.driver.shutdown();
                        return Ok(Some(reference_failed_record(&reason, None, None)));
                    }
                }
                session.opened.clear();
                session.encoding = info.encoding.encoding;
                session.opened_session = info.session;
            }
            Err(error) => {
                let reason = format!("the official session could not restart: {error:#}");
                *context.official_failure = Some(reason.clone());
                return Ok(Some(reference_failed_record(&reason, None, None)));
            }
        }
    }
    if session.opened_session != session.driver.session_index() {
        session.opened.clear();
        session.opened_session = session.driver.session_index();
    }
    let encoding = session.encoding;
    let uri = record
        .params
        .pointer("/textDocument/uri")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let file = record.file.clone();
    if !uri.is_empty() {
        let Some(text) = text else {
            return Ok(Some(reference_failed_record(
                "the official request has no frozen source text",
                None,
                None,
            )));
        };
        let language_id = file.as_deref().map_or("plaintext", language_id);
        if let Err(error) = ensure_open(
            &mut session.driver,
            &mut session.opened,
            &uri,
            text,
            language_id,
        ) {
            return Ok(Some(reference_failed_record(
                &format!("the official didOpen failed: {error:#}"),
                None,
                None,
            )));
        }
    }
    if let Some(edit) = &record.edit {
        let Some(text) = text else {
            return Ok(Some(reference_failed_record(
                "the official edit has no frozen source text",
                None,
                None,
            )));
        };
        let position = match LineIndex::new(text).resolve(edit.insert_at, encoding) {
            Ok(resolved) => resolved.protocol,
            Err(error) => {
                return Ok(Some(reference_failed_record(
                    &format!("the official edit position is invalid: {error:#}"),
                    None,
                    None,
                )));
            }
        };
        let replace_end = match &edit.replace_end {
            Some(end) => match LineIndex::new(text).resolve(*end, encoding) {
                Ok(resolved) => Some(resolved.protocol),
                Err(error) => {
                    return Ok(Some(reference_failed_record(
                        &format!("the official edit end position is invalid: {error:#}"),
                        None,
                        None,
                    )));
                }
            },
            None => None,
        };
        if let Err(error) = apply_edit(
            &mut session.driver,
            &mut session.opened,
            &uri,
            position,
            replace_end,
            &edit.text,
            encoding,
        ) {
            return Ok(Some(reference_failed_record(
                &format!("the official didChange failed: {error:#}"),
                None,
                None,
            )));
        }
    }
    if record.granularity == "range" && record.source_end.is_none() {
        return Ok(Some(reference_failed_record(
            "the range record has no sourceEnd (it predates the sourceEnd field);              the remaining cases continue",
            None,
            None,
        )));
    }
    let params = match text {
        Some(text) => official_params(record, text, encoding)?,
        None => record.params.clone(),
    };
    let outcome = session.driver.request(&record.method, params);
    let events = session.driver.events();
    persist_events_at(
        context.writer,
        &context.plan.run_id,
        "official",
        events,
        context.official_events,
        session.start_offset_ms,
    )?;
    if record.edit.is_some()
        && let Some(text) = text
        && let Err(error) = restore_document(&mut session.driver, &mut session.opened, &uri, text)
    {
        let reason = format!("the official document could not be restored: {error:#}");
        *context.official_failure = Some(reason.clone());
        return Ok(Some(reference_failed_record(&reason, None, None)));
    }
    Ok(Some(compare_record(
        &record.method,
        record.status,
        hapx_value,
        &outcome,
        encoding,
        context.config.max_response_bytes,
    )))
}

fn official_params(record: &ResultRecord, text: &str, encoding: ProtocolEncoding) -> Result<Value> {
    let mut params = record.params.clone();
    let Some(source) = record.source_position else {
        return Ok(params);
    };
    let index = LineIndex::new(text);
    let object = params
        .as_object_mut()
        .context("a position/range request has object params")?;
    match record.granularity.as_str() {
        "position" => {
            let position = index.resolve(source, encoding)?.protocol;
            object.insert(
                "position".to_owned(),
                json!({ "line": position.line, "character": position.character }),
            );
        }
        "range" => {
            let Some(end_source) = record.source_end else {
                bail!("a range record has no source end");
            };
            let start = index.resolve(source, encoding)?.protocol;
            let end = index.resolve(end_source, encoding)?.protocol;
            object.remove("position");
            object.insert(
                "range".to_owned(),
                json!({
                    "start": { "line": start.line, "character": start.character },
                    "end": { "line": end.line, "character": end.character },
                }),
            );
        }
        _ => {}
    }
    Ok(params)
}

fn compare_record(
    method: &str,
    hapx_status: ResultStatus,
    hapx_value: Option<&Value>,
    outcome: &driver::CallOutcome,
    official_encoding: ProtocolEncoding,
    max_response_bytes: u64,
) -> CompareRecord {
    let (official_result, official_error, status, duration) = match &outcome.kind {
        CallKind::Result { result, .. } if outcome.response_bytes <= max_response_bytes => (
            Some(result.clone()),
            None,
            "compared",
            Some(outcome.duration_ms),
        ),
        CallKind::Result { .. } => (
            None,
            Some(WireError {
                code: None,
                message: format!(
                    "the official response is {} bytes, above --max-response-bytes {max_response_bytes}",
                    outcome.response_bytes
                ),
                data: None,
                source: "budget".to_owned(),
            }),
            "official_failed",
            Some(outcome.duration_ms),
        ),
        CallKind::Error { error, .. } => (
            None,
            Some(error.clone()),
            "official_failed",
            Some(outcome.duration_ms),
        ),
        CallKind::Cancelled { error } => (
            None,
            error.clone(),
            "official_failed",
            Some(outcome.duration_ms),
        ),
        CallKind::Timeout { reason } => (
            None,
            Some(WireError {
                code: None,
                message: reason.clone(),
                data: None,
                source: "timeout".to_owned(),
            }),
            "official_timeout",
            Some(outcome.duration_ms),
        ),
        CallKind::Crashed { reason, exit_code } => (
            None,
            Some(WireError {
                code: None,
                message: format!("{reason} (exit code {exit_code:?})"),
                data: None,
                source: "crash".to_owned(),
            }),
            "official_failed",
            Some(outcome.duration_ms),
        ),
        CallKind::NotSent { reason } => (
            None,
            Some(WireError {
                code: None,
                message: reason.clone(),
                data: None,
                source: "driver".to_owned(),
            }),
            "official_not_run",
            None,
        ),
    };
    let official_result_present = official_result.is_some();
    let hapx_normalized = hapx_value.map(|value| crate::answers::normalize(method, value));
    let official_normalized = official_result
        .as_ref()
        .map(|value| crate::answers::normalize(method, value));
    let official_result_for_compare = official_result.clone();
    let comparison = match (&official_result_for_compare, hapx_value) {
        (Some(official), Some(hapx)) => Some(crate::diff::compare(method, hapx, official)),
        _ => None,
    };
    if official_result.is_none() {
        // The official server did not produce a usable answer (error, timeout,
        // crash, budget). That is a reference failure, never agreement and not
        // a measured "inconclusive" result.
        return CompareRecord {
            status: status.to_owned(),
            official_result,
            hapx_normalized,
            hapx_normalized_present: hapx_value.is_some(),
            official_normalized,
            official_normalized_present: official_result_present,
            official_result_present,
            official_error,
            official_duration_ms: duration,
            official_encoding: Some(official_encoding.as_str().to_owned()),
            raw_equal: None,
            normalized_equal: None,
            verdict: "reference_failed".to_owned(),
            normalization_version: NORMALIZATION_VERSION.to_owned(),
            divergences: comparison.map_or_else(Vec::new, |comparison| comparison.divergences),
        };
    }
    if hapx_status != ResultStatus::Completed {
        return CompareRecord {
            status: status.to_owned(),
            official_result,
            hapx_normalized,
            hapx_normalized_present: hapx_value.is_some(),
            official_normalized,
            official_normalized_present: official_result_present,
            official_result_present,
            official_error,
            official_duration_ms: duration,
            official_encoding: Some(official_encoding.as_str().to_owned()),
            raw_equal: None,
            normalized_equal: None,
            verdict: "inconclusive".to_owned(),
            normalization_version: NORMALIZATION_VERSION.to_owned(),
            divergences: comparison.map_or_else(Vec::new, |comparison| comparison.divergences),
        };
    }
    let comparison = comparison.expect("a completed result on both sides compares");
    CompareRecord {
        status: status.to_owned(),
        official_result,
        hapx_normalized,
        hapx_normalized_present: hapx_value.is_some(),
        official_normalized,
        official_normalized_present: official_result_present,
        official_result_present,
        official_error,
        official_duration_ms: duration,
        official_encoding: Some(official_encoding.as_str().to_owned()),
        raw_equal: Some(comparison.raw_equal),
        normalized_equal: Some(comparison.normalized_equal),
        verdict: comparison.verdict,
        normalization_version: NORMALIZATION_VERSION.to_owned(),
        divergences: comparison.divergences,
    }
}

fn reference_failed_record(
    reason: &str,
    official_duration_ms: Option<f64>,
    official_encoding: Option<ProtocolEncoding>,
) -> CompareRecord {
    CompareRecord {
        status: "official_failed".to_owned(),
        official_result: None,
        hapx_normalized: None,
        hapx_normalized_present: false,
        official_normalized: None,
        official_normalized_present: false,
        official_result_present: false,
        official_error: Some(WireError {
            code: None,
            message: reason.to_owned(),
            data: None,
            source: "official".to_owned(),
        }),
        official_duration_ms,
        official_encoding: official_encoding.map(|encoding| encoding.as_str().to_owned()),
        raw_equal: None,
        normalized_equal: None,
        verdict: "reference_failed".to_owned(),
        normalization_version: NORMALIZATION_VERSION.to_owned(),
        divergences: Vec::new(),
    }
}

struct SummaryInput<'a> {
    config: &'a RunConfig,
    plan: &'a LspPlan,
    backend: BackendKind,
    counts: StatusCounts,
    samples: &'a [Sample],
    driver_ms: f64,
    protocol_ms: f64,
    requests_used: u64,
    diagnostic_preface_requests: u64,
    shard_expected: u64,
    files_excluded_by_budget: u64,
    budget_stopped: Option<String>,
    input_changed: bool,
    inventory_recheck_ms: Option<f64>,
    fatal: Option<String>,
    resume: ResumeRecord,
    official_failure: Option<String>,
    traffic: Traffic,
    started: Instant,
    writer_lines: u64,
    notes: Vec<String>,
    session_summary: SessionSummary,
    official_sessions: Option<SessionSummary>,
}

fn build_summary(input: SummaryInput<'_>) -> SummaryRecord {
    let SummaryInput {
        config,
        plan,
        backend,
        counts,
        samples,
        driver_ms,
        protocol_ms,
        requests_used,
        diagnostic_preface_requests,
        shard_expected,
        files_excluded_by_budget,
        budget_stopped,
        input_changed,
        inventory_recheck_ms,
        fatal,
        resume,
        official_failure,
        traffic,
        started,
        writer_lines,
        mut notes,
        session_summary,
        official_sessions,
    } = input;
    let thresholds = jsonl::Thresholds::default();
    let performance = performance::report(samples, &session_summary, &thresholds);
    let mut latency: LatencyVerdict =
        performance::verdict(samples, &thresholds, driver_ms, protocol_ms);
    // The top-level latency verdict is the ready-interaction judgment, not a
    // judgement over every sample: a slow references run must not fail the
    // ordinary interaction budget.
    latency.status = performance.budgets.ready_interaction.status.clone();
    latency.detail = format!(
        "readyInteraction: {}",
        performance.budgets.ready_interaction.detail
    );
    let attempted = counts.completed + counts.error + counts.timeout + counts.cancelled;
    let coverage = if shard_expected == 0 {
        Verdict::new("not_evaluated", "the plan has no case in this shard")
    } else if counts.unsupported > 0 || counts.not_run > 0 || budget_stopped.is_some() {
        Verdict::new(
            "partial",
            format!(
                "{attempted} of {shard_expected} planned case(s) reached a terminal status; \
                 {} unsupported and {} not run",
                counts.unsupported, counts.not_run
            ),
        )
    } else if attempted < shard_expected {
        Verdict::new(
            "partial",
            format!("{attempted} of {shard_expected} planned case(s) reached a terminal status"),
        )
    } else {
        Verdict::new(
            "passed",
            format!("all {shard_expected} planned case(s) reached a terminal status"),
        )
    };
    let correctness = if !config.mode.is_compare() {
        Verdict::new(
            "not_evaluated",
            "single-end run: no official answer was requested, so no oracle exists",
        )
    } else if let Some(reason) = &official_failure {
        Verdict::new("failed", format!("the official server failed: {reason}"))
    } else if counts.reference_failed > 0 {
        Verdict::new(
            "failed",
            format!(
                "{} case(s) had no valid official reference; a reference failure is not agreement",
                counts.reference_failed
            ),
        )
    } else if counts.disagree > 0 {
        Verdict::new(
            "failed",
            format!("{} case(s) disagree after normalization", counts.disagree),
        )
    } else if counts.compared == 0 {
        Verdict::new(
            "not_evaluated",
            "no case had two completed answers to compare",
        )
    } else {
        Verdict::new(
            "passed",
            format!(
                "{} compared case(s): {} raw agree, {} normalized agree, 0 disagree",
                counts.compared, counts.agree, counts.normalized_agree
            ),
        )
    };
    let status = if fatal.is_some()
        || input_changed
        || counts.error > 0
        || counts.timeout > 0
        || (config.mode.is_compare()
            && (counts.disagree > 0 || counts.reference_failed > 0 || official_failure.is_some()))
    {
        // A server error or a timeout means the case did not produce a
        // trustworthy answer; the run failed even if every case was attempted.
        "failed"
    } else if budget_stopped.is_some()
        || counts.cancelled > 0
        || counts.not_run > 0
        || counts.unsupported > 0
        || counts.excluded > 0
        || session_summary.crashes > 0
    {
        "partial"
    } else if shard_expected == 0 {
        "not_evaluated"
    } else if config.shard.count > 1 {
        "partial"
    } else {
        "complete"
    };
    if let Some(reason) = &fatal {
        notes.push(format!("fatal: {reason}"));
    }
    if let Some(reason) = &budget_stopped {
        notes.push(format!("budget stopped the run: {reason}"));
    }
    if files_excluded_by_budget > 0 {
        notes.push(format!(
            "--budget-files excluded {files_excluded_by_budget} selected file(s); the count is              in budget.filesExcluded and run.project.excluded"
        ));
    }
    if input_changed {
        notes.push("input_changed: a frozen file's bytes changed during the run".to_owned());
    }
    if !traffic.notifications.is_empty() {
        notes.push(format!(
            "absorbed {} notification kind(s): {}",
            traffic.notifications.len(),
            traffic
                .notifications
                .iter()
                .map(|(method, count)| format!("{method} x{count}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !traffic.server_requests.is_empty() {
        notes.push(format!(
            "answered {} server-request kind(s): {}",
            traffic.server_requests.len(),
            traffic
                .server_requests
                .iter()
                .map(|(method, count)| format!("{method} x{count}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if traffic.late_responses > 0 {
        notes.push(format!(
            "{} late response(s) were attributed to no case",
            traffic.late_responses
        ));
    }
    if config.shard.count > 1 {
        notes.push(format!(
            "shard {}/{} is partial by construction; reassemble shards by runId and shard",
            config.shard.index, config.shard.count
        ));
    }
    SummaryRecord {
        envelope: Envelope::default(),
        run_id: plan.run_id.clone(),
        status: status.to_owned(),
        mode: config.mode.as_str().to_owned(),
        backend: backend.as_str().to_owned(),
        denominators: plan.denominators.clone(),
        counts,
        correctness,
        coverage,
        latency,
        performance,
        sessions: session_summary,
        official_sessions,
        budget: BudgetConsumption {
            stopped: budget_stopped.is_some(),
            reason: budget_stopped,
            requests_used,
            files_selected: plan.denominators.files,
            files_excluded: files_excluded_by_budget,
        },
        diagnostic_preface_requests,
        input_changed,
        inventory_recheck_ms,
        resume,
        shard: config.shard,
        output: OutputRecord {
            mode: if config.output.is_some() {
                "file"
            } else {
                "stdout"
            }
            .to_owned(),
            path: config.output.clone(),
            lines_written: writer_lines + 1,
        },
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        notes,
    }
}

fn session_summary(events: &[driver::Event]) -> SessionSummary {
    let count = events.iter().map(|event| event.session).max().unwrap_or(0);
    let restarts = events
        .iter()
        .filter(|event| event.kind == "restart")
        .count() as u32;
    let spawn_ms = events
        .iter()
        .filter(|event| event.kind == "spawn")
        .filter_map(|event| event.duration_ms)
        .sum();
    let initialize_ms = events
        .iter()
        .filter(|event| event.kind == "initialize")
        .filter_map(|event| event.duration_ms)
        .sum();
    let first_usable_ms = events
        .iter()
        .find(|event| event.kind == "first_usable")
        .and_then(|event| event.duration_ms);
    let ready = events
        .iter()
        .rev()
        .find(|event| event.kind == "ready")
        .and_then(|event| event.reason.clone())
        .map_or_else(
            || Verdict::new("unavailable", "no session reached initialize"),
            |reason| Verdict::new("unavailable", reason),
        );
    let clean_exits = events
        .iter()
        .filter(|event| event.kind == "exit" && event.exit_code == Some(0))
        .count() as u32;
    let crashes = events.iter().filter(|event| event.kind == "crash").count() as u32;
    let timeouts = events
        .iter()
        .filter(|event| event.kind == "timeout")
        .count() as u32;
    SessionSummary {
        count,
        restarts,
        spawn_ms,
        initialize_ms,
        first_usable_ms,
        ready,
        clean_exits,
        crashes,
        timeouts,
    }
}

fn failure_summary(
    config: &RunConfig,
    plan: &LspPlan,
    backend: BackendKind,
    writer: &mut JsonlWriter,
    started: Instant,
    reason: String,
    resume: ResumeRecord,
) -> Result<SummaryRecord> {
    let summary = SummaryRecord {
        envelope: Envelope::default(),
        run_id: plan.run_id.clone(),
        status: "failed".to_owned(),
        mode: config.mode.as_str().to_owned(),
        backend: backend.as_str().to_owned(),
        denominators: plan.denominators.clone(),
        counts: StatusCounts::default(),
        correctness: Verdict::new("failed", reason.clone()),
        coverage: Verdict::new("failed", "the session never started"),
        performance: performance::empty_report(),
        latency: LatencyVerdict {
            status: "not_evaluated".to_owned(),
            samples: 0,
            empty_samples: 0,
            overall: empty_latency(),
            per_method: BTreeMap::new(),
            by_phase: BTreeMap::new(),
            driver_ms: 0.0,
            protocol_ms: 0.0,
            thresholds: jsonl::Thresholds::default(),
            compute: Verdict::new("inconclusive", "no server session ran"),
            detail: reason.clone(),
        },
        sessions: SessionSummary {
            ready: Verdict::new("unavailable", reason.clone()),
            ..SessionSummary::default()
        },
        official_sessions: None,
        budget: BudgetConsumption {
            stopped: false,
            reason: None,
            requests_used: 0,
            files_selected: plan.denominators.files,
            files_excluded: 0,
        },
        diagnostic_preface_requests: 0,
        input_changed: false,
        inventory_recheck_ms: None,
        resume,
        shard: config.shard,
        output: OutputRecord {
            mode: if config.output.is_some() {
                "file"
            } else {
                "stdout"
            }
            .to_owned(),
            path: config.output.clone(),
            lines_written: writer.lines_written() + 1,
        },
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        notes: vec![reason],
    };
    writer.write(&Record::Summary(Box::new(summary.clone())))?;
    Ok(summary)
}

fn empty_latency() -> jsonl::LatencyRecord {
    jsonl::LatencyRecord {
        count: 0,
        p50_ms: None,
        p95_ms: None,
        p99_ms: None,
        max_ms: None,
        top_n: Vec::new(),
        over_threshold: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        coords::SourcePosition,
        inventory::{Inventory, Selection},
        methods::parse_method,
        plan::PlanConfig,
    };

    fn fixture(files: &[(&str, &str)]) -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        for (relative, contents) in files {
            let path = directory.path().join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, contents).unwrap();
        }
        directory
    }

    #[test]
    fn validation_rejects_ambiguous_at_edit_shard_resume_and_official_without_toolchain() {
        let mut config = RunConfig::new(PathBuf::from("/tmp/does-not-matter"));
        config.project = PathBuf::from("/");
        config.at = vec![SourcePosition::new(1, 1)];
        assert!(
            expand_at_points(&mut config)
                .unwrap_err()
                .to_string()
                .contains("exactly one --file")
        );
        config.files = vec![PathBuf::from("a.ets")];
        expand_at_points(&mut config).unwrap();
        assert_eq!(config.points.len(), 1);
        assert_eq!(config.points[0].file, PathBuf::from("a.ets"));
        config.resume = true;
        assert!(
            validate(&config)
                .unwrap_err()
                .to_string()
                .contains("--output")
        );
        config.resume = false;
        config.shard = ShardRecord { index: 0, count: 2 };
        assert!(
            validate(&config)
                .unwrap_err()
                .to_string()
                .contains("--shard")
        );
        config.shard = ShardRecord { index: 1, count: 2 };
        config.mode = RunMode::Official;
        assert!(
            validate(&config)
                .unwrap_err()
                .to_string()
                .contains("toolchain")
        );
        config.mode = RunMode::Native;
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn method_deduplication_keeps_first_occurrences_and_order() {
        let mut methods = vec![
            parse_method("textDocument/hover").unwrap(),
            parse_method("textDocument/hover").unwrap(),
            parse_method("textDocument/definition").unwrap(),
        ];
        dedupe_methods(&mut methods);
        let names: Vec<&str> = methods
            .iter()
            .map(|method| method.method.as_str())
            .collect();
        assert_eq!(names, ["textDocument/hover", "textDocument/definition"]);
    }

    #[test]
    fn coverage_partial_is_explicit_but_errors_are_terminal_results() {
        let directory = fixture(&[("a.ets", "let a = 1;\n")]);
        let inventory = Inventory::discover(directory.path()).unwrap();
        let selection =
            Selection::build(&inventory, &[], &[], &[PathBuf::from("a.ets")], None).unwrap();
        let plan = plan::build(
            &inventory,
            &selection,
            &PlanConfig {
                edit_plan: EditPlanMode::None,
                methods: methods::defaults(),
                points: vec![crate::coords::SourcePoint::new(
                    "a.ets",
                    SourcePosition::new(1, 1),
                )],
                encoding: ProtocolEncoding::Utf16,
                seed: 0,
                manifest: None,
                code_action_context: CodeActionContextMode::Empty,
            },
        )
        .unwrap();
        let config = RunConfig::new(directory.path().to_path_buf());
        let counts = StatusCounts {
            completed: plan.denominators.total_cases,
            total_results: plan.denominators.total_cases,
            ..StatusCounts::default()
        };
        let summary = build_summary(SummaryInput {
            config: &config,
            plan: &plan,
            backend: BackendKind::Native,
            counts,
            samples: &[],
            driver_ms: 0.0,
            protocol_ms: 0.0,
            requests_used: plan.denominators.total_cases,
            diagnostic_preface_requests: 0,
            shard_expected: plan.denominators.total_cases,
            files_excluded_by_budget: 0,
            budget_stopped: None,
            input_changed: false,
            inventory_recheck_ms: None,
            fatal: None,
            resume: ResumeRecord::default(),
            official_failure: None,
            traffic: Traffic::default(),
            started: Instant::now(),
            writer_lines: 0,
            notes: Vec::new(),
            session_summary: SessionSummary::default(),
            official_sessions: None,
        });
        assert_eq!(summary.status, "complete");
        assert_eq!(summary.correctness.status, "not_evaluated");
        assert_eq!(summary.coverage.status, "passed");
        assert_eq!(summary.latency.status, "inconclusive");
    }
}
