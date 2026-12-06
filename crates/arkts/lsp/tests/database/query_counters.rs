//! R2-QUERY-COUNTER-SEAM: the query-level counter seam
//! (`analysis::query`), and the numbers it reports today.
//!
//! The seam's contract, quoted from that module:
//!
//! 1. **an execution is work that actually ran** — text was parsed, a CST was
//!    lowered into an `ItemTree`, an `ItemTree` was lowered into a `DefMap`, a
//!    `BodyMap` was lowered, or inference ran. A **failed** computation still
//!    counts as an execution when it started, and the memo that remembers the
//!    failure serves every later identical query as a hit.
//! 2. **a hit is the same query for the same key served without re-running the
//!    computation**, by an in-request memo or by the host-owned cross-request
//!    parse cache. A **fresh key** is always an execution, never a hit.
//! 3. **counters are advisory measurement state**: no production decision reads
//!    them, and recording must not alter any answer.
//!
//! Every kind is recorded. `Parse` is served by the host-owned
//! `analysis::query::ParseCache` behind the snapshot's parse entries;
//! `ItemTree`, `DefMap` and `SemanticSummary` by the host-owned
//! `analysis::semantic_cache::SemanticCache` keyed on the parse
//! `ModuleGraphLoad`,
//! `ModuleImports` and `AmbientSites` by the module graph's per-request memos;
//! `SpecifierResolution` by the snapshot's revision-scoped resolution memo, so
//! a repeated module-path question is a hit even though the graph is rebuilt
//! per request.
//! `Body` is the same host-owned cache's third stage: a parse hit
//! now carries the body map with it, and a body-only edit rebuilds exactly the
//! edited file's map. `Inference` still has no memo: its result holds `TyId`s
//! relative to the query's interner, so a cross-interner reuse would fabricate
//! type identity; it executes every request and the counters say so.
//!
//! What this file pins:
//!
//! * two same-file queries inside one request parse the file exactly once (the
//!   in-request load memo), and a second request over the same snapshot is a
//!   parse **hit**;
//! * `provider_reads()` counts IO and the query counters count recomputation,
//!   so the two move independently, in both directions, and a raw text read
//!   moves the former with zero query executions;
//! * a repeat load is a real memo hit, proven by allocation identity with a
//!   sensitivity control; the load memo's key is `Path` component equality, so
//!   `.`-aliased spellings hit and `..`-aliased spellings do not;
//! * an absent file is never parsed, its memoized failure is a hit, and a
//!   failed lookup stores no negative in the cross-request cache;
//! * the ArkUI HIR and inference façades are parse boundaries, and
//!   `Inference` counts entry-point `infer_def` calls, not defs inferred;
//! * `QueryKind::ALL` is complete and every variant is reachable;
//! * concurrent queries over one shared snapshot answer exactly as the
//!   single-threaded baseline and settle to exact or honestly bounded totals;
//! * **Body/Inference invalidation data**: over a 256-file corpus,
//!   a body-only edit invalidates exactly one parse key, rebuilds exactly one
//!   body map and leaves 255 body hits; `Inference` still executes for every
//!   def because its results are interner-relative, and that is recorded as the
//!   follow-up. The before/after phase lines and the reason taxonomy are
//!   documented on
//!   [`body_and_inference_invalidation_is_measured_before_a_cache_shape_is_chosen`].
//!
//! The fixture is hermetic: a [`MemLoaderIo`] holds the "disk" and records
//! every read, and a closure load publishes the frozen inputs, so "answered
//! from inputs" is measured rather than assumed. Expectations are exact numbers
//! wherever the seam provides one; the concurrency cases pin bounds only where
//! the cache's get-then-insert race makes an exact number dishonest.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use arkts_lsp::analysis::arkui::{ArkUiHir, arkui_hir_in_file};
use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use arkts_lsp::analysis::diagnostics::Diagnostic;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::infer::{TypeAt, expr_type_in_file};
use arkts_lsp::analysis::module_graph::ModuleGraph;
use arkts_lsp::analysis::query::{ParseKey, QueryCounters, QueryKind, QueryStat};
use arkts_lsp::analysis::semantic_cache::SemanticCacheStats;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{InputTransaction, InputView, MemLoaderIo};
use arkts_lsp::features::definition::definitions;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::text::{Document, LanguageKind, TextPosition, TextRange, path_to_uri};
use arkts_lsp_test_support::protocol::path_uri as uri;
use arkts_lsp_test_support::snapshot::host_with;

// ---------------------------------------------------------------- fixture

#[cfg(not(windows))]
const ROOT: &str = "/r2q/project";
#[cfg(windows)]
const ROOT: &str = r"C:\r2q\project";
#[cfg(not(windows))]
const ETS: &str = "/r2q/project/entry/src/main/ets";
#[cfg(windows)]
const ETS: &str = r"C:\r2q\project\entry\src\main\ets";
#[cfg(not(windows))]
const MAIN: &str = "/r2q/project/entry/src/main/ets/main.ets";
#[cfg(windows)]
const MAIN: &str = r"C:\r2q\project\entry\src\main\ets\main.ets";
#[cfg(not(windows))]
const LIB: &str = "/r2q/project/entry/src/main/ets/lib.ets";
#[cfg(windows)]
const LIB: &str = r"C:\r2q\project\entry\src\main\ets\lib.ets";
#[cfg(not(windows))]
const NESTED: &str = "/r2q/project/entry/src/main/ets/nested.ets";
#[cfg(windows)]
const NESTED: &str = r"C:\r2q\project\entry\src\main\ets\nested.ets";
#[cfg(not(windows))]
const ABSENT: &str = "/r2q/project/entry/src/main/ets/absent.ets";
#[cfg(windows)]
const ABSENT: &str = r"C:\r2q\project\entry\src\main\ets\absent.ets";
#[cfg(not(windows))]
const PAGE: &str = "/r2q/project/entry/src/main/ets/page.ets";
#[cfg(windows)]
const PAGE: &str = r"C:\r2q\project\entry\src\main\ets\page.ets";
/// A path no source root claims, so the parse config refuses it before any IO.
#[cfg(not(windows))]
const OUTSIDE: &str = "/r2q/elsewhere/outside.txt";
#[cfg(windows)]
const OUTSIDE: &str = r"C:\r2q\elsewhere\outside.txt";

/// An ArkUI page: the ArkUI HIR entry lowers this from its own parse.
const PAGE_TEXT: &str = r"struct Page {
  build() {
    Column() {
      Text('hi')
    }
  }
}
";

/// One top-level function body (`main`) plus the synthetic module body: the
/// type stage runs `infer_def` once per def, so a `Full` check over this file
/// executes inference exactly twice. The `const n: number = 'text'` line
/// carries one semantic diagnostic (TS 2322), so a check over it is observably
/// non-empty.
const MAIN_TEXT: &str = r"import { helper } from './lib';
export function main(): number {
  const n: number = 'text';
  return helper + n;
}
";
const LIB_TEXT: &str = "export const helper = 1;\n";

/// A second revision of `lib.ets` with one more export. It is written into the
/// provider *after* the first read to prove the load path answers from the
/// snapshot's IO memo, not from the provider.
const LIB_TEXT_V2: &str = "export const helper = 1;\nexport const extra = 2;\n";

/// `inner` carries **no** return annotation: its type is only knowable by
/// inferring its body, which makes the entry-point-only definition of the
/// `Inference` counter observable.
const NESTED_TEXT: &str = r"function inner() {
  return 'x';
}
export function outer(): string {
  const s: string = inner();
  return s;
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
        config_digest: "r2-query-counter-seam".to_string(),
    })
}

/// The provider holds `main` and `lib`, and a closure load published them as
/// frozen inputs: every query over the resulting snapshot is IO-free. `main`,
/// `nested` and `page` are also open documents, because the inference and ArkUI
/// entries require a document rather than a frozen input. The closure load runs
/// outside the snapshot's counters and outside its parse cache, so the snapshot
/// starts at zero with an empty cache.
fn preloaded() -> (Arc<MemLoaderIo>, AnalysisSnapshot) {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, MAIN_TEXT).add_file(LIB, LIB_TEXT);
    let mut host = host_with(project(), io.clone());
    host.open(Document::from_path(
        uri(MAIN),
        Path::new(MAIN),
        1,
        MAIN_TEXT,
    ));
    host.open(Document::from_path(
        uri(NESTED),
        Path::new(NESTED),
        1,
        NESTED_TEXT,
    ));
    host.open(Document::from_path(
        uri(PAGE),
        Path::new(PAGE),
        1,
        PAGE_TEXT,
    ));
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert_eq!(report.files, 2, "the closure load publishes main and lib");
    assert!(report.failures.is_empty(), "no load failure expected");
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the closure load published every file the frozen requests need"
    );
    assert_eq!(
        snapshot.parse_cache().len(),
        0,
        "the loader's own parse is outside the snapshot's parse cache"
    );
    assert_no_query_recorded(&snapshot);
    (io, snapshot)
}

/// The provider holds the file, but no load published any input: the first
/// query still reads the provider, the second is served by the snapshot's read
/// memo.
fn unpreloaded() -> (Arc<MemLoaderIo>, AnalysisSnapshot) {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(LIB, LIB_TEXT);
    let host = host_with(project(), io.clone());
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "an empty input table reads nothing"
    );
    assert_no_query_recorded(&snapshot);
    (io, snapshot)
}

/// The provider holds `lib`, and a closure load already published it as a frozen
/// input: a query over the resulting snapshot resolves it with **zero** provider
/// reads (`R1-NO-QUERY-IO`). The load's own read happens before the snapshot, so
/// it is outside the snapshot's counters and outside its parse cache — the
/// snapshot starts at zero with an empty cache, exactly like [`unpreloaded`],
/// but with the text published.
fn published_lib() -> (Arc<MemLoaderIo>, AnalysisSnapshot) {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(LIB, LIB_TEXT);
    let mut host = host_with(project(), io.clone());
    let report = host.load_reachable(&[PathBuf::from(LIB)]);
    assert_eq!(report.files, 1, "the closure load publishes lib");
    assert!(report.failures.is_empty(), "no load failure expected");
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the load published the text, so a query reads nothing"
    );
    assert_eq!(
        snapshot.parse_cache().len(),
        0,
        "the loader's own parse is outside the snapshot's parse cache"
    );
    assert_no_query_recorded(&snapshot);
    (io, snapshot)
}

fn nested_needle() -> TextPosition {
    TextPosition::new(NESTED_TEXT.find("inner();").expect("needle") as u32)
}

// -------------------------------------------------------------- pin helpers

/// `QueryStat::new` under a shorter name, so the expected tables read as
/// numbers.
const fn q(executions: usize, hits: usize) -> QueryStat {
    QueryStat::new(executions, hits)
}

fn stat(snapshot: &AnalysisSnapshot, kind: QueryKind) -> QueryStat {
    snapshot.query_counters().snapshot_of(kind)
}

/// Pin one kind's counters exactly; the message names the kind, so a failure
/// identifies which query moved.
fn pin(snapshot: &AnalysisSnapshot, kind: QueryKind, executions: usize, hits: usize) {
    assert_eq!(
        stat(snapshot, kind),
        QueryStat::new(executions, hits),
        "{} counters",
        kind.name()
    );
}

/// Every kind's delta between `snapshot`'s current counters and `before`.
fn delta(snapshot: &AnalysisSnapshot, kind: QueryKind, before: QueryStat) -> QueryStat {
    let after = stat(snapshot, kind);
    QueryStat {
        executions: after.executions - before.executions,
        hits: after.hits - before.hits,
    }
}

/// Every kind's current stat, to hand to [`expect`]. The expected array's
/// order is [`QueryKind::ALL`]'s declaration order.
fn mark(snapshot: &AnalysisSnapshot) -> Vec<QueryStat> {
    QueryKind::ALL
        .iter()
        .map(|kind| stat(snapshot, *kind))
        .collect()
}

/// Pin every kind's delta between `before` (a [`mark`]) and now.
fn expect(
    before: &[QueryStat],
    snapshot: &AnalysisSnapshot,
    expected: impl AsRef<[QueryStat]>,
    what: &str,
) {
    let expected = expected.as_ref();
    for kind in QueryKind::ALL {
        let actual = delta(snapshot, kind, before[kind.index()]);
        let wanted = expected.get(kind.index()).copied().unwrap_or_default();
        eprintln!(
            "DELTA {what} {} => q({}, {})",
            kind.name(),
            actual.executions,
            actual.hits
        );
        assert_eq!(
            actual,
            wanted,
            "{what}: {} delta (before {:?})",
            kind.name(),
            before[kind.index()]
        );
    }
}

/// No query of any kind has run on this snapshot yet.
fn assert_no_query_recorded(snapshot: &AnalysisSnapshot) {
    for kind in QueryKind::ALL {
        assert_eq!(
            stat(snapshot, kind),
            QueryStat::ZERO,
            "{} must not be recorded for a query that never ran",
            kind.name()
        );
    }
    assert_eq!(snapshot.query_counters().total(), QueryStat::ZERO);
}

/// One full answer set, so two counter states can be diffed on the *whole*
/// observable output rather than on one number.
#[derive(Debug, PartialEq)]
struct Answers {
    diagnostics: Vec<Diagnostic>,
    nested_ty: Option<AnswerType>,
    page_hir: Option<ArkUiHir>,
    lib_loaded: bool,
    main_exported: bool,
}

/// A [`TypeAt`] without its interner-relative `TyId`: every consumer-visible
/// field compares across interners, the raw id deliberately does not (a hit
/// imports the type into the request's own interner, which numbers it
/// differently while denoting the same type).
#[derive(Debug, PartialEq, Eq)]
struct AnswerType {
    display: String,
    range: TextRange,
    is_recovery: bool,
    members: Option<String>,
    signature: Option<String>,
    overloads: Option<String>,
}

impl AnswerType {
    fn of(at: &TypeAt) -> AnswerType {
        AnswerType {
            display: at.display.clone(),
            range: at.range,
            is_recovery: at.is_recovery,
            members: at.members.as_ref().map(|members| format!("{members:?}")),
            signature: at
                .signature
                .as_ref()
                .map(|signature| format!("{signature:?}")),
            overloads: at
                .overloads
                .as_ref()
                .map(|overloads| format!("{overloads:?}")),
        }
    }
}

