//! Loader first slice: one VFS input table, one atomic transaction, one
//! `ParseConfig` for open and closed files, and no direct filesystem access
//! from a query.
//!
//! The fixtures are hermetic: a [`MemLoaderIo`] holds the "disk" and records
//! every read, so every assertion about which input a load or a query touched
//! is measured from the recording rather than assumed.
//!
//! Coverage per the repository test contract:
//! * success — a closed file reached through the seam, a definition query that
//!   resolves into it, and the transaction that published it;
//! * boundary — the same file parsed open and closed gets the same
//!   `ParseConfig` and the same diagnostics, including a source root whose ArkTS
//!   feature set differs from the language default, and a budget that bounds a
//!   pathological walk;
//! * failure — a missing, an unreadable and an unlistable input are reported,
//!   never panic, and do not stop the walk; a read failure keeps the last
//!   published input while a missing file withdraws it;
//! * cleanup — a published file that disappears is dropped by the next load,
//!   and the removal is an input rather than a repeated probe;
//! * precise invalidation — a body-only open-document edit, a changed import,
//!   a closed file's text changing between two loads, and a directory listing
//!   changing while its files stay each move only the inputs that changed;
//! * ownership — the deepest source root owns a closed file, and a reload that
//!   moves the file between roots moves its revision and its parse config;
//! * purity — preloaded queries perform zero provider reads, repeated queries
//!   on one snapshot are identical, and no module under `analysis/`,
//!   `resolution/`, `index/` or `base_db/` calls `std::fs` outside the seam.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::loader::{LoadBudget, LoadError, ProjectLoader};
use arkts_lsp::analysis::module_graph::ModuleGraph;
use arkts_lsp::base_db::{
    DirListing, InputTransaction, InputView, Inputs, LoadOp, MemLoaderIo, SourceRootConfig,
    SourceRootId,
};
use arkts_lsp::features::code_action::code_actions;
use arkts_lsp::features::completion::completion;
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::diagnostics::{internal_diagnostics, stages};
use arkts_lsp::features::highlight::document_highlight;
use arkts_lsp::features::hover::hover;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::rename;
use arkts_lsp::index::memory::DirCache;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::{LanguageMode, SyntaxFeature, parse_with_config};
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::answers::codes;
use arkts_lsp_test_support::protocol::path_uri as uri;
use arkts_lsp_test_support::snapshot::diagnostics_for_path;

// ---------------------------------------------------------------- fixture

const ROOT: &str = "/r1/project";
const ETS_ROOT: &str = "/r1/project/entry/src/main/ets";
const PAGE: &str = "/r1/project/entry/src/main/ets/page.ets";
const MAIN: &str = "/r1/project/entry/src/main/ets/main.ets";
const LIB: &str = "/r1/project/entry/src/main/ets/lib.ets";
const OTHER: &str = "/r1/project/entry/src/main/ets/other.ets";

/// A struct without `build` and without decorators: `ArkUiStructMissingBuild`
/// (7001) fires under ArkTS with the ArkUI DSL feature, so the fixture
/// distinguishes parser inputs.
const PAGE_TEXT: &str = "struct Page {}\n";

fn project(sdk_compile: Option<&str>) -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(ROOT).join("entry"),
            source_root: PathBuf::from(ETS_ROOT),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions {
            compile: sdk_compile.map(str::to_string),
            compatible: None,
            target: None,
        },
        issues: Vec::new(),
        config_digest: "r1-loader".to_string(),
    })
}

// divergence: same signature as arkts_lsp_test_support::snapshot::host_with, but the body means something the shared one must not.
fn host_with(io: Arc<MemLoaderIo>, sdk_compile: Option<&str>) -> AnalysisHost {
    AnalysisHost::with_loader_io(project(sdk_compile), Arc::new(SdkModel::empty()), io)
}

/// The LSP location of the `nth` occurrence of `needle` in `text`.
fn location(uri: &str, text: &str, needle: &str, nth: usize) -> lsp_types::Location {
    let mut from = 0;
    let mut range = None;
    for _ in 0..=nth {
        let offset = text[from..].find(needle).expect("needle") + from;
        let line = text[..offset].matches('\n').count() as u32;
        let line_start = text[..offset].rfind('\n').map_or(0, |index| index + 1);
        let character = text[line_start..offset].encode_utf16().count() as u32;
        range = Some(lsp_types::Range {
            start: lsp_types::Position { line, character },
            end: lsp_types::Position {
                line,
                character: character + needle.encode_utf16().count() as u32,
            },
        });
        from = offset + needle.len();
    }
    lsp_types::Location {
        uri: uri.parse().expect("valid URI"),
        range: range.expect("range"),
    }
}

// --------------------------------------------------------- package fixture

const PKG_ROOT: &str = "/r1/project/oh_modules";
const PKG_INDEX: &str = "/r1/project/oh_modules/mylib/index.ets";
const PKG_MANIFEST: &str = "/r1/project/oh_modules/mylib/oh-package.json5";

/// `main` reaching both a relative file and a package whose entry comes from
/// `oh-package.json5`.
const PKG_MAIN_TEXT: &str = "import { helper } from './lib';\nimport { packed } from 'mylib';\nexport const total = helper + packed;\n";
const PKG_LIB_TEXT: &str = "export const helper = 1;\n";
const PKG_INDEX_TEXT: &str = "export const packed = 1;\nexport const extra = 2;\n";
const PKG_MANIFEST_TEXT: &str = "{ main: './index.ets' }\n";

/// A module whose `oh_modules` roots are explicit: the package ladder needs
/// them, and the default fixture has none.
fn module_with_packages(
    name: &str,
    root: &Path,
    source_root: &Path,
    language: LanguageKind,
    oh_modules: &[&Path],
    sdk: Option<SdkVersions>,
) -> ModuleModel {
    ModuleModel {
        name: name.to_string(),
        root: root.to_path_buf(),
        source_root: source_root.to_path_buf(),
        language,
        dependencies: BTreeMap::new(),
        oh_modules_roots: oh_modules.iter().map(|path| path.to_path_buf()).collect(),
        sdk,
    }
}

/// A project with the caller's modules and one compile SDK version.
fn project_with_modules(modules: Vec<ModuleModel>, sdk_compile: Option<&str>) -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules,
        products: Vec::new(),
        sdk: SdkVersions {
            compile: sdk_compile.map(str::to_string),
            compatible: None,
            target: None,
        },
        issues: Vec::new(),
        config_digest: "r1-loader-modules".to_string(),
    })
}

/// The default project plus one `oh_modules` package root.
fn package_project(sdk_compile: Option<&str>) -> Arc<ProjectModel> {
    project_with_modules(
        vec![module_with_packages(
            "entry",
            &PathBuf::from(ROOT).join("entry"),
            Path::new(ETS_ROOT),
            LanguageKind::ArkTs,
            &[Path::new(PKG_ROOT)],
            None,
        )],
        sdk_compile,
    )
}

/// A host over [`package_project`] with an explicit memory loader.
fn package_host(io: Arc<MemLoaderIo>, sdk_compile: Option<&str>) -> AnalysisHost {
    AnalysisHost::with_loader_io(
        package_project(sdk_compile),
        Arc::new(SdkModel::empty()),
        io,
    )
}

/// A four-input closure: a relative import and a package whose entry comes
/// from `oh-package.json5`.
fn package_fixture() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, PKG_MAIN_TEXT)
        .add_file(LIB, PKG_LIB_TEXT)
        .add_file(PKG_INDEX, PKG_INDEX_TEXT)
        .add_file(PKG_MANIFEST, PKG_MANIFEST_TEXT);
    io
}

// ------------------------------------------------------- closed-file loads

#[test]
fn a_closed_file_reached_through_the_seam_is_a_database_input() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(
        MAIN,
        "import { helper } from './lib';\nconst total = helper;\n",
    )
    .add_file(LIB, "export const helper = 1;\n");
    let mut host = host_with(io.clone(), Some("5.0.0(12)"));

    // Discovery + execution: the loader reads the closure, the host applies it
    // in one transaction.
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert_eq!(report.files, 2, "main and its dependency");
    assert!(!report.truncated);
    assert!(report.failures.is_empty());
    assert_eq!(
        io.text_reads(),
        vec![PathBuf::from(MAIN), PathBuf::from(LIB)],
        "the loader read exactly the closure, once each"
    );

    // The closed dependency is a first-class VFS input: FileId, revision,
    // source root and a parse config.
    let snapshot = host.snapshot();
    let lib = snapshot.file_input(Path::new(LIB)).expect("lib input");
    assert!(snapshot.document(&uri(LIB)).is_none(), "lib is not open");
    assert!(snapshot.file_id(&uri(LIB)).is_some(), "lib is interned");
    assert_eq!(
        lib.source_root,
        snapshot.inputs().file(Path::new(MAIN)).unwrap().source_root
    );
    assert_eq!(lib.revision, 1);
    assert_eq!(snapshot.input_revision(Path::new(LIB)), Some(1));
    assert_eq!(lib.uri, uri(LIB));

    // A query resolves into the closed file, and does it without any provider
    // read: the inputs already hold the answer.
    let reads_after_load = io.read_count();
    let graph = ModuleGraph::new(&snapshot);
    let main = graph.load(Path::new(MAIN)).expect("main");
    let binding = main.tree.imports.first().expect("import").clone();
    let resolved = graph.resolve_binding(&main, &binding).expect("resolved");
    assert_eq!(resolved.path, PathBuf::from(LIB));
    assert_eq!(resolved.file.document.text(), "export const helper = 1;\n");
    assert!(!resolved.file.open, "the target stayed a closed file");
    assert_eq!(graph.seam_reads(), 0, "the query was answered from inputs");
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), reads_after_load, "no IO during the query");
}

#[test]
fn open_and_closed_files_share_one_parse_config_and_one_diagnostic_set() {
    // A source root whose ArkTS feature set differs from the language default:
    // the old extension-only derivation for closed files used the default and
    // would report 7001 here, while the open document does not.
    let reduced = SourceRootConfig {
        api_level: Some(12),
        syntax_features: SourceRootConfig::arkts()
            .syntax_features
            .without(SyntaxFeature::ArkUiDsl),
        ..SourceRootConfig::arkts()
    };

    // Open: an editor document.
    let mut open_host = host_with(Arc::new(MemLoaderIo::new()), Some("5.0.0(12)"));
    open_host.open(Document::from_path(
        uri(PAGE),
        Path::new(PAGE),
        1,
        PAGE_TEXT,
    ));
    // Closed: the same text loaded through the seam, in a host with the same
    // project (so both plan the same source root).
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT);
    let mut closed_host = host_with(io, Some("5.0.0(12)"));
    let report = closed_host.load_reachable(&[PathBuf::from(PAGE)]);
    assert_eq!(report.files, 1);

    // Both files are owned by the same planned root; reduce its feature set on
    // both hosts.
    let root = open_host
        .snapshot()
        .source_root_for_path(Path::new(PAGE))
        .expect("planned root");
    assert_eq!(
        closed_host.snapshot().source_root_for_path(Path::new(PAGE)),
        Some(root),
        "open and closed files are assigned the same source root"
    );
    open_host.set_source_root_config(root, reduced);
    closed_host.set_source_root_config(root, reduced);

    let open = open_host.snapshot();
    let closed = closed_host.snapshot();
    let open_config = open
        .parse_config_for_path(Path::new(PAGE))
        .expect("open config");
    let closed_config = closed
        .parse_config_for_path(Path::new(PAGE))
        .expect("closed config");
    assert_eq!(
        closed_config, open_config,
        "the same file must parse the same way open and closed"
    );
    assert!(!open_config.supports(SyntaxFeature::ArkUiDsl));
    assert_eq!(open_config.api_level, Some(12));
    assert!(open.document(&uri(PAGE)).is_some());
    assert!(closed.document(&uri(PAGE)).is_none());
    assert!(closed.inputs().file(Path::new(PAGE)).is_some());

    // The diagnostic sets agree: the production entry point for the open
    // document, the replicated stage pipeline for both.
    let production = internal_diagnostics(&open, &uri(PAGE));
    let open_pipeline = diagnostics_for_path(&open, Path::new(PAGE));
    assert_eq!(
        open_pipeline, production,
        "the test-side pipeline must reproduce the production one"
    );
    let closed_pipeline = diagnostics_for_path(&closed, Path::new(PAGE));
    assert_eq!(closed_pipeline, production, "open and closed diagnostics");
    assert!(
        !codes(&production).contains(&7001),
        "the fixture is feature-sensitive: 7001 must be off for this root"
    );

    // The old derivation (extension only, default features) would have
    // reported 7001 — this is the regression the slice removes.
    let legacy = parse_with_config(PAGE_TEXT, arkts_lsp::syntax::ParseConfig::arkts());
    let mut legacy_diagnostics = stages::syntax_diagnostics(&legacy.errors);
    legacy_diagnostics.extend(stages::arkui_diagnostics(
        &legacy.module,
        PAGE_TEXT,
        closed.sdk.compile_sdk_level(),
    ));
    assert!(
        codes(&legacy_diagnostics).contains(&7001),
        "the fixture discriminates the two derivations"
    );
}

