// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! End-to-end black-box tests over a real child process.
//!
//! The measured server is the mock executable in `src/bin/mock_lsp.rs`, started
//! through the driver's normal public command line. Every assertion is made on
//! the JSONL the tool wrote, not on internal state: the tests exercise the same
//! path a user's `hapx debug lsp` takes.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use hapx_debug::{
    RunMode, ToolchainLaunch,
    coords::{SourcePoint, SourcePosition},
    jsonl::{self, CompareStatus, Record, ResultStatus, RunRecord, ShardRecord, ToolchainRecord},
    methods::parse_method,
    run::{self, RunConfig, RunOutcome},
};

static CWD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct CwdGuard(PathBuf);

impl Drop for CwdGuard {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.0);
    }
}

/// The mock server binary Cargo builds for this test.
fn mock_binary() -> PathBuf {
    static MOCK: OnceLock<PathBuf> = OnceLock::new();
    MOCK.get_or_init(|| PathBuf::from(env!("CARGO_BIN_EXE_hapx-debug-mock-lsp")))
        .clone()
}

struct Fixture {
    _directory: tempfile::TempDir,
    project: PathBuf,
    output: PathBuf,
}

fn fixture(mode: &str, files: &[(&str, &str)]) -> Fixture {
    let directory = tempfile::tempdir().expect("a fixture tempdir");
    let project = directory.path().join("project");
    std::fs::create_dir_all(project.join("entry/src/main/ets/pages")).expect("project tree");
    for (relative, contents) in files {
        let path = project.join(relative);
        std::fs::create_dir_all(path.parent().expect("nested")).expect("parent");
        std::fs::write(&path, contents).expect("fixture file");
    }
    std::fs::write(project.join("mock-mode.txt"), mode).expect("mock mode");
    Fixture {
        output: directory.path().join("report.jsonl"),
        project,
        _directory: directory,
    }
}

fn config(fixture: &Fixture, methods: &[&str]) -> RunConfig {
    let mut config = RunConfig::new(fixture.project.clone());
    config.server = Some(mock_binary());
    config.output = Some(fixture.output.clone());
    config.methods = methods
        .iter()
        .map(|method| parse_method(method).expect("valid method"))
        .collect();
    config.timeout_ms = 2_000;
    config.max_restarts = 3;
    config
}

fn compare_config(fixture: &Fixture, methods: &[&str]) -> RunConfig {
    let entry = fixture.project.join("ace-server.js");
    std::fs::write(&entry, "// official entry fixture\n").unwrap();
    let mut config = config(fixture, methods);
    config.mode = hapx_debug::RunMode::Compare;
    config.toolchain = Some(ToolchainLaunch {
        record: ToolchainRecord {
            name: "mock-toolchain".to_owned(),
            kind: "ide".to_owned(),
            version: "api-6.0 ide-1.0".to_owned(),
            root: fixture.project.clone(),
            sdk: "6.0".to_owned(),
            sdk_root: fixture.project.clone(),
            node: mock_binary(),
            ace_server_entry: entry,
        },
        program: mock_binary(),
        args: vec!["serve".to_owned()],
    });
    config
}

fn measured_spool(output: &Path) -> PathBuf {
    let mut path = output.as_os_str().to_os_string();
    path.push(".measured.jsonl");
    PathBuf::from(path)
}

fn run(config: RunConfig) -> (RunOutcome, Vec<Record>) {
    let outcome = run::run(config).expect("the run writes JSONL");
    let report = outcome.report.clone().expect("a file report");
    let loaded = jsonl::load(&report).expect("valid JSONL");
    (outcome, loaded.records)
}

fn run_record(records: &[Record]) -> &jsonl::RunRecord {
    records
        .iter()
        .find_map(|record| match record {
            Record::Run(run) => Some(run.as_ref()),
            _ => None,
        })
        .expect("a run record")
}

fn results<'a>(records: &'a [Record], method: &str) -> Vec<&'a jsonl::ResultRecord> {
    records
        .iter()
        .filter_map(|record| match record {
            Record::Result(result) if result.method == method => Some(result.as_ref()),
            _ => None,
        })
        .collect()
}

fn session_events<'a>(records: &'a [Record], event: &str) -> Vec<&'a jsonl::SessionRecord> {
    records
        .iter()
        .filter_map(|record| match record {
            Record::Session(session) if session.event == event => Some(session.as_ref()),
            _ => None,
        })
        .collect()
}

fn assert_post_response_refresh(mode: &str, traffic_note: &str) {
    let fixture = fixture(mode, &[("a.ets", "let first = 1;\nlet second = 2;\n")]);
    let mut invocation = config(&fixture, &["textDocument/codeAction"]);
    invocation.points = vec![
        SourcePoint::new("a.ets", SourcePosition::new(2, 3)),
        SourcePoint::new("a.ets", SourcePosition::new(1, 3)),
    ];
    invocation.code_action_context = hapx_debug::plan::CodeActionContextMode::Diagnostic;
    let (outcome, records) = run(invocation);

    assert_eq!(outcome.summary.status, "complete");
    assert_eq!(outcome.summary.diagnostic_preface_requests, 2);
    let notes = outcome.summary.notes.join("\n");
    assert!(
        notes.contains(traffic_note),
        "the post-response refresh was observed: {notes}"
    );
    let actions = results(&records, "textDocument/codeAction");
    assert_eq!(actions.len(), 2);
    let prefaces: Vec<_> = actions
        .iter()
        .map(|action| action.diagnostic_preface.as_ref().unwrap())
        .collect();
    assert!(prefaces.iter().all(|preface| preface.fetch == "fetched"));
    assert!(prefaces.iter().all(|preface| preface.attempts == 1));
    assert_eq!(prefaces[0].result_id.as_deref(), Some("mock/1"));
    assert_eq!(prefaces[1].result_id.as_deref(), Some("mock/2"));
}

#[test]
fn a_full_plan_executes_against_a_real_child_and_records_identity_and_sessions() {
    let fixture = fixture(
        "normal",
        &[("entry/src/main/ets/pages/Index.ets", "let value = 1;\n")],
    );
    let mut config = config(
        &fixture,
        &[
            "textDocument/hover",
            "textDocument/definition",
            "textDocument/references",
            "textDocument/documentSymbol",
            "textDocument/diagnostic",
            "workspace/symbol",
        ],
    );
    config.points = vec![SourcePoint::new(
        "entry/src/main/ets/pages/Index.ets",
        SourcePosition::new(1, 1),
    )];
    let (outcome, records) = run(config);

    assert_eq!(outcome.summary.status, "complete");
    assert_eq!(
        outcome.summary.counts.completed, outcome.summary.denominators.total_cases,
        "every planned case reaches a terminal completed status"
    );
    assert_eq!(outcome.summary.coverage.status, "passed");
    assert_eq!(outcome.summary.correctness.status, "not_evaluated");

    let run = run_record(&records);
    assert_eq!(run.envelope.schema_version, jsonl::SCHEMA_VERSION);
    assert_eq!(run.envelope.schema, jsonl::SCHEMA);
    assert_eq!(run.mode, "native");
    assert_eq!(run.backends.len(), 1);
    let backend = &run.backends[0];
    assert_eq!(backend.kind, "native");
    assert_eq!(backend.identity.file.sha256.len(), 64);
    assert!(backend.identity.file.size_bytes > 0);
    assert_eq!(
        backend.identity.profile,
        Some(hapx_debug::identity::Profile::Debug)
    );
    assert_eq!(backend.identity.profile_source, "path-inferred");
    assert_eq!(
        backend.command[0],
        mock_binary().canonicalize().unwrap().display().to_string()
    );
    assert_eq!(backend.command[1], "serve");
    assert_eq!(run.negotiation.choice.encoding.as_str(), "utf-16");
    assert_eq!(run.project.selected_files, 1);
    assert_eq!(run.shard, ShardRecord::single());
    assert_eq!(run.plan.version, "hapx-lsp-plan-v3");
    assert_eq!(run.plan.points.len(), 1);
    assert!(run.cost.cases > 0);

    let hover = results(&records, "textDocument/hover");
    assert!(!hover.is_empty());
    let first = hover[0];
    assert_eq!(first.status, ResultStatus::Completed);
    assert_eq!(
        first.result.as_ref().unwrap()["contents"]["value"],
        "mock hover"
    );
    assert_eq!(
        first.encoding,
        Some(hapx_debug::coords::ProtocolEncoding::Utf16)
    );
    assert!(first.params["position"]["line"].is_u64());
    assert!(first.protocol_position.is_some());
    assert!(first.duration_ms.is_some());
    assert!(
        first.compare.is_none(),
        "single-end mode never invents a comparison"
    );

    let ids: BTreeSet<&str> = records
        .iter()
        .filter_map(|record| match record {
            Record::Result(result) => Some(result.case_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(ids.len() as u64, outcome.summary.denominators.total_cases);

    assert!(!session_events(&records, "spawn").is_empty());
    assert!(!session_events(&records, "initialize").is_empty());
    let ready = session_events(&records, "ready");
    assert!(!ready.is_empty());
    assert!(
        ready[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("no readiness signal")
    );
    assert!(!session_events(&records, "exit").is_empty());
}

#[test]
fn empty_answers_are_completed_not_mistaken_for_errors_or_unsupported() {
    let fixture = fixture("empty", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover", "textDocument/references"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "complete");
    let hover = &results(&records, "textDocument/hover")[0];
    assert_eq!(hover.status, ResultStatus::Completed);
    assert!(hover.result_present, "an explicit null answer is a result");
    assert!(
        hover.result.is_none(),
        "JSON null deserializes without a value"
    );
    assert!(hover.error.is_none());
    let references = &results(&records, "textDocument/references")[0];
    assert_eq!(references.status, ResultStatus::Completed);
    assert_eq!(references.result, Some(serde_json::json!([])));
    assert!(references.result_present);
}

#[test]
fn code_action_runs_once_per_anchor_line_at_range_granularity() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\nlet other = 2;\n")]);
    let mut config = config(&fixture, &["textDocument/codeAction"]);
    config.at = vec![SourcePosition::new(2, 3)];
    config.files = vec![PathBuf::from("a.ets")];
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "complete");
    assert_eq!(outcome.summary.denominators.range_cases, 1);
    let action = &results(&records, "textDocument/codeAction")[0];
    assert_eq!(action.status, ResultStatus::Completed);
    assert_eq!(action.granularity, "range");
    assert_eq!(
        action.params["range"]["start"],
        serde_json::json!({ "line": 1, "character": 0 })
    );
    assert_eq!(
        action.params["range"]["end"],
        serde_json::json!({ "line": 1, "character": 14 })
    );
    assert_eq!(
        action.params["context"]["diagnostics"],
        serde_json::json!([])
    );
    assert_eq!(action.source_position.unwrap(), SourcePosition::new(2, 1));
}

#[test]
fn prefix_edits_cover_the_full_sequence_and_compare_replays_the_same_overlay() {
    let fixture = fixture("echo", &[("a.ets", "let value = 1;\n")]);
    let entry = fixture.project.join("ace-server.js");
    std::fs::write(&entry, "// official entry fixture\n").unwrap();
    let mut config = config(&fixture, &["textDocument/completion"]);
    config.at = vec![SourcePosition::new(1, 5)];
    config.files = vec![PathBuf::from("a.ets")];
    config.edit_plan = hapx_debug::plan::EditPlanMode::Prefix;
    config.mode = hapx_debug::RunMode::Compare;
    config.toolchain = Some(ToolchainLaunch {
        record: ToolchainRecord {
            name: "mock-toolchain".to_owned(),
            kind: "ide".to_owned(),
            version: "api-6.0 ide-1.0".to_owned(),
            root: fixture.project.clone(),
            sdk: "6.0".to_owned(),
            sdk_root: fixture.project.clone(),
            node: mock_binary(),
            ace_server_entry: entry,
        },
        program: mock_binary(),
        args: vec!["serve".to_owned()],
    });
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "complete");
    assert_eq!(outcome.summary.correctness.status, "passed");
    assert_eq!(outcome.summary.counts.compared, 9);
    assert_eq!(outcome.summary.counts.agree, 9);
    let completions = results(&records, "textDocument/completion");
    assert_eq!(completions.len(), 9);
    let edited: Vec<&jsonl::ResultRecord> = completions
        .iter()
        .copied()
        .filter(|result| result.edit.is_some())
        .collect();
    assert_eq!(edited.len(), 8);
    let kinds: Vec<&str> = edited
        .iter()
        .map(|result| result.edit.as_ref().unwrap().kind.as_str())
        .collect();
    assert_eq!(
        kinds,
        [
            "insert-prefix",
            "insert-prefix",
            "insert-prefix",
            "insert-prefix",
            "insert-prefix",
            "delete",
            "insert-error",
            "recover",
        ]
    );
    assert!(
        edited
            .iter()
            .all(|result| result.phase.as_deref() == Some("edited"))
    );
    let versions: Vec<i64> = edited
        .iter()
        .map(|result| result.document_version.unwrap())
        .collect();
    assert!(
        versions.windows(2).all(|pair| pair[0] < pair[1]),
        "document versions increase: {versions:?}"
    );
    let labels: Vec<&str> = edited
        .iter()
        .map(|result| {
            result.result.as_ref().unwrap()["items"][0]["label"]
                .as_str()
                .unwrap()
        })
        .collect();
    assert_eq!(
        labels,
        [
            "let v = 1;\n",
            "let va = 1;\n",
            "let val = 1;\n",
            "let valu = 1;\n",
            "let value = 1;\n",
            "let valu = 1;\n",
            "let value? = 1;\n",
            "let value = 1;\n",
        ]
    );
}

#[test]
fn an_unadapted_range_method_stays_unsupported() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/selectionRange"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "partial");
    assert_eq!(outcome.summary.counts.unsupported, 1);
    let unsupported = &results(&records, "textDocument/selectionRange")[0];
    assert_eq!(unsupported.status, ResultStatus::Unsupported);
}

#[test]
fn all_empty_answers_are_counted_but_never_pass_ready_performance() {
    let lines: String = (0..40)
        .map(|index| format!("let value{index} = {index};\n"))
        .collect();
    let fixture = fixture("empty", &[("a.ets", &lines)]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.points = (1..=40)
        .map(|line| SourcePoint::new("a.ets", SourcePosition::new(line, 5)))
        .collect();
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "complete");
    assert!(outcome.summary.counts.empty_answers > 20);
    let budget = &outcome.summary.performance.budgets.ready_interaction;
    assert_eq!(budget.status, "inconclusive");
    assert_eq!(budget.samples, 0);
    assert!(budget.empty_samples > 20);
    assert_eq!(outcome.summary.latency.samples, 0);
    assert!(outcome.summary.latency.empty_samples > 20);
    let hovers = results(&records, "textDocument/hover");
    assert!(
        hovers
            .iter()
            .all(|result| result.status == ResultStatus::Completed)
    );
    assert!(hovers.iter().all(|result| result.empty_answer));
    assert!(hovers.iter().all(|result| result.result.is_none()));
}

#[test]
fn raw_and_versioned_normalized_answers_are_both_recorded() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(
        &fixture,
        &["textDocument/references", "textDocument/completion"],
    );
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (_outcome, records) = run(config);

    let references = &results(&records, "textDocument/references")[0];
    let raw = references.result.as_ref().unwrap().as_array().unwrap();
    assert_eq!(raw[0]["range"]["start"]["line"], serde_json::json!(1));
    let normalized = references
        .normalized_result
        .as_ref()
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(
        normalized[0]["range"]["start"]["line"],
        serde_json::json!(0),
        "normalized references are sorted"
    );
    assert!(references.normalized_result_present);
    assert_eq!(
        references.normalization_version,
        "unordered-collections-and-diagnostic-tokens-v2"
    );
    assert_ne!(
        normalized, raw,
        "normalization never replaces the raw answer"
    );

    let completion = &results(&records, "textDocument/completion")[0];
    let raw = completion.result.as_ref().unwrap();
    let normalized = completion.normalized_result.as_ref().unwrap();
    assert_eq!(
        raw["items"][0]["label"],
        serde_json::json!("beta"),
        "completion order is preserved in raw"
    );
    assert_eq!(
        normalized["items"][0]["label"],
        serde_json::json!("beta"),
        "completion order is preserved in normalized"
    );
    assert_eq!(raw, normalized);
}

