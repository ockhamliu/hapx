//! `prepareRename`'s safety probe must not enumerate the project
//! for a shape it can decide **locally** or **refuse immediately**.
//!
//! The defect: `prepare_rename` answered a fixed local symbol by asking the
//! unplaced-shorthand veto about the whole file table. The veto needs the
//! tokens the rename would rewrite — for a local shape, the anchor document's
//! own — yet the probe resolved the anchor's identity in **every** lexical
//! candidate file of the table (the files with a colon-preceded brace the CST
//! could not place), so the request paid a project's worth of module loads,
//! parses, import resolutions and token lexes for tokens that could not exist.
//! The same walk ran before an immediate refusal (the value-export route, the
//! object-property route), which the anchor's own declaring file answers.
//!
//! The reverse query has a sibling defect the same shape reasoning removes
//! a namespace/enum child and an
//! object-literal property are identities no module-scope clause can name, yet
//! `declaration_occurrences` ran the module-scope import/export enumeration for
//! them, one `graph.load` and import resolution per table file, so `references`
//! grew with the number of unrelated files. Those identities now skip that
//! enumeration exactly as a type-body member does.
//!
//! These tests pin five things:
//!
//! * **local shapes** — a body-local binding, an unexported module-scope
//!   declaration, an aliased import's local alias — answer from the anchor
//!   document alone: one module load, no import scan, no lex of another file,
//!   and the same budget at `N = 0/32/128/512` unrelated files;
//! * **immediate refusals** — an SDK-owned declaration and a member a value
//!   route publishes — answer `None` without the project walk;
//! * **qualified children and literal properties** — `references` and
//!   `prepareRename` alike — load the declaring/candidate files only, at every
//!   table size; a fixed member pays the same three files from its declaration
//!   **and** from a use site, because the brace list is intersected with the
//!   spelling postings instead of being materialized;
//! * the **answer never changes**: an oracle builds the same fixture with the
//!   candidate generation disabled (`with_member_candidate_limits(0)`) — the
//!   historical exact walk — and compares `prepareRename` and `rename` over a
//!   caret matrix, including the cross-file shorthand refusal;
//! * the **generation's own lifecycle** still governs the answer: an over-budget
//!   generation falls back to the full occurrence set, a dependency change
//!   refreshes the candidate domain, a configuration move re-keys it without a
//!   fallback, and closing an overlaid document drops the proof its text
//!   carried.
//!
//! The negative control is the disabled case: the same measurement with no
//! candidate generation walks the table again (`N + 12` modules), which is what
//! makes the flat budget assertion able to fail rather than being a statement
//! about a fixture that happens to be small.
//!
//! Depends on: `analysis::host`, `analysis::member_candidates`,
//! `analysis::query`, `analysis::snapshot`, `base_db::MemLoaderIo`,
//! `features::rename`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::member_candidates::MemberCandidateLimits;
use arkts_lsp::analysis::query::QueryKind;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{MemLoaderIo, SourceRootConfig};
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{prepare_rename, rename};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::{LanguageMode, SyntaxFeatureSet};
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::coords::position_of;
use arkts_lsp_test_support::sdk_fixture::{PAGE_REL, SdkFixture};
use arkts_lsp_test_support::snapshot::host_with;

// ---------------------------------------------------------------- fixture

const ROOT: &str = "/n857/project";
const ETS: &str = "/n857/project/entry/src/main/ets";
const CONSTANTS: &str = "/n857/project/entry/src/main/ets/constants.ets";
const USE_A: &str = "/n857/project/entry/src/main/ets/use_a.ets";
const USE_B: &str = "/n857/project/entry/src/main/ets/use_b.ets";
const LOCAL: &str = "/n857/project/entry/src/main/ets/local.ets";
const PAGE: &str = "/n857/project/entry/src/main/ets/page.ets";
const BARREL: &str = "/n857/project/entry/src/main/ets/barrel.ets";
const CONSUMER: &str = "/n857/project/entry/src/main/ets/consumer.ets";
const ALIASED: &str = "/n857/project/entry/src/main/ets/aliased.ets";
const STATUS: &str = "/n857/project/entry/src/main/ets/status.ets";
const OPTIONS: &str = "/n857/project/entry/src/main/ets/options.ets";
const BOX: &str = "/n857/project/entry/src/main/ets/box.ets";
const SHORTHAND: &str = "/n857/project/entry/src/main/ets/shorthand.ets";
const ALIAS_BARREL: &str = "/n857/project/entry/src/main/ets/alias_barrel.ets";
const ALIAS_CONSUMER: &str = "/n857/project/entry/src/main/ets/alias_consumer.ets";
const ALIAS_SHORTHAND: &str = "/n857/project/entry/src/main/ets/alias_shorthand.ets";
const DEFAULT_LIB: &str = "/n857/project/entry/src/main/ets/default_lib.ets";
const DEFAULT_ONE: &str = "/n857/project/entry/src/main/ets/default_one.ets";
const DEFAULT_TWO: &str = "/n857/project/entry/src/main/ets/default_two.ets";
const DEFAULT_REF_LIB: &str = "/n857/project/entry/src/main/ets/default_ref_lib.ets";
const DEFAULT_REF_ONE: &str = "/n857/project/entry/src/main/ets/default_ref_one.ets";
const DEFAULT_REF_TWO: &str = "/n857/project/entry/src/main/ets/default_ref_two.ets";
const DEFAULT_BARREL_LIB: &str = "/n857/project/entry/src/main/ets/default_barrel_lib.ets";
const DEFAULT_BARREL: &str = "/n857/project/entry/src/main/ets/default_barrel.ets";
const DEFAULT_BARREL_ONE: &str = "/n857/project/entry/src/main/ets/default_barrel_one.ets";
const DEFAULT_BARREL_TWO: &str = "/n857/project/entry/src/main/ets/default_barrel_two.ets";
const MULTI_BARREL1: &str = "/n857/project/entry/src/main/ets/multi_barrel1.ets";
const MULTI_BARREL2: &str = "/n857/project/entry/src/main/ets/multi_barrel2.ets";
const MULTI_ONE: &str = "/n857/project/entry/src/main/ets/multi_one.ets";
const MULTI_TWO: &str = "/n857/project/entry/src/main/ets/multi_two.ets";

/// The member of: declared once, used twice.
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

/// The **provably local** shapes: an unexported module-scope function
/// (`helper`), a body-local binding (`local`), and an exported declaration
/// (`useIt`) whose export edge makes it the table's question.
const LOCAL_TEXT: &str = "\
function helper(value: number): number {
  return value + 1;
}
export function useIt(): number {
  const local = helper(1);
  return local;
}
";

const PAGE_TEXT: &str = "\
export class SearchPage {
  title: string = '';
}
";

const BARREL_TEXT: &str = "export { SearchPage } from './page';\n";

const CONSUMER_TEXT: &str = "\
import { SearchPage } from './barrel';
export function make(): SearchPage {
  return new SearchPage();
}
";

