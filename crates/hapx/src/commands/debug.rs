// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! `hapx debug`: debug-build-only developer entry points.
//!
//! This module is compiled only when `debug_assertions` is on. It owns no
//! analysis: every LSP answer comes from `hapx-debug`, which starts an
//! independent child process and speaks standard LSP. The command is a thin
//! adapter — clap types, toolchain facts from the existing owner, and the call
//! into the debug crate.

use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Subcommand, ValueEnum};
use hapx_debug::{
    RunConfig, RunMode, ToolchainLaunch,
    analysis::{self, AnalysisOptions},
    coords::{SourcePoint, SourcePosition, parse_source_point, parse_source_position},
    identity::{IdeIdentity, ProfileArgument as DebugProfile},
    jsonl::{ShardRecord, ToolchainRecord},
    machine::{MachineProfile, ReferenceMachineInput},
    methods::parse_method,
    plan::{CodeActionContextMode as DebugCodeActionContext, EditPlanMode as DebugEditPlan},
    run::{DEFAULT_MAX_RESPONSE_BYTES, LegacyFlags, NATIVE_SERVER_ARGS},
};

use crate::{context::Context, output::UsageError};

pub fn handle(args: DebugArgs, context: &Context) -> Result<()> {
    if context.verbose {
        eprintln!("hapx-debug build marker: {}", hapx_debug::BUILD_MARKER);
    }
    match args.command {
        DebugCommand::Lsp(args) => lsp(args, context),
        DebugCommand::Plan(args) => plan(args),
        DebugCommand::Analyze(args) => analyze(args),
    }
}

/// Re-type `hapx-debug`'s invocation errors as the CLI usage error, so
/// `main_entry` exits with `EXIT_USAGE` for a bad plan input instead of the
/// runtime-failure code. `debug plan` and `debug lsp` share this mapping: a
/// pre-flight rejected for bad input must not look like a failed run.
fn usage_from_debug(error: anyhow::Error) -> anyhow::Error {
    match error.downcast_ref::<hapx_debug::UsageError>() {
        Some(usage) => UsageError(usage.to_string()).into(),
        None => error,
    }
}

#[derive(Args, Debug)]
pub struct DebugArgs {
    #[command(subcommand)]
    pub command: DebugCommand,
}

#[derive(Subcommand, Debug)]
pub enum DebugCommand {
    /// Record black-box LSP answers from a hapx language server as JSONL
    Lsp(LspDebugArgs),
    /// Build the frozen plan and print its denominator and IDs without starting
    /// a language server
    Plan(PlanDebugArgs),
    /// Analyze a JSONL report, or compare the stable case IDs of two reports
    Analyze(AnalyzeDebugArgs),
}

#[derive(Args, Debug)]
#[command(after_help = "\
Migration (): --scan, --include and --exclude were removed. Position and range methods now \
run only at explicit coordinates: use --file FILE --at LINE:COL (a single file, repeatable \
coordinates), --point FILE:LINE:COL (repeatable, one file per point), or --point-file PATH to \
replay a frozen coordinate manifest. Document methods run once per explicit target and workspace \
methods once per selected method; neither needs coordinates. --compare is kept as a value-less \
alias for --mode compare.")]
pub struct LspDebugArgs {
    /// HarmonyOS project root to measure. The project is frozen before the first request
    #[arg(long, value_name = "PATH", value_hint = clap::ValueHint::DirPath)]
    pub project: PathBuf,

    /// Explicit request-target file; repeatable. Contributes document cases and binds --at coordinates
    #[arg(long = "file", value_name = "FILE")]
    pub files: Vec<PathBuf>,

    /// Explicit coordinate bound to a file, as FILE:LINE:COL; repeatable and may name several files
    #[arg(long = "point", value_name = "FILE:LINE:COL", value_parser = parse_point)]
    pub points: Vec<SourcePoint>,

    /// Coordinate for the single --file, as 1-based LINE:COL where COL counts Unicode scalars; repeatable
    #[arg(long = "at", value_name = "LINE:COL", value_parser = parse_at, requires = "files")]
    pub at: Vec<SourcePosition>,

    /// Replay this JSON coordinate manifest instead of thousands of --point arguments; the format is the old positions.json (project-relative file -> [{line, column}], 1-based)
    #[arg(long = "point-file", visible_alias = "manifest", value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
    pub point_file: Option<PathBuf>,

