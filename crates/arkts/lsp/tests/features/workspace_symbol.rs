// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! `workspace/symbol` and `workspaceSymbol/resolve` over the compact declaration
//! catalog.
//!
//! # Coverage
//!
//! * success — empty/prefix/fuzzy queries across modules, a dependency package,
//!   an SDK declaration, a re-export barrel and a two-module workspace;
//! * boundary — same-name declarations, a cyclic barrel, a 4,096+ file project
//!   whose answer is bounded and a container query;
//! * failure — an incomplete project table, a truncated declaration budget and
//!   a cancelled index build are explicit errors, never a short complete list;
//! * resolve — the URI-only initial symbol becomes a full location, while
//!   malformed, stale and deleted declarations are returned unchanged;
//! * cleanup — removal/reload removes the symbol and repeated asks reuse one
//!   catalog generation (the bounded resolve path).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::analysis::{
    CatalogAccess, CatalogSource, CatalogUnready, DEFAULT_SYMBOL_LIMIT, SymbolIndexLimits,
    SymbolScopeSet,
};
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::check::CancelToken;
use arkts_lsp::features::workspace_symbol::{
    resolve_workspace_symbol, workspace_symbol_answer_from_catalog,
    workspace_symbol_answer_prepared_with, workspace_symbols, workspace_symbols_from_catalog,
};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use lsp_types::{OneOf, WorkspaceSymbol};
use serde_json::{Value, json};

const ROOT: &str = "/ss/project";
const ENTRY_ETS: &str = "/ss/project/entry/src/main/ets";
const FEATURE_ETS: &str = "/ss/project/feature/src/main/ets";
const MAIN: &str = "/ss/project/entry/src/main/ets/main.ets";
const LIB: &str = "/ss/project/entry/src/main/ets/lib.ets";
const BARREL: &str = "/ss/project/entry/src/main/ets/barrel.ets";
const CYCLE_A: &str = "/ss/project/entry/src/main/ets/cycle_a.ets";
const CYCLE_B: &str = "/ss/project/entry/src/main/ets/cycle_b.ets";
const WIDGET: &str = "/ss/project/feature/src/main/ets/widget.ets";
const DEPENDENCY: &str = "/ss/project/entry/oh_modules/demo/Index.ets";
const SDK_FILE: &str = "/ss/sdk/openharmony/ets/api/@ohos.demo.d.ts";

const MAIN_TEXT: &str = "\
export class User {
  name: string = '';
  method(local: number): number { return local; }
}
export function helper(): number { return 1; }
export const TOTAL = 1;
";
const LIB_TEXT: &str = "export class User { other: number = 0 }\n";
const BARREL_TEXT: &str = "export { User as Renamed } from './main';\n";
const CYCLE_A_TEXT: &str = "export * from './cycle_b';\nexport class Cycled {}\n";
const CYCLE_B_TEXT: &str = "export * from './cycle_a';\n";
const WIDGET_TEXT: &str = "export class Widget {}\n";
const DEPENDENCY_TEXT: &str = "export declare class DependencyWidget {}\n";
const SDK_TEXT: &str = "export declare class SdkWidget {}\n";

fn module(name: &str, dir: &str) -> ModuleModel {
    ModuleModel {
        name: name.to_string(),
        root: Path::new(ROOT).join(dir),
        source_root: Path::new(ROOT).join(dir).join("src/main/ets"),
        language: LanguageKind::ArkTs,
        dependencies: BTreeMap::new(),
        oh_modules_roots: Vec::new(),
        sdk: None,
    }
}

fn project(modules: Vec<ModuleModel>) -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules,
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "workspace-symbol".to_string(),
    })
}

fn fixture() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, MAIN_TEXT)
        .add_file(LIB, LIB_TEXT)
        .add_file(BARREL, BARREL_TEXT)
        .add_file(CYCLE_A, CYCLE_A_TEXT)
        .add_file(CYCLE_B, CYCLE_B_TEXT)
        .add_file(WIDGET, WIDGET_TEXT);
    io
}

fn host_over(io: &Arc<MemLoaderIo>, project: Arc<ProjectModel>, sdk: SdkModel) -> AnalysisHost {
    AnalysisHost::with_loader_io(project, Arc::new(sdk), io.clone())
}

fn preloaded(io: &Arc<MemLoaderIo>, sdk: SdkModel) -> AnalysisHost {
    let mut host = host_over(
        io,
        project(vec![module("entry", "entry"), module("feature", "feature")]),
        sdk,
    );
    let load = host.preload_project();
    assert!(load.report.failures.is_empty(), "{:?}", load.report);
    assert!(!load.report.truncated, "{:?}", load.report);
    assert!(
        host.project_inputs_complete(),
        "{:?}",
        host.input_completeness()
    );
    host
}

fn names(symbols: &[WorkspaceSymbol]) -> Vec<&str> {
    symbols.iter().map(|symbol| symbol.name.as_str()).collect()
}

fn location(symbol: &WorkspaceSymbol) -> &OneOf<lsp_types::Location, lsp_types::WorkspaceLocation> {
    &symbol.location
}

fn data(symbol: &WorkspaceSymbol) -> &Value {
    symbol.data.as_ref().expect("workspace symbol data")
}

/// The same-file declarations and the file text are the fixture's, so a test can
/// assert a range without copying the project.
fn symbol_range(symbol: &WorkspaceSymbol) -> lsp_types::Range {
    match location(symbol) {
        OneOf::Left(location) => location.range,
        OneOf::Right(_) => panic!("expected a full location, got a lazy URI"),
    }
}

#[test]
fn search_covers_modules_dependencies_sdk_and_reexports_with_stable_order() {
    let io = fixture();
    io.add_file(DEPENDENCY, DEPENDENCY_TEXT)
        .add_file(SDK_FILE, SDK_TEXT);
    let sdk = SdkModel::load(io.as_ref(), PathBuf::from("/ss/sdk"));
    assert!(sdk.is_available(), "{:?}", sdk.incomplete_roots());
    let host = preloaded(&io, sdk);
    let snapshot = host.snapshot();

    let all = workspace_symbols(&snapshot, "", false).expect("complete catalog");
    let all_names = names(&all);
    assert!(all_names.contains(&"User"), "{all_names:?}");
    assert!(all_names.contains(&"Widget"), "{all_names:?}");
    assert!(all_names.contains(&"DependencyWidget"), "{all_names:?}");
    assert!(all_names.contains(&"SdkWidget"), "{all_names:?}");
    assert!(
        !all_names.contains(&"Renamed"),
        "a re-export declares nothing"
    );
    assert!(
        !all_names.contains(&"local"),
        "locals are not workspace symbols"
    );

    // The scope order is project source, then dependency, then SDK.
    let widgets = workspace_symbols(&snapshot, "Widget", false).expect("complete catalog");
    assert_eq!(
        names(&widgets),
        vec!["Widget", "DependencyWidget", "SdkWidget"],
        "{widgets:#?}"
    );

    // Same names stay distinct declarations, and the catalog does not pick one.
    // The container query also lists `User`'s members, so select the classes.
    let users: Vec<_> = workspace_symbols(&snapshot, "User", false)
        .expect("complete catalog")
        .into_iter()
        .filter(|symbol| symbol.name == "User")
        .collect();
    assert_eq!(users.len(), 2);
    assert_ne!(
        symbol_range(&users[0]),
        symbol_range(&users[1]),
        "same-name declarations keep their own file/range"
    );

    // A container query lists members and only members.
    let members = workspace_symbols(&snapshot, "User.na", false).expect("complete catalog");
    assert_eq!(names(&members), vec!["name"]);
    assert_eq!(members[0].container_name.as_deref(), Some("User"));

    // Prefix beats fuzzy, and the ranking is deterministic across calls.
    let first = workspace_symbols(&snapshot, "Us", false).expect("complete catalog");
    let second = workspace_symbols(&snapshot, "Us", false).expect("complete catalog");
    assert_eq!(
        first
            .iter()
            .map(|s| (s.name.clone(), s.kind))
            .collect::<Vec<_>>(),
        second
            .iter()
            .map(|s| (s.name.clone(), s.kind))
            .collect::<Vec<_>>()
    );
}