/// An aliased import: the alias token and its uses are one local symbol, which
/// the rename rewrites in this document alone.
const ALIASED_TEXT: &str = "\
import { helper as choose } from './local';
export function call(): number {
  return choose(2);
}
";

const STATUS_TEXT: &str = "\
export enum Status {
  Unpaid = 'unpaid',
  Paid = 'paid',
}
";

const OPTIONS_TEXT: &str = "\
const options = { pick: 1 };
export function read(): number {
  return options.pick;
}
";

/// A member the declaring module publishes only through a **value** of its
/// owning type: refused in every table state, and decided by the declaring file.
const BOX_TEXT: &str = "\
export class Box {
  run(): number {
    return 1;
  }
}
export const box = new Box();
";

/// A far file whose `useIt` sits in a brace group the CST cannot place: the
/// rename of the exported declaration must refuse it (the shorthand veto reads
/// the round's own occurrence set, which is why this document must be reached).
const SHORTHAND_TEXT: &str = "\
import { SearchPage } from './barrel';
const damaged = { a: : { SearchPage } };
";

/// A **barrel alias chain**: the clause publishes `Search`, a spelling the
/// caret's own file never writes. Its importers therefore only spell the
/// alias, so the spelling closure has to discover `Search` from this clause
/// before it can reach them.
const ALIAS_BARREL_TEXT: &str = "export { SearchPage as Search } from './page';\n";

const ALIAS_CONSUMER_TEXT: &str = "\
import { Search } from './alias_barrel';
export function open(): Search {
  return new Search();
}
";

/// An alias-only importer whose shorthand sits in an unplaced brace group: the
/// veto fires only if the closure discovered the alias.
const ALIAS_SHORTHAND_TEXT: &str = "\
import { Search } from './alias_barrel';
const damaged = { a: : { Search } };
";

/// A default export whose declaration name (`pick`) is **never spelled** by a
/// default import: `import Foo from './default_lib'` binds an arbitrary local
/// name, so the spelling closure cannot enumerate the consumers.
const DEFAULT_LIB_TEXT: &str = "\
export default function pick(value: number): number {
  return value + 1;
}
";

const DEFAULT_ONE_TEXT: &str = "\
import Foo from './default_lib';
export const value = Foo(1);
";

const DEFAULT_TWO_TEXT: &str = "\
import Bar from './default_lib';
const damaged = { a: : { Bar } };
";

/// `export default x`: the exported name is the fixed `default`, and the row
/// references a declaration of this file rather than declaring one.
const DEFAULT_REF_LIB_TEXT: &str = "\
const item = 1;
export default item;
";

const DEFAULT_REF_ONE_TEXT: &str = "\
import Foo from './default_ref_lib';
export const value = Foo;
";

const DEFAULT_REF_TWO_TEXT: &str = "\
import Bar from './default_ref_lib';
const damaged = { a: : { Bar } };
";

/// A **barrel** publishes another module's declaration as default:
/// `export { pick as default } from './default_barrel_lib'`. The declaring
/// file's own export table never mentions `default`.
const DEFAULT_BARREL_LIB_TEXT: &str = "\
export function pick(value: number): number {
  return value + 1;
}
";

const DEFAULT_BARREL_TEXT: &str = "export { pick as default } from './default_barrel_lib';\n";

const DEFAULT_BARREL_ONE_TEXT: &str = "\
import Foo from './default_barrel';
export const value = Foo(1);
";

const DEFAULT_BARREL_TWO_TEXT: &str = "\
import Bar from './default_barrel';
const damaged = { a: : { Bar } };
";

/// A **multi-hop** default publication: barrel1 forwards `pick` as `ns`, and
/// barrel2 imports `ns` and republishes it as `default`. Neither barrel2's
/// alias nor its default importers spell `pick`, so the initial spellers can
/// never reach them.
const MULTI_BARREL1_TEXT: &str = "export { pick as ns } from './default_barrel_lib';\n";

const MULTI_BARREL2_TEXT: &str = "\
import { ns } from './multi_barrel1';
export { ns as default };
";

const MULTI_ONE_TEXT: &str = "\
import Foo from './multi_barrel2';
export const value = Foo(1);
";

const MULTI_TWO_TEXT: &str = "\
import Bar from './multi_barrel2';
const damaged = { a: : { Bar } };
";

const ETS_NOISE: &str = "/n857/project/entry/src/main/ets/noise";

/// An unrelated published file. It is deliberately a **colon-brace candidate**
/// (`{ a: : { noise } }` is a group the CST cannot place) that spells nothing of
/// the symbols under test: that is what made the old probe read every one of
/// them for every request.
fn noise_path(index: usize) -> PathBuf {
    PathBuf::from(format!("{ETS_NOISE}/noise_{index}.ets"))
}

fn noise_text(index: usize) -> String {
    format!(
        "export class Noise{index} {{\n  static unrelated{index}(): number {{ return {index}; }}\n}}\nconst damage{index} = {{ a: : {{ noise }} }};\n"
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
        config_digest: "n857-prepare-scope".to_string(),
    })
}

fn register(noise: usize) -> Arc<MemLoaderIo> {
    register_with(noise, true)
}

/// [`register`], with the unaliased-shorthand far document optional: the alias
/// chain tests need a table whose only shorthand is the alias spelling.
fn register_with(noise: usize, unaliased_shorthand: bool) -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(CONSTANTS, CONSTANTS_TEXT)
        .add_file(USE_A, USE_A_TEXT)
        .add_file(USE_B, USE_B_TEXT)
        .add_file(LOCAL, LOCAL_TEXT)
        .add_file(PAGE, PAGE_TEXT)
        .add_file(BARREL, BARREL_TEXT)
        .add_file(CONSUMER, CONSUMER_TEXT)
        .add_file(ALIASED, ALIASED_TEXT)
        .add_file(STATUS, STATUS_TEXT)
        .add_file(OPTIONS, OPTIONS_TEXT)
        .add_file(BOX, BOX_TEXT);
    if unaliased_shorthand {
        io.add_file(SHORTHAND, SHORTHAND_TEXT);
    }
    for index in 0..noise {
        io.add_file(noise_path(index), noise_text(index));
    }
    io
}

/// The preloaded table (`noise` unrelated published files beside the fixture)
/// plus the host a test may edit and re-snapshot.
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
        noise + FIXTURE_FILES,
        "the table holds the fixture files and every noise file"
    );
    (host, snapshot, io)
}

fn table(noise: usize) -> AnalysisSnapshot {
    let (_host, snapshot, _io) = table_with_io(noise);
    snapshot
}

/// The three ways a module publishes a **default** target this layer must
/// fall back on: a named default declaration, `export default <identifier>`,
/// and a barrel's `export { X as default }`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DefaultShape {
    Named,
    Reference,
    Barrel,
    MultiHop,
}

impl DefaultShape {
    fn anchor(self) -> (&'static str, &'static str) {
        match self {
            DefaultShape::Named => (DEFAULT_LIB, "pick"),
            DefaultShape::Reference => (DEFAULT_REF_LIB, "item"),
            DefaultShape::Barrel | DefaultShape::MultiHop => (DEFAULT_BARREL_LIB, "pick"),
        }
    }

