//! The non-Schema rule differential.
//!
//! The 24 inventory rules are the vendor rules a JSON Schema cannot express.
//! Their differential is not the Schema oracle: the vendor side is the
//! distribution's own `validate-util.js` and `process-startup-config.js`,
//! driven through the methods their production call sites call, and the hapx
//! side is the production declarations in `config_lang::schema`.
//!
//! The default test is hermetic: it replays the committed vendor baseline and
//! the archived differential, so a missing installation cannot fake a pass.
//! Recording a new baseline is an explicit opt-in (`HAPX_CONFIG_RULES_ORACLE=1`
//! plus `HAPX_DEVECO_ROOT`), and it refuses a different reference identity
//! instead of silently replacing the archive.

use std::path::PathBuf;

#[cfg(unix)]
use std::{
    path::Path,
    process::{Command, Stdio},
};

use serde_json::{Value, json};

use arkts_lsp::config_lang::schema::inventory;
use arkts_lsp::config_lang::schema::rule_differential::{
    CONSISTENT, DEFECT, NOT_EXECUTED, hapx_rule_verdicts, measure,
};

const CASES: &str = include_str!("../reference/config_rules/config_rules_cases.json");
const BASELINE: &str = include_str!("../reference/config_rules/config_rules_baseline.json");
const DIFFERENTIAL: &str = include_str!("../reference/config_rules/config_rules_differential.json");

/// The only DevEco build the committed baseline was recorded from.
const REFERENCE_VERSION: &str = "26.0.0.851";

fn manifest() -> Value {
    serde_json::from_str(CASES).expect("valid rule case manifest")
}

fn baseline() -> Value {
    serde_json::from_str(BASELINE).expect("valid vendor rule baseline")
}

/// The manifest must carry exactly the inventory's rules, and every rule must
/// exercise a valid, an invalid and an applicability-or-boundary case.
#[test]
fn the_manifest_covers_every_inventory_rule_with_all_three_intents() {
    let manifest = manifest();
    let rules = manifest["rules"].as_array().expect("rules");
    let ids: Vec<&str> = rules
        .iter()
        .map(|rule| rule["id"].as_str().expect("rule id"))
        .collect();
    let inventory_ids: Vec<&str> = inventory::INVENTORY.iter().map(|rule| rule.id).collect();
    assert_eq!(
        ids, inventory_ids,
        "the manifest must list every inventory rule, in order"
    );
    assert_eq!(ids.len(), 24, "the baseline denominator stays 24");
    for rule in rules {
        let id = rule["id"].as_str().expect("rule id");
        let intents: Vec<&str> = rule["cases"]
            .as_array()
            .expect("cases")
            .iter()
            .map(|case| case["intent"].as_str().expect("intent"))
            .collect();
        for required in ["valid", "invalid"] {
            assert!(
                intents.contains(&required),
                "{id} must exercise a `{required}` case"
            );
        }
        assert!(
            intents
                .iter()
                .any(|intent| *intent == "applicability" || *intent == "boundary"),
            "{id} must exercise an applicability or boundary case"
        );
    }
}

/// The recorded baseline must name the same reference the manifest pins, and
/// every manifest case must have a recorded vendor answer.
#[test]
fn the_baseline_names_the_pinned_reference_and_covers_every_case() {
    let manifest = manifest();
    let baseline = baseline();
    let pinned = &manifest["deveco"];
    let recorded = &baseline["reference"];
    assert_eq!(recorded["devecoVersion"], json!(REFERENCE_VERSION));
    for field in [
        "validateUtilSha256",
        "startupConfigSha256",
        "versionConstSha256",
        "moduleCheckModuleSha256",
        "sdkPkgSha256",
    ] {
        assert_eq!(
            recorded[field], pinned[field],
            "the recorded reference must name the pinned {field}"
        );
    }
    for rule in manifest["rules"].as_array().expect("rules") {
        let id = rule["id"].as_str().expect("rule id");
        let recorded_rule = baseline["rules"]
            .as_array()
            .expect("baseline rules")
            .iter()
            .find(|recorded| recorded["id"] == json!(id))
            .unwrap_or_else(|| panic!("the baseline has no rule {id}"));
        for case in rule["cases"].as_array().expect("cases") {
            let case_id = case["id"].as_str().expect("case id");
            assert!(
                recorded_rule["cases"]
                    .as_array()
                    .expect("baseline cases")
                    .iter()
                    .any(|recorded| recorded["id"] == json!(case_id)),
                "the baseline has no `{id}` case `{case_id}`"
            );
        }
    }
}