#[test]
fn empty_query_and_two_module_workspace_are_stable_and_cycle_safe() {
    let io = fixture();
    let host = preloaded(&io, SdkModel::empty());
    let snapshot = host.snapshot();

    let all = workspace_symbols(&snapshot, "", false).expect("complete catalog");
    assert!(
        names(&all).contains(&"Widget"),
        "the second source root is searched"
    );
    assert!(
        names(&all).contains(&"Cycled"),
        "a cyclic barrel does not stop the walk"
    );

    // The catalog is one generation: a second ask reads the same answer and
    // does not rebuild the table.
    let builds = snapshot.symbol_catalog_builds();
    let first = snapshot.symbol_catalog();
    let second = snapshot.symbol_catalog();
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(
        snapshot.symbol_catalog_builds(),
        builds,
        "a second ask reuses the one catalog generation"
    );

    // Resolve is a read of that same generation: repeating it neither grows a
    // resolve cache nor rebuilds the catalog.
    let symbol = workspace_symbols(&snapshot, "User", true)
        .expect("complete catalog")
        .remove(0);
    for _ in 0..32 {
        let _ = resolve_workspace_symbol(&snapshot, symbol.clone());
    }
    assert_eq!(
        snapshot.symbol_catalog_builds(),
        builds,
        "repeated resolve reuses the one catalog generation"
    );
}

#[test]
fn lazy_initial_symbol_resolves_to_a_full_location_and_detail() {
    let io = fixture();
    let host = preloaded(&io, SdkModel::empty());
    let snapshot = host.snapshot();

    let mut symbols = workspace_symbols(&snapshot, "User", true).expect("complete catalog");
    let initial = symbols.remove(0);
    assert!(
        matches!(location(&initial), OneOf::Right(_)),
        "a resolve-capable client gets a URI-only initial symbol"
    );
    assert_eq!(initial.container_name, None);
    assert_eq!(data(&initial)["v"], json!(1));
    assert_eq!(data(&initial)["revision"], json!(snapshot.revision));

    let resolved = resolve_workspace_symbol(&snapshot, initial.clone());
    let full = symbol_range(&resolved);
    assert_eq!(resolved.name, "User");
    assert_eq!(full.start.line, 0);
    assert_eq!(full.start.character, 0);
    assert_eq!(
        resolved.data, initial.data,
        "resolve preserves the envelope"
    );
}

#[test]
fn malformed_stale_and_deleted_data_is_returned_unchanged() {
    let io = fixture();
    let host = preloaded(&io, SdkModel::empty());
    let snapshot = host.snapshot();
    let initial = workspace_symbols(&snapshot, "User", true)
        .expect("complete catalog")
        .remove(0);

    // Malformed and future-version envelopes are safe no-ops.
    let mut malformed = initial.clone();
    malformed.data = Some(json!({"v": 99, "revision": snapshot.revision}));
    assert_eq!(
        resolve_workspace_symbol(&snapshot, malformed.clone()).location,
        initial.location
    );

    // A different revision never re-points an old envelope.
    let mut stale = initial.clone();
    stale.data = Some({
        let mut data = data(&initial).clone();
        data["revision"] = json!(snapshot.revision + 1);
        data
    });
    assert_eq!(
        resolve_workspace_symbol(&snapshot, stale.clone()).location,
        initial.location
    );

    // A deleted declaration no longer resolves; the stale symbol keeps its data.
    let later_io = Arc::new(MemLoaderIo::new());
    later_io.add_file(MAIN, "export class SomeoneElse {}\n");
    let mut later = host_over(
        &later_io,
        project(vec![module("entry", "entry")]),
        SdkModel::empty(),
    );
    let load = later.preload_project();
    assert!(load.report.failures.is_empty(), "{:?}", load.report);
    let after = later.snapshot();
    let unchanged = resolve_workspace_symbol(&after, initial.clone());
    assert_eq!(unchanged.location, initial.location);
    assert_eq!(unchanged.data, initial.data);
}

#[test]
fn an_incomplete_project_or_budget_is_an_explicit_refusal_not_a_short_list() {
    // An incomplete project file table.
    let io = fixture();
    let mut limited = host_over(
        &io,
        project(vec![module("entry", "entry"), module("feature", "feature")]),
        SdkModel::empty(),
    )
    .with_load_budget(LoadBudget {
        max_files: 1,
        ..LoadBudget::default()
    });
    let load = limited.preload_project();
    assert!(load.report.truncated || !limited.project_inputs_complete());
    let error = workspace_symbols(&limited.snapshot(), "User", false)
        .expect_err("an incomplete project cannot answer");
    assert!(error.message.contains("refused"), "{}", error.message);
    assert!(
        error.message.contains("reloadProject") || error.message.contains("budget"),
        "{}",
        error.message
    );

    // A truncated declaration budget on an otherwise complete project.
    let host = preloaded(&fixture(), SdkModel::empty());
    let snapshot = host.snapshot();
    let scopes = SymbolScopeSet {
        project: true,
        dependency: true,
        sdk: false,
    };
    let truncated = snapshot.symbol_catalog_with(
        scopes,
        SymbolIndexLimits {
            max_files: 1,
            ..SymbolIndexLimits::default()
        },
        None,
    );
    assert!(!truncated.complete());
    let error = workspace_symbols_from_catalog(&snapshot, &truncated, "User", false)
        .expect_err("a truncated catalog cannot answer");
    assert!(error.message.contains("refused"), "{}", error.message);
    assert!(error.message.contains("budget"), "{}", error.message);

    // The symbol budget is a gap too, not an empty complete catalog.
    let truncated_symbols = snapshot.symbol_catalog_with(
        scopes,
        SymbolIndexLimits {
            max_files: usize::MAX,
            max_symbols: 1,
        },
        None,
    );
    assert!(truncated_symbols.truncated);
    assert!(!truncated_symbols.complete());
    let error = workspace_symbols_from_catalog(&snapshot, &truncated_symbols, "User", false)
        .expect_err("a symbol-budget catalog cannot answer");
    assert!(error.message.contains("budget"), "{}", error.message);

    // An unreadable dependency directory is a gap, never an empty package.
    let io = fixture();
    io.add_file(DEPENDENCY, DEPENDENCY_TEXT)
        .fail("/ss/project/entry/oh_modules/demo", "permission denied");
    let mut host = host_over(
        &io,
        project(vec![module("entry", "entry")]),
        SdkModel::empty(),
    );
    let load = host.preload_project();
    assert!(load.report.failures.is_empty(), "{:?}", load.report);
    let dependency_snapshot = host.snapshot();
    let dependency_catalog = dependency_snapshot.symbol_catalog();
    assert!(!dependency_catalog.complete());
    let error =
        workspace_symbols_from_catalog(&dependency_snapshot, &dependency_catalog, "User", false)
            .expect_err("an unreadable dependency tree cannot answer");
    assert!(error.message.contains("refused"), "{}", error.message);

    // An available project with no SDK must not silently claim the SDK was
    // searched: asking for that scope is an explicit gap.
    let sdk_scopes = SymbolScopeSet {
        sdk: true,
        ..scopes
    };
    let missing_sdk = snapshot.symbol_catalog_with(sdk_scopes, SymbolIndexLimits::default(), None);
    assert!(!missing_sdk.complete());
    assert!(
        missing_sdk
            .gaps
            .iter()
            .any(|gap| gap.code == "sdk-not-loaded"),
        "{:?}",
        missing_sdk.gaps
    );
    let error = workspace_symbols_from_catalog(&snapshot, &missing_sdk, "User", false)
        .expect_err("an unsearched SDK scope cannot answer");
    assert!(error.message.contains("refused"), "{}", error.message);
}

#[test]
fn a_complete_catalog_with_an_unprojectable_entry_is_refused_not_shortened() {
    let host = preloaded(&fixture(), SdkModel::empty());
    let snapshot = host.snapshot();
    let catalog = snapshot.symbol_catalog();
    assert!(catalog.complete());

    // A malformed URI in a complete catalog is a protocol projection failure.
    let mut broken_uri = (*catalog).clone();
    for file in &mut broken_uri.files {
        file.uri = "not a URI".to_string();
    }
    let error = workspace_symbols_from_catalog(&snapshot, &broken_uri, "", false)
        .expect_err("an unprojectable URI must refuse the answer");
    assert!(error.message.contains("refused"), "{}", error.message);

    // A file that the frozen snapshot cannot parse is the same refusal: the
    // catalog is complete, so one missing location must not shorten the list.
    let mut missing_parse = (*catalog).clone();
    for file in &mut missing_parse.files {
        file.path = PathBuf::from("/ss/project/missing.ets");
    }
    let error = workspace_symbols_from_catalog(&snapshot, &missing_parse, "", false)
        .expect_err("an unparseable declaring file must refuse the answer");
    assert!(error.message.contains("refused"), "{}", error.message);
}

