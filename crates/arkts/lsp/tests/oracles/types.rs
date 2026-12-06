//! Contract tests for the checker type oracle (gap plan P4.0, milestone
//! P4.0 "type oracle and contract").
//!
//! Normal runs validate only committed files: the manifest schema and corpus
//! shape, the driver's two-phase contract, and a *blessed* baseline whose
//! case-id set, identity block and derived audit lists all agree with the
//! manifest. They never read an external DevEco installation.
//!
//! The committed baseline was produced by
//! `tests/reference/types/update_type_baseline.js --bless`; a placeholder with
//! `blessed: false` must never be consumed as verified reference output, so
//! every read goes through [`verified_results`].
//!
//! The corpus is append-only, so a case whose annotation the reference
//! contradicted is kept with its original id/source/polarity and annotated in
//! the manifest's `knownDivergences` block instead of being deleted or
//! rewritten. Normal runs enforce a bijection between that block and the
//! blessed `expectationMismatches` list, so a divergence can never be
//! unowned and an annotation can never go stale.
//!
//! The ignored test reruns the read-only collector against
//! `HAPX_DEVECO_ROOT` and compares the identity block and every collected
//! semantic observation field by field, printing a readable per-case diff.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use arkts_lsp_test_support::deveco;
use arkts_lsp_test_support::optin;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const TYPE_CASES: &str = include_str!("../reference/types/type_cases.json");
const TYPE_BASELINE: &str = include_str!("../reference/types/type_baseline.json");
const TYPE_DRIVER: &str = include_str!("../reference/types/type_oracle.js");

/// Categories required by gap plan §6 P4.0. The plan text enumerates these
/// eight names while calling them "seven categories"; the manifest follows
/// the enumerated list so neither reading is silently dropped.
const REQUIRED_CATEGORIES: [&str; 8] = [
    "arkui",
    "flow",
    "function",
    "generic",
    "literal",
    "object",
    "primitive",
    "union",
];

/// P4.0 requires at least 20 positive and 20 negative cases per category.
const MIN_CASES_PER_CATEGORY: usize = 20;
const MIN_CASES_PER_EXPECTATION: usize = 20;
const MIN_TOTAL_CASES: usize = 160;

/// Reads reference results only from a baseline that is explicitly blessed
/// and non-empty. An unblessed placeholder must never masquerade as verified
/// compiler output.
fn verified_results(baseline: &Value) -> Option<&Vec<Value>> {
    if baseline["blessed"] != json!(true) {
        return None;
    }
    let results = baseline["results"].as_array()?;
    if results.is_empty() {
        return None;
    }
    Some(results)
}

fn assert_position(position: &Value, context: &str) {
    assert!(position["line"].is_u64(), "{context}: line");
    assert!(position["character"].is_u64(), "{context}: character");
}

fn assert_semantic_diagnostic(diagnostic: &Value, context: &str) {
    assert!(diagnostic["code"].is_u64(), "{context}: code");
    assert_eq!(diagnostic["category"], "Error", "{context}: category");
    assert!(diagnostic["message"].is_string(), "{context}: message");
    assert!(diagnostic["startOffset"].is_u64(), "{context}: startOffset");
    assert!(diagnostic["endOffset"].is_u64(), "{context}: endOffset");
    assert_position(&diagnostic["start"], context);
    assert_position(&diagnostic["end"], context);
    let start = diagnostic["startOffset"].as_u64().expect("startOffset");
    let end = diagnostic["endOffset"].as_u64().expect("endOffset");
    assert!(end >= start, "{context}: endOffset before startOffset");
}

fn assert_observation(observation: &Value, context: &str) {
    assert!(observation["label"].is_string(), "{context}: label");
    assert!(
        observation["expression"].is_string(),
        "{context}: expression"
    );
    match observation["status"].as_str().expect("observation status") {
        "resolved" => {
            assert!(observation["type"].is_string(), "{context}: type");
            assert!(observation["typeFlags"].is_string(), "{context}: typeFlags");
            assert!(observation["nodeKind"].is_string(), "{context}: nodeKind");
            assert!(
                observation["matchCount"].as_u64().unwrap_or(0) >= 1,
                "{context}: matchCount"
            );
        }
        "unresolved" => {
            assert!(observation["reason"].is_string(), "{context}: reason");
        }
        other => panic!("{context}: unknown observation status {other:?}"),
    }
}

