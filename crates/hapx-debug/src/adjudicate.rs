// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The semantic adjudication ledger.
//!
//! A v2 report already records both raw answers per compared case. This module
//! turns every raw disagreement into one adjudicated row keyed by `caseId`:
//! which semantic class the difference falls into, which rules produced that
//! class, and the method-specific counters. It also builds the item-level
//! diagnostic and document-symbol ledgers and validates that the ledger's
//! `caseId` set equals the report's raw disagreement set and the triage input.
//!
//! # Boundaries
//!
//! Everything here is pure: a [`ReportLine`] plus the triage row and (optionally)
//! the frozen request document go in, an [`Adjudication`] comes out. Reading
//! and writing files lives in the `semantic-ledger` binary. `caseId` is read
//! from the report and never recomputed; [`CASE_ID_VERSION`] is reported as the
//! identity contract instead of being re-derived.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    answers,
    diff::{self, SemanticClass, SemanticComparison, SemanticContext},
    plan::CASE_ID_VERSION,
};

/// The adjudication report schema family.
pub const REPORT_SCHEMA: &str = "hapx-debug/semantic-adjudication";
/// The adjudication report schema version.
pub const REPORT_SCHEMA_VERSION: u32 = 1;

/// Contract limitations recorded in every report.
pub const LIMITATIONS: &[&str] = &[
    "The semantic view is an adjudication aid. It never changes a run verdict, the raw values or the normalized view.",
    "caseId values are read from the report; the ledger never recomputes them, so the case-id contract stays unchanged.",
    "Target ranges are compared in protocol coordinates. A case whose two sides negotiated different encodings is unknown when its ranges differ.",
    "Completion applied text is computed from the frozen request document when its SHA-256 matches the record; without the document the normalized edit is compared, which is equivalent for one frozen document.",
    "A textEdit/insertText mix whose frozen-document result differs is unknown: the client word-range policy decides the applied text.",
    "Hover documentation is compared after decoding HTML entities and removing native annotation lines; JSDoc {@link} rendering differences remain substantive.",
    "codeAction has no positive case in the frozen baseline (empty diagnostic context); an empty answer is unknown, never equivalent.",
    "The native workspace/symbol empty-query policy returns a bounded list. A native list against an empty official list is recorded as a substantive policy difference.",
    "Toolchain classification is installation-pattern based: unmatched vendor files on both sides are a configuration difference, not a verified equivalence.",
];

/// The subset of one `run` JSONL line the adjudicator needs.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunHeader {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub project: Option<ProjectHeader>,
}

/// The project facts of a run header.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectHeader {
    #[serde(default)]
    pub root: Option<String>,
    #[serde(default)]
    pub canonical_root: Option<String>,
}

impl RunHeader {
    /// The frozen project root used to make target paths root-relative.
    pub fn project_root(&self) -> Option<&str> {
        let project = self.project.as_ref()?;
        project
            .canonical_root
            .as_deref()
            .or(project.root.as_deref())
    }
}

/// The subset of one `result` JSONL line the adjudicator needs.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportLine {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub case_id: Option<String>,
    #[serde(default)]
    pub ordinal: Option<u64>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub params: Option<Value>,
    #[serde(default)]
    pub content_sha256: Option<String>,
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub result_present: bool,
    #[serde(default)]
    pub encoding: Option<String>,
    #[serde(default)]
    pub compare: Option<ReportCompare>,
}

/// The comparison half of one `result` line.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportCompare {
    #[serde(default)]
    pub official_result: Option<Value>,
    #[serde(default)]
    pub official_result_present: bool,
    #[serde(default)]
    pub official_encoding: Option<String>,
    #[serde(default)]
    pub verdict: Option<String>,
}

/// One row of the baseline triage input (`case-triage.jsonl`).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TriageRecord {
    pub case_id: String,
    #[serde(default)]
    pub ordinal: Option<u64>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub raw_byte_offset: Option<u64>,
}