#[test]
fn a_cancelled_index_build_is_a_refusal_and_is_not_cached() {
    let host = preloaded(&fixture(), SdkModel::empty());
    let cancelled = CancelToken::new();
    cancelled.cancel();
    let snapshot = host.snapshot().with_cancellation(cancelled);
    let catalog = snapshot.symbol_catalog();
    assert_eq!(
        catalog.stop,
        Some(arkts_lsp::analysis::SymbolIndexStop::Cancelled)
    );
    assert!(!catalog.complete());
    let error = workspace_symbols_from_catalog(&snapshot, &catalog, "User", false)
        .expect_err("a cancelled build cannot answer");
    assert!(error.message.contains("cancelled"), "{}", error.message);

    let fresh = host.snapshot().symbol_catalog();
    assert!(fresh.complete());
}

#[test]
fn a_4096_file_project_is_bounded_by_the_product_limit_not_by_completeness() {
    let io = Arc::new(MemLoaderIo::new());
    for index in 0..4_100 {
        io.add_file(
            format!("{ENTRY_ETS}/f{index:04}.ets"),
            format!("export class Widget{index:04} {{}}\n"),
        );
    }
    let mut host = preloaded(&io, SdkModel::empty());
    let snapshot = host.snapshot();
    let catalog = snapshot.symbol_catalog();
    assert!(catalog.complete(), "{:?}", catalog.gaps);
    assert!(catalog.entries.len() > 4_096, "{}", catalog.entries.len());

    let symbols = workspace_symbols(&snapshot, "Widget", false).expect("complete catalog");
    assert_eq!(
        symbols.len(),
        DEFAULT_SYMBOL_LIMIT,
        "the product limit bounds the ranked list; it is not a completeness claim"
    );
    assert_eq!(
        symbols.first().map(|symbol| symbol.name.as_str()),
        Some("Widget0000")
    );
    assert_eq!(
        symbols.last().map(|symbol| symbol.name.as_str()),
        Some("Widget0255")
    );

    // The same scale incrementally: editing one file rebuilds that file's row
    // and reuses the other 4,099, while the bounded answer stays bounded.
    let edited = format!("{ENTRY_ETS}/f0000.ets");
    host.open(Document::from_path(
        path_to_uri(Path::new(&edited)),
        Path::new(&edited),
        1,
        "export class WidgetRenamed {}\n",
    ));
    let snapshot = host.snapshot();
    let incremental = snapshot.symbol_catalog();
    assert!(incremental.complete(), "{:?}", incremental.gaps);
    assert_eq!(incremental.files_built, 1, "one edited file is rebuilt");
    assert_eq!(
        incremental.files_reused,
        catalog.files.len() - 1,
        "every unchanged file reuses its row"
    );
    assert_eq!(incremental.cache_files, catalog.files.len());
    let renamed = workspace_symbols(&snapshot, "WidgetRenamed", false).expect("complete catalog");
    assert_eq!(names(&renamed), vec!["WidgetRenamed"]);
    let old = workspace_symbols(&snapshot, "Widget0000", false).expect("complete catalog");
    assert!(old.is_empty(), "the replaced declaration is gone: {old:#?}");
}

#[test]
fn a_reload_removes_a_deleted_symbol_and_keeps_the_catalog_generation_bounded() {
    let io = fixture();
    let host = preloaded(&io, SdkModel::empty());
    let before = workspace_symbols(&host.snapshot(), "Widget", false).expect("complete catalog");
    assert_eq!(names(&before), vec!["Widget"]);

    // Delete the declaring file and rebuild from the same provider.
    assert!(io.remove(WIDGET));
    let mut reloaded = preloaded(&io, SdkModel::empty());
    let after = workspace_symbols(&reloaded.snapshot(), "Widget", false).expect("complete catalog");
    assert!(after.is_empty(), "{after:#?}");

    // Re-open the file under a new name: the old symbol stays gone.
    io.add_file(
        format!("{FEATURE_ETS}/renamed.ets"),
        "export class RenamedThing {}\n",
    );
    let _ = reloaded.preload_project();
    let renamed =
        workspace_symbols(&reloaded.snapshot(), "RenamedThing", false).expect("complete catalog");
    assert_eq!(names(&renamed), vec!["RenamedThing"]);
    let old = workspace_symbols(&reloaded.snapshot(), "Widget", false).expect("complete catalog");
    assert!(
        old.is_empty(),
        "the old declaration did not survive the reload: {old:#?}"
    );

    // Rename in place: the same path now declares a different name, and the
    // next generation must expose only the new symbol.
    io.add_file(WIDGET, "export class RenamedInPlace {}\n");
    let mut renamed_in_place = preloaded(&io, SdkModel::empty());
    let _ = renamed_in_place.preload_project();
    let snapshot = renamed_in_place.snapshot();
    let new_symbols =
        workspace_symbols(&snapshot, "RenamedInPlace", false).expect("complete catalog");
    assert_eq!(names(&new_symbols), vec!["RenamedInPlace"]);
    let old = workspace_symbols(&snapshot, "Widget", false).expect("complete catalog");
    assert!(
        old.is_empty(),
        "the renamed declaration must not survive under its old name: {old:#?}"
    );
}

#[test]
fn an_overlay_close_invalidates_the_catalog_and_removes_its_symbol() {
    let io = fixture();
    let mut host = preloaded(&io, SdkModel::empty());
    let overlay = format!("{ENTRY_ETS}/overlay.ets");
    host.open(Document::from_path(
        path_to_uri(Path::new(&overlay)),
        Path::new(&overlay),
        1,
        "export class OverlayOnly {}\n",
    ));
    let before =
        workspace_symbols(&host.snapshot(), "OverlayOnly", false).expect("complete catalog");
    assert_eq!(names(&before), vec!["OverlayOnly"]);

    host.close(&path_to_uri(Path::new(&overlay)));
    let after =
        workspace_symbols(&host.snapshot(), "OverlayOnly", false).expect("complete catalog");
    assert!(after.is_empty(), "{after:#?}");
}

/// The protocol cancellation path over a large enough project that the
/// catalog build is still running when `$/cancelRequest` arrives.
#[test]
fn the_protocol_cancels_a_workspace_symbol_request() {
    use arkts_lsp_test_support::protocol::{
        await_preload, cancel_request, initialize_request, initialized, receive_response, request,
        shutdown_session, spawn_server,
    };
    use lsp_types::WorkspaceSymbolParams;

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("project");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lsp/n6-import/project");
    arkts_lsp_test_support::fixtures::copy_dir(&source, &root);
    let pages = root.join("entry/src/main/ets/pages");
    for index in 0..4_100 {
        std::fs::write(
            pages.join(format!("f{index:04}.ets")),
            format!("export class CancelledWidget{index:04} {{}}\n"),
        )
        .expect("write the large project file");
    }
    let config = arkts_lsp::ServerConfig::new(
        root.clone(),
        temp.path().join("sdk"),
        temp.path().join("cache"),
    );
    let (connection, handle) = spawn_server(config);
    connection
        .sender
        .send(initialize_request(&root))
        .expect("initialize");
    let _: lsp_types::InitializeResult = serde_json::from_value(
        receive_response(&connection, 1)
            .response_result
            .expect("initialize result"),
    )
    .expect("result");
    connection.sender.send(initialized()).expect("initialized");
    let _ = await_preload(&connection);

    connection
        .sender
        .send(request(
            7,
            "workspace/symbol",
            WorkspaceSymbolParams {
                query: "CancelledWidget".to_string(),
                ..WorkspaceSymbolParams::default()
            },
        ))
        .expect("workspace/symbol");
    connection
        .sender
        .send(cancel_request(7))
        .expect("$/cancelRequest");
    let response = receive_response(&connection, 7);
    let error = response
        .response_result
        .expect_err("a cancelled workspace symbol request is refused");
    assert_eq!(
        error.code,
        lsp_server::ErrorCode::RequestCanceled as i32,
        "{error:?}"
    );
    shutdown_session(&connection);
    handle
        .join()
        .expect("server thread")
        .expect("server result");
}