/// Recomputes the two audit lists the collector derives, so the committed
/// baseline cannot drift from its own results.
fn derived_audit_lists(results: &[Value]) -> (Vec<Value>, Vec<Value>) {
    let mut skipped = Vec::new();
    let mut mismatches = Vec::new();
    for result in results {
        let status = result["status"].as_str().expect("result status");
        if status != "collected" {
            skipped.push(json!({
                "id": result["id"],
                "reason": result["reason"],
            }));
            continue;
        }
        let diagnostics = result["semanticDiagnostics"]
            .as_array()
            .expect("semanticDiagnostics");
        let expects_diagnostics = result["expectation"] == "negative";
        if diagnostics.is_empty() == expects_diagnostics {
            mismatches.push(json!({
                "id": result["id"],
                "expectation": result["expectation"],
                "semanticDiagnosticCount": diagnostics.len(),
            }));
        }
    }
    (skipped, mismatches)
}

#[test]
fn type_oracle_driver_declares_the_checker_phase_contract() {
    // The two-phase boundary: this collector owns the checker/semantic phase.
    assert!(TYPE_DRIVER.contains("program.getSemanticDiagnostics"));
    assert!(
        TYPE_DRIVER.contains("checker.getTypeAtLocation")
            || TYPE_DRIVER.contains("getTypeAtLocation")
    );
    assert!(TYPE_DRIVER.contains("typeToString"));
    assert!(TYPE_DRIVER.contains("ts.ScriptKind.ETS"));
    assert!(TYPE_DRIVER.contains("NORMALIZATION_VERSION = 1"));
    assert!(TYPE_DRIVER.contains("compilerSha256"));
    assert!(TYPE_DRIVER.contains("declarationsSha256"));

    // Parse diagnostics are only consulted as a phase gate and are never
    // recorded as oracle output; syntax trees are owned by the syntax oracle.
    assert!(TYPE_DRIVER.contains("parseDiagnostics"));
    assert!(!TYPE_DRIVER.contains("parseDiagnostics:"));
    assert!(!TYPE_DRIVER.contains("summarizeNode"));
    assert!(!TYPE_DRIVER.contains("aceProject/"));
    // Read-only and offline: no writes and no network APIs.
    assert!(TYPE_DRIVER.contains("type oracle is read-only"));
    assert!(!TYPE_DRIVER.contains("http.get"));
    assert!(!TYPE_DRIVER.contains("https.get"));
}

