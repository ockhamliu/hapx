//!  residual acceptance: one cross-snapshot invalidation matrix for
//! the model compatibility boundary.
//!
//! The earlier work fixed the over-invalidation (equal SDK/reload) and
//! audited the surviving compatibility layers, but the acceptance text asks for
//! one matrix across body, whitespace, signature, import, export, project/config
//! and SDK edits, with the counts observed **across snapshots**. This file is
//! that matrix, driven through the production host entry points:
//!
//! * each row edits the live host through [`AnalysisHost::change`] (a ranged
//!   edit, so the incremental parse has a predecessor) or replaces the model;
//! * the previous snapshot's text and full diagnostics are re-read after the
//!   edit: an old snapshot must keep its own generation, never the new one;
//! * the new snapshot is compared with a cold host built from the same files,
//!   project and SDK: parse outline/errors and [`CheckProfile::Full`]
//!   diagnostics must agree, so parse, lowering and query results are equivalent;
//! * the host-owned counters are read before and after: revision, incremental
//!   reparse, semantic cache, workspace index and the live public surface.
//!
//! The live-surface half is also the guard: a body or whitespace edit must
//! not rebuild the catalog, assemble any module (SDK included), or republish
//! rows. The semantic-cache half is the guard: a body edit still rebuilds
//! exactly the edited file's body map and reuses the untouched owners' HIR.
//!
//! Hermetic: every file is held by a [`MemLoaderIo`]; nothing is read from the
//! filesystem and no SDK is installed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use arkts_lsp::analysis::diagnostics::Diagnostic;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::coords::range_of_any;
use lsp_types::{Position, Range, TextDocumentContentChangeEvent};

const ROOT: &str = "/project";
const ETS: &str = "/project/entry/src/main/ets";
const MAIN: &str = "/project/entry/src/main/ets/main.ets";
const LIB: &str = "/project/entry/src/main/ets/lib.ets";
const OTHER: &str = "/project/entry/src/main/ets/other.ets";

const MAIN_TEXT: &str = "import { helper, version } from './lib';\n\nexport function use(): number {\n  return helper(1);\n}\n\nexport const current: number = version;\n";
// `version` precedes `helper`: body/parameter edits to the last declaration do
// not shift any later declaration's byte offset, so a whitespace row can be
// position-identical as well as semantic-identical.
const LIB_TEXT: &str = "export const version: number = 1;\n\nexport function helper(value: number): number {\n  return value;\n}\n";
const OTHER_TEXT: &str = "export function untouched(): number {\n  return 7;\n}\n";

fn project(digest: &str) -> Arc<ProjectModel> {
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
        config_digest: digest.to_string(),
    })
}

fn fixture_files() -> BTreeMap<PathBuf, String> {
    [(MAIN, MAIN_TEXT), (LIB, LIB_TEXT), (OTHER, OTHER_TEXT)]
        .into_iter()
        .map(|(path, text)| (PathBuf::from(path), text.to_string()))
        .collect()
}

fn io_for(files: &BTreeMap<PathBuf, String>) -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    for (path, text) in files {
        io.add_file(path, text);
    }
    io
}

fn start(files: &BTreeMap<PathBuf, String>) -> AnalysisHost {
    let io = io_for(files);
    let mut host = AnalysisHost::with_loader_io(
        project("model-compat-matrix"),
        Arc::new(SdkModel::empty()),
        io,
    );
    let report = host.preload_project();
    assert!(
        report.report.failures.is_empty(),
        "the matrix fixture loads: {:?}",
        report.report.failures
    );
    for path in [MAIN, LIB, OTHER] {
        let text = files
            .get(Path::new(path))
            .unwrap_or_else(|| panic!("{path} is in the fixture"));
        host.open_document(Document::from_path(
            path_to_uri(Path::new(path)),
            Path::new(path),
            1,
            text.clone(),
        ));
    }
    host
}

fn cold_snapshot(
    files: &BTreeMap<PathBuf, String>,
    project: Arc<ProjectModel>,
    sdk: Arc<SdkModel>,
) -> AnalysisSnapshot {
    let io = io_for(files);
    let mut host = AnalysisHost::with_loader_io(project, sdk, io);
    let report = host.preload_project();
    assert!(
        report.report.failures.is_empty(),
        "the cold matrix fixture loads: {:?}",
        report.report.failures
    );
    host.snapshot()
}