    /// Extra native-server argument; repeatable. Allow-listed: --experimental, --persistent-index. The final command line is recorded in the run header
    #[arg(long = "server-arg", value_name = "ARG", allow_hyphen_values = true, value_parser = parse_server_arg)]
    pub server_args: Vec<String>,

    /// Private reference-machine profile to verify and record
    #[arg(long = "reference-profile", value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
    pub reference_profile: Option<PathBuf>,

    /// Where codeAction's context.diagnostics comes from: empty (the historical frozen empty context) or diagnostic (fetch textDocument/diagnostic for the same file first)
    #[arg(long = "code-action-context", value_enum, default_value_t = CodeActionContextArg::Empty)]
    pub code_action_context: CodeActionContextArg,

    /// Protocol method to run; repeatable. Append ?key=value for allow-listed parameters (for example textDocument/references?includeDeclaration=false). Unknown methods are recorded as unsupported
    #[arg(long = "method", value_name = "METHOD")]
    pub methods: Vec<String>,

    /// Deterministic document overlay before completion requests: none (default) or prefix (insert a fixed prefix at the explicit coordinate). prefix requires exactly one --file and one coordinate
    #[arg(long = "edit-plan", value_enum, default_value_t = EditPlanArg::None)]
    pub edit_plan: EditPlanArg,

    /// Backend to start: native (hapx only), official (toolchain only) or compare (native, then official)
    #[arg(long, value_enum, default_value_t = ModeArg::Native)]
    pub mode: ModeArg,

    /// Kept as a value-less alias for --mode compare; does not start the official server otherwise
    #[arg(long, conflicts_with = "mode")]
    pub compare: bool,

    /// Removed project-scan mode; kept only to report the migration error before a service starts
    #[arg(long, hide = true, value_name = "MODE")]
    pub scan: Option<String>,

    /// Removed glob selection; kept only to report the migration error before a service starts
    #[arg(long, hide = true, value_name = "GLOB")]
    pub include: Vec<String>,

    /// Removed glob selection; kept only to report the migration error before a service starts
    #[arg(long, hide = true, value_name = "GLOB")]
    pub exclude: Vec<String>,

    /// Write the JSONL report to this file; without it the report streams to stdout. Diagnostics stay on stderr
    #[arg(long, value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
    pub output: Option<PathBuf>,

    /// Binary under test for the native backend; defaults to this hapx executable
    #[arg(long, value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
    pub server: Option<PathBuf>,

    /// Profile of the binary under test: auto (infer from the path), debug or release
    #[arg(long, value_enum, default_value_t = ProfileArg::Auto)]
    pub server_profile: ProfileArg,

    /// Per-request timeout in milliseconds
    #[arg(long = "timeout-ms", value_name = "N", default_value_t = 10_000, value_parser = positive_u64)]
    pub timeout_ms: u64,

    /// Bound for the official server's vendor readiness notification (aceProject/onModuleInitFinish)
    #[arg(long = "official-ready-timeout-ms", value_name = "N", default_value_t = hapx_debug::run::DEFAULT_OFFICIAL_READY_TIMEOUT_MS, value_parser = positive_u64)]
    pub official_ready_timeout_ms: u64,

    /// Stop after this many measured requests and mark the rest not_run (the summary becomes partial)
    #[arg(long = "budget-requests", value_name = "N")]
    pub budget_requests: Option<u64>,

    /// Select at most this many files and record the rest as excluded by budget
    #[arg(long = "budget-files", value_name = "N")]
    pub budget_files: Option<u64>,

    /// Append to --output, skipping cases already completed for the same mode and plan. Refuses a different plan or schema
    #[arg(long, requires = "output")]
    pub resume: bool,

    /// Run one shard of the plan as I/N (1-based); every shard writes the same schema
    #[arg(long, value_name = "I/N", value_parser = parse_shard, default_value = "1/1")]
    pub shard: ShardRecord,

    /// Maximum response size in bytes. A larger response is recorded as an error, never truncated
    #[arg(long = "max-response-bytes", value_name = "N", default_value_t = DEFAULT_MAX_RESPONSE_BYTES, value_parser = positive_u64)]
    pub max_response_bytes: u64,

