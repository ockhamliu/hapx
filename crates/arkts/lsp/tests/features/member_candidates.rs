//! the **member-spelling candidate index** of a type-body member's
//! reverse query.
//!
//! The defect: a static readonly member with two uses answered three locations
//! while the query walked the whole file table — `ModuleGraph::load` per file,
//! every import of the file resolved by `class_bindings`, every token lexed —
//! and only then filtered. The work grew with the number of *unrelated* files
//! `N`, not with the set of files that can spell the member `K`.
//!
//! These tests pin three things:
//!
//! * the **answer** never changes: the declaration plus its two uses, every
//!   table size, cold and hot, old and new snapshot;
//! * the **budget** does not grow with `N`: module loads, parses, semantic
//!   summaries, import resolutions, token lexes, bodies and inference for
//!   unrelated files stay at zero, and the candidate counters stay flat;
//! * the **fallback** is the historical exact scan, and the oracle says the
//!   two paths answer the same thing — including the rename set and the
//!   fail-closed refusal — so a missing candidate can only cost work, never an
//!   occurrence.
//!
//! The negative control runs the same measurement with the index **off**:
//! unrelated files are loaded again (the old `N + 3` shape), which is what makes
//! the budget assertion above able to fail rather than being a statement about a
//! fixture that happens to be small. The committed oracle builds the same
//! fixture twice through the public `with_member_candidate_limits` entry — one
//! default-budget snapshot and one zero-budget snapshot — and compares
//! references and rename answers over a representative matrix, so a reviewer
//! can reproduce the equivalence without editing the default budget.
//!
//! Depends on: `analysis::host`, `analysis::query`, `analysis::snapshot`,
//! `base_db::MemLoaderIo`, `features::{references, rename}`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::imports::catalog::DeclarationSite;
use arkts_lsp::analysis::member_candidates::MemberCandidateLimits;
use arkts_lsp::analysis::query::QueryKind;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{InputTransaction, MemLoaderIo, SourceRootConfig, path_key};
use arkts_lsp::features::references::{references, references_with_posting};
use arkts_lsp::features::rename::rename;
use arkts_lsp::index::persistent::SurfaceIndex;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProductModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::{LanguageMode, SyntaxFeatureSet};
use arkts_lsp::text::{Document, LanguageKind, TextRange, path_to_uri};
use arkts_lsp_test_support::coords::location_in;
use arkts_lsp_test_support::coords::offset_of;
use arkts_lsp_test_support::coords::position_of;
use arkts_lsp_test_support::snapshot::host_with;

// ---------------------------------------------------------------- fixture

const ROOT: &str = "/fixture-a/project";
const ETS: &str = "/fixture-a/project/entry/src/main/ets";
const CONSTANTS: &str = "/fixture-a/project/entry/src/main/ets/constants.ets";
const USE_A: &str = "/fixture-a/project/entry/src/main/ets/use_a.ets";
const USE_B: &str = "/fixture-a/project/entry/src/main/ets/use_b.ets";

/// The member the measured sample declares: one `static readonly` string
/// member, declared once, used twice.
const CONSTANTS_TEXT: &str = "\
export class NameConstants {
  static readonly sampleKey: string = 'social';
}
";

const USE_A_TEXT: &str = "\
import { NameConstants } from './constants';
export function first(): string {
  return NameConstants.sampleKey;
}
";

const USE_B_TEXT: &str = "\
import { NameConstants } from './constants';
export function second(): string {
  return NameConstants.sampleKey;
}
";

/// An unrelated published file: it declares its own class and never spells the
/// member. `N` of these must not be read by the member query.
fn noise_path(index: usize) -> PathBuf {
    PathBuf::from(format!("{ETS}/noise/noise_{index}.ets"))
}

fn noise_text(index: usize) -> String {
    format!(
        "export class Noise{index} {{\n  static unrelated{index}(): number {{ return {index}; }}\n}}\n"
    )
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
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "n802-member-candidates".to_string(),
    })
}

fn register(noise: usize) -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(CONSTANTS, CONSTANTS_TEXT)
        .add_file(USE_A, USE_A_TEXT)
        .add_file(USE_B, USE_B_TEXT);
    for index in 0..noise {
        io.add_file(noise_path(index), noise_text(index));
    }
    io
}

/// The preloaded table the measurements run over (`noise` unrelated published
/// files beside the declaration and its two uses), plus the host a test may
/// edit and re-snapshot.
fn table(noise: usize) -> (AnalysisHost, AnalysisSnapshot) {
    let (host, snapshot, _io) = table_with_io(noise);
    (host, snapshot)
}

/// [`table`] plus the provider: a reload test has to publish a file that did
/// not exist when the first generation was captured.
fn table_with_io(noise: usize) -> (AnalysisHost, AnalysisSnapshot, Arc<MemLoaderIo>) {
    let io = register(noise);
    let mut host = host_with(project(), Arc::clone(&io));
    let load = host.preload_project();
    assert!(
        !load.report.truncated && load.report.failures.is_empty(),
        "the hermetic table must preload whole: {:?}",
        load.report.failures
    );
    assert!(host.project_inputs_complete());
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.known_paths().len(),
        noise + 3,
        "the table holds the declaration, its two uses and every noise file"
    );
    (host, snapshot, io)
}

fn constants_uri() -> String {
    path_to_uri(Path::new(CONSTANTS))
}

fn use_a_uri() -> String {
    path_to_uri(Path::new(USE_A))
}

fn use_b_uri() -> String {
    path_to_uri(Path::new(USE_B))
}

fn declaration_position() -> lsp_types::Position {
    position_of(CONSTANTS_TEXT, "sampleKey", 0)
}

fn expected_locations() -> Vec<lsp_types::Location> {
    vec![
        location_in(&constants_uri(), CONSTANTS_TEXT, "sampleKey", 0),
        location_in(&use_a_uri(), USE_A_TEXT, "sampleKey", 0),
        location_in(&use_b_uri(), USE_B_TEXT, "sampleKey", 0),
    ]
}

// ---------------------------------------------------------------- counters

/// The work one member-reference query paid: the query counters the older
/// suites already read, plus the candidate-index counters that belong to the
/// query (never the first preparation's).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Work {
    module_loads: usize,
    module_load_requests: usize,
    module_graph_cache_hits: usize,
    parses: usize,
    semantic: usize,
    module_imports: usize,
    bodies: usize,
    inference: usize,
    lookups: usize,
    candidate_entries: usize,
    paths_materialized: usize,
    query_text_bytes: usize,
    query_lex_files: usize,
    query_lex_bytes: usize,
    class_binding_files: usize,
    class_binding_resolves: usize,
    disabled_lookups: usize,
    cache_misses: usize,
    conservative_fallbacks: usize,
    budget_fallbacks: usize,
}

/// The preparation/maintenance side of one measurement, reported separately:
/// first preparation must never be hidden inside the query budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Maintenance {
    first_preparations: usize,
    incremental_maintenances: usize,
    files_inspected: usize,
    files_relexed: usize,
    files_removed: usize,
    resident_bytes: usize,
}

fn executions(snapshot: &AnalysisSnapshot, kind: QueryKind) -> usize {
    snapshot.query_counters().snapshot_of(kind).executions
}

fn work(snapshot: &AnalysisSnapshot) -> (Work, Maintenance) {
    let stats = snapshot.member_candidate_stats();
    (
        Work {
            module_loads: executions(snapshot, QueryKind::ModuleGraphLoad),
            module_graph_cache_hits: snapshot.query_counters().module_graph_cache_hits(),
            module_load_requests: {
                let counters = snapshot.query_counters();
                let stat = counters.snapshot_of(QueryKind::ModuleGraphLoad);
                stat.executions + counters.module_graph_cache_hits()
            },
            parses: executions(snapshot, QueryKind::Parse),
            semantic: executions(snapshot, QueryKind::SemanticSummary),
            module_imports: executions(snapshot, QueryKind::ModuleImports),
            bodies: executions(snapshot, QueryKind::Body),
            inference: executions(snapshot, QueryKind::Inference),
            lookups: stats.lookups,
            candidate_entries: stats.candidate_entries_visited,
            paths_materialized: stats.paths_materialized,
            query_text_bytes: stats.query_text_bytes,
            query_lex_files: stats.query_lex_files,
            query_lex_bytes: stats.query_lex_bytes,
            class_binding_files: stats.class_binding_files,
            class_binding_resolves: stats.class_binding_resolves,
            disabled_lookups: stats.disabled_lookups,
            cache_misses: stats.cache_misses,
            conservative_fallbacks: stats.conservative_fallbacks,
            budget_fallbacks: stats.budget_fallbacks,
        },
        Maintenance {
            first_preparations: stats.first_preparations,
            incremental_maintenances: stats.incremental_maintenances,
            files_inspected: stats.maintenance_files_inspected,
            files_relexed: stats.maintenance_files_relexed,
            files_removed: stats.maintenance_files_removed,
            resident_bytes: stats.resident_bytes,
        },
    )
}