#[test]
fn type_case_manifest_is_wellformed_and_categorized() {
    let request: Value = serde_json::from_str(TYPE_CASES).expect("valid type case manifest");

    // The manifest schema is closed: the corpus may only grow through new
    // cases plus the explicit `knownDivergences` annotations, never through a
    // silently invented field.
    let mut manifest_keys: Vec<&str> = request
        .as_object()
        .expect("manifest object")
        .keys()
        .map(String::as_str)
        .collect();
    manifest_keys.sort_unstable();
    assert_eq!(
        manifest_keys,
        [
            "caseKind",
            "cases",
            "components",
            "knownDivergences",
            "schemaVersion",
            "scope",
        ],
        "manifest schema must stay append-only and annotation-explicit"
    );

    assert_eq!(request["schemaVersion"], 1, "manifest schemaVersion");
    assert_eq!(request["caseKind"], "type-checker", "manifest caseKind");
    assert_eq!(request["scope"], "semantic", "manifest scope");

    let cases = request["cases"].as_array().expect("manifest cases array");
    assert!(
        cases.len() >= MIN_TOTAL_CASES,
        "type corpus needs at least {MIN_TOTAL_CASES} cases, found {}",
        cases.len()
    );

    let mut ids = std::collections::BTreeSet::new();
    let mut per_category = std::collections::BTreeMap::<&str, (usize, usize)>::new();
    let mut totals = (0usize, 0usize);
    for case in cases {
        let id = case["id"].as_str().expect("case id");
        assert!(!id.is_empty(), "empty case id");
        assert!(ids.insert(id), "duplicate case id: {id}");

        let category = case["category"].as_str().expect("case category");
        assert!(
            REQUIRED_CATEGORIES.contains(&category),
            "unknown category {category:?} on case {id}"
        );
        let expectation = case["expectation"].as_str().expect("case expectation");
        assert!(
            matches!(expectation, "positive" | "negative"),
            "case {id} expectation must be positive|negative, found {expectation:?}"
        );
        let counters = per_category.entry(category).or_default();
        match expectation {
            "positive" => {
                counters.0 += 1;
                totals.0 += 1;
            }
            _ => {
                counters.1 += 1;
                totals.1 += 1;
            }
        }

        let source = case["source"].as_str().expect("case source");
        assert!(!source.trim().is_empty(), "case {id} has empty source");

        if let Some(observations) = case.get("observe") {
            let observations = observations.as_array().expect("case observe array");
            for observation in observations {
                assert!(observation["label"].is_string(), "{id}: observe label");
                assert!(
                    observation["expression"].is_string(),
                    "{id}: observe expression"
                );
            }
        }
    }

    for category in REQUIRED_CATEGORIES {
        let (positive, negative) = per_category.get(category).copied().unwrap_or((0, 0));
        assert!(
            positive >= MIN_CASES_PER_CATEGORY,
            "category {category} needs at least {MIN_CASES_PER_CATEGORY} positive cases, found {positive}"
        );
        assert!(
            negative >= MIN_CASES_PER_CATEGORY,
            "category {category} needs at least {MIN_CASES_PER_CATEGORY} negative cases, found {negative}"
        );
    }
    assert!(totals.0 > 0 && totals.1 > 0, "corpus needs both polarities");
}

