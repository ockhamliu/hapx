// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Offline fixtures for the semantic comparison and adjudication ledger.
//!
//! Each fixture is a local protocol response pair that exercises one comparison
//! rule. Source-bearing fixtures use the independent `.ets` documents in
//! `fixtures/semantic/documents/`. Absolute roots use `/workspace/project` and
//! `/toolchain` so a fixture has one stable identity on every machine.
//! `caseId` is a stable 16-hex fixture identifier. The manifest names, per
//! fixture, the rule under test, the expected class and reason, and which
//! fixtures are counterexamples (a difference that a naive rule would bless).
//!
//! The fixtures are offline: no external baseline is read and no server is
//! started.

use std::{
    fs,
    path::{Path, PathBuf},
};

use hapx_debug::adjudicate::{self, ReportLine};
use serde_json::Value;

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/semantic")
}

fn manifest() -> Value {
    let path = fixtures_dir().join("manifest.json");
    serde_json::from_str(&fs::read_to_string(&path).expect("manifest.json is readable"))
        .expect("manifest.json is valid JSON")
}

fn fixture(name: &str) -> Value {
    let path = fixtures_dir().join(name);
    serde_json::from_str(&fs::read_to_string(&path).expect("fixture is readable"))
        .expect("fixture is valid JSON")
}

fn fixture_document(root: &Path, fixture: &Value) -> Option<String> {
    let relative = fixture.get("documentFile")?.as_str()?;
    assert!(
        relative.ends_with(".ets"),
        "fixture documents are separate .ets files: {relative}"
    );
    Some(
        fs::read_to_string(root.join(relative))
            .unwrap_or_else(|error| panic!("{relative}: {error}")),
    )
}

/// Build the report line the recorded fixture would have produced.
fn report_line(fixture: &Value) -> ReportLine {
    let mut compare = serde_json::json!({
        "verdict": "disagree",
        "officialResultPresent": true,
        "officialResult": fixture["official"],
    });
    if let Some(encoding) = fixture.get("officialEncoding") {
        compare["officialEncoding"] = encoding.clone();
    }
    let line = serde_json::json!({
        "schema": "hapx-debug/lsp",
        "schemaVersion": 2,
        "type": "result",
        "caseId": fixture["caseId"],
        "ordinal": 0,
        "method": fixture["method"],
        "file": fixture["file"],
        "params": fixture["params"],
        "encoding": fixture["encoding"],
        "contentSha256": fixture.get("contentSha256").cloned().unwrap_or(Value::Null),
        "resultPresent": true,
        "result": fixture["native"],
        "compare": compare,
    });
    serde_json::from_value(line).expect("fixture produces a valid report line")
}

fn assert_case_id(case_id: &str, fixture: &Value) {
    assert_eq!(case_id, fixture["caseId"].as_str().unwrap());
    assert!(
        case_id.len() == 16
            && case_id
                .chars()
                .all(|character| character.is_ascii_hexdigit()),
        "caseId {case_id:?} is not the recorded 16-hex form"
    );
}