fn work_delta(before: Work, after: Work) -> Work {
    Work {
        module_loads: after.module_loads - before.module_loads,
        module_load_requests: after.module_load_requests - before.module_load_requests,
        module_graph_cache_hits: after.module_graph_cache_hits - before.module_graph_cache_hits,
        parses: after.parses - before.parses,
        semantic: after.semantic - before.semantic,
        module_imports: after.module_imports - before.module_imports,
        bodies: after.bodies - before.bodies,
        inference: after.inference - before.inference,
        lookups: after.lookups - before.lookups,
        candidate_entries: after.candidate_entries - before.candidate_entries,
        paths_materialized: after.paths_materialized - before.paths_materialized,
        query_text_bytes: after.query_text_bytes - before.query_text_bytes,
        query_lex_files: after.query_lex_files - before.query_lex_files,
        query_lex_bytes: after.query_lex_bytes - before.query_lex_bytes,
        class_binding_files: after.class_binding_files - before.class_binding_files,
        class_binding_resolves: after.class_binding_resolves - before.class_binding_resolves,
        disabled_lookups: after.disabled_lookups - before.disabled_lookups,
        cache_misses: after.cache_misses - before.cache_misses,
        conservative_fallbacks: after.conservative_fallbacks - before.conservative_fallbacks,
        budget_fallbacks: after.budget_fallbacks - before.budget_fallbacks,
    }
}

fn maintenance_delta(before: Maintenance, after: Maintenance) -> Maintenance {
    Maintenance {
        first_preparations: after.first_preparations - before.first_preparations,
        incremental_maintenances: after.incremental_maintenances - before.incremental_maintenances,
        files_inspected: after.files_inspected - before.files_inspected,
        files_relexed: after.files_relexed - before.files_relexed,
        files_removed: after.files_removed - before.files_removed,
        resident_bytes: after.resident_bytes,
    }
}

/// Run `textDocument/references` for the member's declaration and return the
/// answer with the work the query added.
fn measure(snapshot: &AnalysisSnapshot) -> (Vec<lsp_types::Location>, Work, Maintenance) {
    let (before, before_maintenance) = work(snapshot);
    let locations = references(snapshot, &constants_uri(), declaration_position(), true);
    let (after, after_maintenance) = work(snapshot);
    (
        locations,
        work_delta(before, after),
        maintenance_delta(before_maintenance, after_maintenance),
    )
}

// ---------------------------------------------------------------- success

/// The minimal fixture the contract names: a static readonly member declared
/// once and used twice answers **exactly** the three locations, from the
/// declaration and from either use.
#[test]
fn a_static_readonly_member_answers_its_three_locations() {
    let (_host, snapshot) = table(0);
    assert_eq!(
        references(&snapshot, &constants_uri(), declaration_position(), true),
        expected_locations(),
        "the declaration and its two uses are the complete answer"
    );
    // The same set from a use site: the member's identity is read on both
    // sides of the request.
    let use_position = position_of(USE_A_TEXT, "sampleKey", 0);
    assert_eq!(
        references(&snapshot, &use_a_uri(), use_position, true),
        expected_locations(),
        "a use-site request answers the same member"
    );
    // `includeDeclaration = false` is the two uses, in document order.
    assert_eq!(
        references(&snapshot, &constants_uri(), declaration_position(), false),
        expected_locations()[1..].to_vec(),
        "the declaration role is only dropped when the client asked for it"
    );
}

/// The N-growth gate's one measurement: the cold and hot query work of a table
/// with `noise` unrelated files, with every per-query budget and the split-out
/// preparation line asserted.
fn measure_flat(noise: usize) -> (Work, Work, Maintenance, Maintenance) {
    let (_host, snapshot) = table(noise);
    let (cold_locations, cold, cold_maintenance) = measure(&snapshot);
    let (hot_locations, hot, hot_maintenance) = measure(&snapshot);
    assert_eq!(
        cold_locations,
        expected_locations(),
        "N = {noise}: cold answer"
    );
    assert_eq!(
        hot_locations,
        expected_locations(),
        "N = {noise}: hot answer"
    );
    // The query budget is the candidate set's: one load for the declaring
    // file and one per candidate use file, whatever the table holds.
    assert_eq!(
        cold.module_loads, 3,
        "N = {noise}: the query loads the declaration and the two candidate \
         files only (got {cold:?})"
    );
    assert_eq!(
        cold.parses, 3,
        "N = {noise}: only the three modules the candidate query loads are \
         parsed; the preload's cache covers the rest"
    );
    assert_eq!(
        cold.semantic, 3,
        "N = {noise}: only the candidate modules' summaries are built"
    );
    assert_eq!(hot.parses, 0, "N = {noise}: a hot query parses nothing");
    assert_eq!(
        hot.semantic, 0,
        "N = {noise}: a hot query builds no summary"
    );
    assert_eq!(cold.module_imports, 0, "N = {noise}: no import-only scan");
    assert_eq!(cold.bodies, 0, "N = {noise}: no body lowering");
    assert_eq!(cold.inference, 0, "N = {noise}: no inference");
    // Candidate counters are the candidate set's, not the table's.
    assert_eq!(cold.candidate_entries, 3, "N = {noise}: posting size");
    assert_eq!(cold.paths_materialized, 3, "N = {noise}: candidate files");
    assert_eq!(
        cold.query_text_bytes,
        USE_A_TEXT.len() + USE_B_TEXT.len(),
        "N = {noise}: only the candidate files' text is read by the scan"
    );
    assert_eq!(
        cold.query_lex_files, 3,
        "N = {noise}: the declaring file and the two candidate files are lexed"
    );
    assert_eq!(
        cold.class_binding_files, 3,
        "N = {noise}: import bindings are read for the declaring file and the \
         two candidate files, not for the table"
    );
    // First preparation is its own, separately reported line.
    assert_eq!(
        cold_maintenance.first_preparations, 1,
        "N = {noise}: one first preparation"
    );
    assert_eq!(
        cold_maintenance.files_relexed,
        noise + 3,
        "N = {noise}: the preparation lexes the whole table once"
    );
    assert_eq!(cold.lookups, 1, "N = {noise}: one index lookup");
    // The hot query reuses the generation: no maintenance, same query cost.
    assert_eq!(
        hot_maintenance.first_preparations, 0,
        "N = {noise}: hot preparation"
    );
    assert_eq!(
        hot_maintenance.incremental_maintenances, 0,
        "N = {noise}: hot maintenance"
    );
    assert_eq!(hot_maintenance.files_relexed, 0, "N = {noise}: hot re-lex");
    assert_eq!(
        hot.module_load_requests, 1,
        "N = {noise}: the exact reference cache leaves only the anchor load"
    );
    assert_eq!(
        hot.module_loads, 0,
        "N = {noise}: a hot query rebuilds no module shell"
    );
    assert_eq!(
        hot.query_text_bytes, 0,
        "N = {noise}: a hot query reads no candidate text"
    );
    assert_eq!(
        hot.query_lex_files, 0,
        "N = {noise}: the parse-owned token cache answers the hot query without lexing"
    );
    assert_eq!(
        hot.query_lex_bytes, 0,
        "N = {noise}: a hot query reads and lexes no candidate bytes"
    );
    (cold, hot, cold_maintenance, hot_maintenance)
}

/// The N-growth gate: with the candidate index in place, an unrelated published
/// file costs **no** module load, parse, semantic summary, import resolution,
/// token lex, body or inference — cold (first query of a snapshot) and hot
/// (the same identity and snapshot answered by the exact reference cache). The
/// first preparation is reported under its own counter and is *not* query work.
#[test]
fn unrelated_files_do_not_grow_the_member_query_budget() {
    let sizes = [0usize, 32, 128, 512, 1024];
    let measured: Vec<_> = sizes.iter().map(|noise| measure_flat(*noise)).collect();
    let baseline_cold = measured[0].0;
    let baseline_hot = measured[0].1;
    for (index, (cold, hot, _, _)) in measured.iter().enumerate() {
        assert_eq!(
            *cold, baseline_cold,
            "N = {}: the cold query budget must not move with the table",
            sizes[index]
        );
        assert_eq!(
            *hot, baseline_hot,
            "N = {}: the hot query budget must not move with the table",
            sizes[index]
        );
    }
}