#[test]
fn type_baseline_is_blessed_identity_pinned_and_bound_to_the_manifest() {
    let request: Value = serde_json::from_str(TYPE_CASES).expect("valid type case manifest");
    let baseline: Value = serde_json::from_str(TYPE_BASELINE).expect("valid type baseline");

    assert_eq!(baseline["schemaVersion"], 1, "baseline schemaVersion");
    assert_eq!(baseline["normalizationVersion"], 1, "normalizationVersion");
    assert_eq!(baseline["caseKind"], "type-checker");
    assert_eq!(baseline["scope"], "semantic");
    // The baseline is a blessed artifact: its recorded generator identity is
    // part of the bytes the no-re-bless rule pins, so it still
    // names the pre-migration path even though the driver now lives under
    // `tests/reference/types/`. Updating this string is a re-bless, not a move.
    assert_eq!(
        baseline["generatedBy"],
        "tests/oracle/update_type_baseline.js"
    );
    assert_eq!(baseline["blessed"], true, "baseline must be blessed");

    // Compiler/SDK identity stays pinned to the same DevEco baseline as the
    // syntax oracle so checker results are comparable per release.
    let reference = &baseline["reference"];
    assert_eq!(reference["devecoVersion"], "26.0.0.821");
    assert_eq!(reference["devecoBuild"], "261.23567.138.36.2600821");
    assert_eq!(
        reference["standardIndexSha256"],
        "7b95eac4b3247ad2aa19eb5bfdf82532cb4fee8bd86d1d686eebf29170dbcf41"
    );
    assert_eq!(reference["compilerVersion"], "4.9.5");
    assert_eq!(
        reference["packageVersion"],
        "4.9.5-h1.AllScenario.devecostudio.r578"
    );
    assert_eq!(
        reference["compilerSha256"],
        "a5edb97fa194adb6a0cb4dd45ec924371c98982e051303c580dec3721169d514"
    );
    assert_eq!(reference["syntaxKindCount"], 365);
    assert_eq!(reference["sdk"]["available"], true, "sdk must be pinned");
    assert_eq!(reference["sdk"]["apiVersion"], "26");
    assert_eq!(reference["sdk"]["version"], "26.0.0.105");
    assert!(
        reference["sdk"]["declarationCount"].as_u64().unwrap_or(0) > 0,
        "sdk declaration count"
    );
    assert!(
        reference["sdk"]["declarationsSha256"]
            .as_str()
            .is_some_and(|value| value.len() == 64),
        "sdk declarations SHA-256"
    );
    assert!(
        reference["node"]["version"]
            .as_str()
            .unwrap_or("")
            .starts_with('v'),
        "node version"
    );
    assert!(
        !reference["os"]["platform"]
            .as_str()
            .unwrap_or("")
            .is_empty(),
        "os platform"
    );

    // The baseline binds itself to the exact manifest bytes; regenerating
    // cases without re-blessing the baseline fails this hash check.
    let request_hash = format!("{:x}", Sha256::digest(TYPE_CASES.as_bytes()));
    assert_eq!(baseline["requestSha256"], request_hash);

    let cases = request["cases"].as_array().expect("manifest cases");
    let results = verified_results(&baseline).expect("blessed reference results");
    assert_eq!(results.len(), cases.len(), "result/case count");

    let mut per_category = std::collections::BTreeMap::<&str, (usize, usize)>::new();
    let mut ids = std::collections::BTreeSet::new();
    for (case, result) in cases.iter().zip(results) {
        let id = case["id"].as_str().expect("case id");
        assert!(ids.insert(id), "duplicate result id: {id}");
        // Two-phase boundary at the schema level: a result carries only the
        // checker-phase fields. Parse diagnostics and syntax trees belong to
        // the syntax oracle and must never appear here (the driver-source
        // substring assertions are not enough to catch a new field).
        let mut keys: Vec<&str> = result
            .as_object()
            .expect("result object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "category",
                "expectation",
                "id",
                "observations",
                "profile",
                "semanticDiagnostics",
                "status",
            ],
            "case {id} result schema must stay checker-only"
        );
        assert_eq!(result["id"], id, "result order must mirror the manifest");
        assert_eq!(
            result["category"], case["category"],
            "result category: {id}"
        );
        assert_eq!(
            result["expectation"], case["expectation"],
            "result expectation: {id}"
        );
        let profile = result["profile"].as_str().expect("result profile");
        assert!(
            matches!(profile, "core" | "arkui"),
            "case {id} has unknown profile {profile:?}"
        );
        assert_eq!(
            profile,
            if case["category"] == "arkui" {
                "arkui"
            } else {
                "core"
            },
            "case {id} profile must follow its category"
        );

        match result["status"].as_str().expect("result status") {
            "collected" => {
                let diagnostics = result["semanticDiagnostics"]
                    .as_array()
                    .expect("semanticDiagnostics");
                for diagnostic in diagnostics {
                    assert_semantic_diagnostic(diagnostic, id);
                }
                let counters = per_category
                    .entry(case["category"].as_str().unwrap())
                    .or_default();
                let expects_diagnostics = case["expectation"] == "negative";
                if diagnostics.is_empty() != expects_diagnostics {
                    if expects_diagnostics {
                        counters.1 += 1;
                    } else {
                        counters.0 += 1;
                    }
                }
            }
            "skipped" => {
                assert!(
                    result["reason"]
                        .as_str()
                        .is_some_and(|reason| !reason.is_empty()),
                    "skipped case {id} needs a reason"
                );
                assert!(
                    result["semanticDiagnostics"]
                        .as_array()
                        .is_some_and(Vec::is_empty),
                    "skipped case {id} must not carry checker diagnostics"
                );
                assert!(
                    result["observations"].as_array().is_some_and(Vec::is_empty),
                    "skipped case {id} must not carry checker observations"
                );
            }
            other => panic!("case {id} has unknown status {other:?}"),
        }
        for observation in result["observations"].as_array().expect("observations") {
            assert_observation(observation, id);
        }
    }

    // P4.0 requires the reference-verified corpus to keep 20/20 per category,
    // so the raw manifest counts cannot be padded with divergent expectations.
    for category in REQUIRED_CATEGORIES {
        let (positive, negative) = per_category.get(category).copied().unwrap_or((0, 0));
        assert!(
            positive >= MIN_CASES_PER_EXPECTATION,
            "category {category} has only {positive} reference-verified positive cases"
        );
        assert!(
            negative >= MIN_CASES_PER_EXPECTATION,
            "category {category} has only {negative} reference-verified negative cases"
        );
    }

    // The stored audit lists are derived, so they must match a recomputation.
    let (skipped, mismatches) = derived_audit_lists(results);
    assert_eq!(baseline["skipped"], json!(skipped), "skipped audit list");
    assert_eq!(
        baseline["expectationMismatches"],
        json!(mismatches),
        "expectation mismatch audit list"
    );
}

