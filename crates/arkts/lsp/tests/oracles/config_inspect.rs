//! The real-IDE inspection channel of the configuration differential
//!
//! The issue's fifth acceptance item requires a headless `inspect` (or an
//! equivalent real-IDE inspection harness) that is *actually executed* with its
//! output saved; substituting pure AJV for IDE inspection is forbidden.
//!
//! # What the harness is
//!
//! `tests/reference/syntax/devconfig_inspect_harness.sh` calls the installed DevEco
//! Studio's own entry point, `bin/inspect.sh` → `MacOS/devecostudio inspect`,
//! with an inspection profile naming `JsonSchemaComplianceInspection` and the
//! ohos-resource `AppJsonInspection`/`ModuleJsonInspection`. It writes nothing
//! inside the installation: the project, the profile and the report all live in
//! a scratch directory the harness removes, and the IDE is pointed at a scratch
//! config/system pair so it never touches the user's own DevEco settings.
//!
//! # What is verified, and what is not
//!
//! The committed `config_inspect_report.json` carries an explicit
//! `verification` block, and it is deliberately `blessed: false`. On this
//! installation the headless run loads the profile, dumps the IDE's own
//! inspection catalog, and then dies of `java.lang.OutOfMemoryError` before it
//! writes the per-tool problem reports — at every heap tried. So the report
//! proves:
//!
//! * the entry point runs, and the profile it is handed is loaded;
//! * every named inspection exists in the installed IDE, with its plugin id,
//!   plugin version, language and default severity read from the IDE's own dump;
//! * which tools did not load, if any — an empty `notLoaded` means all of them
//!   did.
//!
//! and it does **not** prove any inspection *finding*. The suite fails on a
//! report that claims otherwise, because a missing IDE inspection is not a pass
//! and the AJV oracle in `oracles/config_validator.rs` is a different evidence
//! kind that can never stand in for this one.
//!
//! Normal runs validate only the committed report. The ignored test re-runs the
//! harness against `HAPX_DEVECO_ROOT` and compares the catalog and the
//! verification block field by field.

use serde_json::{Value, json};

const HARNESS: &str = include_str!("../reference/syntax/devconfig_inspect_harness.sh");
const REPORT: &str = include_str!("../reference/syntax/config_inspect_report.json");

/// The inspections the issue names, by the *class* name the profile XML uses.
///
/// `JsonSchemaAnnotatorChecker` is deliberately absent: it is an annotator, not
/// an inspection, so an inspection profile cannot enable it. The report records
/// that with the vendor's own registration as the evidence rather than dropping
/// the name.
const REQUIRED_TOOLS: [&str; 9] = [
    "JsonSchemaComplianceInspection",
    "AppJsonInspection",
    "ModuleJsonInspection",
    "ElementResourceJsonFile",
    "JsonResourceRefInspection",
    "JsonDuplicatePropertyKeys",
    "JsonStandardCompliance",
    "Json5StandardCompliance",
    "JsonDuplicateId",
];

/// The named tool the headless profile mechanism cannot address.
const NOT_LOADABLE_TOOLS: [&str; 1] = ["JsonSchemaAnnotatorChecker"];

fn report() -> Value {
    serde_json::from_str(REPORT).expect("a valid inspection report")
}