    fn edited_documents(self) -> usize {
        match self {
            // The declaration and its default importer.
            DefaultShape::Named | DefaultShape::Reference => 2,
            // The declaring module, the barrel's clause and the importer.
            DefaultShape::Barrel => 3,
            // The declaring module, both barrel clauses and the importer.
            DefaultShape::MultiHop => 4,
        }
    }
}

/// The fixture plus one default-export shape, one ordinary default importer and
/// (optionally) a far one whose shorthand must refuse the rename.
fn default_export_table(shape: DefaultShape, far_shorthand: bool) -> AnalysisSnapshot {
    let io = register_with(8, false);
    let (lib, lib_text, far, far_text) = match shape {
        DefaultShape::Named => (DEFAULT_LIB, DEFAULT_LIB_TEXT, DEFAULT_TWO, DEFAULT_TWO_TEXT),
        DefaultShape::Reference => (
            DEFAULT_REF_LIB,
            DEFAULT_REF_LIB_TEXT,
            DEFAULT_REF_TWO,
            DEFAULT_REF_TWO_TEXT,
        ),
        DefaultShape::Barrel => (
            DEFAULT_BARREL_LIB,
            DEFAULT_BARREL_LIB_TEXT,
            DEFAULT_BARREL_TWO,
            DEFAULT_BARREL_TWO_TEXT,
        ),
        DefaultShape::MultiHop => (
            DEFAULT_BARREL_LIB,
            DEFAULT_BARREL_LIB_TEXT,
            MULTI_TWO,
            MULTI_TWO_TEXT,
        ),
    };
    io.add_file(lib, lib_text);
    match shape {
        DefaultShape::Named => {
            io.add_file(DEFAULT_ONE, DEFAULT_ONE_TEXT);
        }
        DefaultShape::Reference => {
            io.add_file(DEFAULT_REF_ONE, DEFAULT_REF_ONE_TEXT);
        }
        DefaultShape::Barrel => {
            io.add_file(DEFAULT_BARREL, DEFAULT_BARREL_TEXT)
                .add_file(DEFAULT_BARREL_ONE, DEFAULT_BARREL_ONE_TEXT);
        }
        DefaultShape::MultiHop => {
            io.add_file(MULTI_BARREL1, MULTI_BARREL1_TEXT)
                .add_file(MULTI_BARREL2, MULTI_BARREL2_TEXT)
                .add_file(MULTI_ONE, MULTI_ONE_TEXT);
        }
    }
    if far_shorthand {
        io.add_file(far, far_text);
    }
    let mut host = host_with(project(), Arc::clone(&io));
    let load = host.preload_project();
    assert!(
        !load.report.truncated && load.report.failures.is_empty(),
        "the default-export fixture preloads whole: {:?}",
        load.report.failures
    );
    host.snapshot()
}

/// The fixture plus a barrel that forwards `SearchPage` under the alias
/// `Search`, optionally with an alias-only importer whose brace group the CST
/// cannot place.
fn alias_chain_table(noise: usize, alias_shorthand: bool) -> AnalysisSnapshot {
    let io = register_with(noise, false);
    io.add_file(ALIAS_BARREL, ALIAS_BARREL_TEXT)
        .add_file(ALIAS_CONSUMER, ALIAS_CONSUMER_TEXT);
    if alias_shorthand {
        io.add_file(ALIAS_SHORTHAND, ALIAS_SHORTHAND_TEXT);
    }
    let mut host = host_with(project(), Arc::clone(&io));
    let load = host.preload_project();
    assert!(
        !load.report.truncated && load.report.failures.is_empty(),
        "the alias fixture preloads whole: {:?}",
        load.report.failures
    );
    host.snapshot()
}

fn file_uri(path: &str) -> String {
    path_to_uri(Path::new(path))
}

/// The published source files [`register`] writes.
const FIXTURE_FILES: usize = 12;

// ---------------------------------------------------------------- counters

/// The work one `prepareRename` paid, from the query counters the navigation
/// core records plus the candidate-index counters. `member_candidate_stats`'
/// preparation lines are read separately: a first preparation is the table's
/// cost and must never be hidden inside a query's budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Work {
    module_loads: usize,
    module_load_hits: usize,
    parses: usize,
    semantic: usize,
    module_imports: usize,
    module_import_hits: usize,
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
    spelling_cache_hits: usize,
    spelling_cache_misses: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Maintenance {
    first_preparations: usize,
    incremental_maintenances: usize,
    files_inspected: usize,
    files_relexed: usize,
    files_removed: usize,
}

fn executions(snapshot: &AnalysisSnapshot, kind: QueryKind) -> usize {
    snapshot.query_counters().snapshot_of(kind).executions
}

fn hits(snapshot: &AnalysisSnapshot, kind: QueryKind) -> usize {
    snapshot.query_counters().snapshot_of(kind).hits
}

fn work(snapshot: &AnalysisSnapshot) -> (Work, Maintenance) {
    let stats = snapshot.member_candidate_stats();
    (
        Work {
            // Logical module scope: a physical build and a host-cache hit both
            // mean this request's answer consumed one module.
            module_loads: executions(snapshot, QueryKind::ModuleGraphLoad)
                + snapshot.query_counters().module_graph_cache_hits(),
            module_load_hits: hits(snapshot, QueryKind::ModuleGraphLoad),
            parses: executions(snapshot, QueryKind::Parse),
            semantic: executions(snapshot, QueryKind::SemanticSummary),
            module_imports: executions(snapshot, QueryKind::ModuleImports),
            module_import_hits: hits(snapshot, QueryKind::ModuleImports),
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
            spelling_cache_hits: stats.spelling_cache_hits,
            spelling_cache_misses: stats.spelling_cache_misses,
        },
        Maintenance {
            first_preparations: stats.first_preparations,
            incremental_maintenances: stats.incremental_maintenances,
            files_inspected: stats.maintenance_files_inspected,
            files_relexed: stats.maintenance_files_relexed,
            files_removed: stats.maintenance_files_removed,
        },
    )
}

fn work_delta(before: Work, after: Work) -> Work {
    Work {
        module_loads: after.module_loads - before.module_loads,
        module_load_hits: after.module_load_hits - before.module_load_hits,
        parses: after.parses - before.parses,
        semantic: after.semantic - before.semantic,
        module_imports: after.module_imports - before.module_imports,
        module_import_hits: after.module_import_hits - before.module_import_hits,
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
        spelling_cache_hits: after.spelling_cache_hits - before.spelling_cache_hits,
        spelling_cache_misses: after.spelling_cache_misses - before.spelling_cache_misses,
    }
}

fn maintenance_delta(before: Maintenance, after: Maintenance) -> Maintenance {
    Maintenance {
        first_preparations: after.first_preparations - before.first_preparations,
        incremental_maintenances: after.incremental_maintenances - before.incremental_maintenances,
        files_inspected: after.files_inspected - before.files_inspected,
        files_relexed: after.files_relexed - before.files_relexed,
        files_removed: after.files_removed - before.files_removed,
    }
}

