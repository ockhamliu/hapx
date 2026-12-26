//! the **scan scope** of the navigation occurrence query.
//!
//! `definition` needs the anchor symbol's *declaration set* — one occurrence per
//! declaration of a merged group — and `documentHighlight` needs the anchor's
//! *own document*. Both used to be answered by the same whole-project reverse
//! query: `Navigation::occurrences` walked `snapshot.known_paths()`, loaded every
//! published file, resolved every import/export row, and (for an SDK
//! declaration) re-asked the ambient bare-name question in every file; the
//! feature layer then dropped the occurrences it did not want. The answer was
//! right, and a subset of it was the only part read.
//!
//! The cost was not: on a preloaded project (roadmap R1 — `known_paths` holds
//! every published input, not only the open documents) a declaration-only jump
//! paid for a scan of the whole table. These tests measure that with the
//! repository's own seam — [`QueryCounters`]' `ModuleGraphLoad` counter, which
//! counts the graph's per-file load (parse, `ItemTree`, `DefMap`, binder) — and
//! pin that the two features' load counts **do not grow with the number of
//! unrelated published files**, while their answers stay the complete ones.
//!
//! The counter is the right quantity: `ModuleGraph::load` is exactly the entry a
//! per-file enumeration pays, and a file whose tokens the scan reads is a file
//! the scan loaded. A query that walks the table and then drops its answer
//! cannot hide here — the loads happened.
//!
//! Coverage: success (cross-file declaration jump, self jump, in-file highlight,
//! the overload/merged declaration group, a cross-file re-export chain); boundary
//! (unrelated-file growth, a same-file symbol, shadowing, UTF-16 columns, an
//! open-document overlay over a published input); failure (an unresolved import
//! binding still answers its in-file anchor); cleanup (a fresh snapshot over an
//! edited declaring file answers the new declaration set, the old snapshot keeps
//! answering its own, and a repeated query costs exactly what the first one cost
//! — there is no cross-request semantic cache in this batch, that is 's
//! separate scope).
//!
//! Depends on: `analysis::query`, `analysis::snapshot`, `base_db::MemLoaderIo`,
//! `features::{definition, highlight, references, rename}`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::member_candidates::MemberCandidateLimits;
use arkts_lsp::analysis::module_graph::ModuleGraph;
use arkts_lsp::analysis::query::{QueryKind, QueryStat};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{InputTransaction, MemLoaderIo};
use arkts_lsp::features::definition::definitions;
use arkts_lsp::features::highlight::document_highlight;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{prepare_rename, rename};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::coords::location_in;
use arkts_lsp_test_support::coords::position_of;
use arkts_lsp_test_support::coords::range_of;
use arkts_lsp_test_support::protocol::uri_of;
use arkts_lsp_test_support::sdk_fixture::SdkFixture;
use arkts_lsp_test_support::snapshot::host_with;

// ---------------------------------------------------------------- fixture

const ROOT: &str = "/n225/project";
const ETS: &str = "/n225/project/entry/src/main/ets";
const MAIN: &str = "/n225/project/entry/src/main/ets/main.ets";
const LIB: &str = "/n225/project/entry/src/main/ets/lib.ets";
const BARREL: &str = "/n225/project/entry/src/main/ets/barrel.ets";
const RELAY: &str = "/n225/project/entry/src/main/ets/relay.ets";
const ALIASED_MAIN_TEXT: &str =
    "import { Final } from './barrel';\nexport const value = new Final();\n";
const ALIASED_LIB_TEXT: &str = "export class Original {}\n";
const ALIASED_RELAY_TEXT: &str = "export { Original as First } from './lib';\n";
const ALIASED_BARREL_TEXT: &str = "export { First as Final } from './relay';\n";

/// The symbol's declaration: a same-scope `function` overload group (three
/// declarations, one identity) whose every declaration is part of the answer
/// `definition` must report in full.
const LIB_TEXT: &str = "\
export function pick(value: number): number;
export function pick(value: string): string;
export function pick(value: number | string): number | string {
  return value;
}
";

/// The importer: one named import, an in-file use, and a same-named **local**
/// that shadows the import inside its own scope (the boundary case — the shadow
/// is not an occurrence of the imported symbol).
const MAIN_TEXT: &str = "\
import { pick } from './barrel';
export function run(): number | string {
  return pick(1);
}
export function shadow(pick: string): string {
  return pick;
}
";

/// The re-export chain the declaration reaches the anchor through:
/// `main` imports the **barrel**, the barrel re-exports from `relay`, and the
/// relay re-exports from the declaring `lib`. A scan that stops at the first hop
/// answers a wrong identity.
const BARREL_TEXT: &str = "export { pick } from './relay';\n";
const RELAY_TEXT: &str = "export { pick } from './lib';\n";

fn noise_path(index: usize) -> PathBuf {
    PathBuf::from(format!("{ETS}/noise/noise_{index}.ets"))
}

fn noise_text(index: usize) -> String {
    format!("export const noise_{index} = {index};\n")
}

fn main_uri() -> String {
    path_to_uri(Path::new(MAIN))
}

fn lib_uri() -> String {
    path_to_uri(Path::new(LIB))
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
        config_digest: "n225-navigation-scan-scope".to_string(),
    })
}

/// Register the table's texts in the recording provider: the declaring `lib`,
/// the `relay`/`barrel` re-export chain, and `noise` **unrelated** files that
/// nothing imports.
fn register(noise: usize, lib_text: &str) -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, MAIN_TEXT)
        .add_file(LIB, lib_text)
        .add_file(RELAY, RELAY_TEXT)
        .add_file(BARREL, BARREL_TEXT);
    for index in 0..noise {
        io.add_file(noise_path(index), noise_text(index));
    }
    io
}

/// The hermetic table the measurements run over, built the way the server builds
/// it: the project is **preloaded** (`preload_project`, roadmap R1), so
/// `known_paths()` holds every published source file — the declaring `lib`, the
/// re-export chain, and every unrelated `noise` file.
///
/// A complete preload is also the precondition `rename` needs before it may
/// leave the anchor's document, so the same table measures the *unchanged*
/// reverse query's whole-table semantics.
fn table(noise: usize) -> (Arc<MemLoaderIo>, AnalysisSnapshot) {
    table_with(noise, LIB_TEXT)
}

fn table_with(noise: usize, lib_text: &str) -> (Arc<MemLoaderIo>, AnalysisSnapshot) {
    let io = register(noise, lib_text);
    let mut host = host_with(project(), io.clone());
    host.open(Document::from_path(
        main_uri(),
        Path::new(MAIN),
        1,
        MAIN_TEXT,
    ));
    let load = host.preload_project();
    assert!(
        !load.report.truncated,
        "the preload walk covers the whole fixture"
    );
    assert!(
        load.report.failures.is_empty(),
        "the hermetic table preloads without failures: {:?}",
        load.report.failures
    );
    assert!(
        host.project_inputs_complete(),
        "the preloaded table is complete, so rename may leave the anchor document"
    );
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.known_paths().len(),
        noise + 4,
        "the table holds main, lib, relay, barrel and every unrelated published file"
    );
    (io, snapshot)
}

fn aliased_reexport_table(noise: usize) -> AnalysisSnapshot {
    const OTHER: &str = "/n225/project/entry/src/main/ets/other.ets";
    const OTHER_TEXT: &str = "export const other = 1;\n";
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, ALIASED_MAIN_TEXT)
        .add_file(LIB, ALIASED_LIB_TEXT)
        .add_file(RELAY, ALIASED_RELAY_TEXT)
        .add_file(BARREL, ALIASED_BARREL_TEXT)
        .add_file(OTHER, OTHER_TEXT);
    for index in 0..noise {
        io.add_file(
            noise_path(index),
            format!(
                "import {{ other as other_{index} }} from './other';\n\
                 export const value_{index} = other_{index};\n"
            ),
        );
    }
    let mut host = host_with(project(), io);
    host.open(Document::from_path(
        main_uri(),
        Path::new(MAIN),
        1,
        ALIASED_MAIN_TEXT,
    ));
    let load = host.preload_project();
    assert!(load.report.failures.is_empty());
    assert!(host.project_inputs_complete());
    host.snapshot()
}

// -------------------------------------------------------------- counters

/// The graph's per-file load counter. A request is an execution when the
/// module shell must be built and a hit when a request-local or cross-request
/// memo answers; both forms still belong to the query's logical scan scope.
fn loads(snapshot: &AnalysisSnapshot) -> QueryStat {
    snapshot
        .query_counters()
        .snapshot_of(QueryKind::ModuleGraphLoad)
}

/// Run `query` and return its answer with the logical module-load requests and
/// provider reads it added. Physical rebuild counts are asserted by the cache
/// tests; this helper keeps feature tests about scan scope.
fn cost<T>(snapshot: &AnalysisSnapshot, query: impl FnOnce() -> T) -> (T, usize, usize) {
    let before_loads = loads(snapshot);
    let before_cache_hits = snapshot.query_counters().module_graph_cache_hits();
    let before_reads = snapshot.provider_reads();
    let answer = query();
    let after_loads = loads(snapshot);
    (
        answer,
        after_loads.executions + snapshot.query_counters().module_graph_cache_hits()
            - before_loads.executions
            - before_cache_hits,
        snapshot.provider_reads() - before_reads,
    )
}

/// What one table size answers for the two queries under measurement, plus the
/// work each of them paid for.
#[derive(Debug)]
struct Measured {
    definition: Vec<lsp_types::Location>,
    definition_loads: usize,
    definition_reads: usize,
    highlights: Vec<lsp_types::DocumentHighlight>,
    highlight_loads: usize,
    highlight_reads: usize,
}

/// Measure `definition` and `documentHighlight` at the `pick` binding token of
/// `main.ets` over a table of `noise` unrelated published files.
fn measure(noise: usize) -> Measured {
    let (_io, snapshot) = table(noise);
    let position = position_of(MAIN_TEXT, "pick", 0);
    let uri = main_uri();
    // A fresh request context per query — the server's own shape. The shared
    // module shell cache removes rebuilds without changing the scope.
    let (definition, definition_loads, definition_reads) =
        cost(&snapshot, || definitions(&snapshot, &uri, position));
    let (highlights, highlight_loads, highlight_reads) =
        cost(&snapshot, || document_highlight(&snapshot, &uri, position));
    Measured {
        definition,
        definition_loads,
        definition_reads,
        highlights,
        highlight_loads,
        highlight_reads,
    }
}

// ---------------------------------------------------------------- success

/// A named re-export can change spelling at every hop. The scoped fallback
/// follows those exported aliases through the resident lexical index, answers
/// the same locations as the disabled-index full-table oracle, and does not
/// lower unrelated files merely because they contain other import/export
/// clauses.
#[test]
fn an_aliased_reexport_chain_is_candidate_scoped_and_exact() {
    const NOISE: usize = 64;
    let scoped = aliased_reexport_table(NOISE);
    let oracle =
        aliased_reexport_table(NOISE).with_member_candidate_limits(MemberCandidateLimits::new(0));
    let uri = main_uri();
    let position = position_of(ALIASED_MAIN_TEXT, "Final", 1);

    let (scoped_locations, scoped_loads, scoped_reads) =
        cost(&scoped, || references(&scoped, &uri, position, true));
    let (oracle_locations, oracle_loads, oracle_reads) =
        cost(&oracle, || references(&oracle, &uri, position, true));

    assert_eq!(
        scoped_locations, oracle_locations,
        "the scoped answer must equal the exact full-table walk"
    );
    assert!(
        scoped_locations
            .iter()
            .any(|location| location.uri.as_str() == uri),
        "the alias chain reaches the main-module import and use: {scoped_locations:?}"
    );
    assert_eq!(
        scoped_reads, 0,
        "the scoped query performs no provider read"
    );
    assert_eq!(
        oracle_reads, 0,
        "the disabled-index oracle also reads only published inputs"
    );
    assert!(
        scoped_loads <= 4,
        "the alias closure lowers only the four chain files, not the {NOISE} \
         unrelated clause-bearing files: {scoped_loads}"
    );
    assert!(
        oracle_loads >= scoped_loads + NOISE,
        "the control must actually take the whole-table clause walk: \
         scoped={scoped_loads}, oracle={oracle_loads}"
    );
}

