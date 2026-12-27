//! The four configuration capabilities under the declarative overlay.
//!
//! These tests drive the **production** declarations end to end: the project's
//! configuration facts come from the published/overlay texts, the SDK facts
//! from the load, and diagnostics, hover, completion and definition all read
//! the one finding list. A rule whose facts are missing must be observable as
//! `Unknown` in hover and silent in diagnostics — never a pass and never a
//! violation.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::config_lang::{ConfigRole, MemSchemaReader};
use arkts_lsp::features::config;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LineIndex, path_to_uri};
use arkts_lsp_test_support::snapshot::single_module_project;
use lsp_types::Position;

const PROJECT: &str = "/c/project";
const MODULE: &str = "/c/project/entry";
const ETS_ROOT: &str = "/c/project/entry/src/main/ets";
const PAGE: &str = "/c/project/entry/src/main/ets/pages/Index.ets";
const HVIGOR: &str = "/c/project/hvigor/hvigor-config.json5";
const PACKAGE: &str = "/c/project/oh-package.json5";
const BUILD_PROFILE: &str = "/c/project/build-profile.json5";
const APP: &str = "/c/project/AppScope/app.json5";
const MODULE_MANIFEST: &str = "/c/project/entry/src/main/module.json5";
const MODULE_BUILD_PROFILE: &str = "/c/project/entry/build-profile.json5";
const FORM_CONFIG: &str = "/c/project/entry/src/main/resources/base/profile/form_config.json";
const FA_CONFIG: &str = "/c/project/entry/src/main/config.json";
const DEVECO: &str = "/c/deveco/api-1.0-ide-26.0.0.851";
const VENDOR_VALIDATE_UTIL: &str =
    "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js";

const HVIGOR_TEXT: &str = r#"{ "modelVersion": "5.0.0" }"#;
const PACKAGE_TEXT: &str = r#"{ "modelVersion": "5.0.0" }"#;
const BUILD_PROFILE_TEXT: &str = r#"{
  "compileSdkVersion": "5.0.0(42)",
  "compatibleSdkVersion": "5.0.0(40)",
  "runtimeOS": "HarmonyOS"
}"#;
const APP_TEXT: &str = r#"{
  "app": { "icon": "$string:icon", "label": "$string:name" }
}"#;
const MODULE_TEXT: &str = r#"{
  "module": { "name": "entry", "pages": "$string:main_pages" }
}"#;
const MODULE_BUILD_PROFILE_TEXT: &str = r#"{
  "targets": [ { "name": "default", "resource": { "directories": ["./src/main/resources"] } } ]
}"#;
const STRING_JSON: &str = r#"{ "string": [ { "name": "icon", "value": "icon" } ] }"#;
const FA_CONFIG_TEXT: &str = r#"{
  "app": { "bundleName": "com.example.entry", "version": { "code": 1, "name": "1.0.0" } },
  "deviceConfig": {},
  "module": { "name": "entry", "deviceType": ["lite Wearable"] }
}"#;

fn project() -> Arc<ProjectModel> {
    single_module_project(
        Path::new(PROJECT),
        Path::new(ETS_ROOT),
        &[],
        SdkVersions {
            compile: Some("5.0.0(42)".to_string()),
            compatible: Some("5.0.0(40)".to_string()),
            target: None,
        },
        "overlay-consumers",
    )
}

fn io_with(package: &str, build_profile: &str) -> Arc<MemLoaderIo> {
    io_with_module_profile(package, build_profile, None)
}

fn io_with_module_profile(
    package: &str,
    build_profile: &str,
    module_profile: Option<&str>,
) -> Arc<MemLoaderIo> {
    io_build(package, build_profile, MODULE_TEXT, module_profile, &[])
}

fn io_with_manifest(package: &str, build_profile: &str, module_text: &str) -> Arc<MemLoaderIo> {
    io_with_files(package, build_profile, module_text, &[])
}

fn io_with_files(
    package: &str,
    build_profile: &str,
    module_text: &str,
    extras: &[(&str, &str)],
) -> Arc<MemLoaderIo> {
    io_build(
        package,
        build_profile,
        module_text,
        Some(MODULE_BUILD_PROFILE_TEXT),
        extras,
    )
}

fn io_build(
    package: &str,
    build_profile: &str,
    module_text: &str,
    module_profile: Option<&str>,
    extras: &[(&str, &str)],
) -> Arc<MemLoaderIo> {
    let io = MemLoaderIo::new();
    io.add_dir(PROJECT)
        .add_dir(MODULE)
        .add_dir(ETS_ROOT)
        .add_dir("/c/project/entry/src/main")
        .add_dir("/c/project/entry/src/main/ets/pages")
        .add_dir("/c/project/entry/src/main/resources")
        .add_dir("/c/project/entry/src/main/resources/base")
        .add_dir("/c/project/entry/src/main/resources/base/element")
        .add_dir("/c/project/entry/src/main/resources/base/profile")
        .add_dir("/c/project/hvigor")
        .add_dir("/c/project/AppScope")
        .add_dir("/c/project/AppScope/resources")
        .add_dir("/c/project/AppScope/resources/base")
        .add_dir("/c/project/AppScope/resources/base/element")
        .add_file(PAGE, "const title = 'entry';\n")
        .add_file(
            "/c/project/AppScope/resources/base/element/string.json",
            STRING_JSON,
        )
        .add_file(HVIGOR, HVIGOR_TEXT)
        .add_file(PACKAGE, package)
        .add_file(BUILD_PROFILE, build_profile)
        .add_file(APP, APP_TEXT)
        .add_file(MODULE_MANIFEST, module_text);
    if let Some(module_profile) = module_profile {
        io.add_file(MODULE_BUILD_PROFILE, module_profile);
    }
    for (path, text) in extras {
        // A trailing slash names a directory in the fixture's input table; the
        // loader only discovers files under published directories.
        if let Some(directory) = path.strip_suffix('/') {
            io.add_dir(directory);
        } else {
            io.add_file(*path, *text);
        }
    }
    Arc::new(io)
}

fn io_with_package(package: &str) -> Arc<MemLoaderIo> {
    io_with(package, BUILD_PROFILE_TEXT)
}

fn host(io: Arc<MemLoaderIo>) -> AnalysisHost {
    let mut host = AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), io);
    host.preload_project();
    host
}