/// One `prepareRename` at `path`/`needle`, with the work it added.
fn measure(
    snapshot: &AnalysisSnapshot,
    path: &str,
    text: &str,
    needle: &str,
    occurrence: usize,
) -> (Option<lsp_types::PrepareRenameResponse>, Work, Maintenance) {
    let (before, before_maintenance) = work(snapshot);
    let answer = prepare_rename(
        snapshot,
        &file_uri(path),
        position_of(text, needle, occurrence),
    );
    let (after, after_maintenance) = work(snapshot);
    (
        answer,
        work_delta(before, after),
        maintenance_delta(before_maintenance, after_maintenance),
    )
}

// ---------------------------------------------------------------- success

/// The three provably local shapes answer from the anchor document alone: one
/// module load, no import scan, no other file's text, and no candidate-file
/// walk. The `useIt` control is the same question asked of a declaration an
/// export row sources: it legitimately needs the table, so it is asserted to
/// cost **more** (the fixture's shorthand document is a colon-brace candidate).
#[test]
fn a_provably_local_symbol_answers_from_its_own_document() {
    let snapshot = table(0);
    // A local shape proves the brace negative from its own document, so it
    // must not prepare the shared candidate generation — neither the first nor
    // a later request pays the project-wide lex.
    let before = snapshot.member_candidate_stats();
    let (first, _, _) = measure(&snapshot, LOCAL, LOCAL_TEXT, "helper", 0);
    assert!(first.is_some(), "the local symbol is renamable");
    let after = snapshot.member_candidate_stats();
    assert_eq!(
        after.first_preparations, before.first_preparations,
        "a local shape prepares no candidate generation"
    );
    assert_eq!(
        after.maintenance_files_relexed, before.maintenance_files_relexed,
        "and lexes no other table file"
    );

    // `loads` is the shape's **own** fixed cost: an in-file declaration is one
    // document; an import anchor also resolves its target, which is the anchor
    // resolution every rename already pays, not the safety probe.
    for (path, text, needle, loads) in [
        (LOCAL, LOCAL_TEXT, "helper", 1),
        (LOCAL, LOCAL_TEXT, "local", 1),
        (ALIASED, ALIASED_TEXT, "choose", 2),
    ] {
        let (answer, work, _) = measure(&snapshot, path, text, needle, 0);
        let answer = answer.expect("a local symbol is renamable");
        assert_eq!(
            placeholder(&answer),
            needle,
            "{needle}: the placeholder names the token the rename rewrites"
        );
        assert_eq!(
            work.module_loads, loads,
            "{needle}: the probe reads its own anchor and nothing else (got {work:?})"
        );
        assert_eq!(
            work.module_imports, 0,
            "{needle}: no import is resolved by a local shape (got {work:?})"
        );
        assert!(
            work.query_lex_files <= 1,
            "{needle}: at most the anchor document is lexed; a resident token cache may make it zero (got {work:?})"
        );
        assert_eq!(
            work.query_text_bytes, 0,
            "{needle}: no candidate text is read for a local shape (got {work:?})"
        );
        assert!(
            work.paths_materialized <= loads,
            "{needle}: no project-wide candidate set is walked for a local shape (got {work:?})"
        );
    }

    // The control: an exported declaration's edits can leave the document, but
    // only a file that spells the name can carry one. `useIt` is spelled in
    // this document alone, so the closure pays one document — not the table;
    // a far speller is read exactly when it exists (`BARREL`/`CONSUMER` are
    // covered by the barrel test below).
    let _ = measure(&snapshot, LOCAL, LOCAL_TEXT, "useIt", 0);
    let (answer, work, _) = measure(&snapshot, LOCAL, LOCAL_TEXT, "useIt", 0);
    assert!(answer.is_some(), "an exported declaration is renamable");
    assert_eq!(
        work.module_loads, 1,
        "the spelling closure reads the files that spell the name, not the table (got {work:?})"
    );
    assert!(
        work.paths_materialized < FIXTURE_FILES,
        "no project-wide candidate set is materialized for a full-chain export (got {work:?})"
    );
}

/// The answer does **not** grow with unrelated files: `N = 0/32/128/512` pays
/// the same query budget for the same local symbol, and no request — first or
/// hot — prepares the shared candidate generation or lexes another table file.
#[test]
fn unrelated_files_do_not_grow_the_local_prepare_budget() {
    let mut baseline: Option<Work> = None;
    for noise in [0usize, 32, 128, 512] {
        let snapshot = table(noise);
        let (answer, _first, first_maintenance) =
            measure(&snapshot, LOCAL, LOCAL_TEXT, "helper", 0);
        assert!(
            answer.is_some(),
            "N = {noise}: the local symbol is renamable"
        );
        assert_eq!(
            first_maintenance.first_preparations, 0,
            "N = {noise}: a local shape needs no first preparation"
        );
        assert_eq!(
            first_maintenance.files_relexed, 0,
            "N = {noise}: and lexes no other table file"
        );

        let (answer, hot, hot_maintenance) = measure(&snapshot, LOCAL, LOCAL_TEXT, "helper", 0);
        assert!(
            answer.is_some(),
            "N = {noise}: the hot request answers the same"
        );
        assert_eq!(
            hot_maintenance.first_preparations, 0,
            "N = {noise}: a hot request does not prepare"
        );
        assert_eq!(
            hot_maintenance.incremental_maintenances, 0,
            "N = {noise}: and does not maintain"
        );
        match baseline {
            None => baseline = Some(hot),
            Some(hot_0) => assert_eq!(
                hot, hot_0,
                "N = {noise}: the query budget must not move with the table"
            ),
        }
    }
}

/// The issue's original shape — one static `readonly` member declared once and
/// used twice — keeps answering its **three** files at every table size: the
/// safety probe's colon-brace scope is narrowed by the shared spelling index, so
/// the noise files' unplaced brace groups are not visited for a member they
/// never spell.
#[test]
fn a_fixed_member_answers_its_candidate_files_at_every_table_size() {
    for noise in [0usize, 32, 128, 512] {
        let snapshot = table(noise);
        // The generation's first preparation is its own line.
        let _ = measure(&snapshot, CONSTANTS, CONSTANTS_TEXT, "sampleKey", 0);
        let (answer, work, _) = measure(&snapshot, CONSTANTS, CONSTANTS_TEXT, "sampleKey", 0);
        assert!(answer.is_some(), "N = {noise}: the member is renamable");
        assert_eq!(
            work.module_loads, 3,
            "N = {noise}: the declaration and its two use files only (got {work:?})"
        );
        assert_eq!(
            work.module_imports, 0,
            "N = {noise}: no import-only table scan (got {work:?})"
        );
        assert_eq!(
            work.class_binding_files, 3,
            "N = {noise}: import bindings of the candidates only (got {work:?})"
        );
        assert_eq!(
            work.query_text_bytes,
            USE_A_TEXT.len() + USE_B_TEXT.len(),
            "N = {noise}: only the candidate files' text is read (got {work:?})"
        );
        // The same member asked from a **use site** pays the same candidate
        // scope: the narrow is the spelling intersection, so the project-wide
        // colon-brace list is not materialized either.
        let (answer, use_work, _) = measure(&snapshot, USE_A, USE_A_TEXT, "sampleKey", 0);
        assert!(answer.is_some(), "N = {noise}: the use site is renamable");
        assert_eq!(
            use_work.module_loads, 3,
            "N = {noise}: the use site reads the same three modules (got {use_work:?})"
        );
        assert!(
            use_work.paths_materialized <= 3,
            "N = {noise}: the use site visits the spelling intersection, not the brace list (got {use_work:?})"
        );
    }
}

