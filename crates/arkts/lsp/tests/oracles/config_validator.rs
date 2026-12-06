//! The configuration validator differential.
//!
//! Existing oracle tests in this directory prove that hapx's schema answers
//! come from the real vendor schemas. They cannot prove that hapx **agrees**
//! with the vendor, because hapx was on both sides of the comparison. This
//! suite closes that gap by treating the DevEco distribution's *own* validator
//! as the reference:
//!
//! * channel 1 — syntax parser: the vendor's own JSON5 reader
//!   (`@ohos/hvigor-common`'s `parseJsonText`, through
//!   `hvigor-ohos-plugin/src/utils/json-util.js`);
//! * channel 2 — schema assertions: the vendor's own
//!   `ValidatorStore.addValidator` (bundled ajv, `{strict:false, allErrors:true}`)
//!   driven exactly the way `ValidateUtil.doSchemaCheck` drives it, with
//!   `ValidateUtil.addLocationInfo` normalising every `instancePath`;
//! * channel 3 — project semantics: the vendor's own pure functions on
//!   `validate-util.js`;
//! * channel 4 — IDE inspections: the installed IDE's own headless
//!   `bin/inspect.sh` harness (see `tests/oracles/config_inspect.rs`).
//!
//! Normal runs validate only committed files: the read-only oracle contract,
//! the case manifest, the *blessed* vendor baseline, and the archived
//! differential between that baseline and hapx. They never read a DevEco
//! installation, so a missing installation cannot fake a pass.
//!
//! The ignored test re-collects the vendor answer from the live installation and
//! re-measures the differential through the same code path, and refuses to
//! compare against a release the committed baseline was not collected from.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Value, json};
use sha2::Digest;

use arkts_lsp::config_lang::{hapx_syntax_verdict, measure_differential};

const CASES: &str = include_str!("../reference/syntax/config_validator_cases.json");
const BASELINE: &str = include_str!("../reference/syntax/config_validator_baseline.json");
const DIFFERENTIAL: &str = include_str!("../reference/syntax/config_validator_differential.json");
const DRIVER: &str = include_str!("../reference/syntax/config_validator_oracle.js");
const UPDATER: &str = include_str!("../reference/syntax/update_config_validator_baseline.js");

/// The difference classes the contract distinguishes: a false negative, a false
/// positive, and the location difference the issue names separately.
const DIFFERENCE_KINDS: [&str; 3] = ["vendor-only", "hapx-only", "location-differs"];

/// One case of the manifest together with its blessed vendor answer.
struct Case<'a> {
    manifest: &'a Value,
    vendor: &'a Value,
}

fn cases<'a>(manifest: &'a Value, baseline: &'a Value) -> Vec<Case<'a>> {
    let manifest_cases = manifest["cases"].as_array().expect("manifest cases");
    let vendor_cases = baseline["cases"].as_array().expect("baseline cases");
    assert_eq!(
        manifest_cases.len(),
        vendor_cases.len(),
        "the manifest and the blessed baseline must cover the same cases"
    );
    manifest_cases
        .iter()
        .zip(vendor_cases)
        .map(|(manifest, vendor)| {
            assert_eq!(
                manifest["id"], vendor["id"],
                "the manifest and the baseline must be in the same order"
            );
            Case { manifest, vendor }
        })
        .collect()
}

/// The reviewable, portable part of a vendor finding: the keyword, the vendor's
/// own normalised instance path, and the properties the normaliser kept. The
/// English `message` is deliberately excluded — the contract compares these
/// fields, not the vendor's wording.
fn normalized_finding(finding: &Value) -> Value {
    json!({
        "keyword": finding["keyword"],
        "instancePath": finding["instancePath"],
        "normalizedPath": finding["normalizedPath"],
        "missingProperty": finding["missingProperty"],
        "propertyName": finding["propertyName"],
        "severity": finding["severity"],
    })
}

/// The vendor's own word on a case, as a sorted multiset of normalized
/// findings, plus whether the vendor's parser accepted the text at all.
fn vendor_answer(vendor: &Value) -> Value {
    if vendor["parser"]["ok"] != json!(true) {
        return json!({"status": "parse-error"});
    }
    let mut findings: Vec<Value> = vendor["vendor"]["findings"]
        .as_array()
        .map(|findings| findings.iter().map(normalized_finding).collect())
        .unwrap_or_default();
    findings.sort_by(|left, right| {
        (left["keyword"].as_str(), left["normalizedPath"].as_str())
            .cmp(&(right["keyword"].as_str(), right["normalizedPath"].as_str()))
    });
    json!({"status": "ok", "findings": findings})
}

/// The identity of a difference: what was compared, not merely what was found.
fn difference_key(difference: &Value) -> String {
    // The occurrence index is part of the identity: the same defect can be
    // reported several times by one side at the same path, and those are
    // separate measurements, not one.
    let sequence = difference["sequence"].as_u64().unwrap_or(0);
    format!(
        "{}|{}|{}|{}",
        difference["case"].as_str().expect("case"),
        difference["keyword"].as_str().expect("keyword"),
        difference["path"].as_str().expect("path"),
        sequence,
    )
}

/// A difference is owned when a `knownDivergences` rule of the same kind and
/// keyword covers it — either by naming its exact key, or by naming no cases at
/// all and therefore covering every difference of that kind and keyword.
fn is_owned(difference: &Value, divergences: &[Value]) -> bool {
    let kind = difference["kind"].as_str().expect("kind");
    let keyword = difference["keyword"].as_str().expect("keyword");
    divergences.iter().any(|divergence| {
        divergence["kind"] == json!(kind) && divergence["keyword"] == json!(keyword) && {
            let cases = divergence["cases"].as_array().expect("cases");
            cases.is_empty()
                || cases
                    .iter()
                    .any(|case| case["case"] == json!(difference["case"]))
        }
    })
}

// ---------------------------------------------------------------- contracts

