//! The bounded SDK ambient bootstrap over a representative multi-target page
//! shape.
//!
//! A sample project has three ArkUI pages with 67–69 distinct capitalized
//! identifiers and one page that needs 36 ambient declaration files. Bounds
//! below those measurements cut the pages, so a project whose file table was
//! complete reported `sdk_ambient_complete = false` and the unresolved-name
//! rule failed closed for every file in it.
//!
//! The fixture here is **hermetic and synthetic**: every declaration is
//! written by the test. No SDK file is vendored and no real installation is
//! required.
//!
//! Coverage:
//! * success — a page with 70 distinct capitalized identifiers (21 local names,
//!   48 ambient SDK names and one genuinely unresolved name) publishes exactly
//!   the 48 declaration files the SDK surface answers and keeps both
//!   completeness axes true;
//! * diagnostics — the same page's `MissingGlobal` produces TS 2304 once the
//!   SDK ambient axis is complete; the incomplete path below proves the rule
//!   is silent there, which is the fail-closed half of the contract;
//! * boundary — the name cap and the file cap each cut at their documented
//!   value and report the cut, never a silently short batch;
//! * recovery — an unreadable ambient declaration marks the load incomplete;
//!   replacing the SDK model after the input is readable restores completeness
//!   and the diagnostic, so no permanent degradation or false completion
//!   survives a reload.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::unresolved_names;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::diagnostics::document_diagnostics;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::bootstrap::{
    MAX_AMBIENT_NAMES, MAX_BOOTSTRAP_FILES, SdkBootstrapPlan, ambient_candidate_names,
};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::ParseConfig;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};

const ROOT: &str = "/real-shape/project";
const ETS: &str = "/real-shape/project/entry/src/main/ets";
const PAGE: &str = "/real-shape/project/entry/src/main/ets/pages/Index.ets";
const HELPER: &str = "/real-shape/project/entry/src/main/ets/pages/helper.ets";

const SDK_ROOT: &str = "/real-shape/sdk";
const SDK_SUBROOT: &str = "/real-shape/sdk/openharmony/ets";
const SDK_COMPONENT: &str = "/real-shape/sdk/openharmony/ets/component";
const GLOBAL_RESOURCE: &str = "/real-shape/sdk/openharmony/ets/api/global/resource.d.ts";
const GLOBAL_RESOURCE_TEXT: &str = "export interface Resource { id: number; type: number; }\n";

/// The 48 ambient names the sanitized page uses. They are the real components
/// and globals the measured pages refer to; the test writes every declaration
/// itself.
const AMBIENT_NAMES: &[&str] = &[
    "Text",
    "Column",
    "Button",
    "Image",
    "Swiper",
    "List",
    "ListItem",
    "Grid",
    "GridItem",
    "Row",
    "Stack",
    "Flex",
    "Span",
    "Divider",
    "Blank",
    "Scroll",
    "Rating",
    "Marquee",
    "NavDestination",
    "NavPathStack",
    "AppStorage",
    "UIContext",
    "CustomDialogController",
    "DialogAlignment",
    "Scroller",
    "Color",
    "FontWeight",
    "TextAlign",
    "Alignment",
    "FlexAlign",
    "ItemAlign",
    "HorizontalAlign",
    "VerticalAlign",
    "ImageFit",
    "TextOverflow",
    "Visibility",
    "Curve",
    "EdgeEffect",
    "BarState",
    "Axis",
    "DotIndicator",
    "GradientDirection",
    "HitTestMode",
    "ShadowStyle",
    "TouchType",
    "ButtonType",
    "CustomDialog",
    "Resource",
];

/// The 21 local capitalized identifiers that occupied the head of the real
/// page's scan (business constants, models and local components).
const LOCAL_NAMES: &[&str] = &[
    "LocalConstants",
    "LocalBreakpoint",
    "LocalOrder",
    "LocalSpec",
    "LocalProps",
    "LocalDataSource",
    "LocalCommodity",
    "LocalSpecification",
    "LocalStyles",
    "LocalGrid",
    "LocalFinish",
    "LocalDialog",
    "LocalEvaluate",
    "LocalBarData",
    "LocalCapsule",
    "LocalShare",
    "LocalDetail",
    "LocalSwiper",
    "LocalTitleBar",
    "LocalService",
    "LocalViewData",
];

fn declaration_file_for(name: &str) -> PathBuf {
    if name == "Resource" {
        return PathBuf::from(GLOBAL_RESOURCE);
    }
    PathBuf::from(format!(
        "{SDK_COMPONENT}/{}_declare.d.ts",
        name.to_lowercase()
    ))
}

