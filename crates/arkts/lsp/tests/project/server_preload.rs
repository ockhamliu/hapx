//! The server owns one project input database, built at initialization, kept
//! across didOpen/didClose, and replaced by a reload in one atomic transaction.
//!
//! Every claim here is measured rather than argued: `MemLoaderIo` records each
//! provider call, so "the query read nothing" is `read_count()` unchanged and
//! `AnalysisSnapshot::provider_reads() == 0`, not "the source looks IO-free".
//!
//! Coverage:
//! * success — a project preload publishes every source target plus its import
//!   closure, and definition/references/hover reach a closed dependency;
//! * boundary — a spent `LoadBudget` truncates the preload honestly, a save
//!   republishes the saved text, and the completeness signal is pinned in
//!   every state (never preloaded, complete, truncated, unreadable, reloaded);
//! * failure — a missing source root and an unreadable target are reported,
//!   never panic, and never claim completeness; the protocol read window is
//!   shown to report a real read instead of passing on nothing;
//! * cleanup — a reload publishes the new text while the old snapshot keeps the
//!   old inputs and its own completeness value;
//! * protocol — the real server path preloads before the first `didOpen` and
//!   answers a definition into a closed file without another provider read.
//!
//! A closed file has no `textDocument/diagnostic` entry point, and
//! `workspace/diagnostic` still enumerates open documents only. The widened
//! fixture below adds the two resolution ladders the base fixture omits — an
//! installed package and an SDK declaration — plus the hostile provider shapes
//! and the production filesystem path.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arkts_lsp::ServerConfig;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::loader::BatchBudget;
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::analysis::module_graph::ModuleGraph;
use arkts_lsp::analysis::snapshot::{AnalysisSnapshot, InputCompleteness};
use arkts_lsp::base_db::{
    DirCursor, DirListing, DirPage, InputError, LoadOp, LoaderIo, MemLoaderIo, path_key,
};
use arkts_lsp::features::code_action::code_actions;
use arkts_lsp::features::completion::completion;
use arkts_lsp::features::definition::definitions;
use arkts_lsp::features::diagnostics::{internal_diagnostics, stages, to_lsp_diagnostic};
use arkts_lsp::features::document_symbol::document_symbols;
use arkts_lsp::features::folding::folding_ranges;
use arkts_lsp::features::highlight::document_highlight;
use arkts_lsp::features::hover::hover;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::rename;
use arkts_lsp::features::signature_help::signature_help;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::server::commands as lsp_commands;
use arkts_lsp::syntax::parse_with_config;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::answers::codes;
use arkts_lsp_test_support::coords::position_of;
use arkts_lsp_test_support::protocol::await_preload;
use arkts_lsp_test_support::protocol::await_sdk_warmup;
use arkts_lsp_test_support::protocol::definition_request;
use arkts_lsp_test_support::protocol::did_open;
use arkts_lsp_test_support::protocol::initialized;
use arkts_lsp_test_support::protocol::notify;
use arkts_lsp_test_support::protocol::path_uri as uri;
use arkts_lsp_test_support::protocol::request;
use arkts_lsp_test_support::protocol::spawn_server_with_io;
use arkts_lsp_test_support::protocol::uri_of;
use arkts_lsp_test_support::snapshot::diagnostics_for_path;
use arkts_lsp_test_support::snapshot::empty_project;
use arkts_lsp_test_support::snapshot::host_with;
use arkts_lsp_test_support::snapshot::preloaded_host;
use arkts_lsp_test_support::snapshot::single_module_project;
use lsp_server::{Connection, Message, RequestId};

// ------------------------------------------------------------------ fixture

const ROOT: &str = "/r1/server";
const ETS_ROOT: &str = "/r1/server/entry/src/main/ets";
const PAGE: &str = "/r1/server/entry/src/main/ets/page.ets";
const HELPER: &str = "/r1/server/entry/src/main/ets/helper.ets";
/// A source file no import reaches: a project preload still checks it.
const UNUSED: &str = "/r1/server/entry/src/main/ets/pages/unused.ets";
/// A provider path the project never has: the preload publishes it as absent.
const OH_MODULES: &str = "/r1/server/oh_modules";

const PAGE_TEXT: &str = "import { helper } from './helper';\nconst _x = 1;\nconst _x = 2;\nexport const total = helper;\n";
const HELPER_TEXT: &str = "export const helper = 1;\n";
const UNUSED_TEXT: &str = "export const unused = 1;\n";

/// The line/character of the `helper` use in [`PAGE_TEXT`].
const PAGE_HELPER_USE: lsp_types::Position = lsp_types::Position {
    line: 3,
    character: 21,
};

fn project() -> Arc<ProjectModel> {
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
        config_digest: "r1-server-preload".to_string(),
    })
}

fn fixture_io() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT)
        .add_file(HELPER, HELPER_TEXT)
        .add_file(UNUSED, UNUSED_TEXT);
    io
}

fn open(path: &str, text: &str) -> (String, Document) {
    let uri = uri(path);
    (
        uri.clone(),
        Document::from_path(uri, Path::new(path), 1, text),
    )
}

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

// ------------------------------------------------------------- preload table

// The frames `await_preload` reads past while synchronising are deliberately
// **dropped** here: every reader in this file waits through
// `receive_response`, which skips frames until it finds the response it wants,
// so a stashed copy would be a second, never-read queue. A test that needs a
// frame the wait saw (`client/registerCapability`, a trace) must read it from
// the connection with a helper that does not skip, not from a stash.

#[test]
fn preload_enumerates_every_source_target_and_reads_its_closure() {
    let io = fixture_io();
    let mut host = host_with(project(), io.clone());
    assert!(
        !host.project_inputs_complete(),
        "a host that never preloaded has no complete project table"
    );

    let load = host.preload_project();

    // The enumeration covers the source root recursively: the unreferenced
    // `pages/unused.ets` is a check target too, exactly like the two files the
    // import closure reaches.
    let mut targets = load.targets.clone();
    targets.sort();
    assert_eq!(
        targets,
        vec![
            PathBuf::from(HELPER),
            PathBuf::from(PAGE),
            PathBuf::from(UNUSED)
        ]
    );
    assert_eq!(load.report.files, 3, "one input per target");
    assert!(!load.report.truncated);
    assert!(load.report.failures.is_empty());
    assert_eq!(
        load.report.provider_files, 13,
        "each target's text was read through the provider exactly once, plus the \
         ten dependency-fact/config probes the load performs after the walk — the \
         module's `oh-package.json5` so a workspace-package specifier can answer \
         from inputs (), the project-level `build-profile.json5` plus the \
         module's `module.json5` so the declared HSP graph can be resolved from \
         inputs too (), the module's own `build-profile.json5` so the \
         project name model sees the vocabulary it declares without a query read \
         (), the module's `oh_modules/.ohpm/lock.json5` so the \
         dependency plan can report lock versions (-B), and the \
         project-root `oh-package.json5` so root declarations are a frozen fact \
         (-C3.2), the module's FA legacy `config.json`, and the \
         AppScope/hvigor-config/code-linter \
         descriptors the configuration pass publishes: {:?}",
        load.report
    );
    assert!(
        load.report.provider_dirs >= 2,
        "the walk listed the source root and its subdirectory: {:?}",
        load.report
    );

    // Every target is a database input with the planned source root, and the
    // negative probe for the absent `oh_modules` is published as knowledge.
    let snapshot = host.snapshot();
    for path in [PAGE, HELPER, UNUSED] {
        let input = snapshot
            .file_input(Path::new(path))
            .unwrap_or_else(|| panic!("{path} is a published input"));
        assert!(snapshot.document(&uri(path)).is_none(), "{path} is closed");
        assert!(input.source_root.is_some(), "{path} has a source root");
    }
    assert!(
        snapshot.inputs().is_absent_dir(Path::new(OH_MODULES)),
        "the absent package root is a published negative probe"
    );
    assert!(host.project_inputs_complete());
}

#[test]
fn queries_on_a_preloaded_snapshot_read_nothing_from_the_provider() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    let (page_uri, document) = open(PAGE, PAGE_TEXT);
    host.open(document);
    let snapshot = host.snapshot();
    let reads_before = io.read_count();

    // definition, references, hover and the full diagnostic pipeline all run
    // against the same snapshot; none of them may reach the provider.
    let helper_location = location(&uri(HELPER), HELPER_TEXT, "helper", 0);
    assert_eq!(
        definitions(&snapshot, &page_uri, PAGE_HELPER_USE),
        vec![helper_location.clone()]
    );
    let references = references(&snapshot, &page_uri, PAGE_HELPER_USE, true);
    assert!(
        references.contains(&helper_location),
        "the closed declaration is a reference target: {references:?}"
    );
    assert!(
        references
            .iter()
            .any(|location| location.uri == page_uri.parse().unwrap()),
        "the open use is a reference target"
    );
    assert!(hover(&snapshot, &page_uri, PAGE_HELPER_USE).is_some());
    let diagnostics = internal_diagnostics(&snapshot, &page_uri);
    assert!(
        !diagnostics.is_empty(),
        "the fixture is diagnostic-sensitive: {:?}",
        codes(&diagnostics)
    );

    assert_eq!(
        io.read_count(),
        reads_before,
        "a query after the preload reads no provider"
    );
    assert_eq!(snapshot.provider_reads(), 0);

    // Repeating every query on one snapshot repeats each answer and reads
    // nothing.
    assert_eq!(
        definitions(&snapshot, &page_uri, PAGE_HELPER_USE),
        vec![helper_location]
    );
    assert_eq!(
        internal_diagnostics(&snapshot, &page_uri),
        diagnostics,
        "same snapshot, same diagnostics"
    );
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), reads_before);
}

#[test]
fn the_diagnostic_stage_counts_a_read_the_preload_never_published() {
    // The zero above is a measurement, not an artifact: the import-resolution
    // stage reads through the snapshot's layered view, so a dependency the
    // inputs do not hold is one real provider read — counted by both the
    // recorder and `provider_reads()`.
    let io = fixture_io();
    let mut host = host_with(project(), io.clone());
    let (page_uri, document) = open(PAGE, PAGE_TEXT);
    host.open(document);
    let snapshot = host.snapshot();
    let reads_before = io.read_count();

    let diagnostics = internal_diagnostics(&snapshot, &page_uri);

    assert!(
        !diagnostics.is_empty(),
        "the fixture reports diagnostics: {:?}",
        codes(&diagnostics)
    );
    assert!(
        io.read_count() > reads_before,
        "the resolution stage asked the provider for the unpublished dependency"
    );
    assert!(
        snapshot.provider_reads() > 0,
        "the query's reads are counted on the snapshot"
    );
}

// ------------------------------------------------- open/closed equivalence

#[test]
fn a_preloaded_file_is_the_same_file_open_and_closed() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    let (page_uri, document) = open(PAGE, PAGE_TEXT);
    let reads_after_preload = io.read_count();

    // Closed first: the preload published the disk text.
    let closed = host.snapshot();
    let closed_file_id = closed.file_id(&page_uri).expect("interned");
    let closed_config = closed.parse_config_for_uri(&page_uri).expect("config");
    let closed_root = closed.source_root_for_path(Path::new(PAGE)).expect("root");
    let closed_diagnostics = diagnostics_for_path(&closed, Path::new(PAGE));
    assert!(
        !closed_diagnostics.is_empty(),
        "the fixture is diagnostic-sensitive: {:?}",
        codes(&closed_diagnostics)
    );

    // Open: the same FileId, source root, parse config and diagnostics — the
    // editor overlay only supplies the text.
    host.open(document);
    let opened = host.snapshot();
    assert_eq!(opened.file_id(&page_uri), Some(closed_file_id));
    assert_eq!(
        opened.parse_config_for_uri(&page_uri),
        Some(closed_config),
        "open and closed parse identically"
    );
    assert_eq!(
        opened.source_root_for_path(Path::new(PAGE)),
        Some(closed_root)
    );
    let open_diagnostics = internal_diagnostics(&opened, &page_uri);
    assert_eq!(open_diagnostics, closed_diagnostics);

    // Close falls back to the published input instead of withdrawing it.
    host.close(&page_uri);
    let after_close = host.snapshot();
    assert!(
        after_close.document(&page_uri).is_none(),
        "the overlay is gone"
    );
    assert_eq!(after_close.file_id(&page_uri), Some(closed_file_id));
    assert_eq!(
        after_close.text_for_path(Path::new(PAGE)).as_deref(),
        Some(PAGE_TEXT),
        "the disk text is still a database input"
    );
    assert!(after_close.inputs().file(Path::new(PAGE)).is_some());
    assert_eq!(
        after_close.parse_config_for_uri(&page_uri),
        Some(closed_config)
    );
    assert_eq!(
        diagnostics_for_path(&after_close, Path::new(PAGE)),
        closed_diagnostics,
        "opening and closing a file never changes its diagnostics"
    );
    assert_eq!(
        io.read_count(),
        reads_after_preload,
        "the open/close cycle is an overlay change, not a provider read"
    );
}