/// The protocol round trip: `workspace/symbol` advertises itself, a
/// resolve-capable client gets a lazy symbol, and `workspaceSymbol/resolve`
/// fills the range over the real dispatcher.
#[test]
fn the_protocol_round_trip_serves_lazy_and_resolved_symbols() {
    use arkts_lsp_test_support::protocol::{
        await_preload, initialize_request_with_capabilities, initialized, receive_response,
        request, shutdown_session, spawn_server,
    };
    use lsp_types::{
        ClientCapabilities, WorkspaceClientCapabilities, WorkspaceSymbolClientCapabilities,
        WorkspaceSymbolParams, WorkspaceSymbolResolveSupportCapability,
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("project");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lsp/n6-import/project");
    arkts_lsp_test_support::fixtures::copy_dir(&source, &root);
    let config = arkts_lsp::ServerConfig::new(
        root.clone(),
        temp.path().join("sdk"),
        temp.path().join("cache"),
    );
    let (connection, handle) = spawn_server(config);
    let capabilities = ClientCapabilities {
        workspace: Some(WorkspaceClientCapabilities {
            symbol: Some(WorkspaceSymbolClientCapabilities {
                resolve_support: Some(WorkspaceSymbolResolveSupportCapability {
                    properties: vec!["location.range".to_string()],
                }),
                ..WorkspaceSymbolClientCapabilities::default()
            }),
            ..WorkspaceClientCapabilities::default()
        }),
        ..ClientCapabilities::default()
    };
    connection
        .sender
        .send(initialize_request_with_capabilities(&root, capabilities))
        .expect("initialize");
    let init: lsp_types::InitializeResult = serde_json::from_value(
        receive_response(&connection, 1)
            .response_result
            .expect("initialize result"),
    )
    .expect("result");
    assert_eq!(
        init.capabilities.workspace_symbol_provider,
        Some(OneOf::Right(lsp_types::WorkspaceSymbolOptions {
            work_done_progress_options: lsp_types::WorkDoneProgressOptions {
                work_done_progress: Some(true),
            },
            resolve_provider: Some(true),
        }))
    );
    connection.sender.send(initialized()).expect("initialized");
    let _ = await_preload(&connection);

    connection
        .sender
        .send(request(
            3,
            "workspace/symbol",
            WorkspaceSymbolParams {
                query: "anchor".to_string(),
                ..WorkspaceSymbolParams::default()
            },
        ))
        .expect("workspace/symbol");
    let result: Option<lsp_types::WorkspaceSymbolResponse> = serde_json::from_value(
        receive_response(&connection, 3)
            .response_result
            .expect("result"),
    )
    .expect("result");
    let Some(lsp_types::WorkspaceSymbolResponse::Nested(symbols)) = result else {
        panic!("nested workspace symbols expected");
    };
    let initial = symbols
        .into_iter()
        .find(|symbol| symbol.name == "anchor")
        .expect("the fixture's anchor is a declaration");
    assert!(matches!(initial.location, OneOf::Right(_)));

    connection
        .sender
        .send(request(4, "workspaceSymbol/resolve", initial.clone()))
        .expect("workspaceSymbol/resolve");
    let resolved: WorkspaceSymbol = serde_json::from_value(
        receive_response(&connection, 4)
            .response_result
            .expect("result"),
    )
    .expect("result");
    match resolved.location {
        OneOf::Left(location) => {
            assert_eq!(location.range.start.line, 0, "{location:?}");
            assert_eq!(location.range.start.character, 13, "{location:?}");
        }
        OneOf::Right(location) => panic!("resolve must fill the range: {location:?}"),
    }
    assert_eq!(resolved.container_name, None);

    // A stale envelope from another revision is a safe no-op: the protocol
    // answer keeps the URI-only location and never invents a range.
    let mut stale = initial.clone();
    let mut stale_data = stale.data.take().expect("initial data");
    stale_data["revision"] =
        serde_json::json!(stale_data["revision"].as_u64().expect("revision") + 1);
    stale.data = Some(stale_data.clone());
    connection
        .sender
        .send(request(6, "workspaceSymbol/resolve", stale.clone()))
        .expect("stale workspaceSymbol/resolve");
    let unchanged: WorkspaceSymbol = serde_json::from_value(
        receive_response(&connection, 6)
            .response_result
            .expect("result"),
    )
    .expect("result");
    assert_eq!(unchanged.location, initial.location);
    assert_eq!(unchanged.data, Some(stale_data));

    // The client's work-done and partial-result tokens are honoured: the
    // bounded list travels as partial chunks and the final result is null.
    let mut params = WorkspaceSymbolParams {
        query: "helper".to_string(),
        ..WorkspaceSymbolParams::default()
    };
    params.work_done_progress_params.work_done_token =
        Some(lsp_types::NumberOrString::String("wd".to_string()));
    params.partial_result_params.partial_result_token =
        Some(lsp_types::NumberOrString::String("partial".to_string()));
    connection
        .sender
        .send(request(5, "workspace/symbol", params))
        .expect("workspace/symbol with progress tokens");
    let mut saw_begin = false;
    let mut saw_chunk = false;
    let mut saw_end = false;
    let final_result = loop {
        match connection.receiver.recv().expect("server message") {
            lsp_server::Message::Notification(notification) => {
                if notification.method != "$/progress" {
                    continue;
                }
                let token = &notification.params["token"];
                let value = &notification.params["value"];
                if token == &json!("wd") && value["kind"] == json!("begin") {
                    saw_begin = true;
                }
                if token == &json!("wd") && value["kind"] == json!("end") {
                    saw_end = true;
                }
                if token == &json!("partial") && value.is_array() {
                    saw_chunk = true;
                }
            }
            lsp_server::Message::Response(response)
                if response.id == lsp_server::RequestId::from(5) =>
            {
                break response.response_result.expect("result");
            }
            _ => {}
        }
    };
    assert!(
        saw_begin && saw_end && saw_chunk,
        "progress streams: {saw_begin}/{saw_chunk}/{saw_end}"
    );
    assert_eq!(final_result, Value::Null);
    shutdown_session(&connection);
    handle
        .join()
        .expect("server thread")
        .expect("server result");
}

// ------------------------------------------- file-level incremental catalog

/// A stable projection of one catalog: everything a `workspace/symbol` answer
/// can observe about a declaration, plus the file row it points at.
type SymbolProjection = (
    String,
    Option<String>,
    arkts_lsp::analysis::SymbolKind,
    PathBuf,
    String,
    (u32, u32),
    (u32, u32),
);

fn catalog_projection(catalog: &arkts_lsp::analysis::SymbolCatalog) -> Vec<SymbolProjection> {
    catalog
        .entries
        .iter()
        .map(|entry| {
            let file = catalog.file_of(entry);
            (
                entry.name.clone(),
                entry.container.clone(),
                entry.kind,
                file.path.clone(),
                file.uri.clone(),
                (
                    u32::from(entry.selection.start()),
                    u32::from(entry.selection.end()),
                ),
                (
                    u32::from(entry.declaration.start()),
                    u32::from(entry.declaration.end()),
                ),
            )
        })
        .collect()
}

fn assert_catalogs_equivalent(
    incremental: &arkts_lsp::analysis::SymbolCatalog,
    full: &arkts_lsp::analysis::SymbolCatalog,
) {
    assert_eq!(
        incremental.files.len(),
        full.files.len(),
        "incremental and full builds must cover the same files"
    );
    assert_eq!(
        catalog_projection(incremental),
        catalog_projection(full),
        "the incremental projection must equal the cold projection"
    );
    assert_eq!(incremental.gaps, full.gaps);
    assert_eq!(incremental.truncated, full.truncated);
    assert_eq!(incremental.stop, full.stop);
    assert_eq!(incremental.scopes, full.scopes);
    assert_eq!(
        incremental
            .files
            .iter()
            .map(|file| (file.path.clone(), file.content_version.clone()))
            .collect::<Vec<_>>(),
        full.files
            .iter()
            .map(|file| (file.path.clone(), file.content_version.clone()))
            .collect::<Vec<_>>()
    );
}

#[test]
fn an_incremental_edit_reuses_unchanged_files_and_equals_a_full_build() {
    let io = fixture();
    let mut host = preloaded(&io, SdkModel::empty());
    let before = host.snapshot().symbol_catalog();
    assert!(before.complete(), "{:?}", before.gaps);
    let files = before.files.len();

    // Edit one declared file in place. The other module's files do not move.
    let edited = format!("{MAIN_TEXT}export class IncrementalOnly {{}}\n");
    host.open(Document::from_path(
        path_to_uri(Path::new(MAIN)),
        Path::new(MAIN),
        1,
        edited.clone(),
    ));
    let snapshot = host.snapshot();
    let incremental = snapshot.symbol_catalog();
    assert!(
        incremental.complete(),
        "the edited project is still complete: {:?}",
        incremental.gaps
    );
    assert_eq!(
        incremental.files_built, 1,
        "only the edited file's rows are rebuilt"
    );
    assert_eq!(
        incremental.files_reused,
        files - 1,
        "every unchanged file's rows are reused"
    );
    assert_eq!(incremental.cache_files, files);
    assert_eq!(
        incremental.files_reused + incremental.files_built,
        files,
        "every current file is accounted for exactly once"
    );

    // The answer reflects the edit and the old declaration is still present.
    let added = workspace_symbols(&snapshot, "IncrementalOnly", false).expect("complete catalog");
    assert_eq!(names(&added), vec!["IncrementalOnly"]);
    let user = workspace_symbols(&snapshot, "User", false).expect("complete catalog");
    assert!(!user.is_empty(), "unchanged files still answer");

    // The cold oracle: a fresh host over the same final text.
    let full_io = Arc::new(MemLoaderIo::new());
    full_io
        .add_file(MAIN, edited)
        .add_file(LIB, LIB_TEXT)
        .add_file(BARREL, BARREL_TEXT)
        .add_file(CYCLE_A, CYCLE_A_TEXT)
        .add_file(CYCLE_B, CYCLE_B_TEXT)
        .add_file(WIDGET, WIDGET_TEXT);
    let full_host = preloaded(&full_io, SdkModel::empty());
    let full = full_host.snapshot().symbol_catalog();
    assert!(full.complete(), "{:?}", full.gaps);
    assert_catalogs_equivalent(&incremental, &full);

    // The same is true of the shared declaration index the catalog projects.
    let scopes = SymbolScopeSet {
        project: true,
        dependency: true,
        sdk: false,
    };
    let incremental_index = snapshot.symbol_index(scopes);
    let full_index = full_host.snapshot().symbol_index(scopes);
    assert_eq!(incremental_index.entries, full_index.entries);
    assert_eq!(incremental_index.files, full_index.files);
    assert_eq!(incremental_index.corpus_digest, full_index.corpus_digest);
}

#[test]
fn an_incremental_rename_removes_the_old_symbol_and_keeps_one_rebuilt_file() {
    let io = fixture();
    let mut host = preloaded(&io, SdkModel::empty());
    let before = host.snapshot().symbol_catalog();
    assert!(before.complete(), "{:?}", before.gaps);

    host.open(Document::from_path(
        path_to_uri(Path::new(WIDGET)),
        Path::new(WIDGET),
        1,
        "export class RenamedInPlace {}\n",
    ));
    let snapshot = host.snapshot();
    let catalog = snapshot.symbol_catalog();
    assert!(catalog.complete(), "{:?}", catalog.gaps);
    assert_eq!(catalog.files_built, 1);
    assert_eq!(catalog.files_reused, before.files.len() - 1);

    let renamed = workspace_symbols(&snapshot, "RenamedInPlace", false).expect("complete catalog");
    assert_eq!(names(&renamed), vec!["RenamedInPlace"]);
    let old = workspace_symbols(&snapshot, "Widget", false).expect("complete catalog");
    assert!(
        old.is_empty(),
        "the renamed declaration must not survive: {old:#?}"
    );

    // Resolve data from the old generation is stale: it keeps its URI-only
    // location instead of being pointed at the new declaration.
    let old_symbol = workspace_symbols(&before_host_snapshot(), "Widget", true)
        .expect("complete catalog")
        .remove(0);
    let unchanged = resolve_workspace_symbol(&snapshot, old_symbol.clone());
    assert_eq!(unchanged.location, old_symbol.location);
    assert_eq!(unchanged.data, old_symbol.data);
}

/// A snapshot of a fresh host over the unedited fixture, used to prove an old
/// `data` envelope does not resolve against the edited generation.
fn before_host_snapshot() -> arkts_lsp::analysis::AnalysisSnapshot {
    let source = fixture();
    let host = preloaded(&source, SdkModel::empty());
    host.snapshot()
}

#[test]
fn a_declaration_budget_change_cannot_reuse_rows_built_under_another_budget() {
    let io = fixture();
    let host = preloaded(&io, SdkModel::empty());
    let snapshot = host.snapshot();
    let complete = snapshot.symbol_catalog();
    assert!(complete.complete(), "{:?}", complete.gaps);

    let scopes = SymbolScopeSet {
        project: true,
        dependency: true,
        sdk: false,
    };
    let truncated = snapshot.symbol_catalog_with(
        scopes,
        SymbolIndexLimits {
            max_files: usize::MAX,
            max_symbols: 1,
        },
        None,
    );
    assert!(!truncated.complete(), "a symbol budget is a gap");
    assert_eq!(
        truncated.files_reused, 0,
        "rows built under another declaration budget are not reusable"
    );
    assert_eq!(truncated.files_built, truncated.files.len());
    assert!(
        truncated
            .gaps
            .iter()
            .any(|gap| gap.code == "index-budget-symbols"),
        "{:?}",
        truncated.gaps
    );

    // The default shape is still complete after the narrow one.
    let recovered = snapshot.symbol_catalog();
    assert!(recovered.complete(), "{:?}", recovered.gaps);
}

#[test]
fn a_shared_budget_shift_reprojects_the_later_file() {
    let io = Arc::new(MemLoaderIo::new());
    let first = format!("{ENTRY_ETS}/budget_a.ets");
    let second = format!("{ENTRY_ETS}/budget_b.ets");
    io.add_file(
        &first,
        "export class BudgetA1 {}\nexport class BudgetA2 {}\n",
    )
    .add_file(
        &second,
        "export class BudgetB1 {}\nexport class BudgetB2 {}\n",
    );
    let mut host = preloaded(&io, SdkModel::empty());
    let scopes = SymbolScopeSet {
        project: true,
        dependency: false,
        sdk: false,
    };
    let limits = SymbolIndexLimits {
        max_files: usize::MAX,
        max_symbols: 3,
    };
    let before = host.snapshot().symbol_catalog_with(scopes, limits, None);
    assert!(!before.complete(), "the budget cut is a gap");
    assert_eq!(
        before
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        vec!["BudgetA1", "BudgetA2", "BudgetB1"],
        "the shared budget spends two rows in the first file and one in the second"
    );

    // Shrink the first file. The second file's slice is unchanged, but the
    // shared budget now lets two of its rows through; its catalog group must be
    // re-projected even though the index reused that file's rows.
    host.open(Document::from_path(
        path_to_uri(Path::new(&first)),
        Path::new(&first),
        1,
        "export class BudgetA1 {}\n",
    ));
    let snapshot = host.snapshot();
    let after = snapshot.symbol_catalog_with(scopes, limits, None);
    assert_eq!(
        after
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        vec!["BudgetA1", "BudgetB1", "BudgetB2"],
        "the later file contributes its newly available rows"
    );
    assert!(
        after.files_reused + after.files_built == after.files.len(),
        "the group accounting is exact"
    );

    // The cold oracle over the same final text and budget.
    let full_io = Arc::new(MemLoaderIo::new());
    full_io
        .add_file(&first, "export class BudgetA1 {}\n")
        .add_file(
            &second,
            "export class BudgetB1 {}\nexport class BudgetB2 {}\n",
        );
    let full_host = preloaded(&full_io, SdkModel::empty());
    let full = full_host
        .snapshot()
        .symbol_catalog_with(scopes, limits, None);
    assert_eq!(catalog_projection(&after), catalog_projection(&full));
}

#[test]
fn a_stopped_incremental_build_never_replaces_the_previous_generation() {
    let io = fixture();
    let mut host = preloaded(&io, SdkModel::empty());
    let before = host.snapshot().symbol_catalog();
    assert!(before.complete(), "{:?}", before.gaps);

    host.open(Document::from_path(
        path_to_uri(Path::new(MAIN)),
        Path::new(MAIN),
        1,
        format!("{MAIN_TEXT}export class AfterStop {{}}\n"),
    ));

    let cancelled = CancelToken::new();
    cancelled.cancel();
    let stopped_snapshot = host.snapshot().with_cancellation(cancelled);
    let stopped = stopped_snapshot.symbol_catalog();
    assert_eq!(
        stopped.stop,
        Some(arkts_lsp::analysis::SymbolIndexStop::Cancelled)
    );
    assert!(!stopped.complete());

    // The stopped generation was not installed: a fresh snapshot rebuilds from
    // the previous complete generation and still sees every unchanged file.
    let recovered = host.snapshot().symbol_catalog();
    assert!(recovered.complete(), "{:?}", recovered.gaps);
    assert_eq!(recovered.files_built, 1);
    assert_eq!(recovered.files_reused, before.files.len() - 1);
    let added = workspace_symbols(&host.snapshot(), "AfterStop", false).expect("complete catalog");
    assert_eq!(names(&added), vec!["AfterStop"]);

    // A deadline stop is the same non-install rule.
    let scopes = SymbolScopeSet {
        project: true,
        dependency: true,
        sdk: false,
    };
    let timed = host.snapshot().symbol_catalog_with(
        scopes,
        SymbolIndexLimits {
            max_files: SymbolIndexLimits::default().max_files + 1,
            ..SymbolIndexLimits::default()
        },
        Some(std::time::Instant::now()),
    );
    assert_eq!(
        timed.stop,
        Some(arkts_lsp::analysis::SymbolIndexStop::Timeout)
    );
    assert!(!timed.complete());
    let fresh = host.snapshot().symbol_catalog();
    assert!(fresh.complete(), "{:?}", fresh.gaps);
}

#[test]
fn a_warm_incremental_catalog_query_adds_no_provider_io_and_stays_bounded() {
    let io = fixture();
    let mut host = preloaded(&io, SdkModel::empty());
    let uri = path_to_uri(Path::new(MAIN));
    let target = Path::new(MAIN);

    for round in 0..12 {
        host.open(Document::from_path(
            uri.clone(),
            target,
            1,
            format!("{MAIN_TEXT}// incremental round {round}\n"),
        ));
        let snapshot = host.snapshot();
        let reads = snapshot.provider_reads();
        let catalog = snapshot.symbol_catalog();
        assert_eq!(
            snapshot.provider_reads(),
            reads,
            "round {round}: the catalog answer must read no provider IO"
        );
        assert!(catalog.complete(), "round {round}: {:?}", catalog.gaps);
        assert_eq!(
            catalog.cache_files,
            catalog.files.len(),
            "round {round}: the retained row groups are bounded by the current files"
        );
        assert_eq!(
            catalog.files_reused + catalog.files_built,
            catalog.files.len(),
            "round {round}: every file row is reused or rebuilt exactly once"
        );
        host.close(&uri);
    }
}

/// The public-surface shard records exported names, their name ranges and
/// public member names — not non-exported module declarations and not a
/// declaration's full span. This test is the executable reason the catalog
/// projects the declaration index instead: both facts are workspace-symbol
/// answers the shard cannot supply.
#[test]
fn the_catalog_keeps_declarations_the_public_surface_shard_does_not_record() {
    let io = fixture();
    io.add_file(
        format!("{ENTRY_ETS}/hidden.ets"),
        "class Hidden { field: number = 1; }\nexport class Wide {\n  visible: number = 2;\n}\n",
    );
    let host = preloaded(&io, SdkModel::empty());
    let snapshot = host.snapshot();
    let catalog = snapshot.symbol_catalog();
    assert!(catalog.complete(), "{:?}", catalog.gaps);

    let hidden = catalog
        .entries
        .iter()
        .find(|entry| entry.name == "Hidden")
        .expect("a non-exported module declaration is a workspace symbol");
    assert_eq!(hidden.kind, arkts_lsp::analysis::SymbolKind::Class);

    let wide = catalog
        .entries
        .iter()
        .find(|entry| entry.name == "Wide")
        .expect("the exported declaration is present");
    assert!(
        u32::from(wide.declaration.end()) > u32::from(wide.selection.end()),
        "the catalog carries the full declaration span, not only the name token"
    );
    assert!(
        u32::from(hidden.declaration.end()) > u32::from(hidden.selection.end()),
        "the non-exported declaration also carries its full span"
    );

    let hidden_symbols = workspace_symbols(&snapshot, "Hidden", false).expect("complete catalog");
    assert!(
        names(&hidden_symbols).contains(&"Hidden"),
        "the non-exported class answers: {:?}",
        names(&hidden_symbols)
    );
    assert_eq!(
        symbol_range(&hidden_symbols[0]).start.line,
        0,
        "the location is the declaration's file range"
    );
}

/// The catalog is self-contained: it owns no snapshot, no `Document`, no CST
/// and no source text, so it answers after the host and snapshot are gone.
/// This is the cleanup half of "the snapshot query holds no syntax tree": the
/// compact rows are the only retained state.
#[test]
fn a_catalog_answers_after_the_snapshot_is_dropped() {
    let catalog = {
        let io = fixture();
        let host = preloaded(&io, SdkModel::empty());
        let snapshot = host.snapshot();
        let catalog = snapshot.symbol_catalog();
        assert!(catalog.complete(), "{:?}", catalog.gaps);
        catalog
    };
    let hits = catalog.search("User", 10);
    assert!(!hits.is_empty(), "the compact rows answer without a host");
    assert!(
        hits.iter()
            .all(|entry| catalog.file_of(entry).uri.starts_with("file:")),
        "each retained row still names its declaring file"
    );
    let entry = hits[0];
    assert!(
        u32::from(entry.declaration.end()) > u32::from(entry.selection.end()),
        "the retained declaration span is enough to resolve the location"
    );
}

#[test]
fn the_index_cell_does_not_retain_a_previous_generation() {
    let io = fixture();
    let mut host = preloaded(&io, SdkModel::empty());
    let scopes = SymbolScopeSet {
        project: true,
        dependency: true,
        sdk: false,
    };
    let first = host.snapshot().symbol_index(scopes);
    let first_weak = Arc::downgrade(&first);
    drop(first);

    host.open(Document::from_path(
        path_to_uri(Path::new(MAIN)),
        Path::new(MAIN),
        1,
        format!("{MAIN_TEXT}export class GenerationTwo {{}}\n"),
    ));
    let second = host.snapshot().symbol_index(scopes);
    assert!(
        first_weak.upgrade().is_none(),
        "the previous index generation is still strongly referenced"
    );
    let second_weak = Arc::downgrade(&second);
    drop(second);

    host.close(&path_to_uri(Path::new(MAIN)));
    let _third = host.snapshot().symbol_index(scopes);
    assert!(
        second_weak.upgrade().is_none(),
        "closing the overlay retained the second generation"
    );
}

/// A non-resolve client receives a full `Location` for every symbol. The
/// projection must come from the retained UTF-16 range, not from a fresh parse:
/// a dependency or SDK declaration has no frozen project input, so a
/// `parse_file` here would read the provider on every request.
#[test]
fn a_non_resolve_query_on_a_fresh_snapshot_adds_no_provider_io() {
    let io = fixture();
    io.add_file(DEPENDENCY, DEPENDENCY_TEXT)
        .add_file(SDK_FILE, SDK_TEXT);
    let sdk = SdkModel::load(io.as_ref(), PathBuf::from("/ss/sdk"));
    assert!(sdk.is_available(), "{:?}", sdk.incomplete_roots());
    let host = preloaded(&io, sdk);

    // The first request builds the catalog on its own snapshot.
    let first = host.snapshot();
    let catalog = first.symbol_catalog();
    assert!(catalog.complete(), "{:?}", catalog.gaps);
    drop(first);

    // The next request takes a new snapshot with the same revision and the
    // held catalog. Its read memo is fresh, so a parse of an unpublished file
    // would be a provider read.
    let snapshot = host.snapshot();
    let before = snapshot.provider_reads();
    let symbols = workspace_symbols(&snapshot, "Widget", false).expect("complete catalog");
    let names: Vec<&str> = names(&symbols);
    assert_eq!(
        names,
        vec!["Widget", "DependencyWidget", "SdkWidget"],
        "{symbols:#?}"
    );
    assert_eq!(
        snapshot.provider_reads(),
        before,
        "the non-resolve location projection read the provider"
    );
}

/// The retained range is the protocol's UTF-16 coordinate, not the CLI's
/// Unicode-scalar column. A non-BMP prefix (one scalar, two UTF-16 units)
/// must shift the character by one.
#[test]
fn the_retained_protocol_range_counts_utf16_code_units() {
    let io = fixture();
    io.add_file(
        format!("{ENTRY_ETS}/wide.ets"),
        "const banner = \"😀\"; export class Wide {}\n",
    );
    let host = preloaded(&io, SdkModel::empty());
    let snapshot = host.snapshot();
    let catalog = snapshot.symbol_catalog();
    assert!(catalog.complete(), "{:?}", catalog.gaps);
    let entry = catalog
        .entries
        .iter()
        .find(|entry| entry.name == "Wide")
        .expect("Wide is indexed");
    let text = "const banner = \"😀\"; export class Wide {}\n";
    let byte_start = u32::from(entry.declaration.start()) as usize;
    let scalar_prefix = text[..byte_start].chars().count();
    let utf16_prefix = text[..byte_start].encode_utf16().count();
    assert_eq!(entry.declaration_utf16.start_line, 0);
    assert_eq!(
        entry.declaration_utf16.start_character as usize, utf16_prefix,
        "the retained column counts UTF-16 code units"
    );
    assert_ne!(
        utf16_prefix, scalar_prefix,
        "the emoji makes the UTF-16 column differ from the scalar column"
    );

    let symbols = workspace_symbols(&snapshot, "Wide", false).expect("complete catalog");
    let range = symbol_range(&symbols[0]);
    assert_eq!(range.start.line, entry.declaration_utf16.start_line);
    assert_eq!(
        range.start.character,
        entry.declaration_utf16.start_character
    );
}

// The background preparation: a prepared generation answers a
// request without building anything on the request, a missing preparation is an
// explicit refusal, a moved generation is projected by the request itself, and
// a generation switch needs its own preparation.

#[test]
fn the_background_preparation_answers_a_request_and_missing_preparation_is_explicit() {
    let io = fixture();
    let host = preloaded(&io, SdkModel::empty());
    let snapshot = host.snapshot();

    // Nothing prepared: the refusal is explicit and builds nothing. A protocol
    // request must never run a cold whole-project build on its worker.
    let error =
        workspace_symbol_answer_prepared_with(&snapshot, "", false, std::time::Duration::ZERO)
            .expect_err("no preparation has run");
    assert!(
        error.message.contains("no background preparation"),
        "{}",
        error.message
    );
    assert_eq!(
        snapshot.symbol_catalog_builds(),
        0,
        "the refusal built nothing"
    );

    let settled = Arc::new(AtomicU64::new(0));
    let ticket = snapshot
        .begin_symbol_catalog_prewarm(Arc::clone(&settled))
        .expect("the generation is not prepared yet");
    assert!(
        snapshot
            .begin_symbol_catalog_prewarm(Arc::clone(&settled))
            .is_none(),
        "one flight per generation"
    );
    // While the background build owns the flight, a short-budget request says so
    // rather than building a second catalog.
    let unready = workspace_symbol_answer_prepared_with(
        &snapshot,
        "",
        false,
        std::time::Duration::from_millis(5),
    )
    .expect_err("the preparation is still running");
    assert!(
        unready.message.contains("still running"),
        "{}",
        unready.message
    );
    assert_eq!(
        snapshot.symbol_catalog_builds(),
        0,
        "a waiter does not build"
    );

    let report = ticket.build(snapshot.clone());
    assert!(report.installed, "{report:?}");
    assert_eq!(report.revision, snapshot.revision);
    assert!(report.entries > 0 && report.files > 0, "{report:?}");
    assert!(settled.load(Ordering::Acquire) >= snapshot.revision);

    let answer =
        workspace_symbol_answer_prepared_with(&snapshot, "", false, std::time::Duration::ZERO)
            .expect("the prepared generation answers")
            .answer;
    assert!(answer.symbols.iter().any(|symbol| symbol.name == "Widget"));
    assert_eq!(
        snapshot.symbol_catalog_builds(),
        1,
        "the request read the prepared catalog instead of building"
    );
    match snapshot.symbol_catalog_for_request(std::time::Duration::ZERO) {
        CatalogAccess::Prepared {
            source,
            preparation,
            ..
        } => {
            assert_eq!(source, CatalogSource::Prewarmed);
            assert_eq!(
                preparation.map(|report| report.entries),
                Some(report.entries),
                "the request sees the preparation's own report"
            );
        }
        other => panic!("expected a prepared generation: {other:?}"),
    }
}

#[test]
fn a_request_joins_an_in_flight_preparation_instead_of_building_a_second_catalog() {
    let io = fixture();
    let host = preloaded(&io, SdkModel::empty());
    let snapshot = host.snapshot();
    let settled = Arc::new(AtomicU64::new(0));
    let ticket = snapshot
        .begin_symbol_catalog_prewarm(settled)
        .expect("the generation is not prepared yet");

    let waiter_snapshot = snapshot.clone();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || {
        started_tx.send(()).expect("signal the start");
        workspace_symbol_answer_prepared_with(
            &waiter_snapshot,
            "Widget",
            false,
            std::time::Duration::from_secs(10),
        )
    });
    started_rx.recv().expect("the waiter started");
    // Let the waiter reach its wait before the build finishes: the assertions do
    // not depend on this ordering (a waiter that starts late reads the installed
    // generation), so the test cannot flake if the machine is slow.
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert!(ticket.build(snapshot.clone()).installed);

    let answer = waiter
        .join()
        .expect("the waiter thread")
        .expect("the waiter joins the prepared generation")
        .answer;
    assert_eq!(names(&answer.symbols), vec!["Widget"]);
    assert_eq!(
        snapshot.symbol_catalog_builds(),
        1,
        "the waiter joined the flight instead of projecting a second catalog"
    );
}

