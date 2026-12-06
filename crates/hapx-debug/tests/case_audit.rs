// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const HEAD: &str = "e3cd85afdaab2248f97f4a361be5f19c55d825e5";

struct Fixture {
    _directory: TempDir,
    ledger: PathBuf,
    business: PathBuf,
    run_header: PathBuf,
    manifest: PathBuf,
    report: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("temporary fixture");
        let ledger = directory.path().join("ledger.jsonl");
        let business = directory.path().join("business.jsonl");
        let run_header = directory.path().join("compare.jsonl");
        let manifest = directory.path().join("provenance.json");
        let report = directory.path().join("audit.json");
        fs::write(&ledger, "").expect("ledger");
        fs::write(&business, "").expect("business");
        let run_header_line = json!({
            "type": "run",
            "schema": "hapx-debug/lsp",
            "schemaVersion": 2,
            "runId": "run-1",
            "generatedAtMs": 1_000,
            "project": {
                "fingerprint": "project-sha",
                "selectionFingerprint": "selection-sha"
            },
            "plan": {
                "version": "hapx-lsp-plan-v3",
                "methods": ["textDocument/documentSymbol"]
            }
        });
        fs::write(
            &run_header,
            format!("{}\n", serde_json::to_string(&run_header_line).unwrap()),
        )
        .expect("run header");
        let created_at_ms = now_ms();
        let manifest_value = json!({
            "schema": "hapx-debug/case-audit-provenance",
            "schemaVersion": 1,
            "source": {
                "gitHead": HEAD,
                "runId": "run-1",
                "generatedAtMs": 1_000
            },
            "runHeader": {
                "path": run_header,
                "sha256": sha256(&run_header),
                "schema": "hapx-debug/lsp",
                "schemaVersion": 2,
                "planVersion": "hapx-lsp-plan-v3",
                "methods": ["textDocument/documentSymbol"],
                "projectFingerprint": "project-sha",
                "selectionFingerprint": "selection-sha"
            },
            "artifacts": [
                {
                    "role": "ledger",
                    "path": ledger,
                    "sha256": sha256(&ledger)
                },
                {
                    "role": "business",
                    "path": business,
                    "sha256": sha256(&business)
                }
            ],
            "createdAtMs": created_at_ms
        });
        fs::write(
            &manifest,
            format!(
                "{}\n",
                serde_json::to_string_pretty(&manifest_value).unwrap()
            ),
        )
        .expect("manifest");
        Self {
            _directory: directory,
            ledger,
            business,
            run_header,
            manifest,
            report,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hapx-debug-case-audit"));
        command
            .arg("--ledger")
            .arg(&self.ledger)
            .arg("--business")
            .arg(&self.business)
            .arg("--report")
            .arg(&self.report);
        command
    }

    fn tamper_run_header(&self) {
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&self.run_header)
            .expect("run header");
        file.write_all(b"\n").expect("append run header");
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("wall clock")
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

fn sha256(path: &Path) -> String {
    let bytes = fs::read(path).expect("read fixture");
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn read_report(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).expect("read report")).expect("report JSON")
}

#[test]
fn the_cli_rejects_an_unbound_audit_by_default() {
    let fixture = Fixture::new();
    let output = fixture.command().output().expect("run audit");
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("provenance verification failed"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!fixture.report.exists());
}

#[test]
fn allow_unbound_writes_a_prominent_historical_report() {
    let fixture = Fixture::new();
    let output = fixture
        .command()
        .arg("--allow-unbound")
        .output()
        .expect("run audit");
    assert_eq!(output.status.code(), Some(0));
    let report = read_report(&fixture.report);
    assert_eq!(report["provenance"]["status"], "historical-unbound");
    assert_eq!(report["provenance"]["bound"], false);
    assert_eq!(report["provenance"]["currentMatrix"], false);
    assert!(
        report["provenance"]["warning"]
            .as_str()
            .is_some_and(|warning| warning.contains("HISTORICAL UNBOUND"))
    );
    assert_eq!(report["provenance"]["failedChecks"], 1);
}

#[test]
fn matching_provenance_verifies_the_audit_as_current() {
    let fixture = Fixture::new();
    let output = fixture
        .command()
        .arg("--provenance")
        .arg(&fixture.manifest)
        .arg("--expected-head")
        .arg(HEAD)
        .output()
        .expect("run audit");
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = read_report(&fixture.report);
    assert_eq!(report["provenance"]["status"], "verified");
    assert_eq!(report["provenance"]["bound"], true);
    assert_eq!(report["provenance"]["currentMatrix"], true);
    assert_eq!(report["provenance"]["failedChecks"], 0);
    assert!(
        report["provenance"]["checks"]
            .as_array()
            .is_some_and(|checks| {
                !checks.is_empty() && checks.iter().all(|check| check["passed"] == true)
            })
    );
}

#[test]
fn a_tampered_run_header_is_rejected_or_downgraded_only_when_explicitly_allowed() {
    let fixture = Fixture::new();
    fixture.tamper_run_header();
    let rejected = fixture
        .command()
        .arg("--provenance")
        .arg(&fixture.manifest)
        .arg("--expected-head")
        .arg(HEAD)
        .output()
        .expect("run audit");
    assert_eq!(rejected.status.code(), Some(2));

    let historical = fixture
        .command()
        .arg("--provenance")
        .arg(&fixture.manifest)
        .arg("--expected-head")
        .arg(HEAD)
        .arg("--allow-unbound")
        .output()
        .expect("run historical audit");
    assert_eq!(
        historical.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&historical.stderr)
    );
    let report = read_report(&fixture.report);
    assert_eq!(report["provenance"]["status"], "historical-unbound");
    assert_eq!(report["provenance"]["currentMatrix"], false);
    assert!(
        report["provenance"]["checks"]
            .as_array()
            .is_some_and(|checks| {
                checks
                    .iter()
                    .any(|check| check["code"] == "run_header.sha256" && check["passed"] == false)
            })
    );
}