#[test]
fn a_saved_open_document_publishes_its_text_as_the_input() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io);
    let (helper_uri, document) = open(HELPER, HELPER_TEXT);
    host.open(document);
    let saved_text = "export const helper = 2;\n";
    host.change(
        &helper_uri,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: saved_text.to_string(),
        }],
    )
    .expect("edit");
    assert!(host.save(&helper_uri), "the document is open");

    // Closing falls back to the *saved* text, not to the pre-save one.
    host.close(&helper_uri);
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.text_for_path(Path::new(HELPER)).as_deref(),
        Some(saved_text)
    );
    assert_eq!(
        snapshot
            .inputs()
            .file(Path::new(HELPER))
            .map(|input| input.language),
        Some(Some(LanguageKind::ArkTs)),
        "the saved input keeps the document's language"
    );
}

// -------------------------------------------------------------------- reload

#[test]
fn reload_publishes_new_inputs_and_keeps_old_snapshots_intact() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    let before = host.snapshot();
    let page_input = before.input_revision(Path::new(PAGE));
    let helper_input = before.input_revision(Path::new(HELPER));
    let unused_input = before.input_revision(Path::new(UNUSED));
    let before_revision = before.revision;
    assert_eq!(
        before.text_for_path(Path::new(HELPER)).as_deref(),
        Some(HELPER_TEXT)
    );
    assert!(before.project_inputs_complete());
    let before_complete = before.project_inputs_complete();

    // The dependency changes on disk; the project reload must publish it in
    // one transaction without restarting anything.
    io.set_text(
        HELPER,
        "export const helper = 2;\nexport const extra = 3;\n",
    );
    let mut reloaded = (*project()).clone();
    reloaded.config_digest = "reloaded".to_string();
    let load = host
        .reload_project(Arc::new(reloaded), Arc::new(SdkModel::empty()))
        .expect("the reload publishes");

    assert_eq!(
        load.targets.len(),
        3,
        "the new project enumerates its targets"
    );
    assert!(!load.report.truncated);
    let after = host.snapshot();
    assert!(
        after.revision > before_revision,
        "the reload moved the revision"
    );
    assert_eq!(
        after.text_for_path(Path::new(HELPER)).as_deref(),
        Some("export const helper = 2;\nexport const extra = 3;\n")
    );
    assert_eq!(after.project.config_digest, "reloaded");
    assert!(after.project_inputs_complete());

    // The old snapshot keeps the old text, the old project and its own
    // completeness value.
    assert_eq!(
        before.text_for_path(Path::new(HELPER)).as_deref(),
        Some(HELPER_TEXT)
    );
    assert_eq!(before.project.config_digest, "r1-server-preload");
    assert_eq!(
        before.project_inputs_complete(),
        before_complete,
        "a later reload never moves a captured snapshot's completeness"
    );

    // Only the file whose text changed got a new input revision.
    assert!(
        after.input_revision(Path::new(HELPER)) > helper_input,
        "the changed file got a new input revision"
    );
    assert_eq!(
        after.input_revision(Path::new(PAGE)),
        page_input,
        "an unchanged file kept its input revision"
    );
    assert_eq!(
        after.input_revision(Path::new(UNUSED)),
        unused_input,
        "an unchanged file the import closure never reaches kept its revision"
    );
}

// -------------------------------------------------------- budget and failure

#[test]
fn a_spent_budget_truncates_the_preload_without_panicking() {
    let io = fixture_io();
    let mut host = host_with(project(), io).with_load_budget(LoadBudget {
        max_files: 1,
        max_dirs: 1024,
        max_rounds: 4,
        ..LoadBudget::default()
    });

    let load = host.preload_project();

    assert!(load.report.truncated, "the budget cut the walk short");
    assert!(load.report.files < load.targets.len());
    assert!(
        !host.project_inputs_complete(),
        "a truncated preload must not claim a complete project table"
    );
    // The queries still work: they fall back to what was published.
    let snapshot = host.snapshot();
    assert!(snapshot.text_for_path(Path::new(UNUSED)).is_none());
    assert_eq!(host.revision(), snapshot.revision);
}

#[test]
fn missing_and_unreadable_targets_are_reported_without_panicking() {
    // An unreadable target: the walk reports it, keeps going, and refuses to
    // claim completeness.
    let io = fixture_io();
    io.fail(HELPER, "permission denied");
    let mut host = host_with(project(), io.clone());
    let load = host.preload_project();
    assert_eq!(load.report.failures.len(), 1, "{:?}", load.report.failures);
    assert_eq!(load.report.failures[0].0, PathBuf::from(HELPER));
    assert!(!load.report.truncated);
    assert_eq!(load.report.files, 2, "the other targets still loaded");
    assert!(
        host.snapshot().text_for_path(Path::new(HELPER)).is_none(),
        "a failed read publishes no text"
    );
    assert!(!host.project_inputs_complete());

    // A source root that does not exist is a published negative probe, not a
    // panic, and there is no target to check.
    let io = Arc::new(MemLoaderIo::new());
    let mut empty =
        AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), io.clone());
    let load = empty.preload_project();
    assert!(load.targets.is_empty());
    assert!(!load.report.truncated);
    assert!(load.report.failures.is_empty());
    assert!(
        empty.snapshot().inputs().is_absent_dir(Path::new(ETS_ROOT)),
        "the missing source root is published as an absent directory"
    );
    assert!(
        !empty.project_inputs_complete(),
        "an empty target set is not a complete project table"
    );
}

// -------------------------------------------------------------- completeness

#[test]
fn project_inputs_complete_pins_every_state() {
    let io = fixture_io();

    // Never preloaded.
    let mut host = host_with(project(), io.clone());
    assert_eq!(
        host.input_completeness(),
        InputCompleteness::default(),
        "a fresh host reports the empty value"
    );
    assert!(!host.project_inputs_complete());
    assert!(!host.snapshot().project_inputs_complete());

    // A closure load alone is not a project preload: it reads inputs, but it
    // enumerates no check target and therefore proves nothing about the whole
    // project.
    host.load_reachable(&[PathBuf::from(PAGE)]);
    assert!(host.inputs().file(Path::new(PAGE)).is_some());
    assert_eq!(
        host.input_completeness(),
        InputCompleteness::default(),
        "a closure load leaves the completeness signal alone"
    );
    assert!(!host.project_inputs_complete());

    // Preloaded over the whole project.
    let mut complete = preloaded_host(project(), io.clone());
    let completeness = complete.input_completeness();
    assert_eq!(completeness.targets, 3);
    assert_eq!(completeness.loaded, 3);
    assert!(!completeness.truncated);
    assert_eq!(completeness.failures, 0);
    assert!(complete.project_inputs_complete());
    assert!(complete.snapshot().project_inputs_complete());
    let before_reload = complete.snapshot();

    // Truncated by budget.
    let mut truncated = host_with(project(), fixture_io()).with_load_budget(LoadBudget {
        max_files: 1,
        max_dirs: 1024,
        max_rounds: 4,
        ..LoadBudget::default()
    });
    truncated.preload_project();
    assert!(truncated.input_completeness().truncated);
    assert!(!truncated.project_inputs_complete());

    // Unreadable target.
    let failed_io = fixture_io();
    failed_io.fail(HELPER, "permission denied");
    let mut failed = host_with(project(), failed_io);
    failed.preload_project();
    assert_eq!(failed.input_completeness().failures, 1);
    assert!(!failed.project_inputs_complete());

    // No project modules: nothing is proven, so nothing is complete.
    let mut bare = AnalysisHost::with_loader_io(
        Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from(ROOT),
            workspace_uri: path_to_uri(Path::new(ROOT)),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "bare".to_string(),
        }),
        Arc::new(SdkModel::empty()),
        Arc::new(MemLoaderIo::new()),
    );
    bare.preload_project();
    assert_eq!(bare.input_completeness().targets, 0);
    assert!(!bare.project_inputs_complete());

    // A reload gives the new snapshot its own value and leaves the old one
    // alone.
    io.set_text(HELPER, "export const helper = 2;\n");
    complete
        .reload_project(project(), Arc::new(SdkModel::empty()))
        .expect("the reload publishes");
    assert!(complete.project_inputs_complete());
    assert!(
        before_reload.project_inputs_complete(),
        "the captured snapshot keeps its own value"
    );

    // Swapping the plan in resets the signal: the new plan has no enumeration
    // of its own until a preload runs, and a plan with no modules enumerates no
    // target, so it can never claim completeness.
    let mut replaced = preloaded_host(project(), fixture_io());
    assert!(replaced.project_inputs_complete());
    replaced
        .set_project(empty_project("replaced"))
        .expect("the project generation publishes");
    assert_eq!(
        replaced.input_completeness(),
        InputCompleteness::default(),
        "set_project resets the signal"
    );
    replaced.preload_project();
    assert_eq!(
        replaced.input_completeness().targets,
        0,
        "a plan with no modules enumerates no target"
    );
    assert!(!replaced.project_inputs_complete());
}

// ------------------------------------------------------- closed-file queries

/// The observation `didOpen` performs for a source file the preload never
/// enumerated withdraws the completeness claim, and a following project reload
/// re-establishes it — a reload *is* a fresh enumeration, and its target set
/// includes the new file. Without the observation the claim survives over a
/// table the new file is missing from.
#[test]
fn a_new_source_file_withdraws_the_claim_until_a_reload_re_enumerates() {
    const LATE: &str = "/r1/server/entry/src/main/ets/late.ets";
    const LATE_TEXT: &str = "export const late = 1;\n";
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    assert!(host.project_inputs_complete());

    io.add_file(LATE, LATE_TEXT);
    let (_late_uri, document) = open(LATE, LATE_TEXT);
    host.open_document(document);
    assert!(
        host.inputs().file(Path::new(LATE)).is_some(),
        "the didOpen observation read and published the new file"
    );
    assert!(
        !host.project_inputs_complete(),
        "a source file the enumeration never saw withdraws the claim: {:#?}",
        host.input_completeness()
    );

    let load = host
        .reload_project(project(), Arc::new(SdkModel::empty()))
        .expect("the reload publishes");
    assert!(
        load.targets.contains(&PathBuf::from(LATE)),
        "the reload enumerates the new file: {:?}",
        load.targets
    );
    assert!(
        load.report.failures.is_empty(),
        "{:?}",
        load.report.failures
    );
    assert_eq!(host.input_completeness().targets, 4);
    assert!(
        host.project_inputs_complete(),
        "and re-establishes the claim over the target set it just enumerated"
    );
}