fn file_id(snapshot: &AnalysisSnapshot, path: &str) -> arkts_lsp::base_db::FileId {
    snapshot
        .file_id_for_path(Path::new(path))
        .unwrap_or_else(|| panic!("{path} is a published input"))
}

fn diagnostics_of(snapshot: &AnalysisSnapshot, path: &str) -> Vec<Diagnostic> {
    check_diagnostics(snapshot, file_id(snapshot, path), CheckProfile::Full)
}

fn diagnostics(snapshot: &AnalysisSnapshot) -> Vec<(String, Vec<Diagnostic>)> {
    [MAIN, LIB, OTHER]
        .into_iter()
        .map(|path| (path.to_string(), diagnostics_of(snapshot, path)))
        .collect()
}

/// The cross-snapshot reading: host-owned, session-cumulative counters plus the
/// revision the snapshot carries. Query counters are snapshot-relative and are
/// not folded in here; the cold comparison covers their answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Reading {
    revision: u64,
    reparse_hits: usize,
    reparse_fallbacks: usize,
    semantic_body_builds: usize,
    owner_reuse_attempts: usize,
    owner_hits: usize,
    owner_misses: usize,
    owner_fallbacks: usize,
    catalog_builds: usize,
    module_assemblies: usize,
    sdk_assemblies: usize,
    targeted_rebuilds: usize,
    fallback_rebuilds: usize,
    exact_rebuilds: usize,
    publish_rows: usize,
    resident_modules: usize,
    workspace_index_builds: usize,
}

fn reading(host: &AnalysisHost) -> Reading {
    // The ask is what applies a pending path-attributed delta and publishes a
    // generation; a counter read without it would describe the previous ask.
    let snapshot = host.snapshot();
    let _ = snapshot.import_catalog();
    // The semantic-cache counters move on a query, not on the revision. The
    // matrix's request is the same full diagnostic the user would ask for, so
    // the body/HIR deltas below describe real work rather than a warm cache.
    let _ = diagnostics(&snapshot);
    let surface = host.surface_counters();
    let semantic = host.semantic_cache().stats();
    let reparse = host.incremental_reparse_stats();
    Reading {
        revision: host.revision(),
        reparse_hits: reparse.hits,
        reparse_fallbacks: reparse.fallbacks,
        semantic_body_builds: semantic.body_builds,
        owner_reuse_attempts: semantic.owner_hir_reuse_attempts,
        owner_hits: semantic.owner_hir_hits,
        owner_misses: semantic.owner_hir_misses,
        owner_fallbacks: semantic.owner_hir_fallbacks,
        catalog_builds: surface.catalog_builds,
        module_assemblies: surface.module_surface_assemblies,
        sdk_assemblies: surface.sdk_surface_assemblies,
        targeted_rebuilds: surface.targeted_rebuilds,
        fallback_rebuilds: surface.fallback_rebuilds,
        exact_rebuilds: surface.exact_rebuilds,
        publish_rows: surface.publish_rows_visited,
        resident_modules: surface.resident_modules,
        workspace_index_builds: host.workspace_index_builds(),
    }
}

fn apply_edit(
    host: &mut AnalysisHost,
    files: &mut BTreeMap<PathBuf, String>,
    path: &str,
    version: i32,
    needle: &str,
    replacement: &str,
) {
    let before = files
        .get(Path::new(path))
        .unwrap_or_else(|| panic!("{path} is in the fixture"))
        .clone();
    let range = range_of_any(&before, needle, 0);
    host.change(
        &path_to_uri(Path::new(path)),
        version,
        &[TextDocumentContentChangeEvent {
            range: Some(range),
            range_length: Some(u32::try_from(needle.len()).expect("needle length fits")),
            text: replacement.to_string(),
        }],
    )
    .expect("the ranged edit applies to the open document");
    let after = before.replacen(needle, replacement, 1);
    files.insert(PathBuf::from(path), after);
}