    /// Deterministic plan seed, recorded in the run header
    #[arg(long, value_name = "N", default_value_t = 0)]
    pub seed: u64,
}

/// Plan-only invocation: the same coordinate inputs as `debug lsp`, but no
/// backend is started.
#[derive(Args, Debug)]
#[command(after_help = "\
--point-file replays a hashed coordinate manifest (project-relative file -> \
[{line, column}], 1-based), the same format the evaluation recorder used. The command prints the \
plan version, caseIdVersion, runId, manifest identity, point count and exact denominators; it \
starts no server.")]
pub struct PlanDebugArgs {
    /// HarmonyOS project root whose files are frozen
    #[arg(long, value_name = "PATH", value_hint = clap::ValueHint::DirPath)]
    pub project: PathBuf,

    /// Explicit request-target file; repeatable
    #[arg(long = "file", value_name = "FILE")]
    pub files: Vec<PathBuf>,

    /// Explicit coordinate as FILE:LINE:COL; repeatable
    #[arg(long = "point", value_name = "FILE:LINE:COL", value_parser = parse_point)]
    pub points: Vec<SourcePoint>,

    /// Coordinate for the single --file, as 1-based LINE:COL; repeatable
    #[arg(long = "at", value_name = "LINE:COL", value_parser = parse_at, requires = "files")]
    pub at: Vec<SourcePosition>,

    /// Replay this JSON coordinate manifest instead of --point arguments
    #[arg(long = "point-file", visible_alias = "manifest", value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
    pub point_file: Option<PathBuf>,

    /// Protocol method to run; repeatable
    #[arg(long = "method", value_name = "METHOD")]
    pub methods: Vec<String>,

    /// Deterministic edit scenario: none, prefix or reindex
    #[arg(long = "edit-plan", value_enum, default_value_t = EditPlanArg::None)]
    pub edit_plan: EditPlanArg,

    /// Where codeAction's context.diagnostics comes from: empty or diagnostic
    #[arg(long = "code-action-context", value_enum, default_value_t = CodeActionContextArg::Empty)]
    pub code_action_context: CodeActionContextArg,

    /// Deterministic plan seed
    #[arg(long, value_name = "N", default_value_t = 0)]
    pub seed: u64,

    /// Write the plan summary JSON here; without it the summary streams to stdout
    #[arg(long, value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
    pub output: Option<PathBuf>,

    /// Write one JSON line per planned case (caseId identity) for a set comparison
    #[arg(long = "case-ids", value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
    pub case_ids: Option<PathBuf>,
}

/// Analyze a JSONL report (and optionally compare its stable case IDs with an
/// older recording).
#[derive(Args, Debug)]
pub struct AnalyzeDebugArgs {
    /// The JSONL report to analyze
    #[arg(long, value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
    pub input: PathBuf,

    /// An older recording whose caseId set must equal the input's
    #[arg(long, value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
    pub against: Option<PathBuf>,

    /// Write the analysis JSON here; without it the report streams to stdout
    #[arg(long, value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
    pub output: Option<PathBuf>,

    /// Write every case above the absolute threshold as JSONL here
    #[arg(long = "breaches", value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
    pub breaches: Option<PathBuf>,

    /// Absolute hot-interaction threshold in milliseconds
    #[arg(long = "absolute-threshold-ms", value_name = "MS", default_value_t = hapx_debug::analysis::DEFAULT_ABSOLUTE_THRESHOLD_MS)]
    pub absolute_threshold_ms: f64,

    /// Allowed hapx/official P95 factor for the relative scope
    #[arg(long = "relative-factor", value_name = "F", default_value_t = hapx_debug::analysis::DEFAULT_RELATIVE_FACTOR)]
    pub relative_factor: f64,
}