/// The negative control: a **member** shape's candidate scope is the shared
/// spelling index, so a disabled generation falls back to the historical table
/// walk and the flat assertions above can fail. A local shape no longer needs
/// that generation at all: its brace negative is its own document's.
#[test]
fn with_the_generation_disabled_the_member_probe_walks_the_table() {
    let (_host, snapshot, _io) = table_with_io(32);
    let (_, enabled_local_work, _) = measure(&snapshot, LOCAL, LOCAL_TEXT, "helper", 0);
    let disabled = snapshot.with_member_candidate_limits(MemberCandidateLimits::new(0));
    let (answer, work, _) = measure(&disabled, CONSTANTS, CONSTANTS_TEXT, "sampleKey", 0);
    assert!(answer.is_some(), "the fallback still answers the member");
    assert!(
        work.module_loads > 32,
        "without a generation the member probe walks the table (got {work:?})"
    );
    let stats = disabled.member_candidate_stats();
    assert!(
        stats.disabled_lookups >= 1 || stats.budget_fallbacks >= 1,
        "the fallback is accounted for, not silent: {stats:?}"
    );

    // The disabled generation is the exact-walk oracle for **every** shape,
    // the local one included: it must answer the historical occurrence set
    // rather than share the candidate path's document-local proof.
    let (answer, work, _) = measure(&disabled, LOCAL, LOCAL_TEXT, "helper", 0);
    assert!(answer.is_some(), "the oracle still answers the local shape");
    assert!(
        work.module_loads > enabled_local_work.module_loads,
        "the disabled oracle walks more candidates than the document-local proof \
         (enabled={enabled_local_work:?}, disabled={work:?})"
    );
}

/// A **namespace/enum child** and an **object-literal property** are identities
/// no module-scope clause can name, so their reverse query must not enumerate
/// the table's import/export surface: an unrelated file is neither loaded nor
/// parsed for them, at any table size. Measured for
/// both `references` and `prepareRename`, cold and hot.
#[test]
fn a_qualified_member_and_a_property_do_not_walk_the_table() {
    for noise in [0usize, 32, 128, 512] {
        let snapshot = table(noise);
        for (path, text, needle) in [
            (STATUS, STATUS_TEXT, "Unpaid"),
            (OPTIONS, OPTIONS_TEXT, "pick"),
        ] {
            // Warm the candidate generation: its line is reported separately.
            let _ = references(
                &snapshot,
                &file_uri(path),
                position_of(text, needle, 0),
                true,
            );
            let (before, _) = work(&snapshot);
            let locations = references(
                &snapshot,
                &file_uri(path),
                position_of(text, needle, 0),
                true,
            );
            let (after, _) = work(&snapshot);
            let cold = work_delta(before, after);
            assert!(
                !locations.is_empty(),
                "N = {noise} {needle}: the identity has its declaration"
            );
            assert_eq!(
                cold.module_loads, 1,
                "N = {noise} {needle}: references loads the declaring document only (got {cold:?})"
            );
            assert_eq!(
                cold.parses, 0,
                "N = {noise} {needle}: no other file is parsed for the walk (got {cold:?})"
            );
            assert_eq!(
                cold.module_imports, 0,
                "N = {noise} {needle}: no import-only table scan (got {cold:?})"
            );

            let (answer, prepare_work, _) = measure(&snapshot, path, text, needle, 0);
            assert!(answer.is_some(), "N = {noise} {needle}: prepare answers");
            assert_eq!(
                prepare_work.module_loads, 1,
                "N = {noise} {needle}: prepare loads the declaring document only (got {prepare_work:?})"
            );
            assert_eq!(
                prepare_work.parses, 0,
                "N = {noise} {needle}: prepare parses no other file (got {prepare_work:?})"
            );
            assert_eq!(
                prepare_work.module_imports, 0,
                "N = {noise} {needle}: prepare resolves no table import (got {prepare_work:?})"
            );
        }
    }
}

// ---------------------------------------------------------------- refusals

/// An SDK-owned declaration is refused in every table state, and the refusal is
/// the declaration's ownership — the anchor file answers it, no project file is
/// read, and the budget does not move with `N`.
#[test]
fn an_sdk_owned_declaration_is_refused_without_project_work() {
    let mut baseline: Option<Work> = None;
    for noise in [0usize, 32, 128, 512] {
        let fixture = SdkFixture::kit_import();
        let io = fixture.mem_io();
        for index in 0..noise {
            io.add_file(
                fixture.project_path(format!("entry/src/main/ets/noise/noise_{index}.ets")),
                noise_text(index),
            );
        }
        let sdk = Arc::new(SdkModel::load(
            io.as_ref(),
            fixture.sdk_root().to_path_buf(),
        ));
        let project = {
            let mut model = project().as_ref().clone();
            model.root = fixture.project_root().to_path_buf();
            model.workspace_uri = path_to_uri(fixture.project_root());
            model.modules = vec![ModuleModel {
                name: "entry".to_string(),
                root: fixture.project_root().join("entry"),
                source_root: fixture.project_root().join("entry/src/main/ets"),
                language: LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }];
            model.config_digest = "n857-sdk-refusal".to_string();
            Arc::new(model)
        };
        let mut host = AnalysisHost::with_loader_io(project, sdk, io);
        let load = host.preload_project();
        assert!(
            !load.report.truncated && load.report.failures.is_empty(),
            "N = {noise}: the SDK fixture must preload whole: {:?}",
            load.report.failures
        );
        let snapshot = host.snapshot();
        let declaration_uri =
            path_to_uri(&fixture.sdk_path("openharmony/ets/api/@ohos.ability.d.ts"));
        let text = "export declare const ability: number;\n";
        assert!(
            snapshot
                .known_paths()
                .contains(&fixture.project_path(PAGE_REL)),
            "N = {noise}: the page is in the table"
        );
        let (answer, work, _) = measure(&snapshot, declaration_uri.as_str(), text, "ability", 0);
        assert_eq!(
            answer, None,
            "N = {noise}: an SDK-owned declaration is never advertised"
        );
        assert_eq!(
            work.module_imports, 0,
            "N = {noise}: no project import is resolved for the refusal (got {work:?})"
        );
        assert_eq!(
            work.query_lex_files, 0,
            "N = {noise}: no project file is lexed for the refusal (got {work:?})"
        );
        match baseline {
            None => baseline = Some(work),
            Some(first) => assert_eq!(
                work, first,
                "N = {noise}: the refusal's budget must not move with the table"
            ),
        }
    }
}