/// A stale absence for a path that now exists is revoked by the `didOpen`
/// observation (one counted loader read), and `didClose` falls back to the
/// published disk text — the absence never returns, and closing cannot invent
/// one.
#[test]
fn a_revoked_absence_does_not_return_on_did_close() {
    const LATE: &str = "/r1/server/entry/src/main/ets/late.ets";
    const LATE_TEXT: &str = "export const late = 1;\n";
    let io = fixture_io();
    io.set_text(
        PAGE,
        "import { late } from './late';\nconst total = late;\n",
    );
    let mut host = preloaded_host(project(), io.clone());
    assert!(
        host.inputs().is_absent_file(Path::new(LATE)),
        "the import target that does not exist yet is published absent"
    );

    io.add_file(LATE, LATE_TEXT);
    let reads_before = io.read_count();
    let (late_uri, document) = open(LATE, LATE_TEXT);
    host.open_document(document);
    assert!(
        io.read_count() > reads_before,
        "the observation asked the provider once"
    );
    assert!(
        !host.inputs().is_absent_file(Path::new(LATE)),
        "the newer observation revoked the stale absence"
    );

    host.close(&late_uri);
    let closed = host.snapshot();
    assert!(closed.document(&late_uri).is_none());
    assert!(
        !closed.inputs().is_absent_file(Path::new(LATE)),
        "closing never turns a published input into an absence"
    );
    assert_eq!(
        closed.text_for_path(Path::new(LATE)).as_deref(),
        Some(LATE_TEXT),
        "the post-close fallback is the published disk text"
    );
    assert_eq!(closed.provider_reads(), 0, "answered from inputs");
}

#[test]
fn closed_files_participate_in_reverse_dependency_semantics() {
    let io = fixture_io();
    let host = preloaded_host(project(), io.clone());
    let _ = open(PAGE, PAGE_TEXT);
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.document_count(),
        0,
        "no document is open in this test"
    );
    let reads_before = io.read_count();

    let graph = ModuleGraph::new(&snapshot);
    let importers = graph.reverse_dependencies(Path::new(HELPER));
    assert_eq!(
        importers
            .iter()
            .map(|importer| importer.file.path.clone())
            .collect::<Vec<_>>(),
        vec![PathBuf::from(PAGE)],
        "the never-opened importer is in the project file table"
    );
    assert_eq!(graph.seam_reads(), 0, "the reverse query read no provider");
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), reads_before);
    assert!(
        snapshot.known_paths().contains(&PathBuf::from(UNUSED)),
        "the file table is the preloaded project, not just the closure"
    );
}

// ----------------------------------------------------------- widened fixture

/// The fixture whose page imports a relative module, an installed package and
/// an SDK declaration at once: the three resolution ladders a preload has to
/// freeze, which the base fixture never exercises.
const WIDE_ROOT: &str = "/sp/project";
const WIDE_ETS: &str = "/sp/project/entry/src/main/ets";
const WIDE_PAGE: &str = "/sp/project/entry/src/main/ets/page.ets";
const WIDE_HELPER: &str = "/sp/project/entry/src/main/ets/helper.ets";
const WIDE_UNUSED: &str = "/sp/project/entry/src/main/ets/pages/unused.ets";
const WIDE_OH_MODULES: &str = "/sp/project/oh_modules";
const PKG_INDEX: &str = "/sp/project/oh_modules/some-lib/index.ets";
const PKG_MANIFEST: &str = "/sp/project/oh_modules/some-lib/oh-package.json5";
const OUTSIDE_ROOT: &str = "/sp/outside/ets";
const OUTSIDE_FILE: &str = "/sp/outside/ets/other.ets";
const OUTSIDE_PAGE: &str = "/sp/outside/ets/page.ets";
const SDK_ROOT: &str = "/sp/sdk";
const SDK_AREA: &str = "/sp/sdk/openharmony/ets/api";
const SDK_KITS: &str = "/sp/sdk/openharmony/ets/kits";
const SDK_COMPONENT: &str = "/sp/sdk/openharmony/ets/component";
const KIT_DIR: &str = "/sp/sdk/openharmony/ets/kits/@kit.ArkUI";
const KIT_INDEX: &str = "/sp/sdk/openharmony/ets/kits/@kit.ArkUI/index.d.ts";
const SDK_DECL: &str = "/sp/sdk/openharmony/ets/api/@ohos.ability.d.ts";

const WIDE_PAGE_TEXT: &str = "import { helper } from './helper';\n\
                              import { packed } from 'some-lib';\n\
                              import { ability } from '@ohos.ability';\n\
                              export const total = helper + packed + ability;\n";
const WIDE_HELPER_TEXT: &str = "export const helper = 1;\n";
const WIDE_UNUSED_TEXT: &str = "export const unused = 1;\n";
const PKG_INDEX_TEXT: &str = "export const packed = 1;\n";
const PKG_MANIFEST_TEXT: &str = "{ main: './index.ets' }\n";
const SDK_DECL_TEXT: &str = "export declare const ability: number;\n";

/// The `helper` use in [`WIDE_PAGE_TEXT`].
const WIDE_HELPER_USE: lsp_types::Position = lsp_types::Position {
    line: 3,
    character: 21,
};

/// One ArkTS module rooted at [`WIDE_ROOT`] with `source_root`, so a test can
/// swap the root (the outside-root case) without rewriting the project.
fn project_at_source_root(source_root: &str, oh_modules: &[&str]) -> Arc<ProjectModel> {
    let oh_modules: Vec<&Path> = oh_modules.iter().map(|path| Path::new(*path)).collect();
    single_module_project(
        Path::new(WIDE_ROOT),
        Path::new(source_root),
        &oh_modules,
        SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        "wide-preload",
    )
}

fn wide_project() -> Arc<ProjectModel> {
    project_at_source_root(WIDE_ETS, &[WIDE_OH_MODULES])
}

/// The synthetic disk for [`wide_project`]: the relative target, an unused
/// target, an installed package with a manifest, and an SDK declaration.
fn wide_fixture_io() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(WIDE_PAGE, WIDE_PAGE_TEXT)
        .add_file(WIDE_HELPER, WIDE_HELPER_TEXT)
        .add_file(WIDE_UNUSED, WIDE_UNUSED_TEXT)
        .add_file(PKG_INDEX, PKG_INDEX_TEXT)
        .add_file(PKG_MANIFEST, PKG_MANIFEST_TEXT)
        .add_file(SDK_DECL, SDK_DECL_TEXT);
    io
}

fn sdk_for(io: &Arc<MemLoaderIo>) -> Arc<SdkModel> {
    Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)))
}

fn empty_sdk() -> Arc<SdkModel> {
    Arc::new(SdkModel::empty())
}

/// A host over [`wide_project`] with an explicit SDK model.
fn sdk_host(io: Arc<MemLoaderIo>, sdk: Arc<SdkModel>) -> AnalysisHost {
    AnalysisHost::with_loader_io(wide_project(), sdk, io)
}

/// [`sdk_host`] after one project preload.
fn preloaded_sdk_host(io: Arc<MemLoaderIo>, sdk: Arc<SdkModel>) -> AnalysisHost {
    let mut host = sdk_host(io, sdk);
    host.preload_project();
    host
}

/// A document at a real filesystem path.
fn document_at(path: &Path, text: &str) -> Document {
    Document::from_path(path_to_uri(path), path, 1, text)
}

/// One recorded provider call, rendered for a failure message.
fn render_load_op(op: &LoadOp) -> String {
    match op {
        LoadOp::ReadDir { path, .. } => format!("dir:{}", path.display()),
        LoadOp::ReadText { path, .. } => format!("text:{}", path.display()),
        LoadOp::ReadBytes { path, .. } => format!("bytes:{}", path.display()),
    }
}

/// The provider calls made after `watermark`, rendered for a failure message.
///
/// One function for every window in this file, so a control that provokes a
/// real read proves *this* measurement reports it rather than a second one.
fn calls_since(io: &MemLoaderIo, watermark: usize) -> Vec<String> {
    io.log()
        .into_iter()
        .skip(watermark)
        .map(|op| render_load_op(&op))
        .collect()
}