/// The contract's larger growth sizes (4k and 10k) are cheap enough to be
/// measured, but not cheap enough to put on every `cargo test` run of a
/// ten-core shared machine (a whole-table preload per size). They run when
/// `ARKTS_LSP_MEMBER_CANDIDATES_SCALE` is set; the default run stops at 1k.
/// This is a scale gate, not a disabled test: the assertions are the same
/// `measure_flat` gate.
#[test]
fn the_scale_sizes_keep_the_same_query_budget() {
    if std::env::var_os("ARKTS_LSP_MEMBER_CANDIDATES_SCALE").is_none() {
        return;
    }
    for noise in [4096usize, 10240] {
        let (cold, hot, _, _) = measure_flat(noise);
        let (baseline_cold, baseline_hot, _, _) = measure_flat(0);
        assert_eq!(cold, baseline_cold, "N = {noise}: cold query budget");
        assert_eq!(hot, baseline_hot, "N = {noise}: hot query budget");
    }
}

/// A **new snapshot** after an unrelated edit: the index maintains itself from
/// the changed file alone (one re-lex), the request keeps its candidate budget,
/// and the old snapshot keeps its answer.
#[test]
fn an_unrelated_edit_relexes_one_file_and_keeps_the_request_budget() {
    let (mut host, first) = table(64);
    let (cold_locations, cold, _cold_maintenance) = measure(&first);
    assert_eq!(cold_locations, expected_locations());
    let baseline = cold;

    // Edit one unrelated published file through the overlay and capture a new
    // snapshot: only that file's text allocation moved.
    let edited = "export class Noise0 {\n  static unrelated0(): number { return 0; }\n  extra(): void {}\n}\n";
    host.open(Document::from_path(
        path_to_uri(&noise_path(0)),
        &noise_path(0),
        2,
        edited,
    ));
    let second = host.snapshot();

    let (locations, after, after_maintenance) = measure(&second);
    assert_eq!(
        locations,
        expected_locations(),
        "the new snapshot answers the same member set"
    );
    assert_eq!(
        after.module_loads, 0,
        "the unrelated edit rebuilds no module shell"
    );
    assert_eq!(
        after.module_graph_cache_hits, 3,
        "all three module requests are answered by retained cross-request shells"
    );
    assert_eq!(
        after.module_load_requests, baseline.module_load_requests,
        "the unrelated edit does not enlarge the query's module-load request surface"
    );
    assert_eq!(
        after.query_text_bytes, baseline.query_text_bytes,
        "the unrelated edit does not enlarge the scanned text"
    );
    assert_eq!(
        after.query_lex_files, 0,
        "the new snapshot reuses parse-owned tokens for all candidate files"
    );
    assert_eq!(
        after.query_lex_bytes, 0,
        "the new snapshot lexes no candidate text"
    );
    assert_eq!(
        after.paths_materialized, baseline.paths_materialized,
        "the unrelated edit does not enlarge the candidate set"
    );
    assert_eq!(
        after_maintenance.incremental_maintenances, 1,
        "one maintenance pass for the new snapshot"
    );
    assert_eq!(
        after_maintenance.files_relexed, 1,
        "only the edited file is re-lexed; the other 66 files keep their entries"
    );
    assert_eq!(
        after_maintenance.files_inspected, 1,
        "the host's path delta inspects only the changed file"
    );

    // The old snapshot still answers its own generation.
    let (old_locations, old_work, _old_maintenance) = measure(&first);
    assert_eq!(old_locations, expected_locations());
    assert_eq!(
        old_work.module_load_requests, baseline.module_load_requests,
        "the old snapshot is stable after the edit"
    );
    assert_eq!(
        old_work.module_loads, 0,
        "the old snapshot keeps its module shells after another view is added"
    );
}

/// A member **rename with a forward shift** in the declaring file, then in the
/// use files: the candidate index follows the changed text generation, and the
/// old snapshot keeps answering its own generation.
#[test]
fn a_member_rename_edit_moves_the_candidates_and_keeps_the_old_answer() {
    let (mut host, first) = table(4);
    assert_eq!(
        references(&first, &constants_uri(), declaration_position(), true),
        expected_locations(),
        "the pre-edit generation answers the old spelling"
    );

    // The declaring file gains a header (every later member shifts) and the
    // member is renamed. The uses still spell the old name and must not join
    // the new symbol.
    const SHIFTED: &str = "\n\n// a forward shift\n\n\
export class NameConstants {\n  static readonly renamedSocial: string = 'social';\n  static readonly retired: string = 'retired';\n}\n";
    host.open(Document::from_path(
        constants_uri(),
        Path::new(CONSTANTS),
        2,
        SHIFTED,
    ));
    let second = host.snapshot();
    let (locations, work, maintenance) = measure_named(&second, SHIFTED, "renamedSocial");
    assert_eq!(
        locations,
        vec![location_in(&constants_uri(), SHIFTED, "renamedSocial", 0)],
        "only the shifted declaration exists under the new spelling; the old \
         uses are another name and are not occurrences"
    );
    assert_eq!(maintenance.incremental_maintenances, 1);
    assert_eq!(
        maintenance.files_relexed, 1,
        "only the declaring file changed"
    );
    assert_eq!(
        work.module_loads, 1,
        "the answer loads the declaring file only: no use file spells the new name"
    );

    // The use files follow the rename: the new snapshot answers declaration +
    // both uses, and only the edited files were re-lexed.
    const RENAMED_USE_A: &str = "\
import { NameConstants } from './constants';
export function first(): string {
  return NameConstants.renamedSocial;
}
";
    const RENAMED_USE_B: &str = "\
import { NameConstants } from './constants';
export function second(): string {
  return NameConstants.renamedSocial;
}
";
    host.open(Document::from_path(
        use_a_uri(),
        Path::new(USE_A),
        2,
        RENAMED_USE_A,
    ));
    host.open(Document::from_path(
        use_b_uri(),
        Path::new(USE_B),
        2,
        RENAMED_USE_B,
    ));
    let third = host.snapshot();
    let expected = vec![
        location_in(&constants_uri(), SHIFTED, "renamedSocial", 0),
        location_in(&use_a_uri(), RENAMED_USE_A, "renamedSocial", 0),
        location_in(&use_b_uri(), RENAMED_USE_B, "renamedSocial", 0),
    ];
    let (locations, _work, maintenance) = measure_named(&third, SHIFTED, "renamedSocial");
    assert_eq!(
        locations, expected,
        "the renamed member answers declaration + both rewritten uses"
    );
    assert_eq!(maintenance.incremental_maintenances, 1);
    assert_eq!(
        maintenance.files_relexed, 2,
        "only the two rewritten use files moved"
    );

    // The old snapshot still answers its own texts, unchanged.
    assert_eq!(
        references(&first, &constants_uri(), declaration_position(), true),
        expected_locations()
    );
}

/// `measure` for a declaration whose source text and spelling are given.
fn measure_named(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
) -> (Vec<lsp_types::Location>, Work, Maintenance) {
    let (before, before_maintenance) = work(snapshot);
    let locations = references(
        snapshot,
        &constants_uri(),
        position_of(source, needle, 0),
        true,
    );
    let (after, after_maintenance) = work(snapshot);
    (
        locations,
        work_delta(before, after),
        maintenance_delta(before_maintenance, after_maintenance),
    )
}

// ---------------------------------------------------------------- oracle

/// The matrix fixture: same spelling under different owners and sides,
/// inheritance, string keys, destructuring, a factory return, and one
/// unprovable far spelling the rename must refuse.
const MATRIX_LIB: &str = "\
export class Box {
  static run(): number { return 1; }
  walk(): number { return 2; }
}
export class Derived extends Box {}
export class Local extends Box {}
export function make(): Box { return new Box(); }
export function localUse(): number { return new Local().walk(); }
export class Other {
  static run(): number { return 9; }
  walk(): number { return 8; }
}
";

const MATRIX_USE: &str = "\
import { Box, Derived, make, Other } from './lib';
export function uses(): void {
  Box.run();
  Box['run'];
  new Box()['run'];
  new Box().walk();
  new Box()['walk'];
  const { walk } = new Box();
  make().walk();
  new Derived().walk();
  Other.run();
  new Other().walk();
}
";

