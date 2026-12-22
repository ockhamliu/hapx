//! `R2-QUERY-CACHE`: the cross-request parse cache
//! (`analysis::query::ParseCache`, `AnalysisSnapshot::parse_file` /
//! `parse_uri` / `parse_id`).
//!
//! This file is the cache's contract. Every expectation below is an exact
//! counter state or an exact answer, so the cache's behavior is measured
//! rather than assumed.
//!
//! # What this file covers
//!
//! 1. **one key, one entry** — the `FileId`, path and URI entry points share
//!    one cache entry, and a hit hands back the very allocation the miss built
//!    (`Arc::ptr_eq`), not a rebuild that merely equals it;
//! 2. **every key component is load-bearing** — a moved `ParseConfig`, a moved
//!    source-root identity, a newly published input revision and an open
//!    document's file revision each force a new parse even when nothing else
//!    moves;
//! 3. **the retained text is the proof** — a lookup compares the exact text the
//!    entry was parsed from, so a stale or colliding key can only cause a
//!    re-parse, never a stale answer;
//! 4. **a new revision is a re-parse** — an edit or a provider text change
//!    re-parses exactly the affected path and leaves every other file a hit;
//! 5. **hosts do not share entries** — the cache is host-owned, so a second
//!    host over the same frozen inputs parses for itself;
//! 6. **the bound is a byte budget** — entries are charged their accounted
//!    size, eviction is deterministic, and cache-on answers equal cache-off
//!    answers over every observable domain;
//! 7. **queries read no provider** — `parse_id` and the document-first feature
//!    entries answer from published inputs and the open overlay alone, while a
//!    missing path is refused without a read and never memoized;
//! 8. **a non-canonical URI spelling still reaches its path's overlay** — the
//!    client's exact spelling stays a VFS identity while the path-keyed overlay
//!    layer unifies the spellings, a duplicate miss under concurrency is
//!    bounded, and a URI with no path fails closed.
//!
//! Every fixture is hermetic: a [`MemLoaderIo`] holds the "disk" and records
//! every read, and the returned snapshots are preloaded, so "answered from
//! frozen inputs" is measured (`provider_reads() == 0`) rather than assumed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

use arkts_lsp::analysis::arkui::{ArkUiHir, arkui_hir_in_file};
use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use arkts_lsp::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::infer::{TypeAt, expr_type_in_file};
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::analysis::module_graph::ModuleGraph;
use arkts_lsp::analysis::query::{
    ParseCache, ParseKey, ParsedFile, QueryKind, QueryStat, accounted_bytes_of,
};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{FileId, MemLoaderIo, SourceRootConfig};
use arkts_lsp::check::{CheckSession, PLANNING_CHUNK_TARGETS};

use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::{
    IncrementalCounters, LanguageMode, ParseConfig, ParseOutput, ReparseDecision, SyntaxFeatureSet,
    SyntaxKind, parse_file_with_config, parse_with_config, reparse_after_edit,
};
use arkts_lsp::text::{
    ByteEdit, Document, FileText, LanguageKind, TextPosition, TextRange, path_to_uri, uri_to_path,
};
use arkts_lsp_test_support::protocol::path_uri as uri;
use arkts_lsp_test_support::snapshot::host_with;

// ---------------------------------------------------------------- fixture

const ROOT: &str = "/fixture-d/project";
const ETS: &str = "/fixture-d/project/entry/src/main/ets";
const MAIN: &str = "/fixture-d/project/entry/src/main/ets/main.ets";
const LIB: &str = "/fixture-d/project/entry/src/main/ets/lib.ets";
const PAGE: &str = "/fixture-d/project/entry/src/main/ets/page.ets";
const ABSENT: &str = "/fixture-d/project/entry/src/main/ets/absent.ets";
/// A path outside every source root: refused before the provider is probed.
const OUTSIDE: &str = "/fixture-d/elsewhere/outside.txt";
/// A second module, planned from a TypeScript source root: rebinding a file
/// from the ArkTS root to this one moves its `ParseConfig`.
const LEGACY: &str = "/fixture-d/project/legacy/src/main/ets";
const CALL: &str = "/fixture-d/project/entry/src/main/ets/call.ets";

const MAIN_TEXT: &str = r"import { helper } from './lib';
export function main(): number {
  const n: number = 'text';
  return helper + n;
}
";
const LIB_TEXT: &str = "export const helper = 1;\n";

/// A file with a declaration, a call and a body: the positions the answer
/// equality below queries (hover, highlight, completion, signature help,
/// inference).
const CALL_TEXT: &str = r"export function add(a: number, b: number): number {
  return a + b;
}
export function main(): number {
  const n: number = add(1, 2);
  return n;
}
";

/// The same file as [`MAIN_TEXT`] plus one export: the "new revision" fixture
/// whose parsed answer must differ from the old revision's.
const MAIN_TEXT_V2: &str = r"import { helper } from './lib';
export function main(): number {
  const n: number = 'text';
  return helper + n;
}
export const extra = 2;
";

/// An ArkUI page. Its component trailing block is read as a component under
/// ArkTS 1.1 and as a static trailing block under the explicit static mode,
/// which is what makes a moved source-root configuration observable in the
/// lowered module and not only in a diagnostic.
const PAGE_TEXT: &str = r"struct Page {
  build() {
    Column() {
      Text('hi')
    }
  }
}
";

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
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "r2-query-cache".to_string(),
    })
}

/// A two-module project: an ArkTS `entry` root and a TypeScript `legacy` root,
/// so one file can be rebound between two roots with different configurations.
fn two_module_project() -> Arc<ProjectModel> {
    let mut project = (*project()).clone();
    project.modules.push(ModuleModel {
        name: "legacy".to_string(),
        root: PathBuf::from(ROOT).join("legacy"),
        source_root: PathBuf::from(LEGACY),
        language: LanguageKind::TypeScript,
        dependencies: BTreeMap::new(),
        oh_modules_roots: Vec::new(),
        sdk: None,
    });
    Arc::new(project)
}

/// A two-module project whose modules share a language, so one file can be
/// rebound between two source roots whose `ParseConfig`s are **equal**: only
/// the source-root identity in the key can distinguish them.
fn two_arkts_root_project() -> Arc<ProjectModel> {
    let mut project = (*project()).clone();
    project.modules.push(ModuleModel {
        name: "legacy".to_string(),
        root: PathBuf::from(ROOT).join("legacy"),
        source_root: PathBuf::from(LEGACY),
        language: LanguageKind::ArkTs,
        dependencies: BTreeMap::new(),
        oh_modules_roots: Vec::new(),
        sdk: None,
    });
    Arc::new(project)
}

// divergence: the signature differs from arkts_lsp_test_support::snapshot::preloaded_host (arity or return type).
/// The provider holds both files, and a closure load published them as frozen
/// inputs: every query over the resulting snapshot is IO-free. The host comes
/// back too, so a test can move it and take a second snapshot.
fn preloaded_host() -> (Arc<MemLoaderIo>, AnalysisHost) {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, MAIN_TEXT).add_file(LIB, LIB_TEXT);
    let mut host = host_with(project(), io.clone());
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert_eq!(report.files, 2, "the closure load publishes main and lib");
    assert!(report.failures.is_empty(), "no load failure expected");
    (io, host)
}

fn preloaded() -> (Arc<MemLoaderIo>, AnalysisSnapshot) {
    let (io, host) = preloaded_host();
    (io, host.snapshot())
}

/// Ten files of identical shape (so one entry's accounted size is every
/// entry's), plus the call/page fixtures the answer equality needs.
fn ten_file_io() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    for index in 0..10 {
        let path = format!("{ETS}/f{index}.ets");
        io.add_file(path, format!("export const v{index} = {index};\n"));
    }
    io
}

fn ten_file_paths() -> Vec<String> {
    (0..10).map(|index| format!("{ETS}/f{index}.ets")).collect()
}

/// A host whose frozen inputs hold every file the query fixtures need.
fn full_io() -> Arc<MemLoaderIo> {
    let io = ten_file_io();
    io.add_file(MAIN, MAIN_TEXT)
        .add_file(LIB, LIB_TEXT)
        .add_file(CALL, CALL_TEXT)
        .add_file(PAGE, PAGE_TEXT);
    io
}

/// Publish and open every fixture file, then hand back the host.
fn full_host(io: Arc<MemLoaderIo>, budget: usize) -> AnalysisHost {
    let mut host = host_with(project(), io).with_parse_cache_budget(budget);
    for (path, text) in [(MAIN, MAIN_TEXT), (CALL, CALL_TEXT), (PAGE, PAGE_TEXT)] {
        host.open_document(Document::from_path(uri(path), Path::new(path), 1, text));
    }
    let mut seeds: Vec<PathBuf> = ten_file_paths().iter().map(PathBuf::from).collect();
    seeds.push(PathBuf::from(MAIN));
    seeds.push(PathBuf::from(LIB));
    seeds.push(PathBuf::from(CALL));
    seeds.push(PathBuf::from(PAGE));
    let report = host.load_reachable(&seeds);
    assert!(report.failures.is_empty(), "no load failure expected");
    host
}

/// A replacement edit: the whole document text at once.
fn replace_all(text: &str) -> lsp_types::TextDocumentContentChangeEvent {
    lsp_types::TextDocumentContentChangeEvent {
        range: None,
        range_length: None,
        text: text.to_string(),
    }
}

fn file_id_of(snapshot: &AnalysisSnapshot, path: &str) -> FileId {
    snapshot
        .file_id(&uri(path))
        .expect("the fixture interned it")
}

// divergence: same signature as arkts_lsp_test_support::coords::position_of, but the body means something the shared one must not.
/// The byte position of the first `needle`, as an LSP position.
fn position_of(snapshot: &AnalysisSnapshot, path: &str, needle: &str) -> lsp_types::Position {
    let document = snapshot
        .document(&uri(path))
        .expect("the fixture opens this document");
    let offset = document.text().find(needle).expect("the needle exists") as u32;
    document
        .line_index()
        .position(document.text(), text_size::TextSize::new(offset))
}

fn stat(snapshot: &AnalysisSnapshot, kind: QueryKind) -> QueryStat {
    snapshot.query_counters().snapshot_of(kind)
}

// divergence: the signature differs from arkts_lsp_test_support::protocol::request (arity or return type).
/// One request through the snapshot's parse query entry, in path order. The
/// module-graph shell cache is intentionally excluded: these tests measure the
/// parse layer, which a hot module shell would otherwise bypass entirely.
fn request(snapshot: &AnalysisSnapshot, paths: &[&str]) -> Vec<bool> {
    paths
        .iter()
        .map(|path| {
            snapshot
                .file_id_for_path(Path::new(path))
                .and_then(|file_id| snapshot.parse_id(file_id))
                .is_some()
        })
        .collect()
}

// --------------------------------------------------- the cross-request hit

/// Two requests over one frozen snapshot parse the file once: the first
/// request executes the parse, the second is served the cross-request cache
/// (`Parse {1, 1}`) rather than parsing the same frozen text again.
#[test]
fn a_second_request_over_one_frozen_snapshot_is_a_hit_not_a_reparse() {
    let (_io, snapshot) = preloaded();

    assert_eq!(request(&snapshot, &[MAIN]), vec![true]);
    assert_eq!(
        stat(&snapshot, QueryKind::Parse),
        QueryStat::new(1, 0),
        "the first request parses main: one file, one parse"
    );

    assert_eq!(request(&snapshot, &[MAIN]), vec![true]);
    assert_eq!(
        stat(&snapshot, QueryKind::Parse),
        QueryStat::new(1, 1),
        "the second request must be served by the cross-request parse cache — \
         one execution in total and one hit"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the frozen inputs answered both requests: the cost is recomputation, not IO"
    );
}

// ------------------------------------------- a moved configuration is a key

/// A source-root configuration move is a new parse key even though **no**
/// revision moves.
///
/// A manifest edit can move 0 input revisions and 0 file revisions while
/// moving the `ParseConfig` of every file the root owns — and it can change the
/// answer. The cache must key on the configuration, not on the revisions, or it
/// serves the old parse for the new configuration.
#[test]
fn a_moved_parse_config_with_no_revision_moved_forces_a_new_parse() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT);
    let mut host = host_with(project(), io);
    host.open_document(Document::from_path(
        uri(PAGE),
        Path::new(PAGE),
        1,
        PAGE_TEXT,
    ));
    let before = host.snapshot();
    let root = before
        .source_root_for_path(Path::new(PAGE))
        .expect("the page has a source root");
    let input_revision = before
        .input_revision(Path::new(PAGE))
        .expect("the closure load published the page");
    let file_id = before.file_id(&uri(PAGE)).expect("the page is interned");
    let file_revision = before
        .file_revision(file_id)
        .expect("the page is an open document");
    let config = before
        .parse_config(file_id)
        .expect("the page has parse inputs");

    // Same configuration, second request: a hit.
    assert_eq!(request(&before, &[PAGE]), vec![true]);
    assert_eq!(stat(&before, QueryKind::Parse), QueryStat::new(1, 0));
    assert_eq!(request(&before, &[PAGE]), vec![true]);
    assert_eq!(
        stat(&before, QueryKind::Parse),
        QueryStat::new(1, 1),
        "the repeat request over an unchanged file is a cache hit"
    );
    // The configuration's answer is observable: the ArkTS default features
    // lower a non-empty ArkUI HIR, and the repeat ask answers it from the
    // cache.
    let hir_before = arkui_hir_in_file(&before, file_id).expect("the page lowers");
    assert!(
        !hir_before.components.is_empty(),
        "the ArkTS default features lower the ArkUI HIR"
    );
    assert_eq!(
        arkui_hir_in_file(&before, file_id),
        Some(hir_before.clone()),
        "the repeat ask answers the same HIR"
    );
    assert_eq!(
        stat(&before, QueryKind::Parse),
        QueryStat::new(1, 3),
        "both HIR asks were hits on the parse the request made"
    );

    // The configuration moves; nothing else does.
    host.set_source_root_config(
        root,
        SourceRootConfig {
            default_language_mode: LanguageMode::ArkTs,
            api_level: Some(12),
            syntax_features: SyntaxFeatureSet::NONE,
        },
    );
    let after = host.snapshot();
    assert_eq!(
        after.input_revision(Path::new(PAGE)),
        Some(input_revision),
        "the configuration move must not move the input revision"
    );
    assert_eq!(
        after.file_revision(file_id),
        Some(file_revision),
        "the configuration move must not move the open document's revision"
    );
    let moved = after
        .parse_config(file_id)
        .expect("the page still has parse inputs");
    assert_ne!(
        moved, config,
        "the source-root move must move the file's ParseConfig"
    );
    assert_eq!(
        moved.api_level,
        Some(12),
        "the moved API level is part of the configuration"
    );
    assert_eq!(
        moved.features,
        SyntaxFeatureSet::NONE,
        "the moved syntax feature set is part of the configuration"
    );

    // Same path, same revisions, different configuration: a new key, so the
    // request parses again — and answers from the *new* configuration.
    let hir_after = arkui_hir_in_file(&after, file_id).expect("the page still lowers");
    assert_eq!(
        stat(&after, QueryKind::Parse),
        QueryStat::new(1, 0),
        "a moved ParseConfig with zero revisions moved is a new key, never a \
         hit on the entry of the old configuration"
    );
    assert_eq!(
        hir_after,
        ArkUiHir::default(),
        "the answer comes from the new configuration: with the ArkUI DSL \
         feature off the file lowers to the empty HIR"
    );
    assert_eq!(
        arkui_hir_in_file(&after, file_id),
        Some(ArkUiHir::default()),
        "the repeat ask answers the new configuration's HIR"
    );
    assert_eq!(
        stat(&after, QueryKind::Parse),
        QueryStat::new(1, 1),
        "the new configuration's entry is resident, so the repeat is a hit"
    );
    assert_eq!(
        after.provider_reads(),
        0,
        "the frozen inputs answered the whole sequence"
    );
}