#[test]
fn a_request_projects_a_generation_moved_after_the_preparation_instead_of_serving_it_stale() {
    let io = fixture();
    let mut host = preloaded(&io, SdkModel::empty());
    let prepared = host.snapshot();
    let settled = Arc::new(AtomicU64::new(0));
    let ticket = prepared
        .begin_symbol_catalog_prewarm(settled)
        .expect("the generation is not prepared yet");
    assert!(ticket.build(prepared.clone()).installed);
    assert_eq!(prepared.symbol_catalog_builds(), 1);

    // An edit moves the revision after the preparation.
    let path = format!("{ENTRY_ETS}/later.ets");
    host.open(Document::from_path(
        path_to_uri(Path::new(&path)),
        Path::new(&path),
        1,
        "export class AfterPreparation {}\n",
    ));
    let edited = host.snapshot();
    assert_ne!(edited.revision, prepared.revision);
    // The request itself projects the moved generation: the prepared catalog is
    // for the previous revision and must not answer this one.
    let access = edited.symbol_catalog_for_request(std::time::Duration::ZERO);
    let catalog = match &access {
        CatalogAccess::Prepared {
            catalog, source, ..
        } => {
            assert_eq!(*source, CatalogSource::Incremental);
            assert_eq!(catalog.revision, edited.revision);
            Arc::clone(catalog)
        }
        other => panic!("expected an incremental projection: {other:?}"),
    };
    let answer = workspace_symbol_answer_from_catalog(&edited, &catalog, "", false)
        .expect("the projected generation answers");
    assert!(
        answer
            .symbols
            .iter()
            .any(|symbol| symbol.name == "AfterPreparation"),
        "the edit is visible: {:#?}",
        names(&answer.symbols)
    );
    assert_eq!(
        edited.symbol_catalog_builds(),
        2,
        "the request projected the moved delta itself"
    );
}