#[test]
fn the_root_supplies_api_level_and_features_to_a_closed_file() {
    // The root's api level comes from the project's compileSdkVersion; a
    // closed file must see it even though no editor ever opened it.
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT);
    let mut host = host_with(io, Some("5.0.0(18)"));
    host.load_reachable(&[PathBuf::from(PAGE)]);
    let snapshot = host.snapshot();

    let config = snapshot
        .parse_config_for_path(Path::new(PAGE))
        .expect("config");
    assert_eq!(config.api_level, Some(18));
    assert_eq!(config.language_mode, LanguageMode::ArkTs);
    assert!(config.supports(SyntaxFeature::ArkUiDsl));

    assert_eq!(snapshot.parse_config_for_uri(&uri(PAGE)), Some(config));
}

// ------------------------------------------------------------ invalidation

/// Three files: `main` imports `lib`, `other` is unrelated.
fn invalidation_host() -> (AnalysisHost, Arc<MemLoaderIo>) {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(
        MAIN,
        "import { helper } from './lib';\nconst total = helper;\n",
    )
    .add_file(LIB, "export const helper = 1;\n")
    .add_file(OTHER, "export const unrelated = 1;\n");
    let host = host_with(io.clone(), Some("5.0.0(12)"));
    (host, io)
}

#[test]
fn a_body_only_open_edit_leaves_the_dependency_input_untouched() {
    let (mut host, io) = invalidation_host();
    host.load_reachable(&[PathBuf::from(MAIN)]);
    host.open(Document::from_path(
        uri(MAIN),
        Path::new(MAIN),
        1,
        "import { helper } from './lib';\nconst total = helper;\n",
    ));
    let before = host.snapshot();
    let main_revision = before.file_revision(before.file_id(&uri(MAIN)).unwrap());
    let lib_input = before.input_revision(Path::new(LIB));
    let reads_before = io.read_count();

    // Body-only edit: the import edge and the export table do not move.
    host.change(
        &uri(MAIN),
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "import { helper } from './lib';\nconst total = helper + 1;\n".to_string(),
        }],
    )
    .expect("edit");

    let after = host.snapshot();
    assert!(
        after.file_revision(after.file_id(&uri(MAIN)).unwrap()) > main_revision,
        "the edited document moved its file revision"
    );
    assert_eq!(
        after.input_revision(Path::new(LIB)),
        lib_input,
        "the dependency's input revision must not move for a body-only edit"
    );

    // The dependency is still readable from its input, and the query reads
    // nothing: dependents were not invalidated.
    let graph = ModuleGraph::new(&after);
    let main = graph.load(Path::new(MAIN)).expect("main");
    assert!(main.open);
    assert_eq!(
        main.document.text(),
        "import { helper } from './lib';\nconst total = helper + 1;\n"
    );
    let binding = main.tree.imports.first().expect("import").clone();
    let resolved = graph.resolve_binding(&main, &binding).expect("resolved");
    assert_eq!(resolved.path, PathBuf::from(LIB));
    assert_eq!(graph.seam_reads(), 0);
    assert_eq!(
        io.read_count(),
        reads_before,
        "a body-only edit re-read nothing from the provider"
    );
    assert_eq!(graph.loaded_count(), 2);
    let _ = graph.load(Path::new(LIB));
    assert_eq!(graph.loaded_count(), 2, "the dependency was not re-parsed");
}

#[test]
fn an_import_edit_invalidates_the_edge_not_the_old_target() {
    let (mut host, io) = invalidation_host();
    host.load_reachable(&[PathBuf::from(MAIN)]);
    host.open(Document::from_path(
        uri(MAIN),
        Path::new(MAIN),
        1,
        "import { helper } from './lib';\nconst total = helper;\n",
    ));
    let before = host.snapshot();
    let lib_input = before.input_revision(Path::new(LIB));

    // The import edge changes: `./other` instead of `./lib`.
    host.change(
        &uri(MAIN),
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "import { unrelated } from './other';\nconst total = unrelated;\n".to_string(),
        }],
    )
    .expect("edit");
    let after = host.snapshot();

    // The old target is still a valid input (nothing invalidated it); the new
    // one is not published yet, and the **query phase does not read**
    // (`R1-NO-QUERY-IO`). The edge is therefore visible in the import tree but
    // unresolved from this snapshot: the query fails closed and spends no
    // provider read, instead of reaching for the file the way it used to.
    assert_eq!(after.input_revision(Path::new(LIB)), lib_input);
    assert_eq!(after.input_revision(Path::new(OTHER)), None);
    let reads_before = io.read_count();
    let graph = ModuleGraph::new(&after);
    let main = graph.load(Path::new(MAIN)).expect("main");
    let binding = main.tree.imports.first().expect("import").clone();
    assert_eq!(
        binding.specifier, "./other",
        "the edit really moved the edge"
    );
    assert!(
        graph.resolve_binding(&main, &binding).is_none(),
        "an unpublished target fails closed in the query phase"
    );
    assert_eq!(graph.seam_reads(), 0, "the query read no provider");
    assert_eq!(
        io.read_count(),
        reads_before,
        "and the provider log agrees: not one read was attempted"
    );
    assert!(
        !io.text_reads().contains(&PathBuf::from(OTHER)),
        "the unpublished target was never read by the query"
    );

    // Re-loading the closure publishes the new target and leaves the file the
    // edge no longer reaches untouched.
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert_eq!(report.files, 2, "main and other");
    let reloaded = host.snapshot();
    assert!(reloaded.input_revision(Path::new(OTHER)).is_some());
    assert_eq!(
        reloaded.input_revision(Path::new(LIB)),
        lib_input,
        "the orphaned dependency was not re-read or invalidated"
    );
    let fresh = ModuleGraph::new(&reloaded);
    let main = fresh.load(Path::new(MAIN)).expect("main");
    let binding = main.tree.imports.first().expect("import").clone();
    assert_eq!(
        fresh.resolve_binding(&main, &binding).map(|it| it.path),
        Some(PathBuf::from(OTHER))
    );
    assert_eq!(fresh.seam_reads(), 0, "the reload preloaded the new edge");
}

#[test]
fn a_closed_files_text_changing_between_two_loads_moves_only_its_revision() {
    let (mut host, io) = invalidation_host();
    host.load_reachable(&[PathBuf::from(MAIN)]);
    let first = host.snapshot();
    let lib_input = first.input_revision(Path::new(LIB)).expect("lib revision");
    let main_input = first
        .input_revision(Path::new(MAIN))
        .expect("main revision");
    assert_eq!(
        first.text_for_path(Path::new(LIB)).as_deref(),
        Some("export const helper = 1;\n")
    );

    // The closed dependency changes between two loads.
    io.set_text(LIB, "export const helper = 2;\nexport const extra = 3;\n");
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert_eq!(report.files, 2);
    let second = host.snapshot();
    assert!(
        second.input_revision(Path::new(LIB)).expect("lib") > lib_input,
        "the changed file moved its input revision"
    );
    assert_eq!(
        second.input_revision(Path::new(MAIN)),
        Some(main_input),
        "the importer's input did not move"
    );
    assert_eq!(
        second.text_for_path(Path::new(LIB)).as_deref(),
        Some("export const helper = 2;\nexport const extra = 3;\n")
    );
    assert_eq!(
        first.text_for_path(Path::new(LIB)).as_deref(),
        Some("export const helper = 1;\n"),
        "the earlier snapshot keeps the text it was captured with"
    );

    // The query sees the new text.
    let graph = ModuleGraph::new(&second);
    let lib = graph.load(Path::new(LIB)).expect("lib");
    assert!(lib.document.text().contains("helper = 2"));
    assert_eq!(graph.seam_reads(), 0);
}

// ------------------------------------------------- failure and cleanup

#[test]
fn missing_and_unreadable_files_are_reported_without_panicking() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, "import './absent';\nimport './broken';\n")
        .add_file(
            "/r1/project/entry/src/main/ets/broken.ets",
            "export const x = 1;\n",
        )
        .fail(
            "/r1/project/entry/src/main/ets/broken.ets",
            "permission denied",
        );
    let mut host = host_with(io.clone(), None);
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);

    assert_eq!(report.files, 1, "only main could be read");
    assert_eq!(
        report.removed,
        vec![PathBuf::from("/r1/project/entry/src/main/ets/absent")],
        "the missing specifier target is reported"
    );
    assert_eq!(report.failures.len(), 1);
    assert_eq!(
        report.failures[0].0,
        PathBuf::from("/r1/project/entry/src/main/ets/broken.ets")
    );
    assert!(!report.failures[0].1.is_not_found());
    assert!(
        host.inputs()
            .is_absent_file(Path::new("/r1/project/entry/src/main/ets/absent.ets")),
        "the probed candidate is recorded as an input, not re-probed"
    );
    assert!(
        host.inputs()
            .absent_file_paths()
            .any(|path| path == Path::new("/r1/project/entry/src/main/ets/absent.ets")),
        "the absent table enumerates what was probed"
    );

    // A query never panics on the missing or unreadable dependency.
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    assert!(
        graph
            .load(Path::new("/r1/project/entry/src/main/ets/absent.ets"))
            .is_none()
    );
    assert!(
        graph
            .load(Path::new("/r1/project/entry/src/main/ets/broken.ets"))
            .is_none()
    );
    assert!(
        graph
            .load(Path::new("/r1/project/entry/src/main/ets/never.ets"))
            .is_none()
    );
    let main = graph.load(Path::new(MAIN)).expect("main");
    assert!(
        main.tree.imports.is_empty(),
        "side-effect imports bind nothing"
    );
    let at = arkts_lsp::text::TextRange::empty(0u32.into());
    assert!(
        graph.resolve_specifier(&main, "./absent", at).is_none(),
        "a deleted target does not resolve"
    );
    assert_eq!(
        graph.resolve_specifier(&main, "./broken", at),
        Some(PathBuf::from("/r1/project/entry/src/main/ets/broken.ets")),
        "resolution is about paths: the unreadable file still resolves"
    );

    // The explicit single-file API reports the error kind.
    let project = project(None);
    let sdk = SdkModel::empty();
    let mut loader = ProjectLoader::new(io.as_ref(), &project, &sdk);
    match loader.load_file(Path::new("/r1/project/entry/src/main/ets/absent.ets")) {
        Err(LoadError::Text { error, .. }) => assert!(error.is_not_found()),
        other => panic!("expected a text error, got {other:?}"),
    }
    match loader.load_file(Path::new("/r1/project/entry/src/main/ets/broken.ets")) {
        Err(LoadError::Text { error, .. }) => {
            assert!(!error.is_not_found());
            assert!(error.to_string().contains("permission denied"));
        }
        other => panic!("expected a text error, got {other:?}"),
    }
    // A budget stops the walk at a prefix and says so.
    let mut bounded = ProjectLoader::new(io.as_ref(), &project, &sdk).with_budget(LoadBudget {
        max_files: 0,
        max_dirs: 0,
        max_rounds: 1,
        ..LoadBudget::default()
    });
    let report = bounded.load_reachable(&[PathBuf::from(MAIN)]);
    assert!(report.truncated);
    assert_eq!(report.files, 0);
}