/// One adjudicated `caseId`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdjudicatedCase {
    pub case_id: String,
    pub ordinal: u64,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prior_category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prior_status: Option<String>,
    pub class: String,
    pub reason: String,
    pub rules: Vec<String>,
    pub hapx_only: u64,
    pub official_only: u64,
    pub shared: u64,
    pub detail: Value,
}

/// One official diagnostic item registered in the item ledger.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticItemRecord {
    pub case_id: String,
    pub item_index: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// `official-only` or `shared`.
    pub verdict: &'static str,
    pub code: String,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub severity: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range: Option<Value>,
    pub message: String,
}

/// One official document/workspace symbol key registered in the symbol ledger.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SymbolKeyRecord {
    pub case_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    pub name: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    pub shared_with_native: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind_matches_native: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selection_range_matches_native: Option<bool>,
}

/// One adjudicated case plus the item-level rows it contributes.
#[derive(Debug, Clone, Serialize)]
pub struct Adjudication {
    pub case: AdjudicatedCase,
    #[serde(skip)]
    pub diagnostic_items: Vec<DiagnosticItemRecord>,
    #[serde(skip)]
    pub symbol_keys: Vec<SymbolKeyRecord>,
}

fn raw_result(line: &ReportLine) -> Value {
    line.result.clone().unwrap_or(Value::Null)
}

fn position_from_params(params: Option<&Value>) -> Option<answers::Position> {
    answers::parse_position(params?.get("position")?)
}

fn include_declaration(params: Option<&Value>) -> Option<bool> {
    params?.get("context")?.get("includeDeclaration")?.as_bool()
}

fn query_from_params(params: Option<&Value>) -> Option<&str> {
    params?.get("query")?.as_str()
}

fn context<'a>(
    line: &'a ReportLine,
    project_root: Option<&'a str>,
    document: Option<&'a str>,
) -> SemanticContext<'a> {
    let compare = line.compare.as_ref();
    let method = line.method.as_deref().unwrap_or_default();
    let document = if method == "textDocument/completion" || method == "textDocument/codeAction" {
        document
    } else {
        None
    };
    SemanticContext {
        project_root,
        request_file: line.file.as_deref(),
        request_position: position_from_params(line.params.as_ref()),
        include_declaration: include_declaration(line.params.as_ref()),
        query: query_from_params(line.params.as_ref()),
        hapx_document: document,
        official_document: document,
        hapx_encoding: line.encoding.as_deref().unwrap_or("utf-16"),
        official_encoding: compare
            .and_then(|compare| compare.official_encoding.as_deref())
            .unwrap_or("utf-16"),
    }
}

fn official_value(line: &ReportLine) -> Value {
    line.compare
        .as_ref()
        .and_then(|compare| compare.official_result.clone())
        .unwrap_or(Value::Null)
}

fn diagnostic_ledger(
    line: &ReportLine,
    hapx: &Value,
    official: &Value,
) -> Vec<DiagnosticItemRecord> {
    let native_items = answers::diagnostic_items(hapx);
    let mut remaining = BTreeMap::new();
    for item in &native_items {
        *remaining.entry(item.clone()).or_insert(0u64) += 1;
    }
    answers::diagnostic_items(official)
        .into_iter()
        .enumerate()
        .map(|(index, item)| {
            let verdict = match remaining.get_mut(&item) {
                Some(count) if *count > 0 => {
                    *count -= 1;
                    "shared"
                }
                _ => "official-only",
            };
            DiagnosticItemRecord {
                case_id: line.case_id.clone().unwrap_or_default(),
                item_index: u64::try_from(index).unwrap_or(u64::MAX),
                file: line.file.clone(),
                verdict,
                code: item.code,
                source: item.source,
                severity: item.severity,
                range: item.range.map(|range| {
                    serde_json::json!({
                        "start": { "line": range.start.line, "character": range.start.character },
                        "end": { "line": range.end.line, "character": range.end.character },
                    })
                }),
                message: item.message,
            }
        })
        .collect()
}