#[test]
fn the_harness_calls_the_ides_own_headless_entry_point_and_writes_nowhere_else() {
    assert!(
        HARNESS.contains("bin/inspect.sh"),
        "the harness must call the IDE's own inspect script"
    );
    assert!(
        HARNESS.contains("\"$INSPECT\" \"$PROJECT\""),
        "the harness must pass the project, the profile and the report directory \
         to the IDE's inspect command"
    );
    assert!(
        HARNESS.contains("-format json"),
        "the harness must ask for the JSON report format"
    );
    // The IDE must not be pointed at its shared config/system directories: that
    // would both write into the user's settings and race the user's running IDE
    // on a single-instance lock.
    assert!(
        HARNESS.contains("idea.config.path=") && HARNESS.contains("idea.system.path="),
        "the harness must run the IDE against its own scratch directories"
    );
    // It corrects the installed vmoptions through the JVM environment, never by
    // editing the installation.
    assert!(
        HARNESS.contains("_JAVA_OPTIONS"),
        "the heap must be requested through the JVM environment"
    );
    for forbidden in [
        "cp \"$DEVEco_ROOT",
        "ln -s",
        "rm -rf \"$DEVEco_ROOT",
        "sed -i",
        ">> \"$DEVEco_ROOT",
    ] {
        assert!(
            !HARNESS.contains(forbidden),
            "the harness must not write into the installation: {forbidden}"
        );
    }
    // The whole fixture lives in a scratch directory that is always removed.
    assert!(
        HARNESS.contains("mktemp -d") && HARNESS.contains("trap cleanup EXIT"),
        "the fixture must be temporary and removed on both paths"
    );
    // The profile names the JSON-Schema inspection and the ohos-resource tools.
    assert!(
        HARNESS.contains("JsonSchemaComplianceInspection"),
        "the profile must enable the JSON-Schema compliance inspection"
    );
    assert!(
        HARNESS.contains("AppJsonInspection") && HARNESS.contains("ModuleJsonInspection"),
        "the profile must enable the ohos-resource app/module inspections"
    );
}

#[test]
fn the_committed_report_records_the_installed_ide_the_entry_point_and_the_catalog() {
    let report = report();
    assert_eq!(report["channel"], json!("ide-inspection"));
    assert_eq!(
        report["reference"]["entryPoint"],
        json!("bin/inspect.sh -> MacOS/devecostudio inspect"),
        "the report must name the IDE entry point it ran"
    );
    let version = report["reference"]["devecoVersion"]
        .as_str()
        .expect("report version");
    assert!(
        !version.is_empty(),
        "the report must name the DevEco version"
    );
    assert!(
        report["reference"]["devecoBuild"].is_string(),
        "the report must name the build"
    );

    // The catalog is the IDE's own profile dump, so every requested tool that
    // ran is described by the IDE itself, with the plugin it comes from.
    for tool in REQUIRED_TOOLS {
        let short = report["classToShortName"][tool]
            .as_str()
            .unwrap_or_else(|| panic!("the report must map the class name {tool}"));
        let entry = report["catalog"]
            .get(short)
            .unwrap_or_else(|| panic!("the installed IDE has no inspection named {short}"));
        assert!(
            entry["pluginId"].is_string(),
            "{short} must record the plugin it comes from"
        );
        assert!(
            entry["pluginVersion"].is_string(),
            "{short} must record the plugin version"
        );
        assert!(
            entry["defaultSeverity"].is_string(),
            "{short} must record the severity the IDE gives it by default"
        );
        assert!(
            entry["language"].is_string(),
            "{short} must record its language"
        );
    }
    // `JsonSchemaCompliance` is the JSON-Schema engine the issue names: it lives
    // in the JSON plugin, not in the HarmonyOS plugin, and the report must say
    // so.
    assert_eq!(
        report["catalog"]["JsonSchemaCompliance"]["pluginId"],
        json!("com.intellij.modules.json"),
        "the JSON-Schema inspection must be the JSON plugin's own"
    );
    assert_eq!(
        report["catalog"]["JsonSchemaCompliance"]["language"],
        json!("JSON"),
        "the JSON-Schema inspection applies to JSON"
    );
    assert_eq!(
        report["catalog"]["AppJsonInspection"]["pluginId"],
        json!("com.huawei.ohos"),
        "app.json5's inspection must be the ohos-resource tool"
    );
    assert_eq!(
        report["catalog"]["ModuleJsonInspection"]["pluginId"],
        json!("com.huawei.ohos"),
        "module.json5's inspection must be the ohos-resource tool"
    );
    assert_eq!(
        report["catalog"]["ElementResourceJsonFile"]["pluginId"],
        json!("com.huawei.ohos"),
        "the element-resource inspection must be the ohos-resource tool"
    );
}