#[test]
fn a_deleted_closed_file_is_dropped_by_the_next_load() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, "import { helper } from './lib';\n")
        .add_file(LIB, "export const helper = 1;\n");
    let mut host = host_with(io.clone(), None);
    host.load_reachable(&[PathBuf::from(MAIN)]);
    assert!(host.snapshot().text_for_path(Path::new(LIB)).is_some());

    io.remove(LIB);
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert_eq!(
        report.removed,
        vec![PathBuf::from("/r1/project/entry/src/main/ets/lib")],
        "the import target is gone"
    );
    assert!(
        report.failures.is_empty(),
        "a deleted dependency is not a read failure: {:?}",
        report.failures
    );
    let snapshot = host.snapshot();
    assert!(snapshot.text_for_path(Path::new(LIB)).is_none());
    assert!(snapshot.inputs().is_absent_file(Path::new(LIB)));

    // Cleanup path: an absent input is not re-probed, so the deletion costs
    // nothing on later queries.
    let reads = io.read_count();
    let graph = ModuleGraph::new(&snapshot);
    assert!(graph.load(Path::new(LIB)).is_none());
    assert_eq!(graph.seam_reads(), 0);
    assert_eq!(io.read_count(), reads);
}

/// The absence policy at the loader seam: a listing a load published is an
/// observation of the names inside the directory it lists, so it revokes an
/// earlier absence for a name it holds. The revoked absence is a real question
/// again — one counted provider read answers it, instead of a fabricated
/// "absent".
#[test]
fn a_loads_listing_revokes_the_absence_it_contradicts() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(LIB, "export const helper = 1;\n");
    let mut host = host_with(io.clone(), None);
    let mut absent = InputTransaction::new();
    absent.set_absent_file(LIB);
    host.apply(absent);
    assert!(host.inputs().is_absent_file(Path::new(LIB)));

    // The load observes the parent directory only: the name is in its listing.
    let sdk = SdkModel::empty();
    let mut loader = ProjectLoader::new(io.as_ref(), host.project(), &sdk);
    loader.load_dir(Path::new(ETS_ROOT)).expect("listing");
    host.apply(loader.transaction());

    assert!(
        !host.inputs().is_absent_file(Path::new(LIB)),
        "the published listing revoked the absence for the name it holds"
    );
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.input_view().text(Path::new(LIB)).as_deref(),
        Some("export const helper = 1;\n"),
        "and the layered view reads the text through the provider again"
    );
    assert_eq!(snapshot.provider_reads(), 1, "exactly one counted read");
}

/// The negative control for the revocation above: a directory that could not be
/// listed publishes no listing, so it revokes nothing. A failed read is no more
/// evidence of presence than it is evidence of absence.
#[test]
fn an_unlistable_directory_never_revokes_an_absence() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(LIB, "export const helper = 1;\n");
    io.fail(ETS_ROOT, "permission denied");
    let mut host = host_with(io.clone(), None);
    let mut absent = InputTransaction::new();
    absent.set_absent_file(LIB);
    host.apply(absent);

    let sdk = SdkModel::empty();
    let mut loader = ProjectLoader::new(io.as_ref(), host.project(), &sdk);
    assert!(
        loader.load_dir(Path::new(ETS_ROOT)).is_err(),
        "the directory cannot be listed"
    );
    let report = loader.report();
    assert!(
        report
            .failures
            .iter()
            .any(|(path, error)| path == Path::new(ETS_ROOT) && !error.is_not_found()),
        "and the failure is reported: {:?}",
        report.failures
    );
    host.apply(loader.transaction());

    assert!(
        host.inputs().is_absent_file(Path::new(LIB)),
        "no listing, no revocation"
    );
    assert!(host.snapshot().text_for_path(Path::new(LIB)).is_none());
}

#[test]
fn reverse_dependencies_sees_closed_files_the_vfs_knows() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(
        MAIN,
        "import { helper } from './lib';\nconst total = helper;\n",
    )
    .add_file(LIB, "export const helper = 1;\n")
    .add_file(
        OTHER,
        "import { helper } from './lib';\nconst other = helper;\n",
    );
    let mut host = host_with(io, None);
    host.load_reachable(&[PathBuf::from(MAIN), PathBuf::from(OTHER)]);
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.documents().len(),
        0,
        "the fixture has no open document at all"
    );

    let graph = ModuleGraph::new(&snapshot);
    let target = PathBuf::from(LIB);
    let importers: Vec<PathBuf> = graph
        .reverse_dependencies(&target)
        .iter()
        .map(|importer| importer.file.path.clone())
        .collect();
    assert_eq!(
        importers,
        vec![PathBuf::from(MAIN), PathBuf::from(OTHER)],
        "closed importers the VFS knows are enumerated, sorted by path"
    );
    // `Importer::resolved` is always `Some` for an edge this query returns
    // (the graph emits an edge only after the binding resolved), so asserting
    // `is_some()` would be vacuous; what is worth pinning is where the edge
    // points.
    let reversed = graph.reverse_dependencies(&target);
    assert_eq!(reversed.len(), 2, "one edge per importer binding");
    for importer in &reversed {
        let resolved = importer
            .resolved
            .as_ref()
            .expect("reverse_dependencies only emits resolved edges");
        assert_eq!(
            resolved.path, target,
            "the edge points at the requested file"
        );
        assert_eq!(resolved.name.as_deref(), Some("helper"));
        assert!(
            !resolved.module_target,
            "a named import is not a module target"
        );
        assert!(!resolved.file.open, "the target stayed a closed file");
    }
    // The known file table is what makes that answer possible, and it is
    // exactly the published inputs (no documents here).
    assert_eq!(snapshot.known_paths().len(), 3);
}

// ----------------------------------------------------------- determinism

#[test]
fn repeated_navigation_and_module_graph_queries_on_one_snapshot_are_identical_and_read_nothing() {
    let (mut host, io) = invalidation_host();
    host.load_reachable(&[PathBuf::from(MAIN)]);
    host.open(Document::from_path(
        uri(MAIN),
        Path::new(MAIN),
        1,
        "import { helper } from './lib';\nconst total = helper;\n",
    ));
    let snapshot = host.snapshot();
    let reads = io.read_count();

    let main_text = "import { helper } from './lib';\nconst total = helper;\n";
    let caret = location(&uri(MAIN), main_text, "helper", 0).range.start;
    let first = definition(&snapshot, &uri(MAIN), caret);
    let second = definition(&snapshot, &uri(MAIN), caret);
    assert_eq!(first, second, "a repeated query repeats its answer");
    let expected = Some(location(
        &uri(LIB),
        "export const helper = 1;\n",
        "helper",
        0,
    ));
    assert_eq!(first, expected, "the definition lands on the closed export");
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "both queries read only inputs"
    );
    assert_eq!(io.read_count(), reads);

    // Two independent graphs on the same snapshot agree, and the second one
    // performs no provider read either (the snapshot's memo is shared).
    let graph = ModuleGraph::new(&snapshot);
    let again = ModuleGraph::new(&snapshot);
    assert_eq!(graph.seam_reads(), 0);
    assert_eq!(again.seam_reads(), 0);
    assert_eq!(io.read_count(), reads);
}

#[test]
fn a_transaction_is_applied_atomically_and_is_idempotent() {
    let mut host = host_with(Arc::new(MemLoaderIo::new()), Some("5.0.0(12)"));
    let mut transaction = InputTransaction::new();
    transaction.set_file(
        LIB,
        Arc::from("export const helper = 1;\n"),
        None,
        Some(LanguageKind::ArkTs),
    );
    transaction.set_dir(
        ETS_ROOT,
        DirListing::new(vec![PathBuf::from(LIB)], Vec::new(), Vec::new()),
    );
    let delta = host.apply(transaction.clone());
    assert_eq!(delta.changed_files.len(), 1);
    assert_eq!(delta.changed_dirs.len(), 1);
    assert_eq!(host.inputs().file_count(), 1);
    assert_eq!(host.inputs().dir_count(), 1);

    // The same transaction again changes nothing: revisions only move when
    // content does.
    let before = host.snapshot();
    let revision = before.input_revision(Path::new(LIB));
    let again = host.apply(transaction);
    assert!(again.is_empty());
    assert_eq!(host.snapshot().input_revision(Path::new(LIB)), revision);
}

// -------------------------------------------------- query-path IO lock

/// The tokens that mean "this production line reaches the filesystem, the
/// process table, or a compile-time file itself".
///
/// `std::fs::` and `use std::fs` are separate on purpose: the first catches a
/// call path, the second catches the *import* even when the module is aliased
/// or its items are pulled in (`use std::fs as handy;`, `use std::fs::read;`),
/// which a call-shape-only token list cannot see. `fs::` catches a module path
/// reached through another alias (`some::fs::read`), and is matched only at a
/// token boundary so `Defs::default()` and `Vfs::new()` are not hits.
const IMPURITY_TOKENS: &[&str] = &[
    "std::fs::",
    "use std::fs",
    "fs::",
    "File::",
    "OpenOptions",
    "std::io",
    "std::process",
    "Command::new",
    "include_str!",
    "include_bytes!",
];