fn declaration_text(name: &str) -> String {
    if name == "Resource" {
        return GLOBAL_RESOURCE_TEXT.to_string();
    }
    format!(
        "declare const {name}: {name}Interface;\n\
         declare interface {name}Interface {{\n  create(): {name}Attribute;\n}}\n\
         declare class {name}Attribute {{\n  width(value: number): {name}Attribute;\n}}\n"
    )
}

/// The sanitized business page: a module-shaped ArkUI page whose distinct
/// capitalized identifiers exceed the previous 64-name cap, one genuinely
/// unbound name, and a import that keeps the file module-shaped so the
/// unresolved-name rule's envelope is reachable.
fn page_text() -> String {
    let mut text = String::from("import { helper } from './helper';\n");
    for (index, name) in LOCAL_NAMES.iter().enumerate() {
        text.push_str(&format!("const {name} = {index};\n"));
    }
    for name in AMBIENT_NAMES {
        text.push_str(&format!("const use_{name} = {name};\n"));
    }
    text.push_str("const broken = MissingGlobal;\n");
    text
}

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(ROOT).join("entry"),
            source_root: PathBuf::from(ETS),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: vec![PathBuf::from(ROOT).join("oh_modules")],
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        issues: Vec::new(),
        config_digest: "ambient-real-shape".to_string(),
    })
}

fn fixture_io() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, page_text())
        .add_file(HELPER, "export const helper = 1;\n")
        .add_file(GLOBAL_RESOURCE, GLOBAL_RESOURCE_TEXT);
    for name in AMBIENT_NAMES {
        io.add_file(declaration_file_for(name), declaration_text(name));
    }
    io
}

fn sdk_for(io: &Arc<MemLoaderIo>) -> Arc<SdkModel> {
    Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)))
}

fn open_page(host: &mut AnalysisHost) {
    host.open(Document::from_path(
        path_to_uri(Path::new(PAGE)),
        Path::new(PAGE),
        1,
        page_text(),
    ));
}

/// The measured shape succeeds: all 70 candidates are considered, all 48
/// ambient declarations are published, and both completeness axes stay true.
#[test]
fn a_business_page_past_the_old_caps_publishes_every_ambient_declaration() {
    let io = fixture_io();
    let sdk = sdk_for(&io);
    assert_eq!(
        sdk.declaration_subroot(),
        Some(Path::new(SDK_SUBROOT)),
        "the fixture SDK resolves the documented subroot"
    );
    let candidates = ambient_candidate_names(&page_text(), ParseConfig::arkts());
    assert_eq!(
        candidates.len(),
        LOCAL_NAMES.len() + AMBIENT_NAMES.len() + 1,
        "the sanitized page is a synthetic shape above the measured 69-name maximum"
    );
    assert!(
        !candidates.is_truncated(),
        "the measured maximum is inside the name cap"
    );

    let plan = SdkBootstrapPlan::from_names(&sdk, candidates.names());
    assert_eq!(plan.len(), AMBIENT_NAMES.len(), "one file per ambient name");
    assert!(
        plan.is_complete(),
        "the whole measured plan is inside the file cap"
    );

    let mut host = AnalysisHost::with_loader_io(project(), sdk, io);
    open_page(&mut host);
    let load = host.preload_project();
    assert!(
        !load.report.ambient_incomplete,
        "the measured page shape must not cut the ambient batch: {:?}",
        load.report.ambient_unmatched
    );
    assert!(!load.report.truncated);
    assert!(load.report.failures.is_empty());
    assert_eq!(load.targets.len(), 2, "the page and its helper");
    assert!(
        host.project_inputs_complete(),
        "the project table is complete: {:?}",
        host.input_completeness()
    );
    assert!(
        host.sdk_ambient_complete(),
        "the SDK ambient axis is complete: {:?}",
        host.input_completeness()
    );
    for name in AMBIENT_NAMES {
        assert!(
            host.inputs().file(&declaration_file_for(name)).is_some(),
            "the declaration for {name} is a frozen input"
        );
    }
}

/// The diagnostics half: once the ambient axis is complete, a genuinely
/// unbound name in a module-shaped source is reported (TS 2304); the
/// incomplete session in the recovery test proves the same name stays silent
/// there, so the test pins the fail-closed direction too.
#[test]
fn a_complete_ambient_surface_lets_the_unresolved_name_rule_report() {
    let io = fixture_io();
    let sdk = sdk_for(&io);
    let mut host = AnalysisHost::with_loader_io(project(), sdk, io);
    open_page(&mut host);
    host.preload_project();
    let snapshot = host.snapshot();
    let file_id = snapshot
        .file_id(&path_to_uri(Path::new(PAGE)))
        .expect("the page is published");
    let reports = unresolved_names::diagnostics(&snapshot, file_id);
    assert!(
        reports
            .iter()
            .any(|report| report.message.contains("MissingGlobal")),
        "the unresolved name reports with a complete ambient surface: {reports:?}"
    );
    let (_, lsp) = document_diagnostics(&snapshot, &path_to_uri(Path::new(PAGE)), None);
    assert!(
        lsp.iter().any(|diagnostic| {
            matches!(
                diagnostic.code.as_ref(),
                Some(lsp_types::NumberOrString::Number(2304))
            )
        }),
        "the same report reaches the published diagnostic set: {lsp:?}"
    );
}