fn matrix_reader() -> MemSchemaReader {
    let mut reader = MemSchemaReader::new();
    reader.insert(
        Path::new(DEVECO).join(VENDOR_VALIDATE_UTIL),
        br#"ValidateUtil.hosApiCompatible=new Map([[42,41]]);ValidateUtil.richDeviceTypes=new Set(["phone","tablet"]);ValidateUtil.liteDeviceTypes=new Set(["lite Wearable","router"]);"#.to_vec(),
    );
    reader
}

fn matrix_host(io: Arc<MemLoaderIo>) -> AnalysisHost {
    let mut host = AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), io)
        .with_deveco_root(Some(PathBuf::from(DEVECO)))
        .with_schema_reader(Arc::new(matrix_reader()))
        .with_schema_plan(Vec::new());
    host.preload_project();
    host
}

/// The two vendor files the conditional minimum rows are read from.
/// The reader a supported-version test needs: the SDK identity, the version
/// constants and the validator rows the other SDK rules may read.
fn supported_versions_reader() -> MemSchemaReader {
    let mut reader = MemSchemaReader::new();
    reader.insert(
        Path::new(DEVECO).join("sdk/default/sdk-pkg.json"),
        br#"{"data":{"platformVersion":"26.0.0","apiVersion":"26"}}"#.to_vec(),
    );
    reader.insert(
        Path::new(DEVECO).join("tools/hvigor/hvigor-ohos-plugin/src/const/version-const.js"),
        br#"VersionConst.MINIMUM_COMPATIBLE_VERSION="4.0.0(10)",VersionConst.ATOMIC_SERVICE_MINIMUM_COMPATIBLE_VERSION="4.1.0(11)",VersionConst.MINIMUM_MODEL_VERSION="5.0.0";"#.to_vec(),
    );
    reader.insert(
        Path::new(DEVECO).join(VENDOR_VALIDATE_UTIL),
        br#"ValidateUtil.hosApiCompatible=new Map([[26,26]]);ValidateUtil.richDeviceTypes=new Set(["phone","tablet"]);ValidateUtil.liteDeviceTypes=new Set(["lite Wearable","router"]);"#.to_vec(),
    );
    reader
}

fn threshold_reader() -> MemSchemaReader {
    let mut reader = MemSchemaReader::new();
    reader.insert(
        Path::new(DEVECO).join(VENDOR_VALIDATE_UTIL),
        br#"ValidateUtil.hosApiCompatible=new Map([[42,41]]);
static apiCompatibleCheck(e,i,t){if((null==t?void 0:t.getApiType())===ApiType.FA&&i.getCompatibleApiVersion()<=7)return{suggestedVersion:8};if((null==t?void 0:t.getApiType())===ApiType.STAGE&&i.getCompatibleApiVersion()<=8)return{suggestedVersion:9};}"#
            .to_vec(),
    );
    reader.insert(
        Path::new(DEVECO).join("tools/hvigor/hvigor-ohos-plugin/src/const/version-const.js"),
        br#"VersionConst.MINIMUM_COMPATIBLE_VERSION="4.0.0(10)",VersionConst.ATOMIC_SERVICE_MINIMUM_COMPATIBLE_VERSION="4.1.0(11)";"#
            .to_vec(),
    );
    reader
}

fn threshold_host(io: Arc<MemLoaderIo>) -> AnalysisHost {
    let mut host = AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), io)
        .with_deveco_root(Some(PathBuf::from(DEVECO)))
        .with_schema_reader(Arc::new(threshold_reader()))
        .with_schema_plan(Vec::new());
    host.preload_project();
    host
}

fn at(text: &str, offset: usize) -> Position {
    LineIndex::new(text).position(text, u32::try_from(offset).expect("small fixture").into())
}

/// Apply one completion's `textEdit` exactly as a client would.
fn apply_edit(text: &str, edit: &lsp_types::TextEdit) -> String {
    let index = LineIndex::new(text);
    let start = usize::from(index.offset(text, edit.range.start));
    let end = usize::from(index.offset(text, edit.range.end));
    format!("{}{}{}", &text[..start], edit.new_text, &text[end..])
}

fn config_uri(path: &str) -> String {
    path_to_uri(Path::new(path))
}

fn overlay_codes(items: &[lsp_types::Diagnostic]) -> Vec<&str> {
    items
        .iter()
        .filter_map(|item| match item.code.as_ref()? {
            lsp_types::NumberOrString::String(code) => Some(code.as_str()),
            lsp_types::NumberOrString::Number(_) => None,
        })
        .collect()
}

#[test]
fn resource_type_rules_are_projected_into_diagnostics_hover_and_completion() {
    let host = host(io_with_package(PACKAGE_TEXT));
    let snapshot = host.snapshot();
    let app_uri = config_uri(APP);

    let report = config::config_pull_diagnostics(&snapshot, &app_uri).expect("a report");
    let overlay: Vec<&lsp_types::Diagnostic> = report
        .items
        .iter()
        .filter(|item| overlay_codes(std::slice::from_ref(item)) == ["config-resource-type-rule"])
        .collect();
    assert_eq!(overlay.len(), 1, "{:?}", report.items);
    assert!(
        overlay[0].message.contains("app-icon-media/1"),
        "{}",
        overlay[0].message
    );
    assert!(
        overlay[0].message.contains("media"),
        "{}",
        overlay[0].message
    );
    assert_eq!(
        overlay[0].severity,
        Some(lsp_types::DiagnosticSeverity::WARNING),
        "a hapx convention is not reported as a vendor error"
    );

    let icon_value = APP_TEXT.find("$string:icon").expect("the icon value");
    let hover = config::config_hover(&snapshot, &app_uri, at(APP_TEXT, icon_value + 1))
        .expect("the icon value hovers");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("markdown hover");
    };
    assert!(
        markup.value.contains("app-icon-media/1"),
        "{}",
        markup.value
    );
    assert!(markup.value.contains("hapx convention"), "{}", markup.value);
    assert!(markup.value.contains("violated"), "{}", markup.value);

    // The overlay is appended after the resource answer. A PlainText client
    // must get the projected *merged* hover: no `**`/backtick/link syntax from
    // either half, while the rule id and verdict survive.
    let plain = config::config_hover_as(
        &snapshot,
        &app_uri,
        at(APP_TEXT, icon_value + 1),
        lsp_types::MarkupKind::PlainText,
    )
    .expect("the icon value hovers as plain text");
    let lsp_types::HoverContents::Markup(markup) = plain.contents else {
        panic!("a markup hover");
    };
    assert_eq!(markup.kind, lsp_types::MarkupKind::PlainText);
    assert!(
        markup.value.contains("app-icon-media/1"),
        "{}",
        markup.value
    );
    assert!(markup.value.contains("violated"), "{}", markup.value);
    assert!(!markup.value.contains("**"), "{}", markup.value);
    assert!(!markup.value.contains('`'), "{}", markup.value);
    assert!(!markup.value.contains("]("), "{}", markup.value);

    let label_value = APP_TEXT.find("$string:name").expect("the label value");
    let hover = config::config_hover(&snapshot, &app_uri, at(APP_TEXT, label_value + 1))
        .expect("the label value hovers");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("markdown hover");
    };
    assert!(markup.value.contains("satisfied"), "{}", markup.value);

    let completion = config::config_completion(&snapshot, &app_uri, at(APP_TEXT, icon_value + 1))
        .expect("completion answers");
    let labels: Vec<&str> = completion
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert_eq!(
        labels,
        ["media"],
        "the overlay rule must offer only the declared kind: {:?}",
        completion.items
    );
    let item = completion
        .items
        .iter()
        .find(|item| item.label == "media")
        .expect("the media candidate");
    let lsp_types::CompletionTextEdit::Edit(edit) = item.text_edit.clone().expect("a text edit")
    else {
        panic!("a plain text edit");
    };
    let applied = apply_edit(APP_TEXT, &edit);
    assert!(
        applied.contains("\"$media:icon\""),
        "the kind segment is replaced, not prefixed: {applied}"
    );
    assert!(!applied.contains("$smedia"), "{applied}");

    // A caret on the `$` is not inside the kind segment: the resource layer
    // keeps its own kind list instead of the overlay replacing it.
    let at_dollar = config::config_completion(&snapshot, &app_uri, at(APP_TEXT, icon_value))
        .expect("the resource layer answers on `$`");
    assert!(
        at_dollar.items.iter().any(|item| item.label == "string"),
        "the resource layer owns the `$` position: {:?}",
        at_dollar.items
    );
}