/// Files allowed to contain [`IMPURITY_TOKENS`] in production code: the
/// `LoaderIo` provider itself, the project discovery/manifest readers
/// (`project/discover.rs`, `project/model.rs` and — since —
/// `project/scope.rs`, which asks the same question of a workspace root one
/// level up), the two **process boundaries** — the checker CLI and the stdio
/// transport, which read and write the process's own streams and are not
/// reachable from a query — and the configuration **schema reader**.
///
/// The schema reader is a load-time seam, not a query path: production IO goes
/// through [`FsSchemaReader`](arkts_lsp::config_lang::FsSchemaReader), which the
/// state owner drives once per project load, and the resulting
/// [`SchemaRegistry`](arkts_lsp::config_lang::SchemaRegistry) is what every
/// request reads (see `tests/protocol/configuration/io.rs`'s zero-provider-read assertions).
/// `registry.rs` is that reader; `jar.rs` needs `std::io::Read` only to
/// inflate-decode a JAR member from an in-memory `Cursor`, never to touch the
/// filesystem. The scan is lexical and cannot tell the two apart, which is why
/// both files are recorded here rather than one.
///
/// The debug-build protocol trace is a third kind of entry: `trace/mod.rs`
/// owns the recorder's writer thread, `trace/fs.rs` is the seam every trace
/// file is opened, listed and removed through, and `trace/paths.rs` mixes
/// `std::process::id()` into the session identifier (no filesystem or stream
/// access at all). None of them is reachable from a query: the whole module is
/// `#[cfg(debug_assertions)]`, it is driven by the transport and the hapx
/// broker, and a release build does not compile it.
///
/// The runtime memory-metrics contract is a fourth kind, and the
/// smallest: `metrics/proc.rs` takes the process-scope readings the contract
/// declares — the resident set through `proc_pidinfo`, the allocator's own
/// statistics, and on Linux the `VmRSS` line of `/proc/self/status` for **this
/// process**, which is a kernel-provided file about the reader and never a
/// project input — plus
/// the process id; `metrics/sampler.rs` writes one already-formatted JSON line
/// per interval to the process's own stderr, which is the report boundary the
/// startup summary already uses. Neither is reachable from a query: no query
/// calls a `metrics` function, the collection is driven by the message loop's
/// own tick (and by one explicit request), and `metrics/proc.rs` reads no path
/// its caller supplies. The contract's own rule — a reading must not trigger a
/// query, fill a cache, or read a project input — is pinned by
/// `tests/performance/runtime_metrics.rs`, whose snapshots are compared against the
/// provider's read log.
///
/// A further entry is an edit of this list, and
/// `tests/architecture/structure_guard.rs::the_io_scan_allowlist_is_exactly_the_recorded_entries`
/// pins the list as a set so it can only grow deliberately.
const IMPURITY_ALLOWED: &[&str] = &[
    "src/base_db/io.rs",
    "src/index/persistent.rs", // the persistent public-surface **store**: the generation is
    // written, verified and atomically renamed under hapx's own state directory, and read
    // back through a read-only mapping. It is a loader-boundary concern, not a query one — a
    // query reads the in-memory generation, and `SurfaceIndex::catalog`/`candidates` perform
    // no IO at all (pinned by
    // `tests/project/persistent_surface_index.rs::reading_the_index_performs_no_provider_read`).
    "src/project/discover.rs",
    "src/project/model.rs",
    "src/project/scope.rs", // the workspace-to-project resolver: it decides which project a workspace root names () by asking the filesystem whether a root holds a manifest, exactly as `discover.rs` does; it runs once per session, before any query
    "src/bin/arkts_check.rs", // the checker CLI: a process boundary (stdout report + exit status), not a query path
    "src/server/stdio.rs", // the LSP stdio transport: the process boundary the JSON-RPC frames cross, not a query path
    "src/config_lang/schema/registry.rs", // `FsSchemaReader`: the single load-time schema read point, driven once per project load, never from a query
    "src/config_lang/schema/mirror.rs", // `SchemaMirror`: the single load-time schema write point, driven by the state owner's `publish`/`clear`, never from a query
    "src/config_lang/schema/jar.rs", // `std::io::Read` for in-memory deflate decoding of a JAR member, not filesystem IO
    "src/trace/mod.rs", // the debug-build recorder's writer thread: it owns the trace files and is compiled out of a release build
    "src/trace/fs.rs", // the recorder's filesystem seam: the one place a trace file is created, listed or pruned
    "src/trace/paths.rs", // the session identifier mixes in `std::process::id()`; no filesystem or stream access
    "src/metrics/proc.rs", // the memory-metrics process reader: `std::process::id()`, `proc_pidinfo`/`malloc_zone_statistics`, and Linux's `/proc/self/status` — this process's own kernel file, never a project input
    "src/metrics/sampler.rs", // the memory-metrics report sink:  sends the summary on the client's `window/logMessage` channel (a channel, no IO) by default and writes the summary plus the structured document to the process's own stderr only in the verbose form, the same boundary the startup summary uses
];

/// The accepted `std::env` sites, recorded rather than hidden.
///
/// There are two, both recorded below: `src/bin/arkts_check.rs` resolves
/// `--color auto` from stdout and the conventional `NO_COLOR`/`TERM=dumb`
/// environment at the checker's process boundary, and
/// `src/text/mod.rs::path_to_uri` calls `std::env::current_dir()` to resolve a
/// relative path, which is reachable from the query path and out of this
/// slice's scope. The standalone `src/main.rs` entry point — which read the
/// debug-build trace root from `HAPX_STATE_DIR`/`HAPX_HOME` at a process
/// boundary — was removed with the standalone executable, and the
/// environment policy it owned is hapx's (`crates/hapx/src/paths.rs`,
/// `src/lsp/trace.rs`), outside this crate. The library, the server and the
/// trace module still take the directory they were given and read no
/// environment; `src/metrics/proc.rs` reads the kernel's `/proc/self/status`,
/// not an environment variable. The scan guarantees that these recorded sites
/// stay the full set, so a new one fails this test.
const ENV_RESIDUAL: &[&str] = &[
    // `HAPX_QUERY_TRACE` is an explicit, default-silent diagnostic switch at
    // the module-load query boundary. The answer path reads it only to decide
    // whether to emit trace lines; it never changes a query result.
    "src/analysis/module_graph.rs",
    // The standalone checker resolves `--color auto` from stdout and the
    // conventional `NO_COLOR`/`TERM=dumb` environment at its process boundary
    // the library renderer itself never probes a terminal.
    "src/bin/arkts_check.rs",
    "src/text/mod.rs",
];

/// `std::fs` may only appear in the loader's provider, in project discovery,
/// and inside `#[cfg(test)]` items. Everything the query path reads goes
/// through the `LoaderIo` seam.
///
/// The check is lexical, and this is what it can honestly claim: no production
/// line of `src` spells one of [`IMPURITY_TOKENS`] outside the provider and the
/// discovery readers. It cannot see IO that does not spell a token — a macro
/// that expands to `std::fs`, a path assembled at runtime, a call through a
/// helper in another module or crate, or an `extern crate` alias of a
/// re-export. `std::env` is checked separately and pinned to
/// [`ENV_RESIDUAL`].
///
/// `#[cfg(test)]` items are stripped by brace matching rather than by
/// truncating the file at the first attribute: an early test module must not
/// hide the production code after it, and a brace inside a test fixture string
/// must not end the test item early.
#[test]
fn query_modules_never_call_std_fs_directly() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut violations = Vec::new();
    let mut env_sites = Vec::new();
    for path in rust_sources(&src) {
        let relative = path
            .strip_prefix(env!("CARGO_MANIFEST_DIR"))
            .expect("crate-relative")
            .to_string_lossy()
            .replace('\\', "/");
        let text = std::fs::read_to_string(&path).expect("source file");
        let production = strip_test_items(&text);
        for token in IMPURITY_TOKENS {
            if contains_token(&production, token) && !IMPURITY_ALLOWED.contains(&relative.as_str())
            {
                violations.push(format!("{relative}: {token}"));
            }
        }
        if contains_token(&production, "std::env") {
            env_sites.push(relative);
        }
    }
    assert!(
        violations.is_empty(),
        "query-path modules call the filesystem directly: {violations:?}"
    );
    assert_eq!(
        env_sites,
        ENV_RESIDUAL
            .iter()
            .map(|site| (*site).to_owned())
            .collect::<Vec<String>>(),
        "`std::env` sites are recorded residuals, not invisible ones"
    );
}

/// The scanner's own contract: it strips a whole test item (braces in fixture
/// strings included) and still sees production code after it, and its token
/// match respects identifier boundaries.
#[test]
fn the_source_scan_strips_test_items_and_matches_whole_tokens() {
    let sample = "#[cfg(test)]\nmod tests {\n    fn f() { let _ = \"}\"; let _ = '{'; }\n}\nfn production() { let _ = std::fs::read(\"x\"); }";
    let production = strip_test_items(sample);
    assert!(
        !production.contains("fn f"),
        "the test item is stripped: {production}"
    );
    assert!(
        production.contains("fn production"),
        "production code after an early test item is still scanned: {production}"
    );

    assert!(contains_token("use std::fs as handy;", "use std::fs"));
    assert!(
        contains_token("fn q() { let _ = s::fs::read(\"/x\"); }", "fs::"),
        "a module path through another alias is still the fs module"
    );
    assert!(
        !contains_token("let _ = Defs::default();", "fs::"),
        "an identifier ending in `fs` is not the fs module"
    );
    assert!(!contains_token("let _ = SourceFile::cast(x);", "File::"));
    // The honest limit: a helper behind another module spells no token.
    assert!(!contains_token(
        "let _ = crate::io_helper::read(\"/x\");",
        "fs::"
    ));
}

/// The source with every `#[cfg(test)]` item blanked out; newlines are kept so
/// the result can still be read line by line.
///
/// The item is found by brace matching that skips string, char, raw-string and
/// comment content, so a brace inside a fixture string does not end it early.
/// The matcher is lexical: braces produced by a macro are not modelled.
fn strip_test_items(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut index = 0;
    while index < bytes.len() {
        if source[index..].starts_with("#[cfg(test)]") {
            let end = attributed_item_end(source, index);
            for byte in &bytes[index..end] {
                out.push(if *byte == b'\n' { '\n' } else { ' ' });
            }
            index = end;
            continue;
        }
        let character = source[index..].chars().next().expect("char boundary");
        out.push(character);
        index += character.len_utf8();
    }
    out
}

/// The byte just past the `#[cfg(test)]`-attributed item starting at `start`.
fn attributed_item_end(source: &str, start: usize) -> usize {
    let bytes = source.as_bytes();
    let mut cursor = start + "#[cfg(test)]".len();
    while cursor < bytes.len() && bytes[cursor] != b'{' && bytes[cursor] != b';' {
        cursor += 1;
    }
    match bytes.get(cursor) {
        Some(b'{') => match_brace(bytes, cursor),
        Some(b';') => cursor + 1,
        _ => bytes.len(),
    }
}

/// The byte just past the `}` matching the `{` at `open`.
fn match_brace(bytes: &[u8], open: usize) -> usize {
    let mut depth = 0usize;
    let mut index = open;
    while index < bytes.len() {
        match bytes[index] {
            b'{' => {
                depth += 1;
                index += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                index += 1;
                if depth == 0 {
                    return index;
                }
            }
            b'"' => index = skip_quoted(bytes, index),
            b'\'' => index = skip_char(bytes, index),
            b'r' if is_raw_string_start(bytes, index) => index = skip_raw_string(bytes, index),
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index += 2;
                while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/')
                {
                    index += 1;
                }
                index = (index + 2).min(bytes.len());
            }
            _ => index += 1,
        }
    }
    bytes.len()
}

fn skip_quoted(bytes: &[u8], open: usize) -> usize {
    let mut index = open + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return index + 1,
            _ => index += 1,
        }
    }
    bytes.len()
}

/// The byte after a char literal at `index`, or `index + 1` for a lifetime.
fn skip_char(bytes: &[u8], index: usize) -> usize {
    let mut cursor = index + 1;
    if bytes.get(cursor) == Some(&b'\\') {
        cursor += 2;
        return if bytes.get(cursor) == Some(&b'\'') {
            cursor + 1
        } else {
            index + 1
        };
    }
    while cursor < bytes.len() && !bytes[cursor].is_ascii() {
        cursor += 1;
    }
    cursor += 1;
    if bytes.get(cursor) == Some(&b'\'') {
        cursor + 1
    } else {
        index + 1
    }
}