#[test]
fn a_generation_switch_requires_its_own_preparation() {
    let first_io = fixture();
    first_io.add_file(
        format!("{ENTRY_ETS}/first.ets"),
        "export class FirstGeneration {}\n",
    );
    let first = preloaded(&first_io, SdkModel::empty());
    let snapshot = first.snapshot();
    let settled = Arc::new(AtomicU64::new(0));
    let ticket = snapshot
        .begin_symbol_catalog_prewarm(settled)
        .expect("the generation is not prepared yet");
    assert!(ticket.build(snapshot.clone()).installed);

    // A reloaded host is a new generation with its own cell: the previous
    // preparation cannot answer it, and the request says so explicitly.
    let second_io = fixture();
    second_io.add_file(
        format!("{ENTRY_ETS}/second.ets"),
        "export class SecondGeneration {}\n",
    );
    let second = preloaded(&second_io, SdkModel::empty());
    let switched = second.snapshot();
    let error =
        workspace_symbol_answer_prepared_with(&switched, "", false, std::time::Duration::ZERO)
            .expect_err("the new generation is not prepared");
    assert!(
        error.message.contains("no background preparation"),
        "{}",
        error.message
    );
    assert!(switched.symbol_catalog_if_ready().is_none());

    let settled = Arc::new(AtomicU64::new(0));
    let ticket = switched
        .begin_symbol_catalog_prewarm(settled)
        .expect("the new generation can be prepared");
    assert!(ticket.build(switched.clone()).installed);
    let answer =
        workspace_symbol_answer_prepared_with(&switched, "", false, std::time::Duration::ZERO)
            .expect("the new generation's preparation answers")
            .answer;
    assert!(
        answer
            .symbols
            .iter()
            .any(|symbol| symbol.name == "SecondGeneration")
    );
    assert!(
        !answer
            .symbols
            .iter()
            .any(|symbol| symbol.name == "FirstGeneration"),
        "the previous generation's catalog never answers the new one"
    );
}