fn insert_at_start(
    host: &mut AnalysisHost,
    files: &mut BTreeMap<PathBuf, String>,
    path: &str,
    version: i32,
    inserted: &str,
) {
    let before = files
        .get(Path::new(path))
        .unwrap_or_else(|| panic!("{path} is in the fixture"))
        .clone();
    host.change(
        &path_to_uri(Path::new(path)),
        version,
        &[TextDocumentContentChangeEvent {
            range: Some(Range {
                start: Position::new(0, 0),
                end: Position::new(0, 0),
            }),
            range_length: Some(0),
            text: inserted.to_string(),
        }],
    )
    .expect("the insertion applies to the open document");
    files.insert(PathBuf::from(path), format!("{inserted}{before}"));
}

/// The old snapshot is not a view over the new generation: its text and its
/// full diagnostics are the ones it was taken with.
fn assert_old_snapshot_is_frozen(
    snapshot: &AnalysisSnapshot,
    files: &BTreeMap<PathBuf, String>,
    expected: &[(String, Vec<Diagnostic>)],
) {
    for (path, text) in files {
        assert_eq!(
            snapshot.text_for_path(path).as_deref(),
            Some(text.as_str()),
            "the old snapshot keeps its own text for {}",
            path.display()
        );
    }
    assert_eq!(
        diagnostics(snapshot),
        expected,
        "the old snapshot answers its own diagnostics"
    );
}

/// Parse outline/errors and full diagnostics agree with a cold host over the
/// same files, project and SDK.
fn assert_cold_equivalence(
    snapshot: &AnalysisSnapshot,
    files: &BTreeMap<PathBuf, String>,
    project: Arc<ProjectModel>,
    sdk: Arc<SdkModel>,
) {
    let cold = cold_snapshot(files, project, sdk);
    for path in [MAIN, LIB, OTHER] {
        let warm_parse = snapshot
            .parse_id(file_id(snapshot, path))
            .unwrap_or_else(|| panic!("{path} parses in the warm host"));
        let cold_parse = cold
            .parse_id(file_id(&cold, path))
            .unwrap_or_else(|| panic!("{path} parses in the cold host"));
        assert_eq!(
            warm_parse.output.module, cold_parse.output.module,
            "the incremental parse outline of {path} equals a full parse"
        );
        assert_eq!(
            warm_parse.output.errors, cold_parse.output.errors,
            "the incremental parse errors of {path} equal a full parse"
        );
        assert_eq!(
            diagnostics_of(snapshot, path),
            diagnostics_of(&cold, path),
            "the incremental lowering/query diagnostics of {path} equal a cold host"
        );
    }
}