#[test]
fn the_oracle_driver_is_the_vendors_own_validator_and_is_read_only() {
    // The channels: the vendor's own reader, validator and normaliser.
    assert!(
        DRIVER.contains("validator-store.js"),
        "the driver must load the vendor's validator-store"
    );
    assert!(
        DRIVER.contains("ValidatorStore.addValidator"),
        "the driver must drive ValidatorStore.addValidator"
    );
    assert!(
        DRIVER.contains("ValidateUtil.addLocationInfo"),
        "the driver must use the vendor's own location normaliser"
    );
    assert!(
        DRIVER.contains("ParseJsonFile.parseJsonFile"),
        "the driver must use the vendor's own location-aware parse"
    );
    assert!(
        DRIVER.contains("getJson5ObjThrowError"),
        "the driver must use the vendor's own JSON5 reader"
    );
    assert!(
        DRIVER.contains("strict: false, allErrors: true"),
        "the driver records the vendor's own ajv options"
    );
    // The driver mirrors `doSchemaCheck`'s order: the plain parsed value is
    // validated, and the location-aware parse is only reached afterwards.
    let asserted = DRIVER
        .find("ok = validator(plainValue)")
        .expect("the plain value is what the vendor validates");
    let located = DRIVER
        .find("located = ParseJsonFile.parseJsonFile")
        .expect("the location parse");
    assert!(
        asserted < located,
        "the location-aware parse must come after the assertions, as in doSchemaCheck"
    );
    // No monkey-patching and no re-implementation.
    for forbidden in [
        "Object.defineProperty(ValidatorStore",
        "ValidatorStore.addValidator =",
        "ValidateUtil.addLocationInfo =",
        "require(\"ajv\")",
        "new Ajv",
        "doSchemaCheck = function",
    ] {
        assert!(
            !DRIVER.contains(forbidden),
            "the driver must not patch or replace the vendor validator: {forbidden}"
        );
    }
    // Nothing is written inside the installation: the only writes are the case
    // document in the caller's scratch directory and the response file.
    for line in DRIVER.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("fs.writeFileSync(") {
            assert!(
                trimmed.contains("workDir")
                    || trimmed.contains("outFile")
                    || trimmed.contains("sourceFile"),
                "an unexpected write outside the scratch directory: {trimmed}"
            );
        }
        if trimmed.contains("symlink") {
            panic!("the oracle must never create links: {trimmed}");
        }
    }
    // A rejected document is recorded as a parse result, never as a schema
    // answer and never dropped.
    assert!(
        DRIVER.contains("reason: \"parse-error\""),
        "a rejected text must be recorded as a parse-error, not a schema answer"
    );
}

#[test]
fn the_updater_compares_by_default_and_blesses_only_after_review() {
    assert!(
        UPDATER.contains("const bless = args.includes(\"--bless\");"),
        "blessing must be an explicit flag"
    );
    assert!(
        UPDATER.contains("if (bless) {") && UPDATER.contains("fs.writeFileSync(baselinePath"),
        "only the blessed path may write the baseline"
    );
    assert!(
        UPDATER.contains("re-run with --bless after review to update the baseline"),
        "a difference without --bless must exit non-zero and ask for review"
    );
    assert!(
        UPDATER.contains("refusing to compare/bless the configuration-validator baseline"),
        "the updater must refuse a reference-identity mismatch"
    );
    for field in [
        "devecoVersion",
        "devecoBuild",
        "ajvDistSha256",
        "validatorStoreSha256",
        "validateUtilSha256",
        "jsonUtilSha256",
    ] {
        assert!(
            UPDATER.contains(field),
            "the identity gate must pin {field}"
        );
    }
    for forbidden in ["https://", "http://", "curl ", "wget ", "npm install"] {
        assert!(
            !UPDATER.contains(forbidden),
            "the updater must not fetch anything: {forbidden}"
        );
    }
}

#[test]
fn every_case_names_an_entry_point_a_dialect_and_an_annotation() {
    let manifest: Value = serde_json::from_str(CASES).expect("valid case manifest");
    let baseline: Value = serde_json::from_str(BASELINE).expect("valid vendor baseline");
    let rows = baseline["reference"]["entryPoints"]
        .as_object()
        .expect("baseline records an entry-point table");

    let mut ids: BTreeSet<&str> = BTreeSet::new();
    let mut expectations: BTreeSet<&str> = BTreeSet::new();
    let mut dialects: BTreeSet<&str> = BTreeSet::new();
    for case in cases(&manifest, &baseline) {
        let id = case.manifest["id"].as_str().expect("case id");
        assert!(ids.insert(id), "duplicate case id {id}");
        let key = case.manifest["schemaKey"].as_str().expect("schemaKey");
        assert!(
            rows.contains_key(key),
            "case {id} names schemaKey {key}, which has no vendor entry-point row"
        );
        let dialect = case.manifest["dialect"].as_str().expect("dialect");
        dialects.insert(dialect);
        let expectation = case.manifest["expectation"].as_str().expect("expectation");
        assert!(
            matches!(expectation, "valid" | "findings" | "parse-error"),
            "case {id} declares an unknown expectation {expectation}"
        );
        expectations.insert(expectation);
        assert!(
            case.manifest["instance"].is_string(),
            "case {id} must carry its instance text"
        );
        assert!(
            case.manifest["mutation"].is_string(),
            "case {id} must say what it mutates"
        );
    }
    // The three annotations the contract requires: a normal example, a mutation
    // that must be reported, and a text the vendor's parser rejects.
    for expected in ["valid", "findings", "parse-error"] {
        assert!(
            expectations.contains(expected),
            "the manifest must carry {expected} cases"
        );
    }
    // The boundary contract: JSON, JSON5 and the incomplete-edit text.
    assert!(
        dialects.contains("json5"),
        "the manifest must exercise the JSON5 dialect hapx parses with the json5 crate"
    );
    // Enough cases that the per-field and per-mutation coverage is a real
    // denominator rather than a spot check.
    assert!(
        cases(&manifest, &baseline).len() >= 150,
        "the corpus must be large enough to measure per-field coverage"
    );
}