#[test]
fn an_unknown_method_stays_in_the_denominator_as_unsupported() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover", "textDocument/rename"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "partial");
    assert_eq!(outcome.summary.counts.unsupported, 1);
    assert_eq!(outcome.summary.denominators.unsupported_cases, 1);
    assert_eq!(outcome.summary.coverage.status, "partial");
    let unsupported = &results(&records, "textDocument/rename")[0];
    assert_eq!(unsupported.status, ResultStatus::Unsupported);
    assert!(
        unsupported
            .reason
            .as_deref()
            .unwrap()
            .contains("no adapter")
    );
}

#[test]
fn server_requests_and_notifications_are_answered_without_deadlock() {
    let fixture = fixture("server_requests", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "complete");
    let notes = outcome.summary.notes.join("\n");
    assert!(notes.contains("workspace/configuration"), "{notes}");
    assert!(notes.contains("client/registerCapability"), "{notes}");
    assert!(notes.contains("window/workDoneProgress/create"), "{notes}");
    assert!(notes.contains("$/progress"), "{notes}");
    let hover = &results(&records, "textDocument/hover")[0];
    assert_eq!(hover.status, ResultStatus::Completed);
}

#[test]
fn a_timeout_is_a_terminal_timeout_not_an_empty_or_completed_answer() {
    let fixture = fixture("timeout", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    config.timeout_ms = 200;
    let (outcome, records) = run(config);
    let hover = &results(&records, "textDocument/hover")[0];
    assert_eq!(hover.status, ResultStatus::Timeout);
    assert_eq!(hover.error.as_ref().unwrap().source, "timeout");
    assert!(hover.result.is_none());
    assert_eq!(outcome.summary.status, "failed");
    assert_eq!(outcome.summary.counts.timeout, 1);
    assert!(!session_events(&records, "timeout").is_empty());
}

#[test]
fn a_single_end_run_where_every_case_errors_is_failed_not_complete() {
    let fixture = fixture("errors", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "failed");
    assert_eq!(outcome.summary.counts.error, 1);
    assert_eq!(outcome.summary.correctness.status, "not_evaluated");
    let hover = &results(&records, "textDocument/hover")[0];
    assert_eq!(hover.status, ResultStatus::Error);
    assert!(hover.error.is_some());
}

#[test]
fn a_shard_with_no_case_is_explicitly_not_evaluated() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    config.shard = ShardRecord { index: 2, count: 2 };
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "not_evaluated");
    assert_eq!(outcome.summary.counts.total_results, 0);
    assert!(
        records
            .iter()
            .filter(|record| matches!(record, Record::Result(_)))
            .count()
            == 0
    );
}

#[test]
fn a_crash_is_reported_with_its_origin_not_as_an_answer() {
    let fixture = fixture("crash", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (outcome, records) = run(config);
    let hover = &results(&records, "textDocument/hover")[0];
    assert_eq!(hover.status, ResultStatus::Error);
    assert_eq!(hover.error.as_ref().unwrap().source, "crash");
    assert!(hover.result.is_none());
    assert_eq!(outcome.summary.status, "failed");
    assert!(!session_events(&records, "crash").is_empty());
}

#[test]
fn cancellation_after_the_timeout_is_recorded_as_cancelled() {
    let fixture = fixture("cancel", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    config.timeout_ms = 150;
    let (outcome, records) = run(config);
    let hover = &results(&records, "textDocument/hover")[0];
    assert_eq!(hover.status, ResultStatus::Cancelled);
    assert!(hover.duration_ms.is_some());
    assert_eq!(outcome.summary.status, "partial");
}

#[test]
fn a_late_response_is_recorded_and_never_attributed_to_the_case() {
    let fixture = fixture("late", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (outcome, records) = run(config);
    let hover = &results(&records, "textDocument/hover")[0];
    assert_eq!(hover.status, ResultStatus::Completed);
    assert!(!session_events(&records, "late_response").is_empty());
    assert!(outcome.summary.notes.join("\n").contains("late response"));
}

#[test]
fn an_oversized_response_is_an_error_and_is_never_truncated() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    config.max_response_bytes = 1;
    let (outcome, records) = run(config);
    let hover = &results(&records, "textDocument/hover")[0];
    assert_eq!(hover.status, ResultStatus::Error);
    assert_eq!(hover.error.as_ref().unwrap().source, "budget");
    assert!(hover.result.is_none());
    assert!(hover.response_bytes.unwrap() > 1);
    assert_eq!(outcome.summary.counts.error, 1);
    assert_eq!(outcome.summary.status, "failed");
}

#[test]
fn a_zero_request_budget_stops_partial_and_marks_every_case_not_run() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    config.request_budget = Some(0);
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "partial");
    assert_eq!(outcome.summary.counts.not_run, 1);
    assert!(outcome.summary.budget.stopped);
    let hover = &results(&records, "textDocument/hover")[0];
    assert_eq!(hover.status, ResultStatus::NotRun);
}

#[test]
fn the_negotiated_encoding_changes_protocol_positions_and_case_ids() {
    let fixture = fixture("normal", &[("a.ets", "a😀b\n")]);
    let mut first = config(&fixture, &["textDocument/hover"]);
    first.at = vec![SourcePosition::new(1, 4)];
    first.files = vec![PathBuf::from("a.ets")];
    let (first_outcome, first_records) = run(first);
    let first_hover = &results(&first_records, "textDocument/hover")[0];
    assert_eq!(first_hover.protocol_position.unwrap().character, 4);

    std::fs::write(fixture.project.join("mock-mode.txt"), "utf8").expect("mode");
    let mut second = config(&fixture, &["textDocument/hover"]);
    second.at = vec![SourcePosition::new(1, 4)];
    second.files = vec![PathBuf::from("a.ets")];
    let (second_outcome, second_records) = run(second);
    let second_hover = &results(&second_records, "textDocument/hover")[0];
    assert_eq!(second_hover.protocol_position.unwrap().character, 6);
    assert_ne!(first_hover.case_id, second_hover.case_id);
    assert_ne!(first_outcome.run_id, second_outcome.run_id);
    assert_eq!(
        run_record(&second_records)
            .negotiation
            .choice
            .encoding
            .as_str(),
        "utf-8"
    );
}

#[test]
fn compare_shuts_the_measured_server_down_before_starting_the_official_one() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let entry = fixture.project.join("ace-server.js");
    std::fs::write(&entry, "// official entry fixture\n").unwrap();
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    config.mode = hapx_debug::RunMode::Compare;
    config.toolchain = Some(ToolchainLaunch {
        record: ToolchainRecord {
            name: "mock-toolchain".to_owned(),
            kind: "ide".to_owned(),
            version: "api-6.0 ide-1.0".to_owned(),
            root: fixture.project.clone(),
            sdk: "6.0".to_owned(),
            sdk_root: fixture.project.clone(),
            node: mock_binary(),
            ace_server_entry: entry,
        },
        program: mock_binary(),
        args: vec!["serve".to_owned()],
    });
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "complete");
    assert_eq!(outcome.summary.correctness.status, "passed");
    assert_eq!(outcome.summary.counts.compared, 1);
    assert_eq!(outcome.summary.counts.agree, 1);

    let hover = &results(&records, "textDocument/hover")[0];
    let compare = hover.compare.as_ref().expect("a compare record");
    assert_eq!(compare.status, "compared");
    assert_eq!(compare.verdict, "agree");
    assert_eq!(compare.raw_equal, Some(true));
    assert!(compare.official_result_present);
    assert_eq!(
        compare.normalization_version,
        "unordered-collections-and-diagnostic-tokens-v2"
    );
    assert_eq!(compare.official_encoding.as_deref(), Some("utf-16"));

    // Strict isolation: the official spawn is strictly after the measured
    // server's exit. Both processes are never resident during measurement.
    let measured_exit = records
        .iter()
        .filter_map(|record| match record {
            Record::Session(session) if session.server == "hapx" && session.event == "exit" => {
                Some(session.at_ms)
            }
            _ => None,
        })
        .fold(f64::NEG_INFINITY, f64::max);
    let official_spawn = records
        .iter()
        .filter_map(|record| match record {
            Record::Session(session)
                if session.server == "official" && session.event == "spawn" =>
            {
                Some(session.at_ms)
            }
            _ => None,
        })
        .fold(f64::INFINITY, f64::min);
    assert!(
        official_spawn > measured_exit,
        "official spawn {official_spawn} must follow measured exit {measured_exit}"
    );
    assert!(
        records.iter().all(|record| match record {
            Record::Session(session) =>
                session.server != "official" || session.at_ms > measured_exit,
            _ => true,
        }),
        "no official session event may precede the measured exit"
    );
    assert!(
        records.iter().any(|record| matches!(
            record,
            Record::Session(session)
                if session.server == "official" && session.event == "vendor_ready"
        )),
        "the vendor readiness notification is recorded"
    );
    let official_sessions = outcome.summary.official_sessions.as_ref().unwrap();
    assert_eq!(official_sessions.count, 1);
    assert!(official_sessions.initialize_ms > 0.0);
    assert!(
        outcome
            .summary
            .notes
            .join("\n")
            .contains("native backend is shut down")
    );
}

#[cfg(unix)]
#[test]
fn a_tampered_official_range_and_a_lost_candidate_fail_correctness() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let entry = fixture.project.join("ace-server.js");
    std::fs::write(&entry, "// official entry fixture\n").unwrap();
    // The official server runs from another directory whose mock mode is
    // tampered: hover shifts the range and references lose one candidate.
    let official_directory = fixture.project.parent().unwrap().join("official");
    std::fs::create_dir_all(&official_directory).unwrap();
    std::fs::write(official_directory.join("mock-mode.txt"), "tampered").unwrap();
    let wrapper = fixture.project.parent().unwrap().join("official-server");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\ncd \"{}\"\nexec \"{}\" serve\n",
            official_directory.display(),
            mock_binary().display()
        ),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&wrapper).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions).unwrap();

    let mut config = config(&fixture, &["textDocument/hover", "textDocument/references"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    config.mode = hapx_debug::RunMode::Compare;
    config.toolchain = Some(ToolchainLaunch {
        record: ToolchainRecord {
            name: "mock-toolchain".to_owned(),
            kind: "ide".to_owned(),
            version: "api-6.0 ide-1.0".to_owned(),
            root: fixture.project.clone(),
            sdk: "6.0".to_owned(),
            sdk_root: fixture.project.clone(),
            node: mock_binary(),
            ace_server_entry: entry,
        },
        program: wrapper,
        args: Vec::new(),
    });
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "failed");
    assert_eq!(outcome.summary.correctness.status, "failed");
    assert_eq!(outcome.summary.counts.disagree, 2);
    assert!(
        measured_spool(outcome.report.as_ref().unwrap()).exists(),
        "a failed compare run keeps the measured spool for resume"
    );
    assert_eq!(outcome.summary.counts.agree, 0);
    let hover = &results(&records, "textDocument/hover")[0];
    let compare = hover.compare.as_ref().expect("a compare record");
    assert_eq!(compare.verdict, "disagree");
    assert!(compare.raw_equal == Some(false));
    assert!(compare.hapx_normalized_present);
    assert!(compare.official_normalized_present);
    assert!(compare.hapx_normalized.is_some());
    assert!(compare.official_normalized.is_some());
    assert_eq!(compare.normalized_equal, Some(false));
    assert!(compare.divergences.iter().any(|divergence| {
        divergence.path.contains("/range/start/line") && divergence.kind == "value"
    }));
    let references = &results(&records, "textDocument/references")[0];
    let compare = references.compare.as_ref().expect("a compare record");
    assert_eq!(compare.verdict, "disagree");
    assert!(
        compare
            .divergences
            .iter()
            .any(|divergence| divergence.kind == "extra")
    );
}

#[test]
fn malformed_server_frames_fail_bounded_without_hanging_or_empty_answers() {
    for mode in ["bad_length", "bad_json", "bad_oversized"] {
        let fixture = fixture(mode, &[("a.ets", "let value = 1;\n")]);
        let mut config = config(&fixture, &["textDocument/hover"]);
        config.at = vec![SourcePosition::new(1, 1)];
        config.files = vec![PathBuf::from("a.ets")];
        config.timeout_ms = 2_000;
        let (outcome, records) = run(config);
        assert_eq!(outcome.summary.status, "failed", "{mode}");
        let hover = &results(&records, "textDocument/hover")[0];
        assert_eq!(hover.status, ResultStatus::Error, "{mode}");
        assert!(hover.result.is_none(), "{mode}");
        let error = hover.error.as_ref().unwrap();
        assert_eq!(error.source, "crash", "{mode}");
        assert!(
            error.message.contains("malformed")
                || error.message.contains("frame")
                || error.message.contains("JSON"),
            "{mode}: {}",
            error.message
        );
    }
}