fn is_raw_string_start(bytes: &[u8], index: usize) -> bool {
    if index > 0 && (bytes[index - 1].is_ascii_alphanumeric() || bytes[index - 1] == b'_') {
        return false;
    }
    let mut cursor = index + 1;
    while bytes.get(cursor) == Some(&b'#') {
        cursor += 1;
    }
    bytes.get(cursor) == Some(&b'"')
}

fn skip_raw_string(bytes: &[u8], index: usize) -> usize {
    let mut cursor = index + 1;
    let mut hashes = 0usize;
    while bytes.get(cursor) == Some(&b'#') {
        hashes += 1;
        cursor += 1;
    }
    cursor += 1;
    while cursor < bytes.len() {
        if bytes[cursor] == b'"' {
            let mut closing = 0usize;
            while closing < hashes && bytes.get(cursor + 1 + closing) == Some(&b'#') {
                closing += 1;
            }
            if closing == hashes {
                return cursor + 1 + hashes;
            }
        }
        cursor += 1;
    }
    bytes.len()
}

/// Whether `haystack` contains `token` not preceded by an identifier character
/// (`Vfs::new` is not `fs::`).
fn contains_token(haystack: &str, token: &str) -> bool {
    let mut from = 0;
    while let Some(offset) = haystack[from..].find(token) {
        let at = from + offset;
        let boundary = haystack[..at]
            .chars()
            .next_back()
            .is_none_or(|previous| !(previous.is_alphanumeric() || previous == '_'));
        if boundary {
            return true;
        }
        from = at + token.len();
    }
    false
}

fn rust_sources(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)
            .expect("source directory")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .collect();
        entries.sort();
        for entry in entries {
            if entry.is_dir() {
                stack.push(entry);
            } else if entry.extension().is_some_and(|extension| extension == "rs") {
                out.push(entry);
            }
        }
    }
    out.sort();
    out
}

// ------------------------------------------------ package inputs and purity

/// Query purity over a package closure: on one snapshot whose closure a load
/// preloaded, every module-graph-backed query answers from the frozen inputs.
/// The fixture exists *only* in `MemLoaderIo`, so a filesystem fallback could
/// not produce the same answers — and the provider log must not move at all.
///
/// The closure load is followed by a project preload: a cross-file rename
/// refuses to run without a complete project input table (`IncompleteProject`),
/// and only `preload_project` publishes that signal — a closure-only
/// `load_reachable` deliberately leaves it unset.
#[test]
fn all_seven_module_graph_queries_answer_from_preloaded_inputs() {
    let io = package_fixture();
    let mut host = package_host(io.clone(), Some("5.0.0(12)"));
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    // `report.files` counts every published input, not only source text: the
    // closure is main, lib, the package entry and its `oh-package.json5`.
    assert_eq!(
        report.files, 4,
        "main, lib, the manifest and the package entry"
    );
    // The rename below is a cross-file edit: it needs the completeness signal.
    host.preload_project();
    assert!(
        host.project_inputs_complete(),
        "the preload enumerates and publishes every check target: {:?}",
        host.input_completeness()
    );
    host.open(Document::from_path(
        uri(MAIN),
        Path::new(MAIN),
        1,
        PKG_MAIN_TEXT,
    ));

    let snapshot = host.snapshot();
    let reads_before = io.read_count();
    let main_uri = uri(MAIN);
    let helper = location(&main_uri, PKG_MAIN_TEXT, "helper", 0).range.start;

    // definition: the closed dependency.
    let target = definition(&snapshot, &main_uri, helper).expect("definition");
    assert_eq!(target.uri, uri(LIB).parse().expect("uri"));

    // references: declaration plus the use in the open document.
    let references = references(&snapshot, &main_uri, helper, true);
    assert!(
        references.len() >= 2,
        "the declaration and the use: {references:?}"
    );

    // rename: a workspace edit touching the closed dependency.
    let edit = rename(&snapshot, &main_uri, helper, "renamed")
        .expect("valid name")
        .expect("rename plan");
    assert!(!edit.changes.expect("changes").is_empty());

    // hover on the use.
    assert!(hover(&snapshot, &main_uri, helper).is_some());

    // completion in a scope position at the start of a fresh last line.
    let completion_text = format!("{PKG_MAIN_TEXT}\n");
    host.change(
        &main_uri,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: completion_text.clone(),
        }],
    )
    .expect("edit");
    let snapshot = host.snapshot();
    let last_line = completion_text.matches('\n').count() as u32 - 1;
    let items = completion(
        &snapshot,
        &main_uri,
        lsp_types::Position {
            line: last_line,
            character: 0,
        },
    );
    assert!(!items.is_empty(), "scope completion is non-empty");

    // code action: an unresolved identifier repairable from the loaded
    // closure. `packed` is already imported, so the quickfix target is the
    // package's second export.
    let action_text = format!("{PKG_MAIN_TEXT}\nconst other = extra;\n");
    host.change(
        &main_uri,
        3,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: action_text.clone(),
        }],
    )
    .expect("edit");
    let snapshot = host.snapshot();
    let actions = code_actions(
        &snapshot,
        &main_uri,
        location(&main_uri, &action_text, "extra", 0).range,
        None,
    );
    assert!(
        !actions.is_empty(),
        "an auto-import for the loaded package export is offered"
    );

    // document highlight within the open document.
    let highlights = document_highlight(&snapshot, &main_uri, helper);
    assert!(!highlights.is_empty(), "highlight of the local use");

    assert_eq!(
        snapshot.provider_reads(),
        0,
        "seven queries over preloaded inputs must not touch the provider"
    );
    assert_eq!(
        io.read_count(),
        reads_before,
        "the provider log is unchanged by the queries"
    );
    let graph = ModuleGraph::new(&snapshot);
    assert_eq!(graph.seam_reads(), 0);
}

/// A diagnostic query answers from the frozen inputs, not from the live
/// filesystem: a package root the loader published as **absent** is what the
/// resolution stage derives from, even though the real disk holds an installed
/// package next to it. Three properties are locked here:
///
/// * the answer is the frozen absence (`4001`) while the disk is populated;
/// * `snapshot.provider_reads()` stays 0 — every read the stage performs is
///   counted, so a provider read could not hide;
/// * removing the real package and re-capturing a snapshot at the *same*
///   revision cannot change the answer, because nothing in it reads the disk.
#[test]
fn the_diagnostics_query_answers_from_the_frozen_absent_input_without_provider_reads() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("entry");
    let ets = root.join("src/main/ets");
    let oh_modules = root.join("oh_modules");
    std::fs::create_dir_all(&ets).expect("ets dir");
    std::fs::create_dir_all(oh_modules.join("mylib")).expect("package dir");
    let page = ets.join("page.ets");
    const PAGE_TEXT: &str = "import { packed } from 'mylib';\nexport const x = packed;\n";
    std::fs::write(&page, PAGE_TEXT).expect("page");
    std::fs::write(
        oh_modules.join("mylib/index.ets"),
        "export const packed = 1;\n",
    )
    .expect("package entry");

    let project = project_with_modules(
        vec![module_with_packages(
            "entry",
            &root,
            &ets,
            LanguageKind::ArkTs,
            &[oh_modules.as_path()],
            None,
        )],
        None,
    );
    // The loader's own "disk" is empty: the frozen inputs record the
    // `oh_modules` root as probed and absent.
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(&page, PAGE_TEXT);
    let mut host = AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), io.clone());
    host.load_reachable(std::slice::from_ref(&page));
    host.open(Document::from_path(path_to_uri(&page), &page, 1, PAGE_TEXT));

    let snapshot = host.snapshot();
    assert!(
        snapshot.inputs().is_absent_dir(&oh_modules),
        "the frozen inputs know the package root as absent"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "a fresh snapshot reads nothing"
    );
    let reads_after_load = io.read_count();

    // The real disk has the package installed; the frozen input says the root
    // is absent, and the frozen answer is the one the diagnostic must use.
    let before = codes(&internal_diagnostics(&snapshot, &path_to_uri(&page)));
    assert_eq!(
        before,
        vec![4001],
        "the published absence is authoritative and the counter sees the query: {before:?}"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the stage read the frozen absence, not the provider"
    );
    assert_eq!(
        io.read_count(),
        reads_after_load,
        "the provider log is untouched by the query"
    );
    assert_eq!(
        io.text_reads().len(),
        1,
        "the only text read was the seed: {:?}",
        io.text_reads()
    );

    // Same host, same revision: removing the real package cannot change an
    // answer that reads no filesystem.
    std::fs::remove_dir_all(&oh_modules).expect("remove package root");
    let after = host.snapshot();
    assert_eq!(after.revision, snapshot.revision, "the host did not change");
    let afterwards = codes(&internal_diagnostics(&after, &path_to_uri(&page)));
    assert_eq!(
        afterwards,
        vec![4001],
        "the answer is a function of the inputs, not of the live disk: {afterwards:?}"
    );
    assert_eq!(
        io.read_count(),
        reads_after_load,
        "the seam stayed untouched after the package was deleted"
    );
    assert_eq!(after.provider_reads(), 0, "and the counter agrees");
}

/// `LoadReport::files`/`dirs` count the inputs a load *gathered* — an open
/// document's answer is a file the provider never read, and only successful
/// listings are dirs — so `reads()` is not a provider-call count. The report
/// also carries the provider's own counts (`provider_files`/`provider_dir_pages`,
/// summed by `provider_reads()`), which are exactly that.
#[test]
fn report_reads_counts_gathered_inputs_and_provider_reads_counts_calls() {
    let io = package_fixture();
    let mut host = package_host(io.clone(), None);
    host.open(Document::from_path(
        uri(MAIN),
        Path::new(MAIN),
        1,
        PKG_MAIN_TEXT,
    ));
    let reads_before = io.read_count();
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    let provider_text = io.text_reads();
    let provider_dirs = io.dir_reads();
    let successful_dirs = io
        .log()
        .into_iter()
        .filter(|op| matches!(op, LoadOp::ReadDir { ok: true, .. }))
        .count();
    let provider_calls = io.read_count() - reads_before;

    assert!(
        !provider_text.contains(&PathBuf::from(MAIN)),
        "the open document was planned from the overlay, never read: {provider_text:?}"
    );
    assert_eq!(
        report.files, 4,
        "main (overlay) + lib + manifest + package entry"
    );
    assert_eq!(provider_text.len(), 3, "{provider_text:?}");
    assert_eq!(
        report.dirs, successful_dirs,
        "only successful listings are counted"
    );
    assert_eq!(
        provider_dirs.len(),
        6,
        "the module's and the project's `oh_modules` roots are probed (both absent here), \
         and the package's own nested root is probed once it is installed"
    );
    assert_eq!(report.reads(), report.files + report.dirs);
    assert_eq!(
        report.provider_reads(),
        provider_calls,
        "`provider_reads` is the provider-call count"
    );
    assert_eq!(
        report.provider_files,
        provider_text.len(),
        "the provider text reads are counted exactly"
    );
    assert_eq!(
        report.provider_dir_pages,
        provider_dirs.len(),
        "every directory page that reached the provider is counted, a failed probe included"
    );
    assert_eq!(
        report.provider_dirs, report.provider_dir_pages,
        "this fixture lists each directory in one page, so distinct paths and pages agree"
    );
    assert_ne!(
        report.files,
        provider_text.len(),
        "`files` counts the overlay answer that never reached the provider"
    );
}