#[test]
fn the_entry_point_table_records_a_version_a_digest_and_a_call_site() {
    let baseline: Value = serde_json::from_str(BASELINE).expect("valid vendor baseline");
    let manifest: Value = serde_json::from_str(CASES).expect("valid case manifest");
    let rows = baseline["reference"]["entryPoints"]
        .as_object()
        .expect("baseline records an entry-point table");

    let mut used: BTreeSet<&str> = BTreeSet::new();
    for case in cases(&manifest, &baseline) {
        used.insert(case.manifest["schemaKey"].as_str().expect("schemaKey"));
    }
    assert!(
        used.len() >= 10,
        "the entry table must cover the schema families the corpus drives"
    );
    for key in &used {
        let row = rows
            .get(*key)
            .unwrap_or_else(|| panic!("no entry-point row for {key}"));
        assert_eq!(row["present"], json!(true), "{key} must be present");
        assert!(row["sha256"].is_string(), "{key} must record a digest");
        assert!(
            row.get("path").is_none(),
            "{key} must not record a host path"
        );
        assert!(
            row["productionEntry"]
                .as_str()
                .is_some_and(|entry| entry.len() > 10),
            "{key} must name the vendor call site that reaches this schema"
        );
        assert!(
            row["origin"].is_string(),
            "{key} must record its origin constant"
        );
    }

    let reference = &baseline["reference"];
    for field in [
        "devecoVersion",
        "devecoBuild",
        "ajvPackageVersion",
        "ajvDistSha256",
        "validatorStoreSha256",
        "validateUtilSha256",
        "jsonUtilSha256",
    ] {
        assert!(
            reference[field].is_string(),
            "the baseline must record the reference identity field {field}"
        );
    }
    assert_eq!(
        reference["ajvOptions"],
        json!({"strict": false, "allErrors": true}),
        "the baseline must record the vendor's own ajv options"
    );
    assert!(
        baseline["scope"]
            .as_str()
            .expect("scope")
            .contains("schema-assertions"),
        "the baseline must name the channels it covers"
    );
}

#[test]
fn the_blessed_baseline_answers_every_case_with_the_vendors_own_verdicts() {
    let manifest: Value = serde_json::from_str(CASES).expect("valid case manifest");
    let baseline: Value = serde_json::from_str(BASELINE).expect("valid vendor baseline");
    assert_eq!(
        baseline["blessed"],
        json!(true),
        "the baseline must be blessed"
    );
    assert!(
        baseline["cases"]
            .as_array()
            .is_some_and(|cases| !cases.is_empty()),
        "a blessed baseline must carry cases"
    );

    let mut valid = 0usize;
    let mut findings = 0usize;
    let mut parse_errors = 0usize;
    for case in cases(&manifest, &baseline) {
        let id = case.manifest["id"].as_str().expect("case id");
        let declared = case.manifest["expectation"].as_str().expect("expectation");
        let answer = vendor_answer(case.vendor);
        match answer["status"].as_str().expect("status") {
            "parse-error" => {
                parse_errors += 1;
                assert_eq!(
                    declared, "parse-error",
                    "case {id}: the vendor's own reader rejected this text, so the \
                     manifest must say so"
                );
            }
            _ => {
                let count = answer["findings"].as_array().expect("findings").len();
                match declared {
                    "valid" => {
                        valid += 1;
                        assert_eq!(
                            count, 0,
                            "case {id} is annotated valid but the vendor reported {count} finding(s)"
                        );
                    }
                    "findings" => {
                        findings += 1;
                        assert!(
                            count > 0,
                            "case {id} is annotated findings but the vendor reported nothing"
                        );
                    }
                    other => panic!("case {id} declares unhandled expectation {other}"),
                }
            }
        }
    }
    assert!(
        valid > 0 && findings > 0 && parse_errors > 0,
        "the corpus must carry all three annotations: {valid}/{findings}/{parse_errors}"
    );
    // Every annotated expectation the vendor contradicted is owned by an
    // `expectationDivergences` entry, and no entry is stale. The corpus is
    // annotated to the vendor's own answers, so a non-empty list is a review
    // surface, not a licence to leave annotations wrong.
    let mismatches = baseline["expectationMismatches"]
        .as_array()
        .expect("audit list");
    let owned: BTreeSet<&str> = manifest["expectationDivergences"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .map(|entry| entry["id"].as_str().expect("divergence id"))
                .collect()
        })
        .unwrap_or_default();
    for mismatch in mismatches {
        let id = mismatch["id"].as_str().expect("mismatch id");
        assert!(
            owned.contains(id),
            "case {id} contradicts its annotation and is not owned by an `expectationDivergences` entry"
        );
    }
    for id in &owned {
        assert!(
            mismatches
                .iter()
                .any(|mismatch| mismatch["id"] == json!(id)),
            "expectationDivergences owns {id}, which the vendor does not contradict (stale annotation)"
        );
    }
}

#[test]
fn the_four_evidence_channels_are_recorded_separately() {
    let manifest: Value = serde_json::from_str(CASES).expect("valid case manifest");
    let baseline: Value = serde_json::from_str(BASELINE).expect("valid vendor baseline");

    // Channel 1 is separate from channel 2: a parser verdict exists for every
    // case, and a text the parser rejected never contributes a schema answer.
    for case in cases(&manifest, &baseline) {
        assert!(
            case.vendor["parser"]["ok"].is_boolean(),
            "case {} must record a parser verdict",
            case.manifest["id"]
        );
        if case.vendor["parser"]["ok"] != json!(true) {
            assert_eq!(
                case.vendor["vendor"]["status"],
                json!("skipped"),
                "case {} was rejected by the parser and must not be summarized as \
                 schema behaviour",
                case.manifest["id"]
            );
            continue;
        }
        assert!(
            case.vendor["vendor"]["findings"].is_array(),
            "case {} records schema findings",
            case.manifest["id"]
        );
    }
    // Channel 2 is the AJV channel and says so.
    assert_eq!(
        baseline["caseKind"],
        json!("config-schema-validator"),
        "this baseline is the AJV channel only; the IDE channel has its own suite"
    );
    // Channel 3 is a separate array, and its unreachable part is listed.
    assert!(
        baseline["semantics"].is_array(),
        "the baseline must record the project-semantics channel separately"
    );
    assert!(
        manifest["unreachableSemanticsFunctions"]
            .as_array()
            .is_some_and(|entries| !entries.is_empty()),
        "the vendor functions this oracle cannot drive must be listed"
    );
}