const MATRIX_FAR: &str = "\
export function far(value) {
  value.walk();
}
";

const MATRIX_LIB_PATH: &str = "/fixture-a/matrix/lib.ets";
const MATRIX_USE_PATH: &str = "/fixture-a/matrix/use.ets";
const MATRIX_FAR_PATH: &str = "/fixture-a/matrix/far.ets";

fn matrix_project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from("/fixture-a/matrix"),
        workspace_uri: path_to_uri(Path::new("/fixture-a/matrix")),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from("/fixture-a/matrix"),
            source_root: PathBuf::from("/fixture-a/matrix"),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "n802-member-candidates-matrix".to_string(),
    })
}

fn matrix_snapshot() -> (AnalysisSnapshot, AnalysisHost) {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MATRIX_LIB_PATH, MATRIX_LIB)
        .add_file(MATRIX_USE_PATH, MATRIX_USE)
        .add_file(MATRIX_FAR_PATH, MATRIX_FAR);
    // Unrelated published files: the exact full-table walk must load them, the
    // candidate-scoped query must not (the oracle's load counter gap).
    for index in 0..4 {
        io.add_file(
            format!("/fixture-a/matrix/noise_{index}.ets"),
            format!(
                "export class MatrixNoise{index} {{\n  static other{index}(): number {{ return {index}; }}\n}}\n"
            ),
        );
    }
    let mut host = host_with(matrix_project(), io);
    let load = host.preload_project();
    assert!(!load.report.truncated && load.report.failures.is_empty());
    (host.snapshot(), host)
}

/// A deterministic signature of a rename answer: the `changes` map's iteration
/// order is not stable, so the oracle compares the sorted `(uri, range,
/// new_text)` triples and, for a refusal, the error's rendered message.
fn rename_signature(
    result: Result<Option<lsp_types::WorkspaceEdit>, arkts_lsp::features::rename::RenameError>,
) -> String {
    match result {
        Ok(Some(edit)) => {
            let mut entries = Vec::new();
            if let Some(changes) = edit.changes {
                for (uri, edits) in changes {
                    for text_edit in edits {
                        entries.push(format!(
                            "{}:{:?}:{}",
                            uri.as_str(),
                            text_edit.range,
                            text_edit.new_text
                        ));
                    }
                }
            }
            entries.sort();
            format!("ok:{entries:?}")
        }
        Ok(None) => "none".to_string(),
        Err(error) => format!("refused:{error:?}"),
    }
}

/// One caret whose answer the oracle compares.
struct Caret {
    uri: String,
    source: &'static str,
    needle: &'static str,
    occurrence: usize,
}

/// The index-scoped answer and the forced exact full-table scan answer must be
/// identical for every caret of the matrix — references, and the rename set
/// (including its fail-closed refusal).
///
/// The "index off" side is the historical exact walk (`with_member_candidate_limits(0)`),
/// so this is the strongest equivalence the path can state: one is the
/// candidate-scoped query, the other the complete table query, and they must
/// agree byte for byte.
fn matrix_carets() -> Vec<Caret> {
    vec![
        Caret {
            uri: path_to_uri(Path::new(MATRIX_LIB_PATH)),
            source: MATRIX_LIB,
            needle: "run",
            occurrence: 0,
        },
        Caret {
            uri: path_to_uri(Path::new(MATRIX_USE_PATH)),
            source: MATRIX_USE,
            needle: "run",
            occurrence: 0,
        },
        Caret {
            uri: path_to_uri(Path::new(MATRIX_USE_PATH)),
            source: MATRIX_USE,
            needle: "run",
            occurrence: 1,
        },
        Caret {
            uri: path_to_uri(Path::new(MATRIX_LIB_PATH)),
            source: MATRIX_LIB,
            needle: "walk",
            occurrence: 0,
        },
        Caret {
            uri: path_to_uri(Path::new(MATRIX_USE_PATH)),
            source: MATRIX_USE,
            needle: "walk",
            occurrence: 0,
        },
        Caret {
            uri: path_to_uri(Path::new(MATRIX_USE_PATH)),
            source: MATRIX_USE,
            needle: "walk",
            occurrence: 1,
        },
        Caret {
            uri: path_to_uri(Path::new(MATRIX_USE_PATH)),
            source: MATRIX_USE,
            needle: "walk",
            occurrence: 3,
        },
        // The unprovable far spelling: the rename must keep refusing on both
        // paths, and references must agree about what is not provable.
        Caret {
            uri: path_to_uri(Path::new(MATRIX_FAR_PATH)),
            source: MATRIX_FAR,
            needle: "walk",
            occurrence: 0,
        },
    ]
}

#[test]
fn index_scoped_and_exact_full_table_answers_are_identical() {
    let (snapshot, _host) = matrix_snapshot();
    let carets = matrix_carets();
    // The index side, cold and hot, so the generation is exercised.
    let mut indexed = Vec::new();
    for caret in &carets {
        let position = position_of(caret.source, caret.needle, caret.occurrence);
        let locations = references(&snapshot, &caret.uri, position, true);
        let renamed = rename_signature(rename(&snapshot, &caret.uri, position, "renamed"));
        indexed.push((locations, renamed));
        // A second, hot pass over the same snapshot must agree with the first.
        let again = references(
            &snapshot,
            &caret.uri,
            position_of(caret.source, caret.needle, caret.occurrence),
            true,
        );
        assert_eq!(again, indexed.last().expect("just pushed").0.clone());
    }
    // The exact full-table oracle.
    let exact_snapshot = snapshot.with_member_candidate_limits(MemberCandidateLimits::new(0));
    for (index, caret) in carets.iter().enumerate() {
        let position = position_of(caret.source, caret.needle, caret.occurrence);
        let locations = references(&exact_snapshot, &caret.uri, position, true);
        let renamed = rename_signature(rename(&exact_snapshot, &caret.uri, position, "renamed"));
        assert_eq!(
            (locations, renamed),
            indexed[index].clone(),
            "caret {} ({} {:?} #{}) must answer identically with the index off",
            index,
            caret.uri,
            caret.needle,
            caret.occurrence
        );
    }
    let stats = exact_snapshot.member_candidate_stats();
    assert!(
        stats.disabled_lookups + stats.conservative_fallbacks >= 1,
        "the oracle side must actually take the exact fallback, not the index: {stats:?}"
    );
}

/// The committed oracle: the same fixture is built **twice** — one request
/// path with the default index and one with a zero budget (the exact
/// full-table walk) — and every matrix caret's references and rename answer
/// must be identical, while the exact side demonstrably paid the whole-table
/// loads. No source edit of the default budget is involved: both sides use the
/// public `with_member_candidate_limits` entry.
#[test]
fn the_committed_oracle_replays_the_exact_full_table_walk() {
    let (indexed, _indexed_host) = matrix_snapshot();
    let (exact, _exact_host) = matrix_snapshot();
    let exact = exact.with_member_candidate_limits(MemberCandidateLimits::new(0));
    let carets = matrix_carets();
    let mut indexed_loads = 0usize;
    let mut exact_loads = 0usize;
    for caret in &carets {
        let position = position_of(caret.source, caret.needle, caret.occurrence);
        let (before, _) = work(&indexed);
        let indexed_locations = references(&indexed, &caret.uri, position, true);
        let (after, _) = work(&indexed);
        indexed_loads += work_delta(before, after).module_load_requests;

        let (before, _) = work(&exact);
        let exact_locations = references(&exact, &caret.uri, position, true);
        let (after, _) = work(&exact);
        exact_loads += work_delta(before, after).module_load_requests;

        assert_eq!(
            indexed_locations, exact_locations,
            "references differ at {} {:?} #{}",
            caret.uri, caret.needle, caret.occurrence
        );
        assert_eq!(
            rename_signature(rename(&indexed, &caret.uri, position, "renamed")),
            rename_signature(rename(&exact, &caret.uri, position, "renamed")),
            "rename differs at {} {:?} #{}",
            caret.uri,
            caret.needle,
            caret.occurrence
        );
    }
    assert!(
        exact_loads >= indexed_loads + 20,
        "the index-off side must pay the whole-table walk over the unrelated files: \
         indexed {indexed_loads} loads, exact {exact_loads} loads"
    );
    let indexed_stats = indexed.member_candidate_stats();
    assert!(
        indexed_stats.lookups > 0,
        "the indexed side used the generation"
    );
    assert_eq!(
        indexed_stats.conservative_fallbacks, 0,
        "the indexed side never fell back"
    );
    let exact_stats = exact.member_candidate_stats();
    assert!(
        exact_stats.disabled_lookups > 0,
        "the exact side was disabled"
    );
    assert!(
        exact_stats.conservative_fallbacks > 0,
        "the exact side's lookups are attributed as conservative fallbacks"
    );
    assert_eq!(
        exact_stats.lookups, 0,
        "no generation lookup served the exact side"
    );
}