/// `DirCache::read` consults its cache before the provider, so a directory
/// that disappears after the first read is still answered from the memo
/// without a provider call.
#[test]
fn dir_cache_read_serves_its_cached_listing() {
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path().join("src");
    std::fs::create_dir_all(&dir).expect("dir");
    std::fs::write(dir.join("a.ets"), "a").expect("write");
    let mut cache = DirCache::new();
    let first = cache.read(&dir).expect("first read").clone();
    assert!(first.has_file("a.ets"));
    assert!(cache.get(&dir).is_some(), "the listing is cached");

    // A cache-first reader returns the stored listing even though the
    // directory is gone: no provider call is made.
    std::fs::remove_dir_all(&dir).expect("remove");
    let second = cache
        .read(&dir)
        .expect("the cached listing is served without a provider read");
    assert_eq!(*second, first, "the cached listing is the one first read");
}

// ---------------------------------------- frozen inputs and read failures

/// A path that is both open and published: the document wins while it is open,
/// and `didClose` falls back to the *frozen* input — the disk text of the last
/// load, not the editor's buffer and not the current disk.
#[test]
fn the_open_overlay_wins_and_did_close_falls_back_to_the_frozen_input() {
    let io = package_fixture();
    let mut host = package_host(io.clone(), None);
    host.load_reachable(&[PathBuf::from(MAIN)]);

    const EDITED: &str = "import { helper } from './lib';\nexport const total = helper + 1;\n";
    host.open(Document::from_path(uri(MAIN), Path::new(MAIN), 2, EDITED));
    let open = host.snapshot();
    assert_eq!(
        open.text_for_path(Path::new(MAIN)).as_deref(),
        Some(EDITED),
        "the overlay is authoritative while the document is open"
    );
    assert!(open.inputs().file(Path::new(MAIN)).is_some());
    assert_eq!(
        open.inputs().text(Path::new(MAIN)).as_deref(),
        Some(PKG_MAIN_TEXT),
        "the frozen input still holds the load-time text"
    );

    host.close(&uri(MAIN));
    let closed = host.snapshot();
    assert_eq!(
        closed.text_for_path(Path::new(MAIN)).as_deref(),
        Some(PKG_MAIN_TEXT),
        "closing falls back to the frozen input"
    );

    // The fallback is a snapshot taken at load time: a disk change that no
    // load republishes is not observed after `didClose`, so the answer can be
    // stale.
    const SAVED: &str = "import { helper } from './lib';\nexport const total = helper + 2;\n";
    assert!(io.set_text(MAIN, SAVED));
    let still = host.snapshot();
    assert_eq!(
        still.text_for_path(Path::new(MAIN)).as_deref(),
        Some(PKG_MAIN_TEXT),
        "after didClose the editor is served the load-time text, not the text on disk and not the buffer"
    );
    assert_eq!(
        still.revision, closed.revision,
        "no revision describes the disk change"
    );
}

/// A file that becomes unreadable (as opposed to deleted) keeps serving its
/// last input. Deletion withdraws the input; unreadability silently keeps it,
/// because a failed read is no evidence of absence.
#[test]
fn a_file_that_becomes_unreadable_keeps_serving_its_last_input() {
    let io = package_fixture();
    let mut host = package_host(io.clone(), None);
    host.load_reachable(&[PathBuf::from(MAIN)]);
    let before = host.snapshot();
    let revision = before.input_revision(Path::new(LIB)).expect("revision");

    io.fail(LIB, "permission denied");
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert_eq!(
        report.files, 3,
        "main, the manifest and the package entry were read; lib was not"
    );
    assert_eq!(report.failures.len(), 1);
    assert_eq!(report.failures[0].0, PathBuf::from(LIB));
    assert!(!report.failures[0].1.is_not_found());

    let after = host.snapshot();
    assert_eq!(
        after.input_revision(Path::new(LIB)),
        Some(revision),
        "the unreadable file's input is neither dropped nor invalidated"
    );
    assert!(!after.inputs().is_absent_file(Path::new(LIB)));
    assert_eq!(
        after.text_for_path(Path::new(LIB)).as_deref(),
        Some(PKG_LIB_TEXT),
        "queries keep answering the stale text"
    );
    assert!(ModuleGraph::new(&after).load(Path::new(LIB)).is_some());
}

/// A **truncated** parent listing is equally unable to prove a name absent: the
/// seam kept only the stable smallest entry, so a file the candidate ladder
/// probes below it may simply have been dropped. The load reports the
/// truncation and publishes no absence, so a file it read survives.
#[test]
fn a_truncated_parent_listing_keeps_the_file_the_load_read() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(
        MAIN,
        "import { helper } from './lib';\nexport const total = helper;\n",
    )
    .add_file(LIB, PKG_LIB_TEXT)
    // A name smaller than `lib.ets`, so with one retained entry the stable
    // smallest prefix holds this file and `lib.ets` falls outside it.
    .add_file(
        "/r1/project/entry/src/main/ets/aaa.ets",
        "export const a = 1;\n",
    );

    let mut host = host_with(io.clone(), Some("5.0.0(12)")).with_load_budget(LoadBudget {
        max_dir_entries: 1,
        ..LoadBudget::default()
    });
    let report = host.load_reachable(&[PathBuf::from(MAIN), PathBuf::from(LIB)]);

    assert!(
        report.truncated,
        "the seam truncated the source listing, so the load is a prefix"
    );
    assert!(
        io.text_reads().contains(&PathBuf::from(LIB)),
        "lib.ets was read successfully: {:?}",
        io.text_reads()
    );
    assert!(
        report.removed.is_empty(),
        "a truncated listing establishes no removal: {:?}",
        report.removed
    );
    assert!(
        !host.inputs().is_absent_file(Path::new(LIB)),
        "the file the load read is never withdrawn by its prefix's silence"
    );
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.text_for_path(Path::new(LIB)).as_deref(),
        Some(PKG_LIB_TEXT)
    );
}

/// An unlistable parent directory (POSIX `chmod 111`: opening a known child
/// succeeds, `readdir` fails) is a load failure, not evidence of absence: the
/// candidate ladder cannot see the directory, so nothing below it resolves and
/// no candidate is published as absent — while a file the load itself read is
/// never withdrawn by the transaction it feeds.
#[test]
fn an_unlistable_parent_keeps_the_file_the_load_read() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(
        MAIN,
        "import { helper } from './lib';\nexport const total = helper;\n",
    )
    .add_file(LIB, PKG_LIB_TEXT)
    .fail(ETS_ROOT, "permission denied");

    let mut host = host_with(io.clone(), Some("5.0.0(12)"));
    let report = host.load_reachable(&[PathBuf::from(MAIN), PathBuf::from(LIB)]);
    assert_eq!(report.files, 2, "both seeds were read through the provider");
    assert!(
        io.text_reads().contains(&PathBuf::from(LIB)),
        "lib.ets was read successfully: {:?}",
        io.text_reads()
    );
    assert!(
        report
            .failures
            .iter()
            .any(|(path, error)| { path == Path::new(ETS_ROOT) && !error.is_not_found() }),
        "the unlistable directory is a reported failure: {:?}",
        report.failures
    );
    assert!(
        report.removed.is_empty(),
        "an unanswerable probe establishes no removal: {:?}",
        report.removed
    );

    // The readable file keeps its input instead of being withdrawn by the
    // absence that follows it.
    assert!(
        host.inputs().file(Path::new(LIB)).is_some(),
        "the file input read from the provider is published"
    );
    assert!(!host.inputs().is_absent_file(Path::new(LIB)));
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.text_for_path(Path::new(LIB)).as_deref(),
        Some(PKG_LIB_TEXT)
    );
    assert!(
        snapshot.file_input(Path::new(MAIN)).is_some(),
        "the other seed survived too"
    );

    // The honest residue: the provider still cannot list the parent, and
    // resolution is listing-based, so the specifier still does not resolve.
    // The difference is that the failure is reported and the file survives,
    // instead of the file being silently recorded as absent.
    let graph = ModuleGraph::new(&snapshot);
    assert!(
        graph.load(Path::new(LIB)).is_some(),
        "the read file still loads from inputs"
    );
    let main = graph.load(Path::new(MAIN)).expect("main");
    assert_eq!(
        graph.resolve_specifier(
            &main,
            "./lib",
            arkts_lsp::text::TextRange::empty(0u32.into())
        ),
        None,
        "an unlistable parent still prevents resolution; it is reported, not hidden"
    );
}

// ------------------------------------ revision, ownership and listings

/// The content revision moves when text, root or language change — so the
/// *same text* arriving for a different `SourceRootId` is a change, while
/// re-arrival for the same root is not.
#[test]
fn the_same_text_for_a_different_source_root_moves_the_revision() {
    let first = SourceRootId::from_raw(101);
    let second = SourceRootId::from_raw(202);
    let mut inputs = Inputs::new();
    assert!(inputs.set_file(
        Path::new(LIB),
        Arc::from(PKG_LIB_TEXT),
        None,
        Some(LanguageKind::ArkTs)
    ));
    let bare = inputs.revision_of(Path::new(LIB)).expect("revision");
    assert!(inputs.set_file(
        Path::new(LIB),
        Arc::from(PKG_LIB_TEXT),
        Some(first),
        Some(LanguageKind::ArkTs)
    ));
    let bound = inputs.revision_of(Path::new(LIB)).expect("revision");
    assert_eq!(bound, bare + 1, "binding a root is a change");
    assert!(!inputs.set_file(
        Path::new(LIB),
        Arc::from(PKG_LIB_TEXT),
        Some(first),
        Some(LanguageKind::ArkTs)
    ));
    assert_eq!(
        inputs.revision_of(Path::new(LIB)),
        Some(bound),
        "identical text, root and language keep the revision"
    );
    assert!(inputs.set_file(
        Path::new(LIB),
        Arc::from(PKG_LIB_TEXT),
        Some(second),
        Some(LanguageKind::ArkTs)
    ));
    assert_eq!(
        inputs.revision_of(Path::new(LIB)),
        Some(bound + 1),
        "a different root must move the revision: its parse config may differ"
    );
}

/// The deepest source root owns a closed file, and a project reload that moves
/// the file into another root moves both its input revision and its parse
/// config.
#[test]
fn the_deepest_root_owns_a_closed_file_and_a_reload_moves_it_between_roots() {
    let inner = format!("{ETS_ROOT}/gen");
    let model = format!("{inner}/model.ts");
    let flat = project_with_modules(
        vec![module_with_packages(
            "entry",
            &PathBuf::from(ROOT).join("entry"),
            Path::new(ETS_ROOT),
            LanguageKind::ArkTs,
            &[],
            None,
        )],
        Some("5.0.0(12)"),
    );
    let nested = project_with_modules(
        vec![
            module_with_packages(
                "entry",
                &PathBuf::from(ROOT).join("entry"),
                Path::new(ETS_ROOT),
                LanguageKind::ArkTs,
                &[],
                None,
            ),
            module_with_packages(
                "generated",
                Path::new(&inner),
                Path::new(&inner),
                LanguageKind::TypeScript,
                &[],
                Some(SdkVersions {
                    compile: Some("5.0.0(18)".to_string()),
                    compatible: None,
                    target: None,
                }),
            ),
        ],
        Some("5.0.0(12)"),
    );

    let io = Arc::new(MemLoaderIo::new());
    io.add_file(&model, "export interface Model {}\n");
    let mut host =
        AnalysisHost::with_loader_io(flat.clone(), Arc::new(SdkModel::empty()), io.clone());
    host.load_reachable(&[PathBuf::from(&model)]);
    let before = host.snapshot();
    let flat_root = before
        .source_root_for_path(Path::new(&model))
        .expect("outer root");
    let flat_config = before
        .parse_config_for_path(Path::new(&model))
        .expect("config");
    let flat_revision = before.input_revision(Path::new(&model)).expect("revision");
    assert_eq!(flat_config.api_level, Some(12));
    assert_eq!(
        before
            .inputs()
            .file(Path::new(&model))
            .expect("input")
            .source_root,
        Some(flat_root)
    );

    host.set_project(nested)
        .expect("the project generation publishes");
    let after = host.snapshot();
    let nested_root = after
        .source_root_for_path(Path::new(&model))
        .expect("inner root");
    assert_ne!(nested_root, flat_root, "the file changed owner");
    let nested_config = after
        .parse_config_for_path(Path::new(&model))
        .expect("config");
    assert_eq!(
        nested_config.api_level,
        Some(18),
        "the new root's api level reaches the closed file"
    );
    assert!(
        after.input_revision(Path::new(&model)).expect("revision") > flat_revision,
        "moving a file between roots must move its input revision"
    );
    assert_eq!(
        after
            .inputs()
            .file(Path::new(&model))
            .expect("input")
            .source_root,
        Some(nested_root)
    );
    assert_eq!(
        before.parse_config_for_path(Path::new(&model)),
        Some(flat_config)
    );
}