/// The `FileId`, path and URI entry points answer the same parse: three
/// spellings of one file are one execution and two hits, and a hit hands back
/// the very allocation the miss built (`Arc::ptr_eq`), not a rebuild that
/// merely equals it.
#[test]
fn the_file_id_entry_answers_the_same_parse_as_the_path_entry() {
    let (_io, snapshot) = preloaded();
    let file = file_id_of(&snapshot, MAIN);
    let by_id = snapshot.parse_id(file).expect("main parses");
    let by_path = snapshot
        .parse_file(Path::new(MAIN))
        .expect("main parses by path");
    let by_uri = snapshot.parse_uri(&uri(MAIN)).expect("main parses by URI");
    assert!(
        Arc::ptr_eq(&by_id, &by_path) && Arc::ptr_eq(&by_id, &by_uri),
        "one snapshot, one parse: the three entry points share the cached \
         allocation"
    );
    assert_eq!(by_id.text, by_path.text);
    assert_eq!(&*by_id.text, MAIN_TEXT);
    assert!(!by_id.output.module.items.is_empty());
    assert_eq!(snapshot.parse_cache().len(), 1, "one key, one entry");
    assert_eq!(
        stat(&snapshot, QueryKind::Parse),
        QueryStat::new(1, 2),
        "the first ask parsed, the two later spellings were hits"
    );
    // An id from another snapshot's table is not this snapshot's file: the
    // entry point refuses and records nothing, the same negative control
    // `tests/database/query_counters.rs` pins for the check pipeline.
    let mut other = host_with(project(), Arc::new(MemLoaderIo::new()));
    let root = other
        .snapshot()
        .source_root_for_path(Path::new(ETS))
        .expect("the planned source root");
    let mut foreign = None;
    for index in 0..64 {
        foreign =
            Some(other.set_file_source_root(&uri(&format!("/fixture-d/other/f{index}.ets")), root));
    }
    let foreign = foreign.expect("the last interned id");
    assert!(snapshot.uri(foreign).is_none());
    assert!(snapshot.parse_id(foreign).is_none());
    assert_eq!(stat(&snapshot, QueryKind::Parse), QueryStat::new(1, 2));
}

// ------------------------------------------------------- per-host ownership

/// Two hosts over the same frozen project share no entry.
#[test]
fn two_hosts_do_not_share_parse_entries() {
    let (_io_a, a) = preloaded();
    let (_io_b, b) = preloaded();

    assert_eq!(request(&a, &[MAIN]), vec![true]);
    assert_eq!(request(&a, &[MAIN]), vec![true]);
    assert_eq!(
        stat(&a, QueryKind::Parse),
        QueryStat::new(1, 1),
        "the first host's second request is a hit"
    );
    assert_eq!(request(&b, &[MAIN]), vec![true]);
    assert_eq!(
        stat(&b, QueryKind::Parse),
        QueryStat::new(1, 0),
        "the second host owns its own cache: its first request parses"
    );
    assert!(
        !Arc::ptr_eq(a.parse_cache(), b.parse_cache()),
        "the two hosts own different caches"
    );
    assert_eq!(a.parse_cache().len(), 1);
    assert_eq!(b.parse_cache().len(), 1);
}

// ------------------------------------------------- one edit, one re-parse

/// In a ten-file project, a request that loads every file after a single-file
/// edit re-parses exactly the edited file.
#[test]
fn a_single_file_edit_reparses_one_file_of_ten() {
    let io = Arc::new(MemLoaderIo::new());
    let paths: Vec<String> = (0..10).map(|index| format!("{ETS}/f{index}.ets")).collect();
    let texts: Vec<String> = (0..10)
        .map(|index| format!("export const v{index} = {index};\n"))
        .collect();
    for (path, text) in paths.iter().zip(&texts) {
        io.add_file(path, text);
    }
    let mut host = host_with(project(), io);
    let seeds: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
    let report = host.load_reachable(&seeds);
    assert_eq!(report.files, 10, "the closure load publishes all ten files");
    let before = host.snapshot();
    assert_eq!(
        request(
            &before,
            &paths.iter().map(String::as_str).collect::<Vec<_>>()
        ),
        vec![true; 10]
    );
    assert_eq!(
        stat(&before, QueryKind::Parse),
        QueryStat::new(10, 0),
        "ten files, ten parses for the first request"
    );

    // One file changes: the open-document edit path moves its file revision
    // (and not the other nine).
    let edited = &paths[3];
    let edited_uri = uri(edited);
    host.open(Document::from_path(
        edited_uri.clone(),
        Path::new(edited),
        1,
        texts[3].clone(),
    ));
    host.change(
        &edited_uri,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: format!("{}export const extra = 4;\n", texts[3]),
        }],
    )
    .expect("the open document accepts the edit");

    let after = host.snapshot();
    assert_eq!(
        request(
            &after,
            &paths.iter().map(String::as_str).collect::<Vec<_>>()
        ),
        vec![true; 10],
        "the second request loads all ten files"
    );
    assert_eq!(
        stat(&after, QueryKind::Parse),
        QueryStat::new(1, 9),
        "one execution for the edited file, nine hits for the untouched nine \
         — a text edit invalidates exactly the path it touches"
    );
    assert_eq!(after.provider_reads(), 0);
}

// ------------------------------------------- the key: revisions and roots

/// A new revision of one path is an execution, and it really re-parses: the
/// answer follows the new text while the untouched file stays a hit.
#[test]
fn a_new_revision_of_one_path_is_an_execution_not_a_stale_hit() {
    let (_io, mut host) = preloaded_host();
    host.open(Document::from_path(
        uri(MAIN),
        Path::new(MAIN),
        1,
        MAIN_TEXT,
    ));
    let before = host.snapshot();
    assert_eq!(request(&before, &[MAIN, LIB]), vec![true, true]);
    assert_eq!(stat(&before, QueryKind::Parse), QueryStat::new(2, 0));
    assert_eq!(request(&before, &[MAIN, LIB]), vec![true, true]);
    assert_eq!(
        stat(&before, QueryKind::Parse),
        QueryStat::new(2, 2),
        "both files are hits on the unchanged snapshot"
    );
    let main_before = module_answer(&before, MAIN, &["main", "extra"]);

    // One edit to main's text: its file revision moves, and nothing else.
    host.change(&uri(MAIN), 2, &[replace_all(MAIN_TEXT_V2)])
        .expect("the open document accepts the edit");
    let after = host.snapshot();
    assert_eq!(request(&after, &[MAIN, LIB]), vec![true, true]);
    assert_eq!(
        stat(&after, QueryKind::Parse),
        QueryStat::new(1, 1),
        "the edited path is re-parsed exactly once and the untouched path is \
         served a hit — a new revision is a new key"
    );
    let main_after = module_answer(&after, MAIN, &["main", "extra"]);
    assert_ne!(
        main_after, main_before,
        "the new revision really was parsed: the export answer follows the \
         new text (a stale hit would answer the old table)"
    );
    assert!(
        main_before.resolved[1].1.is_none(),
        "`extra` does not exist in the old revision"
    );
    assert!(
        main_after.resolved[1].1.is_some(),
        "`extra` resolves in the new revision"
    );
    assert_eq!(after.provider_reads(), 0);
}

/// Rebinding a file to another source root is a new key even though no
/// revision moves: the root's configuration is the change.
#[test]
fn rebinding_a_file_to_another_source_root_is_an_execution() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, MAIN_TEXT).add_file(LIB, LIB_TEXT);
    let mut host =
        AnalysisHost::with_loader_io(two_module_project(), Arc::new(SdkModel::empty()), io);
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert_eq!(report.files, 2);
    let before = host.snapshot();
    let entry_root = before
        .source_root_for_path(Path::new(MAIN))
        .expect("the entry module plans a root");
    let legacy_root = before
        .source_root_for_path(Path::new(LEGACY))
        .expect("the legacy module plans a root");
    assert_ne!(entry_root, legacy_root, "two modules, two roots");
    let input_revision = before.input_revision(Path::new(MAIN));
    let config = before
        .parse_config_for_path(Path::new(MAIN))
        .expect("main has parse inputs");

    assert_eq!(request(&before, &[MAIN]), vec![true]);
    assert_eq!(stat(&before, QueryKind::Parse), QueryStat::new(1, 0));
    assert_eq!(request(&before, &[MAIN]), vec![true]);
    assert_eq!(
        stat(&before, QueryKind::Parse),
        QueryStat::new(1, 1),
        "the second request over the entry root is a hit"
    );

    assert!(
        host.set_file_source_root(&uri(MAIN), legacy_root).raw() != u32::MAX,
        "the rebinding interns the file"
    );
    let after = host.snapshot();
    assert_eq!(
        after.source_root_for_path(Path::new(MAIN)),
        Some(legacy_root),
        "the file now belongs to the legacy root"
    );
    assert_eq!(
        after.input_revision(Path::new(MAIN)),
        input_revision,
        "the rebinding moves no input revision"
    );
    assert_ne!(
        after.parse_config_for_path(Path::new(MAIN)),
        Some(config),
        "the rebinding moves the ParseConfig"
    );
    assert_eq!(request(&after, &[MAIN]), vec![true]);
    assert_eq!(
        stat(&after, QueryKind::Parse),
        QueryStat::new(1, 0),
        "a source-root move is a new key, so the request parses rather than \
         hitting the entry of the old root"
    );
    assert_eq!(after.provider_reads(), 0);
}

// ------------------------------------------------------------- boundedness

/// The bound is a byte budget, and an entry that does not fit is not retained.
#[test]
fn the_cache_is_bounded_by_bytes() {
    let io = ten_file_io();
    let paths = ten_file_paths();
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();

    // Measure one entry with an unbounded cache...
    let mut measure = host_with(project(), io.clone());
    measure.load_reachable(&paths.iter().map(PathBuf::from).collect::<Vec<_>>());
    let measured = measure.snapshot();
    assert_eq!(request(&measured, &refs[..1]), vec![true]);
    let entry_bytes = measured.parse_cache().resident_bytes();
    assert!(entry_bytes > 0, "an entry costs bytes");
    assert_eq!(measured.parse_cache().len(), 1);
    drop(measured);
    drop(measure);

    // ... then bound a second host to exactly one entry.
    let mut bounded = host_with(project(), io).with_parse_cache_budget(entry_bytes);
    bounded.load_reachable(&paths.iter().map(PathBuf::from).collect::<Vec<_>>());
    let snapshot = bounded.snapshot();
    for (index, path) in refs.iter().enumerate() {
        assert_eq!(request(&snapshot, &[*path]), vec![true]);
        assert!(
            snapshot.parse_cache().resident_bytes() <= entry_bytes,
            "step {index}: {} resident bytes exceed the {entry_bytes}-byte budget",
            snapshot.parse_cache().resident_bytes()
        );
        assert_eq!(
            snapshot.parse_cache().len(),
            1,
            "step {index}: the budget fits exactly one entry"
        );
        assert!(snapshot.parse_cache().holds_path(Path::new(path)));
        for other in refs.iter().filter(|other| *other != path) {
            assert!(
                !snapshot.parse_cache().holds_path(Path::new(other)),
                "step {index}: {other} must have been evicted"
            );
        }
    }
    assert_eq!(
        snapshot.parse_cache().evictions(),
        refs.len() - 1,
        "one eviction per inserted entry after the first"
    );
    // The evictions changed nothing: every load still answered `true`.
    assert_eq!(snapshot.provider_reads(), 0);
}

/// Eviction is a deterministic function of the access sequence, and it never
/// changes an answer: the answers under a two-entry budget equal the answers
/// with caching switched off.
#[test]
fn eviction_is_deterministic_and_never_changes_an_answer() {
    let io = full_io();
    let paths = ten_file_paths();
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();

    // One entry's accounted size, measured once.
    let measure = full_host(io.clone(), usize::MAX);
    let measured = measure.snapshot();
    assert_eq!(request(&measured, &refs[..1]), vec![true]);
    let entry_bytes = measured.parse_cache().resident_bytes();
    drop(measured);
    drop(measure);

    // One run: build a host with `budget`, load every file in order, and record
    // the whole observable state.
    let run = |budget: usize| {
        let host = full_host(io.clone(), budget);
        let snapshot = host.snapshot();
        assert_eq!(request(&snapshot, &refs), vec![true; 10]);
        // The pinned state is read *before* the answer queries below, so the
        // answer phase cannot move it: the cache's residency and the parse
        // counters describe the one request, not the measurement that follows.
        let resident: Vec<bool> = refs
            .iter()
            .map(|path| snapshot.parse_cache().holds_path(Path::new(path)))
            .collect();
        let state = (
            resident,
            snapshot.parse_cache().evictions(),
            snapshot.parse_cache().resident_bytes(),
            snapshot.query_stat(QueryKind::Parse),
            snapshot.provider_reads(),
        );
        let answers: Vec<ModuleAnswer> = refs
            .iter()
            .map(|path| module_answer(&snapshot, path, &["v0", "v9", "main"]))
            .collect();
        (answers, state)
    };

    let first = run(2 * entry_bytes);
    let second = run(2 * entry_bytes);
    assert_eq!(
        first, second,
        "the same access sequence must evict the same entries and leave the \
         same resident bytes"
    );
    let (answers_bounded, bounded) = &first;
    let (resident, evictions, resident_bytes, parse, reads) = bounded;
    assert_eq!(
        resident,
        &vec![
            false, false, false, false, false, false, false, false, true, true
        ],
        "a two-entry budget keeps the two most recently used files"
    );
    assert_eq!(*evictions, 8);
    assert!(*resident_bytes <= 2 * entry_bytes);
    assert_eq!(parse.executions, 10, "every distinct file was parsed once");
    assert_eq!(parse.hits, 0, "no repeat inside one request");
    assert_eq!(*reads, 0);

    // Cache off (budget 0): every query is an execution, and the answers are
    // exactly the bounded run's.
    let off = run(0);
    assert_eq!(
        off.0, *answers_bounded,
        "eviction cannot change an answer: the bounded run and the cache-off \
         run answer identically"
    );
    assert_eq!(off.1.0, vec![false; 10], "a zero budget retains nothing");
    assert_eq!(off.1.1, 0, "a zero budget bypasses admission");
    assert_eq!(off.1.3.hits, 0, "a zero budget can never record a hit");
    assert_eq!(off.1.3.executions, 10);

    // And the unbounded run answers identically too.
    let unbounded = run(usize::MAX);
    assert_eq!(unbounded.0, *answers_bounded);
    assert_eq!(unbounded.1.0, vec![true; 10]);
    assert_eq!(unbounded.1.1, 0, "nothing needed eviction");
    assert_eq!(unbounded.1.3.hits, 0, "one request, one load per file");
}

// -------------------------------------------------------- negative results