/// The persistent posting path agrees with the live one on the same table: an
/// exported **class declaration** is covered and answers identically with and
/// without the posting, while a type-body **member** identity is uncovered
/// (`entries(..) == None`) and the live member scan still answers the full set
/// — `None` is a fallback, never an empty answer.
#[test]
fn the_persistent_posting_leaves_a_type_body_member_uncovered_and_the_answer_unchanged() {
    let (snapshot, _host) = matrix_snapshot();
    let posting = SurfaceIndex::build(&snapshot).index.occurrence_posting();
    assert!(posting.is_complete(), "the fixture's module table is whole");
    let lib_path = PathBuf::from(MATRIX_LIB_PATH);
    let lib_uri = path_to_uri(&lib_path);
    let site = |needle: &str, occurrence: usize| {
        let start = offset_of(MATRIX_LIB, needle, occurrence);
        DeclarationSite {
            path: path_key(&lib_path),
            name_range: TextRange::new(
                (start as u32).into(),
                ((start + needle.len()) as u32).into(),
            ),
        }
    };

    // A type-body member is outside the posting's covered set by construction.
    let member_site = site("walk", 0);
    assert_eq!(
        posting.entries(&member_site),
        None,
        "a type-body member is uncovered: the consumer must fall back, not read None as empty"
    );
    let member_position = position_of(MATRIX_LIB, "walk", 0);
    let plain = references(&snapshot, &lib_uri, member_position, true);
    assert!(!plain.is_empty(), "the member's live answer is not empty");
    assert_eq!(
        references_with_posting(&snapshot, Some(&posting), &lib_uri, member_position, true),
        plain,
        "the posting never changes a member's live answer"
    );

    // A covered module-scope declaration (the exported class) answers the same
    // through both paths.
    let class_site = site("Box", 0);
    assert!(
        posting.entries(&class_site).is_some(),
        "the exported class declaration is a covered identity"
    );
    let class_position = position_of(MATRIX_LIB, "Box", 0);
    assert_eq!(
        references_with_posting(&snapshot, Some(&posting), &lib_uri, class_position, true),
        references(&snapshot, &lib_uri, class_position, true),
        "the covered posting path agrees with the live enumeration"
    );
}

///  acceptance 3: a **stale** or **corrupt** persistent generation is
/// refused before it can answer, and the member reverse query then falls back
/// to the exact live enumeration — the same locations the exact oracle walks.
///
/// This is the member-answer landing the review asked for: the
/// `persistent_surface_index` suite proves the store refuses a moved identity
/// and a flipped byte, but it never asks a *member* question afterwards. Here
/// the member's exact set is the oracle, and both the clean generation and
/// every refusal are compared against it.
#[test]
fn a_stale_or_corrupt_persistent_generation_never_answers_the_member_set() {
    use arkts_lsp::index::persistent::IndexUnusable;
    use std::fs;

    let (snapshot, _host) = matrix_snapshot();
    let lib_path = PathBuf::from(MATRIX_LIB_PATH);
    let lib_uri = path_to_uri(&lib_path);
    let member_position = position_of(MATRIX_LIB, "walk", 0);
    // The exact live enumeration (and the posting-free reverse query) is the
    // oracle: every persistent state below must reproduce it exactly.
    let exact = references(&snapshot, &lib_uri, member_position, true);
    assert!(!exact.is_empty(), "the member's exact answer is not empty");
    assert_eq!(
        references_with_posting(&snapshot, None, &lib_uri, member_position, true),
        exact,
        "the posting-free query is the exact oracle"
    );

    let index = SurfaceIndex::build(&snapshot).index;
    let store = tempfile::TempDir::new().expect("temporary index store");
    let published = index.publish(store.path()).expect("publish the generation");

    // A clean load is trusted and answers the same set through the posting.
    let loaded = SurfaceIndex::load(store.path(), index.identity()).expect("clean load");
    let posting = loaded.occurrence_posting();
    assert_eq!(
        references_with_posting(&snapshot, Some(&posting), &lib_uri, member_position, true),
        exact,
        "the loaded posting never changes the member's live answer"
    );

    // A corrupt manifest: the checksum refuses it before any row is decoded.
    let manifest = published.directory.join("manifest.bin");
    let mut bytes = fs::read(&manifest).expect("read the manifest");
    let at = bytes.len() / 2;
    bytes[at] ^= 0xff;
    drop(posting);
    drop(loaded);
    fs::write(&manifest, &bytes).expect("corrupt the manifest");
    let outcome = SurfaceIndex::load(store.path(), index.identity());
    assert!(
        matches!(
            outcome,
            Err(IndexUnusable::Checksum { .. } | IndexUnusable::Corrupt { .. })
        ),
        "a corrupt generation is refused, not trusted: {outcome:?}"
    );
    assert_eq!(
        references_with_posting(&snapshot, None, &lib_uri, member_position, true),
        exact,
        "after the refusal the member query falls back to the exact set"
    );

    // A stale identity: the generation's directory name is the identity digest,
    // so a moved config finds no generation at all.
    let mut stale = index.identity().clone();
    stale.config = "stale-member-candidates".to_owned();
    assert_eq!(
        SurfaceIndex::load(store.path(), &stale).err(),
        Some(IndexUnusable::Missing),
        "a stale identity has no generation to load"
    );
    assert_eq!(stale.first_difference(index.identity()), Some("config"));
    assert_eq!(
        references_with_posting(&snapshot, None, &lib_uri, member_position, true),
        exact,
        "a stale generation never replaces the member's exact set"
    );
}

/// Concrete matrix expectations on the index path: a member is its own owner
/// and side (a same-named member of another class or of the other side is not
/// in its set), and the string-key/destructuring/factory/derived spellings
/// the proof supports stay in it.
#[test]
fn the_matrix_keeps_owners_sides_and_supported_spellings_apart() {
    let (snapshot, _host) = matrix_snapshot();
    let lib_uri = path_to_uri(Path::new(MATRIX_LIB_PATH));
    let use_uri = path_to_uri(Path::new(MATRIX_USE_PATH));
    let walk = references(
        &snapshot,
        &lib_uri,
        position_of(MATRIX_LIB, "walk", 0),
        true,
    );
    let walk_ranges: Vec<_> = walk
        .iter()
        .map(|location| (location.uri.as_str().to_string(), location.range))
        .collect();
    for expected in [
        (
            lib_uri.clone(),
            location_in(&lib_uri, MATRIX_LIB, "walk", 0).range,
        ),
        (
            use_uri.clone(),
            location_in(&use_uri, MATRIX_USE, "walk", 0).range,
        ),
        // The string-key access (`new Box()['walk']`).
        (
            use_uri.clone(),
            location_in(&use_uri, MATRIX_USE, "walk", 1).range,
        ),
        // The destructuring key (`const { walk } = new Box()`).
        (
            use_uri.clone(),
            location_in(&use_uri, MATRIX_USE, "walk", 2).range,
        ),
        // The member read through a factory return (`make().walk()`).
        (
            use_uri.clone(),
            location_in(&use_uri, MATRIX_USE, "walk", 3).range,
        ),
    ] {
        assert!(
            walk_ranges.contains(&(expected.0.clone(), expected.1)),
            "the instance member's set misses {expected:?}: {walk_ranges:?}"
        );
    }
    // `Other`'s same-named members are another symbol: neither declaration nor
    // use joins `Box`'s set.
    assert!(
        !walk_ranges.iter().any(|(uri, range)| uri == &use_uri
            && *range == location_in(&use_uri, MATRIX_USE, "walk", 5).range),
        "Other's instance member must not join Box's set"
    );
    // A heritage receiver stays conservative, in the declaring file and across
    // files alike: a subtype receiver is not proof of *this* member's body, so
    // it is not a use (and the index must not invent one).
    for (uri, occurrence) in [(&lib_uri, 1usize), (&use_uri, 4)] {
        let source = if uri == &lib_uri {
            MATRIX_LIB
        } else {
            MATRIX_USE
        };
        assert!(
            !walk_ranges.iter().any(|(found_uri, range)| found_uri == uri
                && *range == location_in(uri, source, "walk", occurrence).range),
            "the heritage receiver keeps the historical conservative rule ({uri})"
        );
    }
    let run = references(&snapshot, &lib_uri, position_of(MATRIX_LIB, "run", 0), true);
    let run_ranges: Vec<_> = run
        .iter()
        .map(|location| (location.uri.as_str().to_string(), location.range))
        .collect();
    assert!(
        !run_ranges.iter().any(|(uri, range)| uri == &use_uri
            && *range == location_in(&use_uri, MATRIX_USE, "run", 3).range),
        "Other's static member must not join Box's static member"
    );
    // The static string-key access (`Box['run']`) stays in the member's set.
    assert!(
        run_ranges.iter().any(|(uri, range)| uri == &use_uri
            && *range == location_in(&use_uri, MATRIX_USE, "run", 1).range),
        "the static string-key access stays in the member's set: {run_ranges:?}"
    );
    // The bracket spelling of the *other* side reads another symbol: an
    // instance `['run']` is not the static member's.
    assert!(
        !run_ranges.iter().any(|(uri, range)| uri == &use_uri
            && *range == location_in(&use_uri, MATRIX_USE, "run", 2).range),
        "an instance string-key access is not the static member's"
    );
    // The instance string-key access (`new Box()['walk']`) is in the set.
    assert!(
        walk_ranges.iter().any(|(uri, range)| uri == &use_uri
            && *range == location_in(&use_uri, MATRIX_USE, "walk", 1).range),
        "the instance string-key access stays in the member's set"
    );
}