#[test]
fn the_project_semantics_channel_records_the_vendor_pure_functions() {
    let manifest: Value = serde_json::from_str(CASES).expect("valid case manifest");
    let baseline: Value = serde_json::from_str(BASELINE).expect("valid vendor baseline");

    let probes = manifest["semanticsProbes"]
        .as_array()
        .expect("semanticsProbes");
    assert!(!probes.is_empty(), "the semantics channel needs probes");
    let allowed: BTreeSet<&str> = [
        "searchDuplicateName",
        "checkUniqueModuleName",
        "checkProducts",
        "isDeviceTypeExist",
        "isAllLiteDeviceType",
    ]
    .into_iter()
    .collect();
    let mut ids: BTreeSet<&str> = BTreeSet::new();
    for probe in probes {
        let id = probe["id"].as_str().expect("probe id");
        assert!(ids.insert(id), "duplicate semantics probe {id}");
        let function = probe["function"].as_str().expect("probe function");
        assert!(
            allowed.contains(function),
            "probe {id} drives {function}, which the vendor answers by terminating \
             the build and this oracle may not drive"
        );
        assert!(
            DRIVER.contains(&format!("\"{function}\"")),
            "probe {id} drives {function}, which the driver does not allow"
        );
        assert!(
            probe["arguments"].is_array(),
            "probe {id} must name its arguments"
        );
    }
    for entry in manifest["unreachableSemanticsFunctions"]
        .as_array()
        .expect("unreachableSemanticsFunctions")
    {
        assert!(
            entry["blockedBecause"]
                .as_str()
                .is_some_and(|why| why.len() > 10),
            "an unreachable vendor function must say why it is unreachable"
        );
        assert!(
            entry["vendorCallSite"].is_string(),
            "an unreachable vendor function must name the vendor call site"
        );
    }

    let recorded: BTreeMap<&str, &Value> = baseline["semantics"]
        .as_array()
        .expect("semantics")
        .iter()
        .map(|entry| (entry["id"].as_str().expect("semantics id"), entry))
        .collect();
    assert_eq!(
        recorded.len(),
        probes.len(),
        "one recorded verdict per probe, and no invented ones"
    );
    for probe in probes {
        let entry = recorded
            .get(probe["id"].as_str().expect("id"))
            .unwrap_or_else(|| panic!("no recorded verdict for {}", probe["id"]));
        assert_eq!(entry["function"], probe["function"]);
        assert!(
            entry["verdict"].is_boolean() || entry["verdict"].is_array(),
            "the verdict of {} must be the vendor's own value",
            probe["id"]
        );
        assert!(entry["error"].is_null(), "a probe must not error");
    }
}

#[test]
fn the_vendor_keyword_vocabulary_is_totally_mapped_to_hapx_diagnostic_codes() {
    use arkts_lsp::config_lang::evaluate_diagnostic_codes;

    let baseline: Value = serde_json::from_str(BASELINE).expect("valid vendor baseline");
    let differential: Value = serde_json::from_str(DIFFERENTIAL).expect("valid differential");
    let hapx_codes: BTreeSet<&str> = evaluate_diagnostic_codes().iter().copied().collect();
    assert!(
        hapx_codes.contains("schema-required"),
        "hapx must publish its diagnostic code vocabulary"
    );

    let mut keywords: BTreeSet<&str> = BTreeSet::new();
    for case in baseline["cases"].as_array().expect("cases") {
        for finding in case["vendor"]["findings"].as_array().into_iter().flatten() {
            keywords.insert(finding["keyword"].as_str().expect("keyword"));
        }
    }
    assert!(
        !keywords.is_empty(),
        "the baseline must record vendor keywords"
    );

    let mapped = differential["keywordMap"].as_object().expect("keywordMap");
    let unrepresented: BTreeSet<&str> = differential["unrepresentedVendorKeywords"]
        .as_array()
        .expect("unrepresentedVendorKeywords")
        .iter()
        .map(|keyword| {
            keyword
                .as_str()
                .expect("keyword")
                .split(" (")
                .next()
                .expect("keyword")
        })
        .collect();
    for keyword in &keywords {
        let entry = mapped
            .get(*keyword)
            .unwrap_or_else(|| panic!("vendor keyword `{keyword}` is neither mapped nor archived"));
        let code = entry["hapxCode"].as_str().expect("hapxCode");
        assert!(
            entry["vendorFindings"].is_u64(),
            "{keyword}: findings count"
        );
        if code == "none" {
            assert!(
                unrepresented.contains(keyword),
                "vendor keyword `{keyword}` has no hapx code and is not archived as unrepresented"
            );
        } else {
            assert!(
                hapx_codes.contains(code),
                "vendor keyword `{keyword}` maps to `{code}`, which hapx does not emit"
            );
        }
    }
    for keyword in &unrepresented {
        assert!(
            mapped[*keyword]["hapxCode"] == json!("none"),
            "an unrepresented keyword must map to `none`, not to {keyword}"
        );
    }
}