#[test]
fn every_fixture_classifies_as_documented() {
    let manifest = manifest();
    let fixtures = manifest["fixtures"].as_array().expect("fixtures array");
    assert!(fixtures.len() >= 30, "the fixture corpus stays complete");
    for entry in fixtures {
        let file = entry["file"].as_str().unwrap();
        let fixture = fixture(file);
        let project_root = fixture["projectRoot"].as_str().unwrap();
        assert_eq!(entry["caseId"], fixture["caseId"], "{file}: caseId");
        let line = report_line(&fixture);
        let document = fixture_document(&fixtures_dir(), &fixture);
        let adjudication =
            adjudicate::adjudicate(&line, None, Some(project_root), document.as_deref())
                .unwrap_or_else(|| panic!("{file}: a disagree line adjudicates"));
        let case = &adjudication.case;
        assert_case_id(&case.case_id, &fixture);
        let expected_class = entry["expect"]["class"].as_str().unwrap();
        let expected_reason = entry["expect"]["reason"].as_str().unwrap();
        assert_eq!(case.class, expected_class, "{file}: class");
        assert_eq!(case.reason, expected_reason, "{file}: reason");
        assert!(
            case.rules
                .iter()
                .any(|rule| rule == entry["rule"].as_str().unwrap()),
            "{file}: applies rule {} (got {:?})",
            entry["rule"],
            case.rules
        );
        if entry.get("counterexampleTo").is_some() {
            assert_ne!(
                case.class, "equivalent",
                "{file}: a counterexample must not be blessed as equivalent"
            );
        }
        if let Some(detail) = entry.get("expectDetail").and_then(Value::as_object) {
            for (key, value) in detail {
                assert_eq!(&case.detail[key], value, "{file}: detail {key}");
            }
        }
    }
}

#[test]
fn completion_edit_form_fixture_keeps_the_edit_form_undecided() {
    let fixture = fixture("completion-edit-form-unknown.json");
    let line = report_line(&fixture);
    let document = fixture_document(&fixtures_dir(), &fixture);
    let adjudication = adjudicate::adjudicate(
        &line,
        None,
        fixture["projectRoot"].as_str(),
        document.as_deref(),
    )
    .expect("adjudicates");
    assert_eq!(adjudication.case.class, "unknown");
    assert_eq!(adjudication.case.reason, "edit-form-differs");
    assert_eq!(
        adjudication.case.detail["mixedEditForm"],
        Value::Bool(true),
        "the two sides disagree on textEdit versus insertText"
    );
}

#[test]
fn source_documents_are_external_ets_files() {
    let manifest = manifest();
    let fixtures = manifest["fixtures"].as_array().expect("fixtures array");
    for entry in fixtures {
        let fixture = fixture(entry["file"].as_str().unwrap());
        assert!(
            fixture.get("document").is_none(),
            "{}: source text must not be inlined in JSON",
            entry["file"]
        );
        let _ = fixture_document(&fixtures_dir(), &fixture);
    }
}

#[test]
fn diagnostic_item_ledger_registers_every_official_item() {
    let manifest = manifest();
    let fixtures = manifest["fixtures"].as_array().unwrap();
    let mut registered = 0u64;
    for entry in fixtures {
        let fixture = fixture(entry["file"].as_str().unwrap());
        if fixture["method"] != "textDocument/diagnostic" {
            continue;
        }
        let line = report_line(&fixture);
        let adjudication =
            adjudicate::adjudicate(&line, None, fixture["projectRoot"].as_str(), None)
                .expect("adjudicates");
        let official_items = adjudication.case.detail["officialItems"]
            .as_u64()
            .unwrap_or(u64::MAX);
        assert_eq!(
            u64::try_from(adjudication.diagnostic_items.len()).unwrap(),
            official_items,
            "{}: one ledger row per official diagnostic item",
            entry["file"]
        );
        registered += official_items;
    }
    assert!(registered > 0, "diagnostic fixtures contribute item rows");
}

#[test]
fn symbol_key_ledger_registers_every_official_symbol() {
    let fixture = fixture("document-symbol-partial-missing.json");
    let line = report_line(&fixture);
    let adjudication = adjudicate::adjudicate(&line, None, fixture["projectRoot"].as_str(), None)
        .expect("adjudicates");
    let official_keys = adjudication.case.detail["officialKeys"].as_u64().unwrap();
    assert_eq!(
        u64::try_from(adjudication.symbol_keys.len()).unwrap(),
        adjudication.case.detail["officialEntries"]
            .as_u64()
            .unwrap(),
        "one symbol ledger row per official entry"
    );
    assert!(official_keys > 0);
    assert!(
        adjudication
            .symbol_keys
            .iter()
            .all(|key| key.shared_with_native || key.kind.is_some())
    );
}