#[test]
fn an_unwritable_output_fails_before_any_case_is_counted() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    // A directory is an unwritable report target: creating the writer fails.
    config.output = Some(fixture.project.clone());
    let error = run::run(config).unwrap_err();
    assert!(format!("{error:#}").contains("report") || format!("{error:#}").contains("directory"));
}

#[test]
fn a_compared_null_answer_keeps_normalized_result_null_in_the_final_line() {
    let fixture = fixture("empty", &[("a.ets", "let value = 1;\n")]);
    let mut config = compare_config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (outcome, _) = run(config);
    assert_eq!(outcome.summary.status, "complete");
    let text = std::fs::read_to_string(outcome.report.as_ref().unwrap()).unwrap();
    let final_result = text
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|record| record["type"] == "result" && record["method"] == "textDocument/hover")
        .expect("the final hover result line");
    assert_eq!(final_result["status"], "completed");
    assert_eq!(final_result["resultPresent"], true);
    assert!(final_result["result"].is_null());
    assert_eq!(final_result["normalizedResultPresent"], true);
    assert!(
        final_result
            .get("normalizedResult")
            .is_some_and(serde_json::Value::is_null),
        "normalizedResult must exist and be null: {final_result}"
    );
    assert_eq!(
        final_result["compare"]["verdict"], "agree",
        "both sides returned null"
    );
}

#[test]
fn a_missing_official_readiness_signal_fails_before_any_official_request() {
    let fixture = fixture("vendor_missing", &[("a.ets", "let value = 1;\n")]);
    let entry = fixture.project.join("ace-server.js");
    std::fs::write(&entry, "// official entry fixture\n").unwrap();
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    config.mode = hapx_debug::RunMode::Compare;
    config.official_ready_timeout_ms = 100;
    config.toolchain = Some(ToolchainLaunch {
        record: ToolchainRecord {
            name: "mock-toolchain".to_owned(),
            kind: "ide".to_owned(),
            version: "api-6.0 ide-1.0".to_owned(),
            root: fixture.project.clone(),
            sdk: "6.0".to_owned(),
            sdk_root: fixture.project.clone(),
            node: mock_binary(),
            ace_server_entry: entry,
        },
        program: mock_binary(),
        args: vec!["serve".to_owned()],
    });
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "failed");
    assert_eq!(outcome.summary.correctness.status, "failed");
    let hover = &results(&records, "textDocument/hover")[0];
    let compare = hover.compare.as_ref().expect("a compare record");
    assert_eq!(compare.verdict, "reference_failed");
    assert!(
        compare
            .official_error
            .as_ref()
            .unwrap()
            .message
            .contains("readiness")
    );
    assert!(records.iter().all(|record| match record {
        Record::Session(session) => session.event != "vendor_ready",
        _ => true,
    }));
}

#[test]
fn an_unresolvable_compare_toolchain_still_writes_a_failed_jsonl_report() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    config.mode = hapx_debug::RunMode::Compare;
    config.toolchain = None;
    config.toolchain_failure = Some("toolchain 'missing' is not registered".to_owned());
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "failed");
    assert_eq!(outcome.summary.correctness.status, "failed");
    assert!(outcome.summary.correctness.detail.contains("toolchain"));
    let report = run_record(&records);
    match &report.compare {
        CompareStatus::Requested { failure, .. } => {
            assert!(failure.as_deref().unwrap().contains("not registered"));
        }
        CompareStatus::NotRequested => panic!("compare was requested"),
    }
    assert!(
        records
            .iter()
            .all(|record| !matches!(record, Record::Result(_))),
        "no measured request is attempted when the official toolchain is required"
    );
}

#[cfg(unix)]
#[test]
fn an_official_request_timeout_or_crash_is_reference_failed() {
    use std::os::unix::fs::PermissionsExt;

    for mode in ["timeout", "crash"] {
        let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
        let entry = fixture.project.join("ace-server.js");
        std::fs::write(&entry, "// official entry fixture\n").unwrap();
        let official_directory = fixture.project.parent().unwrap().join("official");
        std::fs::create_dir_all(&official_directory).unwrap();
        std::fs::write(official_directory.join("mock-mode.txt"), mode).unwrap();
        let wrapper = fixture.project.parent().unwrap().join("official-server");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\ncd \"{}\"\nexec \"{}\" serve\n",
                official_directory.display(),
                mock_binary().display()
            ),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&wrapper).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&wrapper, permissions).unwrap();

        let mut config = config(&fixture, &["textDocument/hover"]);
        config.at = vec![SourcePosition::new(1, 1)];
        config.files = vec![PathBuf::from("a.ets")];
        config.mode = hapx_debug::RunMode::Compare;
        config.timeout_ms = if mode == "timeout" { 150 } else { 2_000 };
        config.toolchain = Some(ToolchainLaunch {
            record: ToolchainRecord {
                name: "mock-toolchain".to_owned(),
                kind: "ide".to_owned(),
                version: "api-6.0 ide-1.0".to_owned(),
                root: fixture.project.clone(),
                sdk: "6.0".to_owned(),
                sdk_root: fixture.project.clone(),
                node: mock_binary(),
                ace_server_entry: entry,
            },
            program: wrapper,
            args: Vec::new(),
        });
        let (outcome, records) = run(config);
        assert_eq!(outcome.summary.status, "failed", "{mode}");
        assert_eq!(outcome.summary.correctness.status, "failed", "{mode}");
        let hover = &results(&records, "textDocument/hover")[0];
        assert_eq!(hover.status, ResultStatus::Completed, "{mode}");
        let compare = hover.compare.as_ref().unwrap();
        assert_eq!(compare.verdict, "reference_failed", "{mode}");
        assert_eq!(outcome.summary.counts.agree, 0, "{mode}");
        let error = compare.official_error.as_ref().unwrap();
        assert!(
            error.source == "timeout" || error.source == "crash",
            "{mode}: {}",
            error.source
        );
    }
}

#[test]
fn a_change_to_an_unrequested_file_is_detected_before_the_official_replay() {
    let fixture = fixture("mutate_file", &[("a.ets", "let value = 1;\n")]);
    let entry = fixture.project.join("ace-server.js");
    std::fs::write(&entry, "// official entry fixture\n").unwrap();
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    config.mode = hapx_debug::RunMode::Compare;
    config.toolchain = Some(ToolchainLaunch {
        record: ToolchainRecord {
            name: "mock-toolchain".to_owned(),
            kind: "ide".to_owned(),
            version: "api-6.0 ide-1.0".to_owned(),
            root: fixture.project.clone(),
            sdk: "6.0".to_owned(),
            sdk_root: fixture.project.clone(),
            node: mock_binary(),
            ace_server_entry: entry,
        },
        program: mock_binary(),
        args: vec!["serve".to_owned()],
    });
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "failed");
    assert!(outcome.summary.input_changed);
    assert!(outcome.summary.inventory_recheck_ms.is_some());
    assert_eq!(outcome.summary.correctness.status, "failed");
    let hover = &results(&records, "textDocument/hover")[0];
    assert_eq!(hover.status, ResultStatus::Completed);
    let compare = hover.compare.as_ref().unwrap();
    assert_eq!(compare.verdict, "reference_failed");
    assert!(
        records.iter().all(|record| match record {
            Record::Session(session) => session.server != "official",
            _ => true,
        }),
        "no official process starts after input drift"
    );
}

#[test]
fn resume_refuses_to_change_comparison_mode() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let entry = fixture.project.join("ace-server.js");
    std::fs::write(&entry, "// official entry fixture\n").unwrap();
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    config.mode = hapx_debug::RunMode::Compare;
    config.toolchain = Some(ToolchainLaunch {
        record: ToolchainRecord {
            name: "mock-toolchain".to_owned(),
            kind: "ide".to_owned(),
            version: "api-6.0 ide-1.0".to_owned(),
            root: fixture.project.clone(),
            sdk: "6.0".to_owned(),
            sdk_root: fixture.project.clone(),
            node: mock_binary(),
            ace_server_entry: entry,
        },
        program: mock_binary(),
        args: vec!["serve".to_owned()],
    });
    let (first, _) = run(config.clone());
    assert_eq!(first.summary.status, "complete");
    let mut resumed = config;
    resumed.resume = true;
    resumed.mode = hapx_debug::RunMode::Native;
    resumed.toolchain = None;
    let error = run::run(resumed).unwrap_err();
    assert!(format!("{error:#}").contains("resume refused"));
}

#[test]
fn resume_keeps_the_denominator_without_requesting_completed_cases_again() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut first_config = config(&fixture, &["textDocument/hover", "textDocument/references"]);
    first_config.at = vec![SourcePosition::new(1, 1)];
    first_config.files = vec![PathBuf::from("a.ets")];
    let first = first_config.clone();
    let (first_outcome, first_records) = run(first);
    let total = first_outcome.summary.denominators.total_cases;
    assert!(total > 0);
    assert_eq!(first_outcome.summary.status, "complete");
    let first_results = first_records
        .iter()
        .filter(|record| matches!(record, Record::Result(_)))
        .count();

    let mut second_config = first_config;
    second_config.resume = true;
    let (second_outcome, second_records) = run(second_config);
    assert_eq!(second_outcome.summary.status, "complete");
    assert_eq!(second_outcome.summary.resume.skipped, total);
    assert!(second_outcome.summary.resume.previously_completed >= total);
    assert_eq!(second_outcome.summary.counts.completed, total);
    let second_results = second_records
        .iter()
        .filter(|record| matches!(record, Record::Result(_)))
        .count();
    assert_eq!(
        second_results, first_results,
        "resume appends no duplicate result lines"
    );
}

#[test]
fn not_run_from_a_budget_stop_is_re_executed_when_resume_raises_the_budget() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut first_config = config(&fixture, &["textDocument/hover"]);
    first_config.at = vec![SourcePosition::new(1, 1)];
    first_config.files = vec![PathBuf::from("a.ets")];
    first_config.request_budget = Some(0);
    let (first, _) = run(first_config.clone());
    assert_eq!(first.summary.status, "partial");
    assert_eq!(first.summary.counts.not_run, 1);
    assert_eq!(first.summary.budget.requests_used, 0);

    let mut second_config = first_config;
    second_config.request_budget = Some(10);
    second_config.resume = true;
    let (second, records) = run(second_config.clone());
    assert_eq!(second.summary.status, "complete");
    assert_eq!(second.summary.counts.completed, 1);
    assert_eq!(second.summary.counts.not_run, 0);
    assert_eq!(second.summary.counts.total_results, 1);
    assert_eq!(second.summary.resume.skipped, 0);
    assert_eq!(second.summary.budget.requests_used, 1);
    let header = run_record(&records);
    assert_eq!(header.resume.skipped, 0);

    // The report now contains not_run followed by completed for the same case;
    // the reader takes the last line and does not double-count it.
    let loaded = jsonl::load_resume(first.report.as_ref().unwrap()).unwrap();
    assert_eq!(
        loaded
            .records
            .values()
            .filter(|record| record.status == ResultStatus::Completed)
            .count(),
        1
    );

    second_config.resume = true;
    let (third, _) = run(second_config);
    assert_eq!(third.summary.status, "complete");
    assert_eq!(third.summary.counts.completed, 1);
    assert_eq!(third.summary.counts.total_results, 1);
    assert_eq!(third.summary.resume.skipped, 1);
    assert_eq!(third.summary.budget.requests_used, 0);
}

#[test]
fn drift_finalization_restores_null_results_and_their_normalized_values() {
    let fixture = fixture("mutate_null", &[("a.ets", "let value = 1;\n")]);
    let entry = fixture.project.join("ace-server.js");
    std::fs::write(&entry, "// official entry fixture\n").unwrap();
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    config.mode = hapx_debug::RunMode::Compare;
    config.toolchain = Some(ToolchainLaunch {
        record: ToolchainRecord {
            name: "mock-toolchain".to_owned(),
            kind: "ide".to_owned(),
            version: "api-6.0 ide-1.0".to_owned(),
            root: fixture.project.clone(),
            sdk: "6.0".to_owned(),
            sdk_root: fixture.project.clone(),
            node: mock_binary(),
            ace_server_entry: entry,
        },
        program: mock_binary(),
        args: vec!["serve".to_owned()],
    });
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "failed");
    assert!(outcome.summary.input_changed);
    let hover = &results(&records, "textDocument/hover")[0];
    assert_eq!(hover.status, ResultStatus::Completed);
    assert!(hover.result_present);
    assert!(hover.result.is_none(), "JSON null restores as no value");
    assert!(hover.normalized_result_present);
    assert!(hover.normalized_result.is_none());
    assert_eq!(
        hover.normalization_version,
        "unordered-collections-and-diagnostic-tokens-v2"
    );
    assert!(hover.compare.is_some());
}

#[test]
fn an_old_range_record_without_source_end_fails_only_that_reference() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = compare_config(
        &fixture,
        &["textDocument/codeAction", "textDocument/rename"],
    );
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (first, _) = run(config.clone());
    assert_eq!(first.summary.status, "partial");
    let report = first.report.clone().unwrap();
    let spool = measured_spool(&report);
    assert!(spool.exists());

    // Simulate a pre-sourceEnd v1 spool, then an unfinalized report.
    let text = std::fs::read_to_string(&spool).unwrap();
    let rewritten: String = text
        .lines()
        .map(|line| {
            let mut value: serde_json::Value = serde_json::from_str(line).unwrap();
            if value["method"] == "textDocument/codeAction" {
                value.as_object_mut().unwrap().remove("sourceEnd");
            }
            format!("{value}\n")
        })
        .collect();
    std::fs::write(&spool, rewritten).unwrap();
    let report_text = std::fs::read_to_string(&report).unwrap();
    let run_line = report_text.lines().next().unwrap();
    std::fs::write(&report, format!("{run_line}\n")).unwrap();

    let mut resumed = config;
    resumed.resume = true;
    let (outcome, records) = run(resumed);
    assert_eq!(outcome.summary.status, "failed");
    let action = &results(&records, "textDocument/codeAction")[0];
    let compare = action.compare.as_ref().unwrap();
    assert_eq!(compare.verdict, "reference_failed");
    assert!(
        compare
            .official_error
            .as_ref()
            .unwrap()
            .message
            .contains("no sourceEnd")
    );
    assert_eq!(
        results(&records, "textDocument/rename")[0].status,
        ResultStatus::Unsupported,
        "other cases continue"
    );
}