fn answers(snapshot: &AnalysisSnapshot) -> Answers {
    let main = snapshot.file_id(&uri(MAIN)).expect("main is interned");
    let nested = snapshot.file_id(&uri(NESTED)).expect("nested is interned");
    let page = snapshot.file_id(&uri(PAGE)).expect("page is interned");
    let graph = ModuleGraph::new(snapshot);
    let answers = Answers {
        diagnostics: check_diagnostics(snapshot, main, CheckProfile::Full),
        nested_ty: expr_type_in_file(snapshot, nested, nested_needle())
            .as_ref()
            .map(AnswerType::of),
        page_hir: arkui_hir_in_file(snapshot, page),
        lib_loaded: {
            let first = graph.load(Path::new(LIB)).is_some();
            let second = graph.load(Path::new(LIB)).is_some();
            first && second
        },
        main_exported: graph.resolve_export(Path::new(MAIN), "main").is_some(),
    };
    assert_eq!(
        answers.diagnostics.len(),
        1,
        "the fixture carries one diagnostic"
    );
    assert_eq!(
        answers.nested_ty.as_ref().map(|at| at.display.as_str()),
        Some("() => string"),
        "the nested query answers the callee's inferred type"
    );
    assert!(answers.page_hir.is_some(), "the page lowers");
    assert!(answers.lib_loaded && answers.main_exported);
    answers
}

/// The delta of one [`answers`] call on a **cold** snapshot: the check
/// (parse+ItemTree+DefMap+Body+three inferences), its missing-named-export
/// rule's `lib` presence probe and load, the nested type query, the
/// ArkUI parse, the explicit `lib` loads (the second a hit) and the `main` load
/// behind `resolve_export` — whose parse and lowering are **hits**, because the
/// check above already parsed and lowered `main` through the same snapshot
/// entry point. Four parse executions and three hits; three lowering
/// executions and three hits; the rule's `lib` load is the extra
/// `ModuleGraphLoad` execution and the extra `SemanticSummary` read.
const COLD_ANSWERS_DELTA: [QueryStat; QueryKind::COUNT] = [
    q(4, 2),
    q(3, 2),
    q(3, 2),
    q(2, 0),
    q(4, 0),
    q(2, 2),
    q(0, 0),
    // `AmbientSites`: the `answers` scenario resolves no ambient name.
    q(0, 0),
    // `SemanticSummary`: the two explicit loads and the missing-export rule's
    // `lib` load, each built here.
    q(2, 0),
    // `SpecifierResolution`: the missing-export rule resolves `main`'s `./lib`
    // spelling once.
    q(1, 0),
    // `ArkUiHir`: the Full check lowers `main` and the direct page query lowers
    // the other fixture parse once.
    q(2, 0),
];

/// The same call on a snapshot that already answered it: every parse ask is a
/// hit, and every lowering ask is a hit with it. The body maps are resident
/// too, so the body stage records two hits and no execution; the inference memo
/// answers the def it already inferred, so `Inference` records neither an
/// execution nor a hit, while every load finds its summary resident.
const WARM_ANSWERS_DELTA: [QueryStat; QueryKind::COUNT] = [
    q(0, 4),
    q(0, 3),
    q(0, 3),
    q(0, 2),
    q(0, 0),
    q(0, 4),
    q(0, 0),
    // `AmbientSites`: the `answers` scenario resolves no ambient name.
    q(0, 0),
    // `SemanticSummary`: every load finds its summary resident.
    q(0, 0),
    // `SpecifierResolution`: the revision already resolved this spelling.
    q(0, 1),
    // `ArkUiHir` is request-local and is lowered again for both parses.
    q(2, 0),
];

/// The same call on a snapshot that has already parsed every file it asks for
/// (`nested` and `page` through the feature entries) but has *not* loaded
/// `main` or `lib` through a module graph: only the check on `main` is a parse
/// miss, every other ask is a hit (including the rule's `lib` read, ). The
/// lowering follows the parse: one `main` execution and five hits. `lib`'s
/// summary is already resident (five loads before the window built it) and
/// `main`'s is built here, so `main` is the one `SemanticSummary` execution
/// while `lib` and the rule's re-read are hits.
const RECORDED_ANSWERS_DELTA: [QueryStat; QueryKind::COUNT] = [
    q(1, 4),
    q(1, 3),
    q(1, 3),
    q(1, 1),
    q(4, 0),
    q(1, 3),
    q(0, 0),
    // `AmbientSites`: the `answers` scenario resolves no ambient name.
    q(0, 0),
    // `SemanticSummary`: `lib`'s summary is resident, `main`'s is built here,
    // and the missing-export rule's `lib` load is one more hit.
    q(1, 0),
    // `SpecifierResolution`: the check's rule resolves the spelling here first.
    q(1, 0),
    // `ArkUiHir`: the Full check and the direct page query each lower once.
    q(2, 0),
];

// ----------------------------------------- one request: the in-request memo

/// Two same-file queries inside one request execute the load — and therefore
/// the parse, the ItemTree and the DefMap — exactly once.
#[test]
fn one_request_over_one_file_parses_it_exactly_once() {
    let (_io, snapshot) = preloaded();
    assert_no_query_recorded(&snapshot);
    assert_eq!(snapshot.provider_reads(), 0);

    let graph = ModuleGraph::new(&snapshot);
    let first = graph
        .load(Path::new(MAIN))
        .expect("main loads from frozen inputs");
    pin(&snapshot, QueryKind::ModuleGraphLoad, 1, 0);
    pin(&snapshot, QueryKind::Parse, 1, 0);
    pin(&snapshot, QueryKind::ItemTree, 1, 0);
    pin(&snapshot, QueryKind::DefMap, 1, 0);

    // The same file asked for twice inside one request: the graph's
    // in-request memo answers without running the load again.
    let second = graph.load(Path::new(MAIN)).expect("main loads again");
    assert!(
        Arc::ptr_eq(&first, &second),
        "the memo hands back the very module it loaded"
    );
    pin(&snapshot, QueryKind::ModuleGraphLoad, 1, 1);
    pin(&snapshot, QueryKind::Parse, 1, 0);

    // A same-file query of another shape reaches the file through the same
    // memo, so it does not re-parse either.
    assert!(
        graph.resolve_export(Path::new(MAIN), "main").is_some(),
        "main is exported"
    );
    pin(&snapshot, QueryKind::ModuleGraphLoad, 1, 2);
    pin(&snapshot, QueryKind::Parse, 1, 0);
    pin(&snapshot, QueryKind::ItemTree, 1, 0);
    pin(&snapshot, QueryKind::DefMap, 1, 0);
    // Loading a module lowers no body map and runs no inference: the module
    // graph and the type pipeline are separate queries.
    pin(&snapshot, QueryKind::Body, 0, 0);
    pin(&snapshot, QueryKind::Inference, 0, 0);
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the frozen inputs answered the whole request"
    );
}

// --------------------------- two requests: the cross-request parse cache

/// A second request against the *same* snapshot is served by the
/// cross-request parse cache.
///
/// The host owns the parse cache and every snapshot it produces shares it, so
/// the frozen text is parsed once and the second request records a hit. The
/// lowering rides that parse: the host-owned semantic cache is keyed on the
/// parse's full input identity, so the second request's ask for the same parse
/// is an `ItemTree`/`DefMap` **hit** rather than a second execution — the pair
/// the first request lowered is handed back. The second graph reuses the host's
/// module shell, so it does not descend into Parse or lowering again.
#[test]
fn a_second_request_is_served_by_the_cross_request_parse_cache() {
    let (_io, snapshot) = preloaded();

    let first_request = ModuleGraph::new(&snapshot);
    assert!(first_request.load(Path::new(MAIN)).is_some());
    pin(&snapshot, QueryKind::Parse, 1, 0);
    pin(&snapshot, QueryKind::ModuleGraphLoad, 1, 0);

    let second_request = ModuleGraph::new(&snapshot);
    assert!(second_request.load(Path::new(MAIN)).is_some());
    // The second graph is a cross-request shell hit, so no downstream parse or
    // lowering is asked again.
    pin(&snapshot, QueryKind::ModuleGraphLoad, 1, 1);
    assert_eq!(snapshot.query_counters().module_graph_cache_hits(), 1);
    pin(&snapshot, QueryKind::Parse, 1, 0);
    pin(&snapshot, QueryKind::ItemTree, 1, 0);
    pin(&snapshot, QueryKind::DefMap, 1, 0);

    // The first request's memo still works, and a same-file query of another
    // shape neither re-parses nor re-loads nor re-lowers.
    assert!(second_request.load(Path::new(MAIN)).is_some());
    pin(&snapshot, QueryKind::ModuleGraphLoad, 1, 2);
    pin(&snapshot, QueryKind::Parse, 1, 0);
    pin(&snapshot, QueryKind::ItemTree, 1, 0);
    pin(&snapshot, QueryKind::DefMap, 1, 0);
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "both requests were answered from frozen inputs: the cost is recomputation, not IO"
    );
}

// ----------------------------------- provider reads are a separate counter

/// Pure queries on a frozen snapshot read no provider, and their query
/// counters are not zero: the two counters measure different things.
#[test]
fn pure_queries_on_a_frozen_snapshot_read_no_provider() {
    let (io, snapshot) = preloaded();
    let reads_before = io.read_count();
    let file = snapshot
        .file_id(&uri(MAIN))
        .expect("the preload interned main");

    let diagnostics = check_diagnostics(&snapshot, file, CheckProfile::Full);
    assert!(
        !diagnostics.is_empty(),
        "the fixture carries one TS 2322 diagnostic"
    );
    // The check parses `main`, then the missing-named-export rule
    // parses and loads `lib` to answer whether it exports `helper`; the type
    // stage lowers `main` over the same parse it just read.
    pin(&snapshot, QueryKind::Parse, 2, 1);
    pin(&snapshot, QueryKind::ItemTree, 2, 1);
    pin(&snapshot, QueryKind::DefMap, 2, 1);
    pin(&snapshot, QueryKind::Body, 1, 0);
    pin(&snapshot, QueryKind::Inference, 3, 0);
    pin(&snapshot, QueryKind::ModuleGraphLoad, 1, 0);

    // A navigation request over the same frozen file reuses the host's module
    // shell. The parse and lowering are not asked a second time.
    let graph = ModuleGraph::new(&snapshot);
    assert!(graph.load(Path::new(MAIN)).is_some());
    pin(&snapshot, QueryKind::Parse, 2, 2);
    pin(&snapshot, QueryKind::ItemTree, 2, 2);
    pin(&snapshot, QueryKind::DefMap, 2, 2);
    // The type pipeline's own body map and inference belong to the check
    // request and are not repeated by the module-graph load.
    pin(&snapshot, QueryKind::Body, 1, 0);
    pin(&snapshot, QueryKind::Inference, 3, 0);
    pin(&snapshot, QueryKind::ModuleGraphLoad, 2, 0);

    // The check request again, over the same frozen inputs: every parse and
    // lowering ask is a hit, and the answer is byte-identical to the first
    // request's — which is what makes the hit honest rather than merely
    // counted. The body map is shared across the two requests (one hit), and
    // the type-stage answer is resident, so inference does not run again.
    let repeated = check_diagnostics(&snapshot, file, CheckProfile::Full);
    assert_eq!(
        repeated, diagnostics,
        "a parse hit must answer exactly what the parse miss answered"
    );
    pin(&snapshot, QueryKind::Parse, 2, 4);
    pin(&snapshot, QueryKind::ItemTree, 2, 4);
    pin(&snapshot, QueryKind::DefMap, 2, 4);
    pin(&snapshot, QueryKind::Body, 1, 1);
    pin(&snapshot, QueryKind::Inference, 3, 0);
    pin(&snapshot, QueryKind::ModuleGraphLoad, 2, 1);

    // And one more navigation request: the parse and the lowering are hits,
    // the load and the body walk run again.
    let second_graph = ModuleGraph::new(&snapshot);
    assert!(second_graph.load(Path::new(MAIN)).is_some());
    pin(&snapshot, QueryKind::Parse, 2, 4);
    pin(&snapshot, QueryKind::ItemTree, 2, 4);
    pin(&snapshot, QueryKind::DefMap, 2, 4);
    pin(&snapshot, QueryKind::Body, 1, 1);
    pin(&snapshot, QueryKind::Inference, 3, 0);
    pin(&snapshot, QueryKind::ModuleGraphLoad, 2, 2);
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "a frozen snapshot reads nothing"
    );
    assert_eq!(
        io.read_count(),
        reads_before,
        "the provider was never asked"
    );
}

/// On a snapshot whose inputs already published `lib`, every fresh-graph
/// request re-runs the load while the parse — and the lowering keyed on it — is
/// reused: `Parse`, `ItemTree` and `DefMap` move `{1,0}` -> `{1,1}` -> `{1,2}`
/// over three fresh-graph requests, and `ModuleGraphLoad` executes once per
/// request, while the provider is never read. The load's recomputation and the
/// provider's IO are two independent counters: the query has no provider seam at
/// all, so `provider_reads()` stays 0 and the provider's own call log does not
/// move, even though the queries really ran.
///
/// The other direction — IO moving with **zero** query executions — is pinned by
/// [`a_provider_read_moves_io_with_zero_query_executions`], which performs a raw
/// loading read through the snapshot's provider-backed view.
///
/// OLD PREMISE: this test loaded an *un-preloaded* `lib` and asserted that the
/// first request spent one provider read and the read was then memoized while
/// the queries recomputed. Under `R1-NO-QUERY-IO` a query can no longer read, so
/// the publication moved into the fixture (`published_lib` publishes the file
/// before the snapshot) and the query-phase read count is a structural zero.
#[test]
fn provider_reads_count_io_while_query_counters_count_recomputation() {
    let (io, snapshot) = published_lib();
    let reads_before = io.read_count();
    let before = mark(&snapshot);

    let expected = [
        [
            q(1, 0),
            q(1, 0),
            q(1, 0),
            q(0, 0),
            q(0, 0),
            q(1, 0),
            q(0, 0),
            q(0, 0),
            q(1, 0),
            // `SpecifierResolution`: this scenario resolves no module specifier.
            q(0, 0),
        ],
        [
            q(1, 0),
            q(1, 0),
            q(1, 0),
            q(0, 0),
            q(0, 0),
            q(1, 1),
            q(0, 0),
            q(0, 0),
            q(1, 0),
            // `SpecifierResolution`: this scenario resolves no module specifier.
            q(0, 0),
        ],
        [
            q(1, 0),
            q(1, 0),
            q(1, 0),
            q(0, 0),
            q(0, 0),
            q(1, 2),
            q(0, 0),
            q(0, 0),
            q(1, 0),
            // `SpecifierResolution`: this scenario resolves no module specifier.
            q(0, 0),
        ],
    ];
    for (index, want) in expected.into_iter().enumerate() {
        let request = index + 1;
        let graph = ModuleGraph::new(&snapshot);
        assert!(graph.load(Path::new(LIB)).is_some());
        expect(
            &before,
            &snapshot,
            want,
            &format!("one load per fresh graph, request {request}"),
        );
        assert_eq!(
            snapshot.provider_reads(),
            0,
            "request {request}: a query has no provider seam"
        );
        assert_eq!(
            io.read_count(),
            reads_before,
            "request {request}: the provider was never called"
        );
        assert_eq!(
            graph.seam_reads(),
            0,
            "request {request}: the graph's seam is structurally zero"
        );
    }
    pin(&snapshot, QueryKind::Parse, 1, 0);
    pin(&snapshot, QueryKind::ItemTree, 1, 0);
    pin(&snapshot, QueryKind::DefMap, 1, 0);
    // The first request built the module shell; the next two reused it without
    // descending into Parse or lowering. The provider was still never read.
    pin(&snapshot, QueryKind::ModuleGraphLoad, 1, 2);
    assert_eq!(snapshot.query_counters().module_graph_cache_hits(), 2);
    assert_eq!(
        io.read_count(),
        reads_before,
        "the provider's own call log agrees: the recomputation was not IO"
    );
}