#[test]
fn a_cancelled_wait_is_an_explicit_unready_and_keeps_no_catalog() {
    let io = fixture();
    let host = preloaded(&io, SdkModel::empty());
    let prepared = host.snapshot();
    let settled = Arc::new(AtomicU64::new(0));
    let _ticket = prepared
        .begin_symbol_catalog_prewarm(settled)
        .expect("the generation is not prepared yet");

    let cancelled = CancelToken::new();
    cancelled.cancel();
    let snapshot = host.snapshot().with_cancellation(cancelled);
    let error = workspace_symbol_answer_prepared_with(
        &snapshot,
        "",
        false,
        std::time::Duration::from_secs(10),
    )
    .expect_err("a cancelled wait is not an answer");
    assert!(error.message.contains("cancelled"), "{}", error.message);
    match snapshot.symbol_catalog_for_request(std::time::Duration::ZERO) {
        CatalogAccess::Unready {
            reason: CatalogUnready::Cancelled,
            ..
        } => {}
        other => panic!("expected a cancelled wait: {other:?}"),
    }
    assert_eq!(
        snapshot.symbol_catalog_builds(),
        0,
        "a cancelled wait never builds"
    );
}

#[test]
fn catalog_counters_distinguish_prepare_hits_incremental_projection_and_cleanup() {
    let io = fixture();
    let mut host = preloaded(&io, SdkModel::empty());
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.symbol_catalog_counters(),
        arkts_lsp::analysis::CatalogCounters::default()
    );

    let settled = Arc::new(AtomicU64::new(0));
    let ticket = snapshot
        .begin_symbol_catalog_prewarm(Arc::clone(&settled))
        .expect("an unprepared generation starts one preparation");
    let report = ticket.build(snapshot.clone());
    assert!(report.installed, "{report:?}");
    let prepared = snapshot.symbol_catalog_counters();
    assert_eq!(
        (prepared.builds, prepared.cache_hits),
        (1, 0),
        "the background preparation is a build, not a cache hit"
    );
    assert_eq!(prepared.files_scanned, report.files);
    assert!(prepared.resident_bytes > 0);

    for (hit, query) in ["", "User", "e"].into_iter().enumerate() {
        let answer = workspace_symbol_answer_prepared_with(
            &snapshot,
            query,
            false,
            std::time::Duration::ZERO,
        )
        .expect("the installed generation answers");
        assert_eq!(answer.source, CatalogSource::Prewarmed);
        assert!(!answer.answer.symbols.is_empty(), "query {query:?}");
        let counters = snapshot.symbol_catalog_counters();
        assert_eq!(counters.builds, 1, "query {query:?}");
        assert_eq!(counters.cache_hits, hit + 1, "query {query:?}");
        assert_eq!(counters.files_scanned, prepared.files_scanned);
        assert_eq!(counters.resident_bytes, prepared.resident_bytes);
    }

    let edited_path = format!("{ENTRY_ETS}/metrics_edit.ets");
    host.open(Document::from_path(
        path_to_uri(Path::new(&edited_path)),
        Path::new(&edited_path),
        1,
        "export class MetricsIncremental {}\n",
    ));
    let edited = host.snapshot();
    let before_projection = edited.symbol_catalog_counters();
    let prepared = match edited.symbol_catalog_for_request(std::time::Duration::ZERO) {
        arkts_lsp::analysis::CatalogAccess::Prepared {
            source, counters, ..
        } => {
            assert_eq!(source, CatalogSource::Incremental);
            counters
        }
        other => panic!("expected an incremental generation: {other:?}"),
    };
    assert_eq!(prepared.builds, 2);
    assert_eq!(
        prepared.cache_hits, before_projection.cache_hits,
        "projecting a moved generation is request work, not a cache hit"
    );
    assert!(
        prepared.files_scanned > before_projection.files_scanned,
        "{prepared:?}"
    );
    assert!(prepared.resident_bytes > 0);

    // Removing the last owner releases the catalog accounting state with the
    // cell; a fresh session starts from exact zeros rather than inherited data.
    drop(host);
    let clean_io = fixture();
    let clean = preloaded(&clean_io, SdkModel::empty());
    assert_eq!(
        clean.snapshot().symbol_catalog_counters(),
        arkts_lsp::analysis::CatalogCounters::default()
    );
}