#[test]
fn compare_resume_reuses_the_measured_spool_without_duplicate_results() {
    let fixture = fixture(
        "normal",
        &[("a.ets", "let value = 1;\n"), ("b.ets", "let other = 2;\n")],
    );
    let mut config = compare_config(&fixture, &["textDocument/hover", "textDocument/rename"]);
    config.points = vec![SourcePoint::new("a.ets", SourcePosition::new(1, 1))];
    let (first, _) = run(config.clone());
    let total = first.summary.denominators.total_cases;
    assert!(total > 1);
    assert_eq!(first.summary.status, "partial");
    let spool = measured_spool(&first.report.clone().unwrap());
    assert!(spool.exists(), "a partial run keeps the measured spool");
    assert_eq!(
        jsonl::load(&spool).unwrap().records.len() as u64,
        total,
        "the measured spool has one terminal record per case"
    );
    let first_lines = std::fs::read_to_string(first.report.as_ref().unwrap())
        .unwrap()
        .lines()
        .filter(|line| line.contains("\"type\":\"result\""))
        .count();
    assert_eq!(first_lines as u64, total);

    // A crash between the measured pass and the official replay leaves a
    // half-written spool line; resume must ignore and truncate it.
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&spool)
        .unwrap();
    use std::io::Write as _;
    file.write_all(br#"{"schema":"hapx-debug/lsp","schemaVersion":1,"type":"resu"#)
        .unwrap();
    drop(file);

    let mut resumed = config;
    resumed.resume = true;
    let (second, records) = run(resumed);
    assert_eq!(second.summary.status, "partial");
    assert_eq!(second.summary.counts.total_results, total);
    let _ = second.summary.counts.completed;
    let result_lines = records
        .iter()
        .filter(|record| matches!(record, Record::Result(_)))
        .count();
    assert_eq!(
        result_lines as u64, total,
        "resume did not duplicate results"
    );
    assert_eq!(jsonl::load(&spool).unwrap().truncated_tail_bytes, 0);
}

#[test]
fn compare_resume_replays_spooled_but_unfinalized_cases() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = compare_config(
        &fixture,
        &[
            "textDocument/hover",
            "textDocument/references",
            "textDocument/rename",
        ],
    );
    config.points = vec![SourcePoint::new("a.ets", SourcePosition::new(1, 1))];
    let (first, _) = run(config.clone());
    let total = first.summary.denominators.total_cases;
    let report = first.report.clone().unwrap();
    // Simulate a crash after the measured spool was durable but before the
    // final result lines: keep only the run header in the report.
    let text = std::fs::read_to_string(&report).unwrap();
    let run_line = text.lines().next().unwrap();
    std::fs::write(&report, format!("{run_line}\n")).unwrap();
    let mut resumed = config;
    resumed.resume = true;
    let (second, records) = run(resumed);
    assert_eq!(second.summary.status, "partial");
    assert_eq!(second.summary.counts.total_results, total);
    let results = records
        .iter()
        .filter(|record| matches!(record, Record::Result(_)))
        .count();
    assert_eq!(
        results as u64, total,
        "unfinalized spooled cases are replayed"
    );
    assert_eq!(
        second.summary.counts.compared,
        second.summary.counts.completed
    );
}

fn has_tool_output_exclusion(header: &RunRecord, sample: &str) -> bool {
    header.project.excluded.iter().any(|exclusion| {
        exclusion.reason == "tool-output" && exclusion.samples.iter().any(|path| path == sample)
    })
}

#[test]
fn an_output_report_inside_the_project_is_not_part_of_the_snapshot() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let report = fixture.project.join("report.jsonl");
    config.output = Some(report.clone());
    let (outcome, records) = run(config.clone());
    assert_eq!(outcome.summary.status, "complete");
    assert!(!outcome.summary.input_changed);
    assert!(report.exists());
    let header = run_record(&records);
    assert_eq!(
        header.project.total_files, 2,
        "a.ets and mock-mode.txt are frozen; the report is not"
    );
    assert_eq!(header.project.selected_files, 1);
    assert!(
        !has_tool_output_exclusion(header, "report.jsonl"),
        "the report did not exist during the initial walk"
    );

    // A resumed run with the report already present keeps the same snapshot.
    let mut resumed = config;
    resumed.resume = true;
    let (second, resumed_records) = run(resumed);
    assert_eq!(second.summary.status, "complete");
    assert_eq!(second.summary.resume.skipped, 1);
    assert!(!second.summary.input_changed);
    let resumed_header = resumed_records
        .iter()
        .rev()
        .find_map(|record| match record {
            Record::Run(run) => Some(run.as_ref()),
            _ => None,
        })
        .expect("the resumed run header");
    assert_eq!(resumed_header.project.total_files, 2);
    assert!(has_tool_output_exclusion(resumed_header, "report.jsonl"));
}

#[test]
fn an_output_report_inside_the_project_does_not_block_compare() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = compare_config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let report = fixture.project.join("compare-report.jsonl");
    config.output = Some(report.clone());
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "complete");
    assert!(!outcome.summary.input_changed);
    assert_eq!(outcome.summary.counts.agree, 1);
    let hover = &results(&records, "textDocument/hover")[0];
    assert_eq!(hover.compare.as_ref().unwrap().verdict, "agree");
    assert!(report.exists());
    assert!(!measured_spool(&report).exists());
    let header = run_record(&records);
    assert!(
        header
            .project
            .excluded
            .iter()
            .all(|exclusion| exclusion.reason != "tool-output"),
        "neither the report nor the spool existed at the initial walk"
    );
}

#[test]
fn an_output_report_inside_the_project_is_never_a_selection_target() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let report = fixture.project.join("report.jsonl");
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    config.output = Some(report.clone());
    let (first, _) = run(config.clone());
    assert_eq!(first.summary.status, "complete");

    let mut second = config.clone();
    second.resume = false;
    let (second, records) = run(second);
    assert_eq!(second.summary.status, "complete");
    let header = run_record(&records);
    assert_eq!(header.project.total_files, 2);
    assert_eq!(header.project.selected_files, 1);
    assert!(has_tool_output_exclusion(header, "report.jsonl"));
    assert!(!results(&records, "textDocument/hover").is_empty());

    let mut explicit = config;
    explicit.files = vec![PathBuf::from("report.jsonl")];
    explicit.points.clear();
    explicit.at.clear();
    let error = run::run(explicit).unwrap_err();
    assert!(
        format!("{error:#}").contains("not a request target"),
        "{error:#}"
    );
}

#[test]
fn a_relative_output_resolves_against_the_current_directory() {
    let _lock = CWD_LOCK.lock().unwrap();
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let sub = fixture.project.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let previous = std::env::current_dir().unwrap();
    std::env::set_current_dir(&sub).unwrap();
    let _guard = CwdGuard(previous);

    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    config.output = Some(PathBuf::from("report.jsonl"));
    let (first, _) = run(config.clone());
    assert_eq!(first.summary.status, "complete");
    assert!(!first.summary.input_changed);
    assert!(sub.join("report.jsonl").exists());

    config.resume = true;
    let (second, records) = run(config);
    assert_eq!(second.summary.status, "complete");
    assert!(!second.summary.input_changed);
    let header = records
        .iter()
        .rev()
        .find_map(|record| match record {
            Record::Run(run) => Some(run.as_ref()),
            _ => None,
        })
        .unwrap();
    assert!(has_tool_output_exclusion(header, "sub/report.jsonl"));
}

#[test]
fn a_relative_output_outside_the_project_does_not_enter_the_snapshot() {
    let _lock = CWD_LOCK.lock().unwrap();
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let outside = tempfile::tempdir().unwrap();
    let previous = std::env::current_dir().unwrap();
    std::env::set_current_dir(outside.path()).unwrap();
    let _guard = CwdGuard(previous);

    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    config.output = Some(PathBuf::from("report.jsonl"));
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "complete");
    assert!(!outcome.summary.input_changed);
    assert!(outside.path().join("report.jsonl").exists());
    assert!(
        run_record(&records)
            .project
            .excluded
            .iter()
            .all(|exclusion| exclusion.reason != "tool-output")
    );
}

#[test]
fn an_output_report_outside_the_project_has_no_tool_output_exclusion() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let outside = tempfile::tempdir().unwrap();
    let report = outside.path().join("outside.jsonl");
    config.output = Some(report);
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "complete");
    assert!(!outcome.summary.input_changed);
    let header = run_record(&records);
    assert!(
        header
            .project
            .excluded
            .iter()
            .all(|exclusion| exclusion.reason != "tool-output")
    );
}

#[test]
fn a_complete_compare_run_removes_its_measured_spool_and_resume_reports_skips() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = compare_config(&fixture, &["textDocument/hover"]);
    config.points = vec![SourcePoint::new("a.ets", SourcePosition::new(1, 1))];
    let (first, _) = run(config.clone());
    assert_eq!(first.summary.status, "complete");
    let spool = measured_spool(first.report.as_ref().unwrap());
    assert!(!spool.exists(), "a complete run deletes the measured spool");
    let total = first.summary.denominators.total_cases;
    let mut resumed = config;
    resumed.resume = true;
    let (second, records) = run(resumed);
    assert_eq!(second.summary.status, "complete");
    let run = records
        .iter()
        .rev()
        .find_map(|record| match record {
            Record::Run(run) => Some(run.as_ref()),
            _ => None,
        })
        .expect("the resumed run header");
    assert_eq!(run.resume.skipped, total);
    assert_eq!(second.summary.resume.skipped, total);
    assert_eq!(second.summary.counts.total_results, total);
}

#[test]
fn compare_resume_refuses_a_spool_from_a_different_plan() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = compare_config(&fixture, &["textDocument/hover", "textDocument/rename"]);
    config.points = vec![SourcePoint::new("a.ets", SourcePosition::new(1, 1))];
    let (first, _) = run(config.clone());
    let spool = measured_spool(first.report.as_ref().unwrap());
    let text = std::fs::read_to_string(&spool).unwrap();
    let corrupted = text.replace(&first.run_id, &"0".repeat(64));
    assert_ne!(text, corrupted);
    std::fs::write(&spool, corrupted).unwrap();
    let mut resumed = config;
    resumed.resume = true;
    let error = run::run(resumed).unwrap_err();
    assert!(format!("{error:#}").contains("measured spool belongs to plan"));
}

#[cfg(unix)]
#[test]
fn range_official_params_use_range_only_and_are_rebuilt_in_the_official_encoding() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = fixture("normal", &[("a.ets", "😀\n")]);
    let entry = fixture.project.join("ace-server.js");
    std::fs::write(&entry, "// official entry fixture\n").unwrap();
    let official_directory = fixture.project.parent().unwrap().join("official");
    std::fs::create_dir_all(&official_directory).unwrap();
    std::fs::write(official_directory.join("mock-mode.txt"), "utf8_params").unwrap();
    let wrapper = fixture.project.parent().unwrap().join("official-server");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\ncd \"{}\"\nexec \"{}\" serve\n",
            official_directory.display(),
            mock_binary().display()
        ),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&wrapper).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions).unwrap();

    let mut config = config(&fixture, &["textDocument/codeAction"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    config.mode = hapx_debug::RunMode::Compare;
    config.toolchain = Some(ToolchainLaunch {
        record: ToolchainRecord {
            name: "mock-toolchain".to_owned(),
            kind: "ide".to_owned(),
            version: "api-6.0 ide-1.0".to_owned(),
            root: fixture.project.clone(),
            sdk: "6.0".to_owned(),
            sdk_root: fixture.project.clone(),
            node: mock_binary(),
            ace_server_entry: entry,
        },
        program: wrapper,
        args: Vec::new(),
    });
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.denominators.range_cases, 1);
    let action = &results(&records, "textDocument/codeAction")[0];
    assert_eq!(action.granularity, "range");
    // Measured request used UTF-16: the emoji is 2 units, end at character 2.
    assert_eq!(
        action.params["range"]["end"],
        serde_json::json!({ "line": 0, "character": 2 })
    );
    let compare = action.compare.as_ref().unwrap();
    let received = &compare.official_result.as_ref().unwrap()["received"];
    assert!(received.get("range").is_some());
    assert!(
        received.get("position").is_none(),
        "codeAction official params must not carry position: {received}"
    );
    // Official negotiated UTF-8: the same scalar end is 4 bytes.
    assert_eq!(
        received["range"]["end"],
        serde_json::json!({ "line": 0, "character": 4 })
    );
    assert_eq!(received["context"]["diagnostics"], serde_json::json!([]));
    assert_eq!(compare.official_encoding.as_deref(), Some("utf-8"));
}

#[test]
fn resume_refuses_a_changed_project_fingerprint() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (first, _) = run(config.clone());
    assert_eq!(first.summary.status, "complete");
    std::fs::write(fixture.project.join("late.ets"), "let late = 1;\n").unwrap();
    config.resume = true;
    let error = run::run(config).unwrap_err();
    assert!(format!("{error:#}").contains("fingerprint"));
}

#[cfg(unix)]
#[test]
fn resume_refuses_a_different_measured_binary() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (first, _) = run(config.clone());
    assert_eq!(first.summary.status, "complete");
    let wrapper = fixture.project.parent().unwrap().join("other-server");
    std::fs::write(
        &wrapper,
        format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", mock_binary().display()),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&wrapper).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions).unwrap();
    config.server = Some(wrapper);
    config.resume = true;
    let error = run::run(config).unwrap_err();
    assert!(format!("{error:#}").contains("backend binary changed"));
}

#[test]
fn resume_refuses_a_different_shard() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (first, _) = run(config.clone());
    assert_eq!(first.summary.status, "complete");
    config.shard = ShardRecord { index: 1, count: 2 };
    config.resume = true;
    let error = run::run(config).unwrap_err();
    assert!(format!("{error:#}").contains("resume refused: the report is shard"));
}

#[test]
fn resume_refuses_a_different_official_toolchain_entry() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = compare_config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (first, _) = run(config.clone());
    assert_eq!(first.summary.status, "complete");
    let other = fixture.project.parent().unwrap().join("other-entry.js");
    std::fs::write(&other, "// another entry\n").unwrap();
    config.toolchain.as_mut().unwrap().record.ace_server_entry = other;
    config.resume = true;
    let error = run::run(config).unwrap_err();
    assert!(format!("{error:#}").contains("backend entry changed"));
}

#[test]
fn resume_refuses_a_report_without_a_run_header() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (first, _) = run(config.clone());
    let report = first.report.as_ref().unwrap();
    let text = std::fs::read_to_string(report).unwrap();
    let result_only: String = text
        .lines()
        .filter(|line| line.contains("\"type\":\"result\""))
        .map(|line| format!("{line}\n"))
        .collect();
    assert!(!result_only.is_empty());
    std::fs::write(report, result_only).unwrap();
    config.resume = true;
    let error = run::run(config).unwrap_err();
    assert!(format!("{error:#}").contains("no run header"));
}