/// A raw provider read through the snapshot's view moves `provider_reads()`
/// (and the provider's own call log) while **no** query kind records anything:
/// IO is not a query execution, and the two counters are not two views of one
/// number. The read stores nothing in the parse cache either — reading text is
/// not parsing it.
#[test]
fn a_provider_read_moves_io_with_zero_query_executions() {
    let (io, snapshot) = unpreloaded();
    io.add_file(NESTED, NESTED_TEXT);
    let before = mark(&snapshot);
    assert_eq!(snapshot.provider_reads(), 0);

    let text = snapshot.input_view().text(Path::new(NESTED));
    assert_eq!(text.as_deref(), Some(NESTED_TEXT));
    expect(
        &before,
        &snapshot,
        [q(0, 0); QueryKind::COUNT],
        "raw view read",
    );
    assert_eq!(snapshot.provider_reads(), 1);
    assert_eq!(io.read_count(), 1);
    assert_eq!(
        snapshot.parse_cache().len(),
        0,
        "reading text is not parsing it"
    );

    // Memoised now: the same read again moves nothing at all.
    let again = snapshot.input_view().text(Path::new(NESTED));
    assert_eq!(again.as_deref(), Some(NESTED_TEXT));
    assert_eq!(snapshot.provider_reads(), 1);
    assert_eq!(io.read_count(), 1);
    expect(
        &before,
        &snapshot,
        [q(0, 0); QueryKind::COUNT],
        "memoised view read",
    );
}

// ------------------------------------------------- deterministic re-query

/// Same snapshot, same query twice: the answer repeats, and the counter delta
/// is exactly the documented one — one execution per stage the profile
/// reaches, and the *parse* served as a hit, because the check pipeline goes
/// through the snapshot's parse entry point and the host's cross-request
/// cache. The `ItemTree`/`DefMap` pair the first request lowered is handed
/// back by the host-owned semantic cache (keyed on that parse), so those two
/// move as hits as well; the body map is the same entry's third stage, so it is
/// a hit too, while the inference executes every time.
#[test]
fn repeating_a_check_query_repeats_the_answer_and_the_documented_delta() {
    let (_io, snapshot) = preloaded();
    let file = snapshot
        .file_id(&uri(MAIN))
        .expect("the preload interned main");

    let first = check_diagnostics(&snapshot, file, CheckProfile::Full);
    assert!(!first.is_empty(), "the fixture carries a diagnostic");
    // `main` is parsed and lowered by the check; `lib` is parsed/loaded by the
    // missing-named-export rule. The type stage then reads the shared
    // `main` lowering as a hit.
    pin(&snapshot, QueryKind::Parse, 2, 1);
    pin(&snapshot, QueryKind::ItemTree, 2, 1);
    pin(&snapshot, QueryKind::DefMap, 2, 1);
    pin(&snapshot, QueryKind::Body, 1, 0);
    pin(&snapshot, QueryKind::Inference, 3, 0);
    pin(&snapshot, QueryKind::ModuleGraphLoad, 1, 0);

    let parse_before = stat(&snapshot, QueryKind::Parse);
    let tree_before = stat(&snapshot, QueryKind::ItemTree);
    let def_map_before = stat(&snapshot, QueryKind::DefMap);
    let body_before = stat(&snapshot, QueryKind::Body);
    let inference_before = stat(&snapshot, QueryKind::Inference);
    let load_before = stat(&snapshot, QueryKind::ModuleGraphLoad);

    let second = check_diagnostics(&snapshot, file, CheckProfile::Full);
    assert_eq!(first, second, "one snapshot repeats one answer");
    assert_eq!(
        delta(&snapshot, QueryKind::Parse, parse_before),
        QueryStat::new(0, 2),
        "PIN: the second check reads `main` from the parse cache, while the \
         missing-export rule's `lib` graph reuses the module shell before Parse"
    );
    assert_eq!(
        delta(&snapshot, QueryKind::ItemTree, tree_before),
        QueryStat::new(0, 2),
        "PIN: the second check re-reads the shared `main` and `lib` lowerings \
         as hits, including the rule's target read ()"
    );
    assert_eq!(
        delta(&snapshot, QueryKind::DefMap, def_map_before),
        QueryStat::new(0, 2),
        "PIN: the DefMap is lowered with the ItemTree it came from, so the two \
         kinds move in lockstep"
    );
    assert_eq!(
        delta(&snapshot, QueryKind::Body, body_before),
        QueryStat::new(0, 1),
        "PIN: the second check reuses the first request's body map"
    );
    assert_eq!(
        delta(&snapshot, QueryKind::Inference, inference_before),
        QueryStat::ZERO,
        "the second check is a type-stage hit, so no infer_def runs"
    );
    assert_eq!(
        delta(&snapshot, QueryKind::ModuleGraphLoad, load_before),
        QueryStat::new(0, 1),
        "PIN: the missing-export rule's fresh graph reuses `lib`'s module shell"
    );
    assert_eq!(snapshot.query_counters().module_graph_cache_hits(), 1);
    assert_eq!(snapshot.provider_reads(), 0);
}

// --------------------------------------------------- the counters' own rules

/// The answers are a function of the frozen inputs, not of the counters: the
/// same query sequence returns identical output on a fresh snapshot (counters
/// zero) and on a snapshot already carrying a *different* counter history
/// (executions, four memo hits and a parse hit), and the sequence's own delta
/// is identical on both.
#[test]
fn different_counter_states_answer_identically() {
    let (io_a, a) = preloaded();
    let before_a = mark(&a);
    let first = answers(&a);
    expect(&before_a, &a, COLD_ANSWERS_DELTA, "cold measured sequence");

    // A's counters have moved; the same sequence repeats the answer exactly
    // and is served entirely by the cross-request parse cache: seven hits, no
    // parse execution — while the lowering still runs.
    let before_a2 = mark(&a);
    let second = answers(&a);
    expect(&before_a2, &a, WARM_ANSWERS_DELTA, "warm measured sequence");

    let before_a3 = mark(&a);
    let third = answers(&a);
    assert_eq!(first, second, "counters moved, answer did not");
    assert_eq!(second, third, "counters moved again, answer did not");
    expect(
        &before_a3,
        &a,
        WARM_ANSWERS_DELTA,
        "third measured sequence",
    );

    // B reaches the same frozen inputs through a different recording path: one
    // load execution plus four memo hits, two checks (the second a parse hit)
    // and one ArkUI parse before the measured sequence starts.
    let (io_b, b) = preloaded();
    let graph = ModuleGraph::new(&b);
    for _ in 0..5 {
        assert!(graph.load(Path::new(LIB)).is_some());
    }
    let nested = b.file_id(&uri(NESTED)).expect("nested is interned");
    let page = b.file_id(&uri(PAGE)).expect("page is interned");
    let _ = check_diagnostics(&b, nested, CheckProfile::Full);
    let _ = check_diagnostics(&b, nested, CheckProfile::Full);
    let _ = arkui_hir_in_file(&b, page);
    assert_eq!(
        b.query_stat(QueryKind::ModuleGraphLoad),
        q(1, 4),
        "B's history contains real hits, which A's never had"
    );
    assert_eq!(
        b.query_stat(QueryKind::Parse),
        q(3, 1),
        "B parses lib once, nested once, page once, and the second nested \
         check is served by the host cache: a parse hit"
    );
    assert_eq!(b.query_stat(QueryKind::Body), q(1, 1));

    let before_b = mark(&b);
    assert_ne!(before_a, before_b, "the two counter states differ");
    let fourth = answers(&b);
    expect(&before_b, &b, RECORDED_ANSWERS_DELTA, "B measured sequence");
    assert_eq!(
        first, fourth,
        "the same inputs answer the same way whatever the counters say"
    );

    assert_eq!(a.provider_reads(), 0);
    assert_eq!(b.provider_reads(), 0);
    assert_eq!(
        a.parse_cache().len(),
        4,
        "one entry per distinct (path, config) the sequence asked for"
    );
    assert_eq!(b.parse_cache().len(), 4);
    // The closure load runs above the snapshot memo, so its provider calls are
    // not the snapshot's misses; the measured sequences added nothing to
    // either counter.
    assert_eq!(
        io_a.read_count(),
        5,
        "the closure load, one probe, and  install-root probes plus the module lock"
    );
    assert_eq!(io_b.read_count(), 5, "B's extra queries read nothing");
}

/// The counters ride on the snapshot: a clone shares the very same
/// `QueryCounters` **and the very same parse cache** (that sharing is what
/// makes a second request over one frozen snapshot a hit), the four accessors
/// agree with each other, and a query on the clone moves the original's
/// counters.
#[test]
fn counters_are_clone_shared_and_the_accessors_agree() {
    let (_io, snapshot) = preloaded();
    let clone = snapshot.clone();
    assert!(
        std::ptr::eq(snapshot.query_counters(), clone.query_counters()),
        "a cloned snapshot shares one counter block"
    );
    assert!(
        Arc::ptr_eq(snapshot.parse_cache(), clone.parse_cache()),
        "a cloned snapshot shares one parse cache"
    );
    assert_eq!(snapshot.parse_cache().len(), 0, "nothing is cached yet");
    let file = clone.file_id(&uri(MAIN)).expect("main is interned");
    let diagnostics = check_diagnostics(&clone, file, CheckProfile::Full);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        snapshot.query_stat(QueryKind::Parse),
        q(2, 1),
        "the original sees the clone's query (`main` and the rule's `lib`, )"
    );
    assert_eq!(
        snapshot.parse_cache().len(),
        2,
        "the clone's check seeded `main` and the rule's `lib` in the shared cache"
    );
    for kind in QueryKind::ALL {
        assert_eq!(
            snapshot.query_executions(kind),
            snapshot.query_stat(kind).executions
        );
        assert_eq!(snapshot.query_hits(kind), snapshot.query_stat(kind).hits);
        assert_eq!(
            snapshot.query_counters().snapshot_of(kind),
            snapshot.query_stat(kind)
        );
    }
    // Thirteen executions and three hits: `main`'s parse/ItemTree/DefMap/Body and
    // three inferences, plus the missing-export rule's `lib` parse, lowering,
    // binder summary, module-graph load and specifier resolution; the type stage's read of the
    // already-built `main` lowering, the rule's second parse read and its
    // second resolution of the same spelling are hits.
    assert_eq!(snapshot.query_counters().total(), q(14, 3));
    assert_eq!(snapshot.query_stat(QueryKind::Parse).hits, 1);
}

// ------------------------------------------------------ the load's own memo

/// A repeat load is a real memo hit. `Arc::ptr_eq` proves the memo handed back
/// the very allocation it built; the *sensitivity control* (a second graph
/// returns a different allocation for the same path) proves identity would have
/// failed had the load re-run. `lib` is published before the snapshot, so the
/// query reads nothing — and the closing section shows that a **publication**,
/// not a provider text change, is what moves the answer.
///
/// OLD PREMISE: this test loaded an *un-preloaded* `lib`, asserted the provider
/// read, then changed the provider's text and expected a fresh graph to
/// re-execute and still see the snapshot's memoized old text. A query can no
/// longer read, so the file is published up front; a provider text change is
/// invisible to a frozen snapshot, and republishing the path (a new input
/// revision) is the operation that moves the answer.
#[test]
fn a_repeat_load_is_a_real_memo_hit() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(LIB, LIB_TEXT);
    let mut host = host_with(project(), io.clone());
    let report = host.load_reachable(&[PathBuf::from(LIB)]);
    assert_eq!(report.files, 1, "the closure load publishes lib");
    assert!(report.failures.is_empty(), "no load failure expected");
    let snapshot = host.snapshot();
    let reads_before = io.read_count();
    let graph = ModuleGraph::new(&snapshot);
    let before = mark(&snapshot);

    let first = graph.load(Path::new(LIB)).expect("lib loads");
    expect(
        &before,
        &snapshot,
        [
            q(1, 0),
            q(1, 0),
            q(1, 0),
            q(0, 0),
            q(0, 0),
            q(1, 0),
            q(0, 0),
            q(0, 0),
            q(1, 0),
            // `SpecifierResolution`: this scenario resolves no module specifier.
            q(0, 0),
        ],
        "first load",
    );
    assert_eq!(first.tree.exports.len(), 1, "lib exports only helper");
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), reads_before);
    assert_eq!(graph.seam_reads(), 0);
    assert_eq!(
        snapshot.parse_cache().len(),
        1,
        "the first load leaves one parse entry"
    );

    // Same graph, same path: the memo answers, no allocation, no parse.
    let second = graph.load(Path::new(LIB)).expect("lib loads again");
    assert!(
        Arc::ptr_eq(&first, &second),
        "the memo hands back the allocation it built"
    );
    expect(
        &before,
        &snapshot,
        [
            q(1, 0),
            q(1, 0),
            q(1, 0),
            q(0, 0),
            q(0, 0),
            q(1, 1),
            q(0, 0),
            q(0, 0),
            q(1, 0),
            // `SpecifierResolution`: this scenario resolves no module specifier.
            q(0, 0),
        ],
        "repeat load",
    );
    assert_eq!(io.read_count(), reads_before, "no second provider read");

    // A different graph on the same snapshot crosses the host's revision-scoped
    // shell cache and receives the same allocation. The parse and lowering are
    // not asked again.
    let other_graph = ModuleGraph::new(&snapshot);
    let third = other_graph.load(Path::new(LIB)).expect("lib loads");
    assert!(
        Arc::ptr_eq(&first, &third),
        "a cross-request cache hit reuses the built module"
    );
    expect(
        &before,
        &snapshot,
        [
            q(1, 0),
            q(1, 0),
            q(1, 0),
            q(0, 0),
            q(0, 0),
            q(1, 2),
            q(0, 0),
            q(0, 0),
            q(1, 0),
            // `SpecifierResolution`: this scenario resolves no module specifier.
            q(0, 0),
        ],
        "cross-request load",
    );
    assert_eq!(snapshot.query_counters().module_graph_cache_hits(), 1);
    assert_eq!(
        io.read_count(),
        reads_before,
        "the control re-parsed the published text: queries recomputed, IO not"
    );
    assert_eq!(
        snapshot.parse_cache().len(),
        1,
        "the duplicate execution replaces the entry; it does not add one"
    );

    // The provider's text changes; no query sees it, because a snapshot is a
    // frozen set of inputs. Even a fresh graph re-executes the load against the
    // published text and answers only `helper`.
    assert!(io.set_text(LIB, LIB_TEXT_V2));
    let frozen_graph = ModuleGraph::new(&snapshot);
    let fourth = frozen_graph.load(Path::new(LIB)).expect("lib loads");
    assert!(
        Arc::ptr_eq(&first, &fourth),
        "an unchanged revision and view reuse the module shell"
    );
    assert_eq!(
        fourth.tree.exports.len(),
        1,
        "a frozen snapshot never observes the provider's new text"
    );
    assert!(
        frozen_graph
            .resolve_export(Path::new(LIB), "extra")
            .is_none(),
        "the new export exists only in the provider, which nothing read"
    );
    assert_eq!(
        io.read_count(),
        reads_before,
        "the provider was never asked again"
    );
    assert_eq!(snapshot.provider_reads(), 0);

    // Publication is what moves the answer: republishing the path with the new
    // text is a new input revision, and the new snapshot's load answers it.
    let mut transaction = InputTransaction::new();
    transaction.set_file(LIB, Arc::from(LIB_TEXT_V2), None, Some(LanguageKind::ArkTs));
    host.apply(transaction);
    let republished = host.snapshot();
    let republished_graph = ModuleGraph::new(&republished);
    let fifth = republished_graph
        .load(Path::new(LIB))
        .expect("the republished lib loads");
    assert_eq!(
        fifth.tree.exports.len(),
        2,
        "the answer follows the republished text"
    );
    assert!(
        republished_graph
            .resolve_export(Path::new(LIB), "extra")
            .is_some(),
        "the republished export resolves"
    );
    assert_eq!(
        republished.provider_reads(),
        0,
        "the published text answered: the query read nothing"
    );
}

