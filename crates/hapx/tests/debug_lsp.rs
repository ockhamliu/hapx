// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The real debug `hapx` binary as the measured server.
//!
//! This is the smoke test the black-box contract needs: the outer
//! `hapx debug lsp` (built with `debug_assertions`) starts an inner
//! `hapx serve lsp --experimental` over real pipes, in a hermetic toolchain
//! session, and writes schema-v2 JSONL. The mock-driven matrix in
//! `hapx-debug` owns protocol edge cases; this test owns the claim that the
//! public CLI can drive the product binary end to end.
//!
//! Release builds have no `debug` command, so this file is compiled only for a
//! debug test build. The release-side absence check is a separate M6 gate.

#![cfg(debug_assertions)]

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use arkts_lsp_test_support::{
    hapx_session::{HapxSession, TOOLCHAIN_NAME},
    sdk_fixture::SdkFixture,
};

fn parse_report(path: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()))
        .lines()
        .map(|line| serde_json::from_str(line).expect("each JSONL line is an object"))
        .collect()
}

fn record<'a>(records: &'a [serde_json::Value], kind: &str) -> &'a serde_json::Value {
    records
        .iter()
        .find(|record| record["type"] == kind)
        .unwrap_or_else(|| panic!("no {kind} record in {}", records.len()))
}

fn debug_command(binary: &Path, session: &HapxSession, report: &Path, resume: bool) -> Command {
    let mut command = Command::new(binary);
    command
        .arg("debug")
        .arg("lsp")
        .arg("--project")
        .arg(&session.project_root)
        .arg("--file")
        .arg("entry/src/main/ets/pages/Index.ets")
        .arg("--at")
        .arg("1:1")
        .arg("--method")
        .arg("textDocument/hover")
        .arg("--timeout-ms")
        .arg("30000")
        .arg("--output")
        .arg(report)
        .current_dir(&session.project_root)
        .env("HAPX_DATA_DIR", &session.data_dir)
        .env("HAPX_CACHE_DIR", &session.cache_root)
        .env("HAPX_STATE_DIR", &session.state_dir)
        .env("HAPX_TOOLCHAIN", TOOLCHAIN_NAME)
        .env_remove("HAPX_HOME")
        .env_remove("HAPX_CONFIG_DIR")
        .env_remove("HAPX_RUNTIME_DIR");
    if resume {
        command.arg("--resume");
    }
    command
}