// ------------------------------------------------------- alias / re-export

/// A member reached through an **aliased re-export**:
/// `export { Widget as Crate } from './lib'` then `import { Crate }`.
const ALIAS_LIB: &str = "\
export class Widget {
  static open(): number { return 1; }
  run(): number { return 2; }
}
";
const ALIAS_BARREL: &str = "export { Widget as Crate } from './lib';\n";
const ALIAS_USE: &str = "\
import { Crate } from './barrel';
export function call(): void {
  Crate.open();
}
";
/// A same-named member spelling on a receiver this layer cannot prove: the
/// rename must keep refusing rather than answer a partial edit.
const ALIAS_FAR: &str = "\
export function far(value) {
  value.run();
}
";
const ALIAS_LIB_PATH: &str = "/fixture-a/alias/lib.ets";
const ALIAS_BARREL_PATH: &str = "/fixture-a/alias/barrel.ets";
const ALIAS_USE_PATH: &str = "/fixture-a/alias/use.ets";
const ALIAS_FAR_PATH: &str = "/fixture-a/alias/far.ets";

fn alias_project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from("/fixture-a/alias"),
        workspace_uri: path_to_uri(Path::new("/fixture-a/alias")),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from("/fixture-a/alias"),
            source_root: PathBuf::from("/fixture-a/alias"),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "n802-member-candidates-alias".to_string(),
    })
}

fn alias_snapshot() -> (AnalysisSnapshot, AnalysisHost) {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(ALIAS_LIB_PATH, ALIAS_LIB)
        .add_file(ALIAS_BARREL_PATH, ALIAS_BARREL)
        .add_file(ALIAS_USE_PATH, ALIAS_USE)
        .add_file(ALIAS_FAR_PATH, ALIAS_FAR);
    let mut host = host_with(alias_project(), io);
    let load = host.preload_project();
    assert!(!load.report.truncated && load.report.failures.is_empty());
    (host.snapshot(), host)
}

/// The new index path covers an **aliased re-export** member and still refuses
/// an unprovable remote spelling: the same answers hold with the index off.
#[test]
fn an_import_alias_and_a_re_export_keep_the_member_set_and_an_unprovable_rename_is_refused() {
    let (snapshot, _host) = alias_snapshot();
    let lib_uri = path_to_uri(Path::new(ALIAS_LIB_PATH));
    let use_uri = path_to_uri(Path::new(ALIAS_USE_PATH));
    let expected = vec![
        location_in(&lib_uri, ALIAS_LIB, "open", 0),
        location_in(&use_uri, ALIAS_USE, "open", 0),
    ];
    let open_position = position_of(ALIAS_LIB, "open", 0);
    assert_eq!(
        references(&snapshot, &lib_uri, open_position, true),
        expected,
        "the static member reached through `export {{ Widget as Crate }}` is in the set"
    );
    let signature = rename_signature(rename(&snapshot, &lib_uri, open_position, "renamed"));
    assert!(
        signature.starts_with("ok:"),
        "the alias chain is renamable: {signature}"
    );
    assert!(
        signature.contains("lib.ets") && signature.contains("use.ets"),
        "the rename rewrites the declaration and the aliased importer: {signature}"
    );

    // The unprovable remote spelling keeps the fail-closed refusal.
    let run_position = position_of(ALIAS_LIB, "run", 0);
    let refused = rename(&snapshot, &lib_uri, run_position, "renamed");
    assert!(
        refused.is_err(),
        "an unprovable remote spelling must refuse the rename, got {refused:?}"
    );

    // The exact full-table path answers and refuses identically.
    let exact = snapshot.with_member_candidate_limits(MemberCandidateLimits::new(0));
    assert_eq!(
        references(&exact, &lib_uri, open_position, true),
        expected,
        "the index-off oracle agrees about the aliased member"
    );
    assert!(
        rename(&exact, &lib_uri, run_position, "renamed").is_err(),
        "the index-off oracle keeps the refusal"
    );
}

// ---------------------------------------------------------------- fallback

/// The budget is a memory bound, not a semantic one: exceeding it drops the
/// generation, the request takes the exact full-table fallback, and the answer
/// is unchanged. A new snapshot then rebuilds the index.
#[test]
fn an_over_budget_generation_falls_back_and_rebuilds_with_the_same_answers() {
    let (mut host, snapshot) = table(16);
    // The default generation is the oracle's answer and proves the request can
    // be candidate-scoped before the budget is squeezed.
    let (oracle, indexed, indexed_maintenance) = measure(&snapshot);
    assert_eq!(oracle, expected_locations());
    assert_eq!(
        indexed.module_loads, 3,
        "the default index is candidate-scoped"
    );
    assert!(
        indexed_maintenance.resident_bytes > 0,
        "the default generation is resident"
    );

    let tiny = snapshot.with_member_candidate_limits(MemberCandidateLimits::new(1));
    let (locations, work, maintenance) = measure(&tiny);
    assert_eq!(
        locations, oracle,
        "the over-budget fallback answers the exact oracle set"
    );
    assert_eq!(work.budget_fallbacks, 1, "the build was dropped once");
    assert!(
        work.conservative_fallbacks >= 1,
        "the lookup is attributed to the conservative fallback: {work:?}"
    );
    assert!(
        work.module_load_requests > 3,
        "the fallback is the exact whole-table walk: {work:?}"
    );
    assert_eq!(
        maintenance.resident_bytes, 0,
        "the over-budget generation is dropped, not kept resident"
    );
    assert!(
        work.module_load_requests > indexed.module_load_requests,
        "the fallback paid more module loads than the candidate budget"
    );

    // Disabling the budget releases the resident generation and answers the
    // same oracle set through the counted exact fallback.
    let disabled = tiny.with_member_candidate_limits(MemberCandidateLimits::new(0));
    assert_eq!(
        disabled.member_candidate_stats().resident_bytes,
        0,
        "disabling releases the generation's accounted bytes at once"
    );
    let (locations, work, _maintenance) = measure(&disabled);
    assert_eq!(
        locations, oracle,
        "the disabled cell answers the oracle set"
    );
    assert_eq!(work.disabled_lookups, 1);
    assert_eq!(work.cache_misses, 1);
    assert_eq!(work.conservative_fallbacks, 1);
    assert!(
        work.module_load_requests > indexed.module_load_requests,
        "the disabled query walks the exact table"
    );

    // A later snapshot with room for the generation rebuilds it, and the answer
    // is still the same.
    host.open(Document::from_path(
        path_to_uri(&noise_path(0)),
        &noise_path(0),
        2,
        noise_text(0),
    ));
    let fresh = host
        .snapshot()
        .with_member_candidate_limits(MemberCandidateLimits::default());
    let (locations, work, maintenance) = measure(&fresh);
    assert_eq!(locations, oracle);
    assert_eq!(work.budget_fallbacks, 0);
    assert_eq!(
        work.module_loads, 0,
        "the rebuilt index reuses retained module shells"
    );
    assert_eq!(
        work.module_graph_cache_hits, 3,
        "all three rebuilt candidate loads are cross-request shell hits"
    );
    assert_eq!(
        work.module_load_requests, indexed.module_load_requests,
        "the rebuilt index keeps the candidate-scoped module-load request surface"
    );
    assert!(
        maintenance.resident_bytes > 0,
        "the rebuilt generation is resident"
    );
}