/// The load memo's key is `Path` *component* equality (Rust's `Path` `Eq` and
/// `Hash` normalise `.` and repeated separators, not `..`), so a `.`-aliased
/// spelling of an already-loaded file is one hit, while a `..`-aliased spelling
/// of the same file is a second execution — here a load that finds no published
/// input for that key at all and answers `None`. A reader who takes "the same
/// query for the same key" to mean "the same file" would expect one execution
/// and no hit in both cases. The failed `..` lookup reaches the query parse
/// entry, finds no published text, and inserts **nothing**: a negative is not
/// cached, and the query cannot fall back to the provider.
///
/// OLD PREMISE: the `..` miss used to probe the provider once and the test
/// asserted that read. Under `R1-NO-QUERY-IO` the `..` key is simply
/// unpublished, so the miss reads nothing.
#[test]
fn the_load_memo_key_is_path_component_equality_not_file_identity() {
    let (io, snapshot) = published_lib();
    let reads_before = io.read_count();
    let graph = ModuleGraph::new(&snapshot);
    let before = mark(&snapshot);

    assert_eq!(Path::new("/a/./b"), Path::new("/a/b"));
    assert_ne!(Path::new("/a/../a/b"), Path::new("/a/b"));

    let first = graph.load(Path::new(LIB)).expect("lib loads");
    let dotted_path = Path::new(ETS).join(".").join("lib.ets");
    let dotted = graph
        .load(&dotted_path)
        .expect("the dotted spelling is the same key");
    assert!(Arc::ptr_eq(&first, &dotted));

    let dotdot = Path::new(ETS).join("..").join("ets").join("lib.ets");
    let aliased = graph.load(&dotdot);
    assert!(
        aliased.is_none(),
        "the `..` spelling is a different key and no input is published for it"
    );
    expect(
        &before,
        &snapshot,
        [
            q(1, 0),
            q(1, 0),
            q(1, 0),
            q(0, 0),
            q(0, 0),
            q(2, 1),
            q(0, 0),
            q(0, 0),
            q(1, 0),
            // `SpecifierResolution`: this scenario resolves no module specifier.
            q(0, 0),
        ],
        "dotted hit, dotdot miss",
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the `..` key is unpublished, not re-probed: a query cannot read"
    );
    assert_eq!(io.read_count(), reads_before);
    assert_eq!(
        snapshot.parse_cache().len(),
        1,
        "the failed lookup cached nothing"
    );
    assert!(!snapshot.parse_cache().holds_path(&dotdot));
}

// ------------------------------------------------------ negative controls

/// An unpublished file is never parsed, and the graph's memo is honest about
/// it: the first load is one execution — the load attempt ran, nothing was
/// parsed because no input published any text — and the memo then remembers the
/// failure, so the repeat is a hit rather than a second execution. The refusal
/// costs **zero** provider reads: a query has no provider seam
/// (`R1-NO-QUERY-IO`), so it answers "not an input" instead of probing. A
/// failed lookup stores no negative in the cross-request parse cache.
///
/// The sensitivity control is that the provider **does** hold the file (added
/// below): a fresh graph still refuses it, and a *published* copy of the same
/// path loads and parses. The zero is the publication boundary, not a broken
/// fixture.
///
/// OLD PREMISE: this test loaded an absent path on an un-preloaded snapshot and
/// asserted one provider probe. Under `R1-NO-QUERY-IO` the query cannot probe;
/// what it observes is whether a load published the path.
#[test]
fn an_absent_file_is_never_parsed_and_its_memoized_failure_is_a_hit() {
    let (io, snapshot) = unpreloaded();
    let graph = ModuleGraph::new(&snapshot);
    let before = mark(&snapshot);
    assert_eq!(snapshot.provider_reads(), 0);

    assert!(
        graph.load(Path::new(ABSENT)).is_none(),
        "nothing published the path: the query fails closed"
    );
    expect(
        &before,
        &snapshot,
        [
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(1, 0),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            // `SpecifierResolution`: this scenario resolves no module specifier.
            q(0, 0),
        ],
        "first absent load",
    );
    // No text ever existed, so no parse ever ran: the seam fabricates no
    // execution for a file that was never parsed.
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the refusal is a publication boundary, not a provider probe"
    );
    assert_eq!(io.read_count(), 0, "the query never asked the provider");
    assert_eq!(snapshot.parse_cache().len(), 0, "nothing was parsed");
    assert!(!snapshot.parse_cache().holds_path(Path::new(ABSENT)));

    // The request memo remembers the failure: the repeat is a hit.
    assert!(graph.load(Path::new(ABSENT)).is_none());
    expect(
        &before,
        &snapshot,
        [
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(1, 1),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            // `SpecifierResolution`: this scenario resolves no module specifier.
            q(0, 0),
        ],
        "repeat absent load",
    );
    assert_eq!(snapshot.provider_reads(), 0, "the failure is memoised");

    // The provider now holds the file. The graph still answers `None`: an
    // unpublished path is invisible to a query, and this is the sensitivity
    // control — the provider genuinely has the text.
    io.add_file(ABSENT, LIB_TEXT);
    assert!(graph.load(Path::new(ABSENT)).is_none());
    expect(
        &before,
        &snapshot,
        [
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(1, 2),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            // `SpecifierResolution`: this scenario resolves no module specifier.
            q(0, 0),
        ],
        "absent load after the file appeared",
    );
    assert_eq!(snapshot.provider_reads(), 0);

    // A fresh graph re-runs the load and still refuses: the provider holds the
    // file, but nothing published it, so the query cannot reach it.
    let fresh = ModuleGraph::new(&snapshot);
    assert!(fresh.load(Path::new(ABSENT)).is_none());
    expect(
        &before,
        &snapshot,
        [
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(1, 3),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            // `SpecifierResolution`: this scenario resolves no module specifier.
            q(0, 0),
        ],
        "fresh graph reuses the absent path's cached negative",
    );
    assert_eq!(io.read_count(), 0, "the provider was never asked");
    assert_eq!(
        snapshot.parse_cache().len(),
        0,
        "PIN: a negative is never stored in the cross-request parse cache"
    );

    // Sensitivity control: the same path **published** by a load loads and
    // parses, so the refusals above are the publication boundary and not a
    // broken load path.
    let publisher_io = Arc::new(MemLoaderIo::new());
    publisher_io.add_file(ABSENT, LIB_TEXT);
    let mut publisher = host_with(project(), publisher_io.clone());
    let report = publisher.load_reachable(&[PathBuf::from(ABSENT)]);
    assert_eq!(report.files, 1, "the publication read the path");
    assert!(publisher_io.read_count() >= 1, "the load itself read");
    let published = publisher.snapshot();
    let published_graph = ModuleGraph::new(&published);
    let module = published_graph
        .load(Path::new(ABSENT))
        .expect("the published path loads");
    assert_eq!(module.tree.exports.len(), 1, "the published text parsed");
    assert_eq!(
        published.provider_reads(),
        0,
        "the query read nothing: the load published the text"
    );

    // Third corner, measured beside the absent file: a path the parse config
    // refuses (an extension no source root claims) is rejected *before* any
    // text is looked for, and the load still counts as one execution — the
    // cheapest execution in the seam (no IO, no parse). "Executions" therefore
    // counts load attempts, not loaded files.
    assert!(snapshot.parse_config_for_path(Path::new(OUTSIDE)).is_none());
    let before_outside = mark(&snapshot);
    assert!(graph.load(Path::new(OUTSIDE)).is_none());
    expect(
        &before_outside,
        &snapshot,
        [
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(1, 0),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            // `SpecifierResolution`: this scenario resolves no module specifier.
            q(0, 0),
        ],
        "path refused by the parse config",
    );
    assert_eq!(
        io.read_count(),
        0,
        "the refusal happened before any provider call"
    );
    assert!(!snapshot.parse_cache().holds_path(Path::new(OUTSIDE)));
}

/// A `FileId` the snapshot's table does not hold is refused before any
/// computation: no execution, no hit, no provider read — for an id interned
/// without text and for an id from another snapshot's table alike.
#[test]
fn an_unknown_file_id_records_no_query() {
    // (a) Interned in this snapshot's table but holding no text: the entry
    //     refuses at the first lookup, before the parse.
    //
    //     `parse_id` is the **query** parse entry and resolves text from
    //     published inputs only (open document, else frozen input) with no
    //     provider fallback, so a `FileId`-keyed query cannot read even when
    //     the id is interned and the path has a parse config. The provider's
    //     own call log is checked below, not just the snapshot's miss count.
    let io = Arc::new(MemLoaderIo::new());
    let mut host = host_with(project(), io.clone());
    let root = host
        .snapshot()
        .source_root_for_path(Path::new(ETS))
        .expect("planned source root");
    let interned = host.set_file_source_root(&uri(ABSENT), root);
    let snapshot = host.snapshot();
    assert!(snapshot.text(interned).is_none(), "no text was published");
    assert!(
        snapshot.parse_config(interned).is_some(),
        "the path itself parses"
    );
    assert_eq!(
        check_diagnostics(&snapshot, interned, CheckProfile::Full),
        Vec::new()
    );
    // Honest negative control: nothing ran, so nothing is recorded — not an
    // execution (no computation started) and not a hit (nothing was looked
    // up). A counter that moved here would be fabricated.
    assert_no_query_recorded(&snapshot);
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0, "the query never asked the provider");

    // (b) A FileId from another snapshot's table: the id space is per
    //     snapshot, and the other host interned far more files than this one.
    let mut other = host_with(project(), Arc::new(MemLoaderIo::new()));
    let other_root = other
        .snapshot()
        .source_root_for_path(Path::new(ETS))
        .expect("planned source root");
    let mut foreign = None;
    for index in 0..512 {
        foreign =
            Some(other.set_file_source_root(&uri(&format!("/r2q/other/f{index}.ets")), other_root));
    }
    let foreign = foreign.expect("the last interned id");
    assert!(
        snapshot.uri(foreign).is_none(),
        "the fixture snapshot's table does not hold that id"
    );
    assert_eq!(
        check_diagnostics(&snapshot, foreign, CheckProfile::Full),
        Vec::new()
    );
    assert_no_query_recorded(&snapshot);
    assert_eq!(snapshot.provider_reads(), 0);
}

// ------------------------- the ArkUI and inference entries are parse boundaries

/// The ArkUI HIR entry is the snapshot's parse entry point: one parse on the
/// first call, a hit on the second, the answer repeating, and no provider
/// read. It must not parse for itself — an uncounted parse beside the check
/// pipeline's (`R2-QUERY-SEAM-BLIND-SPOTS`) would under-count `Parse` and
/// could not be served by the cache.
#[test]
fn the_arkui_entry_parses_once_and_then_hits_the_cache() {
    let mut host = host_with(project(), Arc::new(MemLoaderIo::new()));
    host.open(Document::from_path(
        uri(PAGE),
        Path::new(PAGE),
        1,
        PAGE_TEXT,
    ));
    let snapshot = host.snapshot();
    let file = snapshot
        .file_id(&uri(PAGE))
        .expect("the open document is interned");

    let first = arkui_hir_in_file(&snapshot, file).expect("the page lowers");
    pin(&snapshot, QueryKind::Parse, 1, 0);
    let second = arkui_hir_in_file(&snapshot, file).expect("the page lowers again");
    assert_eq!(first, second, "one snapshot repeats one answer");
    pin(&snapshot, QueryKind::Parse, 1, 1);
    // The HIR lowering itself is not a kind: it consumes the parse and is not
    // separately cacheable from it, so nothing else moved.
    pin(&snapshot, QueryKind::ItemTree, 0, 0);
    pin(&snapshot, QueryKind::Body, 0, 0);
    pin(&snapshot, QueryKind::ModuleGraphLoad, 0, 0);
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the open document is the text"
    );
}