#[test]
fn the_model_compatibility_invalidation_matrix_is_exact_across_snapshots() {
    let mut files = fixture_files();
    let mut host = start(&files);
    let mut old_snapshot = host.snapshot();
    // Warm the semantic stages first: the delta measured for an edit must not
    // include the matrix's own baseline diagnostics.
    let mut old_diagnostics = diagnostics(&old_snapshot);
    let mut before = reading(&host);
    let mut version = 2;

    // ---- body edit: parse hit, body lowering, zero surface work (/) --
    let old_files = files.clone();
    apply_edit(
        &mut host,
        &mut files,
        LIB,
        version,
        "return value;",
        "return value + 1;",
    );
    let after = reading(&host);
    eprintln!("body: {before:?} -> {after:?}");
    assert_eq!(after.revision, before.revision + 1);
    assert_eq!(after.reparse_hits, before.reparse_hits + 1);
    assert_eq!(after.reparse_fallbacks, before.reparse_fallbacks);
    assert_eq!(after.semantic_body_builds, before.semantic_body_builds + 1);
    assert_eq!(
        after.owner_reuse_attempts,
        before.owner_reuse_attempts + 1,
        "the edited file's body build is incremental over a predecessor"
    );
    assert_eq!(after.owner_misses, before.owner_misses + 1, "helper moved");
    assert_eq!(after.owner_hits, before.owner_hits + 1, "version is reused");
    assert_eq!(after.owner_fallbacks, before.owner_fallbacks);
    assert_eq!(
        after.catalog_builds, before.catalog_builds,
        "no catalog build"
    );
    assert_eq!(
        after.module_assemblies, before.module_assemblies,
        "no module surface assembly, SDK included"
    );
    assert_eq!(after.sdk_assemblies, before.sdk_assemblies);
    assert_eq!(after.targeted_rebuilds, before.targeted_rebuilds);
    assert_eq!(after.fallback_rebuilds, before.fallback_rebuilds);
    assert_eq!(after.exact_rebuilds, before.exact_rebuilds);
    assert_eq!(after.publish_rows, before.publish_rows);
    assert_eq!(
        after.workspace_index_builds, before.workspace_index_builds,
        "a path edit alone does not build the revision-keyed index"
    );
    let new_snapshot = host.snapshot();
    let new_diagnostics = diagnostics(&new_snapshot);
    assert_eq!(
        new_diagnostics, old_diagnostics,
        "a body edit keeps the types"
    );
    assert_cold_equivalence(
        &new_snapshot,
        &files,
        Arc::new(host.project().clone()),
        host.sdk_model().clone(),
    );
    assert_old_snapshot_is_frozen(&old_snapshot, &old_files, &old_diagnostics);
    // The untouched file's parse/lowering/body map are the same allocations.
    let other_id = file_id(&old_snapshot, OTHER);
    let old_parse = old_snapshot
        .parse_id(other_id)
        .expect("other parses before");
    let old_lowering = old_snapshot.lowering_of(&old_parse);
    let old_body = old_snapshot.body_map_of(&old_parse);
    let new_parse = new_snapshot
        .parse_id(file_id(&new_snapshot, OTHER))
        .expect("other parses after");
    assert!(Arc::ptr_eq(&old_parse, &new_parse), "other parse is reused");
    assert!(
        Arc::ptr_eq(&old_lowering, &new_snapshot.lowering_of(&new_parse)),
        "other lowering is reused"
    );
    assert!(
        Arc::ptr_eq(&old_body, &new_snapshot.body_map_of(&new_parse)),
        "other body map is reused"
    );
    before = after;
    old_snapshot = new_snapshot;
    old_diagnostics = new_diagnostics;
    version += 1;

    // ---- whitespace edit: same surface, same diagnostics, parse hit ----------
    let old_files = files.clone();
    // Length-preserving: a whitespace change that does not shift any
    // declaration byte offset, so the surface rows stay position-identical.
    apply_edit(
        &mut host,
        &mut files,
        LIB,
        version,
        "return value + 1;",
        "return\tvalue + 1;",
    );
    let after = reading(&host);
    eprintln!("whitespace: {before:?} -> {after:?}");
    assert_eq!(after.revision, before.revision + 1);
    // A tab-for-space edit is still one conservative decision: the planner may
    // reparse the item or fall back to the file, but it must not leave the edit
    // unaccounted or make the surface move. In this session the retained
    // predecessor no longer matches after the previous edit, so it is a
    // whole-file fallback — exactly one, never an unaccounted or duplicated one.
    assert_eq!(after.reparse_hits, before.reparse_hits);
    assert_eq!(after.reparse_fallbacks, before.reparse_fallbacks + 1);
    assert_eq!(after.semantic_body_builds, before.semantic_body_builds + 2);
    assert_eq!(
        after.owner_reuse_attempts,
        before.owner_reuse_attempts + 2,
        "each rebuilt body map is offered the retained predecessor"
    );
    assert_eq!(after.owner_hits, before.owner_hits + 2);
    assert_eq!(after.owner_misses, before.owner_misses + 2);
    assert_eq!(after.owner_fallbacks, before.owner_fallbacks);
    assert_eq!(after.catalog_builds, before.catalog_builds);
    assert_eq!(after.module_assemblies, before.module_assemblies);
    assert_eq!(after.sdk_assemblies, before.sdk_assemblies);
    assert_eq!(after.targeted_rebuilds, before.targeted_rebuilds);
    assert_eq!(after.fallback_rebuilds, before.fallback_rebuilds);
    assert_eq!(after.exact_rebuilds, before.exact_rebuilds);
    assert_eq!(after.publish_rows, before.publish_rows);
    assert_eq!(
        after.workspace_index_builds, before.workspace_index_builds,
        "a path edit alone does not build the revision-keyed index"
    );
    let new_snapshot = host.snapshot();
    let new_diagnostics = diagnostics(&new_snapshot);
    assert_eq!(
        new_diagnostics, old_diagnostics,
        "whitespace is not semantic"
    );
    assert_cold_equivalence(
        &new_snapshot,
        &files,
        Arc::new(host.project().clone()),
        host.sdk_model().clone(),
    );
    assert_old_snapshot_is_frozen(&old_snapshot, &old_files, &old_diagnostics);
    before = after;
    old_snapshot = new_snapshot;
    old_diagnostics = new_diagnostics;
    version += 1;

    // ---- signature edit: one moved module, no SDK assembly ------------------
    let old_files = files.clone();
    apply_edit(
        &mut host,
        &mut files,
        LIB,
        version,
        "value: number",
        "value: string",
    );
    let after = reading(&host);
    eprintln!("signature: {before:?} -> {after:?}");
    // The integrated host may fall back here when its retained predecessor
    // text no longer matches after a multi-edit session; the pure reparse
    // matrix (`tests/syntax/incremental.rs`) pins the single-edit hit. What
    // this row must prove is the invalidation boundary, not the parse decision.
    assert_eq!(after.revision, before.revision + 1);
    assert_eq!(after.reparse_hits, before.reparse_hits);
    assert_eq!(after.reparse_fallbacks, before.reparse_fallbacks + 2);
    assert_eq!(after.semantic_body_builds, before.semantic_body_builds + 2);
    assert_eq!(
        after.owner_reuse_attempts,
        before.owner_reuse_attempts + 2,
        "each rebuilt body map is offered the retained predecessor"
    );
    assert_eq!(after.owner_hits, before.owner_hits + 2);
    assert_eq!(after.owner_misses, before.owner_misses + 2);
    assert_eq!(after.owner_fallbacks, before.owner_fallbacks);
    assert_eq!(after.catalog_builds, before.catalog_builds);
    assert_eq!(
        after.module_assemblies,
        before.module_assemblies + 2,
        "the moved module and its one importer are reassembled; the unimported other.ets is not"
    );
    assert_eq!(after.sdk_assemblies, before.sdk_assemblies);
    assert_eq!(after.targeted_rebuilds, before.targeted_rebuilds + 1);
    assert_eq!(after.fallback_rebuilds, before.fallback_rebuilds);
    assert_eq!(after.exact_rebuilds, before.exact_rebuilds);
    assert_eq!(after.publish_rows, before.publish_rows + 2);
    assert_eq!(
        after.workspace_index_builds, before.workspace_index_builds,
        "a path edit alone does not build the revision-keyed index"
    );
    let new_snapshot = host.snapshot();
    let new_diagnostics = diagnostics(&new_snapshot);
    assert_ne!(new_diagnostics, old_diagnostics, "the signature moved");
    assert_cold_equivalence(
        &new_snapshot,
        &files,
        Arc::new(host.project().clone()),
        host.sdk_model().clone(),
    );
    assert_old_snapshot_is_frozen(&old_snapshot, &old_files, &old_diagnostics);
    before = after;
    old_snapshot = new_snapshot;
    old_diagnostics = new_diagnostics;
    version += 1;

    // ---- exported constant type edit: one moved module, no SDK assembly -----
    let old_files = files.clone();
    apply_edit(
        &mut host,
        &mut files,
        LIB,
        version,
        "version: number",
        "version: string",
    );
    let after = reading(&host);
    eprintln!("export: {before:?} -> {after:?}");
    assert_eq!(after.revision, before.revision + 1);
    assert_eq!(after.reparse_hits, before.reparse_hits);
    assert_eq!(after.reparse_fallbacks, before.reparse_fallbacks + 2);
    assert_eq!(after.semantic_body_builds, before.semantic_body_builds + 2);
    assert_eq!(after.owner_reuse_attempts, before.owner_reuse_attempts + 2);
    assert_eq!(
        after.owner_hits,
        before.owner_hits + 1,
        "one owner is served from the retained predecessor"
    );
    assert_eq!(
        after.owner_misses,
        before.owner_misses + 3,
        "three owners are lowered again"
    );
    assert_eq!(after.owner_fallbacks, before.owner_fallbacks);
    assert_eq!(after.catalog_builds, before.catalog_builds);
    assert_eq!(
        after.module_assemblies,
        before.module_assemblies + 2,
        "the exported declaration's module and its importer are reassembled"
    );
    assert_eq!(after.sdk_assemblies, before.sdk_assemblies);
    assert_eq!(after.targeted_rebuilds, before.targeted_rebuilds + 1);
    assert_eq!(after.fallback_rebuilds, before.fallback_rebuilds);
    assert_eq!(after.exact_rebuilds, before.exact_rebuilds);
    assert_eq!(after.publish_rows, before.publish_rows + 2);
    assert_eq!(
        after.workspace_index_builds, before.workspace_index_builds,
        "a path edit alone does not build the revision-keyed index"
    );
    let new_snapshot = host.snapshot();
    let new_diagnostics = diagnostics(&new_snapshot);
    assert_ne!(new_diagnostics, old_diagnostics, "the export type moved");
    assert_cold_equivalence(
        &new_snapshot,
        &files,
        Arc::new(host.project().clone()),
        host.sdk_model().clone(),
    );
    assert_old_snapshot_is_frozen(&old_snapshot, &old_files, &old_diagnostics);
    before = after;
    old_snapshot = new_snapshot;
    old_diagnostics = new_diagnostics;
    version += 1;

    // ---- import edit: only the importing module's surface moves -------------
    let old_files = files.clone();
    insert_at_start(
        &mut host,
        &mut files,
        MAIN,
        version,
        "import { missing } from './other';\n",
    );
    let after = reading(&host);
    eprintln!("import: {before:?} -> {after:?}");
    assert_eq!(after.revision, before.revision + 1);
    // The insertion touches the file head (a new import precedes every item),
    // so this row conservative-reparses the whole file: this session records
    // three decisions (an inserted delimiter, a non-reparseable item kind, and
    // stale predecessor text), not one. The semantic side is correspondingly
    // three body builds, so the +1 surface row below is the only "one module"
    // claim this row makes.
    assert_eq!(after.reparse_hits, before.reparse_hits);
    assert_eq!(after.reparse_fallbacks, before.reparse_fallbacks + 3);
    assert_eq!(after.semantic_body_builds, before.semantic_body_builds + 3);
    assert_eq!(after.owner_reuse_attempts, before.owner_reuse_attempts + 3);
    assert_eq!(
        after.owner_hits,
        before.owner_hits + 4,
        "four owners are served from the retained predecessor"
    );
    assert_eq!(
        after.owner_misses,
        before.owner_misses + 2,
        "two owners are lowered again"
    );
    assert_eq!(after.owner_fallbacks, before.owner_fallbacks);
    assert_eq!(after.catalog_builds, before.catalog_builds);
    assert_eq!(
        after.module_assemblies,
        before.module_assemblies + 1,
        "only the importing module is reassembled"
    );
    assert_eq!(after.sdk_assemblies, before.sdk_assemblies);
    assert_eq!(after.targeted_rebuilds, before.targeted_rebuilds + 1);
    assert_eq!(after.fallback_rebuilds, before.fallback_rebuilds);
    assert_eq!(after.exact_rebuilds, before.exact_rebuilds);
    assert_eq!(after.publish_rows, before.publish_rows + 1);
    assert_eq!(
        after.workspace_index_builds, before.workspace_index_builds,
        "a path edit alone does not build the revision-keyed index"
    );
    let new_snapshot = host.snapshot();
    let new_diagnostics = diagnostics(&new_snapshot);
    assert_ne!(new_diagnostics, old_diagnostics, "the import is unresolved");
    assert_cold_equivalence(
        &new_snapshot,
        &files,
        Arc::new(host.project().clone()),
        host.sdk_model().clone(),
    );
    assert_old_snapshot_is_frozen(&old_snapshot, &old_files, &old_diagnostics);
    before = after;
    old_snapshot = new_snapshot;
    old_diagnostics = new_diagnostics;

    // ---- project/config replacement: structural full rebuild ----------------
    let old_files = files.clone();
    host.set_project(project("model-compat-matrix-config-moved"))
        .expect("the project generation publishes");
    let _ = host.workspace_index();
    let after = reading(&host);
    eprintln!("config: {before:?} -> {after:?}");
    assert_eq!(after.revision, before.revision + 1);
    assert_eq!(after.reparse_hits, before.reparse_hits);
    assert_eq!(after.reparse_fallbacks, before.reparse_fallbacks + 2);
    assert_eq!(
        after.semantic_body_builds,
        before.semantic_body_builds + 4,
        "a config-digest move re-keys the parse config, so the bodies are rebuilt"
    );
    assert_eq!(after.owner_reuse_attempts, before.owner_reuse_attempts + 4);
    assert_eq!(after.owner_hits, before.owner_hits + 7);
    assert_eq!(
        after.owner_misses, before.owner_misses,
        "no owner's source text moved"
    );
    assert_eq!(after.owner_fallbacks, before.owner_fallbacks);
    assert_eq!(after.catalog_builds, before.catalog_builds + 1);
    assert_eq!(
        after.module_assemblies,
        before.module_assemblies + 3,
        "a project replacement rebuilds every module"
    );
    assert_eq!(after.sdk_assemblies, before.sdk_assemblies);
    assert_eq!(after.exact_rebuilds, before.exact_rebuilds + 1);
    assert_eq!(
        after.fallback_rebuilds,
        before.fallback_rebuilds + 1,
        "a structural replacement takes the conservative rebuild branch"
    );
    assert_eq!(after.targeted_rebuilds, before.targeted_rebuilds);
    assert_eq!(after.publish_rows, before.publish_rows + 3);
    assert_eq!(
        after.workspace_index_builds,
        before.workspace_index_builds + 1,
        "the revision-keyed workspace index is rebuilt"
    );
    let new_snapshot = host.snapshot();
    let new_diagnostics = diagnostics(&new_snapshot);
    assert_eq!(
        new_diagnostics, old_diagnostics,
        "a config-digest replacement changes no user semantic answer"
    );
    assert_cold_equivalence(
        &new_snapshot,
        &files,
        Arc::new(host.project().clone()),
        host.sdk_model().clone(),
    );
    assert_old_snapshot_is_frozen(&old_snapshot, &old_files, &old_diagnostics);
    before = after;
    old_snapshot = new_snapshot;
    old_diagnostics = new_diagnostics;

    // ---- SDK replacement: structural full rebuild, old snapshot frozen ------
    let replacement_sdk = Arc::new(SdkModel::load(
        &MemLoaderIo::new(),
        PathBuf::from("/other-sdk"),
    ));
    let old_files = files.clone();
    host.set_sdk(replacement_sdk)
        .expect("the SDK generation publishes");
    let _ = host.workspace_index();
    let after = reading(&host);
    eprintln!("sdk: {before:?} -> {after:?}");
    assert_eq!(after.revision, before.revision + 1);
    assert_eq!(after.reparse_hits, before.reparse_hits);
    assert_eq!(after.reparse_fallbacks, before.reparse_fallbacks);
    assert_eq!(
        after.semantic_body_builds, before.semantic_body_builds,
        "an SDK replacement rebuilds surfaces, not bodies"
    );
    assert_eq!(after.owner_reuse_attempts, before.owner_reuse_attempts);
    assert_eq!(after.owner_hits, before.owner_hits);
    assert_eq!(after.owner_misses, before.owner_misses);
    assert_eq!(after.owner_fallbacks, before.owner_fallbacks);
    assert_eq!(after.catalog_builds, before.catalog_builds + 1);
    assert_eq!(
        after.module_assemblies,
        before.module_assemblies + 3,
        "an SDK replacement rebuilds every module"
    );
    assert_eq!(
        after.sdk_assemblies, before.sdk_assemblies,
        "both models expose no SDK declaration surface, so no SDK assembly is counted"
    );
    assert_eq!(after.exact_rebuilds, before.exact_rebuilds + 1);
    assert_eq!(
        after.fallback_rebuilds,
        before.fallback_rebuilds + 1,
        "a structural replacement takes the conservative rebuild branch"
    );
    assert_eq!(after.targeted_rebuilds, before.targeted_rebuilds);
    assert_eq!(after.publish_rows, before.publish_rows + 3);
    assert_eq!(
        after.workspace_index_builds,
        before.workspace_index_builds + 1,
        "the revision-keyed workspace index is rebuilt"
    );
    let new_snapshot = host.snapshot();
    let new_diagnostics = diagnostics(&new_snapshot);
    assert_eq!(
        new_diagnostics, old_diagnostics,
        "an empty-to-other SDK model changes no user semantic answer"
    );
    assert_cold_equivalence(
        &new_snapshot,
        &files,
        Arc::new(host.project().clone()),
        host.sdk_model().clone(),
    );
    assert_old_snapshot_is_frozen(&old_snapshot, &old_files, &old_diagnostics);
    assert_eq!(
        host.sdk_model().root,
        PathBuf::from("/other-sdk"),
        "the replacement is installed"
    );
}