#[test]
fn the_relation_rule_is_consistent_across_all_four_capabilities() {
    let mut host = host(io_with_package(PACKAGE_TEXT));
    let snapshot = host.snapshot();
    let hvigor_uri = config_uri(HVIGOR);
    let value = HVIGOR_TEXT.find("5.0.0").expect("the model version");

    assert!(
        !overlay_codes(
            &config::config_pull_diagnostics(&snapshot, &hvigor_uri)
                .expect("a report")
                .items
        )
        .contains(&"config-relation-rule"),
        "an agreeing pair is not a diagnostic"
    );
    let hover = config::config_hover(&snapshot, &hvigor_uri, at(HVIGOR_TEXT, value + 1))
        .expect("the field hovers");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("markdown hover");
    };
    assert!(
        markup.value.contains("model-version-equality/1"),
        "{}",
        markup.value
    );
    assert!(markup.value.contains("satisfied"), "{}", markup.value);

    let definition = config::config_definitions(&snapshot, &hvigor_uri, at(HVIGOR_TEXT, value + 1));
    assert_eq!(definition.len(), 1, "{definition:?}");
    assert_eq!(
        definition[0].uri,
        config_uri(PACKAGE).parse().expect("a URI")
    );

    // An unsaved package edit is authoritative: the equality now fails.
    host.open_document(Document::new(
        config_uri(PACKAGE),
        2,
        r#"{ "modelVersion": "6.0.0" }"#,
    ));
    let snapshot = host.snapshot();
    let report = config::config_pull_diagnostics(&snapshot, &hvigor_uri).expect("a report");
    let relation: Vec<&lsp_types::Diagnostic> = report
        .items
        .iter()
        .filter(|item| overlay_codes(std::slice::from_ref(item)) == ["config-relation-rule"])
        .collect();
    assert_eq!(relation.len(), 1, "{:?}", report.items);
    assert_eq!(
        relation[0].severity,
        Some(lsp_types::DiagnosticSeverity::ERROR),
        "a vendor rule is an error"
    );
    assert!(
        relation[0].message.contains("model-version-equality/1"),
        "{}",
        relation[0].message
    );
    assert!(
        relation[0].message.contains("vendor"),
        "{}",
        relation[0].message
    );
}

#[test]
fn an_absent_operand_is_unknown_not_a_violation() {
    // No `oh-package.json5` input: the equality cannot be decided.
    let io = MemLoaderIo::new();
    io.add_dir(PROJECT)
        .add_dir(MODULE)
        .add_dir(ETS_ROOT)
        .add_dir("/c/project/entry/src/main")
        .add_dir("/c/project/entry/src/main/ets/pages")
        .add_dir("/c/project/hvigor")
        .add_dir("/c/project/AppScope")
        .add_file(PAGE, "const title = 'entry';\n")
        .add_file(HVIGOR, HVIGOR_TEXT)
        .add_file(BUILD_PROFILE, BUILD_PROFILE_TEXT)
        .add_file(APP, APP_TEXT)
        .add_file(MODULE_MANIFEST, MODULE_TEXT);
    let host = host(Arc::new(io));
    let snapshot = host.snapshot();
    let hvigor_uri = config_uri(HVIGOR);
    let value = HVIGOR_TEXT.find("5.0.0").expect("the model version");

    let report = config::config_pull_diagnostics(&snapshot, &hvigor_uri).expect("a report");
    assert!(
        !overlay_codes(&report.items).contains(&"config-relation-rule"),
        "an unknown fact is not a diagnostic: {:?}",
        report.items
    );
    let hover = config::config_hover(&snapshot, &hvigor_uri, at(HVIGOR_TEXT, value + 1))
        .expect("the field hovers");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("markdown hover");
    };
    assert!(markup.value.contains("unknown"), "{}", markup.value);
    assert!(!markup.value.contains("violated"), "{}", markup.value);
}