fn symbol_ledger(
    line: &ReportLine,
    hapx: &Value,
    official: &Value,
    project_root: Option<&str>,
) -> Vec<SymbolKeyRecord> {
    let workspace = line.method.as_deref() == Some("workspace/symbol");
    let request_file = if workspace {
        None
    } else {
        line.file.as_deref()
    };
    let native_entries = answers::symbol_entries(hapx, request_file, project_root);
    let mut native: BTreeMap<_, _> = BTreeMap::new();
    for entry in &native_entries {
        native
            .entry((
                entry.name.clone(),
                entry.file.path.clone(),
                entry.start.map(|position| position.line),
            ))
            .or_insert(entry);
    }
    answers::symbol_entries(official, request_file, project_root)
        .into_iter()
        .map(|entry| {
            let key = (
                entry.name.clone(),
                entry.file.path.clone(),
                entry.start.map(|position| position.line),
            );
            let counterpart = native.get(&key);
            SymbolKeyRecord {
                case_id: line.case_id.clone().unwrap_or_default(),
                file: line.file.clone(),
                name: entry.name,
                path: entry.file.path,
                start_line: key.2,
                kind: entry.kind,
                container: entry.container,
                shared_with_native: counterpart.is_some(),
                kind_matches_native: counterpart.map(|native| native.kind == entry.kind),
                selection_range_matches_native: counterpart
                    .map(|native| native.selection_range == entry.selection_range),
            }
        })
        .collect()
}

/// Adjudicate one report line.
///
/// Returns `None` for anything that is not a compared (raw-disagreement)
/// result line. The semantic view is only meaningful for `disagree` verdicts;
/// a reference failure is a run-level fact the raw report already classifies.
pub fn adjudicate(
    line: &ReportLine,
    prior: Option<&TriageRecord>,
    project_root: Option<&str>,
    document: Option<&str>,
) -> Option<Adjudication> {
    if line.kind != "result" {
        return None;
    }
    let case_id = line.case_id.clone()?;
    let method = line.method.clone()?;
    let compare = line.compare.as_ref()?;
    if compare.verdict.as_deref() != Some("disagree") {
        return None;
    }
    let hapx = raw_result(line);
    let official = official_value(line);
    let context = context(line, project_root, document);
    let comparison = diff::compare_semantic(&method, &hapx, &official, &context);
    let semantic = |comparison: &SemanticComparison| AdjudicatedCase {
        case_id: case_id.clone(),
        ordinal: line.ordinal.unwrap_or(0),
        method: method.clone(),
        file: line.file.clone(),
        prior_category: prior.and_then(|prior| prior.category.clone()),
        prior_status: prior.and_then(|prior| prior.status.clone()),
        class: comparison.class.as_str().to_owned(),
        reason: comparison.reason.to_owned(),
        rules: comparison
            .rules
            .iter()
            .map(|rule| (*rule).to_owned())
            .collect(),
        hapx_only: comparison.hapx_only,
        official_only: comparison.official_only,
        shared: comparison.shared,
        detail: comparison.detail.clone(),
    };
    let diagnostic_items = if method == "textDocument/diagnostic" {
        diagnostic_ledger(line, &hapx, &official)
    } else {
        Vec::new()
    };
    let symbol_keys = if method == "textDocument/documentSymbol" || method == "workspace/symbol" {
        symbol_ledger(line, &hapx, &official, project_root)
    } else {
        Vec::new()
    };
    Some(Adjudication {
        case: semantic(&comparison),
        diagnostic_items,
        symbol_keys,
    })
}

/// Per-class counts for one group.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassTotals {
    pub raw_disagreements: u64,
    pub equivalent: u64,
    pub representational: u64,
    pub toolchain: u64,
    pub substantive: u64,
    pub unknown: u64,
}

impl ClassTotals {
    pub fn record(&mut self, class: SemanticClass) {
        self.raw_disagreements += 1;
        match class {
            SemanticClass::Equivalent => self.equivalent += 1,
            SemanticClass::Representational => self.representational += 1,
            SemanticClass::Toolchain => self.toolchain += 1,
            SemanticClass::Substantive => self.substantive += 1,
            SemanticClass::Unknown => self.unknown += 1,
        }
    }
}