#[cfg(unix)]
#[test]
fn a_resumed_initialize_failure_appends_and_keeps_old_results() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(
        &fixture,
        &["textDocument/references?includeDeclaration=true"],
    );
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    // The measured server is the same file in both runs; an external state
    // file (outside the project) makes its second start fail initialize, so
    // the server identity stays equal while the process fails.
    let state = fixture.project.parent().unwrap().join("stop-serving");
    let server = fixture.project.parent().unwrap().join("flaky-server");
    std::fs::write(
        &server,
        format!(
            "#!/bin/sh\nif [ -f \"{}\" ]; then exit 1; fi\nexec \"{}\" \"$@\"\n",
            state.display(),
            mock_binary().display()
        ),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&server).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&server, permissions).unwrap();
    config.server = Some(server);
    let (first, _) = run(config.clone());
    assert_eq!(first.summary.status, "complete");
    let report = first.report.as_ref().unwrap();
    let before = std::fs::read_to_string(report).unwrap();
    let before_results = before
        .lines()
        .filter(|line| line.contains("\"type\":\"result\""))
        .count();
    let before_lines = before.lines().count();
    let prior_run: serde_json::Value = before
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .find(|record: &serde_json::Value| record["type"] == "run")
        .unwrap();
    let prior_run_id = prior_run["runId"].as_str().unwrap().to_owned();

    std::fs::write(&state, "stop").unwrap();
    config.resume = true;
    let error = run::run(config).unwrap_err();
    assert!(format!("{error:#}").contains("initialize"));

    let after = std::fs::read_to_string(report).unwrap();
    assert_eq!(
        after
            .lines()
            .filter(|line| line.contains("\"type\":\"result\""))
            .count(),
        before_results,
        "old result rows survive a failed resumed initialize"
    );
    assert!(
        after.lines().count() > before_lines,
        "failed run appended rows"
    );
    let appended_run: serde_json::Value = after
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|record| record["type"] == "run")
        .expect("the appended failed run header");
    let last_summary = after
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|record| record["type"] == "summary")
        .expect("a failed summary");
    assert_eq!(last_summary["status"], "failed");
    for record in [&appended_run, &last_summary] {
        assert_eq!(record["resume"]["previousRunId"], prior_run_id);
        assert_eq!(record["resume"]["previouslyCompleted"], 1);
        assert_eq!(record["resume"]["skipped"], 1);
        assert_eq!(record["resume"]["truncatedTailBytes"], 0);
        assert_eq!(record["resume"]["enabled"], true);
    }
}

#[cfg(unix)]
#[test]
fn a_resumed_initialize_failure_is_refused_before_writing_when_the_report_has_no_header() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (first, _) = run(config.clone());
    let report = first.report.as_ref().unwrap();
    let text = std::fs::read_to_string(report).unwrap();
    let result_only: String = text
        .lines()
        .filter(|line| line.contains("\"type\":\"result\""))
        .map(|line| format!("{line}\n"))
        .collect();
    std::fs::write(report, &result_only).unwrap();
    let bad = fixture.project.parent().unwrap().join("bad-server-header");
    write_exit_server(&bad);
    config.server = Some(bad);
    config.resume = true;
    let error = run::run(config).unwrap_err();
    assert!(format!("{error:#}").contains("no run header"));
    assert_eq!(std::fs::read_to_string(report).unwrap(), result_only);
}

#[cfg(unix)]
#[test]
fn a_resumed_initialize_failure_is_refused_before_writing_when_the_plan_changed() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (first, _) = run(config.clone());
    let report = first.report.as_ref().unwrap();
    let before = std::fs::read_to_string(report).unwrap();
    let bad = fixture.project.parent().unwrap().join("bad-server-plan");
    write_exit_server(&bad);
    config.server = Some(bad);
    config.methods = vec![parse_method("textDocument/definition").unwrap()];
    config.resume = true;
    let error = run::run(config).unwrap_err();
    assert!(format!("{error:#}").contains("plan"), "{error:#}");
    assert_eq!(std::fs::read_to_string(report).unwrap(), before);
}

#[cfg(unix)]
#[test]
fn a_resumed_initialize_failure_is_refused_before_writing_when_the_binary_changed() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (first, _) = run(config.clone());
    let report = first.report.as_ref().unwrap();
    let before = std::fs::read_to_string(report).unwrap();
    let bad = fixture
        .project
        .parent()
        .unwrap()
        .join("bad-server-identity");
    write_exit_server(&bad);
    config.server = Some(bad);
    config.resume = true;
    let error = run::run(config).unwrap_err();
    assert!(format!("{error:#}").contains("backend binary changed"));
    assert_eq!(std::fs::read_to_string(report).unwrap(), before);
}

#[cfg(unix)]
fn write_exit_server(path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::write(path, "#!/bin/sh\nexit 1\n").unwrap();
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).unwrap();
}

fn strip_method_requests(report: &Path) {
    let text = std::fs::read_to_string(report).unwrap();
    let rewritten: String = text
        .lines()
        .map(|line| {
            let mut value: serde_json::Value = serde_json::from_str(line).unwrap();
            if value["type"] == "run" {
                value
                    .as_object_mut()
                    .unwrap()
                    .get_mut("plan")
                    .and_then(serde_json::Value::as_object_mut)
                    .unwrap()
                    .remove("methodRequests");
            }
            format!("{value}\n")
        })
        .collect();
    std::fs::write(report, rewritten).unwrap();
}

#[cfg(unix)]
#[test]
fn a_failed_start_without_method_requests_is_refused() {
    use std::os::unix::fs::PermissionsExt;

    for current_method in [
        "textDocument/references",
        "textDocument/references?includeDeclaration=true",
    ] {
        let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
        let state = fixture.project.parent().unwrap().join("stop-old-v1");
        let server = fixture.project.parent().unwrap().join("flaky-old-v1");
        std::fs::write(
            &server,
            format!(
                "#!/bin/sh\nif [ -f \"{}\" ]; then exit 1; fi\nexec \"{}\" \"$@\"\n",
                state.display(),
                mock_binary().display()
            ),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&server).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&server, permissions).unwrap();

        let mut config = config(
            &fixture,
            &["textDocument/references?includeDeclaration=true"],
        );
        config.server = Some(server);
        config.at = vec![SourcePosition::new(1, 1)];
        config.files = vec![PathBuf::from("a.ets")];
        let (first, _) = run(config.clone());
        assert_eq!(first.summary.status, "complete");
        let report = first.report.as_ref().unwrap();
        strip_method_requests(report);
        let before = std::fs::read(report).unwrap();

        std::fs::write(&state, "stop").unwrap();
        config.methods = vec![parse_method(current_method).unwrap()];
        config.resume = true;
        let error = run::run(config).unwrap_err();
        assert!(
            format!("{error:#}").contains("methodRequests"),
            "{current_method}: {error:#}"
        );
        assert_eq!(std::fs::read(report).unwrap(), before, "{current_method}");
    }
}

#[test]
fn a_normal_resume_without_method_requests_still_uses_the_rebuilt_run_id() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(
        &fixture,
        &["textDocument/references?includeDeclaration=true"],
    );
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (first, _) = run(config.clone());
    assert_eq!(first.summary.status, "complete");
    let report = first.report.as_ref().unwrap();
    strip_method_requests(report);
    config.resume = true;
    let (second, _) = run(config);
    assert_eq!(second.summary.status, "complete");
    assert_eq!(second.summary.resume.skipped, 1);
}

#[cfg(unix)]
#[test]
fn resume_refuses_a_method_query_change_before_a_failed_initialize_writes() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let state = fixture.project.parent().unwrap().join("stop-serving-query");
    let server = fixture.project.parent().unwrap().join("flaky-query-server");
    std::fs::write(
        &server,
        format!(
            "#!/bin/sh\nif [ -f \"{}\" ]; then exit 1; fi\nexec \"{}\" \"$@\"\n",
            state.display(),
            mock_binary().display()
        ),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&server).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&server, permissions).unwrap();

    let mut config = config(
        &fixture,
        &["textDocument/references?includeDeclaration=true"],
    );
    config.server = Some(server);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (first, _) = run(config.clone());
    assert_eq!(first.summary.status, "complete");
    let report = first.report.as_ref().unwrap();
    let before = std::fs::read_to_string(report).unwrap();

    std::fs::write(&state, "stop").unwrap();
    config.methods =
        vec![parse_method("textDocument/references?includeDeclaration=false").unwrap()];
    config.resume = true;
    let error = run::run(config).unwrap_err();
    assert!(format!("{error:#}").contains("plan"), "{error:#}");
    assert_eq!(std::fs::read_to_string(report).unwrap(), before);
}

#[test]
fn a_refused_resume_leaves_a_half_written_tail_untouched() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (first, _) = run(config.clone());
    let report = first.report.as_ref().unwrap();
    {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(report)
            .unwrap();
        file.write_all(br#"{"schema":"hapx-debug/lsp","schemaVersion":1,"type":"resu"#)
            .unwrap();
    }
    let before = std::fs::read(report).unwrap();
    // Different plan: a refused resume must not truncate the tail.
    config.methods = vec![parse_method("textDocument/definition").unwrap()];
    config.resume = true;
    let error = run::run(config).unwrap_err();
    assert!(format!("{error:#}").contains("plan"));
    assert_eq!(std::fs::read(report).unwrap(), before);
}

#[cfg(unix)]
#[test]
fn a_refused_resume_with_a_different_server_keeps_the_half_tail() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (first, _) = run(config.clone());
    let report = first.report.as_ref().unwrap();
    {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(report)
            .unwrap();
        file.write_all(br#"{"schema":"hapx-debug/lsp","schemaVersion":1,"type":"resu"#)
            .unwrap();
    }
    let before = std::fs::read(report).unwrap();
    let wrapper = fixture.project.parent().unwrap().join("other-server-tail");
    std::fs::write(
        &wrapper,
        format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", mock_binary().display()),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&wrapper).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions).unwrap();
    config.server = Some(wrapper);
    config.resume = true;
    let error = run::run(config).unwrap_err();
    assert!(format!("{error:#}").contains("backend binary changed"));
    assert_eq!(std::fs::read(report).unwrap(), before);
}

#[test]
fn a_compare_toolchain_failure_resume_does_not_touch_the_report() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (first, _) = run(config.clone());
    let report = first.report.as_ref().unwrap();
    {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(report)
            .unwrap();
        file.write_all(br#"{"schema":"hapx-debug/lsp","schemaVersion":1,"type":"resu"#)
            .unwrap();
    }
    let before = std::fs::read(report).unwrap();
    config.mode = hapx_debug::RunMode::Compare;
    config.toolchain = None;
    config.toolchain_failure = Some("toolchain is not registered".to_owned());
    config.resume = true;
    let error = run::run(config).unwrap_err();
    assert!(format!("{error:#}").contains("compare"));
    assert_eq!(std::fs::read(report).unwrap(), before);
}

#[test]
fn a_successful_resume_truncates_the_half_tail_only_after_validation() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (first, _) = run(config.clone());
    let report = first.report.clone().unwrap();
    {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&report)
            .unwrap();
        file.write_all(br#"{"schema":"hapx-debug/lsp","schemaVersion":1,"type":"resu"#)
            .unwrap();
    }
    config.resume = true;
    let (second, _) = run(config);
    assert_eq!(second.summary.status, "complete");
    let text = std::fs::read_to_string(&report).unwrap();
    assert!(!text.contains("\"type\":\"resu\""));
    assert_eq!(jsonl::load(&report).unwrap().truncated_tail_bytes, 0);
    assert_eq!(second.summary.resume.skipped, 1);
}

#[cfg(unix)]
#[test]
fn a_refused_resume_without_a_run_header_keeps_the_half_tail() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (first, _) = run(config.clone());
    let report = first.report.as_ref().unwrap();
    let text = std::fs::read_to_string(report).unwrap();
    let result_only: String = text
        .lines()
        .filter(|line| line.contains("\"type\":\"result\""))
        .map(|line| format!("{line}\n"))
        .collect();
    std::fs::write(
        report,
        format!("{result_only}{{\"schema\":\"hapx-debug/lsp\",\"schemaVersion\":1,\"type\":\"resu"),
    )
    .unwrap();
    let before = std::fs::read(report).unwrap();
    let bad = fixture.project.parent().unwrap().join("bad-server-tail");
    write_exit_server(&bad);
    config.server = Some(bad);
    config.resume = true;
    let error = run::run(config).unwrap_err();
    assert!(format!("{error:#}").contains("no run header"));
    assert_eq!(std::fs::read(report).unwrap(), before);
}

#[test]
fn resume_refuses_a_profile_only_change() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (first, _) = run(config.clone());
    assert_eq!(first.summary.status, "complete");
    config.server_profile = hapx_debug::identity::ProfileArgument::Release;
    config.resume = true;
    let error = run::run(config).unwrap_err();
    assert!(format!("{error:#}").contains("backend binary changed"));
}

#[test]
fn resume_refuses_a_toolchain_version_or_sdk_change() {
    for mutate in ["version", "sdk"] {
        let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
        let mut config = compare_config(&fixture, &["textDocument/hover"]);
        config.at = vec![SourcePosition::new(1, 1)];
        config.files = vec![PathBuf::from("a.ets")];
        let (first, _) = run(config.clone());
        assert_eq!(first.summary.status, "complete");
        {
            let record = &mut config.toolchain.as_mut().unwrap().record;
            if mutate == "version" {
                record.version = "api-9.9 ide-9.9".to_owned();
            } else {
                record.sdk = "9.9".to_owned();
            }
        }
        config.resume = true;
        let error = run::run(config).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("official toolchain version changed")
                || message.contains("official toolchain SDK changed"),
            "{mutate}: {message}"
        );
    }
}

#[cfg(unix)]
#[test]
fn resume_refuses_a_different_official_node_binary() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = compare_config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (first, _) = run(config.clone());
    assert_eq!(first.summary.status, "complete");
    let wrapper = fixture.project.parent().unwrap().join("other-node");
    std::fs::write(
        &wrapper,
        format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", mock_binary().display()),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&wrapper).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions).unwrap();
    config.toolchain.as_mut().unwrap().program = wrapper;
    config.resume = true;
    let error = run::run(config).unwrap_err();
    assert!(format!("{error:#}").contains("official backend binary changed"));
}