/// A file can spell an earlier alias in its body and a later alias in its
/// import clause. Missing the second spelling because the first candidate check
/// failed would silently drop the importer.
#[test]
fn body_spelling_of_one_alias_does_not_hide_a_later_clause_spelling() {
    const IMPL: &str = "/n225/project/entry/src/main/ets/alias_impl.ets";
    const RELAY_FILE: &str = "/n225/project/entry/src/main/ets/alias_relay.ets";
    const CONSUMER: &str = "/n225/project/entry/src/main/ets/alias_consumer.ets";
    const IMPL_TEXT: &str = "export class Original {}\n";
    const RELAY_TEXT: &str = "export { Original as First } from './alias_impl';\n";
    const CONSUMER_TEXT: &str = "import { First } from './alias_relay';\n\
         const Original = 1;\n\
         export const used = First + Original;\n";
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(IMPL, IMPL_TEXT)
        .add_file(RELAY_FILE, RELAY_TEXT)
        .add_file(CONSUMER, CONSUMER_TEXT);
    let mut host = host_with(project(), io);
    host.open(Document::from_path(
        path_to_uri(Path::new(CONSUMER)),
        Path::new(CONSUMER),
        1,
        CONSUMER_TEXT,
    ));
    assert!(host.preload_project().report.failures.is_empty());
    let snapshot = host.snapshot();
    let impl_uri = path_to_uri(Path::new(IMPL));
    let positions = references(
        &snapshot,
        &impl_uri,
        position_of(IMPL_TEXT, "Original", 0),
        true,
    );
    assert!(
        positions
            .iter()
            .any(|location| location.uri.as_str() == path_to_uri(Path::new(CONSUMER))),
        "the later clause candidate must still be loaded: {positions:?}"
    );
}

/// The candidate generation is host-owned and must admit a new open-document
/// importer after a prior query already prepared it.
#[test]
fn a_late_overlay_importer_enters_the_scoped_alias_closure() {
    const IMPL: &str = "/n225/project/entry/src/main/ets/overlay_impl.ets";
    const RELAY_FILE: &str = "/n225/project/entry/src/main/ets/overlay_relay.ets";
    const LATE: &str = "/n225/project/entry/src/main/ets/overlay_late.ets";
    const IMPL_TEXT: &str = "export class Original {}\n";
    const RELAY_TEXT: &str = "export { Original as First } from './overlay_impl';\n";
    const LATE_TEXT: &str =
        "import { First } from './overlay_relay';\nexport const used = First;\n";
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(IMPL, IMPL_TEXT)
        .add_file(RELAY_FILE, RELAY_TEXT);
    let mut host = host_with(project(), io);
    assert!(host.preload_project().report.failures.is_empty());
    let initial = host.snapshot();
    let impl_uri = path_to_uri(Path::new(IMPL));
    let declaration = position_of(IMPL_TEXT, "Original", 0);
    let _ = references(&initial, &impl_uri, declaration, true);

    host.open(Document::from_path(
        path_to_uri(Path::new(LATE)),
        Path::new(LATE),
        1,
        LATE_TEXT,
    ));
    let late = host.snapshot();
    let locations = references(&late, &impl_uri, declaration, true);
    assert!(
        locations
            .iter()
            .any(|location| location.uri.as_str() == path_to_uri(Path::new(LATE))),
        "the incrementally admitted overlay must be read: {locations:?}"
    );
}

/// A default import may bind an arbitrary local spelling, which is not a
/// lexical occurrence of the declaration's exported name. The scoped path must
/// refuse that proof rather than omit those importers.
#[test]
fn a_default_export_keeps_the_exact_fallback() {
    const DEFAULT_LIB: &str = "/n225/project/entry/src/main/ets/default_lib.ets";
    const DEFAULT_MAIN: &str = "/n225/project/entry/src/main/ets/default_main.ets";
    const DEFAULT_LIB_TEXT: &str = "export default class Hidden {}\n";
    const DEFAULT_MAIN_TEXT: &str =
        "import Widget from './default_lib';\nexport const value = new Widget();\n";
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(DEFAULT_LIB, DEFAULT_LIB_TEXT)
        .add_file(DEFAULT_MAIN, DEFAULT_MAIN_TEXT);
    let mut host = host_with(project(), io);
    host.open(Document::from_path(
        path_to_uri(Path::new(DEFAULT_MAIN)),
        Path::new(DEFAULT_MAIN),
        1,
        DEFAULT_MAIN_TEXT,
    ));
    assert!(host.preload_project().report.failures.is_empty());
    let snapshot = host.snapshot();
    let uri = path_to_uri(Path::new(DEFAULT_LIB));
    let position = position_of(DEFAULT_LIB_TEXT, "Hidden", 0);
    let locations = references(&snapshot, &uri, position, true);
    assert!(
        locations
            .iter()
            .any(|location| location.uri.as_str() == path_to_uri(Path::new(DEFAULT_LIB))),
        "an arbitrary default binding still reaches the declaration: {locations:?}"
    );
    assert!(
        locations
            .iter()
            .any(|location| location.uri.as_str() == path_to_uri(Path::new(DEFAULT_MAIN))),
        "the local default binding and its use remain references: {locations:?}"
    );
}

/// The core `` gate: **definition does not enumerate other files' uses**.
///
/// The caret is a use of a symbol imported through the `barrel` → `relay` →
/// `lib` chain, so the answer is the declaration group in `lib.ets`. Whatever
/// the table holds, the query may load the anchor document and the files its
/// identity resolution needs — never one unrelated published file.
#[test]
fn definition_does_not_scan_unrelated_published_files() {
    let small = measure(2);
    let large = measure(64);
    assert_eq!(
        small.definition_loads, large.definition_loads,
        "definition's module loads must not grow with the number of unrelated \
         published files (2 files: {} loads, 64 files: {} loads)",
        small.definition_loads, large.definition_loads
    );
    assert_eq!(
        large.definition_reads, 0,
        "definition reads no provider text"
    );
    assert_eq!(
        large.definition_loads, 4,
        "definition loads exactly the anchor document and the three files of the \
         re-export chain its identity resolves through (main, barrel, relay, lib); \
         the 64 unrelated published files add not one load"
    );
    // The answer is the whole declaration group, and it is identical at both
    // table sizes: the fix narrows the *scan*, never the declaration set.
    assert_eq!(small.definition, large.definition);
    assert_eq!(
        large.definition,
        vec![
            location_in(&lib_uri(), LIB_TEXT, "pick", 0),
            location_in(&lib_uri(), LIB_TEXT, "pick", 1),
            location_in(&lib_uri(), LIB_TEXT, "pick", 2),
        ],
        "the overload group's three declarations are the answer, in declaration order"
    );
}

#[test]
fn this_navigates_to_its_enclosing_type_body_and_collects_this_uses() {
    const THIS_TEXT: &str = "\
export struct Box {
  value: number = 0;
  scroller: number = 0;
  currYear: number = 0;
  increment(): void {
    this.value = this.value + 1;
  }
  read(): number {
    return this.value;
  }
  nested(): void {
    const update = () => {
      this.value += 1;
    };
    update();
  }
  @Builder
  view(): void {
    List({ scroller: this.scroller }) {
      Text(`${this.currYear}`)
    }
  }
}
";
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, THIS_TEXT);
    let mut host = host_with(project(), io);
    let uri = main_uri();
    host.open(Document::from_path(
        uri.clone(),
        Path::new(MAIN),
        1,
        THIS_TEXT,
    ));
    let snapshot = host.snapshot();
    let at = position_of(THIS_TEXT, "this", 1);
    let definition = definitions(&snapshot, &uri, at);
    assert_eq!(
        definition,
        vec![location_in(&uri, THIS_TEXT, "Box", 0)],
        "`this` names the enclosing struct"
    );
    let references = references(&snapshot, &uri, at, true);
    assert_eq!(
        references,
        (0..THIS_TEXT.matches("this").count())
            .map(|occurrence| location_in(&uri, THIS_TEXT, "this", occurrence))
            .collect::<Vec<_>>(),
        "every `this` in the same struct is a reference, including the caret"
    );
}

/// **documentHighlight restricts the scan to its own document.** A file that
/// merely holds an unrelated free `pick` can never enter the set, and no
/// unrelated file is loaded to find that out.
#[test]
fn document_highlight_does_not_scan_unrelated_published_files() {
    let small = measure(2);
    let large = measure(64);
    assert_eq!(
        small.highlight_loads, large.highlight_loads,
        "documentHighlight's module loads must not grow with the number of \
         unrelated published files (2 files: {} loads, 64 files: {} loads)",
        small.highlight_loads, large.highlight_loads
    );
    assert_eq!(
        large.highlight_reads, 0,
        "documentHighlight reads no provider text"
    );
    assert_eq!(
        large.highlight_loads, 4,
        "documentHighlight loads exactly its own document and the three files of \
         the re-export chain its identity resolves through; the 64 unrelated \
         published files add not one load"
    );
    assert_eq!(small.highlights, large.highlights);
}

/// The highlight is the **full reverse answer restricted to its own document**,
/// at the same ranges — the fix moves *where* the occurrences are collected
/// from, never which ones belong to the anchor document.
#[test]
fn the_in_file_highlight_is_the_reference_answer_restricted_to_its_document() {
    let (_io, snapshot) = table(64);
    let uri = main_uri();
    let position = position_of(MAIN_TEXT, "pick", 0);
    let highlights = document_highlight(&snapshot, &uri, position);
    let references = references(&snapshot, &uri, position, true);
    let parsed_main = uri_of(Path::new(MAIN));
    let in_main: Vec<lsp_types::Range> = references
        .iter()
        .filter(|location| location.uri == parsed_main)
        .map(|location| location.range)
        .collect();
    let highlighted: Vec<lsp_types::Range> = highlights.iter().map(|item| item.range).collect();
    assert_eq!(
        highlighted, in_main,
        "the in-file highlight is the reference answer restricted to its own document"
    );
    assert!(
        highlighted.contains(&range_of(MAIN_TEXT, "pick", 0))
            && highlighted.contains(&range_of(MAIN_TEXT, "pick", 1)),
        "the import specifier and the call use: {highlighted:?}"
    );
    assert!(
        !highlighted
            .iter()
            .any(|range| *range == range_of(LIB_TEXT, "pick", 0)),
        "the declaring file's tokens are not in an in-file highlight"
    );
}

/// The **reverse query keeps the whole table**: narrowing `definition` and
/// `documentHighlight` must not narrow `references`/`rename`, whose completeness
/// depends on every published importer.
#[test]
fn references_and_rename_cover_the_whole_table_without_loading_unrelated_modules() {
    let (_io, snapshot) = table(64);
    let uri = main_uri();
    let position = position_of(MAIN_TEXT, "pick", 1);
    let (references, reference_loads, _) =
        cost(&snapshot, || references(&snapshot, &uri, position, true));
    let (edit, rename_loads, _) = cost(&snapshot, || rename(&snapshot, &uri, position, "taken"));
    assert!(
        reference_loads <= 4,
        "references only loads edge candidates and the anchor: {reference_loads} loads"
    );
    assert!(
        rename_loads <= 8,
        "rename avoids loading unrelated modules across its passes: {rename_loads} loads"
    );
    // The declarations plus the whole chain: the barrel's and the relay's
    // specifiers are in the answer and in the edit.
    assert!(
        references
            .iter()
            .any(|location| location.uri == uri_of(Path::new(BARREL))),
        "references reports the barrel's re-export specifier: {references:?}"
    );
    assert!(
        references
            .iter()
            .any(|location| location.uri == uri_of(Path::new(RELAY))),
        "references reports the relay's re-export specifier"
    );
    assert!(
        references
            .iter()
            .any(|location| location.uri == uri_of(Path::new(LIB))),
        "references reports the declarations"
    );
    let edit = edit.expect("rename answers an edit").expect("an edit");
    // Iterate the edit instead of keying into it: `lsp_types::Uri` is the map's
    // key type, and clippy's `mutable_key_type` refuses a key-taking lookup on
    // it. The comparison is the document identity the request itself uses.
    let mut changed: Vec<String> = Vec::new();
    for (uri, _) in edit.changes.expect("changes") {
        changed.push(uri.as_str().to_string());
    }
    for expected in [MAIN, BARREL, RELAY, LIB] {
        assert!(
            changed
                .iter()
                .any(|uri| *uri == path_to_uri(Path::new(expected))),
            "rename rewrites {expected}: {changed:?}"
        );
    }
}