/// Per-class counts plus a reason histogram for one method or prior category.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupLedger {
    #[serde(flatten)]
    pub classes: ClassTotals,
    pub reasons: BTreeMap<String, u64>,
}

impl GroupLedger {
    fn record(&mut self, case: &AdjudicatedCase) {
        self.classes.record(class_of(case));
        *self.reasons.entry(case.reason.clone()).or_insert(0) += 1;
    }
}

fn class_of(case: &AdjudicatedCase) -> SemanticClass {
    match case.class.as_str() {
        "equivalent" => SemanticClass::Equivalent,
        "representational" => SemanticClass::Representational,
        "toolchain" => SemanticClass::Toolchain,
        "unknown" => SemanticClass::Unknown,
        _ => SemanticClass::Substantive,
    }
}

/// Counts for the diagnostic item ledger.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticLedgerSummary {
    pub cases: u64,
    pub items: u64,
    pub official_only: u64,
    pub shared: u64,
    pub by_code: BTreeMap<String, u64>,
    pub by_source: BTreeMap<String, u64>,
}

impl DiagnosticLedgerSummary {
    fn record(&mut self, items: &[DiagnosticItemRecord]) {
        self.cases += 1;
        for item in items {
            self.items += 1;
            match item.verdict {
                "shared" => self.shared += 1,
                _ => self.official_only += 1,
            }
            *self.by_code.entry(item.code.clone()).or_insert(0) += 1;
            *self.by_source.entry(item.source.clone()).or_insert(0) += 1;
        }
    }
}

/// Counts for the document-symbol key ledger.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SymbolLedgerSummary {
    pub cases: u64,
    pub official_entries: u64,
    pub official_keys: u64,
    pub native_keys: u64,
    pub shared_keys: u64,
    pub hapx_only_keys: u64,
    pub official_only_keys: u64,
    pub shared_kind_differs: u64,
    pub shared_selection_range_differs: u64,
    pub registered_keys: u64,
}

impl SymbolLedgerSummary {
    fn record(&mut self, case: &AdjudicatedCase, keys: &[SymbolKeyRecord]) {
        self.cases += 1;
        self.registered_keys += u64::try_from(keys.len()).unwrap_or(u64::MAX);
        let detail = &case.detail;
        let number = |key: &str| detail.get(key).and_then(Value::as_u64).unwrap_or(0);
        self.official_entries += number("officialEntries");
        self.official_keys += number("officialKeys");
        self.native_keys += number("hapxKeys");
        self.shared_keys += number("sharedKeys");
        self.hapx_only_keys += number("hapxOnlyKeys");
        self.official_only_keys += number("officialOnlyKeys");
        self.shared_kind_differs += number("kindDiffers");
        self.shared_selection_range_differs += number("selectionRangeDiffers");
    }
}

/// The accumulated ledger of one adjudication run.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Ledger {
    pub totals: ClassTotals,
    pub by_method: BTreeMap<String, GroupLedger>,
    pub by_prior_status: BTreeMap<String, GroupLedger>,
    pub by_method_category: BTreeMap<String, GroupLedger>,
    pub diagnostics: DiagnosticLedgerSummary,
    pub document_symbols: SymbolLedgerSummary,
    #[serde(skip)]
    pub case_ids: BTreeSet<String>,
    #[serde(skip)]
    pub duplicates: u64,
    #[serde(skip)]
    pub pending: u64,
}

impl Ledger {
    pub fn record(&mut self, adjudication: &Adjudication) {
        let case = &adjudication.case;
        self.totals.record(class_of(case));
        self.by_method
            .entry(case.method.clone())
            .or_default()
            .record(case);
        let status = case
            .prior_status
            .clone()
            .unwrap_or_else(|| "unknown".to_owned());
        if status == "needs_case_confirmation" {
            self.pending += 1;
        }
        self.by_prior_status.entry(status).or_default().record(case);
        let category = case
            .prior_category
            .clone()
            .unwrap_or_else(|| "unclassified".to_owned());
        self.by_method_category
            .entry(format!("{}/{}", case.method, category))
            .or_default()
            .record(case);
        if case.method == "textDocument/diagnostic" {
            self.diagnostics.record(&adjudication.diagnostic_items);
        }
        if case.method == "textDocument/documentSymbol" || case.method == "workspace/symbol" {
            self.document_symbols
                .record(case, &adjudication.symbol_keys);
        }
        if !self.case_ids.insert(case.case_id.clone()) {
            self.duplicates += 1;
        }
    }
}