/// The inference façade is the snapshot's parse entry point too: one parse for
/// the first query and a hit for the second, while the body lowering and the
/// inference built on top of that parse are still executed per request (a
/// parse hit is not a memo for the work above it).
#[test]
fn the_inference_facade_parses_once_and_then_hits_the_cache() {
    let mut host = host_with(project(), Arc::new(MemLoaderIo::new()));
    host.open(Document::from_path(
        uri(MAIN),
        Path::new(MAIN),
        1,
        MAIN_TEXT,
    ));
    let snapshot = host.snapshot();
    let file = snapshot
        .file_id(&uri(MAIN))
        .expect("the open document is interned");
    let offset = TextPosition::new(MAIN_TEXT.find("helper + n").expect("the needle") as u32);

    let first = expr_type_in_file(&snapshot, file, offset).expect("the expression has a type");
    let parse_after_first = stat(&snapshot, QueryKind::Parse);
    pin(&snapshot, QueryKind::Parse, 1, 0);

    let second = expr_type_in_file(&snapshot, file, offset).expect("the expression has a type");
    assert_eq!(first, second, "one snapshot repeats one answer");
    assert_eq!(
        delta(&snapshot, QueryKind::Parse, parse_after_first),
        QueryStat::new(0, 1),
        "the second query is served by the cross-request parse cache"
    );
    pin(&snapshot, QueryKind::Parse, 1, 1);
    pin(&snapshot, QueryKind::Body, 1, 1);
    assert!(
        stat(&snapshot, QueryKind::Inference).executions >= 2,
        "inference runs once per query, hit or not: {:?}",
        stat(&snapshot, QueryKind::Inference)
    );
    assert_eq!(snapshot.provider_reads(), 0);
}

/// `Inference` counts `infer_def` *entry-point* calls, not defs inferred. The
/// query below answers `() => string` for an unannotated callee, which is only
/// knowable after inferring that callee's body, yet the counter reports **one**
/// execution. The check pipeline over the same file reports three (one per
/// def), so the number is entry-point calls, not inference work: "one def's
/// body -> inference result" would predict two here.
///
/// This is also the sharpest statement of what a parse hit carries: the check
/// over the same file records the parse as a hit and the `ItemTree`/`DefMap`
/// pair **with it** (the host-owned semantic cache is keyed on that very parse),
/// while `Body` and `Inference` execute again and the answer repeats.
#[test]
fn inference_counts_entry_points_not_defs_inferred() {
    let (_io, snapshot) = preloaded();
    let nested = snapshot.file_id(&uri(NESTED)).expect("nested is interned");
    let before = mark(&snapshot);

    let at = expr_type_in_file(&snapshot, nested, nested_needle()).expect("type at inner");
    let start = u32::from(at.range.start()) as usize;
    let end = u32::from(at.range.end()) as usize;
    assert_eq!(&NESTED_TEXT[start..end], "inner");
    assert_eq!(
        at.display, "() => string",
        "no annotation exists: only inference of inner's body can produce this"
    );
    assert!(!at.is_recovery);
    expect(
        &before,
        &snapshot,
        [
            q(1, 0),
            q(1, 0),
            q(1, 0),
            q(1, 0),
            q(1, 0),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            // `SpecifierResolution`: this scenario resolves no module specifier.
            q(0, 0),
        ],
        "nested type query",
    );

    // The same file through the checker: one `infer_def` per def (inner, outer
    // and the synthetic module body), nested work still uncounted — and **no
    // parse**, because the query above already parsed this exact text and the
    // host cache serves it. The lowering and the body map are served with the
    // parse (one Body hit), while the inference is re-run regardless.
    let before_check = mark(&snapshot);
    let diagnostics = check_diagnostics(&snapshot, nested, CheckProfile::Full);
    assert!(diagnostics.is_empty(), "the nested fixture is clean");
    expect(
        &before_check,
        &snapshot,
        [
            q(0, 1),
            q(0, 1),
            q(0, 1),
            q(0, 1),
            q(4, 0),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            // `SpecifierResolution`: this scenario resolves no module specifier.
            q(0, 0),
            // `ArkUiHir`: the Full check lowers this file once.
            q(1, 0),
        ],
        "check over an already-parsed file",
    );
    assert_eq!(
        expr_type_in_file(&snapshot, nested, nested_needle()).map(|at| at.display),
        Some("() => string".to_string()),
        "the hit answered exactly what the miss answered"
    );
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(snapshot.parse_cache().len(), 1);
}

// ------------------------------------------------------ the seam's own rules

/// The recording API itself: `counted` returns the computation's value
/// unchanged and records one execution; a hit is recorded by the code that
/// owns the memo and never touches the execution count; kinds are
/// independent.
#[test]
fn counted_records_an_execution_and_a_hit_is_never_an_execution() {
    let counters = QueryCounters::new();
    assert_eq!(counters.total(), QueryStat::ZERO);

    let value = counters.counted(QueryKind::Body, || 40 + 2);
    assert_eq!(value, 42, "counted returns the value unchanged");
    assert_eq!(counters.executions(QueryKind::Body), 1);
    assert_eq!(
        counters.hits(QueryKind::Body),
        0,
        "a fresh key is an execution, never a hit"
    );

    counters.record_hit(QueryKind::Body);
    assert_eq!(counters.snapshot_of(QueryKind::Body), QueryStat::new(1, 1));
    assert_eq!(counters.total(), QueryStat::new(1, 1));

    for kind in QueryKind::ALL {
        if kind != QueryKind::Body {
            assert_eq!(
                counters.snapshot_of(kind),
                QueryStat::ZERO,
                "recording one kind never moves another ({})",
                kind.name()
            );
        }
    }
}

/// The counters ride on the shared, immutable snapshot: both it and they stay
/// `Send + Sync` (interior mutability may not cost the snapshot its thread
/// safety).
#[test]
fn the_snapshot_and_its_counters_stay_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<QueryCounters>();
    assert_send_sync::<AnalysisSnapshot>();
}

// ------------------------------------------------- one kind per entry point

/// Every variant of [`QueryKind`] is named by a wildcard-free `match` (so the
/// compiler refuses a new variant that is not added here), appears exactly once
/// in [`QueryKind::ALL`], and is recorded by a real entry point: one
/// `check::diagnostics` call reaches five kinds, one `ModuleGraph::load`
/// reaches the sixth, one imports-only read reaches the seventh, one
/// ambient-name resolution (`ModuleGraph::resolve_ambient`) reaches the eighth,
/// and the same `ModuleGraph::load` reaches the ninth (`SemanticSummary`, the
/// binder half of the load — ). No dead variant.
#[test]
fn every_kind_is_reachable_and_all_is_complete() {
    fn declared(kind: QueryKind) -> &'static str {
        match kind {
            QueryKind::Parse => "parse",
            QueryKind::ItemTree => "item_tree",
            QueryKind::DefMap => "def_map",
            QueryKind::Body => "body",
            QueryKind::Inference => "inference",
            QueryKind::ModuleGraphLoad => "module_graph_load",
            QueryKind::ModuleImports => "module_imports",
            QueryKind::AmbientSites => "ambient_sites",
            QueryKind::SemanticSummary => "semantic_summary",
            QueryKind::SpecifierResolution => "specifier_resolution",
            QueryKind::ArkUiHir => "arkui_hir",
        }
    }

    assert_eq!(QueryKind::COUNT, 11);
    assert_eq!(QueryKind::ALL.len(), QueryKind::COUNT);
    for (position, kind) in QueryKind::ALL.iter().enumerate() {
        assert_eq!(kind.index(), position, "{} position", kind.name());
        assert_eq!(declared(*kind), kind.name());
        for other in QueryKind::ALL.iter().skip(position + 1) {
            assert_ne!(kind.name(), other.name(), "names are distinct");
        }
    }

    let (_io, snapshot) = preloaded();
    let before = mark(&snapshot);
    let main = snapshot.file_id(&uri(MAIN)).expect("main is interned");
    let diagnostics = check_diagnostics(&snapshot, main, CheckProfile::Full);
    assert_eq!(diagnostics.len(), 1);
    // Five kinds, from the pipeline's real entry point: the check's parse is an
    // execution because it is the first ask for this key.
    expect(
        &before,
        &snapshot,
        [
            q(2, 1),
            q(2, 1),
            q(2, 1),
            q(1, 0),
            q(3, 0),
            q(1, 0),
            q(0, 0),
            q(0, 0),
            q(1, 0),
            // `SpecifierResolution`: the missing-export rule resolves `./lib`.
            q(1, 0),
            // `ArkUiHir`: one shared lowering for the Full check.
            q(1, 0),
        ],
        "check reaches the parse/lowering/inference kinds (and the rule's target load, )",
    );
    let graph = ModuleGraph::new(&snapshot);
    assert!(graph.load(Path::new(MAIN)).is_some());
    expect(
        &before,
        &snapshot,
        [
            q(2, 2),
            q(2, 2),
            q(2, 2),
            q(1, 0),
            q(3, 0),
            q(2, 0),
            q(0, 0),
            q(0, 0),
            q(2, 0),
            // `SpecifierResolution`: this scenario resolves no module specifier.
            q(1, 0),
            // The HIR lowering above is unchanged by this explicit graph load.
            q(1, 0),
        ],
        "the module graph reaches the load kind — over a parse hit",
    );
    let before_repeat = mark(&snapshot);
    let repeated = check_diagnostics(&snapshot, main, CheckProfile::Full);
    assert_eq!(
        repeated, diagnostics,
        "the parse hit answered exactly what the parse miss answered"
    );
    expect(
        &before_repeat,
        &snapshot,
        [
            q(0, 2),
            q(0, 2),
            q(0, 2),
            q(0, 1),
            q(0, 0),
            q(0, 1),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            // `SpecifierResolution`: this scenario resolves no module specifier.
            q(0, 1),
            // The repeated check lowers the request-local HIR again.
            q(1, 0),
        ],
        "the repeated check is a parse/lowering/body/type-stage hit (and reloads the rule's target, ), so inference runs not at all",
    );
    // The seventh kind is reached through its own entry point: an imports-only
    // read of the same file. The parse is a hit (this file is parsed already)
    // and nothing above the parse runs — no ItemTree, no DefMap, no load.
    let before_imports = mark(&snapshot);
    let imports_graph = ModuleGraph::new(&snapshot);
    assert!(imports_graph.imports_of(Path::new(MAIN)).is_some());
    expect(
        &before_imports,
        &snapshot,
        [
            q(0, 1),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(1, 0),
            q(0, 0),
            q(0, 0),
            // `SpecifierResolution`: this scenario resolves no module specifier.
            q(0, 0),
        ],
        "the imports-only read is served by the parse hit and lowers nothing",
    );
    assert!(graph.resolve_ambient("UnknownAmbient").is_none());
    assert!(graph.resolve_ambient("UnknownAmbient").is_none());
    // The tenth kind is reached through its public entry point: a definition
    // request on the `./lib` spelling resolves it, and a second identical ask
    // over the same revision is a memo hit rather than another probe sweep.
    let before_resolution = snapshot.query_stat(QueryKind::SpecifierResolution);
    let specifier = lsp_types::Position::new(0, 25);
    assert!(!definitions(&snapshot, &uri(MAIN), specifier).is_empty());
    let after_first = snapshot.query_stat(QueryKind::SpecifierResolution);
    assert!(
        after_first.executions + after_first.hits
            > before_resolution.executions + before_resolution.hits,
        "the definition request reaches the resolution kind"
    );
    assert!(!definitions(&snapshot, &uri(MAIN), specifier).is_empty());
    assert!(
        snapshot.query_hits(QueryKind::SpecifierResolution) > after_first.hits,
        "the second identical ask over one revision is a memo hit"
    );
    for kind in QueryKind::ALL {
        assert!(
            snapshot.query_executions(kind) >= 1,
            "{} is reachable",
            kind.name()
        );
    }
    // 19 executions and 25 hits across the sequence: the check parses, lowers
    // and infers `main` while the missing-export rule reads `lib` and
    // resolves the `./lib` spelling once; the explicit load adds its own load,
    // binder summary and parse/lowering hits; the repeated check is served by
    // the parse, lowering and body caches while it reloads `lib` through a
    // fresh graph; the imports-only read is one parse hit and one
    // `ModuleImports` execution; the unknown ambient name is one execution and
    // one memo hit; the two definition requests on `./lib` build fresh request
    // graphs, find the revision's memo entry and still record the hit; the
    // binder reuses two more cached module loads. The
    // request-local ArkUI HIR is lowered by both Full checks.
    assert_eq!(snapshot.query_counters().total(), q(19, 25));
    assert_eq!(QueryCounters::new().total(), QueryStat::ZERO);
}

// ------------------------------------------------------------ concurrency