// -------------------------------------------------------------- boundary

/// A **same-file** symbol (no import at all) answers from its own document, and
/// the file table's size is irrelevant to it.
#[test]
fn a_same_file_symbol_answers_from_its_own_document() {
    let (_io, snapshot) = table(64);
    let uri = main_uri();
    let position = position_of(MAIN_TEXT, "run", 0);
    let (definition, definition_loads, _) =
        cost(&snapshot, || definitions(&snapshot, &uri, position));
    assert_eq!(
        definition,
        vec![location_in(&uri, MAIN_TEXT, "run", 0)],
        "a same-file declaration answers its own token"
    );
    assert!(
        definition_loads <= 2,
        "a same-file declaration loads its own document only: {definition_loads} loads"
    );
    let (highlights, highlight_loads, _) =
        cost(&snapshot, || document_highlight(&snapshot, &uri, position));
    assert!(
        highlight_loads <= 2,
        "the in-file highlight loads its own document only: {highlight_loads} loads"
    );
    assert_eq!(
        highlights.len(),
        1,
        "the declaration is the only occurrence of `run`"
    );
}

/// **Shadowing**: the parameter `pick` of `shadow` is a different symbol. Its
/// definition stays in the file, and highlighting it never reaches the import's
/// declaration — the narrowed scan must not lose the identity rule that decides
/// this.
#[test]
fn a_shadowing_local_keeps_its_own_identity() {
    let (_io, snapshot) = table(64);
    let uri = main_uri();
    let shadowed = position_of(MAIN_TEXT, "pick", 3);
    let (definition, definition_loads, _) =
        cost(&snapshot, || definitions(&snapshot, &uri, shadowed));
    assert_eq!(
        definition,
        vec![location_in(&uri, MAIN_TEXT, "pick", 2)],
        "the parameter's definition is the parameter token, not the import"
    );
    assert!(
        definition_loads <= 2,
        "{definition_loads} loads for a local"
    );
    let (highlights, _, _) = cost(&snapshot, || document_highlight(&snapshot, &uri, shadowed));
    let ranges: Vec<lsp_types::Range> = highlights.iter().map(|item| item.range).collect();
    assert_eq!(
        ranges,
        vec![
            range_of(MAIN_TEXT, "pick", 2),
            range_of(MAIN_TEXT, "pick", 3),
        ],
        "the import's tokens are not occurrences of the parameter"
    );
}

/// **UTF-16 columns**: a multi-byte unrelated file must not shift the projected
/// range. The declaration's range is measured in the declaring document and the
/// import specifier's in the anchor document.
#[test]
fn positions_stay_utf16_correct_with_a_multibyte_unrelated_file() {
    let io = register(0, LIB_TEXT);
    io.add_file(noise_path(0), "const \u{1f980} = 1;\n");
    let mut host = host_with(project(), io.clone());
    host.open(Document::from_path(
        main_uri(),
        Path::new(MAIN),
        1,
        MAIN_TEXT,
    ));
    let load = host.preload_project();
    assert!(!load.report.truncated, "{:?}", load.report);
    assert!(
        load.report.failures.is_empty(),
        "{:?}",
        load.report.failures
    );
    let snapshot = host.snapshot();
    let uri = main_uri();
    let position = position_of(MAIN_TEXT, "pick", 0);
    let definition = definitions(&snapshot, &uri, position);
    assert_eq!(
        definition[0].range,
        range_of(LIB_TEXT, "pick", 0),
        "the declaration range is projected through the declaring file's own line index"
    );
    let highlights = document_highlight(&snapshot, &uri, position);
    assert!(
        highlights
            .iter()
            .any(|item| item.range == range_of(MAIN_TEXT, "pick", 0)),
        "the import specifier is highlighted in the anchor document"
    );
}

/// **Overlay**: an open document's text is authoritative over the published
/// input. The published text spells the import's local `pick`; the overlay
/// renames it `taken`. The highlight must classify the *overlay's* text, and the
/// scan scope is the document — which is the overlay.
#[test]
fn an_open_overlay_is_authoritative_over_the_published_input() {
    let overlay = "\
import { pick as taken } from './barrel';
export function run(): number | string {
  return taken(1);
}
";
    let io = register(0, LIB_TEXT);
    let mut host = host_with(project(), io.clone());
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "{:?}",
        load.report.failures
    );
    host.open(Document::from_path(main_uri(), Path::new(MAIN), 2, overlay));
    let snapshot = host.snapshot();
    let uri = main_uri();
    let position = position_of(overlay, "taken", 1);
    let (highlights, highlight_loads, _) =
        cost(&snapshot, || document_highlight(&snapshot, &uri, position));
    let ranges: Vec<lsp_types::Range> = highlights.iter().map(|item| item.range).collect();
    assert_eq!(
        ranges,
        vec![
            range_of(overlay, "pick", 0),
            range_of(overlay, "taken", 0),
            range_of(overlay, "taken", 1),
        ],
        "the overlay's imported-name token, its alias and the alias' use are the \
         highlight, over the stale input"
    );
    assert!(
        highlight_loads <= 6,
        "the overlay highlight loads its own document and resolves the chain: {highlight_loads}"
    );
    let definition = definitions(&snapshot, &uri, position);
    assert_eq!(
        definition[0].range,
        range_of(overlay, "taken", 0),
        "the overlay's barrel-hop use keeps its local binding"
    );
}

// ---------------------------------------------------------- failure/cleanup

/// **Failure**: an unresolved import falls back to the in-file binding token.
/// The scan decided that without the table, so the fallback costs no table walk.
#[test]
fn an_unresolved_import_answers_its_binding_token_without_a_table_walk() {
    const MISSING_TEXT: &str = "import { absent } from './missing';\nexport const use = absent;\n";
    let io = register(32, LIB_TEXT);
    io.add_file(MAIN, MISSING_TEXT);
    let mut host = host_with(project(), io.clone());
    host.open(Document::from_path(
        main_uri(),
        Path::new(MAIN),
        1,
        MISSING_TEXT,
    ));
    let load = host.preload_project();
    assert!(!load.report.truncated, "{:?}", load.report);
    let snapshot = host.snapshot();
    let uri = main_uri();
    let position = position_of(MISSING_TEXT, "absent", 1);
    let (definition, definition_loads, _) =
        cost(&snapshot, || definitions(&snapshot, &uri, position));
    assert_eq!(
        definition,
        vec![location_in(&uri, MISSING_TEXT, "absent", 0)],
        "an unresolved binding's definition is its own binding token"
    );
    assert!(
        definition_loads <= 2,
        "the fallback never enumerates the table: {definition_loads} loads over a {} entry table",
        snapshot.known_paths().len()
    );
    let (highlights, highlight_loads, _) =
        cost(&snapshot, || document_highlight(&snapshot, &uri, position));
    assert!(
        highlight_loads <= 2,
        "the fallback highlight never enumerates the table: {highlight_loads} loads"
    );
    assert_eq!(highlights.len(), 2, "the binding token and its use");
}

/// **Cleanup**: a repeated query over one snapshot costs exactly what the first
/// one cost (no hidden growth, no leaked table walk), and a **newer revision of
/// the same host** — the declaring file opened as an edited overlay — answers the
/// new declaration set while the snapshot the caller already holds keeps
/// answering its own. A stale answer is never published into a newer revision.
#[test]
fn a_fresh_snapshot_answers_new_text_and_the_old_snapshot_keeps_its_own() {
    let io = register(32, LIB_TEXT);
    let mut host = host_with(project(), io.clone());
    host.open(Document::from_path(
        main_uri(),
        Path::new(MAIN),
        1,
        MAIN_TEXT,
    ));
    let load = host.preload_project();
    assert!(!load.report.truncated, "{:?}", load.report);
    assert!(
        load.report.failures.is_empty(),
        "{:?}",
        load.report.failures
    );
    let snapshot = host.snapshot();
    let uri = main_uri();
    let position = position_of(MAIN_TEXT, "pick", 0);
    let (first, first_loads, _) = cost(&snapshot, || definitions(&snapshot, &uri, position));
    assert_eq!(first.len(), 3);
    let (again, again_loads, _) = cost(&snapshot, || definitions(&snapshot, &uri, position));
    assert_eq!(first, again, "a repeated query answers the same set");
    assert_eq!(
        again_loads, first_loads,
        "a repeated query pays exactly its own scope, no more"
    );

    // The declaring file opens as an **edited overlay**: the same host publishes
    // a newer revision whose group has one more signature.
    let edited = format!("{LIB_TEXT}export function pick(value: boolean): boolean;\n");
    host.open(Document::from_path(
        lib_uri(),
        Path::new(LIB),
        2,
        edited.clone(),
    ));
    let fresh = host.snapshot();
    assert!(
        fresh.revision > snapshot.revision,
        "the overlay publishes a newer revision ({:?} -> {:?})",
        snapshot.revision,
        fresh.revision
    );
    let newest = definitions(&fresh, &uri, position);
    assert_eq!(
        newest.len(),
        4,
        "the fresh snapshot answers the new signature, not the old declaration set"
    );
    assert_eq!(
        newest[0].range,
        range_of(&edited, "pick", 0),
        "the fresh declaration is projected through the overlay's own line index"
    );
    assert_eq!(
        definitions(&snapshot, &uri, position),
        first,
        "the old snapshot still answers its own revision's set"
    );
}

// ------------------------------------------------------------- SDK ambient

/// The SDK-relative path of an **ambient global** declaration: the `api/global`
/// area is one of the SDK's ambient areas, so the name is spelled bare with no
/// import anywhere.
const AMBIENT_DECL_REL: &str = "openharmony/ets/api/global/Probe.d.ts";
/// An ambient declaration: a bare-name global the SDK publishes.
const AMBIENT_DECL: &str = "declare const ProbeName: number;\n";
/// The project page that uses the ambient name with no import at all, plus a
/// same-file second use.
const AMBIENT_PAGE_REL: &str = "entry/src/main/ets/pages/Index.ets";
const AMBIENT_PAGE: &str = "export const first = ProbeName;\nexport const second = ProbeName;\n";
/// An unrelated published file that **also** spells the ambient name. The old
/// query enumerated every such file — and answered `ambient_uses_in_other_files`
/// with a second full sweep of its own — before the highlight dropped them.
fn ambient_noise_text(index: usize) -> String {
    format!("export const noise_{index} = ProbeName;\n")
}

fn ambient_noise_rel(index: usize) -> String {
    format!("entry/src/main/ets/noise/noise_{index}.ets")
}

/// The two manifests [`SdkFixture::new`] ships before any builder runs. The load
/// publishes them as frozen inputs because the declared HSP dependency graph is
/// project input a query must not re-read from the disk, so the
/// published-table assertion below names them instead of hard-coding a total.
const SKELETON_MANIFESTS: [&str; 2] = ["build-profile.json5", "entry/src/main/module.json5"];