/// Scope counts for the report.
#[derive(Debug, Clone, Copy, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Scope {
    pub raw_disagreements: u64,
    pub pending_confirmation: u64,
    pub previously_confirmed: u64,
}

impl Scope {
    pub fn from_ledger(ledger: &Ledger) -> Self {
        let raw_disagreements = ledger.totals.raw_disagreements;
        Self {
            raw_disagreements,
            pending_confirmation: ledger.pending,
            previously_confirmed: raw_disagreements.saturating_sub(ledger.pending),
        }
    }
}

/// The `caseId` set validation result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaseIdCheck {
    pub comparison_disagreements: u64,
    pub triage_cases: u64,
    pub ledger_cases: u64,
    pub duplicate_comparison_case_ids: u64,
    pub duplicate_ledger_case_ids: u64,
    pub missing_from_ledger: u64,
    pub unexpected_in_ledger: u64,
    pub comparison_missing_from_triage: u64,
    pub triage_missing_from_comparison: u64,
    pub equal: bool,
}

/// Validate that the ledger covers exactly the raw disagreements and that the
/// triage input names exactly the same cases.
///
/// "Equal" means: no duplicate `caseId` in the comparison scan, no duplicate in
/// the ledger, no case missing from the ledger, no unexpected ledger row, and
/// the comparison and triage sets are identical. `caseId` values themselves are
/// never recomputed here.
pub fn check_case_ids(
    comparison: &BTreeSet<String>,
    triage: &BTreeSet<String>,
    ledger: &BTreeSet<String>,
    duplicate_comparison: u64,
    duplicate_ledger: u64,
) -> CaseIdCheck {
    let missing_from_ledger = comparison.difference(ledger).count();
    let unexpected_in_ledger = ledger.difference(comparison).count();
    let comparison_missing_from_triage = comparison.difference(triage).count();
    let triage_missing_from_comparison = triage.difference(comparison).count();
    let equal = duplicate_comparison == 0
        && duplicate_ledger == 0
        && missing_from_ledger == 0
        && unexpected_in_ledger == 0
        && comparison_missing_from_triage == 0
        && triage_missing_from_comparison == 0;
    CaseIdCheck {
        comparison_disagreements: u64::try_from(comparison.len()).unwrap_or(u64::MAX),
        triage_cases: u64::try_from(triage.len()).unwrap_or(u64::MAX),
        ledger_cases: u64::try_from(ledger.len()).unwrap_or(u64::MAX),
        duplicate_comparison_case_ids: duplicate_comparison,
        duplicate_ledger_case_ids: duplicate_ledger,
        missing_from_ledger: u64::try_from(missing_from_ledger).unwrap_or(u64::MAX),
        unexpected_in_ledger: u64::try_from(unexpected_in_ledger).unwrap_or(u64::MAX),
        comparison_missing_from_triage: u64::try_from(comparison_missing_from_triage)
            .unwrap_or(u64::MAX),
        triage_missing_from_comparison: u64::try_from(triage_missing_from_comparison)
            .unwrap_or(u64::MAX),
        equal,
    }
}

/// One hashed input file.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InputFile {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub bytes: u64,
    pub sha256: String,
}

/// The report inputs and contract versions.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Inputs {
    pub comparison: InputFile,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub triage: Option<InputFile>,
}

/// The complete adjudication report.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdjudicationReport {
    pub schema: String,
    pub schema_version: u32,
    pub semantic_version: String,
    pub comparison_version: String,
    pub case_id_version: String,
    pub inputs: Inputs,
    pub scope: Scope,
    pub case_id_check: CaseIdCheck,
    pub totals: ClassTotals,
    pub by_method: BTreeMap<String, GroupLedger>,
    pub by_prior_status: BTreeMap<String, GroupLedger>,
    pub by_method_category: BTreeMap<String, GroupLedger>,
    pub diagnostics: DiagnosticLedgerSummary,
    pub document_symbols: SymbolLedgerSummary,
    pub limitations: Vec<String>,
}