/// The negative control: with the index **off**, the historical algorithm's
/// module loads grow with the unrelated file count — the `N + 3` shape. The
/// budget assertions above can therefore fail; they are not a property of a
/// small fixture.
#[test]
fn with_the_index_off_the_old_whole_table_cost_returns() {
    let costs: Vec<(usize, usize, Vec<lsp_types::Location>, Work)> = [0usize, 64]
        .into_iter()
        .map(|noise| {
            let (_host, snapshot) = table(noise);
            let disabled = snapshot.with_member_candidate_limits(MemberCandidateLimits::new(0));
            let (locations, work, _maintenance) = measure(&disabled);
            (noise, work.module_loads, locations, work)
        })
        .collect();
    let (_, small_loads, small_locations, small_work) = &costs[0];
    let (_, large_loads, large_locations, large_work) = &costs[1];
    assert_eq!(small_locations, &expected_locations());
    assert_eq!(large_locations, &expected_locations());
    assert!(
        large_work.disabled_lookups >= 1,
        "the query reports the disabled index: {large_work:?}"
    );
    assert_eq!(
        *small_loads, 3,
        "with the index off the fixture itself loads three files"
    );
    assert!(
        large_work.module_load_requests >= small_work.module_load_requests + 64,
        "with the index off every unrelated file is loaded again (0 files: \
         {} loads, 64 files: {} loads)",
        small_work.module_load_requests,
        large_work.module_load_requests
    );
    assert_eq!(
        *large_loads, large_work.module_loads,
        "the reading is the query's own module-build count"
    );
    assert!(
        small_work.paths_materialized == 0 && large_work.paths_materialized == 0,
        "the disabled index materialises no candidate path"
    );
}

// ------------------------------------------------------- reload / deletion

const SDK_A_ROOT: &str = "/fixture-a/sdk-a";
const SDK_B_ROOT: &str = "/fixture-a/sdk-b";

/// A minimal but real [`SdkModel`] at `root`: one declaration the member query
/// never reads, so the model's identity (and the ParseConfig it drives) moves
/// while the member's answer must not.
fn sdk_model(root: &str, declaration: &str) -> SdkModel {
    let io = MemLoaderIo::new();
    io.add_file(
        format!("{root}/openharmony/ets/api/@ohos.sample.d.ts"),
        declaration,
    );
    SdkModel::load(&io, PathBuf::from(root))
}

/// An SDK root and a ParseConfig move change the session's identity inputs
/// **without** moving any text: the member reference set stays the oracle's,
/// the shared generation is re-keyed (not restarted), and the old snapshot keeps
/// its own answer.
#[test]
fn an_sdk_root_and_parse_config_change_keep_the_member_set_and_reuse_the_generation() {
    let (mut host, initial) = table(8);
    let expected = expected_locations();
    let sdk_a = sdk_model(SDK_A_ROOT, "export declare const alpha: number;\n");
    let sdk_b = sdk_model(SDK_B_ROOT, "export declare const beta: string;\n");
    assert!(
        sdk_a.is_available() && sdk_b.is_available(),
        "both hermetic SDK roots must be real models"
    );
    assert_ne!(
        sdk_a.identity(),
        sdk_b.identity(),
        "the two SDK roots are distinct identities"
    );

    // Start the session on root A and capture its generation.
    host.set_sdk(Arc::new(sdk_a))
        .expect("the SDK generation publishes");
    let load = host.preload_project();
    assert!(!load.report.truncated && load.report.failures.is_empty());
    let first = host.snapshot();
    assert_eq!(
        references(&first, &constants_uri(), declaration_position(), true),
        expected,
        "the SDK-A generation answers the member set"
    );

    // Move the SDK root to B and the ParseConfig of the entry root without
    // editing any file.
    host.set_sdk(Arc::new(sdk_b))
        .expect("the SDK generation publishes");
    let root = first
        .source_root_for_path(Path::new(CONSTANTS))
        .expect("the entry source root is registered");
    host.set_source_root_config(
        root,
        SourceRootConfig {
            default_language_mode: LanguageMode::ArkTs,
            api_level: Some(99),
            syntax_features: SyntaxFeatureSet::ARKTS_DEFAULT,
        },
    );
    let second = host.snapshot();
    assert_ne!(
        second.sdk.identity(),
        first.sdk.identity(),
        "the SDK identity moved"
    );
    assert_ne!(
        second.parse_config_for_path(Path::new(CONSTANTS)),
        first.parse_config_for_path(Path::new(CONSTANTS)),
        "the source-root ParseConfig moved"
    );
    assert_eq!(
        second.known_paths(),
        initial.known_paths(),
        "no file entered or left the table"
    );

    let before = second.member_candidate_stats();
    let locations = references(&second, &constants_uri(), declaration_position(), true);
    let after = second.member_candidate_stats();
    assert_eq!(
        locations, expected,
        "the re-keyed generation answers the oracle"
    );
    assert_eq!(
        after.incremental_maintenances,
        before.incremental_maintenances + 1,
        "one maintenance pass for the configuration move"
    );
    assert_eq!(
        after.maintenance_files_relexed, before.maintenance_files_relexed,
        "a configuration move re-lexes no text"
    );
    assert_eq!(
        after.lookups,
        before.lookups + 1,
        "the query was served from the re-keyed generation"
    );
    assert_eq!(
        after.conservative_fallbacks, before.conservative_fallbacks,
        "the configuration move is not a fallback"
    );
    assert_eq!(
        after.resident_files,
        second.known_paths().len(),
        "every table path stays resident across the move"
    );

    // The old snapshot keeps its own SDK/ParseConfig and its own answer.
    assert_eq!(
        references(&first, &constants_uri(), declaration_position(), true),
        expected,
        "the SDK-A snapshot still answers its own generation"
    );

    // The exact full-table walk agrees after the move.
    let exact = second.with_member_candidate_limits(MemberCandidateLimits::new(0));
    assert_eq!(
        references(&exact, &constants_uri(), declaration_position(), true),
        expected,
        "the index-off oracle agrees after the SDK/ParseConfig move"
    );
}

/// A product/target switch is another identity-input move with no text change:
/// the answer stays the oracle's, the generation is re-keyed, and the old
/// snapshot keeps its answer.
#[test]
fn a_product_and_target_switch_keeps_the_member_set_and_rekeys_the_generation() {
    let (mut host, first) = table(8);
    let expected = expected_locations();
    assert_eq!(
        references(&first, &constants_uri(), declaration_position(), true),
        expected
    );

    let mut switched = project().as_ref().clone();
    switched.products = vec![ProductModel {
        name: "tablet".to_string(),
        modules: vec!["entry".to_string()],
    }];
    switched.modules[0].sdk = Some(SdkVersions {
        compile: Some("20".to_string()),
        compatible: None,
        target: Some("tablet".to_string()),
    });
    switched.config_digest = "n802-member-candidates-tablet".to_string();
    host.set_project(Arc::new(switched))
        .expect("the project generation publishes");
    let load = host.preload_project();
    assert!(
        !load.report.truncated && load.report.failures.is_empty(),
        "the switched project must preload whole: {:?}",
        load.report.failures
    );
    let second = host.snapshot();
    assert_eq!(
        second.project.products,
        vec![ProductModel {
            name: "tablet".to_string(),
            modules: vec!["entry".to_string()],
        }],
        "the product switch reached the snapshot"
    );
    assert_eq!(
        second.project.modules[0]
            .sdk
            .as_ref()
            .and_then(|sdk| sdk.target.as_deref()),
        Some("tablet"),
        "the target switch reached the snapshot"
    );
    assert_eq!(
        second.known_paths(),
        first.known_paths(),
        "the switch moved no file"
    );

    let before = second.member_candidate_stats();
    let locations = references(&second, &constants_uri(), declaration_position(), true);
    let after = second.member_candidate_stats();
    assert_eq!(
        locations, expected,
        "the switched generation answers the oracle"
    );
    assert_eq!(
        after.incremental_maintenances,
        before.incremental_maintenances + 1,
        "one maintenance pass for the product/target move"
    );
    assert_eq!(
        after.maintenance_files_relexed, before.maintenance_files_relexed,
        "the product/target move re-lexes no text"
    );
    assert_eq!(
        after.lookups,
        before.lookups + 1,
        "the query was served from the re-keyed generation"
    );
    assert_eq!(
        after.conservative_fallbacks, before.conservative_fallbacks,
        "the product/target move is not a fallback"
    );
    assert_eq!(
        after.resident_files,
        second.known_paths().len(),
        "every table path stays resident across the product/target move"
    );

    assert_eq!(
        references(&first, &constants_uri(), declaration_position(), true),
        expected,
        "the default-product snapshot still answers its own generation"
    );
    let exact = second.with_member_candidate_limits(MemberCandidateLimits::new(0));
    assert_eq!(
        references(&exact, &constants_uri(), declaration_position(), true),
        expected,
        "the index-off oracle agrees after the product/target switch"
    );
}