#[test]
fn debug_lsp_drives_a_real_debug_hapx_and_writes_jsonl() {
    let mut session = HapxSession::new();
    session
        .materialize(SdkFixture::kit_import())
        .expect("the hermetic project and SDK materialize");
    let report = session.data_dir.join("debug-lsp.jsonl");
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_hapx"));

    let output = debug_command(&binary, &session, &report, false)
        .output()
        .expect("run hapx debug lsp");
    assert!(
        output.status.success(),
        "hapx debug lsp failed with {:?}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    // `--output` keeps the machine stream out of stdout and diagnostics on
    // stderr; the JSONL file is the only report.
    assert!(
        output.stdout.is_empty(),
        "stdout must stay quiet with --output: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let records = parse_report(&report);
    let run = record(&records, "run");
    assert_eq!(run["schema"], "hapx-debug/lsp");
    assert_eq!(run["schemaVersion"], 2);
    assert_eq!(
        run["plan"]["methods"],
        serde_json::json!(["textDocument/hover"])
    );
    assert_eq!(run["mode"], "native");
    assert_eq!(
        run["plan"]["points"],
        serde_json::json!([
            { "file": "entry/src/main/ets/pages/Index.ets", "position": { "line": 1, "column": 1 } }
        ])
    );
    assert_eq!(run["backends"][0]["kind"], "native");
    assert_eq!(run["backends"][0]["identity"]["profile"], "debug");
    assert_eq!(
        run["backends"][0]["identity"]["profileSource"],
        "path-inferred"
    );
    assert_eq!(run["backends"][0]["command"][1], "serve");
    assert_eq!(run["backends"][0]["command"][2], "lsp");
    assert_eq!(run["backends"][0]["command"][3], "--experimental");
    assert_eq!(run["project"]["selectedFiles"], 1);
    assert_eq!(run["shard"], serde_json::json!({ "index": 1, "count": 1 }));

    let results: Vec<&serde_json::Value> = records
        .iter()
        .filter(|record| record["type"] == "result")
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["method"], "textDocument/hover");
    assert_eq!(results[0]["backend"], "native");
    assert_eq!(results[0]["status"], "completed");
    assert_eq!(
        results[0]["sourcePosition"],
        serde_json::json!({ "line": 1, "column": 1 })
    );
    assert_eq!(results[0]["encoding"], "utf-16");
    assert!(results[0]["params"]["position"]["line"].is_u64());
    assert_eq!(results[0]["compare"], serde_json::Value::Null);

    let summary = record(&records, "summary");
    assert_eq!(summary["status"], "complete");
    assert_eq!(summary["counts"]["completed"], 1);
    assert_eq!(summary["correctness"]["status"], "not_evaluated");
    assert_eq!(summary["latency"]["compute"]["status"], "inconclusive");
    assert!(
        records
            .iter()
            .any(|record| record["type"] == "session" && record["event"] == "initialize")
    );

    // Command-level resume: the same completed case is skipped, the run header
    // reports the known skip, and no duplicate result line is appended.
    let first_lines = std::fs::read_to_string(&report).unwrap().lines().count();
    let first_results = std::fs::read_to_string(&report)
        .unwrap()
        .lines()
        .filter(|line| line.contains("\"type\":\"result\""))
        .count();
    let resumed = debug_command(&binary, &session, &report, true)
        .output()
        .expect("run hapx debug lsp --resume");
    assert!(
        resumed.status.success(),
        "resume failed: {}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let resumed_records = parse_report(&report);
    let resumed_run = resumed_records
        .iter()
        .rev()
        .find(|record| record["type"] == "run")
        .unwrap();
    let resumed_summary = resumed_records
        .iter()
        .rev()
        .find(|record| record["type"] == "summary")
        .unwrap();
    assert_eq!(resumed_run["resume"]["skipped"], 1);
    assert_eq!(resumed_summary["resume"]["skipped"], 1);
    assert_eq!(resumed_summary["counts"]["completed"], 1);
    assert_eq!(
        resumed_records
            .iter()
            .filter(|record| record["type"] == "result")
            .count(),
        first_results,
        "resume appends no duplicate result line"
    );
    assert!(std::fs::read_to_string(&report).unwrap().lines().count() > first_lines);
}

/// Run `hapx debug plan` against a minimal project and hermetic home.
fn debug_plan(home: &Path, project: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_hapx"))
        .arg("debug")
        .arg("plan")
        .arg("--project")
        .arg(project)
        .args(args)
        .env("HAPX_HOME", home)
        .env_remove("HAPX_CONFIG_DIR")
        .env_remove("HAPX_DATA_DIR")
        .env_remove("HAPX_CACHE_DIR")
        .env_remove("HAPX_STATE_DIR")
        .env_remove("HAPX_RUNTIME_DIR")
        .env_remove("HAPX_TOOLCHAIN")
        .output()
        .expect("hapx debug plan should start")
}

fn plan_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let project = temp.path().join("project");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(project.join("entry/src/main/ets/pages")).unwrap();
    std::fs::write(
        project.join("entry/src/main/ets/pages/Index.ets"),
        "let a = 1;\n",
    )
    .unwrap();
    (temp, home, project)
}

/// A rejected pre-flight is a usage error (exit 2), like `debug lsp`: the
/// final matrix executor must not read it as a failed run.
#[test]
fn debug_plan_usage_errors_exit_2() {
    let (_temp, home, project) = plan_fixture();
    let output = debug_plan(&home, &project, &["--method", "textDocument/hover"]);
    assert_eq!(
        output.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "nothing on stdout for a usage error: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("explicit coordinates"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A duplicate manifest key would silently drop a file's coordinates; the
/// pre-flight refuses it with the usage exit code and names the key.
#[test]
fn debug_plan_refuses_a_duplicate_manifest_key_as_a_usage_error() {
    let (temp, home, project) = plan_fixture();
    let manifest = temp.path().join("positions.json");
    std::fs::write(
        &manifest,
        r#"{
          "entry/src/main/ets/pages/Index.ets": [{"line": 1, "column": 1}],
          "entry/src/main/ets/pages/Index.ets": [{"line": 1, "column": 2}]
        }"#,
    )
    .unwrap();
    let output = debug_plan(
        &home,
        &project,
        &[
            "--point-file",
            manifest.to_str().unwrap(),
            "--method",
            "textDocument/hover",
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("duplicate file key"), "stderr: {stderr}");
}