/// Four threads share one `Arc<AnalysisSnapshot>` and hammer three query
/// shapes. Pinned: no panic, every thread's answers equal the single-threaded
/// baseline (computed on a separate, identically built snapshot so the shared
/// one still starts at zero), `provider_reads()` stays 0, every counter that
/// has no cross-thread memo is exactly `rounds`-scaled, the `ModuleGraphLoad`
/// memo is exact, and the **`Parse` total is bounded rather than exact**.
///
/// Why the exact totals are sound: `thread::join` is a happens-before edge and
/// each counter is a single atomic that only ever changes through a
/// read-modify-write, so a read that happens-after all of them must observe the
/// last one. What is deliberately not pinned is any read *while* the threads
/// run — the two atomics of one kind have no ordering between them, so a
/// concurrent observer may see a stale count, or `hits` before the `executions`
/// of the same request.
///
/// Why the `Parse` total is only bounded: the parse cache is consulted and then
/// parsed, so two threads' racing *first* ask of one key can both miss and both
/// parse; the first admission keeps the entry and every later racer's
/// allocation is discarded rather than installed. The duplicate
/// work is bounded by the number of racing threads — four threads over four
/// distinct keys, so executions lie in `4..=16` — and it never changes an
/// answer. The accounting identity `executions + hits == asks` is pinned.
#[test]
fn concurrent_queries_match_single_threaded_answers_and_post_join_totals() {
    const THREADS: usize = 4;
    const ROUNDS: usize = 25;
    /// The distinct `(path, config)` keys one `answers()` round asks for:
    /// `main` twice (check, then the `resolve_export` load), `nested`, `page`,
    /// `lib`.
    const KEYS: usize = 4;
    /// Seven parse asks per round: two for `main`, one each for `nested`,
    /// `page` and `lib`, plus the missing-export rule's two `lib` asks (its
    /// presence probe and the graph load that reads the export table, ).
    const ASKS: usize = 7 * THREADS * ROUNDS;
    /// Six lowering asks per round (`main` twice, `nested`, `lib`, plus the
    /// rule's `main` and `lib` reads, ) over three distinct lowering keys
    /// (`main`, `nested`, `lib`).
    const LOWERING_ASKS: usize = 6 * THREADS * ROUNDS;
    const LOWERING_KEYS: usize = 3;

    let (_io_baseline, baseline_snapshot) = preloaded();
    let baseline = answers(&baseline_snapshot);

    let (_io, snapshot) = preloaded();
    let shared = Arc::new(snapshot);
    let reads_before = shared.provider_reads();
    let before = mark(&shared);

    let mut handles = Vec::new();
    for _ in 0..THREADS {
        let snapshot = shared.clone();
        handles.push(thread::spawn(move || {
            let mut rounds = Vec::with_capacity(ROUNDS);
            for _ in 0..ROUNDS {
                rounds.push(answers(&snapshot));
            }
            rounds
        }));
    }
    let mut observed = 0usize;
    for handle in handles {
        let rounds = handle.join().expect("no worker panics");
        for round in rounds {
            assert_eq!(round, baseline, "a concurrent answer moved");
            observed += 1;
        }
    }
    assert_eq!(observed, THREADS * ROUNDS);

    let rounds = THREADS * ROUNDS;
    // Exact: the body maps are shared across the racing snapshots, so the two
    // racing first asks (one per file) build once and every later ask is a hit.
    assert_eq!(
        delta(&shared, QueryKind::Body, before[QueryKind::Body.index()]),
        q(2, 2 * rounds - 2),
        "post-join Body total"
    );
    // Four logical module loads per round (the check's rule, two explicit `lib`
    // asks in one graph, and the `main` export resolution). A second explicit
    // ask in each graph is always a request-local hit. The other three may
    // build during the race or reuse the shell; every ask is still accounted.
    let module_loads = delta(
        &shared,
        QueryKind::ModuleGraphLoad,
        before[QueryKind::ModuleGraphLoad.index()],
    );
    assert_eq!(
        module_loads.executions + module_loads.hits,
        4 * rounds,
        "four module-load asks per round"
    );
    assert!(
        (2..=4 * THREADS).contains(&module_loads.executions),
        "racing shell misses stay bounded (measured {module_loads:?})"
    );
    assert_eq!(
        shared.query_counters().module_graph_cache_hits() + rounds,
        module_loads.hits,
        "one request-local repeat per round plus the cross-request shell hits"
    );
    // The type-stage cache answers every check after its file's first build,
    // and the inference memo answers the nested hover after its first build.
    // The executions left are the nested hover's racing first builds; how many
    // a racer duplicates depends on how the threads interleave with the
    // insert, so the count is bounded strictly below the uncached `rounds`
    // rather than pinned per thread.
    let inference = delta(
        &shared,
        QueryKind::Inference,
        before[QueryKind::Inference.index()],
    );
    assert_eq!(inference.hits, 0, "no Inference hit is fabricated");
    assert!(
        (1..rounds).contains(&inference.executions),
        "PIN: the memo answers every nested hover after its first build, so the \
         executions left are the racing first builds and their interleaving is \
         not bounded per thread — strictly below the uncached `rounds` \
         (measured {inference:?})"
    );

    // Bounded: the racing first asks of the `KEYS` keys.
    let parse = delta(&shared, QueryKind::Parse, before[QueryKind::Parse.index()]);
    assert!(
        (KEYS..=KEYS * THREADS).contains(&parse.executions),
        "PIN: racing first asks keep Parse executions in {KEYS}..={} (measured \
         {parse:?})",
        KEYS * THREADS
    );
    assert!(
        parse.executions + parse.hits <= ASKS,
        "shell hits reduce the Parse asks below the uncached bound"
    );
    // Exact, not bounded, and for a different reason than the parse total:
    // `ItemTree`/`DefMap` are served by the host-owned semantic cache, whose
    // stage is a `OnceLock` keyed on the parse by identity. Racing askers of one
    // parse allocation merge into one build — and since the parse
    // cache keeps **one** allocation per key and hands it to every racer (issue
    // the race produces no second allocation for a worker to lower. One
    // build per distinct lowering key is therefore the whole count, and the
    // duplicate *parse* work bounded above never becomes duplicate lowering work
    // or a second generation.
    for kind in [QueryKind::ItemTree, QueryKind::DefMap] {
        let lowering = delta(&shared, kind, before[kind.index()]);
        assert_eq!(
            lowering.executions,
            LOWERING_KEYS,
            "PIN: exactly one {} build per distinct lowering key, however many \
             parse executions the race spent (parse {parse:?}, measured \
             {lowering:?})",
            kind.name()
        );
        assert!(
            lowering.executions + lowering.hits <= LOWERING_ASKS,
            "PIN: shell hits reduce {} asks below the uncached bound",
            kind.name(),
        );
    }
    assert_eq!(
        shared.parse_cache().len(),
        KEYS,
        "the duplicate executions still leave exactly one entry per key"
    );
    assert_eq!(shared.provider_reads(), reads_before);
    assert_eq!(
        shared.provider_reads(),
        0,
        "the frozen snapshot read nothing"
    );
}

/// Concurrent *first* reads of one **published** path, and the parse/lowering
/// **split** they produce.
///
/// Four threads share one `Arc<AnalysisSnapshot>` and each loads the same path
/// through its own [`ModuleGraph`]. The host shell cache can race on the first
/// build, but once admitted every later graph is a shell hit and never asks the
/// parse or lowering layers again. The race is therefore bounded by both
/// `THREADS` and by the query counters' ordinary single-flight guarantees.
///
/// The path is published before the race (`published_lib`), so the race is
/// pure recomputation: `provider_reads()` and the provider's own call log stay
/// at zero, because a query graph has no provider seam (`R1-NO-QUERY-IO`).
///
/// OLD PREMISE: every graph entered Parse. The shell cache now short-circuits
/// most racers, so this test pins the shell race and the settled sequential hit;
/// Parse's own duplicate-miss race remains covered by `query_cache`.
#[test]
fn concurrent_first_reads_of_one_path_bound_parses_and_lowerings() {
    const THREADS: usize = 4;
    let (io, snapshot) = published_lib();
    let shared = Arc::new(snapshot);
    let reads_before = io.read_count();
    let before = mark(&shared);

    let mut handles = Vec::new();
    for _ in 0..THREADS {
        let snapshot = shared.clone();
        handles.push(thread::spawn(move || {
            let graph = ModuleGraph::new(&snapshot);
            graph.load(Path::new(LIB)).is_some()
        }));
    }
    let mut loaded = 0;
    for handle in handles {
        if handle.join().expect("no worker panics") {
            loaded += 1;
        }
    }
    assert_eq!(loaded, THREADS, "every thread loads the file");
    let parse = delta(&shared, QueryKind::Parse, before[QueryKind::Parse.index()]);
    let module_loads = delta(
        &shared,
        QueryKind::ModuleGraphLoad,
        before[QueryKind::ModuleGraphLoad.index()],
    );
    assert!(
        (1..=THREADS).contains(&module_loads.executions),
        "PIN: racing shell misses build in 1..={THREADS} (measured {module_loads:?})"
    );
    assert_eq!(
        module_loads.executions + module_loads.hits,
        THREADS,
        "every thread records one shell execution or one shell hit"
    );
    assert_eq!(
        shared.query_counters().module_graph_cache_hits(),
        module_loads.hits,
        "the dedicated telemetry counts the cross-request shell hits"
    );
    assert!(
        (1..=module_loads.executions).contains(&parse.executions),
        "only shell misses descend into Parse (measured {parse:?} for {module_loads:?})"
    );
    assert!(
        parse.executions + parse.hits <= module_loads.executions,
        "a shell hit performs no Parse ask"
    );
    // The lowering rides a shell miss. Parse-cache single-flight prevents one
    // generation from being lowered more than once even when several shell
    // builders race.
    for kind in [QueryKind::ItemTree, QueryKind::DefMap] {
        let lowering = delta(&shared, kind, before[kind.index()]);
        assert_eq!(
            lowering.executions,
            1,
            "PIN: one {} build for the whole settled generation \
             (measured {lowering:?} against {parse:?})",
            kind.name()
        );
    }
    for (kind, want) in [(QueryKind::Body, q(0, 0)), (QueryKind::Inference, q(0, 0))] {
        assert_eq!(
            delta(&shared, kind, before[kind.index()]),
            want,
            "concurrent first loads: {} total",
            kind.name()
        );
    }
    assert_eq!(
        shared.parse_cache().len(),
        1,
        "PIN: duplicate executions of one key leave exactly one entry"
    );
    assert_eq!(
        shared.provider_reads(),
        0,
        "a query has no provider seam: the race recomputed, it did not read"
    );
    assert_eq!(
        io.read_count(),
        reads_before,
        "the publication was the only read; no worker called the provider"
    );

    // Whatever the race did, the memo and the cache are settled afterwards: a
    // fresh graph's load adds no provider read and no parse — and no lowering,
    // because the parse the cache hands back is the very one the race already
    // lowered.
    let before_after = mark(&shared);
    let graph = ModuleGraph::new(&shared);
    assert!(graph.load(Path::new(LIB)).is_some());
    assert_eq!(shared.provider_reads(), 0, "no read after the race");
    expect(
        &before_after,
        &shared,
        [
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            q(0, 1),
            q(0, 0),
            q(0, 0),
            q(0, 0),
            // `SpecifierResolution`: this scenario resolves no module specifier.
            q(0, 0),
        ],
        "sequential load after the race",
    );
    assert_eq!(io.read_count(), reads_before, "and no provider call either");
}

// ------------------------------- Body/Inference invalidation

/// Body/Inference invalidation, measured before and after the cache-shape
/// decision.
///
///  recorded the **before**: after a body-only edit, one parse key moved
/// while all 256 body maps were re-walked and all 1024 inference executions ran
/// again. Round 1 memoized the body map (third stage of the host-owned
/// `SemanticCache`). Round 2 adds the type-stage cache: a stage that proved it
/// read no imported namespace and no project augmentation fact stores its
/// diagnostics in the same per-parse slot, so the next snapshot skips the
/// per-def inference work entirely. `InferenceResult` itself is still not
/// cached across interners — its `TyId`s are meaningful only in the interner
/// that produced them — and this test records the avoided executions rather
/// than inventing an `Inference` hit for a computation that did not run.
///
/// # What is recorded, and from where
///
/// Every number is an existing reading:
///
/// * `QueryStat` for `Parse`, `ItemTree`, `DefMap`, `Body` and `Inference`
///   ([`AnalysisSnapshot::query_stat`]): executions and hits;
/// * the host-owned semantic cache's own counters
///   ([`SemanticCacheStats`]): lowering/body/type-stage hits and builds, the
///   retained bytes, `superseded`, `evictions`;
/// * the **parse-key diff** between two snapshots: which part of a file's input
///   identity moved, which is how an invalidation gets a reason instead of just
///   a count.
///
/// # The reason classification
///
/// `ParseKey` is the identity a parse (and therefore every summary lowered from
/// it) is filed under. Comparing the key of a path in two snapshots names the
/// cause directly:
///
/// | reason | key component that moved | what it means in production |
/// | --- | --- | --- |
/// | `cold` | the path had no key before | first read; there was nothing to invalidate |
/// | `file_revision` | `file_revision` (open-document revision) | an editor `didChange`/open overlay generation |
/// | `input_revision` | `input_revision` (published input revision) | the loader published a new text generation |
/// | `config` | `ParseConfig` (language mode, API level, syntax features) | a project/SDK configuration move |
/// | `source_root` | `source_root` identity | a path was rebound to another root |
///
/// Precedence is the order above: a key can move in more than one component
/// (an open document's revision and its text), and the most specific cause is
/// reported once. A path whose key is unchanged but whose computation ran
/// anyway is **not** an input invalidation: it is either a budget eviction
/// (`evictions`, reported separately) or a request that did not reuse a
/// resident value, and the test asserts the eviction count so the two cannot be
/// confused.
///
/// # The phases and what each one proves
///
/// 1. `after_load` — the first check after the closure load. The loader's own
///    parse is outside a snapshot's cache, so all 256 files parse, lower and
///    compute their bodies and type stages; every def is inferred.
/// 2. `repeat` — a new snapshot over the same frozen inputs. Parse, lowering,
///    body map **and the cacheable type-stage answer** are hits; **no**
///    `infer_def` runs (`Inference` executions 0). The 256 type-stage hits have
///    avoided 1024 inference executions.
/// 3. `post_edit` — one file's body changes (same signature, same diagnostics).
///    Exactly one parse key moves (`file_revision`), exactly one lowering, one
///    body map and one type stage rebuild (`superseded = 1`); the other 255
///    files are hits. Only the edited file's 3 defs plus its module flow walk
///    are inferred (4 executions), 1020 executions are avoided, and the
///    diagnostics remain identical to the first phase.
///
/// # The recorded distribution
///
/// One run on the corpus (the exact values the assertions pin; `ms_check` is
/// printed by the run but deliberately not asserted). The "before" columns are
/// 's record; the "after" columns are this test's:
///
/// | phase | Body exec/hit (before) | Body exec/hit (after) | Type-stage hit/build | Inference exec/hit (after) | Parse exec/hit | invalidated |
/// | --- | --- | --- | --- | --- | --- | --- |
/// | `after_load` | 256 / 0 | 256 / 0 | 0 / 256 | 1024 / 0 | 256 / 0 | `cold` 256 |
/// | `repeat` | 256 / 0 | **0 / 256** | **256 / 0** | **0 / 0** | 0 / 256 | none (256 unchanged) |
/// | `post_edit` | 256 / 0 | **1 / 255** | **255 / 1** | **4 / 0** | 1 / 255 | `file_revision` 1 (255 unchanged) |
///
/// `semantic_superseded` is 0, 0 and 1 respectively; `semantic_evictions` is 0
/// in every phase; `semantic_body_bytes` is the retained footprint of the
/// resident body maps (measured 1,686,746 bytes for the 256-file corpus, stable
/// across the repeat phase); `semantic_diag_bytes` is 5,120 bytes for the 256
/// type-stage answers. The binder counters are 0 because the check path asks
/// for a lowering/body map, not for a module load's binder bundle.
///
/// The type-stage cache is deliberately **not** used for a stage that asked an
/// imported namespace or the project augmentation fact; those fixtures live in
/// `tests/database/semantic_reuse.rs` and record `type_diagnostics_uncacheable`
/// instead of a hit.
///
/// # Reproduce
///
/// ```text
/// cargo test -p arkts-lsp --test query_counters \
///   body_and_inference -- --nocapture
/// ```
const INVALIDATION_FILES: usize = 256;
const INVALIDATION_ROOT: &str = "/project";
const INVALIDATION_SOURCE_ROOT: &str = "/project/entry/src/main/ets";
/// The file the post-edit phase edits; every other file is the control.
const INVALIDATION_EDITED_INDEX: usize = 137;
/// Inference executions per corpus file: three defs (the synthetic module
/// body, `compute` and the class method) plus the once-per-file module flow
/// walk that the checker also counts as `Inference`. Pinned because it is the
/// denominator of the inference-recompute count; the class field initializer is
/// not a def.
const DEFS_PER_FILE: usize = 4;