/// A file deleted and then recreated between two loads: the revision keeps
/// counting (no reuse), the absence is cleared, the new text wins, and an
/// older snapshot keeps the parse it was captured with.
#[test]
fn a_deleted_then_recreated_file_never_reuses_a_revision() {
    let io = package_fixture();
    let mut host = package_host(io.clone(), None);
    host.load_reachable(&[PathBuf::from(MAIN)]);
    let first = host.snapshot();
    let first_revision = first.input_revision(Path::new(LIB)).expect("revision");
    assert_eq!(
        first.text_for_path(Path::new(LIB)).as_deref(),
        Some(PKG_LIB_TEXT)
    );

    assert!(io.remove(LIB));
    let deleted_report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert!(
        deleted_report
            .removed
            .contains(&PathBuf::from(format!("{ETS_ROOT}/lib"))),
        "the deletion is reported: {:?}",
        deleted_report.removed
    );
    let deleted = host.snapshot();
    assert!(deleted.inputs().is_absent_file(Path::new(LIB)));
    assert!(deleted.text_for_path(Path::new(LIB)).is_none());
    assert!(
        deleted.text_for_path(Path::new(MAIN)).is_some(),
        "the importer is unaffected"
    );

    const SECOND_TEXT: &str = "export const helper = 2;\n";
    io.add_file(LIB, SECOND_TEXT);
    let recreated_report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert_eq!(
        recreated_report.files, 4,
        "the closure is back to four inputs"
    );
    let recreated = host.snapshot();
    assert!(!recreated.inputs().is_absent_file(Path::new(LIB)));
    assert_eq!(
        recreated.text_for_path(Path::new(LIB)).as_deref(),
        Some(SECOND_TEXT),
        "the recreated file's new text is published"
    );
    assert!(
        recreated.input_revision(Path::new(LIB)).expect("revision") > first_revision + 1,
        "the revision counter kept counting across removal and reappearance"
    );
    assert_eq!(
        first.text_for_path(Path::new(LIB)).as_deref(),
        Some(PKG_LIB_TEXT),
        "the old snapshot keeps the text it was captured with"
    );
    // A query on the new snapshot parses the new text, not a stale cache.
    let graph = ModuleGraph::new(&recreated);
    assert!(
        graph
            .load(Path::new(LIB))
            .expect("lib")
            .document
            .text()
            .contains("helper = 2")
    );
}

/// A directory listing that changes while the files stay: only the directory
/// revision moves, the new listing is published, and an older snapshot keeps
/// its own listing.
#[test]
fn a_listing_change_moves_only_the_directory_revision() {
    let io = package_fixture();
    let mut host = package_host(io.clone(), None);
    host.load_reachable(&[PathBuf::from(MAIN)]);
    let first = host.snapshot();
    let dir_revision = first
        .input_revision(Path::new(ETS_ROOT))
        .expect("dir revision");
    let main_revision = first
        .input_revision(Path::new(MAIN))
        .expect("main revision");
    let lib_revision = first.input_revision(Path::new(LIB)).expect("lib revision");
    assert_eq!(
        first
            .inputs()
            .dir(Path::new(ETS_ROOT))
            .expect("listing")
            .files
            .len(),
        2
    );

    const ADDED: &str = "/r1/project/entry/src/main/ets/added.ets";
    io.add_file(ADDED, "export const added = 1;\n");
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert_eq!(
        report.files, 4,
        "the closure itself did not grow; the added file is not imported"
    );

    let second = host.snapshot();
    assert!(
        second.input_revision(Path::new(ETS_ROOT)).expect("dir") > dir_revision,
        "the listing moved"
    );
    assert_eq!(
        second.input_revision(Path::new(MAIN)),
        Some(main_revision),
        "an unchanged file keeps its revision"
    );
    assert_eq!(
        second.input_revision(Path::new(LIB)),
        Some(lib_revision),
        "an unchanged dependency keeps its revision"
    );
    assert_eq!(
        second
            .inputs()
            .dir(Path::new(ETS_ROOT))
            .expect("listing")
            .files
            .len(),
        3,
        "the new listing is published"
    );
    assert_eq!(
        first
            .inputs()
            .dir(Path::new(ETS_ROOT))
            .expect("listing")
            .files
            .len(),
        2,
        "the old snapshot keeps its listing"
    );
    // The new file was not part of the closure, so no load published it and the
    // query phase does **not** read it (`R1-NO-QUERY-IO`): the load fails
    // closed, the graph spends no provider read, and the provider log agrees.
    // A caller that needs the added file must publish it with its own load.
    assert!(second.text_for_path(Path::new(ADDED)).is_none());
    let reads_before = io.read_count();
    let graph = ModuleGraph::new(&second);
    assert!(
        graph.load(Path::new(ADDED)).is_none(),
        "an unpublished file is not read by a query"
    );
    assert_eq!(graph.seam_reads(), 0, "the query read no provider");
    assert_eq!(
        io.read_count(),
        reads_before,
        "and the provider log records no read"
    );

    // The load that publishes it makes the same query answer.
    host.load_reachable(&[PathBuf::from(ADDED)]);
    let published = host.snapshot();
    assert!(published.text_for_path(Path::new(ADDED)).is_some());
    let graph = ModuleGraph::new(&published);
    assert!(graph.load(Path::new(ADDED)).is_some());
    assert_eq!(graph.seam_reads(), 0, "and answering it reads nothing");
}

/// Open/closed equality holds because both sides derive the *language*
/// differently — the editor's `languageId` for an open document, the path
/// extension for a closed file. When the two disagree the configs (and
/// therefore the diagnostics) diverge.
#[test]
fn a_language_id_that_disagrees_with_the_extension_breaks_open_closed_equality() {
    const TS_FILE: &str = "/r1/project/entry/src/main/ets/model.ts";
    const TS_TEXT: &str = "export const model = 1;\n";
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(TS_FILE, TS_TEXT);

    let mut closed_host = host_with(io, Some("5.0.0(12)"));
    closed_host.load_reachable(&[PathBuf::from(TS_FILE)]);
    let closed = closed_host
        .snapshot()
        .parse_config_for_path(Path::new(TS_FILE))
        .expect("closed config");

    let mut open_host = host_with(Arc::new(MemLoaderIo::new()), Some("5.0.0(12)"));
    open_host.open(Document::from_lsp(uri(TS_FILE), "arkts", 1, TS_TEXT));
    let open = open_host
        .snapshot()
        .parse_config_for_path(Path::new(TS_FILE))
        .expect("open config");

    assert_eq!(open.language_mode, LanguageMode::ArkTs);
    assert_eq!(closed.language_mode, LanguageMode::TypeScript);
    assert_ne!(
        closed, open,
        "the equality claim is conditional on the editor agreeing with the extension"
    );
}

// ------------------------------------------------------------- budget

/// The budget bounds the pre-walk package scan too: the scan runs through the
/// budget-enforcing view, stops at the directory limit and reports the cut
/// instead of claiming a complete scan.
#[test]
fn the_budget_bounds_the_package_scan() {
    let io = Arc::new(MemLoaderIo::new());
    // The package scan is demand-driven: the seed names a package,
    // so the walk performs it and the budget bounds it.
    io.add_file(
        MAIN,
        "import { y } from '@scope0/pkg0';\nexport const x = y;\n",
    );
    for index in 0..1200 {
        io.add_file(
            format!("{PKG_ROOT}/@scope{index}/pkg{index}/index.ets"),
            "export const y = 1;\n",
        );
    }
    let model = package_project(None);
    let sdk = SdkModel::empty();
    let budget = LoadBudget {
        max_files: 4096,
        max_dirs: 1024,
        max_rounds: 32,
        ..LoadBudget::default()
    };
    let mut loader = ProjectLoader::new(io.as_ref(), &model, &sdk).with_budget(budget);
    let report = loader.load_reachable(&[PathBuf::from(MAIN)]);
    assert!(
        report.dirs <= budget.max_dirs,
        "the scan read {} directories, inside the {} budget",
        report.dirs,
        budget.max_dirs
    );
    assert!(
        report.provider_dirs <= budget.max_dirs,
        "every distinct listing that reached the provider was under the budget: {}",
        report.provider_dirs
    );
    assert!(
        report.provider_dir_pages <= budget.max_dir_pages,
        "every provider directory page was under the page budget: {}",
        report.provider_dir_pages
    );
    assert!(
        report.truncated,
        "a refused read is reported as truncation, never as a complete scan"
    );
    assert_eq!(
        report.files, 1,
        "the seed is still read (that is how its package import is discovered)"
    );
}

/// A package scan that spends the directory budget does not starve the walk: a
/// spent *directory* budget stops the frontier from extending but not the seed
/// reads, and the cut is reported.
///
/// The directory cap is explicit (`LoadBudget::default` is the *total* project
/// range since, not the old 1024): the claim is about the rule, and
/// the rule is the same number at any cap.
#[test]
fn an_oversized_package_scan_does_not_starve_the_walk() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(
        MAIN,
        "import { helper } from './lib';\nimport { y } from 'pkg0';\nexport const t = helper + y;\n",
    )
    .add_file(LIB, PKG_LIB_TEXT);
    for index in 0..1100 {
        io.add_file(
            format!("{PKG_ROOT}/pkg{index}+1.0.0/index.ets"),
            "export const y = 1;\n",
        );
    }
    let mut host = package_host(io.clone(), None).with_load_budget(LoadBudget {
        max_dirs: 1024,
        ..LoadBudget::default()
    });
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert!(
        report.dirs <= 1024,
        "the package scan stayed inside the directory budget: {}",
        report.dirs
    );
    assert!(report.truncated, "truncation is reported");
    assert_eq!(
        report.files, 2,
        "the seed and the one package entry it names still load before the spent \
         directory budget stops the frontier"
    );
    assert!(host.inputs().file(Path::new(MAIN)).is_some());
    assert!(
        !host.inputs().is_absent_file(Path::new(LIB)),
        "a budget refusal is not a probed absence"
    );
    assert_eq!(
        host.snapshot().provider_reads(),
        0,
        "the snapshot itself was not consulted"
    );
}