/// Run one query on **its own fresh snapshot** (the model a real LSP request
/// follows: one snapshot per request, so the snapshot's read memo is cold) and
/// record the provider calls it made.
fn measure_query(
    table: &mut Vec<(&'static str, usize, Vec<String>)>,
    io: &Arc<MemLoaderIo>,
    host: &AnalysisHost,
    name: &'static str,
    query: impl FnOnce(&AnalysisSnapshot, &str),
) {
    let snapshot = host.snapshot();
    let watermark = io.read_count();
    let before = snapshot.provider_reads();
    query(&snapshot, &uri(WIDE_PAGE));
    let calls: Vec<String> = io
        .log()
        .into_iter()
        .skip(watermark)
        .map(|op| render_load_op(&op))
        .collect();
    let reads = snapshot.provider_reads() - before;
    table.push((name, reads, calls));
}

/// One pass of the whole query surface, one fresh snapshot per query.
fn measure_surface(
    io: &Arc<MemLoaderIo>,
    host: &AnalysisHost,
) -> Vec<(&'static str, usize, Vec<String>)> {
    let mut table: Vec<(&'static str, usize, Vec<String>)> = Vec::new();
    let helper = WIDE_HELPER_USE;
    let total = position_of(WIDE_PAGE_TEXT, "total", 0);
    let range = lsp_types::Range {
        start: total,
        end: lsp_types::Position {
            line: total.line,
            character: total.character + 5,
        },
    };
    measure_query(
        &mut table,
        io,
        host,
        "internal_diagnostics",
        |snapshot, page_uri| {
            let _ = internal_diagnostics(snapshot, page_uri);
        },
    );
    measure_query(
        &mut table,
        io,
        host,
        "resolution_stage",
        |snapshot, page_uri| {
            let config = snapshot
                .parse_config_for_uri(page_uri)
                .expect("parse config");
            let text = snapshot
                .text_for_path(Path::new(WIDE_PAGE))
                .expect("input text");
            let parsed = parse_with_config(&text, config);
            let _ = stages::resolution_diagnostics(snapshot, page_uri, &parsed.module);
        },
    );
    measure_query(&mut table, io, host, "definition", |snapshot, page_uri| {
        let _ = definitions(snapshot, page_uri, helper);
    });
    measure_query(&mut table, io, host, "references", |snapshot, page_uri| {
        let _ = references(snapshot, page_uri, helper, true);
    });
    measure_query(&mut table, io, host, "hover", |snapshot, page_uri| {
        let _ = hover(snapshot, page_uri, helper);
    });
    measure_query(&mut table, io, host, "completion", |snapshot, page_uri| {
        let _ = completion(snapshot, page_uri, total);
    });
    measure_query(&mut table, io, host, "rename", |snapshot, page_uri| {
        let _ = rename(snapshot, page_uri, helper, "renamed");
    });
    measure_query(
        &mut table,
        io,
        host,
        "document_highlight",
        |snapshot, page_uri| {
            let _ = document_highlight(snapshot, page_uri, helper);
        },
    );
    measure_query(
        &mut table,
        io,
        host,
        "code_actions",
        |snapshot, page_uri| {
            let _ = code_actions(snapshot, page_uri, range, None);
        },
    );
    measure_query(
        &mut table,
        io,
        host,
        "document_symbols",
        |snapshot, page_uri| {
            let _ = document_symbols(snapshot, page_uri);
        },
    );
    measure_query(
        &mut table,
        io,
        host,
        "folding_ranges",
        |snapshot, page_uri| {
            let _ = folding_ranges(snapshot, page_uri);
        },
    );
    measure_query(
        &mut table,
        io,
        host,
        "signature_help",
        |snapshot, page_uri| {
            let _ = signature_help(snapshot, page_uri, total);
        },
    );
    measure_query(
        &mut table,
        io,
        host,
        "workspace_report_once",
        |snapshot, _page_uri| {
            let _ = arkts_lsp::features::diagnostics::workspace_report_once(snapshot, &[], &[]);
        },
    );
    table
}

/// The resolution stage over the *closed* wide fixture path (the same pipeline
/// `internal_diagnostics` runs, which needs an open document).
fn stage_diagnostics(snapshot: &AnalysisSnapshot) -> Vec<u32> {
    let config = snapshot
        .parse_config_for_path(Path::new(WIDE_PAGE))
        .expect("parse config");
    let text = snapshot
        .text_for_path(Path::new(WIDE_PAGE))
        .expect("input text");
    let parsed = parse_with_config(&text, config);
    codes(&stages::resolution_diagnostics(
        snapshot,
        &uri(WIDE_PAGE),
        &parsed.module,
    ))
}

// ---------------------------------------------- widened completeness states

/// A source root outside the project root is enumerated and published, and the
/// table claims it complete — but the resolver's containment rule rejects the
/// very imports such a file makes: a relative import from an outside-root file
/// names a target outside `project.root`.
#[test]
fn an_outside_source_root_is_enumerated_but_its_relative_imports_are_rejected() {
    let io = wide_fixture_io();
    io.add_file(
        OUTSIDE_PAGE,
        "import { other } from './other';\nexport const o = other;\n",
    )
    .add_file(OUTSIDE_FILE, "export const other = 1;\n");
    let mut host = AnalysisHost::with_loader_io(
        project_at_source_root(OUTSIDE_ROOT, &[WIDE_OH_MODULES]),
        empty_sdk(),
        io.clone(),
    );
    host.preload_project();
    let snapshot = host.snapshot();

    assert!(
        snapshot.inputs().file(Path::new(OUTSIDE_PAGE)).is_some(),
        "the outside root is enumerated and published"
    );
    assert_eq!(host.input_completeness().targets, 2, "both outside files");
    assert!(
        snapshot.project_inputs_complete(),
        "the outside root is claimed complete"
    );

    let config = snapshot
        .parse_config_for_path(Path::new(OUTSIDE_PAGE))
        .expect("the outside file has a config");
    let text = snapshot
        .text_for_path(Path::new(OUTSIDE_PAGE))
        .expect("the outside file is published");
    let parsed = parse_with_config(&text, config);
    let diagnostics = codes(&stages::resolution_diagnostics(
        &snapshot,
        &path_to_uri(Path::new(OUTSIDE_PAGE)),
        &parsed.module,
    ));
    assert!(
        diagnostics.contains(&4001),
        "the outside root's own relative import is rejected: {diagnostics:?}"
    );
}

/// A file created on disk **after** the preload: the captured completeness does
/// not move and the new file is not in the table, so a snapshot keeps claiming
/// a whole-project answer over a table that is already stale. The claim is
/// made at capture time; the `didOpen` observation is what withdraws it.
#[test]
fn a_file_created_after_the_preload_leaves_the_captured_claim_stale() {
    let io = wide_fixture_io();
    let host = preloaded_sdk_host(io.clone(), empty_sdk());
    let before = host.snapshot();
    assert!(before.project_inputs_complete());

    let created = format!("{WIDE_ETS}/created_later.ets");
    io.add_file(&created, "export const later = 1;\n");
    let after = host.snapshot();

    assert!(
        after.project_inputs_complete(),
        "a new file on disk does not move the captured claim"
    );
    assert!(
        after.inputs().file(Path::new(&created)).is_none(),
        "the new file only enters the table on a reload"
    );
}

// ------------------------------------- per-query reads with SDK and package

/// The zero-read claim in its strongest form, with the shapes the base fixture
/// lacks: an SDK declaration **and** an installed package. Every query is
/// measured on its own fresh snapshot (cold memo, the model a real request
/// follows) and must read nothing.
///
/// Two guards make the empty table mean something:
/// * the fixture's inputs really froze the declaration (the file's text is
///   published, and the target states it is a file, so no area listing is
///   needed to prove the kind), so the zero is the preload's doing;
/// * the *same* fixture without the preload does read, so the measurement is
///   not vacuous.
#[test]
fn preloaded_queries_read_nothing_with_sdk_and_package_shapes() {
    let io = wide_fixture_io();
    let sdk = sdk_for(&io);
    assert!(
        sdk.resolve_package("@ohos.ability").is_some(),
        "the fixture SDK resolves the imported package"
    );
    assert!(
        WIDE_PAGE_TEXT.contains("@ohos.ability"),
        "the measured page really imports the SDK package"
    );
    let mut host = sdk_host(io.clone(), sdk);
    let load = host.preload_project();
    host.open(document_at(Path::new(WIDE_PAGE), WIDE_PAGE_TEXT));

    assert_eq!(load.targets.len(), 3, "page, helper and the unused page");
    let snapshot = host.snapshot();
    assert!(
        snapshot.inputs().file(Path::new(SDK_DECL)).is_some(),
        "the declaration text is a published input: {:?}",
        snapshot.inputs().file_paths().collect::<Vec<_>>()
    );
    assert!(
        snapshot.inputs().dir(Path::new(SDK_AREA)).is_none(),
        "the declaration area is never listed: the typed file target names the \
         declaration itself, so the preload has nothing to probe"
    );

    let table = measure_surface(&io, &host);
    let offenders: Vec<(&str, usize, Vec<String>)> = table
        .iter()
        .filter(|(_, reads, _)| *reads > 0)
        .map(|(name, reads, calls)| (*name, *reads, calls.clone()))
        .collect();
    assert!(
        offenders.is_empty(),
        "the preload makes every query read-free: {offenders:?}"
    );

    // Non-vacuity: the same fixture without a preload must read.
    let cold_io = wide_fixture_io();
    let mut cold = AnalysisHost::with_loader_io(wide_project(), sdk_for(&cold_io), cold_io.clone());
    cold.open(document_at(Path::new(WIDE_PAGE), WIDE_PAGE_TEXT));
    let cold_table = measure_surface(&cold_io, &cold);
    let cold_reads: usize = cold_table.iter().map(|(_, reads, _)| *reads).sum();
    assert!(
        cold_reads > 0,
        "without the preload the same queries read, so the zero above is the preload"
    );
}

// ---------------------------------------------- open / close / save equality

/// Open/closed equivalence field by field, plus the unsaved-edit and save
/// transitions: an edit is an overlay only, closing falls back to the frozen
/// input, and a save republishes the buffer as the new input.
#[test]
fn open_close_and_save_transitions_keep_the_input_frozen() {
    let io = wide_fixture_io();
    let mut host = preloaded_sdk_host(io.clone(), empty_sdk());
    let page_uri = uri(WIDE_PAGE);

    let closed = host.snapshot();
    let closed_file_id = closed.file_id(&page_uri);
    let closed_root = closed.source_root_for_path(Path::new(WIDE_PAGE));
    let closed_config = closed.parse_config_for_path(Path::new(WIDE_PAGE));
    let closed_revision = closed.input_revision(Path::new(WIDE_PAGE));
    let closed_diagnostics = codes(&diagnostics_for_path(&closed, Path::new(WIDE_PAGE)));

    host.open(document_at(Path::new(WIDE_PAGE), WIDE_PAGE_TEXT));
    let opened = host.snapshot();
    assert_eq!(opened.file_id(&page_uri), closed_file_id, "FileId");
    assert_eq!(
        opened.source_root_for_path(Path::new(WIDE_PAGE)),
        closed_root,
        "source root"
    );
    assert_eq!(
        opened.parse_config_for_path(Path::new(WIDE_PAGE)),
        closed_config,
        "parse config"
    );
    assert_eq!(
        opened.input_revision(Path::new(WIDE_PAGE)),
        closed_revision,
        "opening is an overlay, not an input change"
    );
    assert_eq!(
        codes(&internal_diagnostics(&opened, &page_uri)),
        closed_diagnostics,
        "the diagnostic set is open/closed invariant"
    );

    // An unsaved edit is an overlay only: the frozen input keeps the disk text.
    let unsaved = format!("{WIDE_PAGE_TEXT}\nconst edited = 1;\n");
    host.change(
        &page_uri,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: unsaved.clone(),
        }],
    )
    .expect("edit");
    assert_eq!(
        host.snapshot()
            .file_input(Path::new(WIDE_PAGE))
            .map(|input| input.text.to_string()),
        Some(WIDE_PAGE_TEXT.to_string()),
        "the frozen input is untouched by an unsaved edit"
    );
    assert_eq!(
        host.snapshot()
            .text_for_path(Path::new(WIDE_PAGE))
            .as_deref(),
        Some(unsaved.as_str()),
        "while open, the overlay text is what the query path sees"
    );
    host.close(&page_uri);
    let after_close = host.snapshot();
    assert_eq!(
        after_close.text_for_path(Path::new(WIDE_PAGE)).as_deref(),
        Some(WIDE_PAGE_TEXT),
        "didClose falls back to the published disk text, never to the buffer"
    );
    assert_eq!(
        after_close.input_revision(Path::new(WIDE_PAGE)),
        closed_revision,
        "closing does not move the input revision"
    );
    assert!(after_close.document(&page_uri).is_none());
    assert_eq!(
        codes(&internal_diagnostics(&after_close, &page_uri)),
        Vec::<u32>::new(),
        "a closed file has no open-document diagnostics"
    );

    // A save publishes the buffer: the fallback after the next close is the
    // *saved* text, not the pre-save one.
    host.open(document_at(Path::new(WIDE_PAGE), WIDE_PAGE_TEXT));
    let saved_text = format!("{WIDE_PAGE_TEXT}\nconst saved = 1;\n");
    host.change(
        &page_uri,
        3,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: saved_text.clone(),
        }],
    )
    .expect("edit");
    assert!(host.save(&page_uri), "the URI is an open document");
    let after_save = host.snapshot();
    assert_eq!(
        after_save.text_for_path(Path::new(WIDE_PAGE)).as_deref(),
        Some(saved_text.as_str()),
        "didSave republishes the buffer as the input"
    );
    assert_ne!(
        after_save.input_revision(Path::new(WIDE_PAGE)),
        closed_revision,
        "the saved text is a new input revision"
    );
    host.close(&page_uri);
    assert_eq!(
        host.snapshot()
            .text_for_path(Path::new(WIDE_PAGE))
            .as_deref(),
        Some(saved_text.as_str()),
        "the post-close fallback is the saved text"
    );
    assert!(!host.save(&page_uri), "saving a closed URI answers false");
}

/// A file that never reached the provider at all: the overlay opens, and
/// closing it leaves no fallback text.
#[test]
fn closing_a_never_persisted_overlay_keeps_no_fallback_text() {
    let io = wide_fixture_io();
    let mut host = preloaded_sdk_host(io, empty_sdk());
    let scratch = format!("{WIDE_ETS}/scratch.ets");
    let scratch_uri = uri(&scratch);
    host.open_document(document_at(
        Path::new(&scratch),
        "export const scratch = 1;\n",
    ));
    assert!(host.snapshot().document(&scratch_uri).is_some());
    host.close(&scratch_uri);
    let closed = host.snapshot();
    assert!(closed.document(&scratch_uri).is_none());
    assert!(
        closed.text_for_path(Path::new(&scratch)).is_none(),
        "a never-persisted file has no fallback text"
    );
}

/// UTF-16 ranges are unaffected by the preload path: a non-ASCII comment inside
/// the import statement keeps its UTF-16 (not byte) range.
#[test]
fn a_preloaded_document_keeps_its_utf16_ranges() {
    let text = "import { /* 变量😀 */ missing } from './ghost';\nconst total = 1;\n";
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(WIDE_PAGE, text);
    let mut host = sdk_host(io.clone(), empty_sdk());
    host.preload_project();
    host.open(document_at(Path::new(WIDE_PAGE), text));
    let snapshot = host.snapshot();
    let doc = snapshot.document(&uri(WIDE_PAGE)).expect("open document");
    let diagnostics = internal_diagnostics(&snapshot, &uri(WIDE_PAGE));
    let lsp = to_lsp_diagnostic(doc, &diagnostics[0]);
    assert_eq!(lsp.range.start.character, 0);
    assert_eq!(
        lsp.range.end.character,
        text.lines().next().expect("line").encode_utf16().count() as u32,
        "the range is UTF-16, not bytes"
    );
}

// ------------------------------------------------------------ hostile IO

/// A provider whose listing is self-referential: the symlink-cycle shape
/// without real symlinks.
#[derive(Debug)]
struct CyclicIo {
    files: Mutex<Vec<(PathBuf, String)>>,
    reads: AtomicUsize,
}

impl CyclicIo {
    fn new() -> CyclicIo {
        CyclicIo {
            files: Mutex::new(Vec::new()),
            reads: AtomicUsize::new(0),
        }
    }

    fn add_file(&self, path: impl Into<PathBuf>, text: impl Into<String>) -> &CyclicIo {
        self.files
            .lock()
            .expect("files")
            .push((path.into(), text.into()));
        self
    }
}