/// An absent or interned-but-unpublished file is never parsed, never recorded
/// and never stored: no entry point fabricates a parse for missing text, and a
/// query never reads the provider to find one. Publication is the only way the
/// file becomes visible — the sensitivity control shows a load publishing it
/// and the next query parsing it once.
#[test]
fn an_absent_or_unpublished_file_is_never_parsed_cached_or_memoized() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(LIB, LIB_TEXT);
    let mut host = host_with(project(), io.clone());
    let root = host
        .snapshot()
        .source_root_for_path(Path::new(ETS))
        .expect("the planned source root");
    let interned = host.set_file_source_root(&uri(ABSENT), root);
    let snapshot = host.snapshot();
    assert!(snapshot.text(interned).is_none(), "no text was published");
    assert!(
        snapshot.parse_config(interned).is_some(),
        "the path itself has parse inputs"
    );

    // A `FileId`-keyed ask, and every `FileId`-keyed query shape, refuse an
    // interned-but-unpublished file before recording anything.
    assert!(snapshot.parse_id(interned).is_none(), "no text, no parse");
    assert_eq!(
        check_diagnostics(&snapshot, interned, CheckProfile::Full),
        Vec::new()
    );
    assert_eq!(arkui_hir_in_file(&snapshot, interned), None);
    assert_eq!(
        expr_type_in_file(&snapshot, interned, TextPosition::new(0)),
        None
    );
    for kind in QueryKind::ALL {
        assert_eq!(
            stat(&snapshot, kind),
            QueryStat::ZERO,
            "{} must record nothing for a refused query",
            kind.name()
        );
    }
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0, "the query never asked the provider");
    assert!(
        snapshot.parse_cache().is_empty(),
        "a negative result is not a parse and is not cached"
    );

    // A path load of an unpublished `.ets` file refuses with **no** provider
    // probe; a non-source path is refused even earlier. Under
    // `R1-NO-QUERY-IO` the absence of a published input is the whole answer.
    assert!(
        ModuleGraph::new(&snapshot)
            .load(Path::new(ABSENT))
            .is_none()
    );
    assert!(
        ModuleGraph::new(&snapshot)
            .load(Path::new(OUTSIDE))
            .is_none()
    );
    for kind in [
        QueryKind::Parse,
        QueryKind::ItemTree,
        QueryKind::DefMap,
        QueryKind::Body,
        QueryKind::Inference,
    ] {
        assert_eq!(
            stat(&snapshot, kind),
            QueryStat::ZERO,
            "{} must record nothing for a refusal",
            kind.name()
        );
    }
    assert_eq!(
        stat(&snapshot, QueryKind::ModuleGraphLoad),
        QueryStat::new(2, 0),
        "only the two load attempts are executions"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the query cannot probe either path: nothing was read"
    );
    assert_eq!(io.read_count(), 0);
    assert!(!snapshot.parse_cache().holds_path(Path::new(OUTSIDE)));

    // The repeat inside one snapshot is answered by the request memo: still no
    // parse, still no read.
    assert!(
        ModuleGraph::new(&snapshot)
            .load(Path::new(ABSENT))
            .is_none()
    );
    assert_eq!(stat(&snapshot, QueryKind::Parse), QueryStat::ZERO);
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0);

    // The file appears on the provider. A new snapshot still refuses it: a
    // query observes **publication**, not the disk, so the appeared file is
    // invisible until a load publishes it.
    io.add_file(ABSENT, "export const appeared = 1;\n");
    let later = host.snapshot();
    assert!(later.parse_id(interned).is_none(), "still unpublished");
    assert!(ModuleGraph::new(&later).load(Path::new(ABSENT)).is_none());
    assert_eq!(
        stat(&later, QueryKind::Parse),
        QueryStat::ZERO,
        "the appeared file is not parsed: no query read it"
    );
    assert_eq!(
        later.provider_reads(),
        0,
        "the new snapshot does not re-read on a query's behalf"
    );

    // Sensitivity control: a load that **publishes** the path moves the answer;
    // the query then parses the published text exactly once. The refusals above
    // are the publication boundary, not a broken fixture.
    let report = host.load_reachable(&[PathBuf::from(ABSENT)]);
    assert_eq!(report.files, 1, "the load publishes the appeared file");
    let published = host.snapshot();
    assert!(
        ModuleGraph::new(&published)
            .load(Path::new(ABSENT))
            .is_some()
    );
    assert_eq!(
        stat(&published, QueryKind::Parse),
        QueryStat::new(1, 0),
        "the published file is parsed once"
    );
    assert_eq!(
        published.provider_reads(),
        0,
        "the query answered from the published text"
    );
}

// ------------------------------------------------------- answer equality

/// What one module-graph request answers for one path.
#[derive(Debug, PartialEq)]
struct ModuleAnswer {
    loaded: bool,
    exports: Vec<String>,
    resolved: Vec<(String, Option<String>)>,
}

fn module_answer(snapshot: &AnalysisSnapshot, path: &str, probes: &[&str]) -> ModuleAnswer {
    let graph = ModuleGraph::new(snapshot);
    let loaded = graph.load(Path::new(path));
    let exports = loaded
        .as_ref()
        .map(|module| {
            let mut names: Vec<String> = module
                .tree
                .exports
                .iter()
                .map(|entry| entry.exported.clone())
                .collect();
            names.sort();
            names
        })
        .unwrap_or_default();
    let resolved = probes
        .iter()
        .map(|probe| {
            (
                (*probe).to_string(),
                graph
                    .resolve_export(Path::new(path), probe)
                    .map(|declaration| resolved_key(&declaration)),
            )
        })
        .collect();
    ModuleAnswer {
        loaded: loaded.is_some(),
        exports,
        resolved,
    }
}

/// A stable projection of a resolved declaration.
///
/// `ResolvedDeclaration`'s derived `Debug` prints its whole `LoadedModule`,
/// whose `HashMap` fields iterate in an instance-dependent order, so the
/// rendering is not an answer. This projection names the answer: where the
/// declaration is, what it is called, and the span it is declared at.
fn resolved_key(declaration: &arkts_lsp::analysis::module_graph::ResolvedDeclaration) -> String {
    format!(
        "{}|{}|{:?}|{}..{}|module_target={}",
        declaration.path.display(),
        declaration.uri,
        declaration.name,
        u32::from(declaration.name_range.start()),
        u32::from(declaration.name_range.end()),
        declaration.module_target,
    )
}

/// One module answer per path, in path order.
fn module_answers(snapshot: &AnalysisSnapshot, paths: &[&str]) -> Vec<ModuleAnswer> {
    paths
        .iter()
        .map(|path| module_answer(snapshot, path, &["v0", "v9", "main"]))
        .collect()
}

/// Every feature answer the cache can affect, as one comparable value.
#[derive(Debug, PartialEq)]
struct FeatureAnswers {
    hover_declaration: Option<lsp_types::Hover>,
    hover_use: Option<lsp_types::Hover>,
    highlights: Vec<lsp_types::DocumentHighlight>,
    completion: Vec<lsp_types::CompletionItem>,
    signature: Option<lsp_types::SignatureHelp>,
    inferred: Option<TypeAt>,
    arkui: Option<ArkUiHir>,
    diagnostics: Vec<Vec<Diagnostic>>,
}

fn feature_answers(snapshot: &AnalysisSnapshot) -> FeatureAnswers {
    let call = uri(CALL);
    let main = uri(MAIN);
    let main_id = file_id_of(snapshot, MAIN);
    FeatureAnswers {
        hover_declaration: arkts_lsp::features::hover::hover(
            snapshot,
            &call,
            position_of(snapshot, CALL, "main"),
        ),
        hover_use: arkts_lsp::features::hover::hover(
            snapshot,
            &main,
            position_of(snapshot, MAIN, "helper + n"),
        ),
        highlights: arkts_lsp::features::highlight::document_highlight(
            snapshot,
            &call,
            position_of(snapshot, CALL, "add"),
        ),
        completion: arkts_lsp::features::completion::completion(
            snapshot,
            &call,
            position_of(snapshot, CALL, "return a + b"),
        ),
        signature: arkts_lsp::features::signature_help::signature_help(
            snapshot,
            &call,
            after_call_paren(snapshot),
        ),
        inferred: expr_type_in_file(
            snapshot,
            main_id,
            TextPosition::new(MAIN_TEXT.find("helper + n").expect("the needle") as u32),
        ),
        arkui: arkui_hir_in_file(snapshot, file_id_of(snapshot, PAGE)),
        diagnostics: vec![
            check_diagnostics(snapshot, main_id, CheckProfile::Full),
            check_diagnostics(snapshot, file_id_of(snapshot, CALL), CheckProfile::Full),
            check_diagnostics(snapshot, file_id_of(snapshot, PAGE), CheckProfile::Full),
        ],
    }
}

/// The position just after the `(` of `add(1, 2)`: inside the call.
fn after_call_paren(snapshot: &AnalysisSnapshot) -> lsp_types::Position {
    let document = snapshot.document(&uri(CALL)).expect("call is open");
    let offset = document.text().find("add(1").expect("the call") + 4;
    document
        .line_index()
        .position(document.text(), text_size::TextSize::new(offset as u32))
}

/// The same answers with the cache on and with it off.
///
/// The cache-off run is `ParseCache::new(0)`: admission is skipped,
/// so every query executes. The cache-on run is the default
/// budget. Every answer below must be equal — `Vec<Diagnostic>`, `TypeAt`,
/// `ArkUiHir`, hover, highlights, completion items, signature help and the
/// module graph's resolved declarations.
#[test]
fn answers_with_the_cache_on_equal_answers_with_it_off() {
    let io = full_io();
    let paths = ten_file_paths();
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();

    // One run: three phases, with the parse counter sampled between them so
    // the *mechanism* is pinned exactly and not only the answers.
    let run = |budget: usize| {
        let host = full_host(io.clone(), budget);
        let snapshot = host.snapshot();
        assert_eq!(request(&snapshot, &refs), vec![true; 10]);
        let after_request = snapshot.query_stat(QueryKind::Parse);
        let modules: Vec<ModuleAnswer> = refs
            .iter()
            .map(|path| module_answer(&snapshot, path, &["v0", "main"]))
            .collect();
        let after_modules = snapshot.query_stat(QueryKind::Parse);
        let features = feature_answers(&snapshot);
        let after_features = snapshot.query_stat(QueryKind::Parse);
        (
            modules,
            features,
            after_request,
            after_modules,
            after_features,
            snapshot.provider_reads(),
        )
    };

    let off = run(0);
    let mid = run(1);
    let on = run(usize::MAX);
    // A second cache-on run is an independent host over the same fixture; the
    // repeat round is the cache-served one, so a hit that changed an answer
    // would show up here.
    let on_repeat = run(usize::MAX);
    assert_eq!(
        on.0, on_repeat.0,
        "a repeat cache-on round differs in its module-graph answers"
    );
    assert_eq!(
        on.1, on_repeat.1,
        "a repeat cache-on round differs in its feature answers"
    );

    assert_eq!(off.0, on.0, "module-graph answers differ");
    assert_eq!(off.1, on.1, "feature answers differ");
    assert_eq!(mid.0, on.0, "budget 1 module-graph answers differ");
    assert_eq!(mid.1, on.1, "budget 1 feature answers differ");

    // Independent oracle. The equality above compares three runs of one
    // implementation, so a bug shared by the cache-on and cache-off paths is
    // green there. These answers are written from the fixture text instead of
    // being captured from this run:
    // * `f0.ets` is `export const v0 = 0;`, so it exports exactly `v0` at
    //   13..15 and resolves no `main`;
    assert_eq!(
        on.0[0],
        ModuleAnswer {
            loaded: true,
            exports: vec!["v0".to_string()],
            resolved: vec![
                (
                    "v0".to_string(),
                    Some(format!(
                        "{}|{}|Some(\"v0\")|13..15|module_target=false",
                        arkts_lsp::text::normalize_path_spelling(format!("{ETS}/f0.ets"))
                            .to_string_lossy(),
                        uri(&format!("{ETS}/f0.ets"))
                    )),
                ),
                ("main".to_string(), None),
            ],
        },
        "f0 answers the fixture's export, not merely the cache's"
    );
    // * `main.ets`'s `const n: number = 'text'` is the one type error:
    //   TS 2322 on `n`. `call.ets` is clean; `page.ets` carries its expected
    //   missing-ArkUI-decorator warning.
    let main_diagnostics = &on.1.diagnostics[0];
    let annotated_n = MAIN_TEXT
        .find("const n: number")
        .expect("the annotated declarator")
        + "const ".len();
    assert_eq!(
        main_diagnostics.len(),
        1,
        "main.ets reports exactly the annotated initializer: {main_diagnostics:?}"
    );
    assert_eq!(main_diagnostics[0].code.number(), 2322);
    assert_eq!(
        main_diagnostics[0].range,
        TextRange::new(
            u32::try_from(annotated_n).expect("fits u32").into(),
            u32::try_from(annotated_n + 1).expect("fits u32").into(),
        ),
        "the report is the binding name, not the initializer or the whole statement"
    );
    assert_eq!(
        main_diagnostics[0].message,
        "Type 'string' is not assignable to type 'number'."
    );
    assert!(
        on.1.diagnostics[1].is_empty(),
        "call.ets is clean: {:?}",
        on.1.diagnostics[1]
    );
    let page_diagnostics = &on.1.diagnostics[2];
    assert_eq!(
        page_diagnostics.len(),
        1,
        "page.ets reports exactly the missing ArkUI decorator: {page_diagnostics:?}"
    );
    assert_eq!(
        page_diagnostics[0].code,
        DiagnosticCode::ArkUiMainStructMissingDecorators
    );
    assert_eq!(page_diagnostics[0].severity, Severity::Warning);
    assert_eq!(
        page_diagnostics[0].range,
        TextRange::new(7u32.into(), 11u32.into()),
        "the warning is anchored on the struct name `Page` at 7..11"
    );
    assert_eq!(
        page_diagnostics[0].message,
        "Decorator '@Component', '@ComponentV2', or '@CustomDialog' is missing for struct \
         'Page'."
    );
    // * hover on the `main` declaration renders the declaration and sits on
    //   its name token;
    let hover =
        on.1.hover_declaration
            .as_ref()
            .expect("hover at the main declaration");
    let hover_text = match &hover.contents {
        lsp_types::HoverContents::Markup(markup) => &markup.value,
        other => panic!("expected a markdown hover, got {other:?}"),
    };
    assert_eq!(
        hover_text, "```ets\nfunction main\n```\n\ndeclared at line 3, character 16",
        "hover renders the declaration and its exact source position"
    );
    assert_eq!(
        hover.range,
        Some(lsp_types::Range {
            start: lsp_types::Position {
                line: 3,
                character: 16,
            },
            end: lsp_types::Position {
                line: 3,
                character: 20,
            },
        }),
        "hover's range is the declaration name token at 3:16..3:20"
    );
    // * highlight at the `add` call site is the declaration/use pair, on the
    //   reference's columns (0:16 and 4:20);
    assert_eq!(
        on.1.highlights.len(),
        2,
        "highlight is the declaration/use pair: {:?}",
        on.1.highlights
    );
    assert_eq!(
        on.1.highlights
            .iter()
            .map(|highlight| (highlight.range.start.line, highlight.range.start.character))
            .collect::<Vec<_>>(),
        vec![(0, 16), (4, 20)],
        "the pair is anchored on the two `add` tokens"
    );
    // * signature help at `add(` is the declared two-parameter signature.
    let signature = on.1.signature.as_ref().expect("signature help at add(");
    assert_eq!(signature.signatures.len(), 1);
    assert_eq!(signature.signatures[0].label, "add(a: number, b: number)");
    assert_eq!(
        signature.signatures[0].parameters.as_ref().map(Vec::len),
        Some(2)
    );
    assert_eq!(signature.active_parameter, Some(0));
    // The inference answer is deliberately not pinned here: `helper + n`
    // crosses the import, and the per-file inference entry answers `unknown`
    // for it (the import type lives in the module graph, a separate contract).
    // Pinning either string would freeze that separation as a cache fact, so
    // the four feature answers above carry the independent oracle instead.
    assert_eq!(off.5, 0, "cache off: frozen inputs, no provider read");
    assert_eq!(mid.5, 0, "budget 1: frozen inputs, no provider read");
    assert_eq!(on.5, 0, "cache on: frozen inputs, no provider read");

    // Phase 1 — one request over ten files. Ten parses either way: nothing has
    // been cached yet on the first request, so this phase proves the runs are
    // comparable and not that the cache works.
    assert_eq!(off.2, QueryStat::new(10, 0));
    assert_eq!(mid.2, QueryStat::new(10, 0));
    assert_eq!(on.2, QueryStat::new(10, 0));

    // Phase 2 — a module-graph answer for each of the ten files, one fresh
    // request per file. This is the same *work* in both runs (twenty loads of
    // ten distinct files); only the cache differs, and exactly:
    let off_modules = delta(off.2, off.3);
    let mid_modules = delta(mid.2, mid.3);
    let on_modules = delta(on.2, on.3);
    assert_eq!(
        off_modules,
        QueryStat::new(10, 0),
        "control: a zero budget re-parses all ten files"
    );
    assert_eq!(
        mid_modules,
        QueryStat::new(10, 0),
        "control: a budget too small to hold one entry re-parses all ten files"
    );
    assert_eq!(
        on_modules,
        QueryStat::new(0, 10),
        "the default budget answers all ten from the cache: ten hits, no execution"
    );

    // Phase 3 — the feature queries. The cache-on run is served hits wherever
    // it re-asks for a file it already parsed; the cache-off run never is.
    let off_features = delta(off.3, off.4);
    let mid_features = delta(mid.3, mid.4);
    let on_features = delta(on.3, on.4);
    assert_eq!(off_features.hits, 0, "a zero budget can never record a hit");
    assert_eq!(
        mid_features.hits, 0,
        "a one-byte budget can never record a hit"
    );
    assert!(
        on_features.hits > 0,
        "the feature queries re-asked for cached files: {on_features:?}"
    );
    assert!(
        on_features.executions < off_features.executions,
        "the cache-on feature phase did strictly less work: {on_features:?} vs {off_features:?}"
    );
}