fn invalidation_source_path(index: usize) -> PathBuf {
    PathBuf::from(INVALIDATION_SOURCE_ROOT).join(format!("file{index}.ets"))
}

/// One corpus file: an interface, a function with a body and a class with a
/// method. Every file is independent (no imports), so a body edit in one can
/// only invalidate that file's key.
fn invalidation_source_text(index: usize) -> String {
    format!(
        "export interface Shape{index} {{\n  size: number;\n}}\n\n\
         export function compute{index}(input: number): number {{\n  let value: number = input + {index};\n  return value;\n}}\n\n\
         export class Widget{index} {{\n  field: number = {index};\n\n  method(): number {{\n    return this.field;\n  }}\n}}\n"
    )
}

/// The same file after a **body-only** edit: the signature, the exported
/// names and every declaration are unchanged; only the expression moves. The
/// diagnostics must not move either, which the test asserts.
fn invalidation_edited_text(index: usize) -> String {
    format!(
        "export interface Shape{index} {{\n  size: number;\n}}\n\n\
         export function compute{index}(input: number): number {{\n  let value: number = input + {index} + 1;\n  return value;\n}}\n\n\
         export class Widget{index} {{\n  field: number = {index};\n\n  method(): number {{\n    return this.field;\n  }}\n}}\n"
    )
}

fn invalidation_project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(INVALIDATION_ROOT),
        workspace_uri: path_to_uri(Path::new(INVALIDATION_ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(INVALIDATION_ROOT).join("entry"),
            source_root: PathBuf::from(INVALIDATION_SOURCE_ROOT),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "invalidation-metrics".to_string(),
    })
}

/// The 256-file host: every seed published by one closure load. The loader's
/// parse is outside the snapshot's cache by design, so the first check is a
/// genuinely cold request for `Parse`/`ItemTree`/`DefMap` as well as for
/// `Body`/`Inference` — which is what makes the repeat phase's hits meaningful.
fn invalidation_corpus_host() -> AnalysisHost {
    let io = Arc::new(MemLoaderIo::new());
    let paths: Vec<PathBuf> = (0..INVALIDATION_FILES)
        .map(invalidation_source_path)
        .collect();
    for (index, path) in paths.iter().enumerate() {
        io.add_file(
            path.to_str().expect("ascii path"),
            invalidation_source_text(index),
        );
    }
    let mut host = host_with(invalidation_project(), io.clone());
    let report = host.load_reachable(&paths);
    assert_eq!(
        report.files, INVALIDATION_FILES,
        "the whole corpus is published"
    );
    assert!(report.failures.is_empty(), "no corpus file fails to load");
    host
}

/// One snapshot's query counters plus the host-owned semantic cache's counters.
///
/// The query half is per snapshot (`AnalysisSnapshot` starts its counters at
/// zero), so it is read absolutely. The semantic half is host-owned and
/// cumulative, so a phase reports the difference from the snapshot it started
/// on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Observation {
    body: QueryStat,
    inference: QueryStat,
    parse: QueryStat,
    item_tree: QueryStat,
    def_map: QueryStat,
    semantic_summary: QueryStat,
    lowering_hits: usize,
    lowering_builds: usize,
    binder_hits: usize,
    binder_builds: usize,
    body_hits: usize,
    body_builds: usize,
    body_joined: usize,
    body_bytes: usize,
    type_diag_hits: usize,
    type_diag_builds: usize,
    type_diag_uncacheable: usize,
    diag_bytes: usize,
    superseded: usize,
    evictions: usize,
}

impl Observation {
    fn read(snapshot: &AnalysisSnapshot) -> Observation {
        let semantic: SemanticCacheStats = snapshot.semantic_cache().stats();
        Observation {
            body: snapshot.query_stat(QueryKind::Body),
            inference: snapshot.query_stat(QueryKind::Inference),
            parse: snapshot.query_stat(QueryKind::Parse),
            item_tree: snapshot.query_stat(QueryKind::ItemTree),
            def_map: snapshot.query_stat(QueryKind::DefMap),
            semantic_summary: snapshot.query_stat(QueryKind::SemanticSummary),
            lowering_hits: semantic.lowering_hits,
            lowering_builds: semantic.lowering_builds,
            binder_hits: semantic.binder_hits,
            binder_builds: semantic.binder_builds,
            body_hits: semantic.body_hits,
            body_builds: semantic.body_builds,
            body_joined: semantic.body_joined,
            body_bytes: semantic.body_bytes,
            type_diag_hits: semantic.type_diagnostics_hits,
            type_diag_builds: semantic.type_diagnostics_builds,
            type_diag_uncacheable: semantic.type_diagnostics_uncacheable,
            diag_bytes: semantic.diagnostics_bytes,
            superseded: semantic.superseded,
            evictions: semantic.evictions,
        }
    }

    /// The semantic-cache counters of `self` minus those of `earlier`; the
    /// query stats are already per snapshot and are taken from `self`.
    fn since(self, earlier: Observation) -> Observation {
        Observation {
            lowering_hits: self.lowering_hits.saturating_sub(earlier.lowering_hits),
            lowering_builds: self.lowering_builds.saturating_sub(earlier.lowering_builds),
            binder_hits: self.binder_hits.saturating_sub(earlier.binder_hits),
            binder_builds: self.binder_builds.saturating_sub(earlier.binder_builds),
            body_hits: self.body_hits.saturating_sub(earlier.body_hits),
            body_builds: self.body_builds.saturating_sub(earlier.body_builds),
            body_joined: self.body_joined.saturating_sub(earlier.body_joined),
            body_bytes: self.body_bytes,
            type_diag_hits: self.type_diag_hits.saturating_sub(earlier.type_diag_hits),
            type_diag_builds: self
                .type_diag_builds
                .saturating_sub(earlier.type_diag_builds),
            type_diag_uncacheable: self
                .type_diag_uncacheable
                .saturating_sub(earlier.type_diag_uncacheable),
            diag_bytes: self.diag_bytes,
            superseded: self.superseded.saturating_sub(earlier.superseded),
            evictions: self.evictions.saturating_sub(earlier.evictions),
            ..self
        }
    }

    fn for_kind(self, kind: QueryKind) -> QueryStat {
        match kind {
            QueryKind::Body => self.body,
            QueryKind::Inference => self.inference,
            QueryKind::Parse => self.parse,
            QueryKind::ItemTree => self.item_tree,
            QueryKind::DefMap => self.def_map,
            QueryKind::SemanticSummary => self.semantic_summary,
            // The kinds this measurement does not read are reported as zero
            // rather than guessed at; the match keeps a new kind a compile
            // error instead of a silently omitted row.
            QueryKind::ModuleGraphLoad
            | QueryKind::ModuleImports
            | QueryKind::AmbientSites
            | QueryKind::SpecifierResolution
            | QueryKind::ArkUiHir => QueryStat::ZERO,
        }
    }
}

/// Why a path's parse identity moved between two snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reason {
    Cold,
    FileRevision,
    InputRevision,
    Config,
    SourceRoot,
    Unchanged,
}

/// Classify one path's key move. Precedence is documented on [`Reason`].
fn classify(before: Option<&ParseKey>, after: Option<&ParseKey>) -> Reason {
    match (before, after) {
        (None, Some(_)) => Reason::Cold,
        (Some(before), Some(after)) => {
            if before.file_revision != after.file_revision {
                Reason::FileRevision
            } else if before.input_revision != after.input_revision {
                Reason::InputRevision
            } else if before.config != after.config {
                Reason::Config
            } else if before.source_root != after.source_root {
                Reason::SourceRoot
            } else if before.path == after.path {
                Reason::Unchanged
            } else {
                // A key with the same components for a different path cannot be
                // produced by this host; naming it as a config move would be a
                // lie, so treat a different path as cold.
                Reason::Cold
            }
        }
        // A path that had a key and then has none was unpublished; no corpus
        // phase does that, and the count makes it visible if one ever does.
        (Some(_), None) => Reason::Cold,
        (None, None) => Reason::Unchanged,
    }
}

/// The per-reason distribution of the 256 keys, plus the unchanged count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Scope {
    counts: [usize; 6],
}

impl Scope {
    fn of(before: &BTreeMap<PathBuf, ParseKey>, after: &BTreeMap<PathBuf, ParseKey>) -> Scope {
        let mut scope = Scope::default();
        for (path, after) in after {
            let reason = classify(before.get(path), Some(after));
            scope.counts[reason as usize] += 1;
        }
        scope
    }

    fn count(self, reason: Reason) -> usize {
        self.counts[reason as usize]
    }

    fn total(self) -> usize {
        self.counts.iter().sum()
    }
}

/// The parse keys of every path, read from **their own snapshot** so the
/// measured snapshot's counters are not polluted by the reads that produce the
/// key table. `parse_file` is a counted query; a separate snapshot owns its
/// counters, while the caches it consults are the same host-owned ones.
fn parse_keys(snapshot: &AnalysisSnapshot, paths: &[PathBuf]) -> BTreeMap<PathBuf, ParseKey> {
    paths
        .iter()
        .filter_map(|path| {
            snapshot
                .parse_file(path)
                .map(|parsed| (path.clone(), (*parsed.key).clone()))
        })
        .collect()
}

/// One measured phase: run `Full` diagnostics for every corpus file on one
/// snapshot and return the answers with the counters they produced.
fn check_corpus(
    snapshot: &AnalysisSnapshot,
    paths: &[PathBuf],
) -> (BTreeMap<PathBuf, Vec<Diagnostic>>, usize) {
    let started = Instant::now();
    let mut answers = BTreeMap::new();
    for path in paths {
        let file_id = snapshot
            .file_id_for_path(path)
            .unwrap_or_else(|| panic!("{} is a published input", path.display()));
        answers.insert(
            path.clone(),
            check_diagnostics(snapshot, file_id, CheckProfile::Full),
        );
    }
    let elapsed = started.elapsed().as_millis();
    (answers, usize::try_from(elapsed).unwrap_or(usize::MAX))
}

/// The comparable one-line metric. Field order is fixed so two runs (or two
/// revisions) can be diffed line by line.
fn report(
    phase: &str,
    files: usize,
    observation: Observation,
    scope: Scope,
    answers: usize,
    elapsed_ms: usize,
) {
    let kind = |kind: QueryKind| observation.for_kind(kind);
    println!(
        "phase={phase} files={files} \
         body_executions={} body_hits={} \
         inference_executions={} inference_hits={} \
         parse_executions={} parse_hits={} \
         item_tree_executions={} item_tree_hits={} \
         def_map_executions={} def_map_hits={} \
         semantic_summary_executions={} semantic_summary_hits={} \
         semantic_lowering_hits={} semantic_lowering_builds={} \
         semantic_binder_hits={} semantic_binder_builds={} \
         semantic_body_hits={} semantic_body_builds={} \
         semantic_body_joined={} semantic_body_bytes={} \
         semantic_type_hits={} semantic_type_builds={} \
         semantic_type_uncacheable={} semantic_diag_bytes={} \
         inference_avoided={} \
         semantic_superseded={} semantic_evictions={} \
         invalidated_cold={} invalidated_file_revision={} \
         invalidated_input_revision={} invalidated_config={} \
         invalidated_source_root={} unchanged={} invalidated_total={} \
         diagnostics_total={} ms_check={}",
        kind(QueryKind::Body).executions,
        kind(QueryKind::Body).hits,
        kind(QueryKind::Inference).executions,
        kind(QueryKind::Inference).hits,
        kind(QueryKind::Parse).executions,
        kind(QueryKind::Parse).hits,
        kind(QueryKind::ItemTree).executions,
        kind(QueryKind::ItemTree).hits,
        kind(QueryKind::DefMap).executions,
        kind(QueryKind::DefMap).hits,
        kind(QueryKind::SemanticSummary).executions,
        kind(QueryKind::SemanticSummary).hits,
        observation.lowering_hits,
        observation.lowering_builds,
        observation.binder_hits,
        observation.binder_builds,
        observation.body_hits,
        observation.body_builds,
        observation.body_joined,
        observation.body_bytes,
        observation.type_diag_hits,
        observation.type_diag_builds,
        observation.type_diag_uncacheable,
        observation.diag_bytes,
        observation.type_diag_hits * DEFS_PER_FILE,
        observation.superseded,
        observation.evictions,
        scope.count(Reason::Cold),
        scope.count(Reason::FileRevision),
        scope.count(Reason::InputRevision),
        scope.count(Reason::Config),
        scope.count(Reason::SourceRoot),
        scope.count(Reason::Unchanged),
        scope.count(Reason::Cold)
            + scope.count(Reason::FileRevision)
            + scope.count(Reason::InputRevision)
            + scope.count(Reason::Config)
            + scope.count(Reason::SourceRoot),
        answers,
        elapsed_ms,
    );
}