impl LoaderIo for CyclicIo {
    fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.files
            .lock()
            .expect("files")
            .iter()
            .find(|(path, _)| path_key(path) == path_key(file))
            .map(|(_, text)| Arc::from(text.as_str()))
            .ok_or_else(|| InputError::not_found(file))
    }

    fn read_dir_page(
        &self,
        dir: &Path,
        _limit: usize,
        _after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        let key = path_key(dir);
        if key == path_key(Path::new(WIDE_ETS)) {
            let files: Vec<PathBuf> = self
                .files
                .lock()
                .expect("files")
                .iter()
                .map(|(path, _)| path_key(path))
                .filter(|path| path.parent().map(path_key) == Some(key.clone()))
                .collect();
            // The cycle: the source root lists itself as its own child. The
            // fixture's listing is far smaller than any page the tests use, so
            // one complete page is a faithful answer.
            return Ok(DirPage::complete(DirListing::new(
                files,
                vec![key.clone()],
                Vec::new(),
            )));
        }
        Ok(DirPage::complete(DirListing::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )))
    }
}

/// A self-referential listing must not hang or panic: the walk's visited set
/// and the directory budget bound it, and the real target is still found.
#[test]
fn a_self_referential_directory_listing_terminates() {
    let io = Arc::new(CyclicIo::new());
    io.add_file(WIDE_PAGE, WIDE_PAGE_TEXT);
    let mut host = AnalysisHost::with_loader_io(wide_project(), empty_sdk(), io.clone());
    let load = host.preload_project();
    assert!(
        load.targets.iter().any(|path| path == Path::new(WIDE_PAGE)),
        "the real target is still found: {:?}",
        load.targets
    );
    assert!(io.reads.load(Ordering::Relaxed) > 0);
}

/// The `failures` clause of [`InputCompleteness::is_complete`], pinned where
/// the base fixture cannot reach it: an unlistable child directory is a
/// failure, yet every enumerated target is still published (`targets ==
/// loaded`). Only the failure count can make this table incomplete.
#[test]
fn an_unlistable_child_directory_alone_makes_the_table_incomplete() {
    let io = wide_fixture_io();
    io.add_dir(format!("{WIDE_ETS}/sub"));
    io.add_file(
        format!("{WIDE_ETS}/sub/inner.ets"),
        "export const inner = 1;\n",
    );
    io.fail(format!("{WIDE_ETS}/sub"), "permission denied");
    let mut host = sdk_host(io.clone(), empty_sdk());
    let load = host.preload_project();
    let completeness = host.input_completeness();
    assert!(
        completeness.failures > 0,
        "the unlistable child is a failure: {:?}",
        load.report.failures
    );
    assert_eq!(
        completeness.targets, completeness.loaded,
        "every enumerated target is still published"
    );
    assert!(!completeness.is_complete());
    assert!(!host.project_inputs_complete());
}

/// A deep directory chain with a spent directory budget truncates honestly.
#[test]
fn a_deep_directory_chain_truncates_honestly() {
    let io = Arc::new(MemLoaderIo::new());
    let mut deep = WIDE_ETS.to_string();
    for level in 0..40 {
        deep.push_str(&format!("/d{level}"));
    }
    io.add_file(format!("{deep}/deep.ets"), "export const deep = 1;\n");
    io.add_file(WIDE_PAGE, WIDE_PAGE_TEXT);
    let mut host = AnalysisHost::with_loader_io(wide_project(), empty_sdk(), io.clone())
        .with_load_budget(LoadBudget {
            max_files: 1024,
            max_dirs: 3,
            max_rounds: 32,
            ..LoadBudget::default()
        });
    host.preload_project();
    let completeness = host.input_completeness();
    assert!(
        completeness.truncated,
        "a spent directory budget must be reported"
    );
    assert!(!completeness.is_complete());
}

/// Hostile seeds — duplicates, a path that does not exist, and a relative
/// path — never panic and never invent a publication.
#[test]
fn hostile_load_seeds_never_panic() {
    let io = wide_fixture_io();
    let mut host = sdk_host(io.clone(), empty_sdk());
    let duplicate = host.load_reachable(&[
        PathBuf::from(WIDE_PAGE),
        PathBuf::from(WIDE_PAGE),
        PathBuf::from(WIDE_PAGE),
    ]);
    let missing = format!("{WIDE_ETS}/no-such.ets");
    let _ = host.load_reachable(&[PathBuf::from(&missing)]);
    let _ = host.load_reachable(&[PathBuf::from("page.ets")]);
    assert!(duplicate.files >= 1, "the duplicate seed still loads");
    assert!(
        host.snapshot().inputs().is_absent_file(Path::new(&missing)),
        "a missing seed is published as absent"
    );
}

/// A preload whose budget is zero: nothing loads, nothing completes, no panic.
#[test]
fn a_zero_budget_preload_reports_incompleteness() {
    let io = wide_fixture_io();
    let mut host = sdk_host(io.clone(), empty_sdk()).with_load_budget(LoadBudget {
        max_files: 0,
        max_dirs: 0,
        max_rounds: 0,
        ..LoadBudget::default()
    });
    host.preload_project();
    let completeness = host.input_completeness();
    assert!(!completeness.is_complete());
    assert!(completeness.truncated, "a zero budget is a truncation");
    assert_eq!(completeness.loaded, 0);
}

// --------------------------------------------- production provider and SDK

/// The same fixture as a real tempdir tree, run entirely through the production
/// filesystem provider (`AnalysisHost::new`, `SdkModel::new`): a declaration
/// probed as a directory is a not-found, not a failure; the table completes;
/// the cross-file rename is allowed.
#[test]
fn the_production_provider_completes_and_allows_a_cross_file_rename() {
    let temp = tempfile::tempdir().expect("tempdir");
    let ets = temp.path().join("entry/src/main/ets");
    std::fs::create_dir_all(ets.join("pages")).expect("source root");
    std::fs::write(
        temp.path().join("build-profile.json5"),
        PROTOCOL_BUILD_PROFILE,
    )
    .expect("build profile");
    std::fs::write(
        temp.path().join("entry/src/main/module.json5"),
        PROTOCOL_MODULE_MANIFEST,
    )
    .expect("module manifest");
    let page = ets.join("pages/Index.ets");
    let helper = ets.join("helper.ets");
    let text = "import { helper } from '../helper';\nimport { ability } from '@ohos.ability';\nconst total = helper + ability;\n";
    std::fs::write(&page, text).expect("page");
    std::fs::write(&helper, WIDE_HELPER_TEXT).expect("helper");

    let sdk_root = temp.path().join("sdk");
    let api = sdk_root.join("openharmony/ets/api");
    std::fs::create_dir_all(&api).expect("sdk api");
    std::fs::write(api.join("@ohos.ability.d.ts"), SDK_DECL_TEXT).expect("sdk declaration");

    let project =
        Arc::new(ProjectModel::discover_with_error(temp.path()).expect("the project discovers"));
    let sdk = Arc::new(SdkModel::new(sdk_root));
    assert!(
        sdk.resolve_package("@ohos.ability").is_some(),
        "the production SDK model resolves the declaration"
    );
    let mut host = AnalysisHost::new(project, sdk);
    let load = host.preload_project();
    host.open(document_at(&page, text));
    let snapshot = host.snapshot();

    let completeness = host.input_completeness();
    let failure_paths: Vec<String> = load
        .report
        .failures
        .iter()
        .map(|(path, error)| format!("{}:{error:?}", path.display()))
        .collect();
    let rename_outcome = match rename(
        &snapshot,
        &path_to_uri(&page),
        position_of(text, "helper + ability", 0),
        "renamed",
    ) {
        Ok(Some(plan)) => format!(
            "ok:{}",
            plan.changes.map(|changes| changes.len()).unwrap_or(0)
        ),
        Ok(None) => "none".to_string(),
        Err(error) => format!("err:{error:?}"),
    };
    assert_eq!(
        completeness.failures, 0,
        "the production provider reaches the declaration as a typed file target, \
         so the preload reports no failure: {failure_paths:?}"
    );
    assert!(completeness.is_complete());
    assert!(
        rename_outcome.starts_with("ok:"),
        "the cross-file rename is allowed: {rename_outcome}"
    );
}

/// The untouched SDK areas and the price of first touching them. The preload
/// freezes only the declaration **file** a project file reaches; the typed
/// target never lists `<sdk>/openharmony/ets/api`, and
/// `<sdk>/openharmony/ets/kits` stays unpublished when nothing imports from
/// it, so the first probe of either is still a real read.
/// `project_inputs_complete()` answers for the *project's* check targets only.
#[test]
fn untouched_sdk_areas_stay_unfrozen_while_the_project_table_is_complete() {
    let io = wide_fixture_io();
    io.add_file(KIT_INDEX, "export declare const kit: number;\n")
        .add_file(
            format!("{SDK_COMPONENT}/button.d.ts"),
            "export declare const Button: number;\n",
        );
    let mut host = sdk_host(io.clone(), sdk_for(&io));
    host.preload_project();
    host.open(document_at(Path::new(WIDE_PAGE), WIDE_PAGE_TEXT));
    let snapshot = host.snapshot();

    assert!(
        snapshot.project_inputs_complete(),
        "the project's own table is complete"
    );
    assert!(
        snapshot.inputs().dir(Path::new(SDK_AREA)).is_none(),
        "the reached declaration is a typed file target, so its area is never listed"
    );
    assert!(
        snapshot.inputs().dir(Path::new(SDK_KITS)).is_none(),
        "an SDK area no project file reaches stays unpublished"
    );

    let before = snapshot.provider_reads();
    {
        use arkts_lsp::base_db::InputView;
        let view = snapshot.input_view();
        let _ = view.answer_dir(Path::new(SDK_AREA));
        let after_area = snapshot.provider_reads();
        let _ = view.answer_dir(Path::new(SDK_KITS));
        let after_kits = snapshot.provider_reads();
        let _ = view.answer_dir(Path::new(KIT_INDEX));
        let after_kit_entry = snapshot.provider_reads();
        assert!(
            after_area > before,
            "the first declaration-area listing is a real provider read"
        );
        assert!(after_kits > after_area, "so is the first kits listing");
        assert!(
            after_kit_entry >= after_kits,
            "and the entry probe below it is at least one more call"
        );
    }
}