/// A hermetic project + SDK fixture, fully in memory: the SDK model is read from
/// the same recording provider the project is, so no file touches the disk.
fn ambient_host(noise: usize) -> (Arc<MemLoaderIo>, AnalysisSnapshot, String) {
    let mut fixture = SdkFixture::new()
        .sdk_file(AMBIENT_DECL_REL, AMBIENT_DECL)
        .project_file(AMBIENT_PAGE_REL, AMBIENT_PAGE);
    for index in 0..noise {
        fixture = fixture.project_file(ambient_noise_rel(index), ambient_noise_text(index));
    }
    let io = fixture.mem_io();
    let root = fixture.project_root().to_path_buf();
    let source_root = root.join("entry/src/main/ets");
    let project = Arc::new(ProjectModel {
        effective: Default::default(),
        root: root.clone(),
        workspace_uri: path_to_uri(&root),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: root.join("entry"),
            source_root: source_root.clone(),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "n225-navigation-scan-scope-sdk".to_string(),
    });
    let sdk = Arc::new(SdkModel::load(
        io.as_ref(),
        fixture.sdk_root().to_path_buf(),
    ));
    let page_path = source_root.join("pages/Index.ets");
    let page_uri = path_to_uri(&page_path);
    let mut host = AnalysisHost::with_loader_io(project, sdk, io.clone());
    host.open(Document::from_path(
        page_uri.clone(),
        &page_path,
        1,
        AMBIENT_PAGE,
    ));
    let load = host.preload_project();
    assert!(!load.report.truncated, "{:?}", load.report);
    assert!(
        load.report.failures.is_empty(),
        "the in-memory project + SDK preloads without failures: {:?}",
        load.report.failures
    );
    let snapshot = host.snapshot();
    let known = snapshot.known_paths();
    assert_eq!(
        known.len(),
        noise + 2 + SKELETON_MANIFESTS.len(),
        "the table holds the page, the ambient declaration the preload published, \
         every unrelated published file, and the skeleton manifests the load now \
         publishes as frozen inputs ()"
    );
    for manifest in SKELETON_MANIFESTS {
        assert!(
            known.contains(&root.join(manifest)),
            "the load published `{manifest}` as a frozen input: {known:?}"
        );
    }
    (io, snapshot, page_uri)
}

fn sdk_snapshot(
    fixture: SdkFixture,
    page_rel: &str,
    page_text: &str,
) -> (Arc<MemLoaderIo>, AnalysisSnapshot, String) {
    let io = fixture.mem_io();
    let root = fixture.project_root().to_path_buf();
    let source_root = root.join("entry/src/main/ets");
    let project = Arc::new(ProjectModel {
        effective: Default::default(),
        root: root.clone(),
        workspace_uri: path_to_uri(&root),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: root.join("entry"),
            source_root: source_root.clone(),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "n1263-navigation-scan-scope-sdk".to_string(),
    });
    let sdk = Arc::new(SdkModel::load(
        io.as_ref(),
        fixture.sdk_root().to_path_buf(),
    ));
    let page_path = source_root.join(page_rel);
    let page_uri = path_to_uri(&page_path);
    let mut host = AnalysisHost::with_loader_io(project, sdk, io.clone());
    host.open(Document::from_path(
        page_uri.clone(),
        &page_path,
        1,
        page_text,
    ));
    let load = host.preload_project();
    assert!(
        !load.report.truncated,
        "the SDK fixture preload covers the project: {:?}",
        load.report
    );
    assert!(
        load.report.failures.is_empty(),
        "the SDK fixture preloads without failures: {:?}",
        load.report.failures
    );
    (io, host.snapshot(), page_uri)
}

fn ambient_import_noise_host(noise: usize) -> AnalysisSnapshot {
    let mut fixture = SdkFixture::new()
        .sdk_file(AMBIENT_DECL_REL, AMBIENT_DECL)
        .project_file(AMBIENT_PAGE_REL, AMBIENT_PAGE);
    for index in 0..noise {
        fixture = fixture.project_file(
            format!("entry/src/main/ets/noise/import_{index}.ets"),
            format!(
                "import {{ value_{index} }} from './target_{index}';\n\
                 export const noise_{index} = value_{index};\n"
            ),
        );
    }
    let (_io, snapshot, _) = sdk_snapshot(fixture, "pages/Index.ets", AMBIENT_PAGE);
    snapshot
}

/// A bare ambient global has no export row, so no import or re-export clause can
/// name its identity. Its occurrence answer must not pay the module-clause exact
/// fallback for unrelated import-bearing files.
#[test]
fn a_global_ambient_reference_skips_the_impossible_module_clause_scan() {
    let small = ambient_import_noise_host(0);
    let large = ambient_import_noise_host(64);
    let uri = path_to_uri(&small.sdk.root.join(AMBIENT_DECL_REL));
    let page_uri = path_to_uri(&small.project.root.join(AMBIENT_PAGE_REL));
    let position = position_of(AMBIENT_DECL, "ProbeName", 0);

    let (small_locations, small_loads, small_reads) =
        cost(&small, || references(&small, &uri, position, true));
    let (large_locations, large_loads, large_reads) =
        cost(&large, || references(&large, &uri, position, true));

    assert_eq!(small_reads, 0);
    assert_eq!(large_reads, 0);
    assert_eq!(
        large_locations, small_locations,
        "unrelated import-bearing files add no target"
    );
    assert_eq!(
        large_loads, small_loads,
        "a global ambient identity cannot enter a module clause, so 64 \
         import-bearing noise files must not add module loads"
    );
    assert!(
        small_locations
            .iter()
            .any(|location| location.uri.as_str() == page_uri),
        "the page's bare uses remain in the answer: {small_locations:?}"
    );
}

/// A non-ambient SDK member can occur in project files and in other SDK
/// declaration files. Its lexical candidate surface must cover both without
/// lowering every unrelated table file.
#[test]
fn an_sdk_member_reference_stays_candidate_scoped_and_exact() {
    const MEMBER_SDK_REL: &str = "openharmony/ets/component/member_probe.d.ts";
    const MEMBER_SDK: &str =
        "declare namespace ProbeNamespace { interface Box { member(): void; } }\n";
    const MEMBER_PAGE_REL: &str = "entry/src/main/ets/pages/Member.ets";
    const MEMBER_PAGE: &str = "\
export function use(box: ProbeNamespace.Box): void {
  box.member();
}
";
    const NOISE: usize = 64;

    let mut fixture = SdkFixture::new()
        .sdk_file(MEMBER_SDK_REL, MEMBER_SDK)
        .project_file(MEMBER_PAGE_REL, MEMBER_PAGE);
    for index in 0..NOISE {
        fixture = fixture.project_file(
            format!("entry/src/main/ets/noise/member_{index}.ets"),
            format!("// unrelated noise\nexport const unrelated_{index} = {index};\n"),
        );
    }
    let (_io, snapshot, page_uri) = sdk_snapshot(fixture, "pages/Member.ets", MEMBER_PAGE);
    let sdk_uri = path_to_uri(&snapshot.sdk.root.join(MEMBER_SDK_REL));
    let position = position_of(MEMBER_SDK, "member", 0);

    let (locations, scoped_loads, reads) = cost(&snapshot, || {
        references(&snapshot, &sdk_uri, position, true)
    });
    assert_eq!(reads, 0);
    assert!(
        locations
            .iter()
            .any(|location| location.uri.as_str() == page_uri),
        "the project receiver use remains in the answer: {locations:?}"
    );
    assert!(
        scoped_loads <= 3,
        "only the declaring SDK file and spelling project file are lowered: {scoped_loads}"
    );
    let scoped_candidates = snapshot.member_candidate_stats();
    assert!(
        scoped_candidates.ambient_spelling_cache_hits > 0,
        "the SDK member used the resident identifier candidate surface"
    );

    let oracle = snapshot.with_member_candidate_limits(MemberCandidateLimits::new(0));
    let (exact, _exact_loads, exact_reads) =
        cost(&oracle, || references(&oracle, &sdk_uri, position, true));
    assert_eq!(
        exact, locations,
        "candidate scoping preserves the exact multiset"
    );
    assert_eq!(exact_reads, 0);
    let exact_candidates = oracle.member_candidate_stats();
    assert!(
        exact_candidates.disabled_lookups > 0,
        "the disabled-index control retained the exact broad scope"
    );
}

/// An exported declaration in an SDK ambient area is also reachable through a
/// kit import. Its alias uses are not spellings of the exported name, so the
/// module clause and local-binding scan remains mandatory.
#[test]
fn an_exported_ambient_reference_keeps_the_module_clause_scan() {
    const EXPORTED_DECL_REL: &str = "openharmony/ets/component/ExportedProbe.d.ts";
    const EXPORTED_DECL: &str = "export declare const ExportedProbe: number;\n";
    const KIT: &str = "export { ExportedProbe } from '../component/ExportedProbe';\n";
    const PAGE_REL: &str = "pages/Exported.ets";
    const PAGE: &str = "\
import { ExportedProbe as LocalProbe } from '@kit.ProbeKit';
export const use = LocalProbe;
";

    let fixture = SdkFixture::new()
        .sdk_file(EXPORTED_DECL_REL, EXPORTED_DECL)
        .kit("@kit.ProbeKit", KIT)
        .project_file(format!("entry/src/main/ets/{PAGE_REL}"), PAGE);
    let (_io, snapshot, _) = sdk_snapshot(fixture, PAGE_REL, PAGE);
    let uri = path_to_uri(&snapshot.sdk.root.join(EXPORTED_DECL_REL));
    let locations = references(
        &snapshot,
        &uri,
        position_of(EXPORTED_DECL, "ExportedProbe", 0),
        true,
    );
    let page_uri = path_to_uri(
        &snapshot
            .project
            .root
            .join("entry/src/main/ets")
            .join(PAGE_REL),
    );

    assert!(
        locations.iter().any(|location| {
            location.uri.as_str() == page_uri
                && location.range == range_of(PAGE, "ExportedProbe", 0)
        }),
        "the page's import clause name remains a declaration reference: {locations:?}"
    );
    assert!(
        locations.iter().any(|location| {
            location.uri.as_str() == page_uri && location.range == range_of(PAGE, "LocalProbe", 1)
        }),
        "the queried aliased use remains a declaration reference: {locations:?}"
    );
}

/// A default-reference export publishes the referenced ambient declaration
/// without creating a local export source for its spelling. The declaration is
/// still importable, so the module clause scan must remain enabled.
#[test]
fn a_default_referenced_ambient_keeps_the_module_clause_scan() {
    const DECL_REL: &str = "openharmony/ets/component/DefaultProbe.d.ts";
    const DECL: &str = "declare const DefaultProbe: number;\nexport default DefaultProbe;\n";
    const KIT: &str = "export { default as DefaultProbe } from '../component/DefaultProbe';\n";
    const PAGE_REL: &str = "pages/DefaultExported.ets";
    const PAGE: &str = "\
import { DefaultProbe as LocalProbe } from '@kit.ProbeKit';
export const use = LocalProbe;
";

    let fixture = SdkFixture::new()
        .sdk_file(DECL_REL, DECL)
        .kit("@kit.ProbeKit", KIT)
        .project_file(format!("entry/src/main/ets/{PAGE_REL}"), PAGE);
    let (_io, snapshot, _) = sdk_snapshot(fixture, PAGE_REL, PAGE);
    let uri = path_to_uri(&snapshot.sdk.root.join(DECL_REL));
    let locations = references(&snapshot, &uri, position_of(DECL, "DefaultProbe", 0), true);
    let page_uri = path_to_uri(
        &snapshot
            .project
            .root
            .join("entry/src/main/ets")
            .join(PAGE_REL),
    );

    assert!(
        locations.iter().any(|location| {
            location.uri.as_str() == page_uri && location.range == range_of(PAGE, "LocalProbe", 1)
        }),
        "the default-exported ambient keeps its aliased use: {locations:?}"
    );
}

/// An **SDK ambient** declaration is the case the old query paid for twice: the
/// declaration is SDK-owned, so `declaration_occurrences` re-asked the bare-name
/// question of every file of the table (`ambient_uses_in_other_files`), on top of
/// its own `known_paths` walk. `definition` now answers the declaration set
/// without either.
#[test]
fn an_sdk_ambient_definition_does_not_sweep_the_table() {
    let (small_definition, small_loads, small_reads, large_definition, large_loads, large_reads) = {
        let (_io, snapshot, uri) = ambient_host(2);
        let position = position_of(AMBIENT_PAGE, "ProbeName", 0);
        let (definition, loads, reads) = cost(&snapshot, || definitions(&snapshot, &uri, position));
        let (_io, snapshot, uri) = ambient_host(40);
        let position = position_of(AMBIENT_PAGE, "ProbeName", 0);
        let (large, large_loads, large_reads) =
            cost(&snapshot, || definitions(&snapshot, &uri, position));
        (definition, loads, reads, large, large_loads, large_reads)
    };
    assert_eq!(small_reads, 0, "definition reads no provider text");
    assert_eq!(large_reads, 0, "definition reads no provider text");
    assert_eq!(
        (small_loads, large_loads),
        (2, 2),
        "the ambient definition loads the anchor document and the SDK declaration \
         the index names, over a 3-entry and a 41-entry table alike"
    );
    assert_eq!(
        small_definition, large_definition,
        "the answer is the same at both table sizes"
    );
    assert_eq!(
        large_definition.len(),
        1,
        "one ambient declaration is the whole declaration set"
    );
    assert!(
        large_definition[0]
            .uri
            .as_str()
            .ends_with("api/global/Probe.d.ts"),
        "the definition is the SDK declaration, not a same-named project file: {:?}",
        large_definition[0].uri
    );
    assert_eq!(
        large_definition[0].range,
        range_of(AMBIENT_DECL, "ProbeName", 0),
        "the SDK declaration token is the location"
    );
}