/// The counter delta between two readings.
fn delta(before: QueryStat, after: QueryStat) -> QueryStat {
    QueryStat {
        executions: after.executions - before.executions,
        hits: after.hits - before.hits,
    }
}

// ----------------------------------------------------------- truncation

/// A budget-truncated project is still reported incomplete with the cache on,
/// before and after queries, and never as clean.
#[test]
fn a_budget_truncated_preload_is_still_incomplete_with_the_cache_on() {
    let io = ten_file_io();
    let mut host = host_with(project(), io).with_load_budget(LoadBudget {
        max_files: 0,
        max_dirs: 0,
        max_rounds: 1,
        ..LoadBudget::default()
    });
    let load = host.preload_project();
    assert!(load.report.truncated, "the budget cut the load short");
    assert!(
        load.targets.len() < 10,
        "the enumeration itself was cut short: {} of 10 targets",
        load.targets.len()
    );
    assert!(
        !host.project_inputs_complete(),
        "a truncated load cannot claim a complete project"
    );
    let snapshot = host.snapshot();
    assert!(!snapshot.project_inputs_complete());
    assert!(
        snapshot.input_completeness().truncated,
        "the snapshot carries the truncation it was captured with"
    );

    // A query over the truncated table **fails closed**: the preload published
    // no text, and a query has no provider seam to fall back on
    // (`R1-NO-QUERY-IO`), so the load refuses without reading and records no
    // parse. What it cannot do is turn the project into a complete one: the
    // claim is captured with the observation and no query moves it.
    //
    // OLD PREMISE: the query used to read the provider through the snapshot's
    // memo because the preload never published the text. That read — and the
    // `true` answer it bought — is gone with the query seam; the honest new
    // answer is the fail-closed refusal.
    assert_eq!(request(&snapshot, &[&ten_file_paths()[0]]), vec![false]);
    assert_eq!(
        stat(&snapshot, QueryKind::Parse),
        QueryStat::ZERO,
        "a refused query parses nothing"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "a query cannot pay for the read the preload did not do"
    );
    let again = host.snapshot();
    assert!(
        !again.project_inputs_complete(),
        "the claim is captured with the observation and does not move"
    );
    assert!(again.input_completeness().truncated);
    assert_eq!(
        again.query_stat(QueryKind::Parse),
        QueryStat::ZERO,
        "a fresh snapshot starts its counters at zero"
    );
}

// ------------------------------------------- the retained text is the proof

/// An identical key over different text is a **miss**.
///
/// This is the property that makes a wrong or stale revision component
/// non-catastrophic: the key's revisions are the fast path, but the entry also
/// retains the exact text it parsed and every lookup compares it, so a key
/// that collides over different text can only cause a re-parse — never a stale
/// answer. The case is constructed directly on the cache because a snapshot
/// cannot hold two texts for one path.
#[test]
fn an_identical_key_over_different_text_is_a_miss() {
    let key = ParseKey {
        path: PathBuf::from(MAIN),
        input_revision: Some(7),
        file_revision: Some(3),
        source_root: None,
        config: ParseConfig::arkts(),
    };
    let cache = ParseCache::new(usize::MAX);
    let text: Arc<str> = Arc::from(MAIN_TEXT);
    cache.insert(
        key.clone(),
        Arc::new(ParsedFile::new(
            Arc::new(parse_with_config(&text, key.config)),
            text.clone().into(),
            Arc::new(key.clone()),
        )),
    );
    let charged = cache.resident_bytes();

    assert!(
        cache.get(&key, &text).is_some(),
        "the same key over the same text is a hit"
    );
    assert!(
        cache.get(&key, MAIN_TEXT_V2).is_none(),
        "the same key over different text must MISS: the text is the authority"
    );
    assert!(
        cache.get(&key, &text).is_some(),
        "the refused lookup left the resident entry alone"
    );
    assert_eq!(cache.len(), 1, "a refused lookup inserts nothing");
    assert_eq!(cache.evictions(), 0, "a refused lookup evicts nothing");
    assert_eq!(
        cache.resident_bytes(),
        charged,
        "a refused lookup charges nothing"
    );
}

// ----------------------------------- above the budget: thrash characterization

/// Above the budget an all-closed-file sweep degrades — pinned as *identical
/// answers*, not as a good hit rate.
///
/// With a three-entry budget and ten closed files loaded in path order, the
/// evictable class is LRU, so it evicts exactly what the next sweep is about to
/// ask for: the second sweep is **0 hits / 10 executions**. That is the
/// design of the closed-file class: an entry the session has opened or already
/// hit lives in the protected segment and survives exactly this sweep, which
/// `tests/database/query_cache_policy.rs` pins. What this test owns is the part that
/// matters for correctness and that no policy change may break: the answers of
/// the thrashing run equal a zero-budget run's, byte for byte, and the cache
/// stays inside its byte budget.
#[test]
fn an_over_budget_sweep_thrashes_but_answers_identically() {
    let io = ten_file_io();
    let paths = ten_file_paths();
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    let seeds: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();

    let entry_bytes = {
        let mut host = host_with(project(), io.clone());
        // The measurement request must resolve from published inputs: a query
        // cannot read (`R1-NO-QUERY-IO`), so publish the one file first.
        host.load_reachable(&seeds[..1]);
        let snapshot = host.snapshot();
        assert_eq!(request(&snapshot, &refs[..1]), vec![true]);
        snapshot.parse_cache().resident_bytes()
    };

    // The reference answers, computed with caching switched off.
    let reference = {
        let mut host = host_with(project(), io.clone()).with_parse_cache_budget(0);
        host.load_reachable(&seeds);
        let snapshot = host.snapshot();
        assert_eq!(request(&snapshot, &refs), vec![true; 10]);
        module_answers(&snapshot, &refs)
    };

    let mut host = host_with(project(), io.clone()).with_parse_cache_budget(3 * entry_bytes);
    host.load_reachable(&seeds);
    let snapshot = host.snapshot();

    assert_eq!(request(&snapshot, &refs), vec![true; 10], "first sweep");
    let first = (
        snapshot.parse_cache().evictions(),
        snapshot.parse_cache().len(),
        snapshot.query_stat(QueryKind::Parse),
    );
    assert_eq!(
        first,
        (7, 3, QueryStat::new(10, 0)),
        "the first sweep parses every file and settles at the three most \
         recently used entries"
    );

    assert_eq!(request(&snapshot, &refs), vec![true; 10], "second sweep");
    let second = (
        snapshot.parse_cache().evictions(),
        snapshot.parse_cache().len(),
        snapshot.query_stat(QueryKind::Parse),
    );
    assert_eq!(
        second,
        (17, 3, QueryStat::new(20, 0)),
        "the second all-closed-file sweep is zero hits — the evictable class's \
         measured contract, unchanged by the two-segment policy"
    );
    assert_eq!(
        module_answers(&snapshot, &refs),
        reference,
        "thrashing cannot change an answer: the thrashing run answers exactly \
         like a zero-budget run"
    );
    assert_eq!(snapshot.provider_reads(), 0);

    // A budget of one byte evicts every entry immediately, so *every* ask is
    // an execution; the answers are still the reference's.
    let mut host = host_with(project(), io).with_parse_cache_budget(1);
    host.load_reachable(&seeds);
    let snapshot = host.snapshot();
    assert_eq!(request(&snapshot, &refs), vec![true; 10]);
    assert_eq!(
        snapshot.parse_cache().len(),
        0,
        "a one-byte budget holds nothing"
    );
    assert_eq!(snapshot.parse_cache().resident_bytes(), 0);
    assert_eq!(
        snapshot.parse_cache().evictions(),
        10,
        "every insert was evicted"
    );
    assert_eq!(snapshot.query_stat(QueryKind::Parse), QueryStat::new(10, 0));
    assert_eq!(
        module_answers(&snapshot, &refs),
        reference,
        "a one-byte budget answers exactly like the reference"
    );
}

// ------------------------------------- queries never read the provider

/// Every `parse_id` call site — `analysis::check::diagnostics`, the ArkUI HIR
/// entry and the inference façade — and the document-first feature sites answer
/// from **published inputs only**: with an empty provider and nothing
/// published, an open document still answers all of them, and both the
/// snapshot's miss count and the provider's own call log stay at zero.
///
/// This is the `R1-NO-QUERY-IO` invariant at the parse boundary: core queries
/// have zero provider reads, `parse_id` has no provider fallback, while
/// `parse_file`/`parse_uri` — the *loading* entries the module graph uses — may
/// read and are measured by `provider_reads()`.
#[test]
fn query_parses_never_read_the_provider() {
    let io = Arc::new(MemLoaderIo::new());
    let mut host = host_with(project(), io.clone());
    host.open(Document::from_path(
        uri(CALL),
        Path::new(CALL),
        1,
        CALL_TEXT,
    ));
    let snapshot = host.snapshot();
    let file = file_id_of(&snapshot, CALL);
    assert!(
        snapshot.input_revision(Path::new(CALL)).is_none(),
        "nothing was published: the path is known only through the overlay"
    );

    // FileId-keyed queries: the check pipeline, the ArkUI HIR, the type façade.
    let diagnostics = check_diagnostics(&snapshot, file, CheckProfile::Full);
    let hir = arkui_hir_in_file(&snapshot, file);
    let inferred = expr_type_in_file(
        &snapshot,
        file,
        TextPosition::new(CALL_TEXT.find("return a + b").expect("the body") as u32),
    );
    // Document-first feature queries: hover, highlight, signature help,
    // completion — each resolves the overlay first and parses through the
    // path-keyed entry with that very text.
    let hovered = arkts_lsp::features::hover::hover(
        &snapshot,
        &uri(CALL),
        position_of(&snapshot, CALL, "add"),
    );
    let highlights = arkts_lsp::features::highlight::document_highlight(
        &snapshot,
        &uri(CALL),
        position_of(&snapshot, CALL, "add"),
    );
    let signature = arkts_lsp::features::signature_help::signature_help(
        &snapshot,
        &uri(CALL),
        after_call_paren(&snapshot),
    );
    let items = arkts_lsp::features::completion::completion(
        &snapshot,
        &uri(CALL),
        position_of(&snapshot, CALL, "return a + b"),
    );
    let call_type = expr_type_in_file(
        &snapshot,
        file,
        TextPosition::new(CALL_TEXT.find("add(1, 2)").expect("the call") as u32),
    )
    .expect("the call's type is inferred");

    assert!(hir.is_some(), "the overlay lowers");
    assert!(inferred.is_some(), "the overlay infers");
    assert_eq!(
        call_type.display, "(number, number) => number",
        "the FileId-keyed inference façade answers from the overlay"
    );
    assert!(diagnostics.is_empty(), "the overlay is clean");
    assert!(hovered.is_some(), "the overlay answers hover");
    assert!(!highlights.is_empty(), "the overlay answers highlights");
    assert!(signature.is_some(), "the overlay answers signature help");
    assert!(!items.is_empty(), "the overlay answers completion");
    assert_eq!(
        io.read_count(),
        0,
        "no query asked the provider: every answer came from the overlay"
    );
    assert_eq!(
        (io.text_reads().len(), io.dir_reads().len()),
        (0, 0),
        "not even a directory probe"
    );
    assert_eq!(snapshot.provider_reads(), 0);
    // And the work is attributed: the first parse of each shape is one
    // execution, every later one a hit over the same overlay text.
    let parse = snapshot.query_stat(QueryKind::Parse);
    assert_eq!(
        parse.executions, 1,
        "one overlay, one parse, whatever the query shape: {parse:?}"
    );
    assert!(parse.hits >= 4, "the later queries are hits: {parse:?}");
}

// ------------------------------------ the overlay is found by path, not by URI

/// The client's URI spelling: `ca%6Cl.ets` is `call.ets` with an over-encoded
/// `l`. Legal per RFC 3986, not the canonical re-encoding of its own path, and
/// produced by real clients.
const SPELLED_CALL: &str = "file:///fixture-d/project/entry/src/main/ets/ca%6Cl.ets";

/// A second non-canonical spelling of the same path: `cal%6C.ets` also decodes
/// to `call.ets`, so both spellings name one file under two VFS identities.
const SPELLED_CALL_TWO: &str = "file:///fixture-d/project/entry/src/main/ets/cal%6C.ets";

/// The text the fixture publishes for the call file when a "disk" copy exists:
/// it declares `pub`, and no `add`, so an answer taken from it is
/// distinguishable from an answer taken from the overlay.
const PUBLISHED_CALL: &str = "export function pub(): number {\n  return 1;\n}\n";

/// The LSP position of the first `needle`, moved `skip` bytes into it.
fn position_in_at(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    needle: &str,
    skip: usize,
) -> lsp_types::Position {
    let document = snapshot
        .document(uri)
        .expect("the fixture opens this document");
    let offset = document.text().find(needle).expect("the needle exists") + skip;
    document
        .line_index()
        .position(document.text(), text_size::TextSize::new(offset as u32))
}

/// The LSP position at the start of the first `needle`.
fn position_in(snapshot: &AnalysisSnapshot, uri: &str, needle: &str) -> lsp_types::Position {
    position_in_at(snapshot, uri, needle, 0)
}

/// One query set, so two URI spellings of one document can be compared as a
/// single value.
type OverlayAnswers = (
    Option<lsp_types::Hover>,
    Option<lsp_types::Hover>,
    Vec<lsp_types::DocumentHighlight>,
    Option<lsp_types::SignatureHelp>,
    Vec<lsp_types::CompletionItem>,
);

fn overlay_answers(snapshot: &AnalysisSnapshot, uri: &str) -> OverlayAnswers {
    (
        arkts_lsp::features::hover::hover(snapshot, uri, position_in(snapshot, uri, "add")),
        arkts_lsp::features::hover::hover(snapshot, uri, position_in(snapshot, uri, "add(1, 2)")),
        arkts_lsp::features::highlight::document_highlight(
            snapshot,
            uri,
            position_in(snapshot, uri, "add"),
        ),
        arkts_lsp::features::signature_help::signature_help(
            snapshot,
            uri,
            position_in_at(snapshot, uri, "add(1, 2)", 4),
        ),
        arkts_lsp::features::completion::completion(
            snapshot,
            uri,
            position_in(snapshot, uri, "return a + b"),
        ),
    )
}