/// The corpus is append-only (gap plan §9.14, §7 item 10 "T-ORACLE 跟进"), so
/// the cases whose annotation the reference contradicted keep their original
/// id/source/polarity. Every one of them must be owned by an entry in the
/// manifest's top-level `knownDivergences` block, which records the reference
/// codes actually observed, a reviewable reason and — where one exists — the
/// reference-verified replacement case that covers the same rule.
///
/// Normal CI enforces a bijection between that block and the blessed
/// `expectationMismatches` list: an unexplained mismatch cannot appear, a
/// stale annotation cannot survive, and a "replacement" that the reference did
/// not actually verify is rejected. This runs without any DevEco installation.
#[test]
fn known_divergences_are_annotated_and_reference_verified() {
    let manifest: Value = serde_json::from_str(TYPE_CASES).expect("valid type case manifest");
    let baseline: Value = serde_json::from_str(TYPE_BASELINE).expect("valid type baseline");
    let results = verified_results(&baseline).expect("committed baseline is blessed");

    let cases = manifest["cases"].as_array().expect("manifest cases");
    let mut case_by_id = std::collections::BTreeMap::<&str, &Value>::new();
    for case in cases {
        case_by_id.insert(case["id"].as_str().expect("case id"), case);
    }
    let mut result_by_id = std::collections::BTreeMap::<&str, &Value>::new();
    for result in results {
        result_by_id.insert(result["id"].as_str().expect("result id"), result);
    }

    let divergences = manifest["knownDivergences"]
        .as_array()
        .expect("manifest knownDivergences array");
    assert!(
        !divergences.is_empty(),
        "the retained legacy expectation mismatches must be annotated, not dropped"
    );

    let mut annotated = std::collections::BTreeSet::<String>::new();
    for entry in divergences {
        // The annotation schema is closed as well: no free-form escape hatch.
        let mut keys: Vec<&str> = entry
            .as_object()
            .expect("known divergence object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "expectation",
                "id",
                "reason",
                "referenceCodes",
                "supersededBy"
            ],
            "known divergence schema"
        );

        let id = entry["id"].as_str().expect("known divergence id");
        assert!(
            annotated.insert(id.to_string()),
            "duplicate known divergence: {id}"
        );
        let case = case_by_id
            .get(id)
            .unwrap_or_else(|| panic!("known divergence {id} is not a manifest case"));
        assert_eq!(
            entry["expectation"], case["expectation"],
            "known divergence {id} must repeat the case's declared polarity"
        );
        let reason = entry["reason"].as_str().expect("known divergence reason");
        assert!(
            reason.len() >= 40,
            "known divergence {id} needs a reviewable reason, found {reason:?}"
        );

        // The annotation has to quote the blessed reference output exactly, so
        // it can never describe a divergence the baseline does not show.
        let result = result_by_id
            .get(id)
            .unwrap_or_else(|| panic!("known divergence {id} has no blessed result"));
        assert_eq!(
            result["status"], "collected",
            "known divergence {id} must be a collected case"
        );
        let mut codes: Vec<u64> = result["semanticDiagnostics"]
            .as_array()
            .expect("semanticDiagnostics")
            .iter()
            .map(|diagnostic| diagnostic["code"].as_u64().expect("diagnostic code"))
            .collect();
        codes.sort_unstable();
        let annotated_codes: Vec<u64> = entry["referenceCodes"]
            .as_array()
            .expect("known divergence referenceCodes")
            .iter()
            .map(|code| code.as_u64().expect("reference code"))
            .collect();
        assert_eq!(
            annotated_codes, codes,
            "known divergence {id} must quote the blessed reference codes in ascending order"
        );
        assert_eq!(
            codes.is_empty(),
            entry["expectation"] == "negative",
            "known divergence {id} no longer diverges from the reference; drop the annotation"
        );

        // A replacement is only a replacement when the reference verified it:
        // collected, and its blessed polarity agrees with its expectation.
        for replacement in entry["supersededBy"]
            .as_array()
            .expect("known divergence supersededBy")
        {
            let replacement_id = replacement.as_str().expect("replacement case id");
            assert_ne!(
                replacement_id, id,
                "known divergence {id} cannot supersede itself"
            );
            let replacement_case = case_by_id
                .get(replacement_id)
                .unwrap_or_else(|| panic!("replacement {replacement_id} of {id} is not a case"));
            let replacement_result = result_by_id
                .get(replacement_id)
                .unwrap_or_else(|| panic!("replacement {replacement_id} of {id} has no result"));
            assert_eq!(
                replacement_result["status"], "collected",
                "replacement {replacement_id} of {id} must be reference-verified"
            );
            assert_eq!(
                replacement_result["semanticDiagnostics"]
                    .as_array()
                    .expect("replacement semanticDiagnostics")
                    .is_empty(),
                replacement_case["expectation"] == "positive",
                "replacement {replacement_id} of {id} must be reference-verified"
            );
        }
    }

    // Bijection with the blessed audit list: no unowned mismatch, no stale
    // annotation. A new divergence therefore cannot pass CI unnoticed.
    let mismatch_ids = baseline["expectationMismatches"]
        .as_array()
        .expect("expectationMismatches")
        .iter()
        .map(|entry| entry["id"].as_str().expect("mismatch id").to_string())
        .collect::<std::collections::BTreeSet<String>>();
    assert_eq!(
        annotated, mismatch_ids,
        "every blessed expectation mismatch needs a knownDivergences entry, and every entry a live mismatch"
    );
}