/// The frozen half of the same question: when the page imports `@kit.ArkUI`,
/// the preload publishes the kit declaration **file** the typed target names —
/// the model already says the target is that file, so no directory listing is
/// part of the preload — and the kit query reads nothing.
#[test]
fn an_imported_kit_area_is_frozen_by_the_preload() {
    let io = wide_fixture_io();
    io.add_file(KIT_INDEX, "export declare const kit: number;\n");
    let kit_text = "import { kit } from '@kit.ArkUI';\nconst total = kit;\n";
    io.set_text(WIDE_PAGE, kit_text);
    let mut host = sdk_host(io.clone(), sdk_for(&io));
    host.preload_project();
    host.open(document_at(Path::new(WIDE_PAGE), kit_text));
    let snapshot = host.snapshot();
    assert!(
        snapshot.inputs().file(Path::new(KIT_INDEX)).is_some(),
        "the kit declaration text is frozen once a project file imports the kit"
    );
    assert!(
        snapshot.inputs().dir(Path::new(KIT_DIR)).is_none(),
        "the kit declaration is a typed file target, so its directory is not listed"
    );

    let mut table: Vec<(&'static str, usize, Vec<String>)> = Vec::new();
    measure_query(
        &mut table,
        &io,
        &host,
        "definition",
        |snapshot, page_uri| {
            let _ = definitions(snapshot, page_uri, position_of(kit_text, "kit", 0));
        },
    );
    measure_query(
        &mut table,
        &io,
        &host,
        "internal_diagnostics",
        |snapshot, page_uri| {
            let _ = internal_diagnostics(snapshot, page_uri);
        },
    );
    let reads: usize = table.iter().map(|(_, reads, _)| *reads).sum();
    assert_eq!(
        reads, 0,
        "a frozen kit area answers without a read: {table:?}"
    );
}

/// The definition of a name imported from an SDK package enters the
/// **declaration inside the SDK file**, not the import site in the page: the
/// SDK model resolves `@ohos.ability` to a typed file target, so the query
/// path reaches the declaration the import names.
///
/// This test used to pin the opposite. Before the typed target, the resolved
/// declaration was probed as a package *directory*, found no entry inside it,
/// and the query fell back to the import-site token — a defect, not a
/// contract (`docs/arkts-lsp-design.md`).
#[test]
fn a_definition_into_an_sdk_import_enters_the_sdk_declaration() {
    let io = wide_fixture_io();
    let mut host = sdk_host(io.clone(), sdk_for(&io));
    host.preload_project();
    host.open(document_at(Path::new(WIDE_PAGE), WIDE_PAGE_TEXT));
    let snapshot = host.snapshot();
    assert!(
        snapshot.inputs().file(Path::new(SDK_DECL)).is_some(),
        "the declaration text is frozen"
    );
    let position = position_of(WIDE_PAGE_TEXT, "ability", 0);
    let resolved = definitions(
        &snapshot,
        &uri(WIDE_PAGE),
        lsp_types::Position {
            line: position.line,
            character: position.character + 1,
        },
    );
    assert_eq!(
        resolved,
        vec![location(&uri(SDK_DECL), SDK_DECL_TEXT, "ability", 0)],
        "the definition enters the SDK declaration, not the project import site"
    );
}

/// The widened fixture is what the tests above assume: the preload publishes
/// every source file and the SDK + package fixture resolves every import.
#[test]
fn the_wide_fixture_publishes_its_sources_and_resolves_every_import() {
    let io = wide_fixture_io();
    let host = preloaded_sdk_host(io.clone(), sdk_for(&io));
    let snapshot = host.snapshot();
    assert!(
        snapshot.known_paths().len() >= 3,
        "the preload published the source files: {:?}",
        snapshot.known_paths()
    );
    assert!(snapshot.text_for_path(Path::new(WIDE_HELPER)).is_some());
    assert!(snapshot.text_for_path(Path::new(WIDE_PAGE)).is_some());
    assert!(
        stage_diagnostics(&snapshot).is_empty(),
        "the SDK + package fixture resolves every import: {:?}",
        stage_diagnostics(&snapshot)
    );
}

// ------------------------------------------------------------------ protocol

/// The protocol fixture on disk: discovery reads these manifests, the paired
/// in-memory provider holds the same source text.
struct ProtocolFixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    io: Arc<MemLoaderIo>,
}

/// `build-profile.json5` + one module whose source root is
/// `entry/src/main/ets`, with the same hermetic text the provider holds.
fn protocol_fixture() -> ProtocolFixture {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    let ets = root.join("entry/src/main/ets");
    std::fs::create_dir_all(ets.join("pages")).expect("source root");
    std::fs::write(root.join("build-profile.json5"), PROTOCOL_BUILD_PROFILE)
        .expect("build profile");
    std::fs::write(
        root.join("entry/src/main/module.json5"),
        PROTOCOL_MODULE_MANIFEST,
    )
    .expect("module manifest");
    std::fs::write(ets.join("pages/Index.ets"), PROTOCOL_PAGE_TEXT).expect("page");
    std::fs::write(ets.join("helper.ets"), PROTOCOL_HELPER_TEXT).expect("helper");

    let io = Arc::new(MemLoaderIo::new());
    io.add_file(ets.join("pages/Index.ets"), PROTOCOL_PAGE_TEXT)
        .add_file(ets.join("helper.ets"), PROTOCOL_HELPER_TEXT);
    ProtocolFixture {
        _temp: temp,
        root,
        io,
    }
}

const PROTOCOL_BUILD_PROFILE: &str = "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n";
const PROTOCOL_MODULE_MANIFEST: &str = "{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n  \"srcEntry\": \"./ets/pages/Index.ets\"\n}\n";
const PROTOCOL_PAGE_TEXT: &str = "import { helper } from '../helper';\nconst total = helper;\n";
const PROTOCOL_HELPER_TEXT: &str = "export const helper = 1;\n";
const PROTOCOL_RELOADED_HELPER_TEXT: &str = "// moved\nexport const helper = 2;\n";

fn initialize_request(workspace: &Path) -> Message {
    request(
        1,
        "initialize",
        lsp_types::InitializeParams {
            process_id: None,
            capabilities: lsp_types::ClientCapabilities::default(),
            workspace_folders: Some(vec![lsp_types::WorkspaceFolder {
                uri: uri_of(workspace),
                name: "r1-server-preload".to_string(),
            }]),
            ..lsp_types::InitializeParams::default()
        },
    )
}

// divergence: same signature as arkts_lsp_test_support::protocol::did_close, but the body means something the shared one must not.
fn did_close(uri: &str) -> Message {
    notify(
        "textDocument/didClose",
        lsp_types::DidCloseTextDocumentParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: uri.parse().expect("valid URI"),
            },
        },
    )
}

/// Send `shutdown`, wait for its response, then `exit`: the server treats an
/// `exit` without a preceding `shutdown` as a protocol violation.
fn shutdown(connection: &Connection) {
    connection
        .sender
        .send(request(90, "shutdown", serde_json::Value::Null))
        .unwrap();
    receive_response(connection, 90);
    connection
        .sender
        .send(notify("exit", serde_json::Value::Null))
        .unwrap();
}

// divergence: the signature differs from arkts_lsp_test_support::protocol::receive_response (arity or return type).
/// Wait for the response to `id`. An error response is returned as
/// `{"error": <message>, "code": <code>}` so a test can assert on a failed
/// request without a second channel; every success keeps its raw result.
fn receive_response(connection: &Connection, id: i32) -> serde_json::Value {
    loop {
        match connection.receiver.recv_timeout(Duration::from_secs(15)) {
            Ok(Message::Response(response)) => {
                if response.id == RequestId::from(id) {
                    return match response.response_result {
                        Ok(value) => value,
                        Err(error) => serde_json::json!({
                            "error": error.message,
                            "code": error.code as i64,
                        }),
                    };
                }
            }
            Ok(_) => {}
            Err(_) => {
                panic!("no response to {id} arrived before the server closed or the wait elapsed")
            }
        }
    }
}

/// The `arkts/reloadProject` answer, as the server serializes it.
#[derive(Debug, serde::Deserialize)]
struct ReloadReport {
    revision: u64,
    targets: usize,
    loaded: usize,
    files: usize,
    truncated: bool,
    failures: usize,
    complete: bool,
}

#[test]
fn the_real_server_preloads_the_project_before_the_first_did_open() {
    let fixture = protocol_fixture();
    let page = fixture.root.join("entry/src/main/ets/pages/Index.ets");
    let helper = fixture.root.join("entry/src/main/ets/helper.ets");
    let configuration = ServerConfig::new(
        fixture.root.clone(),
        fixture.root.join("sdk"),
        fixture.root.join("cache"),
    );
    let (client, handle) = spawn_server_with_io(configuration, fixture.io.clone());

    client
        .sender
        .send(initialize_request(&fixture.root))
        .unwrap();
    receive_response(&client, 1);

    // The preload is **stepped**: `initialize` answers as soon as the
    // build is in flight, and the state owner advances it a bounded number of
    // steps per message. So the reads land around the handshake rather than
    // strictly before it, and the editor still has not opened anything.
    //
    // What the preload reads does not change, and neither does the point of this
    // test: by the time a request is served, both source files and the module's
    // seven dependency-fact inputs — the project-level `build-profile.json5`,
    // the module's own `build-profile.json5`, `oh-package.json5`,
    // `src/main/module.json5`, the project's root `oh-package.json5` (issue
    // -C3.2), the module-level `oh-package.json5` and the module's
    // `oh_modules/.ohpm/lock.json5` (-B's declared set and lock
    // versions), not-found probes in this in-memory fixture but provider calls
    // like any other, made after the walk so they cannot starve it (,
    // and ) — have been read through the provider.
    let manifest = fixture.root.join("entry/oh-package.json5");
    client.sender.send(initialized()).unwrap();
    let _ = await_preload(&client);

    let mut loaded = fixture.io.text_reads();
    loaded.sort();
    let mut expected = vec![
        page.clone(),
        helper.clone(),
        manifest,
        fixture.root.join("build-profile.json5"),
        fixture.root.join("AppScope/app.json5"),
        fixture.root.join("hvigor/hvigor-config.json5"),
        fixture.root.join("code-linter.json5"),
        fixture.root.join("entry/build-profile.json5"),
        fixture.root.join("entry/src/main/module.json5"),
        fixture.root.join("entry/src/main/config.json"),
        fixture.root.join("entry/oh_modules/.ohpm/lock.json5"),
        fixture.root.join("oh-package.json5"),
    ];
    expected.sort();
    assert_eq!(
        loaded, expected,
        "the initialize-time preload read the project, and only the project"
    );

    // The build published before the first *request* is served: the handshake
    // itself deliberately does not wait for it, which is what keeps a server on a
    // large project from looking dead at startup.
    assert!(
        !fixture.io.log().is_empty(),
        "the preload did read through the provider"
    );

    // The editor opens only the importer ...
    let page_uri = path_to_uri(&page);
    let helper_uri = path_to_uri(&helper);
    client
        .sender
        .send(did_open(&page_uri, 1, PROTOCOL_PAGE_TEXT))
        .unwrap();
    let position = lsp_types::Position {
        line: 1,
        character: 14,
    };
    client
        .sender
        .send(definition_request(2, &page_uri, position))
        .unwrap();
    let result: Option<lsp_types::GotoDefinitionResponse> =
        serde_json::from_value(receive_response(&client, 2)).unwrap();
    let response = result.expect("the definition resolves into the closed dependency");
    let lsp_types::GotoDefinitionResponse::Array(mut locations) = response else {
        panic!("expected the Location array shape, got {response:?}");
    };
    assert_eq!(locations.len(), 1, "exactly one location: {locations:?}");
    let location = locations.pop().expect("one location");
    assert_eq!(location.uri, uri_of(&helper));
    assert_eq!(
        location.range.start,
        lsp_types::Position {
            line: 0,
            character: 13
        }
    );
    let after_first_query = fixture.io.read_count();

    // ... opens and closes the dependency, and asks again: the closed file is
    // still an input, so the query reads nothing.
    client
        .sender
        .send(did_open(&helper_uri, 1, PROTOCOL_HELPER_TEXT))
        .unwrap();
    client.sender.send(did_close(&helper_uri)).unwrap();
    let after_close = fixture.io.read_count();
    client
        .sender
        .send(definition_request(3, &page_uri, position))
        .unwrap();
    let result: Option<lsp_types::GotoDefinitionResponse> =
        serde_json::from_value(receive_response(&client, 3)).unwrap();
    assert_eq!(
        result,
        Some(lsp_types::GotoDefinitionResponse::Array(vec![location])),
        "closing the dependency never removes it from the input table"
    );
    assert_eq!(
        fixture.io.read_count(),
        after_close,
        "the didClose + definition path read no provider"
    );
    assert!(
        after_close <= after_first_query,
        "the didOpen/didClose cycle itself is an overlay change"
    );

    shutdown(&client);
    handle.join().expect("server thread").expect("clean exit");
}