/// The replay is the default gate: it evaluates every case through the
/// production declarations and compares against the recorded vendor answer.
#[test]
fn the_archived_rule_differential_replays_hermetically() {
    let manifest = manifest();
    let baseline = baseline();
    let committed: Value = serde_json::from_str(DIFFERENTIAL).expect("valid differential");

    let mut measured = measure(&manifest, &baseline);
    slash_paths(&mut measured);
    let verdicts = hapx_rule_verdicts(&manifest);
    assert_eq!(
        verdicts["cases"].as_array().map(Vec::len),
        Some(committed["denominators"]["cases"].as_u64().unwrap_or(0) as usize),
        "the archived differential must cover every production verdict"
    );

    assert_eq!(
        measured["denominators"], committed["denominators"],
        "the replay must reproduce the rule denominator and its not-executed list"
    );
    assert_eq!(
        measured["classificationCounts"], committed["classificationCounts"],
        "the replay must reproduce every classification count"
    );
    assert_eq!(
        measured["defects"], committed["defects"],
        "the replay must reproduce every measured defect"
    );
    assert_eq!(
        measured["notExecuted"], committed["notExecuted"],
        "the replay must reproduce every unexecuted case"
    );
    assert_eq!(
        measured["cases"], committed["cases"],
        "the replay must reproduce every case's vendor and hapx answer"
    );

    // The archive may not claim a cleaner result than it recorded: an
    // unexecuted or defective case must be visible in the counts.
    let counts = committed["classificationCounts"]
        .as_object()
        .expect("counts");
    let defects = counts.get(DEFECT).cloned().unwrap_or(json!(0));
    let not_executed = counts.get(NOT_EXECUTED).cloned().unwrap_or(json!(0));
    assert_eq!(
        committed["defects"].as_array().map(Vec::len),
        Some(defects.as_u64().unwrap_or(0) as usize),
        "the defect list and the defect count must agree"
    );
    assert_eq!(
        committed["notExecuted"].as_array().map(Vec::len),
        Some(not_executed.as_u64().unwrap_or(0) as usize),
        "the not-executed list and its count must agree"
    );
}