#[test]
fn unblessed_type_baseline_is_never_consumed_as_verified_output() {
    assert!(
        verified_results(&json!({"schemaVersion": 1, "blessed": false, "results": []})).is_none(),
        "empty placeholder"
    );
    assert!(
        verified_results(&json!({
            "schemaVersion": 1,
            "blessed": false,
            "results": [{"id": "guessed"}],
        }))
        .is_none(),
        "a non-empty but unblessed baseline is still not verified output"
    );
    assert!(
        verified_results(&json!({"schemaVersion": 1, "blessed": true, "results": []})).is_none(),
        "a blessed baseline without results is not consumable"
    );

    let committed: Value = serde_json::from_str(TYPE_BASELINE).expect("valid type baseline");
    assert!(
        verified_results(&committed).is_some(),
        "the committed baseline is blessed and carries results"
    );
}

/// The Rust implementation of the type-body duplicate-member rule must
/// reproduce the reference's diagnostics for the blessed manifest case
/// `obj-duplicate-prop` **verbatim**: code, UTF-16 range and message. This
/// runs in normal CI (the baseline is committed; no DevEco installation is
/// read) and is the acceptance lock for gap plan §7 item 10.
#[test]
fn type_body_duplicate_member_diagnostics_match_the_blessed_reference() {
    let manifest: Value = serde_json::from_str(TYPE_CASES).expect("valid type case manifest");
    let baseline: Value = serde_json::from_str(TYPE_BASELINE).expect("valid type baseline");
    let results = verified_results(&baseline).expect("committed baseline is blessed");

    let case = manifest["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .find(|case| case["id"] == "obj-duplicate-prop")
        .expect("manifest carries `obj-duplicate-prop`");
    let source = case["source"].as_str().expect("case source");
    assert_eq!(case["expectation"], "negative", "case expectation");

    let blessed = results
        .iter()
        .find(|result| result["id"] == "obj-duplicate-prop")
        .expect("baseline carries `obj-duplicate-prop`");
    assert_eq!(blessed["status"], "collected", "case status");
    assert_eq!(blessed["profile"], "core", "case profile");

    // Drive the real Rust pipeline stage and convert byte ranges to the
    // UTF-16 line/character positions the reference records.
    let parsed = arkts_lsp::syntax::parse(source);
    let diagnostics = arkts_lsp::analysis::diagnostics::finalize(
        arkts_lsp::analysis::type_members::duplicate_member_diagnostics(source, &parsed.green),
    );
    let document = arkts_lsp::text::Document::new(
        "file:///<ORACLE>/obj-duplicate-prop.ets",
        1,
        source.to_string(),
    );
    let line_index = document.line_index();
    let actual: Vec<Value> = diagnostics
        .iter()
        .map(|diagnostic| {
            let start = line_index.position(source, diagnostic.range.start());
            let end = line_index.position(source, diagnostic.range.end());
            json!({
                "code": diagnostic.code.number(),
                "category": "Error",
                "start": {"line": start.line, "character": start.character},
                "end": {"line": end.line, "character": end.character},
                "startOffset": u32::from(diagnostic.range.start()),
                "endOffset": u32::from(diagnostic.range.end()),
                "message": diagnostic.message,
            })
        })
        .collect();

    let expected = blessed["semanticDiagnostics"]
        .as_array()
        .expect("semanticDiagnostics");
    assert_eq!(
        actual.len(),
        expected.len(),
        "diagnostic count for `obj-duplicate-prop`: {actual:#?} vs {expected:#?}"
    );
    for (actual, expected) in actual.iter().zip(expected.iter()) {
        for field in [
            "code",
            "category",
            "start",
            "end",
            "startOffset",
            "endOffset",
            "message",
        ] {
            assert_eq!(
                actual[field], expected[field],
                "field `{field}` must match the blessed reference for {:?}",
                expected["message"]
            );
        }
    }
}

fn oracle_paths(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    (
        root.join("tools/node/bin/node"),
        root.join("plugins/openharmony/ace-server/node_modules/typescript/lib/typescript.js"),
        root.join("sdk/default/openharmony/ets"),
    )
}

fn sha256_file(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap_or_else(|error| panic!("read {path:?}: {error}"));
    format!("{:x}", Sha256::digest(&bytes))
}

fn run_type_oracle(node: &Path, typescript: &Path, sdk: &Path, request: &str) -> Value {
    let driver = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reference/types/type_oracle.js");
    let mut child = Command::new(node)
        .arg(driver)
        .arg("--typescript")
        .arg(typescript)
        .arg("--sdk")
        .arg(sdk)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn DevEco type oracle");
    child
        .stdin
        .take()
        .expect("oracle stdin")
        .write_all(request.as_bytes())
        .expect("write oracle request");
    let output = child.wait_with_output().expect("wait for type oracle");
    assert!(
        output.status.success(),
        "type oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("valid oracle JSON")
}

fn summarize_result(result: &Value) -> String {
    let id = result["id"].as_str().unwrap_or("<unknown>");
    if result["status"] != "collected" {
        return format!(
            "{id}: skipped({})",
            result["reason"].as_str().unwrap_or("?")
        );
    }
    let diagnostics = result["semanticDiagnostics"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let first = diagnostics
        .first()
        .map(|diagnostic| {
            format!(
                " first=[{}] {}",
                diagnostic["code"],
                diagnostic["message"].as_str().unwrap_or("")
            )
        })
        .unwrap_or_default();
    format!("{id}: {} diagnostic(s){first}", diagnostics.len())
}

/// Field-by-field comparison with a readable per-case diff instead of a bare
/// `assert_eq!` on two multi-megabyte JSON values.
fn assert_results_match(actual: &Value, expected: &Value) {
    let actual_results = actual["results"].as_array().expect("actual results");
    let expected_results = expected["results"].as_array().expect("expected results");
    assert_eq!(
        actual_results.len(),
        expected_results.len(),
        "type oracle result count"
    );

    let mut differences = Vec::new();
    for (collected, committed) in actual_results.iter().zip(expected_results) {
        if collected == committed {
            continue;
        }
        let mut detail = format!(
            "case {}:\n  committed: {}\n  collected: {}",
            committed["id"],
            summarize_result(committed),
            summarize_result(collected)
        );
        if collected["semanticDiagnostics"] != committed["semanticDiagnostics"] {
            detail.push_str(&format!(
                "\n  committed diagnostics: {}\n  collected diagnostics: {}",
                committed["semanticDiagnostics"], collected["semanticDiagnostics"]
            ));
        }
        if collected["observations"] != committed["observations"] {
            detail.push_str(&format!(
                "\n  committed observations: {}\n  collected observations: {}",
                committed["observations"], collected["observations"]
            ));
        }
        differences.push(detail);
    }

    assert!(
        differences.is_empty(),
        "committed type baseline differs from the installed DevEco checker in {} case(s):\n{}",
        differences.len(),
        differences.join("\n")
    );
}

#[test]
#[ignore = "requires HAPX_DEVECO_ROOT pointing to a DevEco Studio Contents directory"]
fn committed_type_baseline_matches_installed_deveco_checker() {
    let root = deveco::required_root("the committed type baseline check");
    let contents = root.contents();
    let (node, typescript, sdk) = oracle_paths(contents);
    assert!(node.is_file(), "missing DevEco Node executable: {node:?}");
    assert!(
        typescript.is_file(),
        "missing customized TypeScript: {typescript:?}"
    );
    assert!(sdk.is_dir(), "missing SDK ets directory: {sdk:?}");

    let actual = run_type_oracle(&node, &typescript, &sdk, TYPE_CASES);
    let expected: Value = serde_json::from_str(TYPE_BASELINE).expect("valid type baseline");
    assert_eq!(expected["blessed"], true, "committed baseline is blessed");

    // Release identity the collector can observe directly.
    for key in [
        "compilerVersion",
        "packageVersion",
        "compilerSha256",
        "syntaxKindCount",
    ] {
        assert_eq!(actual[key], expected["reference"][key], "reference: {key}");
    }
    assert_eq!(actual["sdk"], expected["reference"]["sdk"], "sdk identity");

    // Release identity owned by the installation, read from the installation
    // itself: the DevEco version comes from `Resources/product-info.json`, so
    // both root shapes report the same value.
    let version = root
        .version()
        .unwrap_or_else(|reason| optin::fail_missing(&reason));
    assert_eq!(
        json!(version.value),
        expected["reference"]["devecoVersion"],
        "DevEco version"
    );
    assert_eq!(
        json!(sha256_file(&contents.join(
            "plugins/openharmony/ace-server/out/standardIndex/index.js"
        ))),
        expected["reference"]["standardIndexSha256"],
        "standardIndex.js SHA-256"
    );
    let product_info: Value = serde_json::from_str(
        &std::fs::read_to_string(contents.join("Resources/product-info.json"))
            .expect("read DevEco product-info.json"),
    )
    .expect("valid DevEco product-info.json");
    assert_eq!(
        product_info["buildNumber"], expected["reference"]["devecoBuild"],
        "DevEco build number"
    );

    assert_eq!(
        actual["normalizationVersion"], expected["normalizationVersion"],
        "normalization version"
    );
    assert_eq!(actual["compilerOptions"], expected["compilerOptions"]);
    assert_eq!(actual["skipped"], expected["skipped"], "skipped audit list");
    assert_eq!(
        actual["expectationMismatches"], expected["expectationMismatches"],
        "expectation mismatch audit list"
    );
    assert_results_match(&actual, &expected);
}