#[test]
fn the_sdk_matrix_is_unknown_without_a_producer_and_a_violation_with_one() {
    // No toolchain root: the matrix row was never published.
    let host = host(io_with_package(PACKAGE_TEXT));
    let snapshot = host.snapshot();
    let build_uri = config_uri(BUILD_PROFILE);
    let value = BUILD_PROFILE_TEXT
        .find("5.0.0(40)")
        .expect("the compatible value");
    let report = config::config_pull_diagnostics(&snapshot, &build_uri).expect("a report");
    assert!(
        !overlay_codes(&report.items).contains(&"config-sdk-rule"),
        "a missing matrix is not a diagnostic: {:?}",
        report.items
    );
    let hover = config::config_hover(&snapshot, &build_uri, at(BUILD_PROFILE_TEXT, value + 1))
        .expect("the field hovers");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("markdown hover");
    };
    assert!(
        markup.value.contains("hos-api-compatibility/1"),
        "{}",
        markup.value
    );
    assert!(markup.value.contains("unknown"), "{}", markup.value);

    // With the vendor map published at load time, 40 is below the minimum 41.
    let host = matrix_host(io_with_package(PACKAGE_TEXT));
    let snapshot = host.snapshot();
    let report = config::config_pull_diagnostics(&snapshot, &build_uri).expect("a report");
    let matrix: Vec<&lsp_types::Diagnostic> = report
        .items
        .iter()
        .filter(|item| overlay_codes(std::slice::from_ref(item)) == ["config-sdk-rule"])
        .collect();
    assert_eq!(matrix.len(), 1, "{:?}", report.items);
    assert!(
        matrix[0].message.contains("hos-api-compatibility"),
        "{}",
        matrix[0].message
    );
    assert!(
        matrix[0].message.contains("minimum 41"),
        "{}",
        matrix[0].message
    );
    assert!(
        matrix[0].message.contains("sha256"),
        "the fact citation is in the diagnostic: {}",
        matrix[0].message
    );
    assert_eq!(
        matrix[0].severity,
        Some(lsp_types::DiagnosticSeverity::ERROR)
    );
}

#[test]
fn a_module_manifest_rule_reads_the_live_overlay_and_leaves_no_residue() {
    let mut host = host(io_with_package(PACKAGE_TEXT));
    let module_uri = config_uri(MODULE_MANIFEST);
    let report = config::config_pull_diagnostics(&host.snapshot(), &module_uri).expect("a report");
    assert!(
        overlay_codes(&report.items).contains(&"config-resource-type-rule"),
        "{:?}",
        report.items
    );

    host.open_document(Document::new(&module_uri, 1, MODULE_TEXT));
    host.change(
        &module_uri,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: r#"{ "module": { "name": "entry", "pages": "$profile:main_pages" } }"#
                .to_string(),
        }],
    )
    .expect("the edit applies");
    let report = config::config_pull_diagnostics(&host.snapshot(), &module_uri).expect("a report");
    assert!(
        !overlay_codes(&report.items).contains(&"config-resource-type-rule"),
        "the corrected value must not keep the old diagnostic: {:?}",
        report.items
    );

    let completion = config::config_completion(
        &host.snapshot(),
        &module_uri,
        at(
            r#"{ "module": { "name": "entry", "pages": "$profile:main_pages" } }"#,
            r#"{ "module": { "name": "entry", "pages": "$p"#.len(),
        ),
    )
    .expect("completion answers");
    let labels: Vec<&str> = completion
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert!(
        labels.iter().all(|label| *label == "profile"),
        "the rule must not offer a kind it rejects: {:?}",
        completion.items
    );
}

#[test]
fn the_fa_lite_rule_fires_on_the_legacy_config_and_stays_quiet_on_stage() {
    let fa_profile = r#"{ "apiType": "faMode" }"#;
    let stage_profile = r#"{ "apiType": "stageMode" }"#;
    let fa_io = io_build(
        PACKAGE_TEXT,
        BUILD_PROFILE_TEXT,
        MODULE_TEXT,
        Some(fa_profile),
        &[(FA_CONFIG, FA_CONFIG_TEXT)],
    );
    let host = matrix_host(fa_io);
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.config().layout.role_of(Path::new(FA_CONFIG)),
        ConfigRole::FaModuleConfig,
        "the FA legacy document has its own role"
    );
    let fa_uri = config_uri(FA_CONFIG);
    let report = config::config_pull_diagnostics(&snapshot, &fa_uri).expect("a report");
    assert!(
        overlay_codes(&report.items).contains(&"config-collection-rule"),
        "the legacy `module.deviceType` violation must be reported: {:?}",
        report.items
    );

    // The same document on a Stage project is outside the vendor's FA branch:
    // it must not produce a false positive.
    let stage_io = io_build(
        PACKAGE_TEXT,
        BUILD_PROFILE_TEXT,
        MODULE_TEXT,
        Some(stage_profile),
        &[(FA_CONFIG, FA_CONFIG_TEXT)],
    );
    let snapshot = matrix_host(stage_io).snapshot();
    let report = config::config_pull_diagnostics(&snapshot, &fa_uri).expect("a report");
    assert!(
        !overlay_codes(&report.items).contains(&"config-collection-rule"),
        "a Stage project must not be judged by the FA branch: {:?}",
        report.items
    );
}

#[test]
fn the_supported_compile_version_answers_for_unparenthesized_api_26() {
    let supported = r#"{
      "compileSdkVersion": "26.0.0",
      "compatibleSdkVersion": "4.0.0(10)",
      "runtimeOS": "HarmonyOS"
    }"#;
    let unsupported = r#"{
      "compileSdkVersion": "27.0.0",
      "compatibleSdkVersion": "4.0.0(10)",
      "runtimeOS": "HarmonyOS"
    }"#;
    let build = |profile: &str| {
        let io = io_with(PACKAGE_TEXT, profile);
        let mut host = AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), io)
            .with_deveco_root(Some(PathBuf::from(DEVECO)))
            .with_schema_reader(Arc::new(supported_versions_reader()))
            .with_schema_plan(Vec::new());
        host.preload_project();
        host
    };

    let build_uri = config_uri(BUILD_PROFILE);
    let report = config::config_pull_diagnostics(&build(supported).snapshot(), &build_uri)
        .expect("a report");
    assert!(
        !overlay_codes(&report.items).contains(&"config-sdk-rule"),
        "the API-26 spelling `26.0.0` is supported, not Unknown: {:?}",
        report.items
    );

    let report = config::config_pull_diagnostics(&build(unsupported).snapshot(), &build_uri)
        .expect("a report");
    let compile = report
        .items
        .iter()
        .find(|item| item.message.contains("compile-sdk-version-supported"))
        .unwrap_or_else(|| {
            panic!(
                "the unsupported compile version is reported: {:?}",
                report.items
            )
        });
    assert!(
        compile.message.contains("27.0.0") && compile.message.contains("26.0.0"),
        "{}",
        compile.message
    );
}