/// The value-export route is decided by the anchor's declaring file, so a
/// member a value publishes answers `None` without a token of the table being
/// read; the object-property route has the same declaring-file shape, and a
/// property no route reaches stays renamable at one document's cost.
#[test]
fn the_every_state_routes_refuse_before_the_project_walk() {
    let snapshot = table(64);
    // Both routes are declaring-file questions, so no warm-up is needed: the
    // measured request must not touch the candidate generation at all.
    let (answer, work, _) = measure(&snapshot, BOX, BOX_TEXT, "run", 0);
    assert_eq!(answer, None, "the value-export route refuses the member");
    assert_eq!(
        work.module_imports, 0,
        "the value route is a declaring-file question (got {work:?})"
    );

    let (answer, work, _) = measure(&snapshot, OPTIONS, OPTIONS_TEXT, "pick", 0);
    assert!(
        answer.is_some(),
        "the property of a local literal is renamable"
    );
    assert_eq!(
        work.module_imports, 0,
        "the property route is a declaring-file question (got {work:?})"
    );
    assert_eq!(
        work.module_loads, 1,
        "and costs one document (got {work:?})"
    );
}

// ---------------------------------------------------------------- oracle

/// The answer `prepareRename` advertises must be the answer the exact walk
/// advertises, for every shape: the candidate scope may only cost work, never
/// an answer or a refusal. The oracle builds the same fixture twice through the
/// public budget entry (default vs zero) and compares `prepareRename` and
/// `rename`.
#[test]
fn the_candidate_scope_matches_the_exact_full_table_oracle() {
    let exact = {
        let (_host, snapshot, _io) = table_with_io(8);
        snapshot.with_member_candidate_limits(MemberCandidateLimits::new(0))
    };
    let indexed = table(8);

    for (path, text, needle) in [
        (CONSTANTS, CONSTANTS_TEXT, "sampleKey"),
        (USE_A, USE_A_TEXT, "sampleKey"),
        (LOCAL, LOCAL_TEXT, "helper"),
        (LOCAL, LOCAL_TEXT, "local"),
        (LOCAL, LOCAL_TEXT, "useIt"),
        (ALIASED, ALIASED_TEXT, "choose"),
        (BARREL, BARREL_TEXT, "SearchPage"),
        (PAGE, PAGE_TEXT, "SearchPage"),
        (STATUS, STATUS_TEXT, "Unpaid"),
        (OPTIONS, OPTIONS_TEXT, "pick"),
        (BOX, BOX_TEXT, "run"),
        (SHORTHAND, SHORTHAND_TEXT, "SearchPage"),
    ] {
        let uri = file_uri(path);
        let position = position_of(text, needle, 0);
        let indexed_prepare = prepare_rename(&indexed, &uri, position);
        let exact_prepare = prepare_rename(&exact, &uri, position);
        assert_eq!(
            indexed_prepare, exact_prepare,
            "{needle} in {path}: the advertised answer is the exact one"
        );
        let indexed_rename = rename(&indexed, &uri, position, "renamed");
        let exact_rename = rename(&exact, &uri, position, "renamed");
        assert_eq!(
            indexed_rename, exact_rename,
            "{needle} in {path}: the edit set is the exact one"
        );
        // The two entry points agree: a shape `prepareRename` advertises must be
        // one `rename` answers, and a shape it refuses must be one `rename`
        // refuses.
        assert_eq!(
            indexed_prepare.is_some(),
            indexed_rename
                .as_ref()
                .map(|edit| edit.is_some())
                .unwrap_or(false),
            "{needle} in {path}: prepare and rename agree"
        );
    }

    // The oracle is a genuinely different computation, not the candidate path
    // under another name: with the generation disabled the unknown-spelling
    // full-chain shape walks the table's importers.
    let (answer, work, _) = measure(&exact, LOCAL, LOCAL_TEXT, "useIt", 0);
    assert!(answer.is_some(), "the oracle answers the exported shape");
    assert!(
        work.module_loads > 8,
        "the disabled oracle walks the table for a full-chain shape (got {work:?})"
    );

    // The cross-file shorthand is refused by **both** entry points in both
    // table states: the veto reads the round's own occurrence set, so the far
    // document must be reached for the refusal to fire.
    let shorthand_uri = file_uri(SHORTHAND);
    let position = position_of(SHORTHAND_TEXT, "SearchPage", 0);
    assert_eq!(
        prepare_rename(&exact, &shorthand_uri, position),
        None,
        "the unplaced shorthand is not advertised by the exact walk"
    );
    assert_eq!(
        prepare_rename(&indexed, &shorthand_uri, position),
        None,
        "the unplaced shorthand is not advertised by the candidate scope"
    );
}

// ---------------------------------------------------------------- lifecycle

/// An over-budget generation is never installed, and a rename request must not
/// read it: the member shape answers from its lexical spelling scope and still
/// equals the exact walk, without allocating the oversized generation (issue
/// 's memory contract: a query under memory pressure stays bounded).
#[test]
fn an_over_budget_generation_is_never_read_by_prepare() {
    let (_host, snapshot, _io) = table_with_io(8);
    let budgeted = snapshot.with_member_candidate_limits(MemberCandidateLimits::new(1));
    let (answer, work, _) = measure(&budgeted, CONSTANTS, CONSTANTS_TEXT, "sampleKey", 0);
    assert!(answer.is_some(), "the bounded request answers the member");
    let stats = budgeted.member_candidate_stats();
    assert_eq!(
        stats.resident_bytes, 0,
        "no oversized generation is kept resident: {stats:?}"
    );
    assert_eq!(
        work.lookups, 0,
        "the request never read a generation it could not use (got {work:?})"
    );
    let exact = {
        let (_host, reference, _io) = table_with_io(8);
        measure(&reference, CONSTANTS, CONSTANTS_TEXT, "sampleKey", 0).0
    };
    assert_eq!(
        answer, exact,
        "the lexical scope answers exactly what the exact walk answers"
    );
}