/// The heart of the item: a tool that did not load is a failure, never a pass.
#[test]
fn every_requested_tool_loaded_or_the_report_says_why() {
    let report = report();
    let not_loaded = report["notLoaded"].as_array().expect("notLoaded");
    assert!(
        not_loaded.is_empty(),
        "the IDE did not load these requested inspections: {not_loaded:?}. \
         A missing IDE inspection is not a pass and must never be substituted \
         by the AJV oracle."
    );
    let requested = report["requested"].as_array().expect("requested");
    assert_eq!(
        requested.len(),
        REQUIRED_TOOLS.len(),
        "the report must request exactly the inspections its profile can address"
    );
    for tool in REQUIRED_TOOLS {
        assert!(
            requested.iter().any(|requested| *requested == json!(tool)),
            "the harness must request {tool}"
        );
    }
    let verification = &report["verification"];
    assert_eq!(
        verification["entryPointExecuted"],
        json!(true),
        "the report must record that the IDE's own entry point actually ran"
    );
    assert_eq!(
        verification["inspectionCatalogDumped"],
        json!(true),
        "the report must record that the IDE dumped its inspection catalog"
    );
    assert_eq!(
        verification["namedToolsPresent"],
        json!(true),
        "every named inspection must be present in the installed IDE"
    );
}

/// An unreported finding is recorded as unreported, and the AJV channel is never
/// allowed to stand in for it.
#[test]
fn the_unverified_findings_are_recorded_as_unverified_and_never_substituted() {
    let report = report();
    let verification = &report["verification"];
    assert_eq!(
        verification["namedToolProblemsRecorded"],
        json!(false),
        "this installation did not record any JSON-schema inspection finding, and \
         the report must say so rather than imply it was measured"
    );
    // A report with no problems at all must be marked unverified: a silent
    // report would read as "the inspections agreed".
    assert!(
        report["runs"]
            .as_array()
            .map(|runs| runs.is_empty())
            .unwrap_or(true),
        "if no tool report was written, `runs` must be empty"
    );
    assert_eq!(
        report["blessed"],
        json!(false),
        "a report without the named tools' findings must never be blessed"
    );
    // And the reason must be recorded, not left as a shrug.
    let blocked_by = verification["blockedBy"].as_str().expect("blockedBy");
    assert!(
        blocked_by.contains("OutOfMemoryError"),
        "the blocking reason must name what actually stopped the run: {blocked_by}"
    );
    assert!(
        verification["substitutionForbidden"]
            .as_str()
            .is_some_and(|rule| rule.contains("AJV")),
        "the report must record that the AJV channel cannot substitute for it"
    );
    // The exit status is recorded honestly: a run the harness had to stop
    // because the IDE's launcher outlived its own JVM says so, rather than
    // reporting a completion that never happened.
    let status = report["exitStatus"].as_u64().expect("exitStatus");
    let timed_out = report["harnessTimedOut"]
        .as_bool()
        .expect("harnessTimedOut");
    assert_eq!(
        timed_out,
        status == 124,
        "a bounded wait must be recorded as a timeout, and only a timeout"
    );
    if timed_out {
        assert!(
            verification["blockedBy"]
                .as_str()
                .is_some_and(|reason| reason.contains("launcher")),
            "a timed-out run must say the harness had to stop the IDE's launcher"
        );
    }
}

/// The named tool the headless inspection CLI cannot address must be recorded
/// with the vendor's own registration as the evidence, never silently dropped.
#[test]
fn the_annotator_the_inspect_cli_cannot_address_is_recorded_with_its_reason() {
    let report = report();
    let not_loadable = report["notLoadableViaInspect"]
        .as_object()
        .expect("notLoadableViaInspect");
    for tool in NOT_LOADABLE_TOOLS {
        let reason = not_loadable
            .get(tool)
            .unwrap_or_else(|| panic!("{tool} must be recorded, not dropped"))
            .as_str()
            .expect("a reason");
        assert!(
            reason.contains("annotator") && reason.contains("localInspection"),
            "{tool}'s reason must cite the vendor registration that excludes it: {reason}"
        );
        // It is absent from the profile's `requested` list, and the report says
        // why, so the omission is visible rather than a silent gap.
        assert!(
            !report["requested"]
                .as_array()
                .expect("requested")
                .iter()
                .any(|requested| *requested == json!(tool)),
            "{tool} must not be listed as requested by an inspection profile"
        );
    }
    // The companion inspection the issue names in the same breath *is*
    // requested, and it is the JSON plugin's own.
    assert!(
        report["requested"]
            .as_array()
            .expect("requested")
            .iter()
            .any(|requested| *requested == json!("JsonSchemaComplianceInspection")),
        "the JSON-Schema compliance inspection must be requested"
    );
}