/// The in-file highlight of an **SDK ambient** use answers its own document's
/// bare-name tokens only: the unrelated files that spell the same global are not
/// loaded, and the ambient sweep never runs.
#[test]
fn an_sdk_ambient_highlight_stays_in_its_own_document() {
    let (_io, snapshot, uri) = ambient_host(40);
    let position = position_of(AMBIENT_PAGE, "ProbeName", 0);
    let (highlights, executed, reads) =
        cost(&snapshot, || document_highlight(&snapshot, &uri, position));
    assert_eq!(reads, 0, "the highlight reads no provider text");
    assert_eq!(
        executed, 2,
        "the highlight loads its own document and the SDK declaration its anchor \
         resolves to, over a 41-entry table"
    );
    let ranges: Vec<lsp_types::Range> = highlights.iter().map(|item| item.range).collect();
    assert_eq!(
        ranges,
        vec![
            range_of(AMBIENT_PAGE, "ProbeName", 0),
            range_of(AMBIENT_PAGE, "ProbeName", 1),
        ],
        "both bare-name uses in the page, and nothing from the unrelated files"
    );
    assert_eq!(
        snapshot.member_candidate_stats().first_preparations,
        0,
        "a document-scoped highlight never prepares the project-wide ambient surface"
    );
}

/// A global ArkUI component's uses in **closed** published project files are
/// ordinary ArkUI expressions. The occurrence scan must classify those call
/// heads from the published parse, not through the document-only HIR query that
/// exists for editor-open buffers.
#[test]
fn an_arkui_global_component_enumerates_closed_component_calls() {
    const STACK_DECL_REL: &str = "openharmony/ets/component/stack.d.ts";
    const STACK_DECL: &str = "\
declare const Stack: StackInterface;
declare const Navigation: StackInterface;
declare interface StackInterface {
  (): StackAttribute;
}
declare class StackAttribute {
}
";
    const STACK_DOC_REL: &str = "openharmony/ets/api/@ohos.stackDocs.d.ts";
    const STACK_DOC: &str = "\
/**
 * The container {@link Stack} is another reference to this declaration.
 * The page container is {@link Navigation}.
 */
export declare const stackDocumentation: number;
";
    const OPEN_REL: &str = "entry/src/main/ets/pages/Open.ets";
    const OPEN_TEXT: &str = "\
@Entry
@Component
struct OpenPage {
  build() {
    Stack() {
      Text('open')
    }
    Navigation() {
      Text('navigation')
    }
  }
}
";
    const CLOSED_REL: &str = "entry/src/main/ets/pages/Closed.ets";
    const CLOSED_TEXT: &str = "\
@Component
struct ClosedPage {
  build() {
    Stack({ alignContent: Alignment.Center }) {
      Text('closed')
    }
  }
}
";
    const BUILDER_REL: &str = "entry/src/main/ets/pages/Builder.ets";
    const BUILDER_TEXT: &str = "\
@Builder
function closedBuilder() {
  Stack() {
    Text('builder')
  }
}
";
    const NEGATIVE_REL: &str = "entry/src/main/ets/pages/Negative.ets";
    const NEGATIVE_TEXT: &str = "\
function Stack(): number {
  return 1;
}
export const objectWithStack = {
  Stack() {
    return 1;
  }
};
export function plainCall(): number {
  return Stack();
}
";

    let fixture = SdkFixture::new()
        .sdk_file(STACK_DECL_REL, STACK_DECL)
        .sdk_file(STACK_DOC_REL, STACK_DOC)
        .project_file(OPEN_REL, OPEN_TEXT)
        .project_file(CLOSED_REL, CLOSED_TEXT)
        .project_file(BUILDER_REL, BUILDER_TEXT)
        .project_file(NEGATIVE_REL, NEGATIVE_TEXT);
    let io = fixture.mem_io();
    let root = fixture.project_root().to_path_buf();
    let source_root = root.join("entry/src/main/ets");
    let project = Arc::new(ProjectModel {
        effective: Default::default(),
        root: root.clone(),
        workspace_uri: path_to_uri(&root),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: root.join("entry"),
            source_root,
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "arkui-global-references".to_string(),
    });
    let sdk = Arc::new(SdkModel::load(
        io.as_ref(),
        fixture.sdk_root().to_path_buf(),
    ));
    let open_path = fixture.project_path(OPEN_REL);
    let open_uri = path_to_uri(&open_path);
    let mut host = AnalysisHost::with_loader_io(project, sdk, io.clone());
    host.open(Document::from_path(
        open_uri.clone(),
        &open_path,
        1,
        OPEN_TEXT,
    ));
    let load = host.preload_project();
    assert!(!load.report.truncated, "{:?}", load.report);
    assert!(
        load.report.failures.is_empty(),
        "the project and SDK inputs publish: {:?}",
        load.report.failures
    );
    host.load_reachable(&[fixture.sdk_path(STACK_DOC_REL)]);
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot
            .member_candidate_stats()
            .documentation_surface_files,
        0,
        "the documentation surface is not scanned before the first ambient query"
    );
    let position = position_of(OPEN_TEXT, "Stack", 0);
    let (mut locations, _loads, provider_reads) = cost(&snapshot, || {
        references(&snapshot, &open_uri, position, true)
    });
    assert_eq!(
        provider_reads, 0,
        "published inputs answer without provider IO"
    );
    let first_stats = snapshot.member_candidate_stats();
    assert!(
        first_stats.documentation_surface_files > 0,
        "the first ambient query builds one JSDoc surface"
    );
    assert_eq!(first_stats.documentation_cache_hits, 1);
    assert_eq!(first_stats.documentation_cache_misses, 0);

    let declaration_uri = path_to_uri(&fixture.sdk_path(STACK_DECL_REL));
    let mut expected = vec![
        location_in(&declaration_uri, STACK_DECL, "Stack", 0),
        location_in(&open_uri, OPEN_TEXT, "Stack", 0),
        location_in(
            &path_to_uri(&fixture.project_path(CLOSED_REL)),
            CLOSED_TEXT,
            "Stack",
            0,
        ),
        location_in(
            &path_to_uri(&fixture.project_path(BUILDER_REL)),
            BUILDER_TEXT,
            "Stack",
            0,
        ),
        location_in(
            &path_to_uri(&fixture.sdk_path(STACK_DOC_REL)),
            STACK_DOC,
            "Stack",
            0,
        ),
    ];
    locations.sort_by_key(|location| (location.uri.as_str().to_owned(), location.range.start));
    expected.sort_by_key(|location| (location.uri.as_str().to_owned(), location.range.start));
    assert_eq!(
        locations, expected,
        "the open page, both closed component calls and the SDK declaration are \
         one identity; the local function and object method are not"
    );
    let mut second = references(
        &snapshot,
        &path_to_uri(&fixture.project_path(BUILDER_REL)),
        position_of(BUILDER_TEXT, "Stack", 0),
        true,
    );
    second.sort_by_key(|location| (location.uri.as_str().to_owned(), location.range.start));
    assert_eq!(
        second, expected,
        "a second independent query returns the exact identity set"
    );
    let second_stats = snapshot.member_candidate_stats();
    assert_eq!(
        second_stats.documentation_surface_files, first_stats.documentation_surface_files,
        "a second same-snapshot Stack query scans no SDK documentation"
    );
    assert_eq!(
        second_stats.documentation_surface_bytes, first_stats.documentation_surface_bytes,
        "a second same-snapshot Stack query reads no documentation text"
    );
    assert_eq!(
        second_stats.documentation_cache_hits, first_stats.documentation_cache_hits,
        "the exact reference cache answers the repeated Stack query before documentation lookup"
    );
    assert_eq!(
        second_stats.member_reference_cache_hits,
        first_stats.member_reference_cache_hits + 1,
        "the repeated Stack query is an exact reference-cache hit"
    );

    let navigation_position = position_of(OPEN_TEXT, "Navigation", 0);
    let mut navigation = references(&snapshot, &open_uri, navigation_position, true);
    let mut expected_navigation = vec![
        location_in(&declaration_uri, STACK_DECL, "Navigation", 0),
        location_in(&open_uri, OPEN_TEXT, "Navigation", 0),
        location_in(
            &path_to_uri(&fixture.sdk_path(STACK_DOC_REL)),
            STACK_DOC,
            "Navigation",
            0,
        ),
    ];
    navigation.sort_by_key(|location| (location.uri.as_str().to_owned(), location.range.start));
    expected_navigation
        .sort_by_key(|location| (location.uri.as_str().to_owned(), location.range.start));
    assert_eq!(
        navigation, expected_navigation,
        "a different ambient name uses the same generation"
    );
    let navigation_stats = snapshot.member_candidate_stats();
    assert_eq!(
        navigation_stats.documentation_surface_files, first_stats.documentation_surface_files,
        "a same-snapshot Navigation query scans no SDK documentation"
    );
    assert_eq!(
        navigation_stats.documentation_cache_hits,
        first_stats.documentation_cache_hits + 1,
        "a different ambient name performs one fresh documentation lookup"
    );

    const EDITED_STACK_DOC: &str = "\
/**
 * The container {@link Stack} moved by one byte.
 * The page container is {@link Navigation}.
 */
export declare const stackDocumentation: number;
";
    let doc_path = fixture.sdk_path(STACK_DOC_REL);
    let mut change = InputTransaction::new();
    change.set_file(doc_path.clone(), Arc::from(EDITED_STACK_DOC), None, None);
    host.apply(change);
    let edited = host.snapshot();
    let mut edited_locations = references(&edited, &open_uri, position, true);
    edited_locations
        .sort_by_key(|location| (location.uri.as_str().to_owned(), location.range.start));
    let edited_stats = edited.member_candidate_stats();
    assert_eq!(
        edited_stats.documentation_surface_files,
        navigation_stats.documentation_surface_files + 1,
        "editing one SDK documentation file re-extracts only that file"
    );
    assert_eq!(
        edited_stats.documentation_surface_bytes,
        navigation_stats.documentation_surface_bytes + EDITED_STACK_DOC.len(),
        "the edit's surface accounting is exactly the changed SDK file"
    );
    assert!(edited_locations.iter().any(|location| {
        location.uri.as_str() == path_to_uri(&doc_path)
            && location.range == range_of(EDITED_STACK_DOC, "Stack", 0)
    }));

    const OVERLAY_STACK_DOC: &str = "\
/**
 * This overlay only references {@link Navigation}.
 */