#[test]
fn a_file_budget_exclusion_is_visible_in_the_summary() {
    let fixture = fixture(
        "normal",
        &[("a.ets", "let value = 1;\n"), ("b.ets", "let other = 2;\n")],
    );
    let mut config = config(&fixture, &["textDocument/documentSymbol"]);
    config.files = vec![PathBuf::from("a.ets"), PathBuf::from("b.ets")];
    config.file_budget = Some(1);
    let (outcome, _) = run(config);
    assert_eq!(outcome.summary.budget.files_selected, 1);
    assert_eq!(outcome.summary.budget.files_excluded, 1);
    assert_eq!(outcome.summary.denominators.files, 1);
    assert!(
        outcome
            .summary
            .notes
            .iter()
            .any(|note| note.contains("file") || note.contains("budget"))
    );
}

#[test]
fn shards_partition_the_plan_and_reassemble_by_run_id() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut first = config(&fixture, &["textDocument/hover"]);
    first.points = vec![
        SourcePoint::new("a.ets", SourcePosition::new(1, 1)),
        SourcePoint::new("a.ets", SourcePosition::new(1, 5)),
    ];
    first.shard = ShardRecord { index: 1, count: 2 };
    let mut second = first.clone();
    second.shard = ShardRecord { index: 2, count: 2 };
    let (first_outcome, first_records) = run(first);
    let (second_outcome, second_records) = run(second);
    assert_eq!(first_outcome.run_id, second_outcome.run_id);
    assert_eq!(first_outcome.summary.status, "partial");
    assert_eq!(second_outcome.summary.status, "partial");
    let total = first_outcome.summary.denominators.total_cases;
    let first_ordinals: BTreeSet<u64> = first_records
        .iter()
        .filter_map(|record| match record {
            Record::Result(result) => Some(result.ordinal),
            _ => None,
        })
        .collect();
    let second_ordinals: BTreeSet<u64> = second_records
        .iter()
        .filter_map(|record| match record {
            Record::Result(result) => Some(result.ordinal),
            _ => None,
        })
        .collect();
    assert!(
        first_ordinals.is_disjoint(&second_ordinals),
        "shard case ordinal sets are disjoint"
    );
    let ordinals: BTreeSet<u64> = first_ordinals.union(&second_ordinals).copied().collect();
    assert_eq!(ordinals.len() as u64, total);
    assert_eq!(
        first_outcome.summary.shard,
        ShardRecord { index: 1, count: 2 }
    );
    assert_eq!(
        second_outcome.summary.shard,
        ShardRecord { index: 2, count: 2 }
    );
    let first_ids: BTreeSet<&str> = first_records
        .iter()
        .filter_map(|record| match record {
            Record::Result(result) => Some(result.case_id.as_str()),
            _ => None,
        })
        .collect();
    let second_ids: BTreeSet<&str> = second_records
        .iter()
        .filter_map(|record| match record {
            Record::Result(result) => Some(result.case_id.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        first_ids.is_disjoint(&second_ids),
        "shard caseId sets are disjoint"
    );
    assert_eq!(first_ids.union(&second_ids).count() as u64, total);
    assert_eq!(
        first_outcome.summary.counts.total_results + second_outcome.summary.counts.total_results,
        total
    );
}

#[test]
fn a_missing_file_is_a_usage_error_before_any_process_starts() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.files = vec![PathBuf::from("missing.ets")];
    let error = run::run(config).unwrap_err();
    assert!(format!("{error:#}").contains("does not exist"));
    assert!(
        !fixture.output.exists(),
        "no report is written for refused input"
    );
}

#[test]
fn a_report_is_schema_clean_jsonl_and_stdout_mode_is_never_used_here() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.at = vec![SourcePosition::new(1, 1)];
    config.files = vec![PathBuf::from("a.ets")];
    let (outcome, _) = run(config);
    assert!(outcome.report.is_some());
    let text = std::fs::read_to_string(outcome.report.as_ref().unwrap()).unwrap();
    assert!(text.ends_with('\n'));
    for line in text.lines() {
        let value: serde_json::Value = serde_json::from_str(line).expect("each line is JSON");
        assert_eq!(value["schema"], jsonl::SCHEMA);
        assert_eq!(value["schemaVersion"], jsonl::SCHEMA_VERSION);
        assert!(value["type"].is_string());
    }
    assert!(
        text.lines().all(|line| !line.contains("hapx-debug:")),
        "no diagnostics leak into the machine stream"
    );
    let _ = Path::new(".");
}

// ---------------------------------------------------------------------------
// Explicit-coordinate matrix
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn recording_wrapper(directory: &Path, name: &str, label: &str) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;

    let log = directory.join(format!("{name}.log"));
    let path = directory.join(name);
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\nprintf '%s\\n' '{label}' >> '{}'\nexec '{}' \"$@\"\n",
            log.display(),
            mock_binary().display()
        ),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&path, permissions).unwrap();
    (path, log)
}

#[cfg(unix)]
fn wrapper_log_lines(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn explicit_coordinates_generate_an_exact_position_matrix() {
    let fixture = fixture(
        "normal",
        &[
            ("a.ets", "let a = 1;\nlet b = 2;\n"),
            ("b.ets", "let c = 3;\n"),
        ],
    );
    let mut config = config(&fixture, &["textDocument/hover", "textDocument/references"]);
    config.points = vec![
        SourcePoint::new("a.ets", SourcePosition::new(1, 1)),
        SourcePoint::new("a.ets", SourcePosition::new(2, 5)),
        SourcePoint::new("b.ets", SourcePosition::new(1, 1)),
    ];
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "complete");
    assert_eq!(outcome.summary.denominators.positions, 3);
    assert_eq!(outcome.summary.denominators.position_cases, 6);
    assert_eq!(outcome.summary.denominators.total_cases, 6);
    assert_eq!(outcome.summary.counts.completed, 6);
    let file_results: Vec<&jsonl::ResultRecord> = records
        .iter()
        .filter_map(|record| match record {
            Record::Result(result) => Some(result.as_ref()),
            _ => None,
        })
        .collect();
    assert_eq!(file_results.len(), 6);
    assert_eq!(results(&records, "textDocument/hover").len(), 3);
    assert_eq!(results(&records, "textDocument/references").len(), 3);
    let second_line = file_results
        .iter()
        .find(|result| {
            result.file.as_deref() == Some("a.ets")
                && result.source_position == Some(SourcePosition::new(2, 5))
        })
        .expect("the second-line hover is planned");
    assert_eq!(second_line.method, "textDocument/hover");
    assert_eq!(
        second_line.protocol_position,
        Some(hapx_debug::coords::ProtocolPosition {
            line: 1,
            character: 4,
        })
    );
    assert!(file_results.iter().all(|result| {
        result.backend == "native"
            && result.source_position.is_some()
            && result.protocol_position.is_some()
    }));
}

#[test]
fn mixed_granularity_methods_use_their_own_denominators() {
    let fixture = fixture(
        "normal",
        &[
            ("a.ets", "let value = 1;\nlet other = 2;\n"),
            ("b.ets", "let c = 3;\n"),
        ],
    );
    let mut config = config(
        &fixture,
        &[
            "textDocument/hover",
            "textDocument/codeAction",
            "textDocument/documentSymbol",
            "workspace/symbol",
        ],
    );
    config.files = vec![PathBuf::from("a.ets"), PathBuf::from("b.ets")];
    config.points = vec![
        SourcePoint::new("a.ets", SourcePosition::new(1, 1)),
        SourcePoint::new("a.ets", SourcePosition::new(1, 8)),
        SourcePoint::new("b.ets", SourcePosition::new(1, 2)),
    ];
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "complete");
    assert_eq!(outcome.summary.denominators.positions, 3);
    assert_eq!(outcome.summary.denominators.position_cases, 3);
    assert_eq!(outcome.summary.denominators.range_cases, 2);
    assert_eq!(outcome.summary.denominators.document_cases, 2);
    assert_eq!(outcome.summary.denominators.workspace_cases, 1);
    assert_eq!(outcome.summary.denominators.total_cases, 8);
    let document = results(&records, "textDocument/documentSymbol");
    assert_eq!(document.len(), 2);
    assert!(document.iter().all(|result| {
        result.granularity == "document"
            && result.source_position.is_none()
            && result.params.get("position").is_none()
    }));
    let workspace = results(&records, "workspace/symbol");
    assert_eq!(workspace.len(), 1);
    assert!(workspace[0].source_position.is_none());
    assert!(workspace[0].params.get("query").is_some());
    let ranges = results(&records, "textDocument/codeAction");
    assert_eq!(ranges.len(), 2);
    assert!(ranges.iter().all(|result| {
        result.granularity == "range"
            && result.source_position.is_some()
            && result.source_end.is_some()
    }));
}

#[test]
fn document_and_workspace_methods_need_no_coordinates() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut document_config = config(
        &fixture,
        &["textDocument/documentSymbol", "workspace/symbol"],
    );
    document_config.files = vec![PathBuf::from("a.ets")];
    let (outcome, records) = run(document_config);
    assert_eq!(outcome.summary.status, "complete");
    assert_eq!(outcome.summary.denominators.total_cases, 2);
    assert_eq!(outcome.summary.denominators.positions, 0);
    assert!(
        results(&records, "textDocument/documentSymbol")[0]
            .source_position
            .is_none()
    );

    let mut workspace_only = config(&fixture, &["workspace/symbol"]);
    workspace_only.files.clear();
    let (outcome, records) = run(workspace_only);
    assert_eq!(outcome.summary.status, "complete");
    assert_eq!(outcome.summary.denominators.total_cases, 1);
    assert_eq!(outcome.summary.denominators.files, 0);
    assert_eq!(results(&records, "workspace/symbol").len(), 1);
}

#[test]
fn duplicate_unicode_and_end_of_line_points_are_exact_and_deduplicated() {
    let fixture = fixture("normal", &[("a.ets", "a😀b\nlast")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.points = vec![
        SourcePoint::new("a.ets", SourcePosition::new(1, 4)),
        SourcePoint::new("a.ets", SourcePosition::new(1, 4)),
        SourcePoint::new("a.ets", SourcePosition::new(1, 2)),
        SourcePoint::new("a.ets", SourcePosition::new(2, 5)),
    ];
    let (outcome, records) = run(config);
    assert_eq!(outcome.summary.status, "complete");
    assert_eq!(outcome.summary.denominators.positions, 3);
    assert_eq!(outcome.summary.denominators.position_cases, 3);
    assert_eq!(outcome.summary.counts.completed, 3);
    let plan = run_record(&records).plan.clone();
    assert_eq!(plan.points.len(), 3);
    assert_eq!(
        plan.points[0],
        SourcePoint::new("a.ets", SourcePosition::new(1, 2))
    );
    assert_eq!(
        plan.points[1],
        SourcePoint::new("a.ets", SourcePosition::new(1, 4))
    );
    assert_eq!(
        plan.points[2],
        SourcePoint::new("a.ets", SourcePosition::new(2, 5))
    );
    let hovers = results(&records, "textDocument/hover");
    let emoji = hovers
        .iter()
        .find(|result| result.source_position == Some(SourcePosition::new(1, 2)))
        .unwrap();
    assert_eq!(emoji.protocol_position.unwrap().character, 1);
    let eol = hovers
        .iter()
        .find(|result| result.source_position == Some(SourcePosition::new(1, 4)))
        .unwrap();
    assert_eq!(eol.protocol_position.unwrap().character, 4);
    let eof = hovers
        .iter()
        .find(|result| result.source_position == Some(SourcePosition::new(2, 5)))
        .unwrap();
    assert_eq!(eof.protocol_position.unwrap().line, 1);
    assert_eq!(eof.protocol_position.unwrap().character, 4);
    assert!(
        outcome
            .summary
            .notes
            .iter()
            .any(|note| note.contains("duplicate explicit coordinate"))
    );
}

#[cfg(unix)]
#[test]
fn native_and_official_single_end_modes_start_only_their_backend() {
    let native_fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let (native, native_log) = recording_wrapper(
        native_fixture.project.parent().unwrap(),
        "native-only",
        "native",
    );
    let mut native_config = config(&native_fixture, &["textDocument/hover"]);
    native_config.server = Some(native);
    native_config.points = vec![SourcePoint::new("a.ets", SourcePosition::new(1, 1))];
    let (native_outcome, native_records) = run(native_config);
    assert_eq!(native_outcome.summary.status, "complete");
    assert_eq!(native_outcome.summary.mode, "native");
    assert_eq!(native_outcome.summary.backend, "native");
    assert_eq!(
        run_record(&native_records)
            .backends
            .iter()
            .map(|backend| backend.kind.as_str())
            .collect::<Vec<_>>(),
        ["native"]
    );
    assert!(
        wrapper_log_lines(&native_log)
            .iter()
            .all(|line| line == "native")
    );
    assert!(!wrapper_log_lines(&native_log).is_empty());
    assert!(
        session_events(&native_records, "spawn")
            .iter()
            .all(|event| event.server == "hapx")
    );
    assert!(
        results(&native_records, "textDocument/hover")
            .iter()
            .all(|result| result.backend == "native")
    );

    let official_fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let (official, official_log) = recording_wrapper(
        official_fixture.project.parent().unwrap(),
        "official-only",
        "official",
    );
    let entry = official_fixture.project.join("ace-server.js");
    std::fs::write(&entry, "// official entry fixture\n").unwrap();
    let mut official_config = config(&official_fixture, &["textDocument/hover"]);
    official_config.server = None;
    official_config.mode = RunMode::Official;
    official_config.points = vec![SourcePoint::new("a.ets", SourcePosition::new(1, 1))];
    official_config.toolchain = Some(ToolchainLaunch {
        record: ToolchainRecord {
            name: "mock-toolchain".to_owned(),
            kind: "ide".to_owned(),
            version: "api-6.0 ide-1.0".to_owned(),
            root: official_fixture.project.clone(),
            sdk: "6.0".to_owned(),
            sdk_root: official_fixture.project.clone(),
            node: official.clone(),
            ace_server_entry: entry,
        },
        program: official,
        args: vec!["serve".to_owned()],
    });
    let (official_outcome, official_records) = run(official_config);
    assert_eq!(official_outcome.summary.status, "complete");
    assert_eq!(official_outcome.summary.mode, "official");
    assert_eq!(official_outcome.summary.backend, "official");
    assert_eq!(
        run_record(&official_records)
            .backends
            .iter()
            .map(|backend| backend.kind.as_str())
            .collect::<Vec<_>>(),
        ["official"]
    );
    assert!(
        wrapper_log_lines(&official_log)
            .iter()
            .all(|line| line == "official")
    );
    assert!(!wrapper_log_lines(&official_log).is_empty());
    assert!(
        session_events(&official_records, "spawn")
            .iter()
            .all(|event| event.server == "official")
    );
    assert!(!session_events(&official_records, "vendor_ready").is_empty());
    assert!(
        results(&official_records, "textDocument/hover")
            .iter()
            .all(|result| result.backend == "official")
    );
    assert!(official_outcome.summary.sessions.count >= 1);
    assert!(official_outcome.summary.official_sessions.is_none());
}

#[cfg(unix)]
#[test]
fn compare_pairs_the_same_source_range_across_different_encodings() {
    let fixture = fixture("echo_params", &[("a.ets", "a😀b\n")]);
    let entry = fixture.project.join("ace-server.js");
    std::fs::write(&entry, "// official entry fixture\n").unwrap();
    let official_directory = fixture.project.parent().unwrap().join("official-utf8");
    std::fs::create_dir_all(&official_directory).unwrap();
    std::fs::write(official_directory.join("mock-mode.txt"), "utf8_params").unwrap();
    let wrapper = fixture
        .project
        .parent()
        .unwrap()
        .join("official-utf8-server");
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\ncd \"{}\"\nexec \"{}\" serve\n",
            official_directory.display(),
            mock_binary().display()
        ),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&wrapper).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions).unwrap();

    let mut config = config(&fixture, &["textDocument/codeAction"]);
    config.points = vec![SourcePoint::new("a.ets", SourcePosition::new(1, 3))];
    config.mode = RunMode::Compare;
    config.toolchain = Some(ToolchainLaunch {
        record: ToolchainRecord {
            name: "mock-toolchain".to_owned(),
            kind: "ide".to_owned(),
            version: "api-6.0 ide-1.0".to_owned(),
            root: fixture.project.clone(),
            sdk: "6.0".to_owned(),
            sdk_root: fixture.project.clone(),
            node: mock_binary(),
            ace_server_entry: entry,
        },
        program: wrapper,
        args: Vec::new(),
    });
    let (outcome, records) = run(config);
    let result = &results(&records, "textDocument/codeAction")[0];
    assert_eq!(result.source_position, Some(SourcePosition::new(1, 1)));
    assert_eq!(result.source_end, Some(SourcePosition::new(1, 4)));
    assert_eq!(
        result.encoding,
        Some(hapx_debug::coords::ProtocolEncoding::Utf16)
    );
    assert_eq!(result.params["range"]["end"]["character"], 4);
    let compare = result.compare.as_ref().expect("a comparison record");
    assert_eq!(compare.official_encoding.as_deref(), Some("utf-8"));
    assert_eq!(
        compare.official_result.as_ref().unwrap()["received"]["range"]["end"]["character"],
        6,
        "the official side converted the same source column to UTF-8"
    );
    assert_eq!(compare.verdict, "disagree");
    assert_eq!(outcome.summary.status, "failed");
    assert_eq!(outcome.summary.counts.compared, 1);
    assert_eq!(outcome.summary.counts.disagree, 1);
}