#[test]
fn the_archived_differential_is_complete_classified_and_owned() {
    let differential: Value = serde_json::from_str(DIFFERENTIAL).expect("valid differential");
    let baseline: Value = serde_json::from_str(BASELINE).expect("valid vendor baseline");
    assert_eq!(
        differential["blessed"],
        json!(true),
        "the differential must be blessed before it is archived"
    );
    for field in [
        "devecoVersion",
        "devecoBuild",
        "ajvPackageVersion",
        "ajvDistSha256",
        "validatorStoreSha256",
    ] {
        assert_eq!(
            differential["reference"][field], baseline["reference"][field],
            "the differential and the vendor baseline must name the same reference {field}"
        );
    }
    assert_eq!(
        differential["requestSha256"], baseline["requestSha256"],
        "the differential must be measured against the manifest the baseline answers"
    );

    let differences = differential["differences"].as_array().expect("differences");
    let divergences = differential["knownDivergences"]
        .as_array()
        .expect("knownDivergences");

    let mut measured: BTreeSet<String> = BTreeSet::new();
    for difference in differences {
        let kind = difference["kind"].as_str().expect("difference kind");
        assert!(
            DIFFERENCE_KINDS.contains(&kind),
            "difference {difference} must be classified as a false negative, a false \
             positive or a location difference"
        );
        for field in ["case", "role", "keyword", "path"] {
            assert!(
                difference[field].is_string(),
                "a difference must name its {field}: {difference}"
            );
        }
        if kind == "vendor-only" {
            assert!(
                difference["hapxKeyword"].is_string(),
                "a false negative must name the hapx keyword that would answer it"
            );
            assert!(
                difference["vendorLocation"].is_string(),
                "a false negative must record where the vendor put it"
            );
        }
        assert!(
            measured.insert(difference_key(difference)),
            "duplicate difference"
        );
    }
    // Bijection in both directions: every measured difference has a reviewed
    // owner, and every owner's case list names a live difference.
    let unowned: Vec<&String> = measured
        .iter()
        .filter(|key| {
            let difference = differences
                .iter()
                .find(|difference| difference_key(difference) == **key)
                .expect("the measured difference");
            !is_owned(difference, divergences)
        })
        .collect();
    assert!(
        unowned.is_empty(),
        "every measured difference needs a reviewed divergence rule: {unowned:?}"
    );
    for divergence in divergences {
        let kind = divergence["kind"].as_str().expect("divergence kind");
        assert!(
            DIFFERENCE_KINDS.contains(&kind),
            "a divergence must classify the same way a difference does"
        );
        assert!(
            divergence["reason"]
                .as_str()
                .is_some_and(|reason| reason.len() > 20),
            "a divergence must say why it is accepted: {divergence}"
        );
        for case in divergence["cases"].as_array().expect("cases") {
            let key = format!(
                "{}|{}|{}|{}",
                case["case"].as_str().expect("case"),
                divergence["keyword"].as_str().expect("keyword"),
                case["path"].as_str().expect("path"),
                case["sequence"].as_u64().unwrap_or(0),
            );
            assert!(
                measured.contains(&key),
                "divergence names {key}, which the rerun did not measure (stale annotation)"
            );
        }
    }
    // The count is derived, so a hand-edited number can never hide a difference.
    assert_eq!(
        differential["differenceCount"],
        json!(differences.len()),
        "the archived count must match the archive"
    );
    // A corpus that measures nothing at all would make every assertion above
    // vacuous, so the archive must be non-trivial and must be honest about it.
    assert!(
        differences.len() >= 10,
        "the differential must measure real differences, not an empty set"
    );
    // The unrepresented keywords are the ones the archive must own by name.
    let unowned_keywords: Vec<&Value> = differences
        .iter()
        .filter(|difference| difference["hapxKeyword"] == json!("none"))
        .filter(|difference| !is_owned(difference, divergences))
        .collect();
    assert!(
        unowned_keywords.is_empty(),
        "every vendor keyword hapx cannot answer needs an owned divergence: {unowned_keywords:?}"
    );
}