#[test]
fn the_model_window_is_published_from_the_load_with_both_citations() {
    let build = |model: &str| {
        let io = io_with(
            &format!(r#"{{ "modelVersion": "{model}" }}"#),
            BUILD_PROFILE_TEXT,
        );
        io.add_file(HVIGOR, format!(r#"{{ "modelVersion": "{model}" }}"#));
        let mut host = AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), io)
            .with_deveco_root(Some(PathBuf::from(DEVECO)))
            .with_schema_reader(Arc::new(supported_versions_reader()))
            .with_schema_plan(Vec::new());
        host.preload_project();
        host
    };
    let snapshot = build("5.0.0").snapshot();
    let facts = arkts_lsp::config_lang::schema::overlay_facts::project_config_facts(&snapshot);
    let window = arkts_lsp::config_lang::schema::overlay::FieldRef::new(
        "vendor-version-const",
        &["supportedModelVersion"],
    );
    assert_eq!(
        facts.value(&window),
        arkts_lsp::config_lang::schema::overlay::FactValue::Text("5.0.0,26.0.0".to_string())
    );
    assert_eq!(
        facts.provenances(&window).len(),
        2,
        "the window cites both source files"
    );
    let hvigor_uri = config_uri(HVIGOR);
    let report = config::config_pull_diagnostics(&snapshot, &hvigor_uri).expect("a report");
    assert!(
        !overlay_codes(&report.items).contains(&"config-relation-rule"),
        "5.0.0 is inside the published window: {:?}",
        report.items
    );

    let snapshot = build("27.0.0").snapshot();
    let report = config::config_pull_diagnostics(&snapshot, &hvigor_uri).expect("a report");
    let window_diagnostic = report
        .items
        .iter()
        .find(|item| item.message.contains("model-version-supported"))
        .unwrap_or_else(|| {
            panic!(
                "27.0.0 is outside the load-frozen window and must be diagnosed: {:?}",
                report.items
            )
        });
    assert!(
        window_diagnostic.message.contains("version-const.js")
            && window_diagnostic
                .message
                .contains("sdk/default/sdk-pkg.json"),
        "both window citations are in the diagnostic: {}",
        window_diagnostic.message
    );
}

#[test]
fn the_overlay_identity_does_not_change_the_vendor_role() {
    // The role the overlay facts are built for is the layout's, not a guess
    // from the rule's field spelling.
    let host = host(io_with_package(PACKAGE_TEXT));
    assert_eq!(
        host.snapshot()
            .config()
            .layout
            .role_of(Path::new(MODULE_MANIFEST)),
        ConfigRole::ModuleManifest
    );
    assert_eq!(
        host.snapshot().config().layout.role_of(Path::new(APP)),
        ConfigRole::AppManifest
    );
}

#[test]
fn the_shipped_matrix_is_not_applicable_to_openharmony() {
    let build_profile = r#"{
      "compileSdkVersion": "5.0.0(42)",
      "compatibleSdkVersion": "5.0.0(40)",
      "runtimeOS": "OpenHarmony"
    }"#;
    let host = matrix_host(io_with(PACKAGE_TEXT, build_profile));
    let snapshot = host.snapshot();
    let build_uri = config_uri(BUILD_PROFILE);
    let report = config::config_pull_diagnostics(&snapshot, &build_uri).expect("a report");
    assert!(
        !overlay_codes(&report.items).contains(&"config-sdk-rule"),
        "the vendor matrix returns pass for a non-HarmonyOS project: {:?}",
        report.items
    );
    let value = build_profile
        .find("5.0.0(40)")
        .expect("the compatible value");
    let hover = config::config_hover(&snapshot, &build_uri, at(build_profile, value + 1))
        .expect("the field hovers");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("markdown hover");
    };
    assert!(markup.value.contains("not applicable"), "{}", markup.value);
    assert!(
        markup.value.contains("openharmony"),
        "the hover names the resolved component: {}",
        markup.value
    );
}

#[test]
fn an_unsaved_build_profile_edit_is_what_the_rule_sees() {
    let mut host = matrix_host(io_with_package(PACKAGE_TEXT));
    let build_uri = config_uri(BUILD_PROFILE);
    assert!(
        overlay_codes(
            &config::config_pull_diagnostics(&host.snapshot(), &build_uri)
                .expect("a report")
                .items
        )
        .contains(&"config-sdk-rule"),
        "the published 40 is below the loaded minimum 41"
    );

    host.open_document(Document::new(
        build_uri.clone(),
        2,
        r#"{
          "compileSdkVersion": "5.0.0(42)",
          "compatibleSdkVersion": "5.0.0(42)",
          "runtimeOS": "HarmonyOS"
        }"#,
    ));
    let report = config::config_pull_diagnostics(&host.snapshot(), &build_uri).expect("a report");
    assert!(
        !overlay_codes(&report.items).contains(&"config-sdk-rule"),
        "the unsaved compatible version must be the one the rule reads: {:?}",
        report.items
    );
}

#[test]
fn an_ambiguous_current_runtime_os_is_unknown_not_the_loaded_component() {
    let build_profile = r#"{
      "compileSdkVersion": "5.0.0(42)",
      "compatibleSdkVersion": "5.0.0(40)",
      "runtimeOS": "HarmonyOS",
      "app": { "products": [ { "runtimeOS": "OpenHarmony" } ] }
    }"#;
    let host = matrix_host(io_with(PACKAGE_TEXT, build_profile));
    let snapshot = host.snapshot();
    let build_uri = config_uri(BUILD_PROFILE);
    let report = config::config_pull_diagnostics(&snapshot, &build_uri).expect("a report");
    assert!(
        !overlay_codes(&report.items).contains(&"config-sdk-rule"),
        "an ambiguous component is unknown, not the loaded Hms: {:?}",
        report.items
    );
    let value = build_profile
        .find("5.0.0(40)")
        .expect("the compatible value");
    let hover = config::config_hover(&snapshot, &build_uri, at(build_profile, value + 1))
        .expect("the field hovers");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("markdown hover");
    };
    assert!(markup.value.contains("unknown"), "{}", markup.value);
    assert!(
        markup.value.contains("conflicting"),
        "the conflict reason is carried into the hover: {}",
        markup.value
    );
    assert!(!markup.value.contains("violated"), "{}", markup.value);
}

#[test]
fn completion_leaves_the_reference_name_to_the_resource_layer() {
    let host = host(io_with_package(PACKAGE_TEXT));
    let snapshot = host.snapshot();
    let app_uri = config_uri(APP);
    let icon_value = APP_TEXT.find("$string:icon").expect("the icon value");
    let name_offset = icon_value + "$string:ic".len();
    let completion = config::config_completion(&snapshot, &app_uri, at(APP_TEXT, name_offset))
        .expect("the resource layer answers the name segment");
    let labels: Vec<&str> = completion
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert!(
        labels.contains(&"icon"),
        "the declared string resource is offered: {:?}",
        completion.items
    );
    assert!(
        !labels.contains(&"media") && !labels.contains(&"profile"),
        "the overlay rule does not replace the reference name: {:?}",
        completion.items
    );
}