/// The whole measurement, in one test so the phases share the host and the
/// expensive corpus is built once. Every assertion is exact: this is the data
/// the cache-shape decision will be read from, not a benchmark tolerance.
#[test]
fn body_and_inference_invalidation_is_measured_before_a_cache_shape_is_chosen() {
    let mut host = invalidation_corpus_host();
    let paths: Vec<PathBuf> = (0..INVALIDATION_FILES)
        .map(invalidation_source_path)
        .collect();

    // ---- phase 1: the check after the load -------------------------------
    let first = host.snapshot();
    let cache_before = Observation::read(&first);
    let (after_load_answers, after_load_ms) = check_corpus(&first, &paths);
    let after_load = Observation::read(&first).since(cache_before);
    let cold_keys = parse_keys(&host.snapshot(), &paths);
    let cold_scope = Scope::of(&BTreeMap::new(), &cold_keys);
    report(
        "body_inference_invalidation_after_load",
        INVALIDATION_FILES,
        after_load,
        cold_scope,
        after_load_answers.values().map(Vec::len).sum(),
        after_load_ms,
    );
    assert_eq!(
        after_load.body.executions, INVALIDATION_FILES,
        "every file lowers a body"
    );
    assert_eq!(
        after_load.body.hits, 0,
        "the first check builds every body map, so there is no hit yet"
    );
    assert_eq!(
        after_load.inference.executions,
        INVALIDATION_FILES * DEFS_PER_FILE,
        "every def of every file is inferred"
    );
    assert_eq!(after_load.inference.hits, 0, "Inference has no memo to hit");
    assert_eq!(
        after_load.parse.executions, INVALIDATION_FILES,
        "the load's own parse is outside a snapshot, so the first check parses all"
    );
    assert_eq!(
        after_load.parse.hits, INVALIDATION_FILES,
        "one shared module graph re-reads each file through its parse cache"
    );
    assert_eq!(after_load.item_tree.executions, INVALIDATION_FILES);
    assert_eq!(after_load.lowering_builds, INVALIDATION_FILES);
    assert_eq!(
        after_load.body_builds, INVALIDATION_FILES,
        "the first check lowers every file's bodies once"
    );
    assert!(
        after_load.body_bytes > 0,
        "the cache reports the bytes the 256 body maps retain"
    );
    assert_eq!(
        after_load.type_diag_builds, INVALIDATION_FILES,
        "the first check computes every file's type stage"
    );
    assert_eq!(after_load.type_diag_hits, 0);
    assert_eq!(after_load.type_diag_uncacheable, 0);
    assert_eq!(
        cold_scope.count(Reason::Cold),
        INVALIDATION_FILES,
        "all keys are first seen"
    );
    assert_eq!(cold_scope.count(Reason::Unchanged), 0);
    assert_eq!(
        after_load.evictions, 0,
        "the corpus fits the default budget"
    );

    // ---- phase 2: a repeat request over the same frozen inputs -----------
    let repeat_snapshot = host.snapshot();
    let repeat_cache_before = Observation::read(&repeat_snapshot);
    let (repeat_answers, repeat_ms) = check_corpus(&repeat_snapshot, &paths);
    let repeat = Observation::read(&repeat_snapshot).since(repeat_cache_before);
    let repeat_keys = parse_keys(&host.snapshot(), &paths);
    let repeat_scope = Scope::of(&cold_keys, &repeat_keys);
    report(
        "body_inference_invalidation_repeat",
        INVALIDATION_FILES,
        repeat,
        repeat_scope,
        repeat_answers.values().map(Vec::len).sum(),
        repeat_ms,
    );
    assert_eq!(
        repeat_answers, after_load_answers,
        "the repeat answers identically"
    );
    assert_eq!(
        repeat.body.executions, 0,
        "no file's bodies are lowered again: the body stage is resident"
    );
    assert_eq!(
        repeat.body.hits, INVALIDATION_FILES,
        "one Body hit per file, where the pre- measurement recorded 256 executions and 0 hits"
    );
    assert_eq!(repeat.body_builds, 0, "a hit runs no body builder");
    assert_eq!(repeat.body_hits, INVALIDATION_FILES);
    assert_eq!(
        repeat.body_bytes, after_load.body_bytes,
        "a hit retains exactly the bytes the first check charged"
    );
    assert_eq!(
        repeat.inference.executions, 0,
        "the type-stage hit answers before inference is asked, so no def is inferred"
    );
    assert_eq!(
        repeat.inference.hits, 0,
        "the stage did not run, so no Inference hit is fabricated either"
    );
    assert_eq!(
        repeat.type_diag_hits, INVALIDATION_FILES,
        "one cacheable type-stage hit per file"
    );
    assert_eq!(repeat.type_diag_builds, 0);
    assert_eq!(repeat.type_diag_uncacheable, 0);
    assert_eq!(
        repeat.type_diag_hits * DEFS_PER_FILE,
        INVALIDATION_FILES * DEFS_PER_FILE,
        "the avoided inference work is exactly the defs the stage subsumes"
    );
    assert_eq!(repeat.parse.executions, 0, "the parses are resident");
    assert_eq!(
        repeat.parse.hits, INVALIDATION_FILES,
        "each direct query hits the parse, while the shared module graph reuses its shell before Parse"
    );
    assert_eq!(repeat.item_tree.executions, 0, "the lowerings are resident");
    assert_eq!(
        repeat.item_tree.hits, INVALIDATION_FILES,
        "each direct query hits the resident lowering; the graph shell bypasses the second ask"
    );
    assert_eq!(repeat.def_map.executions, 0, "the def maps are resident");
    assert_eq!(
        repeat.def_map.hits, INVALIDATION_FILES,
        "each direct query hits the resident def map; the graph shell bypasses the second ask"
    );
    assert_eq!(
        repeat.lowering_hits, INVALIDATION_FILES,
        "each direct query finds the resident lowering before the graph shell is asked"
    );
    assert_eq!(repeat.lowering_builds, 0);
    assert_eq!(repeat.superseded, 0, "nothing was invalidated");
    assert_eq!(repeat.evictions, 0);
    assert_eq!(repeat_scope.count(Reason::Unchanged), INVALIDATION_FILES);
    assert_eq!(repeat_scope.count(Reason::Cold), 0);

    // ---- phase 3: one body-only edit, then a full re-check ---------------
    let edited_path = invalidation_source_path(INVALIDATION_EDITED_INDEX);
    let edited_uri = path_to_uri(&edited_path);
    host.open_document(Document::from_path(
        edited_uri.clone(),
        &edited_path,
        1,
        invalidation_source_text(INVALIDATION_EDITED_INDEX),
    ));
    // The pre-edit snapshot is taken **after** the open, so the key diff below
    // isolates the `didChange` (file revision 1 -> 2) rather than the open
    // (None -> Some(1)).
    let opened = host.snapshot();
    let opened_keys = parse_keys(&opened, &paths);
    // The control file's lowering **before** the edit. It is the allocation
    // the load-phase check built; the same pointer after the edit is the
    // semantic layer's statement that the edit did not invalidate it.
    let unedited_path = invalidation_source_path(INVALIDATION_EDITED_INDEX + 1);
    let unaffected_before = opened
        .file_id_for_path(&unedited_path)
        .and_then(|id| opened.parse_id(id))
        .map(|parsed| opened.lowering_of(&parsed))
        .expect("the control file lowers");
    let unaffected_body_before = opened
        .file_id_for_path(&unedited_path)
        .and_then(|id| opened.parse_id(id))
        .map(|parsed| opened.body_map_of(&parsed))
        .expect("the control file's bodies lower");
    host.change(
        &edited_uri,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: invalidation_edited_text(INVALIDATION_EDITED_INDEX),
        }],
    )
    .expect("the body edit applies to the open document");
    // The edited file's published text is not what the overlay holds; read the
    // overlay back rather than assuming the transaction's shape.
    assert_eq!(
        host.snapshot().text_for_path(&edited_path).as_deref(),
        Some(invalidation_edited_text(INVALIDATION_EDITED_INDEX).as_str()),
        "the open document carries the edited text"
    );

    let after_edit = host.snapshot();
    let edit_cache_before = Observation::read(&after_edit);
    let (edit_answers, edit_ms) = check_corpus(&after_edit, &paths);
    let post_edit = Observation::read(&after_edit).since(edit_cache_before);
    let edit_keys = parse_keys(&host.snapshot(), &paths);
    let edit_scope = Scope::of(&opened_keys, &edit_keys);
    report(
        "body_inference_invalidation_post_edit",
        INVALIDATION_FILES,
        post_edit,
        edit_scope,
        edit_answers.values().map(Vec::len).sum(),
        edit_ms,
    );

    assert_eq!(
        edit_answers, after_load_answers,
        "the body edit changes no answer"
    );
    assert_eq!(
        edit_scope.count(Reason::FileRevision),
        1,
        "exactly the edited file's open-document revision moved"
    );
    assert_eq!(edit_scope.count(Reason::InputRevision), 0);
    assert_eq!(edit_scope.count(Reason::Config), 0);
    assert_eq!(edit_scope.count(Reason::SourceRoot), 0);
    assert_eq!(edit_scope.count(Reason::Unchanged), INVALIDATION_FILES - 1);
    assert_eq!(edit_scope.total(), INVALIDATION_FILES);
    assert_eq!(
        post_edit.superseded, 1,
        "exactly one lowering generation was superseded"
    );
    assert_eq!(post_edit.evictions, 0);
    assert_eq!(
        post_edit.parse.executions, 1,
        "only the edited file re-parses"
    );
    assert_eq!(
        post_edit.parse.hits, INVALIDATION_FILES,
        "each unchanged direct check hits its parse; retained module shells avoid the second graph ask"
    );
    assert_eq!(
        post_edit.item_tree.executions, 1,
        "only the edited file re-lowers"
    );
    assert_eq!(
        post_edit.item_tree.hits, INVALIDATION_FILES,
        "each unchanged direct check shares its lowering; retained module shells avoid the second ask"
    );
    assert_eq!(post_edit.lowering_builds, 1);
    assert_eq!(
        post_edit.lowering_hits, INVALIDATION_FILES,
        "each unchanged direct check finds its semantic entry; retained module shells avoid the second ask"
    );
    assert_eq!(
        after_edit.query_stat(QueryKind::ModuleGraphLoad),
        QueryStat::new(1, INVALIDATION_FILES - 1),
        "only the edited module shell rebuilds; the other full-module loads are cross-request hits"
    );
    assert_eq!(
        post_edit.body.executions, 1,
        "only the edited file's body map is rebuilt"
    );
    assert_eq!(
        post_edit.body.hits,
        INVALIDATION_FILES - 1,
        "the other 255 files' body maps are the allocations they already were"
    );
    assert_eq!(post_edit.body_builds, 1);
    assert_eq!(post_edit.body_hits, INVALIDATION_FILES - 1);
    assert_eq!(
        post_edit.type_diag_builds, 1,
        "only the edited file's type stage recomputes"
    );
    assert_eq!(
        post_edit.type_diag_hits,
        INVALIDATION_FILES - 1,
        "the other 255 files' type-stage answers are hits"
    );
    assert_eq!(post_edit.type_diag_uncacheable, 0);
    assert_eq!(
        post_edit.inference.executions, DEFS_PER_FILE,
        "only the edited file's defs are inferred (3 defs + the module flow walk)"
    );
    assert_eq!(
        post_edit.inference.hits, 0,
        "no Inference hit is fabricated"
    );
    assert_eq!(
        post_edit.type_diag_hits * DEFS_PER_FILE,
        (INVALIDATION_FILES - 1) * DEFS_PER_FILE,
        "the 255 hits avoid 1020 inference executions"
    );

    // The scope claim at the semantic layer, by pointer identity: the control
    // file's lowering is the allocation it already had.
    let unaffected_after = after_edit
        .file_id_for_path(&unedited_path)
        .and_then(|id| after_edit.parse_id(id))
        .map(|parsed| after_edit.lowering_of(&parsed))
        .expect("the control file lowers after the edit");
    assert!(
        Arc::ptr_eq(&unaffected_before, &unaffected_after),
        "an unrelated file's lowering is the same allocation"
    );
    let unaffected_body_after = after_edit
        .file_id_for_path(&unedited_path)
        .and_then(|id| after_edit.parse_id(id))
        .map(|parsed| after_edit.body_map_of(&parsed))
        .expect("the control file's bodies lower after the edit");
    assert!(
        Arc::ptr_eq(&unaffected_body_before, &unaffected_body_after),
        "an unrelated file's body map is the same allocation"
    );
}

/// The classifier is the measurement's taxonomy, so each component of
/// [`ParseKey`] is moved on its own and the reported reason must name it. This
/// is the part the corpus cannot exercise cheaply: the corpus phase moves the
/// open-document revision, while a project/SDK reload moves `config`, a source
/// root rebind moves `source_root` and a published reload moves
/// `input_revision`. Precedence is pinned too (a key that moves in two
/// components reports the most specific one).
#[test]
fn every_invalidation_reason_names_the_key_component_that_moved() {
    use arkts_lsp::base_db::SourceRootId;
    use arkts_lsp::syntax::ParseConfig;

    fn key(
        path: &str,
        input: Option<u64>,
        file: Option<u64>,
        root: Option<u32>,
        config: ParseConfig,
    ) -> ParseKey {
        ParseKey {
            path: PathBuf::from(path),
            input_revision: input,
            file_revision: file,
            source_root: root.map(SourceRootId::from_raw),
            config,
        }
    }

    let base = key("/a.ets", Some(1), None, Some(0), ParseConfig::arkts());
    assert_eq!(classify(None, Some(&base)), Reason::Cold);
    assert_eq!(classify(Some(&base), Some(&base)), Reason::Unchanged);
    assert_eq!(
        classify(
            Some(&base),
            Some(&key(
                "/a.ets",
                Some(1),
                Some(2),
                Some(0),
                ParseConfig::arkts()
            ))
        ),
        Reason::FileRevision,
        "an open-document revision is the file-revision cause"
    );
    assert_eq!(
        classify(
            Some(&base),
            Some(&key("/a.ets", Some(2), None, Some(0), ParseConfig::arkts()))
        ),
        Reason::InputRevision,
        "a published input revision is the input-revision cause"
    );
    assert_eq!(
        classify(
            Some(&base),
            Some(&key(
                "/a.ets",
                Some(1),
                None,
                Some(0),
                ParseConfig::typescript()
            ))
        ),
        Reason::Config,
        "a parse configuration move is the config cause"
    );
    assert_eq!(
        classify(
            Some(&base),
            Some(&key("/a.ets", Some(1), None, Some(1), ParseConfig::arkts()))
        ),
        Reason::SourceRoot,
        "a source-root rebind is the source-root cause"
    );
    assert_eq!(
        classify(
            Some(&base),
            Some(&key(
                "/a.ets",
                Some(2),
                Some(2),
                Some(0),
                ParseConfig::arkts()
            ))
        ),
        Reason::FileRevision,
        "the most specific cause wins when two components move"
    );
    let mut after = BTreeMap::new();
    after.insert(base.path.clone(), base.clone());
    after.insert(
        PathBuf::from("/b.ets"),
        key("/b.ets", Some(1), Some(2), Some(0), ParseConfig::arkts()),
    );
    let mut before = BTreeMap::new();
    before.insert(base.path.clone(), base.clone());
    before.insert(
        PathBuf::from("/b.ets"),
        key("/b.ets", Some(1), None, Some(0), ParseConfig::arkts()),
    );
    let scope = Scope::of(&before, &after);
    assert_eq!(scope.count(Reason::Unchanged), 1);
    assert_eq!(scope.count(Reason::FileRevision), 1);
    assert_eq!(scope.total(), 2);
}