/// A non-canonical URI spelling of an open document is found **by path**, so
/// every document query answers from the overlay with no provider read — and
/// the canonical spelling of the same path answers identically.
///
/// URI spelling is a VFS identity: a document opened as `ca%6Cl.ets` is not the
/// document opened as `call.ets` (pin: the `document(uri)` assertions below).
/// The path-keyed overlay layer indexes by path, so both spellings still reach
/// one overlay and no path-keyed entry falls through to the provider.
#[test]
fn a_noncanonical_uri_overlay_answers_by_path_and_never_reads() {
    let decoded = uri_to_path(SPELLED_CALL).expect("the spelling decodes");
    assert_eq!(decoded, Path::new(CALL), "the spelling names call.ets");
    assert_ne!(
        path_to_uri(&decoded),
        SPELLED_CALL,
        "and it is not the canonical re-encoding: that is the trigger"
    );

    let io = Arc::new(MemLoaderIo::new());
    let mut host = host_with(project(), io.clone());
    host.open(Document::from_path(SPELLED_CALL, &decoded, 1, CALL_TEXT));
    let snapshot = host.snapshot();

    // URI identity is untouched: the overlay is open under the client's
    // spelling and is *not* the canonical URI's document.
    assert!(snapshot.document(SPELLED_CALL).is_some());
    assert!(snapshot.document(&uri(CALL)).is_none());
    // The path-keyed overlay layer finds it anyway.
    assert_eq!(
        snapshot
            .document_by_path(Path::new(CALL))
            .map(|document| document.text()),
        Some(CALL_TEXT),
        "the overlay is the document for its path"
    );
    assert_eq!(
        snapshot.text_for_path(Path::new(CALL)).as_deref(),
        Some(CALL_TEXT)
    );

    let spelled = overlay_answers(&snapshot, SPELLED_CALL);
    assert!(spelled.0.is_some(), "hover answers from the overlay");
    assert!(spelled.1.is_some(), "hover on a body use answers too");
    assert_eq!(
        spelled.2.len(),
        2,
        "declaration + use, found by path: {:?}",
        spelled.2
    );
    assert!(
        spelled.3.is_some(),
        "signature help answers from the overlay"
    );
    assert!(
        !spelled.4.is_empty(),
        "completion answers from the overlay ({} items)",
        spelled.4.len()
    );
    assert_eq!(
        io.read_count(),
        0,
        "the overlay answered: the provider was never asked"
    );
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(
        (io.text_reads().len(), io.dir_reads().len()),
        (0, 0),
        "not even a directory probe"
    );
    let parse = snapshot.query_stat(QueryKind::Parse);
    assert_eq!(parse.executions, 1, "one overlay, one parse: {parse:?}");
    assert!(parse.hits >= 4, "later queries are hits: {parse:?}");

    // The `FileId`-keyed entry and the path-keyed entries share one parse.
    let interned = snapshot
        .file_id(SPELLED_CALL)
        .expect("the overlay is interned");
    let by_path = snapshot
        .parse_file(Path::new(CALL))
        .expect("parses by path");
    let by_id = snapshot.parse_id(interned).expect("parses by id");
    assert!(
        Arc::ptr_eq(&by_path, &by_id),
        "the path-keyed and FileId-keyed entries agree on one parse"
    );
    assert_eq!(&*by_id.text, CALL_TEXT);
    let call_type = expr_type_in_file(
        &snapshot,
        interned,
        TextPosition::new(CALL_TEXT.find("add(1, 2)").expect("the call") as u32),
    )
    .expect("the call's type is inferred");
    assert_eq!(
        call_type.display, "(number, number) => number",
        "the FileId-keyed inference façade answers from the overlay"
    );

    // The canonical spelling of the same path answers identically — the
    // spelling changes identity, never the answer.
    let mut canonical_host = host_with(project(), Arc::new(MemLoaderIo::new()));
    canonical_host.open(Document::from_path(
        uri(CALL),
        Path::new(CALL),
        1,
        CALL_TEXT,
    ));
    let canonical = canonical_host.snapshot();
    assert_eq!(
        overlay_answers(&canonical, &uri(CALL)),
        spelled,
        "the spelling must not reach the answer"
    );
    assert_eq!(canonical.provider_reads(), 0);
}

/// A non-canonical overlay **wins over a published input at the canonical
/// path**.
///
/// The published input holds different text (it declares `pub`, not `add`), so
/// an answer taken from it is observably wrong. The path-keyed overlay layer
/// must prefer the open document for its path, and must do so without falling
/// through to the provider — a wrong answer with `provider_reads() == 0` and no
/// counter movement would otherwise be invisible.
#[test]
fn a_noncanonical_uri_overlay_wins_over_a_published_input() {
    let decoded = uri_to_path(SPELLED_CALL).expect("the spelling decodes");
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(CALL, PUBLISHED_CALL);
    let mut host = host_with(project(), io.clone());
    // Publish the disk text first, then open the overlay under the
    // non-canonical spelling: `open` does not re-load, so the two texts stay
    // different and the query has to choose.
    let report = host.load_reachable(&[PathBuf::from(CALL)]);
    assert_eq!(report.files, 1);
    host.open(Document::from_path(SPELLED_CALL, &decoded, 1, CALL_TEXT));
    let snapshot = host.snapshot();
    let reads_after_load = io.read_count();

    assert_eq!(
        snapshot
            .file_input(Path::new(CALL))
            .map(|input| &*input.text),
        Some(PUBLISHED_CALL),
        "the published input really holds the other text"
    );
    assert_eq!(
        snapshot.text_for_path(Path::new(CALL)).as_deref(),
        Some(CALL_TEXT),
        "the overlay wins for the path it belongs to"
    );

    let hovered = arkts_lsp::features::hover::hover(
        &snapshot,
        SPELLED_CALL,
        position_in(&snapshot, SPELLED_CALL, "add"),
    );
    assert!(
        hovered.is_some(),
        "the overlay answers: the published text has no `add`"
    );
    assert_eq!(
        io.read_count(),
        reads_after_load,
        "the query added no provider read"
    );
    assert_eq!(snapshot.provider_reads(), 0);
    // The `FileId`-keyed query agrees with the overlay too.
    let interned = snapshot
        .file_id(SPELLED_CALL)
        .expect("the overlay is interned");
    assert!(
        check_diagnostics(&snapshot, interned, CheckProfile::Full).is_empty(),
        "the overlay is clean"
    );
    assert!(snapshot.parse_id(interned).is_some());
    assert_eq!(
        arkts_lsp::features::hover::hover(
            &snapshot,
            SPELLED_CALL,
            position_in(&snapshot, SPELLED_CALL, "export"),
        ),
        None,
        "`export` is not a symbol and `pub` is not in the overlay, so the \
         answer cannot have come from the published text"
    );
    let by_path = snapshot
        .parse_file(Path::new(CALL))
        .expect("parses by path");
    let by_id = snapshot.parse_id(interned).expect("parses by id");
    assert!(
        Arc::ptr_eq(&by_path, &by_id),
        "the canonical path finds the spelled overlay's parse"
    );
    assert_eq!(&*by_path.text, CALL_TEXT);
}

// ------------------------------------- publication and the source-root key

/// A path the provider alone answers parses under `input_revision = None`; once
/// a load publishes the same path, the moved input revision is a new key even
/// though the text is byte-identical, so the parse must re-execute.
///
/// The two entry points split as documented: the **query** entry
/// ([`ModuleGraph::load`], through `parse_id`) refuses the unpublished path
/// without reading, while the **loading** entry ([`AnalysisSnapshot::parse_file`])
/// may read and is what proves the key move. The query entry then answers from
/// the published text with zero reads.
///
/// OLD PREMISE: the query load itself used to read, so the test drove the key
/// move through `ModuleGraph::load` alone. A query can no longer read, so the
/// provider-backed parse is stated on the loading entry where it belongs.
#[test]
fn publishing_a_path_between_snapshots_moves_its_key() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(LIB, LIB_TEXT);
    let mut host = host_with(project(), io);

    let first = host.snapshot();
    assert_eq!(
        first.input_revision(Path::new(LIB)),
        None,
        "nothing published yet"
    );
    // The query entry fails closed: an unpublished path is not a query answer.
    assert!(
        ModuleGraph::new(&first).load(Path::new(LIB)).is_none(),
        "the query cannot read the unpublished path"
    );
    assert_eq!(
        stat(&first, QueryKind::Parse),
        QueryStat::ZERO,
        "the refusal fabricated no parse"
    );
    assert_eq!(
        first.provider_reads(),
        0,
        "the query never asked the provider"
    );
    // The loading entry may read, and parses under `input_revision = None`.
    assert!(
        first.parse_file(Path::new(LIB)).is_some(),
        "the provider-backed loading entry parses"
    );
    assert_eq!(
        stat(&first, QueryKind::Parse),
        QueryStat::new(1, 0),
        "the provider parse is an execution under no input revision"
    );
    assert_eq!(
        first.provider_reads(),
        1,
        "the loading entry read the provider once"
    );

    let report = host.load_reachable(&[PathBuf::from(LIB)]);
    assert_eq!(report.files, 1, "the load published the path");
    let second = host.snapshot();
    let revision = second
        .input_revision(Path::new(LIB))
        .expect("the path is published now");
    assert_eq!(
        second.parse_config_for_path(Path::new(LIB)),
        first.parse_config_for_path(Path::new(LIB)),
        "only the input revision moved"
    );
    assert!(
        second.parse_file(Path::new(LIB)).is_some(),
        "the loading entry parses the published path"
    );
    assert_eq!(
        stat(&second, QueryKind::Parse),
        QueryStat::new(1, 0),
        "publishing the path (input revision {revision}) is a new key even \
         though the text is byte-identical"
    );
    assert!(
        ModuleGraph::new(&second).load(Path::new(LIB)).is_some(),
        "the query entry answers the published path"
    );
    assert_eq!(
        stat(&second, QueryKind::Parse),
        QueryStat::new(1, 1),
        "and the query entry is served the loading entry's parse as a hit"
    );
    assert_eq!(second.provider_reads(), 0, "the published text answered");
}

/// The source-root identity is a key component on its own: moving a file
/// between two roots whose `ParseConfig`s are equal still re-parses, because
/// only the root id can tell the two keys apart.
#[test]
fn moving_a_file_between_two_identically_configured_roots_is_a_new_key() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT);
    let mut host =
        AnalysisHost::with_loader_io(two_arkts_root_project(), Arc::new(SdkModel::empty()), io);
    host.open(Document::from_path(
        uri(PAGE),
        Path::new(PAGE),
        1,
        PAGE_TEXT,
    ));
    let report = host.load_reachable(&[PathBuf::from(PAGE)]);
    assert!(report.failures.is_empty(), "no load failure expected");

    let before = host.snapshot();
    let page = file_id_of(&before, PAGE);
    let root_one = before
        .source_root_for_path(Path::new(PAGE))
        .expect("the page has a root");
    let root_two = before
        .source_root_for_path(Path::new(&format!("{LEGACY}/probe.ets")))
        .expect("the second module has a root");
    assert_ne!(root_one, root_two, "the project really has two roots");
    let config = before.parse_config(page).expect("the page parses");

    assert!(before.parse_file(Path::new(PAGE)).is_some());
    assert_eq!(stat(&before, QueryKind::Parse), QueryStat::new(1, 0));
    assert!(before.parse_file(Path::new(PAGE)).is_some());
    assert_eq!(
        stat(&before, QueryKind::Parse),
        QueryStat::new(1, 1),
        "the repeat ask is a hit before the move"
    );

    assert!(
        host.set_file_source_root(&uri(PAGE), root_two).raw() != u32::MAX,
        "the move interns the file"
    );
    let after = host.snapshot();
    assert_eq!(
        after.source_root_for_path(Path::new(PAGE)),
        Some(root_two),
        "the file moved to the second root"
    );
    assert_eq!(
        after.parse_config(page).expect("the page parses"),
        config,
        "the two roots resolve to the same ParseConfig, so only the source-root \
         identity can distinguish the keys"
    );
    assert_eq!(
        after.input_revision(Path::new(PAGE)),
        before.input_revision(Path::new(PAGE)),
        "and no input revision moved"
    );
    assert!(after.parse_file(Path::new(PAGE)).is_some());
    assert_eq!(
        stat(&after, QueryKind::Parse),
        QueryStat::new(1, 0),
        "a move between two identically configured roots is a new key"
    );
    assert_eq!(after.provider_reads(), 0);
}

/// A client that re-sends the same buffer at a new version moves the open
/// document's file revision while leaving the text byte-identical; the parse
/// must re-execute rather than be served from the unchanged-text entry.
#[test]
fn a_client_revision_bump_over_identical_text_moves_the_key() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(CALL, CALL_TEXT);
    let mut host = host_with(project(), io).with_parse_cache_budget(usize::MAX);
    host.open(Document::from_path(
        uri(CALL),
        Path::new(CALL),
        1,
        CALL_TEXT,
    ));
    let before = host.snapshot();
    let file = file_id_of(&before, CALL);
    assert_eq!(before.file_revision(file), Some(1));
    assert!(before.parse_file(Path::new(CALL)).is_some());
    assert_eq!(stat(&before, QueryKind::Parse), QueryStat::new(1, 0));
    assert!(before.parse_file(Path::new(CALL)).is_some());
    assert_eq!(
        stat(&before, QueryKind::Parse),
        QueryStat::new(1, 1),
        "the repeat is a hit before the version moves"
    );

    host.change(&uri(CALL), 2, &[replace_all(CALL_TEXT)])
        .expect("the identical-text edit applies");
    let after = host.snapshot();
    assert_eq!(
        after.file_revision(file),
        Some(2),
        "the client's version moved the file revision"
    );
    assert_eq!(
        after.text(file).as_deref(),
        Some(CALL_TEXT),
        "the text is byte-identical"
    );
    assert_eq!(
        after.input_revision(Path::new(CALL)),
        before.input_revision(Path::new(CALL)),
        "and the input revision did not move"
    );
    assert!(after.parse_file(Path::new(CALL)).is_some());
    assert_eq!(
        stat(&after, QueryKind::Parse),
        QueryStat::new(1, 0),
        "a new file revision over identical text is a new key"
    );
    assert_eq!(after.provider_reads(), 0);
}

// ------------------------------------------- the retained text is the proof

/// The second revision of `lib.ets`: the same first export plus `extra`, so an
/// answer taken from the old parse is observably different.
const LIB_TEXT_V2: &str = "export const helper = 1;\nexport const extra = 2;\n";

/// **Publication moves the answer; a provider text change does not.**
///
/// `lib` is published, so the query answers v1. Changing the provider's text
/// afterwards moves nothing the snapshot can see: a fresh snapshot still
/// answers v1 from the frozen input, with a parse **hit** and zero reads. A
/// load that republishes the path then moves its input revision — a new parse
/// key — so the next snapshot re-parses and answers the new text, never a stale
/// entry.
///
/// OLD PREMISE: this test changed the provider's text and expected the next
/// snapshot's **query** to read the provider and re-parse. Under
/// `R1-NO-QUERY-IO` a query cannot read; the "identical key over different
/// text is a miss" half it used to prove is pinned directly on the cache by
/// [`an_identical_key_over_different_text_is_a_miss`].
#[test]
fn a_provider_text_change_between_snapshots_reparses_and_answers_the_new_text() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(LIB, LIB_TEXT);
    let mut host = host_with(project(), io.clone());

    // Publish v1 up front: every query below resolves from frozen inputs.
    let report = host.load_reachable(&[PathBuf::from(LIB)]);
    assert_eq!(report.files, 1, "the closure load publishes lib");
    let before = host.snapshot();
    {
        let graph = ModuleGraph::new(&before);
        let loaded = graph.load(Path::new(LIB)).expect("lib loads");
        assert_eq!(loaded.tree.exports.len(), 1, "v1 exports only `helper`");
    }
    assert_eq!(stat(&before, QueryKind::Parse), QueryStat::new(1, 0));
    let revision_before = before
        .input_revision(Path::new(LIB))
        .expect("the path is published");

    // The provider's text changes. Nothing published moves, so nothing the
    // snapshot can see moves: a fresh query still answers v1, and it does so
    // from the cache rather than by reading.
    assert!(io.set_text(LIB, LIB_TEXT_V2), "the provider text changes");
    let frozen = host.snapshot();
    {
        let graph = ModuleGraph::new(&frozen);
        let loaded = graph
            .load(Path::new(LIB))
            .expect("the frozen input still answers");
        assert_eq!(
            loaded.tree.exports.len(),
            1,
            "the frozen snapshot never observes the provider's new text"
        );
        assert!(
            graph.resolve_export(Path::new(LIB), "extra").is_none(),
            "the new export exists only in the provider, which the query did not read"
        );
    }
    let file_id = frozen.file_id(&uri(LIB)).expect("lib is interned");
    assert!(frozen.parse_id(file_id).is_some());
    assert_eq!(
        stat(&frozen, QueryKind::Parse),
        QueryStat::new(0, 1),
        "the unchanged frozen text is a parse hit"
    );
    assert_eq!(
        frozen.provider_reads(),
        0,
        "a query never reads the provider"
    );

    // Publication is what moves the answer: a load republishes the path with
    // the new text under a moved input revision, and the next query re-parses
    // and answers it.
    let report = host.load_reachable(&[PathBuf::from(LIB)]);
    assert_eq!(report.files, 1, "the load republishes the path");
    let published = host.snapshot();
    let revision_after = published
        .input_revision(Path::new(LIB))
        .expect("the path is still published");
    assert_ne!(
        revision_after, revision_before,
        "the republished text is a new input revision"
    );
    let graph = ModuleGraph::new(&published);
    let loaded = graph.load(Path::new(LIB)).expect("v2 loads");
    assert_eq!(
        stat(&published, QueryKind::Parse),
        QueryStat::new(1, 0),
        "the republished text is a new key, so the parse re-executes"
    );
    assert_eq!(
        loaded.tree.exports.len(),
        2,
        "the answer follows the republished text"
    );
    assert!(graph.resolve_export(Path::new(LIB), "extra").is_some());
    assert_eq!(published.provider_reads(), 0, "the published text answered");
}