/// The archived differential is a platform-independent report, so path details
/// are compared in their `/` spelling.
fn slash_paths(value: &mut Value) {
    match value {
        Value::String(text) => *text = text.replace('\\', "/"),
        Value::Array(items) => items.iter_mut().for_each(slash_paths),
        Value::Object(map) => map.values_mut().for_each(slash_paths),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// One recorded case, as the oracle returns it.
#[cfg(unix)]
fn record_case(
    node: &Path,
    oracle: &Path,
    root: &Path,
    scratch: &Path,
    rule: &Value,
    case: &Value,
) -> Value {
    let dir = scratch
        .join("case")
        .join(case["id"].as_str().expect("case id").replace('/', "-"));
    std::fs::create_dir_all(&dir).expect("the case directory");
    let out_file = dir.join("answer.json");
    let request = json!({
        "devecoContents": root,
        "devecoVersion": REFERENCE_VERSION,
        "rule": rule,
        "case": case,
        "outFile": out_file,
    });
    let mut child = Command::new(node)
        .arg(oracle)
        .current_dir(&dir)
        .env("NODE_PATH", scratch.join("node_modules"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the vendor rule oracle");
    {
        use std::io::Write;
        child
            .stdin
            .take()
            .expect("oracle stdin")
            .write_all(request.to_string().as_bytes())
            .expect("write the oracle request");
    }
    let output = child
        .wait_with_output()
        .expect("run the vendor rule oracle");
    assert!(
        output.status.success(),
        "the vendor oracle failed for {}: {}",
        case["id"],
        String::from_utf8_lossy(&output.stderr)
    );
    let answer = std::fs::read(&out_file).unwrap_or_else(|error| {
        panic!(
            "the oracle wrote no answer for {} ({error}): {}",
            case["id"],
            String::from_utf8_lossy(&output.stderr)
        )
    });
    serde_json::from_slice(&answer).unwrap_or_else(|error| {
        panic!(
            "the oracle answer for {} is not JSON ({error}): {}",
            case["id"],
            String::from_utf8_lossy(&answer)
        )
    })
}

/// Record the vendor answers from the live installation.
///
/// Opt-in on purpose: unset `HAPX_CONFIG_RULES_ORACLE` prints the skip line and
/// returns; a set-but-invalid `HAPX_DEVECO_ROOT` fails. `HAPX_ORACLE_BLESS=1`
/// writes the baseline and the freshly measured differential; without it the
/// recording only compares, so a changed vendor answer is a review event rather
/// than a silent overwrite.
#[cfg(unix)]
#[test]
fn the_live_installation_reproduces_the_recorded_rule_baseline() {
    if std::env::var_os("HAPX_CONFIG_RULES_ORACLE").is_none() {
        eprintln!(
            "HAPX_CONFIG_RULES_ORACLE is not set: live rule recording is opt-in; \
             the hermetic replay above is the default gate"
        );
        return;
    }
    let root = arkts_lsp_test_support::deveco::required_root("the configuration rule differential");
    let version = root.version().expect("the installation version");
    assert_eq!(
        version.value, REFERENCE_VERSION,
        "the recorded baseline belongs to DevEco {REFERENCE_VERSION}"
    );
    let node = root.contents().join("tools/node/bin/node");
    assert!(node.is_file(), "{} must exist", node.display());
    let oracle = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/reference/config_rules/config_rules_oracle.js");

    let scratch = tempfile::tempdir().expect("a scratch directory");
    // The unpacked distribution resolves `@ohos/hvigor` through NODE_PATH; the
    // link lives in the scratch tree so the installation is only ever read.
    let node_modules = scratch.path().join("node_modules/@ohos");
    std::fs::create_dir_all(&node_modules).expect("the link directory");
    std::os::unix::fs::symlink(
        root.contents().join("tools/hvigor/hvigor"),
        node_modules.join("hvigor"),
    )
    .expect("the temporary @ohos/hvigor link");

    let manifest = manifest();
    let mut recorded_rules = Vec::new();
    let mut identity: Option<Value> = None;
    for rule in manifest["rules"].as_array().expect("rules") {
        let mut cases = Vec::new();
        for case in rule["cases"].as_array().expect("cases") {
            let answer = record_case(&node, &oracle, root.contents(), scratch.path(), rule, case);
            let case_identity = answer["identity"].clone();
            match &identity {
                None => identity = Some(case_identity),
                Some(expected) => assert_eq!(
                    &case_identity, expected,
                    "the identity must not change between cases"
                ),
            }
            let verdict = &answer["verdict"];
            cases.push(json!({
                "id": case["id"],
                "intent": case["intent"],
                "outcome": verdict["outcome"],
                "token": verdict["token"],
                "tokens": verdict["tokens"],
                "driver": answer["driver"],
            }));
        }
        recorded_rules.push(json!({
            "id": rule["id"],
            "method": rule["vendor"]["method"],
            "phase": rule["phase"],
            "cases": cases,
        }));
    }
    let identity = identity.expect("at least one case");
    for field in [
        "validateUtilSha256",
        "startupConfigSha256",
        "versionConstSha256",
        "moduleCheckModuleSha256",
        "sdkPkgSha256",
    ] {
        assert_eq!(
            identity[field], manifest["deveco"][field],
            "the live installation differs on {field}: refusing to record a different reference"
        );
    }
    let reference = json!({
        "devecoVersion": identity["devecoVersion"],
        "nodeVersion": identity["nodeVersion"],
        "platform": identity["platform"],
        "arch": identity["arch"],
        "validateUtilSha256": identity["validateUtilSha256"],
        "startupConfigSha256": identity["startupConfigSha256"],
        "versionConstSha256": identity["versionConstSha256"],
        "moduleCheckModuleSha256": identity["moduleCheckModuleSha256"],
        "sdkPkgSha256": identity["sdkPkgSha256"],
        "command": "HAPX_CONFIG_RULES_ORACLE=1 HAPX_DEVECO_ROOT=<Contents> cargo test -p arkts-lsp --test oracle_config_rules",
    });
    let recorded = json!({
        "schemaVersion": 1,
        "reference": reference,
        "rules": recorded_rules,
    });

    let committed = baseline();
    if std::env::var_os("HAPX_ORACLE_BLESS").is_some_and(|value| !value.is_empty()) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/reference/config_rules/config_rules_baseline.json");
        std::fs::write(
            &path,
            format!(
                "{}\n",
                serde_json::to_string_pretty(&recorded).expect("serialize")
            ),
        )
        .expect("write the baseline");
        let measured = measure(&manifest, &recorded);
        let mut blessed = measured;
        blessed["blessed"] = json!(true);
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/reference/config_rules/config_rules_differential.json");
        std::fs::write(
            &path,
            format!(
                "{}\n",
                serde_json::to_string_pretty(&blessed).expect("serialize")
            ),
        )
        .expect("write the differential");
        println!(
            "recorded {} rules and blessed the differential ({} cases, {} defects, {} not executed)",
            recorded["rules"].as_array().map(Vec::len).unwrap_or(0),
            blessed["denominators"]["cases"],
            blessed["defects"].as_array().map(Vec::len).unwrap_or(0),
            blessed["notExecuted"].as_array().map(Vec::len).unwrap_or(0)
        );
        return;
    }
    assert_eq!(
        recorded["rules"], committed["rules"],
        "the live vendor answers must reproduce the committed baseline"
    );
}

/// Keep the unused-import gate honest: these are the classification tokens the
/// report documents.
#[test]
fn the_classification_vocabulary_is_the_documented_four() {
    let manifest = manifest();
    let baseline = baseline();
    let measured = measure(&manifest, &baseline);
    for token in measured["classificationCounts"]
        .as_object()
        .expect("counts")
        .keys()
    {
        assert!(
            [CONSISTENT, DEFECT, NOT_EXECUTED, "intentional-enhancement"].contains(&token.as_str()),
            "unknown classification `{token}`"
        );
    }
}

/// A case file path the fixture writes; kept so the test can name the exact
/// artifacts the report cites.
#[test]
fn the_fixture_artifact_path_matches_the_committed_directory() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/reference/config_rules/config_rules_oracle.js");
    assert!(path.is_file(), "{} must exist", path.display());
}