/// A deep import chain and a wide seed list both terminate at the round/file
/// budget and say so. The test finishing is the termination evidence; the
/// counts are the honesty evidence.
///
/// Both caps are explicit: `LoadBudget::default` is the *total* project range
/// since (4096 rounds, 65,536 files), so a 100-link chain and a
/// 4,200-seed list sit inside it. The claim is about the budget rule, which is
/// the same at any cap.
#[test]
fn a_deep_chain_and_a_wide_seed_list_terminate_at_the_budget_and_report_it() {
    // Deep: 100 chained files, 32 rounds.
    let io = Arc::new(MemLoaderIo::new());
    for index in 0..100 {
        let next = index + 1;
        let text = if next < 100 {
            format!("import './n{next}';\nexport const n{index} = 1;\n")
        } else {
            format!("export const n{index} = 1;\n")
        };
        io.add_file(format!("{ETS_ROOT}/n{index}.ets"), text);
    }
    let model = project(None);
    let sdk = SdkModel::empty();
    let mut loader = ProjectLoader::new(io.as_ref(), &model, &sdk).with_budget(LoadBudget {
        max_rounds: 32,
        ..LoadBudget::default()
    });
    let report = loader.load_reachable(&[PathBuf::from(format!("{ETS_ROOT}/n0.ets"))]);
    assert_eq!(report.rounds, 32, "the walk stops at the round budget");
    assert!(report.truncated, "an unfinished frontier is truncation");
    assert_eq!(report.files, 32, "one chain link per round");

    // Wide: 4200 seeds against a 4096-file budget.
    let wide = Arc::new(MemLoaderIo::new());
    let seeds: Vec<PathBuf> = (0..4200)
        .map(|index| {
            let path = format!("{ETS_ROOT}/wide{index:04}.ets");
            wide.add_file(&path, "export const w = 1;\n");
            PathBuf::from(path)
        })
        .collect();
    let model = project(None);
    let sdk = SdkModel::empty();
    let mut loader = ProjectLoader::new(wide.as_ref(), &model, &sdk).with_budget(LoadBudget {
        max_files: 4096,
        ..LoadBudget::default()
    });
    let report = loader.load_reachable(&seeds);
    assert!(report.truncated);
    assert_eq!(
        report.files, 4096,
        "the file budget is the hard stop, not the seed count"
    );
    assert_eq!(report.reads(), report.files + report.dirs);
}

// ------------------------------------------- transaction and dependency edge

/// `InputDelta` reports each step, not the net state: a transaction that sets
/// a file and then records it absent reports it in *both* `changed_files` and
/// the absent set while the store ends up with no file input. A consumer that
/// invalidates caches from `changed_files` would be wrong about a file that is
/// not there.
#[test]
fn a_transaction_delta_reports_steps_not_the_net_state() {
    let mut host = host_with(Arc::new(MemLoaderIo::new()), Some("5.0.0(12)"));
    let mut transaction = InputTransaction::new();
    transaction.set_file(
        LIB,
        Arc::from(PKG_LIB_TEXT),
        None,
        Some(LanguageKind::ArkTs),
    );
    transaction.set_absent_file(LIB);
    let delta = host.apply(transaction);
    assert!(delta.changed_file(Path::new(LIB)));
    assert!(delta.recorded_absent(Path::new(LIB)));
    assert!(host.inputs().file(Path::new(LIB)).is_none());
    assert!(host.inputs().is_absent_file(Path::new(LIB)));
    assert!(!delta.is_empty());
}

/// `AnalysisHost::apply` rebinds source roots before applying the store
/// changes, so a transaction whose text is unchanged can move a file's parse
/// config while the store reports an empty delta. The host revision tracks the
/// rebinding too, so two consecutive snapshots cannot share one revision and
/// disagree about a parse config.
#[test]
fn a_rebinding_transaction_moves_the_host_revision() {
    let root_a = SourceRootId::from_raw(11);
    let root_b = SourceRootId::from_raw(22);
    let mut host = host_with(Arc::new(MemLoaderIo::new()), Some("5.0.0(12)"));
    host.set_source_root_config(
        root_a,
        SourceRootConfig {
            api_level: Some(12),
            ..SourceRootConfig::arkts()
        },
    );
    host.set_source_root_config(
        root_b,
        SourceRootConfig {
            api_level: Some(18),
            ..SourceRootConfig::arkts()
        },
    );
    let mut transaction = InputTransaction::new();
    transaction.set_file(
        LIB,
        Arc::from(PKG_LIB_TEXT),
        Some(root_a),
        Some(LanguageKind::ArkTs),
    );
    host.apply(transaction.clone());
    assert_eq!(
        host.snapshot()
            .parse_config_for_path(Path::new(LIB))
            .expect("config")
            .api_level,
        Some(12)
    );

    host.set_file_source_root(&uri(LIB), root_b);
    let rebound = host.snapshot();
    assert_eq!(
        rebound
            .parse_config_for_path(Path::new(LIB))
            .expect("config")
            .api_level,
        Some(18)
    );

    // The identical transaction changes no content, so the delta is empty —
    // but it moves the root binding back, and the host revision moves with it.
    let delta = host.apply(transaction);
    assert!(delta.is_empty());
    let after = host.snapshot();
    assert!(
        after.revision > rebound.revision,
        "the rebinding moved the host revision ({} -> {})",
        rebound.revision,
        after.revision
    );
    assert_eq!(
        after
            .parse_config_for_path(Path::new(LIB))
            .expect("config")
            .api_level,
        Some(12),
        "the parse config moved back to root A"
    );
}

/// `reverse_dependencies` is complete for the snapshot's file table (published
/// inputs plus open documents) and visibly incomplete for project files no
/// load read and no editor opened. This pins the exact boundary the documented
/// scope has to be read with.
#[test]
fn reverse_dependencies_is_complete_only_for_the_snapshot_file_table() {
    const IMPORTER: &str = "/r1/project/entry/src/main/ets/unloaded.ets";
    const IMPORTER_TEXT: &str = "import { helper } from './lib';\nexport const z = helper;\n";
    let io = package_fixture();
    io.add_file(IMPORTER, IMPORTER_TEXT);
    let mut host = package_host(io, None);
    // Only `main`'s closure is loaded: `unloaded.ets` exists on the "disk" but
    // is not read.
    host.load_reachable(&[PathBuf::from(MAIN)]);
    let snapshot = host.snapshot();
    assert!(!snapshot.known_paths().contains(&PathBuf::from(IMPORTER)));

    let graph = ModuleGraph::new(&snapshot);
    let importers: Vec<PathBuf> = graph
        .reverse_dependencies(Path::new(LIB))
        .iter()
        .map(|importer| importer.file.path.clone())
        .collect();
    assert_eq!(importers, vec![PathBuf::from(MAIN)]);
    assert!(
        !importers.contains(&PathBuf::from(IMPORTER)),
        "a file the VFS never read is invisible — the documented incompleteness"
    );

    // Opening it (without any load) puts it in the file table, and the reverse
    // query then sees it.
    host.open(Document::from_path(
        uri(IMPORTER),
        Path::new(IMPORTER),
        1,
        IMPORTER_TEXT,
    ));
    let opened = host.snapshot();
    assert!(opened.known_paths().contains(&PathBuf::from(IMPORTER)));
    let importers: Vec<PathBuf> = ModuleGraph::new(&opened)
        .reverse_dependencies(Path::new(LIB))
        .iter()
        .map(|importer| importer.file.path.clone())
        .collect();
    assert_eq!(
        importers,
        vec![PathBuf::from(MAIN), PathBuf::from(IMPORTER)],
        "open documents join the table, sorted by path"
    );
}

/// Two modules that name the *same* `source_root` directory collapse into one
/// analysis root, and which module's config that root carries depends on
/// `project.modules` order: `ProjectSourceRoots::from_project` inserts into a
/// path-keyed map, so the last module naming the directory supplies the
/// config. Discovery sorts its walk, so a real project's module order is
/// stable; the fixture shows the dependency exists.
#[test]
fn a_duplicated_source_root_config_follows_module_order() {
    fn module(language: LanguageKind) -> ModuleModel {
        module_with_packages(
            "dup",
            Path::new("/r1/dup"),
            Path::new("/r1/dup/src"),
            language,
            &[],
            None,
        )
    }
    fn project_in(order: [LanguageKind; 2]) -> Arc<ProjectModel> {
        Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/r1/dup"),
            workspace_uri: path_to_uri(Path::new("/r1/dup")),
            modules: order.into_iter().map(module).collect(),
            products: Vec::new(),
            sdk: SdkVersions {
                compile: Some("5.0.0(12)".to_string()),
                compatible: None,
                target: None,
            },
            issues: Vec::new(),
            config_digest: "duplicate-root".to_string(),
        })
    }

    // `from_project` inserts into a path-keyed map, so the *last* module
    // naming the directory supplies the config.
    let typescript_last = AnalysisHost::new(
        project_in([LanguageKind::ArkTs, LanguageKind::TypeScript]),
        Arc::new(SdkModel::empty()),
    );
    let arkts_last = AnalysisHost::new(
        project_in([LanguageKind::TypeScript, LanguageKind::ArkTs]),
        Arc::new(SdkModel::empty()),
    );
    let path = Path::new("/r1/dup/src/page.ets");
    let first = typescript_last
        .snapshot()
        .parse_config_for_path(path)
        .expect("config");
    let second = arkts_last
        .snapshot()
        .parse_config_for_path(path)
        .expect("config");
    assert_eq!(first.language_mode, second.language_mode);
    assert_ne!(
        first.features, second.features,
        "the duplicated root's feature set follows module order"
    );
    assert!(
        !first.supports(SyntaxFeature::ArkUiDsl),
        "the TypeScript entry, inserted last, supplied the config"
    );
    assert!(
        second.supports(SyntaxFeature::ArkUiDsl),
        "the ArkTS entry, inserted last, supplied the config"
    );
}

/// The scan's token list catches the import shapes a call-shape-only list is
/// blind to — `use std::fs as handy`, `use std::fs::read`, a `File::`
/// constructor, a module path through another alias, a process spawn and a
/// compile-time `include_str!` — and records the shapes no lexical list can
/// see. `std::env` is deliberately not a token: the scan pins the single
/// production file that spells it as [`ENV_RESIDUAL`].
#[test]
fn the_source_scan_catches_aliasing_and_records_its_lexical_limit() {
    for sneaky in [
        "use std::fs as handy;\nfn q() { let _ = handy::read(\"/x\"); }",
        "use std::fs::read;\nfn q() { let _ = read(\"/x\"); }",
        "fn q() { let _ = std::fs::File::open(\"/x\"); }",
        "fn q() { let _ = s::fs::read(\"/x\"); }",
        "fn q() { let _ = std::process::Command::new(\"ls\").status(); }",
        "fn q() { let _ = include_str!(\"/etc/hosts\"); }",
    ] {
        assert!(
            IMPURITY_TOKENS
                .iter()
                .any(|token| contains_token(sneaky, token)),
            "the scan sees this impurity: {sneaky}"
        );
    }

    // `std::env` stays out of the token list on purpose: it is the recorded
    // residual, and the scan asserts that the set of production files
    // containing it is exactly `src/text/mod.rs`.
    let residual =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/text/mod.rs"))
            .expect("text/mod.rs");
    assert!(
        residual.contains("std::env::current_dir()"),
        "the recorded residual: `path_to_uri` resolves a relative path against the current directory"
    );

    // The honest limit of any lexical scan: a token list cannot follow a call
    // into a helper module or a macro that expands to the path. These are not
    // in the tree; they are what the scan's claim stops short of.
    for invisible in [
        "fn q() { let _ = crate::io_helper::read(\"/x\"); }",
        "fn q() { let _ = fs_path!(\"/x\"); }",
    ] {
        assert!(
            !IMPURITY_TOKENS
                .iter()
                .any(|token| contains_token(invisible, token)),
            "no token list sees this shape: {invisible}"
        );
    }
}