impl AdjudicationReport {
    pub fn new(inputs: Inputs, ledger: &Ledger, case_id_check: CaseIdCheck) -> Self {
        Self {
            schema: REPORT_SCHEMA.to_owned(),
            schema_version: REPORT_SCHEMA_VERSION,
            semantic_version: answers::SEMANTIC_VERSION.to_owned(),
            comparison_version: diff::SEMANTIC_COMPARISON_VERSION.to_owned(),
            case_id_version: CASE_ID_VERSION.to_owned(),
            inputs,
            scope: Scope::from_ledger(ledger),
            case_id_check,
            totals: ledger.totals,
            by_method: ledger.by_method.clone(),
            by_prior_status: ledger.by_prior_status.clone(),
            by_method_category: ledger.by_method_category.clone(),
            diagnostics: ledger.diagnostics.clone(),
            document_symbols: ledger.document_symbols.clone(),
            limitations: LIMITATIONS.iter().map(|line| (*line).to_owned()).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn report_line(case_id: &str, method: &str, hapx: Value, official: Value) -> ReportLine {
        serde_json::from_value(json!({
            "type": "result",
            "caseId": case_id,
            "ordinal": 7,
            "method": method,
            "file": "entry/src/main/ets/view/A.ets",
            "params": {"textDocument": {"uri": "file:///workspace/project/entry/src/main/ets/view/A.ets"},
                       "position": {"line": 1, "character": 2},
                       "context": {"includeDeclaration": true}},
            "encoding": "utf-16",
            "resultPresent": true,
            "result": hapx,
            "compare": {
                "verdict": "disagree",
                "officialResultPresent": true,
                "officialResult": official,
                "officialEncoding": "utf-16"
            }
        }))
        .expect("valid report line")
    }

    #[test]
    fn only_raw_disagreements_are_adjudicated() {
        let line = report_line(
            "0123456789abcdef",
            "textDocument/hover",
            json!(null),
            json!(null),
        );
        assert!(adjudicate(&line, None, None, None).is_some());
        let mut line = report_line(
            "0123456789abcdef",
            "textDocument/hover",
            json!(null),
            json!(null),
        );
        line.compare.as_mut().unwrap().verdict = Some("agree".to_owned());
        assert!(adjudicate(&line, None, None, None).is_none());
        let mut line = report_line(
            "0123456789abcdef",
            "textDocument/hover",
            json!(null),
            json!(null),
        );
        line.kind = "summary".to_owned();
        assert!(adjudicate(&line, None, None, None).is_none());
    }

    #[test]
    fn unknown_class_is_preserved_and_counted() {
        let line = report_line(
            "aaaaaaaaaaaaaaaa",
            "textDocument/codeAction",
            json!([]),
            json!([]),
        );
        let prior = TriageRecord {
            case_id: "aaaaaaaaaaaaaaaa".to_owned(),
            ordinal: Some(1),
            method: Some("textDocument/codeAction".to_owned()),
            category: Some("empty_code_action_context".to_owned()),
            status: Some("needs_case_confirmation".to_owned()),
            raw_byte_offset: Some(0),
        };
        let adjudication = adjudicate(&line, Some(&prior), None, None).expect("adjudicates");
        assert_eq!(adjudication.case.class, "unknown");
        let mut ledger = Ledger::default();
        ledger.record(&adjudication);
        assert_eq!(ledger.totals.unknown, 1);
        assert_eq!(ledger.totals.raw_disagreements, 1);
        assert_eq!(ledger.pending, 1);
        assert_eq!(
            ledger.by_method["textDocument/codeAction"].classes.unknown,
            1
        );
        assert_eq!(
            ledger.by_method_category["textDocument/codeAction/empty_code_action_context"]
                .classes
                .unknown,
            1
        );
        assert_eq!(Scope::from_ledger(&ledger).pending_confirmation, 1);
    }

    #[test]
    fn case_id_check_reports_every_set_error() {
        let comparison: BTreeSet<String> = ["a", "b", "c"].into_iter().map(str::to_owned).collect();
        let triage: BTreeSet<String> = ["a", "b", "c"].into_iter().map(str::to_owned).collect();
        let ledger: BTreeSet<String> = ["a", "b", "c"].into_iter().map(str::to_owned).collect();
        let check = check_case_ids(&comparison, &triage, &ledger, 0, 0);
        assert!(check.equal);

        let short_ledger: BTreeSet<String> = ["a", "b"].into_iter().map(str::to_owned).collect();
        let check = check_case_ids(&comparison, &triage, &short_ledger, 0, 0);
        assert!(!check.equal);
        assert_eq!(check.missing_from_ledger, 1);

        let extra_ledger: BTreeSet<String> = ["a", "b", "c", "d"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let check = check_case_ids(&comparison, &triage, &extra_ledger, 0, 0);
        assert_eq!(check.unexpected_in_ledger, 1);

        let check = check_case_ids(&comparison, &triage, &ledger, 1, 1);
        assert!(!check.equal);
        assert_eq!(check.duplicate_comparison_case_ids, 1);
        assert_eq!(check.duplicate_ledger_case_ids, 1);

        let other_triage: BTreeSet<String> = ["a", "b"].into_iter().map(str::to_owned).collect();
        let check = check_case_ids(&comparison, &other_triage, &ledger, 0, 0);
        assert_eq!(check.comparison_missing_from_triage, 1);
        assert_eq!(check.triage_missing_from_comparison, 0);
    }

    #[test]
    fn diagnostic_items_are_registered_one_row_each() {
        let line = report_line(
            "bbbbbbbbbbbbbbbb",
            "textDocument/diagnostic",
            json!({"kind": "full", "items": []}),
            json!({"kind": "full", "resultId": "v1", "items": [
                {"code": 28057, "source": "tsCheck", "severity": 2,
                 "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 4}},
                 "message": "not supported"},
                {"code": "addTryCatch", "source": "etsLint", "severity": 2,
                 "range": {"start": {"line": 9, "character": 4}, "end": {"line": 9, "character": 8}},
                 "message": "wrap in try/catch"}
            ]}),
        );
        let adjudication = adjudicate(&line, None, None, None).expect("adjudicates");
        assert_eq!(adjudication.case.class, "substantive");
        assert_eq!(adjudication.case.reason, "missing-native");
        assert_eq!(adjudication.diagnostic_items.len(), 2);
        assert!(
            adjudication
                .diagnostic_items
                .iter()
                .all(|item| item.verdict == "official-only")
        );
        let mut ledger = Ledger::default();
        ledger.record(&adjudication);
        assert_eq!(ledger.diagnostics.items, 2);
        assert_eq!(ledger.diagnostics.by_code["28057"], 1);
        assert_eq!(ledger.diagnostics.by_source["etsLint"], 1);
    }

    #[test]
    fn report_records_the_frozen_contract_versions() {
        let report = AdjudicationReport::new(
            Inputs::default(),
            &Ledger::default(),
            CaseIdCheck {
                comparison_disagreements: 0,
                triage_cases: 0,
                ledger_cases: 0,
                duplicate_comparison_case_ids: 0,
                duplicate_ledger_case_ids: 0,
                missing_from_ledger: 0,
                unexpected_in_ledger: 0,
                comparison_missing_from_triage: 0,
                triage_missing_from_comparison: 0,
                equal: true,
            },
        );
        assert_eq!(report.schema, REPORT_SCHEMA);
        assert_eq!(report.case_id_version, crate::plan::CASE_ID_VERSION);
        assert_eq!(report.semantic_version, crate::answers::SEMANTIC_VERSION);
        assert_eq!(
            report.comparison_version,
            crate::diff::SEMANTIC_COMPARISON_VERSION
        );
        assert!(!report.limitations.is_empty());
    }
}