const FEATURE_MODULE: &str = "/fixture-a/project/feature";
const FEATURE_ETS: &str = "/fixture-a/project/feature/src/main/ets";
const FEATURE: &str = "/fixture-a/project/feature/src/main/ets/feature.ets";
/// A use in a newly added module, reached through a relative import across the
/// module boundary. It spells the member, so the new generation must include it
/// and the old generation must not.
const FEATURE_TEXT: &str = "\
import { NameConstants } from '../../../../entry/src/main/ets/constants';
export function third(): string {
  return NameConstants.sampleKey;
}
";

/// A dependency/module-graph change adds a module, a dependency edge and a new
/// use file. The next generation must add the new candidate (no stale index),
/// answer declaration + three uses, and leave the old snapshot at its own two
/// uses.
#[test]
fn a_dependency_and_module_graph_change_adds_the_new_candidate_and_keeps_the_old_answer() {
    let (mut host, first, io) = table_with_io(4);
    let expected = expected_locations();
    assert_eq!(
        references(&first, &constants_uri(), declaration_position(), true),
        expected
    );
    let first_stats = first.member_candidate_stats();
    assert_eq!(
        first_stats.resident_files,
        first.known_paths().len(),
        "the first generation holds every table path"
    );

    let mut switched = project().as_ref().clone();
    switched.modules.push(ModuleModel {
        name: "feature".to_string(),
        root: PathBuf::from(FEATURE_MODULE),
        source_root: PathBuf::from(FEATURE_ETS),
        language: LanguageKind::ArkTs,
        dependencies: BTreeMap::new(),
        oh_modules_roots: Vec::new(),
        sdk: None,
    });
    switched.modules[0]
        .dependencies
        .insert("@ohos/ui".to_string(), "1.0.0".to_string());
    switched.config_digest = "n802-member-candidates-feature".to_string();
    io.add_file(FEATURE, FEATURE_TEXT);
    host.set_project(Arc::new(switched))
        .expect("the project generation publishes");
    let load = host.preload_project();
    assert!(
        !load.report.truncated && load.report.failures.is_empty(),
        "the extended project must preload whole: {:?}",
        load.report.failures
    );
    let second = host.snapshot();
    assert!(
        second.known_paths().contains(&PathBuf::from(FEATURE)),
        "the new module's use file entered the table"
    );

    let mut new_expected = expected.clone();
    new_expected.push(location_in(
        &path_to_uri(Path::new(FEATURE)),
        FEATURE_TEXT,
        "sampleKey",
        0,
    ));
    let before = second.member_candidate_stats();
    let loads_before = executions(&second, QueryKind::ModuleGraphLoad);
    let locations = references(&second, &constants_uri(), declaration_position(), true);
    let loads_after = executions(&second, QueryKind::ModuleGraphLoad);
    let after = second.member_candidate_stats();
    assert_eq!(
        locations, new_expected,
        "the new generation answers the declaration and all three uses"
    );
    assert_eq!(
        after.incremental_maintenances,
        before.incremental_maintenances + 1,
        "one maintenance pass for the new revision"
    );
    assert_eq!(
        after.maintenance_files_relexed,
        before.maintenance_files_relexed + 1,
        "only the new module's file is re-lexed"
    );
    assert_eq!(
        after.maintenance_files_removed, before.maintenance_files_removed,
        "no path left the table"
    );
    assert_eq!(
        after.lookups,
        before.lookups + 1,
        "the query was served from the refreshed generation"
    );
    assert_eq!(
        after.conservative_fallbacks, before.conservative_fallbacks,
        "the new file is a candidate, not a fallback"
    );
    assert_eq!(
        after.resident_files,
        second.known_paths().len(),
        "the new path is resident and no stale path survives"
    );
    assert!(
        loads_after - loads_before < second.known_paths().len(),
        "the query stayed candidate-scoped: {} loads for {} paths",
        loads_after - loads_before,
        second.known_paths().len()
    );

    // The old snapshot keeps its own, smaller table and answer.
    let old = references(&first, &constants_uri(), declaration_position(), true);
    assert_eq!(old, expected, "the old snapshot does not see the new use");
    assert!(
        !old.iter()
            .any(|location| location.uri.as_str() == path_to_uri(Path::new(FEATURE))),
        "the old snapshot never returns a location from the new module"
    );

    let exact = second.with_member_candidate_limits(MemberCandidateLimits::new(0));
    assert_eq!(
        references(&exact, &constants_uri(), declaration_position(), true),
        new_expected,
        "the index-off oracle agrees after the module-graph change"
    );
}

/// Deleting a use file removes its path and its locations from the next
/// generation. The old snapshot keeps its own answer, and returning to the old
/// generation (which re-adds the path) cannot make the new one keep returning
/// the deleted location.
#[test]
fn a_deleted_use_leaves_the_next_generation_and_the_old_snapshot_keeps_its_own() {
    let (mut host, first) = table(8);
    let expected = expected_locations();
    assert_eq!(
        references(&first, &constants_uri(), declaration_position(), true),
        expected,
        "the first generation answers the declaration and both uses"
    );
    let first_stats = first.member_candidate_stats();
    assert_eq!(
        first_stats.resident_files,
        first.known_paths().len(),
        "the first generation holds every table path"
    );

    let mut transaction = InputTransaction::new();
    transaction.set_absent_file(USE_B);
    host.apply(transaction);
    let second = host.snapshot();
    assert!(
        !second
            .known_paths()
            .iter()
            .any(|path| path == Path::new(USE_B)),
        "the deleted path left the table"
    );

    let without_use_b = vec![expected[0].clone(), expected[1].clone()];
    let (locations, work, maintenance) = measure(&second);
    assert_eq!(
        locations, without_use_b,
        "the next generation answers the declaration and the surviving use"
    );
    assert!(
        !locations
            .iter()
            .any(|location| location.uri.as_str() == use_b_uri()),
        "the deleted file's location is not returned"
    );
    assert_eq!(
        maintenance.files_removed, 1,
        "the deleted path is removed from the candidate index"
    );
    assert_eq!(
        work.lookups, 1,
        "the refreshed generation served the lookup"
    );
    assert_eq!(
        work.conservative_fallbacks, 0,
        "a path deletion is not a fallback"
    );
    let after_delete = second.member_candidate_stats();
    assert_eq!(
        after_delete.resident_files,
        second.known_paths().len(),
        "no stale path stays resident after the deletion"
    );

    // The old snapshot keeps its own table and answer.
    assert_eq!(
        references(&first, &constants_uri(), declaration_position(), true),
        expected,
        "the old snapshot still answers the deleted use"
    );

    // Returning to the old generation re-adds the path to the shared cell; the
    // next new-view query must remove it again rather than return it.
    let (locations, work, maintenance) = measure(&second);
    assert_eq!(
        locations, without_use_b,
        "the new generation never returns the deleted location"
    );
    assert_eq!(
        maintenance.files_removed, 1,
        "the re-added stale path is removed again"
    );
    assert_eq!(
        work.lookups, 1,
        "the second new-view query still uses the generation"
    );
    assert_eq!(
        work.conservative_fallbacks, 0,
        "the re-entry is not a fallback"
    );
    let after_reentry = second.member_candidate_stats();
    assert_eq!(
        after_reentry.resident_files,
        second.known_paths().len(),
        "the next generation's resident set is its own table"
    );

    let exact = second.with_member_candidate_limits(MemberCandidateLimits::new(0));
    assert_eq!(
        references(&exact, &constants_uri(), declaration_position(), true),
        without_use_b,
        "the index-off oracle agrees after the deletion"
    );
}