#[test]
fn the_empty_query_answers_a_visible_bounded_prefix() {
    let io = Arc::new(MemLoaderIo::new());
    for index in 0..4_100 {
        io.add_file(
            format!("{ENTRY_ETS}/f{index:04}.ets"),
            format!("export class Widget{index:04} {{}}\n"),
        );
    }
    let host = preloaded(&io, SdkModel::empty());
    let snapshot = host.snapshot();
    let settled = Arc::new(AtomicU64::new(0));
    let ticket = snapshot
        .begin_symbol_catalog_prewarm(settled)
        .expect("the generation is not prepared yet");
    assert!(ticket.build(snapshot.clone()).installed);

    let answer =
        workspace_symbol_answer_prepared_with(&snapshot, "", false, std::time::Duration::ZERO)
            .expect("the prepared generation answers")
            .answer;
    assert_eq!(answer.symbols.len(), DEFAULT_SYMBOL_LIMIT);
    assert!(
        answer.matched > DEFAULT_SYMBOL_LIMIT,
        "the empty query matches the whole catalog: {}",
        answer.matched
    );
    assert!(answer.truncated());
    for symbol in &answer.symbols {
        assert_eq!(
            data(symbol)["bounded"],
            json!({"limit": DEFAULT_SYMBOL_LIMIT, "matched": answer.matched}),
            "every envelope reports the cut"
        );
    }

    // A narrow query fits the bound: no marker, and resolve still fills the full
    // location from the same prepared generation.
    let narrow = workspace_symbol_answer_prepared_with(
        &snapshot,
        "Widget0255",
        false,
        std::time::Duration::ZERO,
    )
    .expect("the prepared generation answers")
    .answer;
    assert_eq!(names(&narrow.symbols), vec!["Widget0255"]);
    assert!(!narrow.truncated());
    assert!(
        data(&narrow.symbols[0]).get("bounded").is_none(),
        "an answer that fits the bound has no cut to report"
    );
    let resolved = resolve_workspace_symbol(&snapshot, narrow.symbols[0].clone());
    assert!(
        matches!(location(&resolved), OneOf::Left(_)),
        "resolve fills the full location: {resolved:?}"
    );
}