export declare const stackDocumentation: number;
";
    let doc_uri = path_to_uri(&doc_path);
    host.open(Document::from_path(
        doc_uri.clone(),
        &doc_path,
        2,
        OVERLAY_STACK_DOC,
    ));
    let overlay = host.snapshot();
    let overlaid_locations = references(&overlay, &open_uri, position, true);
    let overlay_stats = overlay.member_candidate_stats();
    assert_eq!(
        overlay_stats.documentation_surface_files,
        edited_stats.documentation_surface_files + 1,
        "an overlay edit re-extracts only the overlaid documentation file"
    );
    assert!(
        !overlaid_locations
            .iter()
            .any(|location| location.uri.as_str() == doc_uri),
        "the index reads the overlay Text, never the stale published copy"
    );

    assert!(host.close(&doc_uri));
    let closed = host.snapshot();
    let closed_locations = references(&closed, &open_uri, position, true);
    let closed_stats = closed.member_candidate_stats();
    assert_eq!(
        closed_stats.documentation_surface_files,
        overlay_stats.documentation_surface_files + 1,
        "closing the overlay re-extracts the published documentation once"
    );
    assert!(
        closed_locations
            .iter()
            .any(|location| location.uri.as_str() == doc_uri),
        "closing the overlay restores the published documentation posting"
    );

    let disabled = closed
        .clone()
        .with_member_candidate_limits(MemberCandidateLimits::new(0));
    let mut exact = references(&disabled, &open_uri, position, true);
    exact.sort_by_key(|location| (location.uri.as_str().to_owned(), location.range.start));
    let mut expected_exact = closed_locations;
    expected_exact.sort_by_key(|location| (location.uri.as_str().to_owned(), location.range.start));
    assert_eq!(exact, expected_exact);
    let disabled_stats = disabled.member_candidate_stats();
    assert_eq!(
        disabled_stats.documentation_cache_misses,
        closed_stats.documentation_cache_misses + 1
    );
    assert_eq!(
        disabled_stats.documentation_surface_files, closed_stats.documentation_surface_files,
        "the exact fallback does not build or extend a partial documentation index"
    );
}

// --------------------------------------- ambient surface scale

/// The SDK-relative path of one **unrelated ambient declaration file**: the
/// `component` area is one of the SDK's ambient areas, so the model's
/// declaration-driven index records every name the file declares — and no page
/// in the project spells any of them.
fn ambient_surface_noise_rel(index: usize) -> String {
    format!("openharmony/ets/component/surface_noise_{index}.d.ts")
}

/// The text of one unrelated ambient file: `names` global declarations of one
/// line each, so the *file* dimension and the *name* dimension of the ambient
/// surface can be scaled independently.
fn ambient_surface_noise_text(index: usize, names: usize) -> String {
    let mut text = String::new();
    for name in 0..names {
        text.push_str(&format!(
            "declare const SurfaceNoise{index}_{name}: number;\n"
        ));
    }
    text
}

/// The measurement fixture: one target ambient declaration the page
/// uses (`AMBIENT_DECL`), plus `files` unrelated **SDK ambient** declaration
/// files of `names` globals each — published as frozen inputs, the way the
/// whole surface sits in a fully preloaded real project's table.
///
/// Publication is explicit on purpose. The bootstrap plan publishes only the
/// files the page's own names spell (`Probe.d.ts` here); the unrelated files
/// are published through an [`InputTransaction`] so the dimension under
/// measurement is the **query-side** ambient surface, not the loader's plan.
/// The preload itself publishes and loads the page closure before the
/// measurement baseline, exactly as a real session would.
fn ambient_surface_host(files: usize, names: usize) -> (Arc<MemLoaderIo>, AnalysisHost, String) {
    let mut fixture = SdkFixture::new()
        .sdk_file(AMBIENT_DECL_REL, AMBIENT_DECL)
        .project_file(AMBIENT_PAGE_REL, AMBIENT_PAGE);
    for index in 0..files {
        fixture = fixture.sdk_file(
            ambient_surface_noise_rel(index),
            ambient_surface_noise_text(index, names),
        );
    }
    let io = fixture.mem_io();
    let root = fixture.project_root().to_path_buf();
    let source_root = root.join("entry/src/main/ets");
    let project = Arc::new(ProjectModel {
        effective: Default::default(),
        root: root.clone(),
        workspace_uri: path_to_uri(&root),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: root.join("entry"),
            source_root: source_root.clone(),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "n442-ambient-surface-scale-sdk".to_string(),
    });
    let sdk = Arc::new(SdkModel::load(
        io.as_ref(),
        fixture.sdk_root().to_path_buf(),
    ));
    let page_path = source_root.join("pages/Index.ets");
    let page_uri = path_to_uri(&page_path);
    let mut host = AnalysisHost::with_loader_io(project, sdk, io.clone());
    host.open(Document::from_path(
        page_uri.clone(),
        &page_path,
        1,
        AMBIENT_PAGE,
    ));
    let mut transaction = InputTransaction::new();
    for index in 0..files {
        let text = ambient_surface_noise_text(index, names);
        transaction.set_file(
            fixture.sdk_path(ambient_surface_noise_rel(index)),
            Arc::from(text.as_str()),
            None,
            None,
        );
    }
    host.apply(transaction);
    let load = host.preload_project();
    assert!(!load.report.truncated, "{:?}", load.report);
    assert!(
        load.report.failures.is_empty(),
        "the in-memory project + SDK preloads without failures: {:?}",
        load.report.failures
    );
    let snapshot = host.snapshot();
    let known = snapshot.known_paths();
    assert_eq!(
        known.len(),
        files + 2 + SKELETON_MANIFESTS.len(),
        "the table holds the page, the target ambient declaration the preload \
         published, every unrelated published ambient file, and the skeleton \
         manifests"
    );
    (io, host, page_uri)
}

#[test]
fn ambient_references_include_sdk_uses_outside_the_declaration_group() {
    let (_io, mut host, uri) = ambient_surface_host(0, 1);
    let sdk_root = SdkFixture::new().sdk_root().to_path_buf();
    let sdk_use = sdk_root.join("openharmony/ets/api/@ohos.probe.d.ts");
    let sdk_text = "export declare const sdkUse: typeof ProbeName;\n";
    let mut change = InputTransaction::new();
    change.set_file(sdk_use.clone(), Arc::from(sdk_text), None, None);
    host.apply(change);
    let snapshot = host.snapshot();
    let position = position_of(AMBIENT_PAGE, "ProbeName", 0);
    let expected_use = location_in(&path_to_uri(&sdk_use), sdk_text, "ProbeName", 0);
    let indexed = references(&snapshot, &uri, position, true);
    assert!(
        indexed.contains(&expected_use),
        "the indexed generation includes the SDK use: {indexed:?}"
    );
    let first_stats = snapshot.member_candidate_stats();
    let expected_sdk_files = snapshot
        .known_paths()
        .iter()
        .filter(|path| snapshot.sdk.owns_declaration_path(path))
        .count();
    assert_eq!(
        first_stats.ambient_spelling_surface_files, expected_sdk_files,
        "the ambient-surface counter reports SDK identifier files only"
    );
    assert_eq!(first_stats.ambient_spelling_cache_hits, 1);

    let repeated = references(&snapshot, &uri, position, true);
    assert_eq!(repeated, indexed);
    let repeated_stats = snapshot.member_candidate_stats();
    assert_eq!(
        repeated_stats.ambient_spelling_surface_files, first_stats.ambient_spelling_surface_files,
        "a repeated ambient query scans no additional SDK text"
    );
    assert_eq!(
        repeated_stats.member_reference_cache_hits,
        first_stats.member_reference_cache_hits + 1,
        "the exact reference cache answers the repeated position end to end"
    );

    let exact = references(
        &snapshot
            .clone()
            .with_member_candidate_limits(MemberCandidateLimits::new(0)),
        &uri,
        position,
        true,
    );
    assert_eq!(indexed, exact);
}

/// A single-name ambient definition loads only the target's own declaring
/// files: the load count is bounded by the target's dependencies and does not
/// grow with the number of unrelated published ambient **files** (
/// first scale dimension — 0 / 8 / 32 / 128 files).
#[test]
fn an_sdk_ambient_definition_loads_only_the_declaring_files_at_every_surface_scale() {
    let mut measured: Vec<(usize, usize, Vec<lsp_types::Location>)> = Vec::new();
    for files in [0, 8, 32, 128] {
        let (_io, host, uri) = ambient_surface_host(files, 1);
        let snapshot = host.snapshot();
        let position = position_of(AMBIENT_PAGE, "ProbeName", 0);
        let (definition, loads, reads) = cost(&snapshot, || definitions(&snapshot, &uri, position));
        assert_eq!(
            reads, 0,
            "definition reads no provider text at {files} files"
        );
        measured.push((files, loads, definition));
    }
    for (files, loads, definition) in &measured {
        assert_eq!(
            *loads, 2,
            "the ambient definition loads the anchor document and the one \
             declaring file of the queried name — not the {files} unrelated \
             published ambient files"
        );
        assert_eq!(
            definition.len(),
            1,
            "one ambient declaration is the whole declaration set"
        );
        assert!(
            definition[0]
                .uri
                .as_str()
                .ends_with("api/global/Probe.d.ts"),
            "the definition is the SDK declaration at {files} files: {:?}",
            definition[0].uri
        );
        assert_eq!(
            definition[0].range,
            range_of(AMBIENT_DECL, "ProbeName", 0),
            "the SDK declaration token is the location at {files} files"
        );
    }
}

/// Index lookup work, as well as module loads, stays fixed when the same
/// unrelated SDK file declares more names. The host shares one bounded,
/// revision-keyed ambient memo across request snapshots.
#[test]
fn ambient_name_scale_and_repeated_snapshots_keep_the_same_work_bound() {
    for names in [1, 8, 32, 128, 1024] {
        let (io, host, uri) = ambient_surface_host(1, names);
        let reads = io.read_count();
        let shared = host.snapshot();
        let mut expected = None;
        let mut first = true;
        for snapshot in [shared.clone(), shared, host.snapshot()] {
            for _ in 0..2 {
                let before = snapshot.query_executions(QueryKind::AmbientSites);
                let hits_before = snapshot.query_hits(QueryKind::AmbientSites);
                let (answer, loads, provider_reads) = cost(&snapshot, || {
                    definitions(&snapshot, &uri, position_of(AMBIENT_PAGE, "ProbeName", 0))
                });
                assert_eq!(loads, 2, "{names} unrelated names");
                assert_eq!(
                    snapshot.query_executions(QueryKind::AmbientSites) - before,
                    usize::from(first),
                    "{names} unrelated names: only the first revision lookup executes"
                );
                if !first {
                    assert_eq!(
                        snapshot.query_hits(QueryKind::AmbientSites) - hits_before,
                        2,
                        "{names} unrelated names: later snapshots hit the shared ambient memo \
                         for anchor resolution and the Definition declaration group"
                    );
                }
                first = false;
                assert_eq!(provider_reads, 0);
                if let Some(expected) = &expected {
                    assert_eq!(&answer, expected);
                } else {
                    expected = Some(answer);
                }
            }
        }
        assert_eq!(io.read_count(), reads, "no query-side provider calls");
    }
}

/// Request memos never cross revision/SDK boundaries. Replacing a declaration
/// and rebuilding the SDK model updates its token range, while a retained old
/// snapshot keeps its exact answer. Unpublishing and switching SDKs fail closed.
#[test]
fn ambient_edits_deletion_and_sdk_switch_keep_snapshots_isolated() {
    let (io, mut host, uri) = ambient_surface_host(32, 8);
    let old = host.snapshot();
    let position = position_of(AMBIENT_PAGE, "ProbeName", 0);
    let original = definitions(&old, &uri, position);
    let (target, _) = old.sdk.ambient_index().get("ProbeName").unwrap();
    let target = target.to_path_buf();
    let noise = old
        .sdk
        .ambient_index()
        .get("SurfaceNoise0_0")
        .unwrap()
        .0
        .to_path_buf();
    let mut change = InputTransaction::new();
    change.set_file(
        noise,
        Arc::from("declare const NewNoise: string;\n"),
        None,
        None,
    );
    host.apply(change);
    let unrelated = host.snapshot();
    let (answer, loads, reads) = cost(&unrelated, || definitions(&unrelated, &uri, position));
    assert_eq!(answer, original);
    assert_eq!((loads, reads), (2, 0));

    let edited = format!("// shifted declaration\n{AMBIENT_DECL}");
    assert!(io.set_text(&target, &edited));
    host.set_sdk(Arc::new(SdkModel::load(io.as_ref(), old.sdk.root.clone())))
        .expect("the SDK generation publishes");
    let mut change = InputTransaction::new();
    change.set_file(&target, Arc::from(edited.as_str()), None, None);
    host.apply(change);
    let fresh = host.snapshot();
    let (answer, loads, reads) = cost(&fresh, || definitions(&fresh, &uri, position));
    assert_eq!((loads, reads), (2, 0));
    assert_eq!(answer.len(), 1);
    assert_eq!(answer[0].range, range_of(&edited, "ProbeName", 0));
    assert_eq!(definitions(&old, &uri, position), original);
    let mut change = InputTransaction::new();
    change.set_absent_file(&target);
    host.apply(change);
    let absent = host.snapshot();
    let (answer, loads, reads) = cost(&absent, || definitions(&absent, &uri, position));
    assert!(answer.is_empty());
    // An unresolved anchor retries its source in the fallback graph.
    assert_eq!((loads, reads), (2, 0));
    assert_eq!(
        definitions(&fresh, &uri, position)[0].range,
        range_of(&edited, "ProbeName", 0)
    );

    host.set_sdk(Arc::new(SdkModel::empty()))
        .expect("the SDK generation publishes");
    let no_sdk = host.snapshot();
    let (answer, loads, reads) = cost(&no_sdk, || definitions(&no_sdk, &uri, position));
    assert!(answer.is_empty());
    // An unresolved anchor retries its source in the fallback graph.
    assert_eq!((loads, reads), (2, 0));
    // The graph's memo owns only paths/ranges and is released with the request.
    let sdk = Arc::downgrade(&old.sdk);
    drop(old);
    drop(unrelated);
    // The host hands a replaced SDK to an asynchronous retirement queue; wait
    // for that dropper, or this assertion races the drop.
    assert!(
        host.quiesce_retired_generations(std::time::Duration::from_secs(30)),
        "the retirement dropper converges: {:?}",
        host.retired_generation_counts()
    );
    assert!(
        sdk.upgrade().is_none(),
        "no ambient memo retains the old SDK (retired {:?})",
        host.retired_generation_counts()
    );
}