/// The name cap still holds: exactly the documented number of names is
/// considered, one more is cut, and the loader reports the cut.
#[test]
fn the_name_cap_boundary_is_visible_to_the_load_report() {
    let io = fixture_io();
    let mut exact = String::new();
    for index in 0..MAX_AMBIENT_NAMES {
        exact.push_str(&format!("const Name{index} = {index};\n"));
    }
    let exact = ambient_candidate_names(&exact, ParseConfig::arkts());
    assert_eq!(exact.len(), MAX_AMBIENT_NAMES);
    assert!(
        !exact.is_truncated(),
        "the documented boundary is inclusive"
    );

    let mut past = String::new();
    for index in 0..=MAX_AMBIENT_NAMES {
        past.push_str(&format!("const Name{index} = {index};\n"));
    }
    io.set_text(PAGE, &past);
    let mut host = AnalysisHost::with_loader_io(project(), sdk_for(&io), io);
    let load = host.preload_project();
    assert!(
        load.report.ambient_incomplete,
        "a name past the cap must report incompleteness"
    );
    assert!(!host.sdk_ambient_complete());
}

/// The file cap still holds: a plan that genuinely needs one more declaration
/// file than the cap reports the cut and makes the SDK axis incomplete.
#[test]
fn the_file_cap_boundary_is_visible_to_the_load_report() {
    let io = fixture_io();
    let mut page = String::new();
    for index in 0..=MAX_BOOTSTRAP_FILES {
        io.add_file(
            format!("{SDK_COMPONENT}/cap{index}.d.ts"),
            format!("declare const Cap{index}: number;\n"),
        );
        page.push_str(&format!("const cap{index} = Cap{index};\n"));
    }
    io.set_text(PAGE, &page);
    let sdk = sdk_for(&io);
    let names: Vec<String> = (0..=MAX_BOOTSTRAP_FILES)
        .map(|index| format!("Cap{index}"))
        .collect();
    let plan = SdkBootstrapPlan::from_names(&sdk, &names);
    assert_eq!(plan.len(), MAX_BOOTSTRAP_FILES);
    assert!(
        !plan.is_complete(),
        "a plan past the file cap must not claim completeness"
    );
    let mut host = AnalysisHost::with_loader_io(project(), sdk, io);
    let load = host.preload_project();
    assert!(load.report.ambient_incomplete);
    assert!(!host.sdk_ambient_complete());
}

/// Recovery: an unreadable declaration makes the load incomplete and keeps
/// the unresolved-name rule silent; replacing the SDK model once the input is
/// readable restores completeness and the report. A later snapshot never
/// keeps the old gap.
#[test]
fn reload_after_a_readable_declaration_restores_completeness_and_the_report() {
    let io = fixture_io();
    io.fail(declaration_file_for("Text"), "unreadable");
    let sdk = sdk_for(&io);
    assert!(!sdk.ambient_index().is_complete());
    let mut host = AnalysisHost::with_loader_io(project(), sdk, io.clone());
    open_page(&mut host);
    let first = host.preload_project();
    assert!(first.report.ambient_incomplete);
    assert!(!host.sdk_ambient_complete());
    let page_uri = path_to_uri(Path::new(PAGE));
    let silent = unresolved_names::diagnostics(
        &host.snapshot(),
        host.snapshot().file_id(&page_uri).expect("the page"),
    );
    assert!(
        silent.is_empty(),
        "the incomplete ambient surface fails closed: {silent:?}"
    );

    // The input is readable again; the next SDK model observes it. Reloading
    // replaces the model and the project together, so the old gap cannot
    // survive the snapshot.
    io.add_file(declaration_file_for("Text"), declaration_text("Text"));
    let fixed = sdk_for(&io);
    assert!(fixed.ambient_index().is_complete());
    let second = host
        .reload_project(project(), fixed)
        .expect("the reload publishes");
    assert!(
        !second.report.ambient_incomplete,
        "the reloaded model has no gap: {:?}",
        second.report.ambient_unmatched
    );
    assert!(
        host.sdk_ambient_complete(),
        "the host's ambient claim recovers with the model"
    );
    let reports = unresolved_names::diagnostics(
        &host.snapshot(),
        host.snapshot().file_id(&page_uri).expect("the page"),
    );
    assert!(
        reports
            .iter()
            .any(|report| report.message.contains("MissingGlobal")),
        "the restored surface lets the report through: {reports:?}"
    );
}