/// A closed file loaded by the module graph and then queried by `FileId` is one
/// parse: the loading entry and the query entry share one key, so the query is
/// a hit on what the load parsed.
#[test]
fn a_closed_file_loaded_then_queried_is_one_parse() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(CALL, CALL_TEXT);
    let mut host = host_with(project(), io);
    let report = host.load_reachable(&[PathBuf::from(CALL)]);
    assert_eq!(report.files, 1, "the closure load publishes the call file");
    let snapshot = host.snapshot();
    let file = file_id_of(&snapshot, CALL);
    assert!(snapshot.text(file).is_some(), "the load published the text");

    assert!(
        ModuleGraph::new(&snapshot).load(Path::new(CALL)).is_some(),
        "the closed file loads"
    );
    assert_eq!(
        stat(&snapshot, QueryKind::Parse),
        QueryStat::new(1, 0),
        "the load parses"
    );
    let queried = snapshot.parse_id(file).expect("the published text parses");
    assert_eq!(
        stat(&snapshot, QueryKind::Parse),
        QueryStat::new(1, 1),
        "the FileId-keyed query is a hit on the parse the load made"
    );
    assert_eq!(snapshot.provider_reads(), 0);
    assert!(!queried.output.module.items.is_empty());
}

// ------------------------------------------------------ the spelling of a URI

/// A CJK path a client sent with **lowercase** percent-hex: it decodes to the
/// same file as its canonical, uppercase re-encoding.
const SPELLED_CJK: &str = "file:///fixture-d/project/entry/src/main/ets/%e9%a1%b5%e9%9d%a2.ets";
/// The canonical re-encoding of [`SPELLED_CJK`]'s path.
const CANONICAL_CJK: &str = "file:///fixture-d/project/entry/src/main/ets/%E9%A1%B5%E9%9D%A2.ets";

/// A mixed-case percent-hex CJK spelling answers over the whole observable
/// feature set exactly like its canonical spelling, with no provider read.
#[test]
fn a_lowercase_percent_hex_cjk_spelling_answers_like_its_canonical_spelling() {
    let decoded = uri_to_path(SPELLED_CJK).expect("the spelling decodes");
    assert_eq!(
        decoded.file_name().and_then(|name| name.to_str()),
        Some("页面.ets"),
        "the spelling names a CJK file"
    );
    assert_eq!(
        path_to_uri(&decoded),
        CANONICAL_CJK,
        "the canonical re-encoding uses uppercase hex"
    );
    assert_ne!(CANONICAL_CJK, SPELLED_CJK, "the trigger");

    let io = Arc::new(MemLoaderIo::new());
    let mut host = host_with(project(), io.clone());
    host.open(Document::from_path(SPELLED_CJK, &decoded, 1, CALL_TEXT));
    let snapshot = host.snapshot();
    assert!(snapshot.document(SPELLED_CJK).is_some());
    assert!(snapshot.document(CANONICAL_CJK).is_none());
    assert_eq!(
        snapshot
            .document_by_path(&decoded)
            .map(|document| document.text()),
        Some(CALL_TEXT),
        "the CJK path finds the overlay indexed by path"
    );

    let answers = overlay_answers(&snapshot, SPELLED_CJK);
    assert!(answers.0.is_some(), "hover answers");
    assert_eq!(answers.2.len(), 2, "highlight answers by path");
    assert!(answers.3.is_some(), "signature help answers");
    assert!(!answers.4.is_empty(), "completion answers");
    assert_eq!(
        (io.read_count(), snapshot.provider_reads()),
        (0, 0),
        "no provider read for a mixed-case percent-hex spelling"
    );

    let mut canonical_host = host_with(project(), Arc::new(MemLoaderIo::new()));
    canonical_host.open(Document::from_path(CANONICAL_CJK, &decoded, 1, CALL_TEXT));
    let canonical = canonical_host.snapshot();
    assert_eq!(
        overlay_answers(&canonical, CANONICAL_CJK),
        answers,
        "the mixed-case spelling answers exactly like the canonical one"
    );
}

/// A URI that decodes to no path is not an overlay for any path, and every
/// query refuses **before** touching the provider: no panic, no read, no
/// counter, no cache entry.
#[test]
fn an_undecodable_uri_is_not_an_overlay_for_any_path_and_refuses_without_reading() {
    let weird = "untitled:Untitled-1";
    assert!(uri_to_path(weird).is_none(), "a non-file URI has no path");
    let guessed = "/fixture-d/untitled";
    let io = Arc::new(MemLoaderIo::new());
    let mut host = host_with(project(), io.clone());
    host.open(Document::from_path(weird, Path::new(guessed), 1, CALL_TEXT));
    let snapshot = host.snapshot();
    let file = snapshot.file_id(weird).expect("the document is interned");

    assert!(snapshot.document(weird).is_some(), "the overlay is open");
    assert!(snapshot.is_open(weird));
    assert!(
        snapshot.document_by_path(Path::new(guessed)).is_none(),
        "an undecodable URI is not the overlay for any path"
    );
    assert!(
        snapshot.parse_uri(weird).is_none(),
        "there is no path to parse"
    );
    assert!(snapshot.parse_id(file).is_none());

    let position = lsp_types::Position {
        line: 3,
        character: 15,
    };
    assert_eq!(
        arkts_lsp::features::hover::hover(&snapshot, weird, position),
        None
    );
    assert!(
        arkts_lsp::features::highlight::document_highlight(&snapshot, weird, position).is_empty()
    );
    assert_eq!(
        arkts_lsp::features::signature_help::signature_help(&snapshot, weird, position),
        None
    );
    // Completion may still answer *lexically* from the text it holds (scope
    // items need no parse); what it must not do is parse or read, which the
    // counter loop and the cache assertion below cover.
    let _ = arkts_lsp::features::completion::completion(&snapshot, weird, position);
    assert_eq!(
        check_diagnostics(&snapshot, file, CheckProfile::Full),
        Vec::new()
    );
    assert_eq!(
        (io.read_count(), snapshot.provider_reads()),
        (0, 0),
        "a URI with no path reads nothing"
    );
    for kind in QueryKind::ALL {
        assert_eq!(
            stat(&snapshot, kind),
            QueryStat::ZERO,
            "{} must record nothing for a refusal",
            kind.name()
        );
    }
    assert_eq!(snapshot.parse_cache().len(), 0);
}

/// The second text a duplicate-spelling fixture opens, with a declaration the
/// first text does not have.
const CALL_TEXT_V2: &str = "export function other(): number {\n  return 7;\n}\n";

/// Two spellings of one path, both open, are two documents and **one** index
/// entry. The rule is deterministic: the most recently revised document wins,
/// ties go to the smaller `FileId`. The path's parse entry is the winner's
/// text, so a query addressed to the losing spelling parses the winner.
#[test]
fn two_spellings_of_one_path_are_indexed_by_revision_then_by_file_id() {
    for spelled in [SPELLED_CALL, SPELLED_CALL_TWO] {
        assert_eq!(
            uri_to_path(spelled).as_deref(),
            Some(Path::new(CALL)),
            "{spelled} decodes to call.ets"
        );
    }

    let io = Arc::new(MemLoaderIo::new());
    let mut host = host_with(project(), io.clone());
    host.open(Document::from_path(
        SPELLED_CALL,
        Path::new(CALL),
        1,
        CALL_TEXT,
    ));
    host.open(Document::from_path(
        SPELLED_CALL_TWO,
        Path::new(CALL),
        1,
        CALL_TEXT_V2,
    ));
    let snapshot = host.snapshot();
    let id_a = snapshot.file_id(SPELLED_CALL).expect("a interned");
    let id_b = snapshot.file_id(SPELLED_CALL_TWO).expect("b interned");
    assert_ne!(id_a, id_b, "two spellings are two identities");
    assert_eq!(snapshot.file_revision(id_a), Some(1));
    assert_eq!(
        snapshot.file_revision(id_b),
        Some(1),
        "both first-opens sit at revision 1: the tie case"
    );
    assert!(id_a < id_b, "the spellings were interned in order");
    assert_eq!(
        snapshot
            .document_by_path(Path::new(CALL))
            .map(|document| document.text()),
        Some(CALL_TEXT),
        "on equal revisions the smaller FileId wins, deterministically"
    );

    // The same state reached in the other open order: the winner follows the
    // FileId order, not a fixed spelling.
    let mut swapped = host_with(project(), Arc::new(MemLoaderIo::new()));
    swapped.open(Document::from_path(
        SPELLED_CALL_TWO,
        Path::new(CALL),
        1,
        CALL_TEXT_V2,
    ));
    swapped.open(Document::from_path(
        SPELLED_CALL,
        Path::new(CALL),
        1,
        CALL_TEXT,
    ));
    let swapped = swapped.snapshot();
    assert_eq!(
        swapped
            .document_by_path(Path::new(CALL))
            .map(|document| document.text()),
        Some(CALL_TEXT_V2),
        "with the open order swapped, the other spelling wins the tie"
    );

    // A moved revision outranks the tie-break, and the path's parse entry is
    // the winner's text.
    host.change(SPELLED_CALL_TWO, 2, &[replace_all(CALL_TEXT_V2)])
        .expect("b edit");
    let snapshot = host.snapshot();
    assert_eq!(snapshot.file_revision(id_b), Some(2));
    assert_eq!(
        snapshot
            .document_by_path(Path::new(CALL))
            .map(|document| document.text()),
        Some(CALL_TEXT_V2),
        "the most recently revised spelling wins"
    );
    assert_eq!(
        snapshot
            .parse_uri(SPELLED_CALL)
            .map(|parsed| parsed.text.to_string()),
        Some(CALL_TEXT_V2.to_string()),
        "the path's parse entry is the index winner's text, so a query \
         addressed to the losing spelling parses the winner"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the ambiguity is resolved from the snapshot, never by reading"
    );

    // The survivor wins when the winner is closed; both closed is no overlay.
    host.close(SPELLED_CALL_TWO);
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot
            .document_by_path(Path::new(CALL))
            .map(|document| document.text()),
        Some(CALL_TEXT),
        "closing the winner falls back to the survivor"
    );
    host.close(SPELLED_CALL);
    let snapshot = host.snapshot();
    assert!(
        snapshot.document_by_path(Path::new(CALL)).is_none(),
        "no open document is no overlay for the path"
    );
    assert!(snapshot.document(SPELLED_CALL).is_none());
    assert!(snapshot.document(SPELLED_CALL_TWO).is_none());
    assert_eq!(snapshot.text_for_path(Path::new(CALL)), None);
}

/// The third text: the call file with a declaration the original does not have.
const CALL_TEXT_EDITED: &str = "export function add(a: number, b: number): number {\n  return a + b;\n}\nexport function other(): number {\n  return 7;\n}\n";

/// An edit to an overlay whose client spelling never interns the canonical URI
/// is still re-parsed: the parse key takes the overlay's file revision because
/// `file_id_for_path` is overlay-first. The retained-text comparison is the
/// second guard, so the stale entry cannot be served either way.
#[test]
fn a_spelled_overlay_is_reparsed_after_an_edit() {
    let decoded = uri_to_path(SPELLED_CALL).expect("the spelling decodes");
    let io = Arc::new(MemLoaderIo::new());
    let mut host = host_with(project(), io.clone());
    host.open(Document::from_path(SPELLED_CALL, &decoded, 1, CALL_TEXT));
    let before = host.snapshot();
    let file = before.file_id(SPELLED_CALL).expect("interned");
    assert_eq!(
        before.file_id_for_path(Path::new(CALL)),
        Some(file),
        "the path resolves to the spelled overlay, so the parse key takes its \
         file revision"
    );
    assert!(before.file_revision(file).is_some(), "the document has one");
    assert!(
        before.input_revision(Path::new(CALL)).is_none(),
        "unpublished"
    );
    let first = before.parse_file(Path::new(CALL)).expect("parses");
    assert_eq!(&*first.text, CALL_TEXT);
    assert_eq!(stat(&before, QueryKind::Parse), QueryStat::new(1, 0));

    host.change(SPELLED_CALL, 2, &[replace_all(CALL_TEXT_EDITED)])
        .expect("the edit applies");
    let after = host.snapshot();
    let second = after.parse_file(Path::new(CALL)).expect("parses");
    assert_eq!(
        &*second.text, CALL_TEXT_EDITED,
        "the edited text is parsed — the overlay revision and retained-text \
         comparison both detect the edit"
    );
    assert_eq!(
        after.parse_id(file).map(|parsed| parsed.text.to_string()),
        Some(CALL_TEXT_EDITED.to_string()),
        "the FileId-keyed query agrees"
    );
    assert_eq!(after.provider_reads(), 0, "the overlay answered throughout");
    assert_eq!(io.read_count(), 0);
    assert!(
        second
            .output
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("other")),
        "the new declaration is in the answer"
    );
}

/// Closing a spelled overlay removes it for its path too: the path-keyed layer
/// then answers from the published input (or refuses, when nothing is
/// published), exactly as it would for a canonical overlay.
#[test]
fn closing_a_spelled_overlay_removes_it_for_its_path() {
    let decoded = uri_to_path(SPELLED_CALL).expect("the spelling decodes");
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(CALL, PUBLISHED_CALL);
    let mut host = host_with(project(), io.clone());
    let report = host.load_reachable(&[PathBuf::from(CALL)]);
    assert_eq!(report.files, 1);
    host.open(Document::from_path(SPELLED_CALL, &decoded, 1, CALL_TEXT));
    let open = host.snapshot();
    assert_eq!(
        open.text_for_path(Path::new(CALL)).as_deref(),
        Some(CALL_TEXT),
        "open: the overlay wins"
    );

    host.close(SPELLED_CALL);
    let closed = host.snapshot();
    assert!(
        closed.document_by_path(Path::new(CALL)).is_none(),
        "closed: the path has no overlay"
    );
    assert_eq!(
        closed.text_for_path(Path::new(CALL)).as_deref(),
        Some(PUBLISHED_CALL),
        "closed: the published input answers"
    );
    let reads_before = io.read_count();
    let parsed = closed.parse_file(Path::new(CALL)).expect("parses");
    assert_eq!(&*parsed.text, PUBLISHED_CALL);
    assert_eq!(
        io.read_count(),
        reads_before,
        "the published text answered: no new provider read"
    );
    assert_eq!(closed.provider_reads(), 0);

    // Nothing published: closing leaves the path to the provider, and a
    // FileId-keyed query of the closed document refuses.
    let mut host = host_with(project(), Arc::new(MemLoaderIo::new()));
    host.open(Document::from_path(SPELLED_CALL, &decoded, 1, CALL_TEXT));
    let file = host.snapshot().file_id(SPELLED_CALL).expect("interned");
    host.close(SPELLED_CALL);
    let closed = host.snapshot();
    assert!(closed.document_by_path(Path::new(CALL)).is_none());
    assert_eq!(closed.text_for_path(Path::new(CALL)), None);
    assert!(
        closed.parse_id(file).is_none(),
        "a closed, unpublished document is not a query answer"
    );
    assert_eq!(
        closed.provider_reads(),
        0,
        "the query refused before probing"
    );
}