#[test]
fn removed_scan_flags_are_refused_before_a_backend_starts() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    for legacy in [
        hapx_debug::LegacyFlags {
            scan: Some("exhaustive".to_owned()),
            ..hapx_debug::LegacyFlags::default()
        },
        hapx_debug::LegacyFlags {
            include: vec!["src/**".to_owned()],
            ..hapx_debug::LegacyFlags::default()
        },
        hapx_debug::LegacyFlags {
            exclude: vec!["src/generated/**".to_owned()],
            ..hapx_debug::LegacyFlags::default()
        },
    ] {
        let mut config = config(&fixture, &["textDocument/hover"]);
        config.points = vec![SourcePoint::new("a.ets", SourcePosition::new(1, 1))];
        config.legacy = legacy;
        let error = run::run(config).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("--scan")
                || message.contains("--include")
                || message.contains("--exclude"),
            "{message}"
        );
        assert!(message.contains("explicit"), "{message}");
        assert!(
            !fixture.output.exists(),
            "a removed flag never reaches a backend or writes a report"
        );
    }
}

#[test]
fn missing_out_of_range_or_outside_points_fail_before_a_backend_starts() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let outside_directory = tempfile::tempdir().unwrap();
    std::fs::write(outside_directory.path().join("outside.ets"), "let x = 1;\n").unwrap();

    let mut missing = config(&fixture, &["textDocument/hover"]);
    missing.files = vec![PathBuf::from("a.ets")];
    let error = run::run(missing).unwrap_err();
    assert!(format!("{error:#}").contains("explicit coordinates"));
    assert!(!fixture.output.exists());

    let mut line = config(&fixture, &["textDocument/hover"]);
    line.points = vec![SourcePoint::new("a.ets", SourcePosition::new(9, 1))];
    let error = run::run(line).unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("a.ets:9:1"), "{message}");
    assert!(message.contains("outside"), "{message}");
    assert!(!fixture.output.exists());

    let mut column = config(&fixture, &["textDocument/hover"]);
    column.points = vec![SourcePoint::new("a.ets", SourcePosition::new(1, 99))];
    let error = run::run(column).unwrap_err();
    assert!(format!("{error:#}").contains("a.ets:1:99"));
    assert!(!fixture.output.exists());

    let outside = outside_directory.path().join("outside.ets");
    let mut escaped = config(&fixture, &["textDocument/hover"]);
    escaped.points = vec![SourcePoint::new(outside.clone(), SourcePosition::new(1, 1))];
    let error = run::run(escaped).unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("outside the project root"), "{message}");
    assert!(
        message.contains(&outside.display().to_string()),
        "the rejected point names its path: {message}"
    );
    assert!(!fixture.output.exists());
}

#[test]
fn resume_refuses_a_changed_coordinate_plan_or_mode() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut config = config(&fixture, &["textDocument/hover"]);
    config.points = vec![SourcePoint::new("a.ets", SourcePosition::new(1, 1))];
    let (first, _) = run(config.clone());
    assert_eq!(first.summary.status, "complete");

    let mut changed = config.clone();
    changed.points = vec![SourcePoint::new("a.ets", SourcePosition::new(1, 5))];
    changed.resume = true;
    let error = run::run(changed).unwrap_err();
    assert!(format!("{error:#}").contains("plan"), "{error:#}");

    let entry = fixture.project.join("ace-server.js");
    std::fs::write(&entry, "// official entry fixture\n").unwrap();
    let mut switched = config;
    switched.server = None;
    switched.mode = RunMode::Official;
    switched.resume = true;
    switched.toolchain = Some(ToolchainLaunch {
        record: ToolchainRecord {
            name: "mock-toolchain".to_owned(),
            kind: "ide".to_owned(),
            version: "api-6.0 ide-1.0".to_owned(),
            root: fixture.project.clone(),
            sdk: "6.0".to_owned(),
            sdk_root: fixture.project.clone(),
            node: mock_binary(),
            ace_server_entry: entry,
        },
        program: mock_binary(),
        args: vec!["serve".to_owned()],
    });
    let error = run::run(switched).unwrap_err();
    assert!(format!("{error:#}").contains("written in native mode"));
}

#[cfg(unix)]
#[test]
fn backend_start_failure_and_timeout_are_located_and_cleaned_up() {
    let start_fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let entry = start_fixture.project.join("ace-server.js");
    std::fs::write(&entry, "// official entry fixture\n").unwrap();
    let bad = start_fixture.project.parent().unwrap().join("bad-official");
    write_exit_server(&bad);
    let mut start_config = config(&start_fixture, &["textDocument/hover"]);
    start_config.server = None;
    start_config.mode = RunMode::Official;
    start_config.points = vec![SourcePoint::new("a.ets", SourcePosition::new(1, 1))];
    start_config.toolchain = Some(ToolchainLaunch {
        record: ToolchainRecord {
            name: "mock-toolchain".to_owned(),
            kind: "ide".to_owned(),
            version: "api-6.0 ide-1.0".to_owned(),
            root: start_fixture.project.clone(),
            sdk: "6.0".to_owned(),
            sdk_root: start_fixture.project.clone(),
            node: bad.clone(),
            ace_server_entry: entry.clone(),
        },
        program: bad,
        args: Vec::new(),
    });
    let error = run::run(start_config).unwrap_err();
    assert!(
        format!("{error:#}").contains("official backend could not initialize"),
        "{error:#}"
    );
    let records = jsonl::load(&start_fixture.output).unwrap().records;
    let header = run_record(&records);
    assert_eq!(header.mode, "official");
    assert_eq!(header.backends[0].kind, "official");
    let summary = records
        .iter()
        .find_map(|record| match record {
            Record::Summary(summary) => Some(summary.as_ref()),
            _ => None,
        })
        .expect("a failed-start summary");
    assert_eq!(summary.status, "failed");
    assert_eq!(summary.mode, "official");
    assert_eq!(summary.backend, "official");

    // A hung official request is a terminal timeout, not an empty answer, and
    // the started process is shut down.
    let timeout_fixture = fixture("timeout", &[("a.ets", "let value = 1;\n")]);
    let entry = timeout_fixture.project.join("ace-server.js");
    std::fs::write(&entry, "// official entry fixture\n").unwrap();
    let mut timeout_config = config(&timeout_fixture, &["textDocument/hover"]);
    timeout_config.server = None;
    timeout_config.mode = RunMode::Official;
    timeout_config.timeout_ms = 100;
    timeout_config.points = vec![SourcePoint::new("a.ets", SourcePosition::new(1, 1))];
    timeout_config.toolchain = Some(ToolchainLaunch {
        record: ToolchainRecord {
            name: "mock-toolchain".to_owned(),
            kind: "ide".to_owned(),
            version: "api-6.0 ide-1.0".to_owned(),
            root: timeout_fixture.project.clone(),
            sdk: "6.0".to_owned(),
            sdk_root: timeout_fixture.project.clone(),
            node: mock_binary(),
            ace_server_entry: entry,
        },
        program: mock_binary(),
        args: vec!["serve".to_owned()],
    });
    let (outcome, records) = run(timeout_config);
    assert_eq!(outcome.summary.status, "failed");
    let result = &results(&records, "textDocument/hover")[0];
    assert_eq!(result.status, ResultStatus::Timeout);
    assert_eq!(result.backend, "official");
    assert!(result.result.is_none());
    assert!(
        session_events(&records, "exit")
            .iter()
            .all(|event| event.server == "official")
    );
    assert!(!session_events(&records, "exit").is_empty());
    assert!(records.iter().all(|record| match record {
        Record::Session(session) => session.server == "official",
        _ => true,
    }));
}

#[test]
fn a_coordinate_manifest_replays_every_file_with_an_exact_denominator() {
    let fixture = fixture(
        "normal",
        &[
            (
                "entry/src/main/ets/pages/Index.ets",
                "let value = 1;\nlet other = 2;\n",
            ),
            (
                "entry/src/main/ets/view/DemoComponent.ets",
                "let zone = 3;\n",
            ),
        ],
    );
    let manifest_path = fixture.project.join("positions.json");
    std::fs::write(
        &manifest_path,
        r#"{
          "entry/src/main/ets/pages/Index.ets": [
            {"line": 1, "column": 5},
            {"line": 2, "column": 5}
          ],
          "entry/src/main/ets/view/DemoComponent.ets": [{"line": 1, "column": 5}]
        }"#,
    )
    .unwrap();
    let methods = [
        "textDocument/hover",
        "textDocument/definition",
        "textDocument/references",
        "textDocument/completion",
        "textDocument/codeAction",
        "textDocument/documentSymbol",
        "textDocument/diagnostic",
        "workspace/symbol",
    ];
    let mut invocation = config(&fixture, &methods);
    invocation.point_file = Some(manifest_path.clone());
    let (outcome, records) = run(invocation);

    assert_eq!(outcome.summary.status, "complete");
    let denominators = &outcome.summary.denominators;
    assert_eq!(denominators.files, 2);
    assert_eq!(denominators.positions, 3);
    assert_eq!(denominators.position_cases, 12);
    assert_eq!(denominators.range_cases, 3);
    assert_eq!(denominators.document_cases, 4);
    assert_eq!(denominators.workspace_cases, 1);
    assert_eq!(
        denominators.total_cases,
        denominators.position_cases
            + denominators.range_cases
            + denominators.document_cases
            + denominators.workspace_cases
    );
    let header = run_record(&records);
    let point_file = header
        .plan
        .point_file
        .as_ref()
        .expect("the manifest identity");
    assert_eq!(point_file.files, 2);
    assert_eq!(point_file.points, 3);
    assert_eq!(
        point_file.sha256,
        hapx_debug::identity::sha256_bytes(&std::fs::read(&manifest_path).unwrap())
    );
    assert!(
        header
            .notes
            .iter()
            .any(|note| note.contains("coordinate plan replayed from")),
        "{:?}",
        header.notes
    );

    // The manifest is a transport for the same coordinates: case IDs equal the
    // ones an explicit --point invocation produces for the same content.
    let explicit = {
        let mut invocation = config(&fixture, &methods);
        invocation.points = vec![
            SourcePoint::new(
                "entry/src/main/ets/pages/Index.ets",
                SourcePosition::new(1, 5),
            ),
            SourcePoint::new(
                "entry/src/main/ets/pages/Index.ets",
                SourcePosition::new(2, 5),
            ),
            SourcePoint::new(
                "entry/src/main/ets/view/DemoComponent.ets",
                SourcePosition::new(1, 5),
            ),
        ];
        let (_, records) = run(invocation);
        let ids: BTreeSet<String> = records
            .iter()
            .filter_map(|record| match record {
                Record::Result(result) => Some(result.case_id.clone()),
                _ => None,
            })
            .collect();
        ids
    };
    let manifest_ids: BTreeSet<String> = records
        .iter()
        .filter_map(|record| match record {
            Record::Result(result) => Some(result.case_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(manifest_ids, explicit);
}

#[test]
fn a_manifest_file_the_selection_drops_is_refused_not_silently_skipped() {
    let fixture = fixture(
        "normal",
        &[("a.ets", "let a = 1;\n"), ("b.ets", "let b = 2;\n")],
    );
    let manifest_path = fixture.project.join("positions.json");
    std::fs::write(
        &manifest_path,
        r#"{
          "a.ets": [{"line": 1, "column": 1}],
          "b.ets": [{"line": 1, "column": 1}]
        }"#,
    )
    .unwrap();
    let mut invocation = config(&fixture, &["textDocument/hover"]);
    invocation.point_file = Some(manifest_path);
    invocation.file_budget = Some(1);
    let error = run::run(invocation).unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("coordinate manifest"), "{message}");
    assert!(
        message.contains("not selected") || message.contains("no coordinates"),
        "{message}"
    );
}