#[test]
fn ambient_misses_and_per_name_memo_do_not_load_unrelated_declarations() {
    let (io, mut host, _) = ambient_surface_host(128, 8);
    let snapshot = host.snapshot();
    let reads = io.read_count();
    let graph = ModuleGraph::new(&snapshot);
    assert!(graph.resolve_ambient("UnknownName").is_none());
    assert!(graph.resolve_ambient("UnknownName").is_none());
    assert_eq!(graph.loaded_count(), 0);
    assert_eq!(snapshot.query_executions(QueryKind::AmbientSites), 1);
    assert_eq!(snapshot.query_hits(QueryKind::AmbientSites), 1);
    assert!(graph.resolve_ambient("ProbeName").is_some());
    assert_eq!(graph.resolve_ambient_group("ProbeName").len(), 1);
    assert_eq!(graph.loaded_count(), 1);
    assert_eq!(snapshot.query_executions(QueryKind::AmbientSites), 2);
    assert_eq!(io.read_count(), reads);
    let target = snapshot
        .sdk
        .ambient_index()
        .get("ProbeName")
        .unwrap()
        .0
        .to_path_buf();
    let mut change = InputTransaction::new();
    change.set_absent_file(target);
    host.apply(change);
    let absent = host.snapshot();
    let graph = ModuleGraph::new(&absent);
    assert!(graph.resolve_ambient("ProbeName").is_none());
    assert!(
        graph
            .resolve_ambient_attribute("Probe", "missing")
            .is_none()
    );
    assert_eq!(graph.loaded_count(), 0);
    assert_eq!(graph.seam_reads(), 0);
}

#[test]
fn ambient_merged_sites_load_only_the_required_files_in_deterministic_order() {
    for noise in [0, 8, 32, 128] {
        let (io, mut host, _) = ambient_surface_host(noise, 8);
        let root = host.snapshot().sdk.root.clone();
        let declarations = [
            (
                "a.d.ts",
                "declare function Merged(v: number): number;\ndeclare function Merged(v: string): string;\n",
            ),
            (
                "b.d.ts",
                "declare namespace Merged { const member: number; }\n",
            ),
        ];
        let mut change = InputTransaction::new();
        for (file, text) in declarations {
            let path = root.join("openharmony/ets/component").join(file);
            io.add_file(&path, text);
            change.set_file(path, Arc::from(text), None, None);
        }
        host.set_sdk(Arc::new(SdkModel::load(io.as_ref(), root.clone())))
            .expect("the SDK generation publishes");
        host.apply(change);
        let snapshot = host.snapshot();
        let reads = io.read_count();
        let graph = ModuleGraph::new(&snapshot);
        let group = graph.resolve_ambient_group("Merged");
        assert_eq!(
            group.len(),
            2,
            "overloads canonicalize, cross-file sites remain"
        );
        for (site, (file, text)) in group.iter().zip(declarations) {
            assert_eq!(site.path, root.join("openharmony/ets/component").join(file));
            assert_eq!(
                site.name_range,
                text_size::TextRange::new(
                    text_size::TextSize::from(text.find("Merged").unwrap() as u32),
                    text_size::TextSize::from(
                        (text.find("Merged").unwrap() + "Merged".len()) as u32
                    ),
                )
            );
        }
        assert_eq!(graph.loaded_count(), 2);
        assert_eq!(snapshot.query_executions(QueryKind::AmbientSites), 1);
        assert_eq!(graph.resolve_ambient("Merged").unwrap().path, group[0].path);
        assert_eq!(graph.loaded_count(), 2);
        assert_eq!(io.read_count(), reads);
    }
}

/// Direct and inherited ArkUI attributes keep the same dependency bound as
/// unrelated SDK declarations are published. The shared fixture exercises
/// TextAttribute -> CommonMethod<T> and verifies the exact declaration token.
#[test]
fn arkui_attributes_keep_their_required_heritage_without_sdk_surface_growth() {
    use arkts_lsp_test_support::arkui::{
        ARKUI_PAGE, COMMON_DTS, COMMON_DTS_REL, TEXT_DTS, TEXT_DTS_REL, arkui,
    };
    use arkts_lsp_test_support::snapshot::single_module_project;

    for files in [0, 8, 32, 128] {
        let mut fixture = arkui();
        for index in 0..files {
            fixture = fixture.sdk_file(
                ambient_surface_noise_rel(index),
                ambient_surface_noise_text(index, 8),
            );
        }
        let io = fixture.mem_io();
        let project = single_module_project(
            fixture.project_root(),
            &fixture.project_path("entry/src/main/ets"),
            &[],
            SdkVersions::default(),
            "n442-arkui-heritage",
        );
        let sdk = Arc::new(SdkModel::load(
            io.as_ref(),
            fixture.sdk_root().to_path_buf(),
        ));
        let mut host = AnalysisHost::with_loader_io(project, sdk, io.clone());
        let path = fixture.project_path(AMBIENT_PAGE_REL);
        let uri = path_to_uri(&path);
        host.open(Document::from_path(uri.clone(), &path, 1, ARKUI_PAGE));
        assert!(host.preload_project().report.failures.is_empty());
        let mut publication = InputTransaction::new();
        for index in 0..files {
            publication.set_file(
                fixture.sdk_path(ambient_surface_noise_rel(index)),
                Arc::from(ambient_surface_noise_text(index, 8)),
                None,
                None,
            );
        }
        host.apply(publication);
        let snapshot = host.snapshot();
        let reads = io.read_count();
        for (name, rel, text, loads) in [
            ("fontSize", TEXT_DTS_REL, TEXT_DTS, 3),
            ("id", COMMON_DTS_REL, COMMON_DTS, 3),
        ] {
            let (answer, actual_loads, provider_reads) = cost(&snapshot, || {
                definitions(&snapshot, &uri, position_of(ARKUI_PAGE, name, 0))
            });
            assert_eq!(actual_loads, loads, "{name}, {files} noise files");
            assert_eq!(provider_reads, 0);
            assert_eq!(
                answer,
                vec![location_in(
                    &path_to_uri(&fixture.sdk_path(rel)),
                    text,
                    name,
                    text[..text.find(&format!("{name}(value")).unwrap()]
                        .matches(name)
                        .count()
                )]
            );
        }
        let graph = ModuleGraph::new(&snapshot);
        let (target, token) = graph.resolve_ambient_attribute("Text", "fontSize").unwrap();
        assert_eq!(target, fixture.sdk_path(TEXT_DTS_REL));
        let start = text_size::TextSize::try_from(TEXT_DTS.find("fontSize").unwrap()).unwrap();
        assert_eq!(
            token,
            text_size::TextRange::at(start, text_size::TextSize::from(8))
        );
        assert!(
            graph
                .resolve_ambient_attribute("Text", "missingMember")
                .is_none()
        );
        assert_eq!(graph.loaded_count(), 1);
        assert_eq!(io.read_count(), reads);
    }
}

#[test]
fn arkui_method_references_exclude_same_named_signature_parameters() {
    use arkts_lsp_test_support::arkui::{ARKUI_PAGE, COMMON_DTS, COMMON_DTS_REL, arkui};
    use arkts_lsp_test_support::snapshot::single_module_project;

    let common = COMMON_DTS.replace(
        "width(value: Length): T;",
        "width(value: Length): T;\n    outlineWidth(width: Length): T;",
    );
    let fixture = arkui().sdk_file(COMMON_DTS_REL, &common);
    let io = fixture.mem_io();
    let project = single_module_project(
        fixture.project_root(),
        &fixture.project_path("entry/src/main/ets"),
        &[],
        SdkVersions::default(),
        "arkui-signature-parameter-references",
    );
    let sdk = Arc::new(SdkModel::load(
        io.as_ref(),
        fixture.sdk_root().to_path_buf(),
    ));
    let mut host = AnalysisHost::with_loader_io(project, sdk, io);
    let path = fixture.project_path(AMBIENT_PAGE_REL);
    let uri = path_to_uri(&path);
    host.open(Document::from_path(uri.clone(), &path, 1, ARKUI_PAGE));
    assert!(host.preload_project().report.failures.is_empty());
    let sdk_uri = path_to_uri(&fixture.sdk_path(COMMON_DTS_REL));
    let position = position_of(ARKUI_PAGE, "width", 0);
    let declaration = location_in(
        &sdk_uri,
        &common,
        "width",
        common[..common.find("width(value").unwrap()]
            .matches("width")
            .count(),
    );
    let called = location_in(&uri, ARKUI_PAGE, "width", 0);
    let answer = references(&host.snapshot(), &uri, position, true);
    assert_eq!(answer, vec![declaration, called]);
}

/// **Union members**: a caret on a member access through an `A | B` result names
/// one member per constituent (`R0-MEMBER-RECEIVER-UNION-CARET`), so the
/// declaration set is the union of the constituents' declarations — and it is
/// still answered without a table walk. The union reader is the same-file one
/// (an imported factory's union result is a separate axis, pinned by
/// `member_receiver_inference.rs`), so the fixture is one document.
#[test]
fn a_union_member_caret_answers_every_constituent_without_a_table_walk() {
    const UNION_TEXT: &str = "\
export class Box {
  run(): number { return 1; }
}
export class Other {
  run(): number { return 2; }
}
export function make(): Box | Other {
  return new Box();
}
export const access = make().run();
";
    let io = register(32, LIB_TEXT);
    io.add_file(MAIN, UNION_TEXT);
    let mut host = host_with(project(), io.clone());
    host.open(Document::from_path(
        main_uri(),
        Path::new(MAIN),
        1,
        UNION_TEXT,
    ));
    let load = host.preload_project();
    assert!(!load.report.truncated, "{:?}", load.report);
    assert!(
        load.report.failures.is_empty(),
        "{:?}",
        load.report.failures
    );
    let snapshot = host.snapshot();
    let uri = main_uri();
    // Occurrence 2 of `run` is the access through the union result.
    let position = position_of(UNION_TEXT, "run", 2);
    let (definition, definition_loads, _) =
        cost(&snapshot, || definitions(&snapshot, &uri, position));
    assert_eq!(
        definition,
        vec![
            location_in(&uri, UNION_TEXT, "run", 0),
            location_in(&uri, UNION_TEXT, "run", 1),
        ],
        "both constituents' `run` declarations are the answer"
    );
    assert!(
        definition_loads <= 2,
        "the union caret loads the anchor document and the declaring file: {definition_loads} loads"
    );
    let (highlights, highlight_loads, _) =
        cost(&snapshot, || document_highlight(&snapshot, &uri, position));
    let ranges: Vec<lsp_types::Range> = highlights.iter().map(|item| item.range).collect();
    assert_eq!(
        ranges,
        vec![
            range_of(UNION_TEXT, "run", 0),
            range_of(UNION_TEXT, "run", 1),
            range_of(UNION_TEXT, "run", 2),
        ],
        "the in-file highlight is both constituents' declarations and the access \
         token — the access caret's own document's half of the reference set"
    );
    assert!(
        highlight_loads <= 2,
        "the union highlight loads its own document: {highlight_loads} loads"
    );
}