// ----------------------------------------------------------------- the race

/// Every parse answer over the race corpus (the ten sweep files plus the four
/// loaded fixtures), as one comparable value.
fn race_answers(snapshot: &AnalysisSnapshot) -> Vec<bool> {
    let files = ten_file_paths();
    let paths = files
        .iter()
        .map(String::as_str)
        .chain([MAIN, LIB, CALL, PAGE]);
    paths
        .map(|path| {
            snapshot
                .file_id_for_path(Path::new(path))
                .and_then(|file_id| snapshot.parse_id(file_id))
                .is_some()
        })
        .collect()
}

/// The duplicate-miss race, measured over repeated runs and pinned as a bound:
/// racing first asks of one key can both miss and both parse, but the answers
/// always equal the single-threaded baseline, the executions are bounded by the
/// number of racing threads, every ask is exactly one execution or one hit, and
/// the duplicate work still leaves one entry per key. The one-key half runs over
/// a **published** file, so the race is pure recomputation: `provider_reads()`
/// and the provider's own log stay at zero (a query graph has no seam).
#[test]
fn the_duplicate_miss_race_is_bounded_over_repeated_runs() {
    const THREADS: usize = 4;
    const ROUNDS: usize = 25;
    const RUNS: usize = 12;

    // Measure the workload instead of guessing it: the number of parse asks one
    // cold round makes, and the number of distinct keys it asks for.
    let baseline = race_answers(&full_host(full_io(), 0).snapshot());
    let (per_round, keys) = {
        let host = full_host(full_io(), usize::MAX);
        let snapshot = host.snapshot();
        let _ = race_answers(&snapshot);
        let parse = stat(&snapshot, QueryKind::Parse);
        (parse.executions + parse.hits, snapshot.parse_cache().len())
    };
    assert_eq!(per_round, 14, "measured: parse asks per cold round");
    assert_eq!(keys, 14, "measured: distinct parse keys per round");
    let asks = per_round * THREADS * ROUNDS;

    let mut four_key = Vec::new();
    for run in 0..RUNS {
        let host = full_host(full_io(), usize::MAX);
        let shared = Arc::new(host.snapshot());
        let before = shared.query_stat(QueryKind::Parse);
        let mut handles = Vec::new();
        for _ in 0..THREADS {
            let snapshot = shared.clone();
            handles.push(thread::spawn(move || {
                (0..ROUNDS)
                    .map(|_| race_answers(&snapshot))
                    .collect::<Vec<_>>()
            }));
        }
        let mut observed = 0usize;
        for handle in handles {
            for round in handle.join().expect("no worker panics") {
                assert_eq!(round, baseline, "run {run}: a concurrent answer moved");
                observed += 1;
            }
        }
        assert_eq!(observed, THREADS * ROUNDS);
        let now = shared.query_stat(QueryKind::Parse);
        let parse = QueryStat::new(now.executions - before.executions, now.hits - before.hits);
        assert!(
            (keys..=keys * THREADS).contains(&parse.executions),
            "run {run} must keep the {keys} keys' executions in {keys}..={} \
             (measured {parse:?})",
            keys * THREADS
        );
        assert_eq!(
            parse.executions + parse.hits,
            asks,
            "run {run}: every ask is exactly one execution or one hit"
        );
        assert_eq!(
            shared.parse_cache().len(),
            keys,
            "run {run}: duplicate executions still leave one entry per key"
        );
        assert_eq!(shared.provider_reads(), 0, "run {run}: frozen inputs");
        four_key.push(parse.executions);
    }

    let mut one_key = Vec::new();
    for run in 0..8 {
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(CALL, CALL_TEXT);
        let mut host = host_with(project(), io.clone());
        // The race needs a published key: a query cannot read (`R1-NO-QUERY-IO`),
        // so publish the file before the threads share the snapshot.
        let report = host.load_reachable(&[PathBuf::from(CALL)]);
        assert_eq!(
            report.files, 1,
            "run {run}: the closure load publishes the file"
        );
        let reads_before = io.read_count();
        let shared = Arc::new(host.snapshot());
        let mut handles = Vec::new();
        for _ in 0..THREADS {
            let snapshot = shared.clone();
            handles.push(thread::spawn(move || {
                ModuleGraph::new(&snapshot).load(Path::new(CALL)).is_some()
            }));
        }
        let mut loaded = 0;
        for handle in handles {
            if handle.join().expect("no worker panics") {
                loaded += 1;
            }
        }
        assert_eq!(loaded, THREADS, "run {run}: every thread loads");
        let parse = shared.query_stat(QueryKind::Parse);
        assert!(
            (1..=THREADS).contains(&parse.executions),
            "run {run} parses one key 1..={THREADS} times (measured {parse:?})"
        );
        let module_load = shared.query_stat(QueryKind::ModuleGraphLoad);
        assert_eq!(
            module_load.executions + module_load.hits,
            THREADS,
            "run {run}: every worker asks for the module"
        );
        assert_eq!(
            parse.executions + parse.hits,
            module_load.executions,
            "run {run}: only a shell miss needs a parse decision"
        );
        assert_eq!(shared.parse_cache().len(), 1);
        // OLD PREMISE: the race drove the snapshot's IO memo, so the misses
        // were pinned `1..=THREADS` and the provider log matched them. The
        // query graph has no seam now: the race recomputes and reads nothing.
        assert_eq!(
            shared.provider_reads(),
            0,
            "run {run}: a query never reads the provider"
        );
        assert_eq!(
            io.read_count(),
            reads_before,
            "run {run}: no worker called the provider"
        );
        one_key.push(parse.executions);
    }

    // The measured tables are the point: the bound is a bound, not an equality.
    assert_eq!(four_key.len(), RUNS);
    assert_eq!(one_key.len(), 8);
}

// ------------------------------------------------------------- the accounting

/// An entry is charged exactly the accounted size [`accounted_bytes_of`]
/// reports, at least the retained text; a re-insert of one key replaces rather
/// than accumulates; and invalidating a path refunds every byte.
#[test]
fn an_entry_is_charged_exactly_its_accounted_size() {
    let config = ParseConfig::arkts();
    let key = ParseKey {
        path: PathBuf::from(CALL),
        input_revision: Some(7),
        file_revision: Some(3),
        source_root: None,
        config,
    };
    let file = Arc::new(ParsedFile::new(
        Arc::new(parse_with_config(CALL_TEXT, config)),
        Arc::<str>::from(CALL_TEXT).into(),
        Arc::new(key.clone()),
    ));
    let accounted = accounted_bytes_of(&key, &file);
    assert!(
        accounted >= CALL_TEXT.len(),
        "the retained text alone is {} bytes; accounted {accounted}",
        CALL_TEXT.len()
    );

    let cache = ParseCache::new(usize::MAX);
    assert_eq!(cache.budget_bytes(), usize::MAX);
    cache.insert(key.clone(), file.clone());
    assert_eq!(cache.resident_bytes(), accounted);
    assert_eq!(cache.len(), 1);
    cache.insert(key.clone(), file.clone());
    assert_eq!(cache.len(), 1, "replacing one key does not add an entry");
    assert_eq!(cache.resident_bytes(), accounted);
    assert_eq!(cache.evictions(), 0);
    assert!(cache.holds_path(Path::new(CALL)));
    assert_eq!(cache.invalidate_path(Path::new(CALL)), 1);
    assert!(cache.is_empty());
    assert_eq!(cache.resident_bytes(), 0, "dropping refunds every byte");
}

/// Bytes one allocation of `payload` bytes costs, the same formula the cache's
/// accounting uses: payload plus the header a boxed slice / `Arc` / `String`
/// carries.
fn allocation(payload: usize) -> usize {
    payload + 2 * std::mem::size_of::<usize>()
}

/// The accounting margin: `walked + walked / 4`.
fn with_margin(walked: usize) -> usize {
    walked + walked / 4
}

/// The green storage an incremental answer holds that the whole-file reference
/// [`without_retained_generations`] builds does not, in walked bytes.
///
/// The reference is a fresh parse of the same text — one arena. A spliced
/// answer holds the superseded arena list plus its own (E1c's `retained_bytes`),
/// and 's generations and that storage are charged by the same
/// `accounted_bytes` walk, so a test that isolates the *generation* charge has
/// to subtract this term first.
fn green_storage_delta(answer: &ParseOutput, reference: &ParseOutput) -> isize {
    answer.green.retained_bytes() as isize - reference.green.retained_bytes() as isize
}

/// [`with_margin`] for a signed delta: the margin is applied to the walked
/// total, so a delta carries it too (±1 B of integer division).
fn margin_of(delta: isize) -> isize {
    delta + delta / 4
}

/// Replace the one occurrence of `needle` and return the new text with the edit
/// that describes the replacement.
fn replace_once(text: &str, needle: &str, replacement: &str) -> (String, ByteEdit) {
    let start = text.find(needle).expect("the marker occurs once");
    let range = TextRange::new(
        (start as u32).into(),
        ((start + needle.len()) as u32).into(),
    );
    let mut next = String::with_capacity(text.len() + replacement.len());
    next.push_str(&text[..start]);
    next.push_str(replacement);
    next.push_str(&text[start + needle.len()..]);
    (next, ByteEdit::new(range, replacement.to_string()))
}

/// A reference answer with the same outline and errors but a **whole-file**
/// green tree over `generation`: every token reads that one generation, so the
/// answer retains no older text. The accounted difference against the
/// incremental answer is therefore **not only** the generations the
/// incremental tree keeps alive beyond its own text: the reference
/// is a fresh one-arena parse, while the incremental answer also carries the
/// superseded arena list plus its own (E1c's `retained_bytes`), and
/// `accounted_bytes` charges both. A caller isolating the generation charge
/// subtracts [`green_storage_delta`] first; the two-term split and the reason
/// the reference does not carry the green storage are documented there (issue
fn without_retained_generations(
    answer: &ParseOutput,
    generation: &FileText,
    config: ParseConfig,
) -> ParseOutput {
    let mut reference = answer.clone();
    reference.green = parse_file_with_config(generation, config).green;
    reference
}

/// The accounted delta of cloning an answer's outline: `Clone` truncates each
/// `Vec`'s capacity to its length while the green tree's child arrays are
/// shared, so this isolates the structural difference between an incremental
/// answer and the reference built by [`without_retained_generations`]. Both
/// reference builders clone the same outline, so subtracting this delta from
/// their difference leaves exactly the text-generation charge.
fn outline_clone_delta(entry: &ParsedFile, generation: &FileText, key: &ParseKey) -> isize {
    let clone = ParsedFile::new(
        Arc::new(entry.output.as_ref().clone()),
        generation.clone(),
        Arc::new(key.clone()),
    );
    accounted_bytes_of(key, &clone) as isize - accounted_bytes_of(key, entry) as isize
}

/// A second and then a third entry over one edited overlay are charged for
/// **every** text generation their trees retain: the item generation `splice`
/// minted and the superseded full text a reused subtree still reads (issue
///
/// The first edit replaces one item and reuses every other top-level subtree,
/// so the second entry's tree holds the old full text through those subtrees'
/// tokens. The second edit replaces a *different* item, so the third entry's
/// tree holds the old full text once more plus both item generations — the old
/// full text must be charged exactly once, not zero times (the pre- bug)
/// and not once per edit (the obvious over-correction).
#[test]
fn an_incremental_entry_is_charged_for_the_generations_it_retains() {
    let config = ParseConfig::arkts();
    // 64 short top-level items, then two editable function items. The sibling
    // consts are the subtrees the splice reuses by identity.
    let mut old_text = String::new();
    for index in 0..62 {
        old_text.push_str(&format!("export const value_{index} = {index};\n"));
    }
    old_text.push_str("export function first(): number {\n  return 11;\n}\n");
    old_text.push_str("export function second(): number {\n  return 22;\n}\n");

    let old_generation = FileText::from(old_text.as_str());
    let previous = parse_file_with_config(&old_generation, config);
    let counters = IncrementalCounters::new();

    // First edit: the second function item. Every const and `first` survive.
    let (middle_text, first_edit) = replace_once(&old_text, "return 22", "return 23");
    let first = reparse_after_edit(&counters, &previous, &old_text, &first_edit, config);
    let ReparseDecision::Incremental {
        item_range: first_item,
        ..
    } = first.decision
    else {
        panic!(
            "the edit is provably inside the second item: {:?}",
            first.decision
        );
    };

    // Second edit: a different item, so the first spliced node is reused too.
    let (new_text, second_edit) = replace_once(&middle_text, "return 11", "return 12");
    let second = reparse_after_edit(&counters, &first.output, &middle_text, &second_edit, config);
    let ReparseDecision::Incremental {
        item_range: second_item,
        ..
    } = second.decision
    else {
        panic!(
            "the edit is provably inside the first function item: {:?}",
            second.decision
        );
    };

    let key = |revision: u64| ParseKey {
        path: PathBuf::from(CALL),
        input_revision: Some(20 + revision),
        file_revision: Some(20 + revision),
        source_root: None,
        config,
    };

    let first_generation = FileText::from(middle_text.as_str());
    let first_file = ParsedFile::new(
        Arc::new(first.output),
        first_generation.clone(),
        Arc::new(key(1)),
    );
    let first_accounted = accounted_bytes_of(&key(1), &first_file);
    let first_reference_output =
        without_retained_generations(&first_file.output, &first_generation, config);
    let first_reference = ParsedFile::new(
        Arc::new(first_reference_output.clone()),
        first_generation.clone(),
        Arc::new(key(1)),
    );
    let first_reference_accounted = accounted_bytes_of(&key(1), &first_reference);
    let first_extra = first_accounted - first_reference_accounted;

    // Payload the incremental tree retains beyond its own full text: the old
    // full text and the item generation. The 1.25 margin applies to both, and
    // to the green storage the spliced tree holds beyond the reference's one
    // arena (E1c).
    let first_payload = allocation(old_text.len()) + allocation(usize::from(first_item.len()));
    let first_expected = with_margin(first_payload) as isize
        + margin_of(green_storage_delta(
            &first_file.output,
            &first_reference_output,
        ));
    let first_delta = outline_clone_delta(&first_file, &first_generation, &key(1));
    assert!(
        (first_extra as isize + first_delta - first_expected).abs() <= 2,
        "the extra charge {first_extra} B, minus the {first_delta} B outline-clone \
         artifact, must be exactly the two distinct retained generations: the \
         superseded full text ({} B) and the item generation ({} B) = \
         {first_payload} B payload / {first_expected} B with the margin \
         (reference charge {first_reference_accounted}, incremental \
         {first_accounted})",
        old_text.len(),
        usize::from(first_item.len()),
    );

    let second_generation = FileText::from(new_text.as_str());
    let second_file = ParsedFile::new(
        Arc::new(second.output),
        second_generation.clone(),
        Arc::new(key(2)),
    );
    let second_accounted = accounted_bytes_of(&key(2), &second_file);
    let second_reference_output =
        without_retained_generations(&second_file.output, &second_generation, config);
    let second_reference = ParsedFile::new(
        Arc::new(second_reference_output.clone()),
        second_generation.clone(),
        Arc::new(key(2)),
    );
    let second_reference_accounted = accounted_bytes_of(&key(2), &second_reference);
    let second_extra = second_accounted - second_reference_accounted;

    // The old full text is charged once, not once per edit, and both item
    // generations are charged.
    let second_payload = allocation(old_text.len())
        + allocation(usize::from(first_item.len()))
        + allocation(usize::from(second_item.len()));
    let second_expected = with_margin(second_payload) as isize
        + margin_of(green_storage_delta(
            &second_file.output,
            &second_reference_output,
        ));
    let second_delta = outline_clone_delta(&second_file, &second_generation, &key(2));
    assert!(
        (second_extra as isize + second_delta - second_expected).abs() <= 2,
        "the extra charge {second_extra} B, minus the {second_delta} B outline-clone \
         artifact, must be exactly the three distinct retained generations \
         ({second_payload} B payload, {second_expected} B with the margin): the \
         old full text ({} B) once and both item generations ({} + {} B), not \
         once per edit",
        old_text.len(),
        usize::from(first_item.len()),
        usize::from(second_item.len()),
    );
    assert!(
        ((second_extra as isize - first_extra as isize)
            - (with_margin(allocation(usize::from(second_item.len()))) as isize
                + margin_of(green_storage_delta(&second_file.output, &first_file.output))))
        .abs()
            <= 2,
        "the second edit adds exactly the item generation it mints, and does not \
         re-charge the old full text or the first item generation"
    );

    // The cache charges exactly that accounting, and releasing the entry
    // refunds it: the generations live exactly as long as the entry.
    let cache = ParseCache::new(usize::MAX);
    cache.insert(key(2), Arc::new(second_file));
    assert_eq!(cache.resident_bytes(), second_accounted);
    assert_eq!(cache.invalidate_path(Path::new(CALL)), 1);
    assert_eq!(cache.resident_bytes(), 0);
}