#[test]
fn an_unknown_manifest_file_is_a_usage_error_before_a_server_starts() {
    let fixture = fixture("normal", &[("a.ets", "let a = 1;\n")]);
    let manifest_path = fixture.project.join("positions.json");
    std::fs::write(
        &manifest_path,
        r#"{"missing.ets": [{"line": 1, "column": 1}]}"#,
    )
    .unwrap();
    let mut invocation = config(&fixture, &["textDocument/hover"]);
    invocation.point_file = Some(manifest_path);
    let error = run::run(invocation).unwrap_err();
    assert!(format!("{error:#}").contains("missing.ets"));
}

#[test]
fn plan_only_builds_the_denominator_and_case_ids_without_a_server() {
    let fixture = fixture(
        "normal",
        &[
            ("a.ets", "let a = 1;\nlet b = 2;\n"),
            ("b.ets", "let c = 3;\n"),
        ],
    );
    let manifest_path = fixture.project.join("positions.json");
    std::fs::write(
        &manifest_path,
        r#"{
          "a.ets": [{"line": 1, "column": 1}, {"line": 2, "column": 1}],
          "b.ets": [{"line": 1, "column": 1}]
        }"#,
    )
    .unwrap();
    let mut invocation = config(&fixture, &["textDocument/hover", "textDocument/codeAction"]);
    invocation.server = None;
    invocation.output = None;
    invocation.point_file = Some(manifest_path);
    let outcome = hapx_debug::run::plan_only(invocation).expect("the plan builds without a server");
    let report = &outcome.report;
    assert_eq!(report["denominators"]["positions"], 3);
    assert_eq!(report["denominators"]["positionCases"], 3);
    assert_eq!(report["denominators"]["rangeCases"], 3);
    assert_eq!(report["caseIdVersion"], "sha256-prefix-16-v1");
    assert_eq!(report["pointFile"]["files"], 2);
    assert_eq!(report["pointFile"]["points"], 3);
    let rows: Vec<serde_json::Value> = hapx_debug::run::case_id_rows(&outcome.plan).collect();
    assert_eq!(rows.len() as u64, outcome.plan.denominators.total_cases);
    assert!(rows.iter().all(|row| row["caseId"].is_string()));
}

#[test]
fn native_server_arguments_are_allow_listed_forwarded_and_recorded() {
    let fixture = fixture("normal", &[("a.ets", "let value = 1;\n")]);
    let mut invocation = config(&fixture, &["textDocument/hover"]);
    invocation.points = vec![SourcePoint::new("a.ets", SourcePosition::new(1, 1))];
    invocation.server_args = vec!["--persistent-index".to_owned()];
    let (outcome, records) = run(invocation);
    assert_eq!(outcome.summary.status, "complete");
    let header = run_record(&records);
    let command = &header.backends[0].command;
    assert!(
        command.contains(&"--experimental".to_owned()),
        "{command:?}"
    );
    assert!(
        command.contains(&"--persistent-index".to_owned()),
        "{command:?}"
    );
    assert!(
        header
            .notes
            .iter()
            .any(|note| note.contains("--persistent-index")),
        "{:?}",
        header.notes
    );

    let mut rejected = config(&fixture, &["textDocument/hover"]);
    rejected.points = vec![SourcePoint::new("a.ets", SourcePosition::new(1, 1))];
    rejected.server_args = vec!["--memory-stats".to_owned()];
    let error = run::run(rejected).unwrap_err();
    assert!(format!("{error:#}").contains("allow-listed"));
}

#[test]
fn diagnostic_driven_code_actions_carry_a_non_empty_context() {
    let fixture = fixture(
        "diagnostic_context",
        &[("a.ets", "let first = 1;\nlet second = 2;\n")],
    );
    let mut invocation = config(&fixture, &["textDocument/codeAction"]);
    invocation.points = vec![
        SourcePoint::new("a.ets", SourcePosition::new(2, 3)),
        SourcePoint::new("a.ets", SourcePosition::new(1, 2)),
    ];
    invocation.code_action_context = hapx_debug::plan::CodeActionContextMode::Diagnostic;
    let (outcome, records) = run(invocation);
    assert_eq!(outcome.summary.status, "complete");
    assert_eq!(outcome.summary.diagnostic_preface_requests, 2);
    let actions = results(&records, "textDocument/codeAction");
    assert_eq!(actions.len(), 2, "one range case per distinct line");
    // Every range case fetches the report again; only line 2 injects an item.
    let line_one = actions
        .iter()
        .find(|action| action.params["range"]["start"]["line"] == 0)
        .expect("the line-1 action");
    let fetched = line_one
        .diagnostic_preface
        .as_ref()
        .expect("the preface is recorded");
    assert_eq!(fetched.status, "completed");
    assert_eq!(fetched.fetch, "fetched");
    assert_eq!(fetched.items, 2);
    assert_eq!(fetched.result_id.as_deref(), Some("mock/1"));
    assert_eq!(fetched.context_items, 0);
    let first_context = line_one.params["context"]["diagnostics"]
        .as_array()
        .expect("the injected diagnostics");
    assert!(first_context.is_empty());
    let line_two = actions
        .iter()
        .find(|action| action.params["range"]["start"]["line"] == 1)
        .expect("the line-2 action");
    let context = line_two.params["context"]["diagnostics"]
        .as_array()
        .expect("the injected diagnostics");
    assert_eq!(context.len(), 1, "only the overlapping item is injected");
    assert_eq!(context[0]["code"], "mock-28057");
    let second = line_two.diagnostic_preface.as_ref().unwrap();
    assert_eq!(second.status, "completed");
    assert_eq!(second.fetch, "fetched");
    assert_eq!(second.result_id.as_deref(), Some("mock/2"));
    assert_eq!(second.context_items, 1);
    assert_eq!(second.context_codes, vec!["mock-28057".to_owned()]);

    let mut without = config(&fixture, &["textDocument/codeAction"]);
    without.points = vec![SourcePoint::new("a.ets", SourcePosition::new(2, 3))];
    let (_, records) = run(without);
    let action = &results(&records, "textDocument/codeAction")[0];
    assert_eq!(
        action.params["context"]["diagnostics"],
        serde_json::json!([])
    );
    assert!(action.diagnostic_preface.is_none());
}

#[test]
fn a_request_refresh_written_20ms_after_response_refetches_each_diagnostic_report() {
    assert_post_response_refresh(
        "diagnostic_refresh_after_response_request",
        "server-request kind(s): workspace/diagnostic/refresh x1",
    );
}

#[test]
fn a_notification_refresh_written_20ms_after_response_refetches_each_diagnostic_report() {
    assert_post_response_refresh(
        "diagnostic_refresh_after_response_notification",
        "notification kind(s): aceProject/onModuleInitFinish x1, workspace/diagnostic/refresh x1",
    );
}

#[test]
fn stale_diagnostic_prefaces_are_retried_before_code_actions_run() {
    for (mode, expected_attempts) in [
        ("diagnostic_content_modified_once", 2),
        ("diagnostic_content_modified_twice", 3),
    ] {
        let fixture = fixture(mode, &[("a.ets", "let first = 1;\nlet second = 2;\n")]);
        let mut invocation = config(&fixture, &["textDocument/codeAction"]);
        invocation.points = vec![SourcePoint::new("a.ets", SourcePosition::new(2, 3))];
        invocation.code_action_context = hapx_debug::plan::CodeActionContextMode::Diagnostic;
        let (outcome, records) = run(invocation);

        assert_eq!(outcome.summary.status, "complete", "{mode}");
        assert_eq!(
            outcome.summary.diagnostic_preface_requests, expected_attempts,
            "{mode}"
        );
        let action = &results(&records, "textDocument/codeAction")[0];
        assert_eq!(action.status, ResultStatus::Completed, "{mode}");
        let preface = action
            .diagnostic_preface
            .as_ref()
            .expect("the successful preface is recorded");
        assert_eq!(preface.status, "completed");
        assert_eq!(preface.fetch, "fetched");
        assert_eq!(preface.attempts, expected_attempts);
        assert_eq!(preface.context_codes, vec!["mock-28057".to_owned()]);
    }
}

#[test]
fn stale_diagnostic_prefaces_stop_at_the_retry_limit() {
    let fixture = fixture(
        "diagnostic_content_modified_always",
        &[("a.ets", "let first = 1;\nlet second = 2;\n")],
    );
    let mut invocation = config(&fixture, &["textDocument/codeAction"]);
    invocation.points = vec![SourcePoint::new("a.ets", SourcePosition::new(2, 3))];
    invocation.code_action_context = hapx_debug::plan::CodeActionContextMode::Diagnostic;
    let (outcome, records) = run(invocation);

    assert_eq!(outcome.summary.status, "partial");
    assert_eq!(outcome.summary.counts.not_run, 1);
    assert_eq!(outcome.summary.diagnostic_preface_requests, 3);
    let action = &results(&records, "textDocument/codeAction")[0];
    assert_eq!(action.status, ResultStatus::NotRun);
    let reason = action.reason.as_deref().unwrap_or_default();
    assert!(reason.contains("after 3 attempt(s)"), "{reason}");
    assert!(reason.contains("configuration, project or SDK input moved"));
}

#[test]
fn a_non_stale_diagnostic_error_is_not_retried() {
    let fixture = fixture(
        "diagnostic_error",
        &[("a.ets", "let first = 1;\nlet second = 2;\n")],
    );
    let mut invocation = config(&fixture, &["textDocument/codeAction"]);
    invocation.points = vec![
        SourcePoint::new("a.ets", SourcePosition::new(2, 3)),
        SourcePoint::new("a.ets", SourcePosition::new(1, 3)),
    ];
    invocation.code_action_context = hapx_debug::plan::CodeActionContextMode::Diagnostic;
    let (outcome, records) = run(invocation);

    assert_eq!(outcome.summary.status, "partial");
    assert_eq!(outcome.summary.counts.not_run, 2);
    // Every line asks for its own report.
    assert_eq!(outcome.summary.diagnostic_preface_requests, 2);
    for action in results(&records, "textDocument/codeAction") {
        assert_eq!(action.status, ResultStatus::NotRun);
        assert!(
            action
                .reason
                .as_deref()
                .unwrap_or_default()
                .contains("after 1 attempt(s)")
        );
    }
}

#[test]
fn code_action_diagnostics_reserve_retries_and_the_action_inside_the_request_budget() {
    for (mode, budget, status, used, attempts, stopped) in [
        ("normal", 1, "partial", 0, 0, true),
        ("normal", 2, "complete", 2, 1, false),
        ("diagnostic_content_modified_once", 2, "partial", 1, 1, true),
        (
            "diagnostic_content_modified_once",
            3,
            "complete",
            3,
            2,
            false,
        ),
        (
            "diagnostic_content_modified_twice",
            3,
            "partial",
            2,
            2,
            true,
        ),
        (
            "diagnostic_content_modified_twice",
            4,
            "complete",
            4,
            3,
            false,
        ),
        (
            "diagnostic_content_modified_always",
            4,
            "partial",
            3,
            3,
            false,
        ),
    ] {
        let fixture = fixture(mode, &[("a.ets", "let first = 1;\nlet second = 2;\n")]);
        let mut invocation = config(&fixture, &["textDocument/codeAction"]);
        invocation.points = vec![SourcePoint::new("a.ets", SourcePosition::new(2, 3))];
        invocation.code_action_context = hapx_debug::plan::CodeActionContextMode::Diagnostic;
        invocation.request_budget = Some(budget);
        let (outcome, records) = run(invocation);

        assert_eq!(outcome.summary.status, status, "{mode} budget {budget}");
        assert_eq!(
            outcome.summary.budget.requests_used, used,
            "{mode} budget {budget}"
        );
        assert_eq!(
            outcome.summary.diagnostic_preface_requests, attempts,
            "{mode} budget {budget}"
        );
        assert_eq!(
            outcome.summary.budget.stopped, stopped,
            "{mode} budget {budget}"
        );
        let action = &results(&records, "textDocument/codeAction")[0];
        if status == "partial" {
            assert_eq!(action.status, ResultStatus::NotRun);
        } else {
            assert_eq!(action.status, ResultStatus::Completed);
        }
    }
}

#[test]
fn reindex_edits_then_queries_and_records_the_edited_phase() {
    let fixture = fixture("normal", &[("a.ets", "let first = 1;\nlet second = 2;\n")]);
    let mut invocation = config(&fixture, &["textDocument/hover"]);
    invocation.points = vec![
        SourcePoint::new("a.ets", SourcePosition::new(1, 1)),
        SourcePoint::new("a.ets", SourcePosition::new(2, 5)),
    ];
    invocation.edit_plan = hapx_debug::plan::EditPlanMode::Reindex;
    let (outcome, records) = run(invocation);
    assert_eq!(outcome.summary.status, "complete");
    assert_eq!(outcome.summary.denominators.reindex_cases, 2);
    let hovers = results(&records, "textDocument/hover");
    assert_eq!(hovers.len(), 2);
    assert_eq!(hovers[0].phase.as_deref(), Some("cold"));
    assert!(
        hovers[1..]
            .iter()
            .all(|hover| hover.phase.as_deref() == Some("edited"))
    );
    let kinds: Vec<&str> = hovers
        .iter()
        .map(|hover| hover.edit.as_ref().unwrap().kind.as_str())
        .collect();
    assert_eq!(kinds, ["reindex", "reindex"]);
    assert_eq!(
        hovers[0].edit.as_ref().unwrap().text,
        "\n// hapx-debug reindex\n"
    );
    let header = run_record(&records);
    assert!(
        header
            .notes
            .iter()
            .any(|note| note.contains("edit plan reindex")),
        "{:?}",
        header.notes
    );

    // The same query without the edit scenario is hot and has no edit step.
    let mut plain = config(&fixture, &["textDocument/hover"]);
    plain.points = vec![
        SourcePoint::new("a.ets", SourcePosition::new(1, 1)),
        SourcePoint::new("a.ets", SourcePosition::new(2, 5)),
    ];
    let (_, plain_records) = run(plain);
    let plain_hovers = results(&plain_records, "textDocument/hover");
    assert!(plain_hovers.iter().all(|hover| hover.edit.is_none()));
    assert_ne!(
        hovers[0].case_id, plain_hovers[0].case_id,
        "an edited query is a distinct case identity"
    );
}