/// A dependency (and module-graph) change re-keys the candidate generation: a
/// new use file enters the domain, the old snapshot keeps its own answer, and
/// the new one answers with one more candidate file — never the whole table.
#[test]
fn a_dependency_change_refreshes_the_candidate_domain() {
    let (mut host, first, io) = table_with_io(4);
    let _ = measure(&first, CONSTANTS, CONSTANTS_TEXT, "sampleKey", 0);
    let (answer, work, _) = measure(&first, CONSTANTS, CONSTANTS_TEXT, "sampleKey", 0);
    assert!(answer.is_some());
    assert_eq!(
        work.module_loads, 3,
        "the declaration and its two use files (got {work:?})"
    );

    io.add_file(
        "/n857/project/entry/src/main/ets/use_c.ets",
        "import { NameConstants } from './constants';\nexport function third(): string {\n  return NameConstants.sampleKey;\n}\n",
    );
    host.set_project(project())
        .expect("the project generation publishes");
    let load = host.preload_project();
    assert!(
        !load.report.truncated && load.report.failures.is_empty(),
        "the extended project preloads whole: {:?}",
        load.report.failures
    );
    let second = host.snapshot();
    assert!(
        second
            .known_paths()
            .contains(&PathBuf::from("/n857/project/entry/src/main/ets/use_c.ets")),
        "the new use file entered the table"
    );

    // The old snapshot keeps its own answer and its own generation.
    let (old_answer, old_work, _) = measure(&first, CONSTANTS, CONSTANTS_TEXT, "sampleKey", 0);
    assert!(old_answer.is_some(), "the old snapshot still answers");
    assert_eq!(old_work.module_loads, 3, "and still reads three modules");

    let (answer, work, _) = measure(&second, CONSTANTS, CONSTANTS_TEXT, "sampleKey", 0);
    assert!(answer.is_some(), "the refreshed generation answers");
    assert_eq!(
        work.module_loads, 4,
        "the new use file joined the candidate domain, not the whole table (got {work:?})"
    );
}

/// Closing an overlaid document must drop the proof its text carried: the
/// rename probe holds no cached spelling proof, so the next request follows the
/// published text again and prepares no generation on the way.
#[test]
fn closing_the_document_drops_its_proof() {
    let (mut host, _published, _io) = table_with_io(4);
    let uri = file_uri(LOCAL);
    let path = PathBuf::from(LOCAL);
    // The overlay turns the local function's use into an **unplaced shorthand**
    // in the same document: the veto must fire for the overlay text.
    let overlay = format!("{LOCAL_TEXT}const damaged = {{ a: : {{ helper }} }};\n");
    host.open(Document::from_path(uri.clone(), &path, 1, &overlay));
    let overlaid = host.snapshot();
    // The first request builds the generation for this revision.
    let _ = measure(&overlaid, LOCAL, &overlay, "helper", 0);
    let (answer, work, _) = measure(&overlaid, LOCAL, &overlay, "helper", 0);
    assert_eq!(
        answer, None,
        "the overlay's unplaced shorthand refuses the rename"
    );
    assert_eq!(
        work.module_loads, 1,
        "the refusing answer still pays one document (got {work:?})"
    );

    assert!(host.close(&uri), "the document closes");
    let closed = host.snapshot();
    let (answer, work, maintenance) = measure(&closed, LOCAL, LOCAL_TEXT, "helper", 0);
    assert!(
        answer.is_some(),
        "the published text answers again once the overlay is gone"
    );
    assert_eq!(
        maintenance.incremental_maintenances, 0,
        "no generation is re-keyed because none is consulted"
    );
    assert_eq!(
        work.module_loads, 1,
        "the published answer still pays one document (got {work:?})"
    );
    // The old overlay snapshot keeps its own refusing answer.
    let (old_answer, _, _) = measure(&overlaid, LOCAL, &overlay, "helper", 0);
    assert_eq!(old_answer, None, "the overlay snapshot is not rewritten");
}

/// The full-chain spelling closure reaches the alias chain: a token spelled
/// only as the barrel's published alias (`Search`, never `SearchPage`) still
/// contributes its veto. The alias-only shorthand file is read because the
/// barrel's clause taught the closure the alias — without that step the rename
/// would answer and leave the damaged shorthand unreviewed.
#[test]
fn an_export_alias_chain_reaches_the_alias_importers() {
    let refused = alias_chain_table(8, true);
    let (answer, work, _) = measure(&refused, ALIAS_BARREL, ALIAS_BARREL_TEXT, "SearchPage", 0);
    assert_eq!(
        answer, None,
        "the alias-only consumer's unplaced shorthand refuses the rename (work {work:?})"
    );

    let answered = alias_chain_table(8, false);
    let (answer, _, _) = measure(&answered, ALIAS_BARREL, ALIAS_BARREL_TEXT, "SearchPage", 0);
    let answer = answer.expect("without the shorthand the barrel export is renamable");
    assert_eq!(
        placeholder(&answer),
        "SearchPage",
        "the placeholder names the declaration token, not the alias"
    );
}

/// The full-chain closure is flat in the table's size and never prepares the
/// project-wide candidate generation: `N = 0/32/128/512` unrelated files pay
/// the same number of module loads, and the first preparation line stays put.
/// The alias chain is reached without the colon-brace set, which is the
/// `SearchPage`-shape tail records.
#[test]
fn a_barrel_export_closes_over_its_spellers_at_every_table_size() {
    let mut baseline: Option<Work> = None;
    for noise in [0, 32, 128, 512] {
        let snapshot = alias_chain_table(noise, false);
        let (answer, work, maintenance) =
            measure(&snapshot, ALIAS_BARREL, ALIAS_BARREL_TEXT, "SearchPage", 0);
        assert!(answer.is_some(), "N = {noise}: the barrel export answers");
        assert_eq!(
            maintenance.first_preparations, 0,
            "N = {noise}: the full-chain shape never prepares the candidate generation (work {work:?})"
        );
        assert_eq!(
            work.module_imports, 0,
            "N = {noise}: the closure resolves no table import (got {work:?})"
        );
        match baseline {
            None => baseline = Some(work),
            Some(expected) => assert_eq!(
                work, expected,
                "N = {noise}: the closure reads the same spellers at every table size"
            ),
        }
    }
    let work = baseline.expect("N = 0 ran");
    assert!(
        work.module_loads <= 8,
        "the closure reads the fixture's spellers, not the table (got {work:?})"
    );
}

/// Closing an overlay drops the alias proof its text carried: the closure is a
/// pure function of the current published inputs, so the next request follows
/// the published text again. A cancelled request answers nothing instead of a
/// proof built before the cancellation.
#[test]
fn the_alias_closure_is_not_reused_after_close_or_cancel() {
    let io = register_with(4, false);
    io.add_file(ALIAS_BARREL, ALIAS_BARREL_TEXT)
        .add_file(ALIAS_CONSUMER, ALIAS_CONSUMER_TEXT);
    let mut host = host_with(project(), Arc::clone(&io));
    let load = host.preload_project();
    assert!(
        !load.report.truncated && load.report.failures.is_empty(),
        "the close fixture preloads whole: {:?}",
        load.report.failures
    );
    let uri = file_uri(ALIAS_SHORTHAND);
    let path = PathBuf::from(ALIAS_SHORTHAND);
    // The overlay adds the unplaced shorthand under the alias spelling.
    let overlay =
        "import { Search } from './alias_barrel';\nconst damaged = { a: : { Search } };\n";
    host.open(Document::from_path(uri.clone(), &path, 1, overlay));
    let overlaid = host.snapshot();
    let (answer, _, _) = measure(&overlaid, ALIAS_BARREL, ALIAS_BARREL_TEXT, "SearchPage", 0);
    assert_eq!(
        answer, None,
        "the overlay's alias shorthand refuses the barrel export"
    );

    assert!(host.close(&uri), "the overlay closes");
    let closed = host.snapshot();
    let (answer, work, _) = measure(&closed, ALIAS_BARREL, ALIAS_BARREL_TEXT, "SearchPage", 0);
    assert!(
        answer.is_some(),
        "the published inputs answer again once the overlay is gone (work {work:?})"
    );

    let token = arkts_lsp::cancel::CancelToken::new();
    token.cancel();
    let cancelled = closed.with_cancellation(token);
    let answer = prepare_rename(
        &cancelled,
        &file_uri(ALIAS_BARREL),
        position_of(ALIAS_BARREL_TEXT, "SearchPage", 0),
    );
    assert_eq!(
        answer, None,
        "a cancelled request must not answer from a proof it can no longer re-derive"
    );
}