/// The syntax caliber: every case's hapx parser verdict is compared with the
/// archived vendor verdict, and every disagreement is owned.
///
/// This is the channel the first review found missing: `syn-lone-surrogate` is a
/// text the vendor's own reader accepts and hapx's `json5` crate rejects, so the
/// schema comparison saw zero findings on both sides and read it as agreement.
/// The comparison here is verdict-by-verdict and covers every case — including
/// the ones whose `hapxRole` hapx claims no schema for, because a syntax
/// disagreement must not be hidden by a role gate.
#[test]
fn the_syntax_caliber_compares_every_case_and_owns_its_divergences() {
    let manifest: Value = serde_json::from_str(CASES).expect("valid case manifest");
    let baseline: Value = serde_json::from_str(BASELINE).expect("valid vendor baseline");
    let differential: Value = serde_json::from_str(DIFFERENTIAL).expect("valid differential");
    let corpus = cases(&manifest, &baseline);

    let syntax = &differential["syntaxDivergences"];
    let differences = syntax["differences"]
        .as_array()
        .expect("syntax differences");
    let rules = syntax["knownDivergences"].as_array().expect("syntax rules");
    let rows = differential["syntaxAudit"]["rows"]
        .as_array()
        .expect("syntax rows");

    // Every case was compared, and the audit rows follow the manifest order.
    assert_eq!(
        syntax["comparedCases"],
        json!(corpus.len()),
        "the syntax caliber must compare every case"
    );
    assert_eq!(rows.len(), corpus.len());
    for (row, case) in rows.iter().zip(&corpus) {
        let id = case.manifest["id"].as_str().expect("case id");
        assert_eq!(
            row["case"],
            json!(id),
            "the audit rows follow the manifest order"
        );
        assert!(row["vendorParserOk"].is_boolean(), "{id}: vendor verdict");
        assert!(
            row["structurallyComplete"].is_boolean(),
            "{id}: hapx verdict"
        );
        assert!(row["cstErrorCount"].is_u64(), "{id}: cst error count");
        assert!(
            row["hapxSemanticError"].is_null() || row["hapxSemanticError"].is_string(),
            "{id}: the semantic error is recorded or null"
        );
        // The row carries the tree's own codes **and byte ranges**, not just a
        // count: `syn-bom`'s `json5-unexpected-token` at bytes 0..3 is the
        // evidence the count alone cannot show.
        let cst_errors = row["cstErrors"]
            .as_array()
            .unwrap_or_else(|| panic!("{id}: the row must carry its CST errors"));
        assert_eq!(
            row["cstErrorCount"],
            json!(cst_errors.len()),
            "{id}: the count and the recorded errors must agree"
        );
        for error in cst_errors {
            assert!(
                error["code"].is_string() && error["start"].is_u64() && error["end"].is_u64(),
                "{id}: a CST error must carry its code and byte range: {error}"
            );
        }
        // And the whole hapx side is re-derived offline from the manifest text
        // with the same pure function the measurement calls, so a hand-edited
        // archive cannot drift from the corpus in normal CI either.
        let recomputed = hapx_syntax_verdict(
            case.manifest["instance"].as_str().expect("instance text"),
            case.manifest["dialect"].as_str().expect("dialect"),
        );
        assert_eq!(
            row["structurallyComplete"], recomputed["structurallyComplete"],
            "case {id}: the archived hapx verdict must be the one the text produces"
        );
        assert_eq!(
            row["cstErrors"], recomputed["cstErrors"],
            "case {id}: the archived CST errors must be the ones the text produces"
        );
        assert_eq!(
            row["hapxSemanticError"], recomputed["semanticError"],
            "case {id}: the archived semantic error must be the one the text produces"
        );
        // The archived vendor side is the blessed baseline's own verdict, so the
        // audit cannot drift from the baseline it claims to compare against.
        assert_eq!(
            row["vendorParserOk"], case.vendor["parser"]["ok"],
            "case {id}: the audit row must record the blessed vendor parser verdict"
        );
        assert_eq!(
            row["schemaKey"], case.manifest["schemaKey"],
            "case {id}: the audit row must name the manifest's schema family"
        );
        assert_eq!(
            row["dialect"], case.manifest["dialect"],
            "case {id}: the audit row must name the manifest's dialect"
        );
        // The recorded row *is* the comparison: the two verdicts disagree
        // exactly when the case is archived as a divergence.
        assert_eq!(
            row["vendorParserOk"] != row["structurallyComplete"],
            differences
                .iter()
                .any(|difference| difference["case"] == json!(id)),
            "case {id}: the audit row and the divergence archive must agree"
        );
    }

    // The count is derived, and the classification is the two directions only.
    assert_eq!(syntax["differenceCount"], json!(differences.len()));
    for difference in differences {
        let direction = difference["direction"].as_str().expect("direction");
        assert!(
            matches!(
                direction,
                "hapx-rejects-vendor-accepts" | "hapx-accepts-vendor-rejects"
            ),
            "an unclassified syntax difference: {difference}"
        );
        for field in ["case", "schemaKey", "dialect"] {
            assert!(
                difference[field].is_string(),
                "a syntax difference must name its {field}: {difference}"
            );
        }
        assert!(difference["vendorParser"]["ok"].is_boolean());
        assert!(difference["hapxParser"]["structurallyComplete"].is_boolean());
    }
    // Bijection in both directions: an unowned disagreement is a failure, and a
    // rule that names a case the rerun did not measure is stale.
    let owned = |difference: &Value| {
        rules.iter().any(|rule| {
            rule["direction"] == difference["direction"]
                && rule["cases"]
                    .as_array()
                    .expect("cases")
                    .contains(&difference["case"])
        })
    };
    let unowned: Vec<&Value> = differences.iter().filter(|kind| !owned(kind)).collect();
    assert!(
        unowned.is_empty(),
        "every syntax divergence needs a reviewed owner: {unowned:?}"
    );
    for rule in rules {
        assert!(
            rule["reason"]
                .as_str()
                .is_some_and(|reason| reason.len() > 20),
            "a syntax divergence rule must say why it is accepted: {rule}"
        );
        for case in rule["cases"].as_array().expect("cases") {
            assert!(
                differences
                    .iter()
                    .any(|difference| difference["case"] == *case
                        && difference["direction"] == rule["direction"]),
                "rule names {case}, which the rerun did not measure as a divergence (stale)"
            );
        }
    }

    // The two caliber lists are derived from the rows, so a hand edit cannot
    // make the record disagree with the measurement it describes.
    let derived = |clean: bool| -> Vec<&Value> {
        rows.iter()
            .filter(|row| {
                let errors = row["cstErrorCount"].as_u64().expect("count") > 0;
                let complete = row["structurallyComplete"] == json!(true);
                if clean {
                    !errors && !complete
                } else {
                    errors && complete
                }
            })
            .map(|row| &row["case"])
            .collect()
    };
    assert_eq!(
        differential["syntaxAudit"]["cstCleanButSemanticallyIncomplete"],
        json!(derived(true))
    );
    assert_eq!(
        differential["syntaxAudit"]["cstDirtyButStructurallyComplete"],
        json!(derived(false))
    );

    // And the recorded phenomena are the ones the corpus really carries: the
    // BOM is a tree error the semantic parse accepts, the empty documents are
    // the mirror image, and the lone surrogate is the measured divergence.
    let listed = |list: &Value, id: &str| {
        list.as_array()
            .expect("the caliber list")
            .contains(&json!(id))
    };
    assert!(
        listed(
            &differential["syntaxAudit"]["cstDirtyButStructurallyComplete"],
            "syn-bom"
        ),
        "syn-bom: a CST error for the BOM itself, accepted semantically"
    );
    // The code and range the BOM produces are in the archive itself, so the
    // claim "the rows keep the tree's codes and ranges" is checkable without
    // re-running anything.
    assert_eq!(
        rows.iter()
            .find(|row| row["case"] == json!("syn-bom"))
            .expect("the syn-bom row")["cstErrors"],
        json!([{"code": "json5-unexpected-token", "start": 0, "end": 3}]),
        "syn-bom's row must carry the BOM's own code and byte range"
    );
    assert!(
        DIFFERENTIAL.contains("json5-unexpected-token"),
        "the archived audit must contain the code, not only a count"
    );
    for id in ["syn-empty-text", "syn-whitespace-only"] {
        assert!(
            listed(
                &differential["syntaxAudit"]["cstCleanButSemanticallyIncomplete"],
                id
            ),
            "{id}: a clean tree with no semantic value"
        );
    }
    assert!(
        differences.iter().any(
            |difference| difference["case"] == json!("syn-lone-surrogate")
                && difference["direction"] == json!("hapx-rejects-vendor-accepts")
        ),
        "the corpus's own lone-surrogate case must be a measured divergence"
    );
}