#[test]
fn the_real_server_reloads_the_project_through_one_transaction() {
    let fixture = protocol_fixture();
    let page = fixture.root.join("entry/src/main/ets/pages/Index.ets");
    let helper = fixture.root.join("entry/src/main/ets/helper.ets");
    let configuration = ServerConfig::new(
        fixture.root.clone(),
        fixture.root.join("sdk"),
        fixture.root.join("cache"),
    );
    let (client, handle) = spawn_server_with_io(configuration, fixture.io.clone());
    client
        .sender
        .send(initialize_request(&fixture.root))
        .unwrap();
    receive_response(&client, 1);
    client.sender.send(initialized()).unwrap();

    // The project changes on disk; a reload publishes it without a restart.
    std::fs::write(&helper, PROTOCOL_RELOADED_HELPER_TEXT).expect("write");
    fixture.io.set_text(&helper, PROTOCOL_RELOADED_HELPER_TEXT);
    client
        .sender
        .send(request(2, "arkts/reloadProject", serde_json::Value::Null))
        .unwrap();
    let report: ReloadReport = serde_json::from_value(receive_response(&client, 2)).unwrap();
    assert!(report.revision > 0, "{report:?}");
    assert_eq!(report.targets, 2, "{report:?}");
    assert_eq!(report.loaded, 2, "{report:?}");
    assert_eq!(report.files, 2, "{report:?}");
    assert!(report.complete, "{report:?}");
    assert!(!report.truncated);
    assert_eq!(report.failures, 0);

    // The new snapshot sees the new text: the declaration moved one line down.
    let page_uri = path_to_uri(&page);
    client
        .sender
        .send(did_open(&page_uri, 1, PROTOCOL_PAGE_TEXT))
        .unwrap();
    client
        .sender
        .send(definition_request(
            3,
            &page_uri,
            lsp_types::Position {
                line: 1,
                character: 14,
            },
        ))
        .unwrap();
    let result: Option<lsp_types::GotoDefinitionResponse> =
        serde_json::from_value(receive_response(&client, 3)).unwrap();
    let lsp_types::GotoDefinitionResponse::Array(mut locations) =
        result.expect("the reloaded dependency resolves")
    else {
        panic!("expected the Location array shape");
    };
    assert_eq!(locations.len(), 1, "exactly one location: {locations:?}");
    let location = locations.pop().expect("one location");
    assert_eq!(location.uri, uri_of(&helper));
    assert_eq!(
        location.range.start,
        lsp_types::Position {
            line: 1,
            character: 13
        },
        "the reloaded text is what the query sees"
    );

    shutdown(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// One `workspace/executeCommand` request for the explicit reload.
fn reload_command_request(id: i32, uri: Option<&str>) -> Message {
    let arguments: Vec<serde_json::Value> = uri
        .map(|uri| vec![serde_json::json!({ "uri": uri })])
        .unwrap_or_default();
    request(
        id,
        lsp_commands::EXECUTE_COMMAND_METHOD,
        serde_json::json!({
            "command": lsp_commands::RELOAD_PROJECT,
            "arguments": arguments,
        }),
    )
}

/// The deprecated `arkts/reloadProject` request is still answered, while the
/// initialize result advertises the standard command instead of that method.
#[test]
fn the_legacy_reload_request_is_answered_and_the_standard_command_is_advertised() {
    let fixture = protocol_fixture();
    let helper = fixture.root.join("entry/src/main/ets/helper.ets");
    let configuration = ServerConfig::new(
        fixture.root.clone(),
        fixture.root.join("sdk"),
        fixture.root.join("cache"),
    );
    let (client, handle) = spawn_server_with_io(configuration, fixture.io.clone());

    client
        .sender
        .send(initialize_request(&fixture.root))
        .unwrap();
    let capabilities = receive_response(&client, 1);
    assert_eq!(
        capabilities["capabilities"]["executeCommandProvider"]["commands"],
        serde_json::json!(lsp_commands::COMMANDS),
        "the initialize result advertises exactly the served command table: {capabilities}"
    );
    let serialized = capabilities.to_string();
    assert!(
        !serialized.contains("\"arkts/reloadProject\""),
        "the deprecated protocol-external method is not advertised as a capability: {serialized}"
    );
    assert!(
        capabilities["capabilities"]["definitionProvider"].is_boolean()
            || capabilities["capabilities"]["definitionProvider"].is_object(),
        "the standard capabilities are still there"
    );

    client.sender.send(initialized()).unwrap();

    fixture.io.set_text(&helper, PROTOCOL_RELOADED_HELPER_TEXT);
    client
        .sender
        .send(request(20, "arkts/reloadProject", serde_json::Value::Null))
        .unwrap();
    let report = receive_response(&client, 20);
    assert_eq!(report["targets"], 2, "page + helper");
    assert_eq!(report["loaded"], 2);
    assert_eq!(report["complete"], true);
    assert!(
        report["provider_reads"].as_u64().is_some(),
        "the report carries the provider read count: {report}"
    );

    shutdown(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// The standard command form returns the same report as the deprecated
/// request, and the URI selects the only project without changing the reload.
#[test]
fn the_execute_command_reload_answers_the_same_report_as_the_legacy_request() {
    let fixture = protocol_fixture();
    let helper = fixture.root.join("entry/src/main/ets/helper.ets");
    let configuration = ServerConfig::new(
        fixture.root.clone(),
        fixture.root.join("sdk"),
        fixture.root.join("cache"),
    );
    let (client, handle) = spawn_server_with_io(configuration, fixture.io.clone());
    client
        .sender
        .send(initialize_request(&fixture.root))
        .unwrap();
    receive_response(&client, 1);
    client.sender.send(initialized()).unwrap();
    let _ = await_preload(&client);

    fixture.io.set_text(&helper, PROTOCOL_RELOADED_HELPER_TEXT);
    let helper_uri = uri_of(&helper);
    client
        .sender
        .send(reload_command_request(21, Some(helper_uri.as_str())))
        .unwrap();
    let report = receive_response(&client, 21);
    assert_eq!(report["targets"], 2, "page + helper");
    assert_eq!(report["loaded"], 2);
    assert_eq!(report["complete"], true);
    assert_eq!(report["truncated"], false);
    assert_eq!(report["failures"], 0);
    assert_eq!(report["watcher_degraded"], false);
    assert!(
        report["provider_reads"].as_u64().is_some(),
        "the report carries the provider read count: {report}"
    );

    fixture.io.set_text(&helper, PROTOCOL_HELPER_TEXT);
    client
        .sender
        .send(request(22, "arkts/reloadProject", serde_json::Value::Null))
        .unwrap();
    let legacy = receive_response(&client, 22);
    assert_eq!(legacy["targets"], report["targets"]);
    assert_eq!(legacy["loaded"], report["loaded"]);
    assert_eq!(legacy["complete"], report["complete"]);
    assert_eq!(legacy["truncated"], report["truncated"]);
    assert_eq!(legacy["failures"], report["failures"]);
    assert_eq!(legacy["watcher_degraded"], report["watcher_degraded"]);

    shutdown(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// `workspace/didChangeConfiguration` reports a client-settings change; it is
/// not a project reload trigger and reads nothing from the provider.
#[test]
fn a_configuration_change_does_not_reload_the_project() {
    let fixture = protocol_fixture();
    let configuration = ServerConfig::new(
        fixture.root.clone(),
        fixture.root.join("sdk"),
        fixture.root.join("cache"),
    );
    let (client, handle) = spawn_server_with_io(configuration, fixture.io.clone());
    client
        .sender
        .send(initialize_request(&fixture.root))
        .unwrap();
    receive_response(&client, 1);
    client.sender.send(initialized()).unwrap();
    let _ = await_preload(&client);
    let reads_before = fixture.io.read_count();

    client
        .sender
        .send(notify(
            "workspace/didChangeConfiguration",
            serde_json::json!({ "settings": {} }),
        ))
        .unwrap();
    // The shutdown request is the barrier: it is handled after the
    // notification, so a reload the notification had started would have spent
    // its first provider reads before this assertion runs.
    shutdown(&client);
    assert_eq!(
        fixture.io.read_count(),
        reads_before,
        "a settings change is not a project reload"
    );
    handle.join().expect("server thread").expect("clean exit");
}

/// A single-project session needs no owner hint: the empty argument list is the
/// minimal form the command accepts.
#[test]
fn the_execute_command_reload_accepts_the_minimal_arguments() {
    let fixture = protocol_fixture();
    let configuration = ServerConfig::new(
        fixture.root.clone(),
        fixture.root.join("sdk"),
        fixture.root.join("cache"),
    );
    let (client, handle) = spawn_server_with_io(configuration, fixture.io.clone());
    client
        .sender
        .send(initialize_request(&fixture.root))
        .unwrap();
    receive_response(&client, 1);
    client.sender.send(initialized()).unwrap();
    let _ = await_preload(&client);

    for id in [31, 32] {
        client
            .sender
            .send(reload_command_request(id, None))
            .unwrap();
        let report = receive_response(&client, id);
        assert_eq!(report["targets"], 2, "page + helper");
        assert_eq!(report["loaded"], 2);
        assert_eq!(report["complete"], true);
    }

    shutdown(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// Unknown commands, malformed arguments and a URI outside the project are all
/// refused with `InvalidParams` and none of them reaches the provider.
#[test]
fn invalid_execute_command_arguments_are_refused_without_a_reload() {
    let fixture = protocol_fixture();
    let configuration = ServerConfig::new(
        fixture.root.clone(),
        fixture.root.join("sdk"),
        fixture.root.join("cache"),
    );
    let (client, handle) = spawn_server_with_io(configuration, fixture.io.clone());
    client
        .sender
        .send(initialize_request(&fixture.root))
        .unwrap();
    receive_response(&client, 1);
    client.sender.send(initialized()).unwrap();
    let _ = await_preload(&client);
    let reads_before = fixture.io.read_count();

    for (id, params) in [
        (
            41,
            serde_json::json!({ "command": "arkts.unknown", "arguments": [] }),
        ),
        (
            42,
            serde_json::json!({
                "command": lsp_commands::RELOAD_PROJECT,
                "arguments": [{ "uri": 7 }]
            }),
        ),
        (
            43,
            serde_json::json!({
                "command": lsp_commands::RELOAD_PROJECT,
                "arguments": [{ "uri": "file:///elsewhere/main.ets" }]
            }),
        ),
        (
            44,
            serde_json::json!({
                "command": lsp_commands::RELOAD_PROJECT,
                "arguments": "not-an-array"
            }),
        ),
    ] {
        client
            .sender
            .send(request(id, lsp_commands::EXECUTE_COMMAND_METHOD, params))
            .unwrap();
        let failure = receive_response(&client, id);
        assert_eq!(
            failure["code"],
            lsp_server::ErrorCode::InvalidParams as i64,
            "request {id} is refused as InvalidParams: {failure}"
        );
    }
    assert_eq!(
        fixture.io.read_count(),
        reads_before,
        "a refused command never starts the reload's provider work"
    );

    shutdown(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// A reload whose discovery fails answers an error response through the
/// standard command, and the server keeps serving.
#[test]
fn a_failed_execute_command_reload_answers_an_error_and_the_server_keeps_serving() {
    let fixture = protocol_fixture();
    let configuration = ServerConfig::new(
        fixture.root.clone(),
        fixture.root.join("sdk"),
        fixture.root.join("cache"),
    );
    let (client, handle) = spawn_server_with_io(configuration, fixture.io.clone());
    client
        .sender
        .send(initialize_request(&fixture.root))
        .unwrap();
    receive_response(&client, 1);
    client.sender.send(initialized()).unwrap();
    let _ = await_preload(&client);

    std::fs::remove_file(fixture.root.join("build-profile.json5")).expect("remove build profile");
    client
        .sender
        .send(reload_command_request(51, None))
        .unwrap();
    let failure = receive_response(&client, 51);
    assert!(
        failure.get("error").is_some(),
        "a failed reload is an error response, not a success report: {failure}"
    );

    client
        .sender
        .send(request(52, "shutdown", serde_json::Value::Null))
        .unwrap();
    let shutdown_response = receive_response(&client, 52);
    assert!(
        shutdown_response.get("error").is_none(),
        "the server keeps serving after a failed reload: {shutdown_response}"
    );
    client
        .sender
        .send(notify("exit", serde_json::Value::Null))
        .unwrap();
    handle.join().expect("server thread").expect("clean exit");
}

/// Cancelling the command while its reload build is still stepped releases the
/// answer slot promptly; the build itself is the session's and keeps running.
#[test]
fn cancelling_an_execute_command_reload_answers_request_canceled() {
    let fixture = protocol_fixture();
    let configuration = ServerConfig::new(
        fixture.root.clone(),
        fixture.root.join("sdk"),
        fixture.root.join("cache"),
    )
    .with_step_budget(
        BatchBudget {
            files: 1,
            dirs: BatchBudget::default().dirs,
            bytes: BatchBudget::default().bytes,
        },
        1,
    );
    let (client, handle) = spawn_server_with_io(configuration, fixture.io.clone());
    client
        .sender
        .send(initialize_request(&fixture.root))
        .unwrap();
    receive_response(&client, 1);
    client.sender.send(initialized()).unwrap();
    let _ = await_preload(&client);

    client
        .sender
        .send(reload_command_request(71, None))
        .unwrap();
    client
        .sender
        .send(notify("$/cancelRequest", serde_json::json!({ "id": 71 })))
        .unwrap();
    let cancelled = receive_response(&client, 71);
    assert_eq!(
        cancelled["code"],
        lsp_server::ErrorCode::RequestCanceled as i64,
        "a cancelled reload is answered like any other cancelled request: {cancelled}"
    );

    shutdown(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// Shutdown while the reload's build is still running answers the pending
/// command instead of leaving the client waiting, then exits cleanly.
#[test]
fn shutdown_answers_a_pending_execute_command_reload() {
    let fixture = protocol_fixture();
    let configuration = ServerConfig::new(
        fixture.root.clone(),
        fixture.root.join("sdk"),
        fixture.root.join("cache"),
    )
    .with_step_budget(
        BatchBudget {
            files: 1,
            dirs: BatchBudget::default().dirs,
            bytes: BatchBudget::default().bytes,
        },
        1,
    );
    let (client, handle) = spawn_server_with_io(configuration, fixture.io.clone());
    client
        .sender
        .send(initialize_request(&fixture.root))
        .unwrap();
    receive_response(&client, 1);
    client.sender.send(initialized()).unwrap();
    let _ = await_preload(&client);

    client
        .sender
        .send(reload_command_request(61, None))
        .unwrap();
    client
        .sender
        .send(request(62, "shutdown", serde_json::Value::Null))
        .unwrap();
    let reload = receive_response(&client, 61);
    assert!(
        reload.get("error").is_some(),
        "the pending reload is answered rather than left waiting: {reload}"
    );
    assert_eq!(
        reload["code"],
        lsp_server::ErrorCode::RequestFailed as i64,
        "the superseded reload names the failure the session already uses: {reload}"
    );
    let shutdown_response = receive_response(&client, 62);
    assert!(
        shutdown_response.get("error").is_none(),
        "shutdown still succeeds: {shutdown_response}"
    );
    client
        .sender
        .send(notify("exit", serde_json::Value::Null))
        .unwrap();
    handle.join().expect("server thread").expect("clean exit");
}

/// After the initialize preload, one `textDocument/definition` into an SDK
/// import performs **no** provider call — and still answers with a location, so
/// the zero is an answered query, not a dropped one.
#[test]
fn the_real_server_answers_an_sdk_definition_without_a_provider_read() {
    let fixture = protocol_fixture();
    let page = fixture.root.join("entry/src/main/ets/pages/Index.ets");
    fixture.io.add_file(SDK_DECL, SDK_DECL_TEXT);
    let sdk_importing = "import { helper } from '../helper';\nimport { ability } from '@ohos.ability';\nconst total = helper + ability;\n";
    std::fs::write(&page, sdk_importing).expect("page");
    fixture.io.set_text(&page, sdk_importing);
    let configuration = ServerConfig::new(
        fixture.root.clone(),
        PathBuf::from(SDK_ROOT),
        fixture.root.join("cache"),
    );
    let (client, handle) = spawn_server_with_io(configuration, fixture.io.clone());

    client
        .sender
        .send(initialize_request(&fixture.root))
        .unwrap();
    receive_response(&client, 1);
    client.sender.send(initialized()).unwrap();
    // Two startup phases precede the query, and both must be settled before the
    // window opens: the stepped project preload, and the autonomous
    // SDK/package import surface the loop starts once that preload publishes
    // The second one lists the module's `oh_modules` roots and
    // reads manifests and the SDK declaration — exactly the calls a window
    // opened any earlier reports as the query's.
    let passed = await_preload(&client);
    await_sdk_warmup(&client, &passed);
    // The window opens before the `didOpen` and closes on the definition
    // response, so it covers the whole request interval: a read the overlay
    // change or the query itself still needed is reported rather than
    // attributed to the startup phases above.
    let watermark = fixture.io.read_count();
    let page_uri = path_to_uri(&page);
    client
        .sender
        .send(did_open(&page_uri, 1, sdk_importing))
        .unwrap();
    client
        .sender
        .send(request(
            30,
            "textDocument/definition",
            lsp_types::GotoDefinitionParams {
                text_document_position_params: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier { uri: uri_of(&page) },
                    position: position_of(sdk_importing, "ability", 0),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        ))
        .unwrap();
    let response = receive_response(&client, 30);
    let calls = calls_since(&fixture.io, watermark);
    assert!(
        calls.is_empty(),
        "the preloaded server answers an SDK definition without a provider call: {calls:?}"
    );
    assert!(
        response.get("error").is_none(),
        "the definition was answered, not failed: {response}"
    );
    assert!(
        response.is_array() || response.get("uri").is_some() || response.get("result").is_some(),
        "the definition request really resolved a location: {response}"
    );

    shutdown(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// The failure path of the window above: the same measurement, over a document
/// the preload never published, reports the read that opening it really takes.
/// Without this control `calls.is_empty()` could hold on a window that observed
/// nothing, and the zero-IO claim above would be vacuous.
#[test]
fn the_definition_read_window_reports_a_real_provider_read() {
    let fixture = protocol_fixture();
    let extra = fixture.root.join("entry/src/main/ets/pages/Extra.ets");
    let extra_text = "export const extra = 1;\n";
    // The SDK declaration gives the startup an import surface to warm, exactly
    // as in the zero-IO test, so both tests settle the same two phases.
    fixture.io.add_file(SDK_DECL, SDK_DECL_TEXT);
    let configuration = ServerConfig::new(
        fixture.root.clone(),
        PathBuf::from(SDK_ROOT),
        fixture.root.join("cache"),
    );
    let (client, handle) = spawn_server_with_io(configuration, fixture.io.clone());

    client
        .sender
        .send(initialize_request(&fixture.root))
        .unwrap();
    receive_response(&client, 1);
    client.sender.send(initialized()).unwrap();
    let passed = await_preload(&client);
    await_sdk_warmup(&client, &passed);

    // `Extra.ets` appears after both startup phases, so it is not a preload
    // target and opening it needs a provider read.
    std::fs::write(&extra, extra_text).expect("extra page");
    fixture.io.add_file(&extra, extra_text);

    // Same boundary as the zero-IO test: the window opens here and closes on
    // the definition response. It must report the read instead of hiding it.
    let watermark = fixture.io.read_count();
    let extra_uri = path_to_uri(&extra);
    client
        .sender
        .send(did_open(&extra_uri, 1, extra_text))
        .unwrap();
    client
        .sender
        .send(definition_request(
            31,
            &extra_uri,
            position_of(extra_text, "extra", 0),
        ))
        .unwrap();
    let response = receive_response(&client, 31);
    let calls = calls_since(&fixture.io, watermark);
    assert!(
        !calls.is_empty(),
        "the window reports the provider read an unpublished document needs"
    );
    assert!(
        calls.iter().any(|call| {
            call.replace('\\', "/") == format!("text:{}", extra.display()).replace('\\', "/")
        }),
        "the window reports the very document the client opened: {calls:?}"
    );
    assert!(
        response.get("error").is_none(),
        "the control query is answered, not failed: {response}"
    );

    shutdown(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// A reload whose discovery fails answers an **error response** and the server
/// keeps serving: the failure is not a shutdown, and it is not a fabricated
/// success report.
#[test]
fn a_failed_reload_answers_an_error_and_the_server_keeps_serving() {
    let fixture = protocol_fixture();
    let configuration = ServerConfig::new(
        fixture.root.clone(),
        fixture.root.join("sdk"),
        fixture.root.join("cache"),
    );
    let (client, handle) = spawn_server_with_io(configuration, fixture.io.clone());
    client
        .sender
        .send(initialize_request(&fixture.root))
        .unwrap();
    receive_response(&client, 1);
    client.sender.send(initialized()).unwrap();

    // Make the project undiscoverable on the real disk, then reload.
    std::fs::remove_file(fixture.root.join("build-profile.json5")).expect("remove build profile");
    client
        .sender
        .send(request(21, "arkts/reloadProject", serde_json::Value::Null))
        .unwrap();
    let failure = receive_response(&client, 21);
    assert!(
        failure.get("error").is_some(),
        "a failed reload is an error response, not a success report: {failure}"
    );

    // The server still answers the next request.
    client
        .sender
        .send(request(22, "shutdown", serde_json::Value::Null))
        .unwrap();
    let shutdown = receive_response(&client, 22);
    assert!(
        shutdown.get("error").is_none(),
        "the server keeps serving after a failed reload: {shutdown}"
    );
    client
        .sender
        .send(notify("exit", serde_json::Value::Null))
        .unwrap();
    handle.join().expect("server thread").expect("clean exit");
}

/// A project the server cannot **use** at `initialize` gets an answered
/// **error response** and the server stops, instead of the client watching a
/// silently closed channel.
///
///  narrowed *what* is a failure: a directory with **no**
/// `build-profile.json5` is no longer refused — it is served as a detached file
/// service (`tests/detached_workspace.rs`). A manifest that exists and cannot be
/// used is still a failure, and is still answered rather than hung.
#[test]
fn an_unusable_project_at_initialize_answers_an_error() {
    let temp = tempfile::tempdir().expect("tempdir");
    let broken = temp.path().join("broken-project");
    std::fs::create_dir_all(&broken).expect("project dir");
    std::fs::write(broken.join("build-profile.json5"), "{ this is not json5")
        .expect("corrupt manifest");
    let configuration = ServerConfig::new(
        broken.clone(),
        temp.path().join("sdk"),
        temp.path().join("cache"),
    );
    let (client, handle) = spawn_server_with_io(configuration, Arc::new(MemLoaderIo::new()));
    client.sender.send(initialize_request(&broken)).unwrap();
    let response = receive_response(&client, 1);
    // `join()` succeeding proves there was no panic; the answered error stops
    // the server with an `Err` result, which is the documented contract.
    let joined = handle.join().expect("the server thread does not panic");
    assert!(
        response.get("error").is_some(),
        "the answer is an error, not a fabricated success: {response}"
    );
    assert_eq!(
        response["code"], -32603,
        "InternalError, the documented code: {response}"
    );
    assert!(
        response["error"]
            .as_str()
            .is_some_and(|message| message.contains("initialize failed")),
        "the message says what failed: {response}"
    );
    assert!(
        joined.is_err(),
        "a rejected initialize stops the server with an error result"
    );
}

/// With the load-budget entry on [`ServerConfig`], a server can be started with
/// a spent budget: the handshake still completes (the preload truncates instead
/// of failing), the initialize result is a real result, and the first request
/// is answered.
#[test]
fn a_server_started_with_a_spent_budget_still_handshakes() {
    let fixture = protocol_fixture();
    let configuration = ServerConfig::new(
        fixture.root.clone(),
        fixture.root.join("sdk"),
        fixture.root.join("cache"),
    )
    .with_load_budget(LoadBudget {
        max_files: 0,
        max_dirs: 0,
        max_rounds: 0,
        ..LoadBudget::default()
    });
    let (client, handle) = spawn_server_with_io(configuration, fixture.io.clone());
    client
        .sender
        .send(initialize_request(&fixture.root))
        .unwrap();
    let response = receive_response(&client, 1);
    assert!(
        response.get("error").is_none(),
        "a spent budget is a truncation, not an initialize failure: {response}"
    );
    assert!(
        response["capabilities"]["definitionProvider"].is_boolean()
            || response["capabilities"]["definitionProvider"].is_object(),
        "the capabilities are the normal ones: {response}"
    );
    client.sender.send(initialized()).unwrap();
    client
        .sender
        .send(request(90, "shutdown", serde_json::Value::Null))
        .unwrap();
    let shutdown = receive_response(&client, 90);
    assert!(
        shutdown.get("error").is_none(),
        "the server keeps serving after a truncated preload: {shutdown}"
    );
    client
        .sender
        .send(notify("exit", serde_json::Value::Null))
        .unwrap();
    assert!(handle.join().expect("server thread joins").is_ok());
}