/// Two entries built from **one** predecessor share the superseded full-text
/// generation. Each is charged it — the documented conservative upper bound for
/// a generation two entries reach — and releasing one refunds exactly its own
/// charge while the other still pays.
///
/// The per-entry `extra + delta` assertions above are the real guards: they
/// redden if a distinct generation stops being charged. The
/// `resident_bytes == a + b` assertion below is a self-consistency check only
/// (both sides use the same accounting function), so it must not be read as a
/// cross-entry deduplication proof.
#[test]
fn entries_sharing_one_superseded_generation_are_each_charged_it() {
    let config = ParseConfig::arkts();
    let mut old_text = String::new();
    for index in 0..12 {
        old_text.push_str(&format!("export const value_{index} = {index};\n"));
    }
    old_text.push_str("export function first(): number {\n  return 11;\n}\n");
    old_text.push_str("export function second(): number {\n  return 22;\n}\n");

    let old_generation = FileText::from(old_text.as_str());
    let previous = parse_file_with_config(&old_generation, config);
    let counters = IncrementalCounters::new();

    // Two independent edits of the same predecessor: both trees reuse the
    // siblings the other edit does not touch, so both hold its generation.
    let (first_text, first_edit) = replace_once(&old_text, "return 22", "return 23");
    let first = reparse_after_edit(&counters, &previous, &old_text, &first_edit, config);
    let ReparseDecision::Incremental {
        item_range: first_item,
        ..
    } = first.decision
    else {
        panic!("first edit fell back: {:?}", first.decision);
    };
    let (second_text, second_edit) = replace_once(&old_text, "return 11", "return 12");
    let second = reparse_after_edit(&counters, &previous, &old_text, &second_edit, config);
    let ReparseDecision::Incremental {
        item_range: second_item,
        ..
    } = second.decision
    else {
        panic!("second edit fell back: {:?}", second.decision);
    };

    let first_key = ParseKey {
        path: PathBuf::from("/sharing/first.ets"),
        input_revision: Some(31),
        file_revision: Some(31),
        source_root: None,
        config,
    };
    let second_key = ParseKey {
        path: PathBuf::from("/sharing/second.ets"),
        input_revision: Some(32),
        file_revision: Some(32),
        source_root: None,
        config,
    };
    let first_generation = FileText::from(first_text.as_str());
    let first_file = ParsedFile::new(
        Arc::new(first.output),
        first_generation.clone(),
        Arc::new(first_key.clone()),
    );
    let first_accounted = accounted_bytes_of(&first_key, &first_file);
    let first_reference_output =
        without_retained_generations(&first_file.output, &first_generation, config);
    let first_reference = ParsedFile::new(
        Arc::new(first_reference_output.clone()),
        first_generation.clone(),
        Arc::new(first_key.clone()),
    );
    let first_extra = first_accounted - accounted_bytes_of(&first_key, &first_reference);
    let first_delta = outline_clone_delta(&first_file, &first_generation, &first_key);
    let first_expected =
        with_margin(allocation(old_text.len()) + allocation(usize::from(first_item.len())))
            as isize
            + margin_of(green_storage_delta(
                &first_file.output,
                &first_reference_output,
            ));
    assert!(
        (first_extra as isize + first_delta - first_expected).abs() <= 2,
        "the first entry is charged the shared old full text and its own item \
         generation: {first_extra} B extra / {first_delta} B clone artifact / \
         {first_expected} B expected"
    );

    let second_generation = FileText::from(second_text.as_str());
    let second_file = ParsedFile::new(
        Arc::new(second.output),
        second_generation.clone(),
        Arc::new(second_key.clone()),
    );
    let second_accounted = accounted_bytes_of(&second_key, &second_file);
    let second_reference_output =
        without_retained_generations(&second_file.output, &second_generation, config);
    let second_reference = ParsedFile::new(
        Arc::new(second_reference_output.clone()),
        second_generation.clone(),
        Arc::new(second_key.clone()),
    );
    let second_extra = second_accounted - accounted_bytes_of(&second_key, &second_reference);
    let second_delta = outline_clone_delta(&second_file, &second_generation, &second_key);
    let second_expected =
        with_margin(allocation(old_text.len()) + allocation(usize::from(second_item.len())))
            as isize
            + margin_of(green_storage_delta(
                &second_file.output,
                &second_reference_output,
            ));
    assert!(
        (second_extra as isize + second_delta - second_expected).abs() <= 2,
        "the second entry is charged the same shared old full text plus its own \
         item generation: {second_extra} B extra / {second_delta} B clone \
         artifact / {second_expected} B expected"
    );

    // Both entries are resident at once and each pays for the shared generation:
    // the total is the documented upper bound, not a deduplicated lower bound.
    let cache = ParseCache::new(usize::MAX);
    cache.insert(first_key.clone(), Arc::new(first_file));
    cache.insert(second_key.clone(), Arc::new(second_file));
    assert_eq!(cache.resident_bytes(), first_accounted + second_accounted);

    // Releasing one refunds exactly its own charge; the survivor stays charged
    // for the generation it still reaches.
    assert_eq!(cache.invalidate_path(Path::new("/sharing/first.ets")), 1);
    assert_eq!(cache.resident_bytes(), second_accounted);
    assert_eq!(cache.len(), 1);
}

// ----------------------------------------------------------------- planning

/// A six-file import cycle on the "disk": the files import the next in a ring,
/// so one planning graph must load every target.
fn cycle_io() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    for index in 0..6 {
        let next = (index + 1) % 6;
        io.add_file(
            format!("{ETS}/unit{index}.ets"),
            format!(
                "import {{ v{next} }} from './unit{next}';\nexport const v{index}: number = \
                 {index};\nexport function f{index}(): number {{ return v{next} + v{index}; }}\n"
            ),
        );
    }
    io
}

/// A planning pass asks each target once and is served no hits — there is no
/// repeat inside one pass — and the check half then reuses those parses, one
/// hit per target. A replay of the planning pass is served entirely by hits.
#[test]
fn a_planning_pass_asks_each_target_once_and_the_check_half_is_all_hits() {
    let io = cycle_io();
    let paths: Vec<String> = (0..6)
        .map(|index| format!("{ETS}/unit{index}.ets"))
        .collect();
    let seeds: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
    let mut host = host_with(project(), io).with_parse_cache_budget(usize::MAX);
    let report = host.load_reachable(&seeds);
    assert!(report.failures.is_empty(), "no load failure expected");
    let snapshot = host.snapshot();

    for chunk in seeds.chunks(PLANNING_CHUNK_TARGETS) {
        let graph = ModuleGraph::new(&snapshot);
        for path in chunk {
            assert!(graph.load(path).is_some(), "planning loads {path:?}");
        }
    }
    assert_eq!(
        stat(&snapshot, QueryKind::Parse),
        QueryStat::new(6, 0),
        "one planning pass parses each of the six targets exactly once and is \
         served no hits — there is no repeat inside one pass"
    );
    assert_eq!(
        stat(&snapshot, QueryKind::ModuleGraphLoad),
        QueryStat::new(6, 0),
        "one graph per target: each target is loaded once"
    );
    assert_eq!(snapshot.parse_cache().len(), 6, "one entry per target");

    // The check half, on the same snapshot: every ask is a hit.
    let before = stat(&snapshot, QueryKind::Parse);
    for path in &seeds {
        let file = snapshot
            .file_id_for_path(path)
            .expect("interned by the load");
        let _ = check_diagnostics(&snapshot, file, CheckProfile::SyntaxOnly);
    }
    let now = stat(&snapshot, QueryKind::Parse);
    assert_eq!(
        delta(before, now),
        QueryStat::new(0, 6),
        "the check half is served planning's parses, one hit per target"
    );

    // A replay of the planning target read is also all hits.
    let before = stat(&snapshot, QueryKind::Parse);
    for path in &seeds {
        let file = snapshot
            .file_id_for_path(path)
            .expect("interned by the load");
        assert!(snapshot.parse_id(file).is_some());
    }
    let now = stat(&snapshot, QueryKind::Parse);
    assert_eq!(
        delta(before, now),
        QueryStat::new(0, 6),
        "a replay of the planning pass is served entirely by hits"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the preload answered everything"
    );
}

/// Write a six-file import cycle as a discoverable project, with the manifests
/// project discovery needs.
fn write_cycle_project(root: &Path, files: usize) -> Vec<PathBuf> {
    let ets = root.join("entry/src/main/ets");
    std::fs::create_dir_all(&ets).expect("source root");
    std::fs::create_dir_all(root.join("AppScope")).expect("AppScope");
    std::fs::write(
        root.join("build-profile.json5"),
        "{\n  \"app\": { \"bundleName\": \"com.example.cache\" },\n  \"modules\": [ \
         { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [ { \"name\": \
         \"default\", \"applyToProducts\": [ \"default\" ] } ] } ]\n}\n",
    )
    .expect("build profile");
    std::fs::write(
        root.join("AppScope/app.json5"),
        "{ \"app\": { \"bundleName\": \"com.example.cache\" } }\n",
    )
    .expect("app scope");
    std::fs::write(
        root.join("entry/src/main/module.json5"),
        "{ \"name\": \"entry\", \"type\": \"entry\", \"srcEntry\": \"./ets/unit_0.ets\", \
         \"deviceTypes\": [ \"phone\" ], \"language\": \"ets\" }\n",
    )
    .expect("module manifest");
    std::fs::write(
        root.join("entry/oh-package.json5"),
        "{ \"name\": \"entry\", \"version\": \"1.0.0\", \"dependencies\": {} }\n",
    )
    .expect("oh-package");
    let mut paths = Vec::new();
    for index in 0..files {
        let next = (index + 1) % files;
        let body = format!(
            "import {{ v{next} }} from './unit_{next}';\nexport const v{index}: number = \
             {index};\nexport function f{index}(): number {{ return v{next} + v{index}; }}\n"
        );
        let path = ets.join(format!("unit_{index}.ets"));
        std::fs::write(&path, body).expect("source file");
        paths.push(path);
    }
    paths
}

/// A real `CheckSession` run over the six-file cycle leaves exactly one cache
/// entry per target (the signature of one parse per target), releases every
/// group, and replaying the check half on the snapshot the session hands out
/// executes no parse at all.
#[test]
fn a_check_session_leaves_one_entry_per_target_and_replays_as_hits() {
    let root = tempfile::tempdir().expect("project tempdir");
    let paths = write_cycle_project(root.path(), 6);
    let project = Arc::new(
        ProjectModel::discover_with_error(root.path()).expect("the fixture is discoverable"),
    );
    let mut session = CheckSession::with_model(
        project,
        Arc::new(SdkModel::empty()),
        CheckProfile::SyntaxOnly,
        LoadBudget::default(),
    )
    .with_parallelism(1);
    let report = session.run();

    let targets = report.targets();
    let groups = session.schedule().len();
    let snapshot = session.snapshot();
    assert_eq!(report.checked(), targets, "every target was checked");
    assert_eq!(
        snapshot.parse_cache().len(),
        targets,
        "the run leaves exactly one entry per target"
    );
    for path in &paths {
        assert!(
            snapshot.parse_cache().holds_path(path),
            "the run parsed {path:?}"
        );
    }
    assert_eq!(
        session.released_groups(),
        groups,
        "every group was released"
    );

    // The replay: on the snapshot the session hands out, every target's check
    // is a parse hit.
    let before = stat(&snapshot, QueryKind::Parse);
    let mut checked = 0usize;
    for path in &paths {
        let Some(file) = snapshot.file_id_for_path(path) else {
            continue;
        };
        let _ = check_diagnostics(&snapshot, file, CheckProfile::SyntaxOnly);
        checked += 1;
    }
    let now = stat(&snapshot, QueryKind::Parse);
    assert_eq!(checked, targets);
    assert_eq!(
        delta(before, now),
        QueryStat::new(0, targets as usize),
        "the replay of the check half is all hits"
    );
}

/// The same path and the same bytes parsed under ArkTS 1.1 and under the
/// explicit static ETS grammar are two parse identities. A source-root config
/// move selects the static mode; the parse cache must not serve the ArkTS
/// parse for it, and the answer itself changes (the page's component trailing
/// block becomes an ordinary static trailing block).
#[test]
fn identical_text_in_arkts_and_static_ets_has_distinct_parse_identities() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT);
    let mut host = host_with(project(), io);
    host.open_document(Document::from_path(
        uri(PAGE),
        Path::new(PAGE),
        1,
        PAGE_TEXT,
    ));
    let before = host.snapshot();
    let root = before
        .source_root_for_path(Path::new(PAGE))
        .expect("the page has a source root");
    let file_id = before.file_id(&uri(PAGE)).expect("the page is interned");
    let arkts = before
        .parse_id(file_id)
        .expect("the page parses under ArkTS");
    assert_eq!(arkts.key.config, ParseConfig::arkts());
    assert!(arkts.output.errors.is_empty(), "{:?}", arkts.output.errors);
    assert_eq!(
        stat(&before, QueryKind::Parse),
        QueryStat::new(1, 0),
        "the ArkTS parse is one execution on one key"
    );

    host.set_source_root_config(root, SourceRootConfig::ets_static());
    let after = host.snapshot();
    assert_eq!(
        after.input_revision(Path::new(PAGE)),
        before.input_revision(Path::new(PAGE)),
        "the configuration move leaves the published text revision alone"
    );
    assert_eq!(
        after.file_revision(file_id),
        before.file_revision(file_id),
        "and leaves the open document's revision alone"
    );
    let static_ets = after
        .parse_id(file_id)
        .expect("the same page parses under static ETS");
    assert_eq!(static_ets.key.config, ParseConfig::ets_static());
    assert_eq!(
        &*static_ets.text, &*arkts.text,
        "the text bytes are identical"
    );
    assert_ne!(
        arkts.key, static_ets.key,
        "identical text in two modes is two cache identities"
    );
    assert_eq!(
        stat(&after, QueryKind::Parse),
        QueryStat::new(1, 0),
        "the moved configuration parses again instead of hitting the ArkTS entry"
    );
    assert!(
        arkts
            .output
            .green
            .contains_node(SyntaxKind::EtsComponentExpression),
        "fixture sanity: ArkTS 1.1 reads the trailing block as a component"
    );
    assert!(
        !static_ets
            .output
            .green
            .contains_node(SyntaxKind::EtsComponentExpression)
            && static_ets
                .output
                .green
                .contains_node(SyntaxKind::EtsTrailingBlockExpression),
        "the static mode's parser is the one that answered, not the ArkTS one"
    );
    let repeated = after
        .parse_id(file_id)
        .expect("the static parse is now the resident entry");
    assert!(Arc::ptr_eq(&repeated, &static_ets));
    assert_eq!(
        stat(&after, QueryKind::Parse),
        QueryStat::new(1, 1),
        "the static key then hits its own entry"
    );
}