#[test]
fn coverage_denominators_are_reported_for_every_role_and_mutation_family() {
    let manifest: Value = serde_json::from_str(CASES).expect("valid case manifest");
    let baseline: Value = serde_json::from_str(BASELINE).expect("valid vendor baseline");
    let differential: Value = serde_json::from_str(DIFFERENTIAL).expect("valid differential");

    let mut roles: BTreeMap<&str, usize> = BTreeMap::new();
    let mut families: BTreeMap<&str, usize> = BTreeMap::new();
    for case in cases(&manifest, &baseline) {
        let role = case.manifest["hapxRole"]
            .as_str()
            .unwrap_or("(no hapx role)");
        *roles.entry(role).or_default() += 1;
        let mutation = case.manifest["mutation"].as_str().unwrap_or("");
        let family = mutation.split(':').next().unwrap_or(mutation).trim();
        *families.entry(family).or_default() += 1;
    }
    // Every role the corpus drives appears in the coverage report with its
    // denominator, so a role can never be silently missing.
    let reported: BTreeMap<&str, &Value> = differential["coverage"]["byRole"]
        .as_object()
        .expect("coverage.byRole")
        .iter()
        .map(|(role, entry)| (role.as_str(), entry))
        .collect();
    for (role, count) in &roles {
        let entry = reported
            .get(role)
            .unwrap_or_else(|| panic!("coverage.byRole has no entry for {role}"));
        assert_eq!(entry["cases"], json!(count), "role {role} case count");
        assert!(
            entry["compared"]
                .as_u64()
                .is_some_and(|compared| compared <= *count as u64),
            "role {role} cannot compare more cases than it has"
        );
    }
    // Every mutation family is reported with the cases it holds and how many of
    // them were compared, so the uncovered set is a number rather than a guess.
    let by_family: BTreeMap<&str, &Value> = differential["coverage"]["byMutationFamily"]
        .as_object()
        .expect("coverage.byMutationFamily")
        .iter()
        .map(|(family, entry)| (family.as_str(), entry))
        .collect();
    for family in [
        "required",
        "enum",
        "minimum",
        "maximum",
        "minItems",
        "minLength",
        "maxLength",
        "pattern",
        "type",
        "propertyNames",
        "uniqueItems",
        "conditional",
        "boundary",
        "failure",
    ] {
        assert!(
            by_family.contains_key(family),
            "coverage must report the mutation family `{family}`"
        );
    }
    for (family, count) in &families {
        let entry = by_family
            .get(family)
            .unwrap_or_else(|| panic!("coverage has no entry for family {family}"));
        assert_eq!(entry["cases"], json!(count), "family {family} case count");
        assert!(entry["compared"].is_u64(), "family {family} compared count");
    }
    // The cases the vendor's own parser rejected are counted, not dropped.
    let syntax_only = differential["coverage"]["syntaxOnlyCases"]
        .as_u64()
        .expect("syntaxOnlyCases");
    let parse_errors = cases(&manifest, &baseline)
        .iter()
        .filter(|case| case.vendor["parser"]["ok"] != json!(true))
        .count();
    assert_eq!(
        syntax_only, parse_errors as u64,
        "every parse-rejected case must be counted in the coverage report"
    );
    // The roles hapx claims no schema for are reported as uncovered, so the
    // vendor families outside hapx's answer are a visible denominator.
    assert!(
        differential["coverage"]["uncoveredRoles"].is_array(),
        "coverage must report the roles with no differential"
    );
}

#[test]
fn the_offline_replay_needs_no_installation() {
    let baseline: Value = serde_json::from_str(BASELINE).expect("valid vendor baseline");
    assert_eq!(
        baseline["generatedBy"],
        json!("tests/reference/syntax/update_config_validator_baseline.js"),
        "the baseline records who produced it"
    );
    assert_eq!(
        baseline["normalizationVersion"],
        json!(1),
        "the baseline must pin its normalization version"
    );
    // The manifest is bound to the baseline by digest, so an edited manifest
    // cannot silently reuse a stale baseline.
    let digest = format!("{:x}", sha2::Sha256::digest(CASES.as_bytes()));
    assert_eq!(
        baseline["requestSha256"], digest,
        "the baseline is bound to the manifest by SHA-256"
    );
    // The IDE channel's harness ships beside the AJV oracle and is opt-in.
    assert!(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/reference/syntax/devconfig_inspect_harness.sh")
            .is_file(),
        "the IDE inspection harness must ship beside the AJV oracle"
    );
    // The measurement that produced the differential is owned by the schema
    // module and records the identity it measured against — the file the
    // function is actually defined in, not its sibling vocabulary module.
    assert!(
        DIFFERENTIAL.contains("schema/differential_measure.rs::measure"),
        "the differential must record the function that produced it"
    );
    assert!(
        DIFFERENTIAL.contains("\"hapxSchemaIdentities\""),
        "the differential must record the hapx schema bytes it answered from"
    );
}