fn plan(args: PlanDebugArgs) -> Result<()> {
    let methods = parse_methods(&args.methods)?;
    let mut config = RunConfig::new(args.project);
    config.files = args.files;
    config.points = args.points;
    config.at = args.at;
    config.point_file = args.point_file;
    config.methods = methods;
    config.edit_plan = match args.edit_plan {
        EditPlanArg::None => DebugEditPlan::None,
        EditPlanArg::Prefix => DebugEditPlan::Prefix,
        EditPlanArg::Reindex => DebugEditPlan::Reindex,
    };
    config.code_action_context = match args.code_action_context {
        CodeActionContextArg::Empty => DebugCodeActionContext::Empty,
        CodeActionContextArg::Diagnostic => DebugCodeActionContext::Diagnostic,
    };
    config.seed = args.seed;
    let outcome = hapx_debug::run::plan_only(config).map_err(usage_from_debug)?;
    let text = serde_json::to_string_pretty(&outcome.report)?;
    match &args.output {
        Some(path) => std::fs::write(path, format!("{text}\n"))
            .map_err(|error| anyhow::anyhow!("cannot write {}: {error}", path.display()))?,
        None => println!("{text}"),
    }
    if let Some(path) = &args.case_ids {
        let mut text = String::new();
        for row in hapx_debug::run::case_id_rows(&outcome.plan) {
            text.push_str(&serde_json::to_string(&row)?);
            text.push('\n');
        }
        std::fs::write(path, text)
            .map_err(|error| anyhow::anyhow!("cannot write {}: {error}", path.display()))?;
    }
    Ok(())
}