#[test]
fn a_fixture_matrix_candidate_replaces_the_whole_value() {
    use arkts_lsp::config_lang::schema::overlay::{
        ApiLevelWindow, ComponentGuard, FieldRef, FrozenSdkFacts, OVERLAY_VOCABULARY, RuleOrigin,
        SdkAllowedSource, SdkApiLevel, SdkComponent, SdkContextFacts, SdkFactSet, SdkOutcome,
        SdkRuleDescriptor, SemanticFamily,
    };
    use arkts_lsp::config_lang::schema::overlay_facts::{
        OverlayFinding, OverlayOutcome, completion_for_rule,
    };
    use arkts_lsp::config_lang::{ConfigDialect, ConfigDocument, ConfigRole};
    let rule = SdkRuleDescriptor {
        id: "fixture-matrix/1",
        vocabulary: OVERLAY_VOCABULARY,
        role: ConfigRole::ProjectBuildProfile,
        component: ComponentGuard::Any,
        api_levels: ApiLevelWindow::any(),
        field: FieldRef::new("build-profile", &["compileSdkVersion"]),
        allowed: SdkAllowedSource::MatrixRow("fixture.versions"),
        origin: RuleOrigin::Hapx {
            convention: "fixture-matrix",
        },
    };
    let text = r#"{ "compileSdkVersion": "41" }"#;
    let parsed = ConfigDocument::parse(text, ConfigDialect::Json5);
    let node = parsed
        .cst()
        .value_at_path(&["compileSdkVersion".to_string()])
        .expect("the value");
    let range = parsed.cst().node_range(node);
    let value_start = range.start() + arkts_lsp::text::TextPosition::from(1);
    let finding = OverlayFinding {
        rule_id: rule.id,
        family: SemanticFamily::Sdk,
        role: ConfigRole::ProjectBuildProfile,
        field: rule.field,
        path: rule
            .field
            .path
            .iter()
            .map(|segment| (*segment).to_string())
            .collect(),
        origin: rule.origin,
        outcome: OverlayOutcome::Sdk(SdkOutcome::Unknown {
            reason: String::new(),
        }),
        provenances: Vec::new(),
        range,
        counterpart: None,
    };
    let mut context = SdkContextFacts::new(
        SdkComponent::Hms,
        SdkApiLevel(42),
        arkts_lsp::config_lang::schema::overlay::SdkFactProvenance {
            file: "fixture".to_string(),
            method: "fixture".to_string(),
            version: "fixture".to_string(),
            sha256: "0".repeat(64),
        },
    );
    context.insert_matrix(
        "fixture.versions",
        SdkFactSet::new(
            ["42"],
            arkts_lsp::config_lang::schema::overlay::SdkFactProvenance {
                file: "fixture".to_string(),
                method: "fixture".to_string(),
                version: "fixture".to_string(),
                sha256: "0".repeat(64),
            },
        ),
    );
    let mut sdk = FrozenSdkFacts::new();
    sdk.insert("build-profile", context);
    let candidates = completion_for_rule(&rule, &finding, value_start, "41", value_start, &sdk)
        .expect("the row is published");
    assert_eq!(candidates.values[0].0, "42");
    let applied = apply_range(text, candidates.replace, &candidates.values[0].0);
    assert_eq!(applied, r#"{ "compileSdkVersion": "42" }"#);
}

#[test]
fn the_static_schema_rules_are_projected_into_diagnostics() {
    // No default product, and an OpenHarmony product without compileSdkVersion:
    // two vendor validator branches and the default-product rule all fire.
    let build = r#"{
      "app": {
        "products": [
          { "name": "default", "compatibleSdkVersion": "5.0.0(12)", "runtimeOS": "OpenHarmony" },
          { "name": "other", "runtimeOS": "OpenHarmony" }
        ]
      }
    }"#;
    let first = host(io_with(PACKAGE_TEXT, build));
    let snapshot = first.snapshot();
    let report =
        config::config_pull_diagnostics(&snapshot, &config_uri(BUILD_PROFILE)).expect("a report");
    let batches: Vec<&lsp_types::Diagnostic> = report
        .items
        .iter()
        .filter(|item| overlay_codes(std::slice::from_ref(item)) == ["config-standard-schema-rule"])
        .collect();
    // Only the `default` target product is judged by the compile-SDK rules;
    // the second product is outside their domain.
    assert_eq!(batches.len(), 2, "{:?}", report.items);
    for rule in [
        "openharmony-requires-compile-sdk",
        "openharmony-requires-compile-sdk-field",
    ] {
        assert!(
            batches.iter().any(|item| item.message.contains(rule)),
            "{rule}: {:?}",
            batches
        );
    }
    assert!(
        batches
            .iter()
            .all(|item| item.severity == Some(lsp_types::DiagnosticSeverity::ERROR)),
        "a vendor rule is an error"
    );

    // The same registry path carries the form-config rule on its verified role.
    let mut host = host(io_with_package(PACKAGE_TEXT));
    host.open_document(Document::new(
        config_uri(FORM_CONFIG),
        1,
        r#"{ "forms": [ { "name": "Card", "updateEnabled": true } ] }"#,
    ));
    let report = config::config_pull_diagnostics(&host.snapshot(), &config_uri(FORM_CONFIG))
        .expect("a report");
    assert!(
        report.items.iter().any(|item| {
            overlay_codes(std::slice::from_ref(item)) == ["config-standard-schema-rule"]
                && item.message.contains("update-enabled-fields")
        }),
        "{:?}",
        report.items
    );
}

const THRESHOLD_BUILD: &str = r#"{
  "app": {
    "products": [
      {
        "name": "default",
        "compatibleSdkVersion": "7",
        "runtimeOS": "HarmonyOS",
        "bundleType": "app"
      }
    ]
  }
}"#;

fn threshold_report(module_profile: Option<&str>, compatible: &str) -> Vec<lsp_types::Diagnostic> {
    threshold_report_with(module_profile, compatible, "app")
}