/// Returning edits must not enumerate the same project occurrence set twice.
/// The scaling oracle is references' one complete scan, including memo hits:
/// a second traversal hits the module cache but still repeats all binding work.
#[test]
fn rename_adds_only_one_occurrence_scan_when_the_table_grows() {
    let mut costs = Vec::new();
    for noise in [0, 64] {
        let (_io, snapshot) = table(noise);
        let uri = main_uri();
        let position = position_of(MAIN_TEXT, "pick", 1);
        let before = loads(&snapshot);
        assert!(!references(&snapshot, &uri, position, true).is_empty());
        let after_references = loads(&snapshot);
        let edit = rename(&snapshot, &uri, position, "taken")
            .expect("complete project")
            .expect("editable project symbol");
        assert_eq!(edit.changes.expect("changes").len(), 4);
        let after_rename = loads(&snapshot);
        costs.push((
            after_references.executions + after_references.hits - before.executions - before.hits,
            after_rename.executions + after_rename.hits
                - after_references.executions
                - after_references.hits,
        ));
        assert_eq!(snapshot.provider_reads(), 0);
    }
    assert_eq!(
        costs[1].1 - costs[0].1,
        costs[1].0 - costs[0].0,
        "unrelated files add one complete scan to rename, just as to references: {costs:?}"
    );
}

#[test]
fn lexical_parameter_reverse_queries_do_not_walk_unrelated_files() {
    let mut work = Vec::new();
    for noise in [0, 64] {
        let (_io, snapshot) = table(noise);
        let uri = main_uri();
        let position = position_of(MAIN_TEXT, "pick", 3);
        let before = loads(&snapshot);
        assert_eq!(
            references(&snapshot, &uri, position, true),
            vec![
                location_in(&uri, MAIN_TEXT, "pick", 2),
                location_in(&uri, MAIN_TEXT, "pick", 3),
            ]
        );
        assert!(prepare_rename(&snapshot, &uri, position).is_some());
        let edit = rename(&snapshot, &uri, position, "chosen")
            .unwrap()
            .unwrap();
        assert_eq!(edit.changes.as_ref().unwrap().len(), 1);
        assert_eq!(
            edit.changes
                .as_ref()
                .unwrap()
                .values()
                .next()
                .unwrap()
                .len(),
            2
        );
        let after = loads(&snapshot);
        work.push(after.executions + after.hits - before.executions - before.hits);
        assert_eq!(snapshot.provider_reads(), 0);
    }
    assert_eq!(
        work[0], work[1],
        "lexical bindings cannot be imported: {work:?}"
    );
}

#[test]
fn preparing_an_exported_symbol_uses_only_shorthand_candidate_files() {
    let mut work = Vec::new();
    for noise in [0, 64] {
        let (_io, snapshot) = table(noise);
        let uri = main_uri();
        let position = position_of(MAIN_TEXT, "pick", 1);
        let before = loads(&snapshot);
        let prepared = prepare_rename(&snapshot, &uri, position);
        assert!(prepared.is_some());
        let after = loads(&snapshot);
        work.push(after.executions + after.hits - before.executions - before.hits);
        let oracle = snapshot.with_member_candidate_limits(
            arkts_lsp::analysis::member_candidates::MemberCandidateLimits { max_bytes: 0 },
        );
        assert_eq!(prepared, prepare_rename(&oracle, &uri, position));
    }
    assert_eq!(
        work[0], work[1],
        "unrelated files cannot contain an unplaced shorthand: {work:?}"
    );
}

const INTRINSIC_ROOT: &str = "/n1279/intrinsic-project";
const INTRINSIC_ETS: &str = "/n1279/intrinsic-project/entry/src/main/ets";
const INTRINSIC_MAIN: &str = "/n1279/intrinsic-project/entry/src/main/ets/main.ets";
const INTRINSIC_SECOND: &str = "/n1279/intrinsic-project/entry/src/main/ets/second.ets";
const INTRINSIC_SHADOW: &str = "/n1279/intrinsic-project/entry/src/main/ets/shadow.ets";
const INTRINSIC_MAIN_TEXT: &str = "\
type Scalars = string | number | boolean | void | object | any | unknown | never | bigint | symbol;
type TrueLiteral = true;
const truth: true = true;
type FalseLiteral = false;
const falsity: false = false;
type NullLiteral = null;
const nothing: null = null;
type UndefinedLiteral = undefined;
const missing: undefined = undefined;
const prose = 'intrinsic words are not type syntax';
@Component
struct Holder {
  @State value: string = '';
}
function shadow(undefined: undefined): undefined {
  return undefined;
}
";
const INTRINSIC_SECOND_TEXT: &str = "\
export type More = string | number | boolean | void | object;
export const secondTrue: true = true;
export const secondFalse: false = false;
export const secondNull: null = null;
export const secondMissing: undefined = undefined;
export const keys = { string: 1, object: 2 };
export const prose = 'string';
";
const INTRINSIC_SHADOW_TEXT: &str = "\
type string = number;
type object = number;
type undefined = boolean;
const stringValue: string = 1 as string;
const objectValue: object = 1 as object;
const undefined = 1;
const undefinedValue: undefined = undefined;
";

fn intrinsic_project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(INTRINSIC_ROOT),
        workspace_uri: path_to_uri(Path::new(INTRINSIC_ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(INTRINSIC_ROOT).join("entry"),
            source_root: PathBuf::from(INTRINSIC_ETS),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "n1279-intrinsic-references".to_string(),
    })
}

fn intrinsic_host() -> (AnalysisHost, String) {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(INTRINSIC_MAIN, INTRINSIC_MAIN_TEXT)
        .add_file(INTRINSIC_SECOND, INTRINSIC_SECOND_TEXT)
        .add_file(INTRINSIC_SHADOW, INTRINSIC_SHADOW_TEXT);
    let uri = path_to_uri(Path::new(INTRINSIC_MAIN));
    let mut host = host_with(intrinsic_project(), io);
    host.open(Document::from_path(
        uri.clone(),
        Path::new(INTRINSIC_MAIN),
        1,
        INTRINSIC_MAIN_TEXT,
    ));
    let load = host.preload_project();
    assert!(!load.report.truncated, "{:?}", load.report);
    assert!(load.report.failures.is_empty(), "{:?}", load.report);
    (host, uri)
}

fn intrinsic_locations(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    text: &str,
    name: &str,
) -> Vec<lsp_types::Location> {
    references(snapshot, uri, position_of(text, name, 0), true)
}

#[test]
fn intrinsic_keywords_and_literals_reference_only_syntax_uses() {
    let (host, uri) = intrinsic_host();
    let snapshot = host.snapshot();
    let reads = snapshot.provider_reads();
    for (name, expected) in [
        ("string", 3),
        ("number", 4),
        ("boolean", 3),
        ("void", 2),
        ("object", 2),
        ("any", 1),
        ("unknown", 1),
        ("never", 1),
        ("bigint", 1),
        ("symbol", 1),
        ("true", 5),
        ("false", 5),
        ("null", 5),
        ("undefined", 7),
    ] {
        let locations = intrinsic_locations(&snapshot, &uri, INTRINSIC_MAIN_TEXT, name);
        assert_eq!(
            locations.len(),
            expected,
            "{name} references: {locations:#?}"
        );
        if matches!(name, "string" | "object" | "undefined") {
            assert!(
                locations.iter().all(|location| {
                    location.uri.as_str() != path_to_uri(Path::new(INTRINSIC_SHADOW))
                }),
                "same-named declarations, aliases and value shadows stay out of {name}: \
                 {locations:#?}"
            );
        }
    }
    assert_eq!(
        snapshot.provider_reads(),
        reads,
        "preloaded intrinsic references perform no provider reads"
    );

    let before = snapshot.member_candidate_stats();
    let repeated = intrinsic_locations(&snapshot, &uri, INTRINSIC_MAIN_TEXT, "string");
    let after = snapshot.member_candidate_stats();
    assert_eq!(repeated.len(), 3);
    assert_eq!(
        after.intrinsic_reference_cache_hits,
        before.intrinsic_reference_cache_hits + 1
    );
    assert_eq!(after.query_lex_files, before.query_lex_files);
    assert_eq!(
        after.intrinsic_reference_cache_inserts,
        before.intrinsic_reference_cache_inserts
    );
    assert!(after.exact_reference_cache_resident_bytes > 0);
}

#[test]
fn intrinsic_references_match_the_disabled_candidate_oracle_and_follow_open_edits() {
    let (mut host, uri) = intrinsic_host();
    let snapshot = host.snapshot();
    let exact = snapshot
        .clone()
        .with_member_candidate_limits(MemberCandidateLimits::new(0));
    for (name, expected) in [
        ("string", 3),
        ("number", 4),
        ("boolean", 3),
        ("void", 2),
        ("object", 2),
        ("any", 1),
        ("unknown", 1),
        ("never", 1),
        ("bigint", 1),
        ("symbol", 1),
        ("true", 5),
        ("false", 5),
        ("null", 5),
        ("undefined", 7),
    ] {
        let indexed = intrinsic_locations(&snapshot, &uri, INTRINSIC_MAIN_TEXT, name);
        let disabled = intrinsic_locations(&exact, &uri, INTRINSIC_MAIN_TEXT, name);
        assert_eq!(indexed.len(), expected, "{name}");
        assert_eq!(disabled, indexed, "{name} exact fallback");
    }
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(exact.provider_reads(), 0);

    const EDITED: &str = "\
type Scalars = string | number | boolean | void | object | any | unknown | never | bigint | symbol;
type TrueLiteral = true;
const truth: true = true;
type FalseLiteral = false;
const falsity: false = false;
type NullLiteral = null;
const nothing: null = null;
type UndefinedLiteral = undefined;
const missing: undefined = undefined;
const prose = 'intrinsic words are not type syntax';
@Component
struct Holder {
  @State value: string = '';
}
function shadow(undefined: undefined): undefined {
  return undefined;
}
let extra: string;
";
    host.open(Document::from_path(
        uri.clone(),
        Path::new(INTRINSIC_MAIN),
        2,
        EDITED,
    ));
    let edited = host.snapshot();
    assert_eq!(
        intrinsic_locations(&edited, &uri, EDITED, "string").len(),
        4,
        "the open overlay contributes its new intrinsic occurrence"
    );
    assert_eq!(
        intrinsic_locations(&snapshot, &uri, INTRINSIC_MAIN_TEXT, "string").len(),
        3,
        "the captured snapshot keeps its own answer"
    );
    assert_eq!(edited.provider_reads(), snapshot.provider_reads());
}

#[test]
fn intrinsic_references_skip_a_known_path_without_a_source_parse() {
    let (mut host, uri) = intrinsic_host();
    // A published input with no source language is in `known_paths` but has no
    // parse. One such candidate must not erase the occurrences the readable
    // files prove.
    const UNSOURCED: &str = "/n1279/intrinsic-project/entry/oh-package.json5";
    let mut change = InputTransaction::new();
    change.set_file(
        Path::new(UNSOURCED),
        Arc::from("type Ghost = string;"),
        None,
        None,
    );
    host.apply(change);
    let snapshot = host
        .snapshot()
        .with_member_candidate_limits(MemberCandidateLimits::new(0));
    assert!(
        snapshot
            .known_paths()
            .iter()
            .any(|path| path == Path::new(UNSOURCED))
    );
    let file_id = snapshot
        .file_id_for_path(Path::new(UNSOURCED))
        .expect("the published input is interned");
    assert!(
        snapshot.parse_id(file_id).is_none(),
        "the unsourced input has no parse to contribute"
    );
    let locations = intrinsic_locations(&snapshot, &uri, INTRINSIC_MAIN_TEXT, "string");
    assert_eq!(
        locations.len(),
        3,
        "the unparseable candidate is skipped, not the whole set: {locations:#?}"
    );
}