fn analyze(args: AnalyzeDebugArgs) -> Result<()> {
    if args.absolute_threshold_ms <= 0.0 {
        return Err(
            UsageError("--absolute-threshold-ms must be greater than zero".to_owned()).into(),
        );
    }
    if args.relative_factor <= 0.0 {
        return Err(UsageError("--relative-factor must be greater than zero".to_owned()).into());
    }
    let mut options = AnalysisOptions::new(args.input);
    options.against = args.against;
    options.absolute_threshold_ms = args.absolute_threshold_ms;
    options.relative_factor = args.relative_factor;
    let report = analysis::analyze(&options)?;
    if let Some(path) = &args.breaches {
        let written = analysis::write_breaches(&report, path)?;
        eprintln!(
            "wrote {written} case(s) above {} ms to {}",
            report.thresholds.absolute_ms,
            path.display()
        );
    }
    let text = serde_json::to_string_pretty(&report)?;
    match &args.output {
        Some(path) => std::fs::write(path, format!("{text}\n"))
            .map_err(|error| anyhow::anyhow!("cannot write {}: {error}", path.display()))?,
        None => println!("{text}"),
    }
    Ok(())
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeArg {
    Native,
    Official,
    Compare,
}

impl From<ModeArg> for RunMode {
    fn from(mode: ModeArg) -> Self {
        match mode {
            ModeArg::Native => RunMode::Native,
            ModeArg::Official => RunMode::Official,
            ModeArg::Compare => RunMode::Compare,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy)]
pub enum EditPlanArg {
    None,
    Prefix,
    Reindex,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeActionContextArg {
    Empty,
    Diagnostic,
}

#[derive(ValueEnum, Debug, Clone, Copy)]
pub enum ProfileArg {
    Auto,
    Debug,
    Release,
}

fn lsp(args: LspDebugArgs, context: &Context) -> Result<()> {
    let LspDebugArgs {
        project,
        files,
        points,
        at,
        point_file,
        methods: raw_methods,
        edit_plan,
        code_action_context,
        server_args,
        reference_profile,
        mode: mode_arg,
        compare,
        scan,
        include,
        exclude,
        output,
        server,
        server_profile,
        timeout_ms,
        official_ready_timeout_ms,
        budget_requests,
        budget_files,
        resume,
        shard,
        max_response_bytes,
        seed,
    } = args;
    let mode = if compare {
        RunMode::Compare
    } else {
        RunMode::from(mode_arg)
    };
    let methods = parse_methods(&raw_methods)?;
    let (toolchain, toolchain_failure) = if mode.needs_official() {
        match official_toolchain(context, &project, mode) {
            Ok(toolchain) => (Some(toolchain), None),
            Err(error) => (None, Some(format!("{error:#}"))),
        }
    } else {
        (None, None)
    };
    let mut config = RunConfig::new(project);
    config.files = files;
    config.points = points;
    config.at = at;
    config.point_file = point_file;
    config.server_args = server_args;
    config.code_action_context = match code_action_context {
        CodeActionContextArg::Empty => DebugCodeActionContext::Empty,
        CodeActionContextArg::Diagnostic => DebugCodeActionContext::Diagnostic,
    };
    config.reference_machine = Some(reference_machine_input(reference_profile));
    config.ide = Some(ide_identity(context));
    config.legacy = LegacyFlags {
        scan,
        include,
        exclude,
    };
    config.methods = methods;
    config.edit_plan = match edit_plan {
        EditPlanArg::None => DebugEditPlan::None,
        EditPlanArg::Prefix => DebugEditPlan::Prefix,
        EditPlanArg::Reindex => DebugEditPlan::Reindex,
    };
    config.mode = mode;
    config.output = output;
    config.server = server;
    config.server_profile = match server_profile {
        ProfileArg::Auto => DebugProfile::Auto,
        ProfileArg::Debug => DebugProfile::Debug,
        ProfileArg::Release => DebugProfile::Release,
    };
    config.timeout_ms = timeout_ms;
    config.official_ready_timeout_ms = official_ready_timeout_ms;
    config.request_budget = budget_requests;
    config.file_budget = budget_files;
    config.resume = resume;
    config.shard = shard;
    config.max_response_bytes = max_response_bytes;
    config.seed = seed;
    config.toolchain = toolchain;
    config.toolchain_failure = toolchain_failure;
    config.verbose = context.verbose;
    let outcome = hapx_debug::run::run(config).map_err(usage_from_debug)?;
    if outcome.failed() {
        anyhow::bail!(
            "the debug run finished with status failed; its JSONL summary records the reason{}",
            outcome
                .report
                .as_ref()
                .map(|path| format!(" at {}", path.display()))
                .unwrap_or_default()
        );
    }
    Ok(())
}

/// The official server facts the existing toolchain owner resolves.
///
/// Toolchain selection stays in hapx: this function asks the registered
/// toolchain for its node, SDK and ace-server entry, then hands the executable
/// facts to the debug crate as plain data.
fn official_toolchain(
    context: &Context,
    project: &std::path::Path,
    mode: RunMode,
) -> Result<ToolchainLaunch> {
    let toolchain = context.toolchain().map_err(|error| {
        UsageError(format!(
            "--mode {} cannot resolve the official toolchain: {error:#}",
            mode.as_str()
        ))
    })?;
    let sdk_root = toolchain.sdk_root().map_err(|error| {
        UsageError(format!(
            "--mode {} cannot use the official toolchain: {error:#}",
            mode.as_str()
        ))
    })?;
    let entry = crate::lsp::backend::ace_server_entry(&toolchain.root).map_err(|error| {
        UsageError(format!(
            "--mode {} cannot locate the official language server: {error:#}",
            mode.as_str()
        ))
    })?;
    let node = toolchain.node();
    // `standardIndex.js` takes the SDK root that contains `default`, not the
    // platform directory `sdk/default` the native server reads.
    let official_sdk = sdk_root.parent().unwrap_or(&sdk_root).to_path_buf();
    let record = ToolchainRecord {
        name: toolchain.name.clone(),
        kind: toolchain.kind.clone(),
        version: format!("api-{} ide-{}", toolchain.sdk, toolchain.main),
        root: toolchain.root.clone(),
        sdk: toolchain.sdk.clone(),
        sdk_root: official_sdk.clone(),
        node: node.clone(),
        ace_server_entry: entry.clone(),
    };
    let args = vec![
        entry.display().to_string(),
        "--stdio".to_owned(),
        format!("--projectPath={}", project.display()),
        format!("--sdkPath={}", official_sdk.display()),
    ];
    Ok(ToolchainLaunch {
        record,
        program: node,
        args,
    })
}

fn parse_methods(raw_methods: &[String]) -> Result<Vec<hapx_debug::methods::MethodRequest>> {
    raw_methods
        .iter()
        .map(|raw| {
            parse_method(raw).map_err(|error| -> anyhow::Error {
                UsageError(format!("--method {raw:?}: {error:#}")).into()
            })
        })
        .collect()
}

/// Validate `--server-arg` against the allow-list before any server starts.
fn parse_server_arg(raw: &str) -> std::result::Result<String, String> {
    if NATIVE_SERVER_ARGS.contains(&raw) {
        Ok(raw.to_owned())
    } else {
        Err(format!(
            "--server-arg {raw:?} is not allow-listed; supported: {}",
            NATIVE_SERVER_ARGS.join(", ")
        ))
    }
}

/// Resolve an explicitly supplied reference-machine declaration.
fn reference_machine_input(explicit: Option<PathBuf>) -> ReferenceMachineInput {
    let Some(path) = explicit else {
        return ReferenceMachineInput::not_configured(
            "no --reference-profile was given; a private CI job or benchmark operator must supply \
             the reviewed machine declaration explicitly",
        );
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) => {
            return ReferenceMachineInput {
                path: Some(path.clone()),
                sha256: None,
                profile: None,
                load_error: Some(format!(
                    "cannot read the reference profile {}: {error}",
                    path.display()
                )),
            };
        }
    };
    let sha256 = match hapx_debug::identity::sha256_file(&path) {
        Ok((sha256, _)) => Some(sha256),
        Err(error) => {
            return ReferenceMachineInput {
                path: Some(path.clone()),
                sha256: None,
                profile: None,
                load_error: Some(format!(
                    "cannot hash the reference profile {}: {error:#}",
                    path.display()
                )),
            };
        }
    };
    match toml::from_str::<MachineProfile>(&text) {
        Ok(profile) => ReferenceMachineInput {
            path: Some(path),
            sha256,
            profile: Some(Box::new(profile)),
            load_error: None,
        },
        Err(error) => ReferenceMachineInput {
            path: Some(path.clone()),
            sha256,
            profile: None,
            load_error: Some(format!(
                "cannot parse the reference profile {}: {error}",
                path.display()
            )),
        },
    }
}

/// Record the DevEco/SDK/IDE identity for this invocation, even in native mode.
fn ide_identity(context: &Context) -> IdeIdentity {
    match context.toolchain() {
        Ok(toolchain) => IdeIdentity {
            status: "resolved".to_owned(),
            name: Some(toolchain.name.clone()),
            kind: Some(toolchain.kind.clone()),
            ide_version: Some(toolchain.main.clone()),
            sdk_version: Some(toolchain.sdk.clone()),
            root: Some(toolchain.root.clone()),
            registry_status: Some(toolchain.status.clone()),
            node: Some(toolchain.node()),
            source: "hapx toolchain registry (Context::toolchain)".to_owned(),
            error: None,
        },
        Err(error) => IdeIdentity::unavailable(format!(
            "the hapx toolchain registry did not resolve a DevEco/SDK identity: {error:#}"
        )),
    }
}

fn parse_at(raw: &str) -> std::result::Result<SourcePosition, String> {
    parse_source_position(raw).map_err(|error| format!("--at {error}"))
}

fn parse_point(raw: &str) -> std::result::Result<SourcePoint, String> {
    parse_source_point(raw).map_err(|error| format!("--point {error}"))
}

fn parse_shard(raw: &str) -> std::result::Result<ShardRecord, String> {
    let (index, count) = raw
        .split_once('/')
        .ok_or_else(|| format!("--shard expects I/N, got {raw:?}"))?;
    let index = index
        .parse::<u32>()
        .map_err(|_| format!("--shard index must be an integer, got {index:?}"))?;
    let count = count
        .parse::<u32>()
        .map_err(|_| format!("--shard count must be an integer, got {count:?}"))?;
    if index == 0 || count == 0 || index > count {
        return Err(format!("--shard {raw} needs 1 <= I <= N"));
    }
    Ok(ShardRecord { index, count })
}

fn positive_u64(raw: &str) -> std::result::Result<u64, String> {
    let value = raw
        .parse::<u64>()
        .map_err(|_| format!("expected a non-negative integer, got {raw:?}"))?;
    if value == 0 {
        return Err("expected a positive integer, got 0".to_owned());
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reference_profile_is_loaded_hashed_and_passed_as_plain_data() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("reference-machine.toml");
        let profile = hapx_debug::machine::MachineProfile {
            schema: "hapx/reference-machine".to_owned(),
            version: 1,
            id: "test-machine".to_owned(),
            declared_at: "2026-11-04".to_owned(),
            declared_by: "ci-reviewer".to_owned(),
            machine: hapx_debug::machine::MachineFacts {
                model: "Test Model".to_owned(),
                cpu: "Test CPU".to_owned(),
                os: "linux".to_owned(),
                os_version: "1.0".to_owned(),
                arch: "aarch64".to_owned(),
                memory_bytes: 1_000_000,
                cpus: 4,
                cpu_concurrency: "test execution".to_owned(),
            },
            power: hapx_debug::machine::PowerFacts {
                supply: "ac".to_owned(),
                notes: "test fixture".to_owned(),
            },
            build: hapx_debug::machine::BuildFacts {
                profile: "release".to_owned(),
                harness_sha_at_declaration: "0".repeat(40),
                notes: "test fixture".to_owned(),
            },
            editor: hapx_debug::machine::EditorFacts {
                applicability: "not_applicable".to_owned(),
                name: None,
                version: None,
                extension: None,
                owner_issues: vec![90, 25],
                notes: "test fixture".to_owned(),
            },
            measurement: hapx_debug::machine::MeasurementFacts {
                cache_index_mode: "test caches".to_owned(),
                sdk_config_mode: "test sdk".to_owned(),
            },
        };
        std::fs::write(&path, toml::to_string_pretty(&profile).unwrap()).unwrap();
        let input = reference_machine_input(Some(path.clone()));
        assert!(input.load_error.is_none(), "{:?}", input.load_error);
        assert_eq!(input.profile.as_deref(), Some(&profile));
        let sha256 = input.sha256.expect("the profile is hashed");
        assert_eq!(sha256.len(), 64);
        assert_eq!(sha256, hapx_debug::identity::sha256_file(&path).unwrap().0);
    }

    #[test]
    fn a_reference_profile_is_required_explicitly() {
        let input = reference_machine_input(None);
        assert!(input.profile.is_none());
        assert!(input.sha256.is_none());
        assert!(
            input
                .load_error
                .as_deref()
                .unwrap()
                .contains("no --reference-profile was given")
        );
    }

    #[test]
    fn a_missing_or_unparseable_reference_profile_is_recorded_not_guessed() {
        let input =
            reference_machine_input(Some(std::path::PathBuf::from("/nonexistent/profile.toml")));
        assert!(input.profile.is_none());
        assert!(
            input
                .load_error
                .as_deref()
                .unwrap()
                .contains("cannot read the reference profile")
        );

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("profile.toml");
        std::fs::write(&path, "schema = \"hapx/reference-machine\"\nversion = 1\n").unwrap();
        let input = reference_machine_input(Some(path));
        assert!(input.profile.is_none());
        assert!(
            input
                .load_error
                .as_deref()
                .unwrap()
                .contains("cannot parse the reference profile")
        );
        assert!(
            input.sha256.is_some(),
            "the unparseable file is still hashed"
        );
    }

    #[test]
    fn server_args_are_restricted_to_the_documented_allow_list() {
        assert_eq!(
            parse_server_arg("--experimental").unwrap(),
            "--experimental"
        );
        assert_eq!(
            parse_server_arg("--persistent-index").unwrap(),
            "--persistent-index"
        );
        let error = parse_server_arg("--project-path").unwrap_err();
        assert!(error.contains("allow-listed"), "{error}");
        assert!(!NATIVE_SERVER_ARGS.is_empty());
        assert!(NATIVE_SERVER_ARGS.contains(&"--persistent-index"));
    }

    #[test]
    fn at_requires_positive_line_and_column() {
        assert_eq!(parse_at("18:26").unwrap(), SourcePosition::new(18, 26));
        for raw in ["18", "0:1", "1:0", "a:1", "-1:2", "1:2:3"] {
            assert!(parse_at(raw).is_err(), "{raw} was accepted");
        }
    }

    #[test]
    fn shard_requires_one_based_indices_within_the_count() {
        assert_eq!(
            parse_shard("2/3").unwrap(),
            ShardRecord { index: 2, count: 3 }
        );
        for raw in ["0/3", "4/3", "1/0", "1", "x/2"] {
            assert!(parse_shard(raw).is_err(), "{raw} was accepted");
        }
    }

    #[test]
    fn response_and_timeout_budgets_reject_zero_but_allow_any_positive_value() {
        assert_eq!(positive_u64("1").unwrap(), 1);
        assert!(positive_u64("0").is_err());
        assert!(positive_u64("-1").is_err());
    }
}