#[cfg(unix)]
#[test]
#[ignore = "requires HAPX_DEVECO_ROOT pointing to a DevEco Studio Contents directory"]
fn the_live_installation_reproduces_the_blessed_baseline_and_differential() {
    use std::process::Command;

    let root = arkts_lsp_test_support::deveco::required_root("the configuration validator oracle");
    let node = root.contents().join("tools/node/bin/node");
    assert!(node.is_file(), "{} must exist", node.display());

    let driver = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/reference/syntax/config_validator_oracle.js");
    let manifest: Value = serde_json::from_str(CASES).expect("valid case manifest");
    let baseline: Value = serde_json::from_str(BASELINE).expect("valid vendor baseline");

    let scratch = tempfile::tempdir().expect("a scratch directory");
    let work = scratch.path().join("work");
    std::fs::create_dir_all(&work).expect("the work directory");
    // The temporary `@ohos/hvigor` link the unpacked distribution needs to
    // resolve its own modules, inside the scratch directory only.
    let node_modules = scratch.path().join("node_modules/@ohos");
    std::fs::create_dir_all(&node_modules).expect("the link directory");
    std::os::unix::fs::symlink(
        root.contents().join("tools/hvigor/hvigor"),
        node_modules.join("hvigor"),
    )
    .expect("the temporary @ohos/hvigor link");

    let mut schema_keys: Vec<String> = Vec::new();
    for case in manifest["cases"].as_array().expect("cases") {
        let key = case["schemaKey"].as_str().expect("schemaKey").to_string();
        if !schema_keys.contains(&key) {
            schema_keys.push(key);
        }
    }
    let request = json!({
        "devecoContents": root.contents(),
        "hvigorPackage": root.contents().join("tools/hvigor/hvigor"),
        "workDir": work,
        "devecoVersion": baseline["reference"]["devecoVersion"],
        "schemaKeys": schema_keys,
        "cases": manifest["cases"],
        "semanticsProbes": manifest["semanticsProbes"],
        "outFile": scratch.path().join("response.json"),
    });
    // The vendor's `@ohos/hvigor` creates a `.hvigor/outputs` tree relative to
    // the process's working directory, so the child is pointed at the scratch
    // work directory: the run must leave nothing behind in the repository.
    let output = Command::new(&node)
        .arg(&driver)
        .current_dir(&work)
        .env("NODE_PATH", scratch.path().join("node_modules"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child
                .stdin
                .take()
                .expect("oracle stdin")
                .write_all(request.to_string().as_bytes())
                .expect("write the oracle request");
            child.wait_with_output()
        })
        .expect("run the vendor oracle");
    assert!(
        output.status.success(),
        "the vendor oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The driver's protocol is "one request on stdin, one response in
    // `request.outFile`", so the response is read from the file it names rather
    // than from the child's stdout (which carries only diagnostics).
    let live: Value = serde_json::from_slice(
        &std::fs::read(scratch.path().join("response.json")).expect("read the oracle response"),
    )
    .expect("valid oracle JSON");

    // Identity first: a live run against a different release is not evidence
    // about the committed baseline.
    for field in [
        "devecoVersion",
        "hvigorPackageVersion",
        "ohosPluginVersion",
        "ajvPackageVersion",
        "ajvDistSha256",
        "validatorStoreSha256",
        "validateUtilSha256",
        "jsonUtilSha256",
    ] {
        assert_eq!(
            live["identity"][field], baseline["reference"][field],
            "the installed reference identity differs on {field}"
        );
    }

    // Then the verdicts, case by case.
    for (manifest_case, baseline_case) in manifest["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .zip(baseline["cases"].as_array().expect("baseline cases"))
    {
        let id = manifest_case["id"].as_str().expect("case id");
        let live_case = live["cases"]
            .as_array()
            .expect("cases")
            .iter()
            .find(|case| case["id"] == json!(id))
            .unwrap_or_else(|| panic!("the live run has no case {id}"));
        assert_eq!(
            vendor_answer(live_case),
            vendor_answer(baseline_case),
            "the live vendor answer for {id} must match the blessed baseline"
        );
    }
    // And the project semantics.
    assert_eq!(
        live["semantics"], baseline["semantics"],
        "the live project-semantics verdicts must match the blessed baseline"
    );
}

/// Load the committed manifest, the committed baseline and the registry the
/// baseline names, and measure the differential.
///
/// This is where the differential's side effects live: reading the committed
/// files, loading the toolchain, and (when blessing) writing the archive. The
/// measurement itself is [`measure_differential`], which is pure.
fn measured_differential(reviewed: bool) -> Value {
    let root = arkts_lsp_test_support::deveco::required_root("the configuration differential");
    let manifest: Value = serde_json::from_str(CASES).expect("valid case manifest");
    let baseline: Value = serde_json::from_str(BASELINE).expect("valid vendor baseline");
    let registry = arkts_lsp::config_lang::registry_for(&baseline, root.contents());
    let mut differential = measure_differential(&manifest, &baseline, &registry);
    differential["blessed"] = json!(reviewed);
    differential
}

/// The differential is an artefact of a real measurement against a real
/// installation, so blessing it is opt-in and reviewed.
///
/// `HAPX_ORACLE_BLESS=1` writes the freshly measured differential to
/// `tests/reference/syntax/config_validator_differential.json`. Without it the test only
/// compares, so a measurement that changes fails instead of silently overwriting
/// the archive. This mirrors the JS updater's `--bless` rule: the default is
/// compare, and writing is an explicit review event.
#[test]
#[ignore = "requires HAPX_DEVECO_ROOT pointing to a DevEco Studio Contents directory"]
fn the_differential_can_be_re_measured_and_only_blessed_after_review() {
    let measured = measured_differential(false);
    let committed: Value = serde_json::from_str(DIFFERENTIAL).expect("valid differential");

    // The identity gate comes first and holds in both modes: a differential
    // measured against a different release is not evidence about this archive,
    // and blessing one would mix two references.
    for field in [
        "devecoVersion",
        "devecoBuild",
        "ajvPackageVersion",
        "ajvDistSha256",
        "validatorStoreSha256",
    ] {
        assert_eq!(
            measured["reference"][field], committed["reference"][field],
            "the re-measurement and the archive must name the same reference {field}"
        );
    }

    if std::env::var_os("HAPX_ORACLE_BLESS").is_some_and(|value| !value.is_empty()) {
        // Blessing is the explicit review event: the freshly measured
        // differential is written as reviewed, and the comparison below is what
        // a *non*-blessing run does instead.
        //
        // `include_str!` resolves against this source file, but a write needs the
        // real path, which is the crate's `tests` directory.
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/reference/syntax/config_validator_differential.json");
        let mut blessed = measured.clone();
        blessed["blessed"] = json!(true);
        let text = format!(
            "{}\n",
            serde_json::to_string_pretty(&blessed).expect("serialize")
        );
        std::fs::write(&path, text).expect("write the differential");
        println!(
            "blessed {} ({} schema differences, {} syntax divergences over {} cases)",
            path.display(),
            blessed["differenceCount"],
            blessed["syntaxDivergences"]["differenceCount"],
            blessed["syntaxDivergences"]["comparedCases"],
        );
        return;
    }

    assert_eq!(
        measured["differenceCount"], committed["differenceCount"],
        "re-measuring must reproduce the archived difference count"
    );
    assert_eq!(
        measured["differences"], committed["differences"],
        "re-measuring must reproduce every archived difference"
    );
    assert_eq!(
        measured["unrepresentedVendorKeywords"], committed["unrepresentedVendorKeywords"],
        "re-measuring must reproduce the unrepresented keyword archive"
    );
    assert_eq!(
        measured["syntaxDivergences"], committed["syntaxDivergences"],
        "re-measuring must reproduce the syntax caliber and its owners"
    );
    assert_eq!(
        measured["syntaxAudit"], committed["syntaxAudit"],
        "re-measuring must reproduce the per-case syntax audit"
    );
}