#[test]
fn any_problem_the_report_does_record_names_a_project_relative_file_and_a_range() {
    let report = report();
    for run in report["runs"].as_array().expect("runs") {
        for problem in run["problems"].as_array().expect("problems") {
            let file = problem["file"].as_str().expect("problem file");
            assert!(
                file.starts_with("<PROJECT>/") || file.starts_with("file://"),
                "a reported file must be project-relative, not machine-specific: {file}"
            );
            assert!(problem["line"].is_u64(), "{file}: line");
            assert!(problem["offset"].is_u64(), "{file}: offset");
            assert!(problem["length"].is_u64(), "{file}: length");
            assert!(
                problem["problem_class"]["severity"].is_string(),
                "{file}: severity"
            );
        }
    }
    // The fixture carries four deliberately broken documents; a report that
    // recorded none of them and claimed to be verified would be a false pass.
    assert_eq!(
        report["brokenDocuments"],
        json!(4),
        "the fixture must name the broken documents it ships"
    );
}

#[test]
fn the_inspection_channel_is_not_the_ajv_channel() {
    let report = report();
    assert!(
        report.get("caseKind").is_none(),
        "the inspection report is not a schema-assertion case set"
    );
    assert!(
        report.get("scope").is_none(),
        "the inspection report must not claim the AJV channel's scope"
    );
    // The two channels are separate suites, and this one says so.
    assert!(
        HARNESS.contains("never re-implements an inspection"),
        "the harness must state it does not re-implement an inspection"
    );
}

#[test]
#[ignore = "requires HAPX_DEVECO_ROOT pointing to a DevEco Studio Contents directory"]
fn the_harness_reruns_against_the_installed_ide_and_matches_the_report() {
    use std::path::Path;
    use std::process::Command;

    let root = arkts_lsp_test_support::deveco::required_root("the IDE inspection harness");
    let inspect = root.contents().join("bin/inspect.sh");
    assert!(inspect.is_file(), "{} must exist", inspect.display());

    // The harness is the reporter of record: run it and compare the catalog and
    // the verification block with the committed report, so a drifting IDE is
    // caught rather than absorbed.
    let scratch = tempfile::tempdir().expect("a scratch directory");
    let report_path = scratch.path().join("report.json");
    let output = Command::new("sh")
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/reference/syntax/devconfig_inspect_harness.sh"),
        )
        .arg("--deveco-root")
        .arg(root.contents())
        .arg("--out")
        .arg(&report_path)
        .arg("--heap")
        .arg("2048m")
        .output()
        .expect("run the IDE inspection harness");
    let report_bytes = std::fs::read(&report_path).unwrap_or_else(|error| {
        panic!(
            "the harness wrote no report at {}: {error}\nstdout: {}\nstderr: {}",
            report_path.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        )
    });
    let live: Value = serde_json::from_slice(&report_bytes).expect("a valid inspection report");

    let committed = report();
    for tool in REQUIRED_TOOLS {
        let short = committed["classToShortName"][tool]
            .as_str()
            .expect("short name");
        assert_eq!(
            live["catalog"][short], committed["catalog"][short],
            "the installed IDE's inspection {short} must match the committed report"
        );
    }
    assert_eq!(
        live["verification"]["namedToolsPresent"], committed["verification"]["namedToolsPresent"],
        "the named inspections must still all be present"
    );
    assert_eq!(
        live["verification"]["namedToolProblemsRecorded"],
        committed["verification"]["namedToolProblemsRecorded"],
        "whether the named inspections produced findings must not silently change"
    );
    assert!(
        output.status.code().is_some(),
        "the harness must exit with a status, not a signal"
    );
}