/// The lexical spelling scope is cached for one revision: the second request
/// on the same revision pays no table text scan, while any edit moves the view
/// key and makes the next request re-derive the scope once.
#[test]
fn the_spelling_scope_cache_is_revision_keyed() {
    let (mut host, snapshot, _io) = table_with_io(8);
    let (_, first, _) = measure(&snapshot, BARREL, BARREL_TEXT, "SearchPage", 0);
    assert!(
        first.spelling_cache_misses >= 1,
        "the first request scans the table's text once (got {first:?})"
    );
    let (_, hot, _) = measure(&snapshot, BARREL, BARREL_TEXT, "SearchPage", 0);
    assert_eq!(
        hot.spelling_cache_misses, 0,
        "the second request on the same revision scans nothing (got {hot:?})"
    );
    assert!(
        hot.spelling_cache_hits >= 1,
        "and is answered from the revision cache (got {hot:?})"
    );

    host.open(Document::from_path(
        file_uri(BARREL),
        Path::new(BARREL),
        2,
        format!("{BARREL_TEXT}\n// edit\n"),
    ));
    let edited = host.snapshot();
    let (_, after, _) = measure(&edited, BARREL, BARREL_TEXT, "SearchPage", 0);
    assert!(
        after.spelling_cache_misses >= 1,
        "a new revision re-derives the lexical scope (got {after:?})"
    );
}

/// A **default export** target has no spelling the closure can name: every
/// default import binds an arbitrary local name, so the consumers never write
/// the declaration's spelling. `prepareRename` must therefore take the exact
/// occurrence walk for a named default declaration, `export default x` and a
/// barrel's `export { X as default }` alike — a far default-import shorthand
/// refuses it exactly as `rename` refuses the same shape, and the disabled
/// oracle answers the same.
#[test]
fn a_default_export_target_answers_the_exact_occurrence_walk() {
    for shape in [
        DefaultShape::Named,
        DefaultShape::Reference,
        DefaultShape::Barrel,
        DefaultShape::MultiHop,
    ] {
        let (path, needle) = shape.anchor();
        let text = match shape {
            DefaultShape::Named => DEFAULT_LIB_TEXT,
            DefaultShape::Reference => DEFAULT_REF_LIB_TEXT,
            DefaultShape::Barrel | DefaultShape::MultiHop => DEFAULT_BARREL_LIB_TEXT,
        };
        let refused = default_export_table(shape, true);
        let (answer, work, _) = measure(&refused, path, text, needle, 0);
        let renamed = rename(
            &refused,
            &file_uri(path),
            position_of(text, needle, 0),
            "renamed",
        );
        assert_eq!(
            answer, None,
            "{shape:?}: the far default-import shorthand refuses the rename \
             (rename {renamed:?}, work {work:?})"
        );
        assert!(
            matches!(renamed, Ok(None)),
            "{shape:?}: rename answers no edit for the same shape (got {renamed:?})"
        );
        assert!(
            work.module_loads > 8,
            "{shape:?}: the fallback walks the table's importers (got {work:?})"
        );

        // A fresh host: `with_member_candidate_limits(0)` mutates the shared
        // cell, so deriving the oracle from the request's snapshot would also
        // disable the request's own path on a later query.
        let exact = default_export_table(shape, true)
            .with_member_candidate_limits(MemberCandidateLimits::new(0));
        let answer = prepare_rename(&exact, &file_uri(path), position_of(text, needle, 0));
        assert_eq!(
            answer, None,
            "{shape:?}: the disabled oracle refuses the same default shape"
        );

        // Without the far shorthand the declaration is renamable, and the exact
        // fallback still rewrites every default importer (the barrel and its
        // clause included).
        let answered = default_export_table(shape, false);
        let (answer, _, _) = measure(&answered, path, text, needle, 0);
        assert!(
            answer.is_some(),
            "{shape:?}: a default export without the far shorthand is renamable"
        );
        let renamed = rename(
            &answered,
            &file_uri(path),
            position_of(text, needle, 0),
            "renamed",
        );
        let edit = renamed
            .expect("the shape is answerable")
            .expect("the rename edits at least the declaration");
        assert_eq!(
            edit.changes.as_ref().map(std::collections::HashMap::len),
            Some(shape.edited_documents()),
            "{shape:?}: the declaration and every default importer are rewritten"
        );
    }
}

// ---------------------------------------------------------------- helpers

fn placeholder(answer: &lsp_types::PrepareRenameResponse) -> String {
    match answer {
        lsp_types::PrepareRenameResponse::RangeWithPlaceholder { placeholder, .. } => {
            placeholder.clone()
        }
        other => panic!("expected a range with placeholder, got {other:?}"),
    }
}

/// A configuration move (a source root's `ParseConfig`) is not a fallback: the
/// answer survives it, the local shape still costs one document, and no
/// generation has to be re-keyed because the rename probe never read one.
#[test]
fn a_configuration_move_does_not_change_the_local_answer() {
    let (mut host, first, _io) = table_with_io(8);
    let (answer, _, _) = measure(&first, LOCAL, LOCAL_TEXT, "helper", 0);
    assert!(answer.is_some());

    let root = first
        .source_root_for_path(Path::new(LOCAL))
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
        second.parse_config_for_path(Path::new(LOCAL)),
        first.parse_config_for_path(Path::new(LOCAL)),
        "the source-root ParseConfig moved"
    );
    let before = second.member_candidate_stats();
    let _ = measure(&second, LOCAL, LOCAL_TEXT, "helper", 0);
    let (answer, work, _) = measure(&second, LOCAL, LOCAL_TEXT, "helper", 0);
    let after = second.member_candidate_stats();
    assert!(answer.is_some(), "the configured snapshot answers");
    assert_eq!(
        work.module_loads, 1,
        "a local shape still pays one document after the config move (got {work:?})"
    );
    assert_eq!(
        after.incremental_maintenances, before.incremental_maintenances,
        "no generation maintenance is needed for a document-local proof"
    );
    assert_eq!(
        after.conservative_fallbacks, before.conservative_fallbacks,
        "the configuration move is not a fallback"
    );
}