fn threshold_report_with(
    module_profile: Option<&str>,
    compatible: &str,
    bundle_type: &str,
) -> Vec<lsp_types::Diagnostic> {
    let build = THRESHOLD_BUILD
        .replace(
            "\"compatibleSdkVersion\": \"7\"",
            &format!("\"compatibleSdkVersion\": \"{compatible}\""),
        )
        .replace(
            "\"bundleType\": \"app\"",
            &format!("\"bundleType\": \"{bundle_type}\""),
        );
    let host = threshold_host(io_with_module_profile(PACKAGE_TEXT, &build, module_profile));
    let report = config::config_pull_diagnostics(&host.snapshot(), &config_uri(BUILD_PROFILE))
        .expect("a report");
    report
        .items
        .into_iter()
        .filter(|item| overlay_codes(std::slice::from_ref(item)) == ["config-sdk-rule"])
        .collect()
}

#[test]
fn the_fa_and_stage_minimums_are_conditional_on_the_module_api_type() {
    // FA: 7 is below the published FA minimum 8, and Stage does not apply.
    let diagnostics = threshold_report(Some(r#"{ "apiType": "faMode" }"#), "7");
    assert!(
        diagnostics
            .iter()
            .any(|item| item.message.contains("fa-compatible-sdk-minimum/1")),
        "{diagnostics:?}"
    );
    assert!(
        !diagnostics
            .iter()
            .any(|item| item.message.contains("stage-compatible-sdk-minimum/1")),
        "{diagnostics:?}"
    );
    // At the threshold the FA rule is satisfied; 8 is still below the Stage
    // minimum 9, so a Stage project reports only the Stage branch.
    let fa_at_minimum = threshold_report(Some(r#"{ "apiType": "faMode" }"#), "8");
    assert!(
        !fa_at_minimum
            .iter()
            .any(|item| item.message.contains("fa-compatible-sdk-minimum/1")),
        "{fa_at_minimum:?}"
    );
    let stage_below = threshold_report(Some(r#"{ "apiType": "stageMode" }"#), "8");
    assert!(
        stage_below
            .iter()
            .any(|item| item.message.contains("stage-compatible-sdk-minimum/1")),
        "{stage_below:?}"
    );
    assert!(
        !stage_below
            .iter()
            .any(|item| item.message.contains("fa-compatible-sdk-minimum/1")),
        "{stage_below:?}"
    );
    // A project with no module build profile has no apiType fact: neither branch
    // may produce a diagnostic.
    let unknown = threshold_report(None, "7");
    assert!(
        !unknown.iter().any(|item| {
            item.message.contains("fa-compatible-sdk-minimum/1")
                || item.message.contains("stage-compatible-sdk-minimum/1")
        }),
        "{unknown:?}"
    );
}

#[test]
fn the_compatible_minimum_reads_the_bundle_type_branch() {
    // The atomic-service branch publishes 11, so 10 is below it.
    let atomic =
        threshold_report_with(Some(r#"{ "apiType": "stageMode" }"#), "10", "atomicService");
    assert!(
        atomic
            .iter()
            .any(|item| item.message.contains("compatible-sdk-version-minimum/1")),
        "{atomic:?}"
    );
    // The ordinary application branch publishes 10, so the same value passes.
    let ordinary = threshold_report_with(Some(r#"{ "apiType": "stageMode" }"#), "10", "app");
    assert!(
        !ordinary
            .iter()
            .any(|item| item.message.contains("compatible-sdk-version-minimum/1")),
        "{ordinary:?}"
    );
}

#[test]
fn the_atomic_service_branch_falls_back_to_the_app_manifest_and_its_unsaved_text() {
    let no_product_bundle = THRESHOLD_BUILD
        .replace(",\n        \"bundleType\": \"app\"", "")
        .replace(
            "\"compatibleSdkVersion\": \"7\"",
            "\"compatibleSdkVersion\": \"10\"",
        );
    let mut host = threshold_host(io_with_module_profile(
        PACKAGE_TEXT,
        &no_product_bundle,
        Some(r#"{ "apiType": "stageMode" }"#),
    ));
    // The app manifest alone declares the atomic service.
    host.open_document(Document::new(
        config_uri(APP),
        2,
        r#"{ "app": { "icon": "$media:icon", "label": "$string:name", "bundleType": "atomicService" } }"#,
    ));
    let report = config::config_pull_diagnostics(&host.snapshot(), &config_uri(BUILD_PROFILE))
        .expect("a report");
    assert!(
        report
            .items
            .iter()
            .any(|item| item.message.contains("compatible-sdk-version-minimum/1")),
        "{:?}",
        report.items
    );

    // With no bundle type anywhere, the vendor default is `app`, so 10 passes.
    let host = threshold_host(io_with_module_profile(
        PACKAGE_TEXT,
        &no_product_bundle,
        Some(r#"{ "apiType": "stageMode" }"#),
    ));
    let report = config::config_pull_diagnostics(&host.snapshot(), &config_uri(BUILD_PROFILE))
        .expect("a report");
    assert!(
        !report
            .items
            .iter()
            .any(|item| item.message.contains("compatible-sdk-version-minimum/1")),
        "{:?}",
        report.items
    );
}

#[test]
fn an_unreadable_compatible_version_is_unknown_not_a_violation() {
    let diagnostics = threshold_report(Some(r#"{ "apiType": "stageMode" }"#), "not-a-version");
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}

fn apply_range(text: &str, range: arkts_lsp::text::TextRange, new_text: &str) -> String {
    let start = usize::from(range.start());
    let end = usize::from(range.end());
    format!("{}{}{}", &text[..start], new_text, &text[end..])
}

/// A whole-collection rule reaches diagnostics and hover through the same
/// finding list the other families use.
#[test]
fn collection_rules_are_projected_into_diagnostics_and_hover() {
    let module_text = r#"{
      "module": {
        "name": "entry",
        "deviceTypes": ["phone", "lite Wearable"]
      }
    }"#;
    // The vendor applies `isDefaultCheck` to a form configuration's `forms[]`
    // (`ModuleModelImpl.getFormJsonObjByTargetName`), so the default-card rule
    // is projected from that document, not from the module manifest.
    let form_text = r#"{
      "forms": [ { "isDefault": true }, { "isDefault": true } ]
    }"#;
    let host = matrix_host(io_with_files(
        PACKAGE_TEXT,
        BUILD_PROFILE_TEXT,
        module_text,
        &[(FORM_CONFIG, form_text)],
    ));
    let snapshot = host.snapshot();
    let uri = config_uri(MODULE_MANIFEST);
    let report = config::config_pull_diagnostics(&snapshot, &uri).expect("a report");
    let collection: Vec<&lsp_types::Diagnostic> = report
        .items
        .iter()
        .filter(|item| overlay_codes(std::slice::from_ref(item)) == ["config-collection-rule"])
        .collect();
    assert!(
        collection
            .iter()
            .any(|item| item.message.contains("device-types-no-rich-lite-mix/1")),
        "{:?}",
        report.items
    );
    assert!(
        !collection
            .iter()
            .any(|item| item.message.contains("single-default-card/1")),
        "a module manifest has no forms collection: {:?}",
        report.items
    );
    assert!(
        collection
            .iter()
            .all(|item| item.severity == Some(lsp_types::DiagnosticSeverity::ERROR)),
        "a vendor rule is an error"
    );

    let form_uri = config_uri(FORM_CONFIG);
    let form_report = config::config_pull_diagnostics(&snapshot, &form_uri).expect("a report");
    let defaults: Vec<&lsp_types::Diagnostic> = form_report
        .items
        .iter()
        .filter(|item| item.message.contains("single-default-card/1"))
        .collect();
    assert_eq!(
        defaults.len(),
        2,
        "one diagnostic per default form: {:?}",
        form_report.items
    );
    let is_default = form_text.find("true").expect("the isDefault value");
    let hover = config::config_hover(&snapshot, &form_uri, at(form_text, is_default + 1))
        .expect("the isDefault value hovers");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("markdown hover");
    };
    assert!(
        markup.value.contains("single-default-card/1"),
        "{}",
        markup.value
    );
    assert!(markup.value.contains("violated"), "{}", markup.value);
}

/// A path-boundary rule's violation is a real diagnostic, and an `Unknown`
/// target is silent.
#[test]
fn path_rules_are_projected_into_diagnostics() {
    let module_text = r#"{
      "module": { "name": "entry", "appStartup": "$profile:missing" }
    }"#;
    let host = matrix_host(io_with_manifest(
        PACKAGE_TEXT,
        BUILD_PROFILE_TEXT,
        module_text,
    ));
    let snapshot = host.snapshot();
    let report =
        config::config_pull_diagnostics(&snapshot, &config_uri(MODULE_MANIFEST)).expect("a report");
    let path: Vec<&lsp_types::Diagnostic> = report
        .items
        .iter()
        .filter(|item| overlay_codes(std::slice::from_ref(item)) == ["config-path-rule"])
        .collect();
    assert_eq!(path.len(), 1, "{:?}", report.items);
    assert!(
        path[0].message.contains("startup-profile-file-exists/1"),
        "{}",
        path[0].message
    );
    assert_eq!(
        path[0].severity,
        Some(lsp_types::DiagnosticSeverity::ERROR),
        "a vendor rule is an error"
    );

    // A malformed profile name is NotApplicable (the Schema owns the spelling),
    // and neither `NotApplicable` nor `Unknown` becomes a diagnostic.
    let unknown_module = r#"{
      "module": { "name": "entry", "appStartup": "$profile:bad name" }
    }"#;
    let host = matrix_host(io_with_manifest(
        PACKAGE_TEXT,
        BUILD_PROFILE_TEXT,
        unknown_module,
    ));
    let snapshot = host.snapshot();
    let report =
        config::config_pull_diagnostics(&snapshot, &config_uri(MODULE_MANIFEST)).expect("a report");
    assert!(
        report
            .items
            .iter()
            .all(|item| overlay_codes(std::slice::from_ref(item)) != ["config-path-rule"]),
        "an unprovable target is not a violation: {:?}",
        report.items
    );
}

/// The ability resource-kind convention offers its kind in the `$kind:`
/// segment even though the rule moved from `SDK_RULES` to the collection family.
#[test]
fn ability_resource_kind_completion_uses_the_collection_rule() {
    let module_text = r#"{
      "module": {
        "name": "entry",
        "abilities": [{ "name": "a", "startWindowIcon": "$string:icon" }]
      }
    }"#;
    let host = matrix_host(io_with_manifest(
        PACKAGE_TEXT,
        BUILD_PROFILE_TEXT,
        module_text,
    ));
    let snapshot = host.snapshot();
    let uri = config_uri(MODULE_MANIFEST);
    let value = module_text.find("$string:icon").expect("the icon value");
    let completion = config::config_completion(&snapshot, &uri, at(module_text, value + 2))
        .expect("completion answers");
    let labels: Vec<&str> = completion
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert_eq!(
        labels,
        ["media"],
        "the collection rule owns the kind segment: {:?}",
        completion.items
    );
}

/// The startup profile document is claimed through the module's **declared**
/// target resource directories even when they are outside the default roots,
/// and a `./` spelling still matches the normalized input path.
#[test]
fn the_startup_profile_document_is_claimed_over_declared_resource_dirs() {
    const STARTUP_PROFILE: &str = "/c/project/entry/custom_res/base/profile/startup.json";
    const CUSTOM_MODULE_BUILD_PROFILE: &str = r#"{
      "targets": [ { "name": "default", "resource": { "directories": [".\\custom_res"] } } ]
    }"#;
    let module_text = r#"{
      "module": { "name": "entry", "appStartup": "$profile:startup" }
    }"#;
    let mut host = matrix_host(io_build(
        PACKAGE_TEXT,
        BUILD_PROFILE_TEXT,
        module_text,
        Some(CUSTOM_MODULE_BUILD_PROFILE),
        &[
            ("/c/project/entry/custom_res/", ""),
            ("/c/project/entry/custom_res/base/", ""),
            ("/c/project/entry/custom_res/base/profile/", ""),
            (STARTUP_PROFILE, r#"{"configEntry": "/abs/task.ets"}"#),
        ],
    ));
    // The user opens the declared profile document: the loader does not scan
    // an arbitrary custom resource directory, and the overlay is exactly the
    // state an editor query answers from.
    host.open_document(Document::new(
        config_uri(STARTUP_PROFILE),
        1,
        r#"{"configEntry": "/abs/task.ets"}"#,
    ));
    let snapshot = host.snapshot();
    let report =
        config::config_pull_diagnostics(&snapshot, &config_uri(STARTUP_PROFILE)).expect("a report");
    assert!(
        report
            .items
            .iter()
            .any(|item| item.message.contains("startup-src-entry-absolute/1")
                && overlay_codes(std::slice::from_ref(item)) == ["config-path-rule"]),
        "the custom-directory profile document must be claimed and checked: {:?}",
        report.items
    );
}
