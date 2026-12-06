//! Cross-request semantic-summary reuse.
//!
//! The contract this file pins, one test per acceptance criterion:
//!
//! 1. **a hot parse hit is now a hot semantic hit.** Consecutive **new
//!    snapshots** of one host answering `textDocument/definition` and
//!    `textDocument/hover` over the same frozen inputs build the `ItemTree`,
//!    the `DefMap` and the binder bundle **once**, not once per request, and
//!    the parse and the semantic halves are counted separately.
//! 2. **one build per key, whoever asks first.** Concurrent first asks of one
//!    file merge into one build (the old memo documented two), and a
//!    request that is already cancelled builds privately without seeding or
//!    joining the shared one.
//! 3. **public surface versus body.** A body edit rebuilds exactly the edited
//!    file's summary; every other file — including files whose surface the
//!    edited file's answers read — keeps the value it already had, and a body
//!    that can change a public type (an unannotated return) propagates.
//! 4. **invalidation is by input identity.** A moved parse config or source
//!    root is a different key and rebuilds; a re-parse never serves the old
//!    generation's positions.
//! 5. **answers never depend on the budget.** Cache off, a tiny budget and the
//!    default budget answer identically, and the cache reports what it
//!    retained.
//!
//! Every fixture is hermetic: a [`MemLoaderIo`] holds the "disk" and a closure
//! load publishes the frozen inputs, so every query is IO-free
//! (`provider_reads() == 0` is asserted where it matters).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::body::BodyMap;
use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use arkts_lsp::analysis::diagnostics::Diagnostic;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::infer::expr_type_in_file;
use arkts_lsp::analysis::query::{LoweredFile, QueryKind, QueryStat};
use arkts_lsp::analysis::scope::{Scope, ScopeKind};
use arkts_lsp::analysis::semantic_cache::{BinderBundle, ProvidedFrom};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::analysis::{BraceContextIndex, LabelIndex, NamespaceIndex};
use arkts_lsp::base_db::{MemLoaderIo, SourceRootConfig};
use arkts_lsp::cancel::CancelToken;
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::hover::hover;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::text::{Document, LanguageKind, TextPosition, TextRange, path_to_uri};
use arkts_lsp_test_support::coords::offset_of;
use arkts_lsp_test_support::protocol::path_uri as uri;
use arkts_lsp_test_support::snapshot::host_with;

// ------------------------------------------------------------------ fixture

const ROOT: &str = "/project";
const ETS: &str = "/project/entry/src/main/ets";
const LEGACY: &str = "/project/legacy/src/main/ets";
const MAIN: &str = "/project/entry/src/main/ets/main.ets";
const LIB: &str = "/project/entry/src/main/ets/lib.ets";

const MAIN_TEXT: &str =
    "import { helper } from './lib';\nexport function run(): number {\n  return helper();\n}\n";
const LIB_TEXT: &str = "export function helper(): number {\n  return 1;\n}\n";

/// The body edit that changes no public signature: same import, same exported
/// signature, one different expression inside the body.
const MAIN_TEXT_BODY_EDIT: &str =
    "import { helper } from './lib';\nexport function run(): number {\n  return helper() + 1;\n}\n";

/// A file whose **public** binding's type comes from a body with no return
/// annotation: `made` is a `number` only because `make`'s body returns one, and
/// the edit below makes it a `string`. This is the shape the surface rule must
/// not swallow — the declaration's signature text is identical in both
/// generations, and only the body determines the type.
const LIB_TEXT_BODY_TYPED_NUMBER: &str =
    "export function make() {\n  return 1;\n}\nexport const made = make();\n";
const LIB_TEXT_BODY_TYPED_STRING: &str =
    "export function make() {\n  return 'one';\n}\nexport const made = make();\n";

/// The caret on the `helper` use in [`MAIN_TEXT`]: line 2, character 9.
const HELPER_USE: lsp_types::Position = lsp_types::Position {
    line: 2,
    character: 9,
};
/// The caret on the `value` binding in [`MAIN_TEXT_INFERRED`].
const VALUE_BINDING: lsp_types::Position = lsp_types::Position {
    line: 1,
    character: 13,
};

fn single_root_project(digest: &str) -> Arc<ProjectModel> {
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

/// A published two-file project: `main.ets` imports `helper` from `lib.ets`.
fn published_host() -> (Arc<MemLoaderIo>, AnalysisHost) {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, MAIN_TEXT).add_file(LIB, LIB_TEXT);
    let mut host = host_with(single_root_project("semantic-reuse"), io.clone());
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert_eq!(report.files, 2, "the load publishes main and lib");
    assert!(report.failures.is_empty(), "no load failure expected");
    (io, host)
}

fn stat(snapshot: &AnalysisSnapshot, kind: QueryKind) -> QueryStat {
    snapshot.query_stat(kind)
}

/// The answers one request-shaped sequence produces: the definition location
/// and the hover text. Two of these compare equal exactly when the answers do.
#[derive(Debug, PartialEq, Eq)]
struct Answers {
    definition: Option<lsp_types::Location>,
    hover: Option<String>,
    hover_inferred: Option<String>,
}

fn answers(snapshot: &AnalysisSnapshot, main: &str, lib: &str) -> Answers {
    let main_uri = uri(main);
    let lib_uri = uri(lib);
    // The definition of `helper` at its use site in `main`.
    let definition = definition(snapshot, &main_uri, HELPER_USE);
    let helper_hover = hover(snapshot, &main_uri, HELPER_USE).map(|hover| render(&hover));
    let hover_inferred = hover(snapshot, &main_uri, VALUE_BINDING).map(|hover| render(&hover));
    let _ = lib_uri;
    Answers {
        definition,
        hover: helper_hover,
        hover_inferred,
    }
}

fn render(hover: &lsp_types::Hover) -> String {
    match &hover.contents {
        lsp_types::HoverContents::Scalar(marked) => markup(marked),
        lsp_types::HoverContents::Array(items) => {
            items.iter().map(markup).collect::<Vec<_>>().join("\n")
        }
        lsp_types::HoverContents::Markup(content) => content.value.clone(),
    }
}

fn markup(marked: &lsp_types::MarkedString) -> String {
    match marked {
        lsp_types::MarkedString::String(text) => text.clone(),
        lsp_types::MarkedString::LanguageString(value) => value.value.clone(),
    }
}

/// A minimal binder bundle: the semantic cache's binder stage is counted at the
/// snapshot boundary, and this test drives that boundary without a module graph
/// (a cancelled snapshot refuses to parse, so no load can reach it).
fn empty_bundle() -> BinderBundle {
    BinderBundle {
        identifier_names: Arc::from(Vec::new()),
        may_contribute_globals: false,
        scope: Arc::new(Scope {
            kind: ScopeKind::Module,
            range: TextRange::default(),
            body_range: None,
            signature: None,
            symbols: Vec::new(),
            errors: Vec::new(),
            child_scopes: Vec::new(),
            owner: None,
        }),
        expression_bodies: Arc::from(Vec::new()),
        namespaces: Arc::new(NamespaceIndex::default()),
        labels: Arc::new(LabelIndex::default()),
        braces: Arc::new(BraceContextIndex::default()),
        dynamic_imports: Arc::from(Vec::new()),
    }
}

// --------------------------------------------- 1. cross-snapshot semantic hits

/// Six consecutive **new snapshots** of one host answer the same definition and
/// hover, and only the first builds the semantics. Later requests are answered
/// by the outer module cache before another semantic lowering is asked for,
/// while `Parse`, `ItemTree`, `DefMap` and `SemanticSummary` keep separate
/// counters.
#[test]
fn consecutive_snapshots_reuse_the_lowering_and_the_binder() {
    let (_io, host) = published_host();

    let first_snapshot = host.snapshot();
    let first = answers(&first_snapshot, MAIN, LIB);
    assert!(first.definition.is_some(), "the use site resolves");
    // The sequence reads two files (`main` and its dependency `lib`) and loads
    // them through several entry points; the counted truth is two lowerings and
    // two binder bundles, one per file. The three `ItemTree`/`DefMap` hits and
    // two `SemanticSummary` hits are the repeated semantic readers inside that
    // first request.
    assert_eq!(
        stat(&first_snapshot, QueryKind::ItemTree),
        QueryStat::new(2, 3),
        "the first request lowers each file once (main and lib)"
    );
    assert_eq!(
        stat(&first_snapshot, QueryKind::DefMap),
        QueryStat::new(2, 3),
        "and lowers each DefMap with it"
    );
    assert_eq!(
        stat(&first_snapshot, QueryKind::SemanticSummary),
        QueryStat::new(2, 2),
        "the first request also binds each file it loads, once"
    );
    assert_eq!(
        stat(&first_snapshot, QueryKind::ModuleGraphLoad),
        QueryStat::new(2, 24),
        "each of main and lib builds one full-module shell; the other graph \
         lookups are hits, including the two shells retained from the loader's \
         reachable-load pass"
    );
    let retained = first_snapshot.semantic_cache().stats();
    assert_eq!(retained.entries, 2);
    assert_eq!(retained.lowering_builds, 2, "one lowering per file");
    assert_eq!(retained.lowering_hits, 3, "later asks reuse the two builds");
    assert_eq!(retained.binder_builds, 2, "one binder bundle per file");
    assert_eq!(retained.binder_hits, 2, "later asks reuse the two bundles");
    assert!(retained.resident_bytes > 0, "the retained values use bytes");
    assert!(
        retained.pinned_parse_bytes > 0,
        "the retained entries pin their parses"
    );

    // Every later snapshot answers the same sequence with **zero** executions.
    // The outer module cache supplies the modules. The shared semantic cache
    // records three lowering and two binder hits per later request, while its
    // two builds and resident charge stay fixed.
    let mut steady: Option<(QueryStat, QueryStat, QueryStat, QueryStat, QueryStat)> = None;
    for request in 2..=6 {
        let snapshot = host.snapshot();
        assert_eq!(
            answers(&snapshot, MAIN, LIB),
            first,
            "request {request}: the answers do not move with the counters"
        );
        let observed = (
            stat(&snapshot, QueryKind::Parse),
            stat(&snapshot, QueryKind::ItemTree),
            stat(&snapshot, QueryKind::DefMap),
            stat(&snapshot, QueryKind::SemanticSummary),
            stat(&snapshot, QueryKind::ModuleGraphLoad),
        );
        assert_eq!(
            observed,
            (
                // Three hits for the definition, five for the declaration and
                // token caches on the first hover, and two for the inferred
                // hover. The navigation token cache keys shared tokens by
                // parse, so its main/lib lookups are parse hits, not parses.
                QueryStat::new(0, 10),
                QueryStat::new(0, 3),
                QueryStat::new(0, 3),
                QueryStat::new(0, 2),
                QueryStat::new(0, 25),
            ),
            "request {request}: the outer module cache answers subsequent \
             requests with zero full-module builds; its request-local and host \
             lookups, plus the semantic readers, remain exact hits"
        );
        match steady {
            None => steady = Some(observed),
            Some(want) => assert_eq!(
                observed, want,
                "request {request}: the steady-state counters are identical"
            ),
        }
        let stats = snapshot.semantic_cache().stats();
        assert_eq!(stats.lowering_builds, 2, "request {request}");
        assert_eq!(
            stats.lowering_hits,
            3 * request,
            "request {request}: each answer sequence makes three resident asks"
        );
        assert_eq!(stats.binder_builds, 2, "request {request}");
        assert_eq!(
            stats.binder_hits,
            2 * request,
            "request {request}: each answer sequence makes two resident asks"
        );
        assert_eq!(
            stats.resident_bytes, retained.resident_bytes,
            "request {request}: reuse does not grow the retained charge"
        );
        assert_eq!(snapshot.provider_reads(), 0, "a query reads no provider");
    }
}

// ------------------------------------------------- 2. single flight, cancel

/// Concurrent first asks of one file merge into **one** build: the cache's
/// single flight replaces the cold-key race the old memo documented (two
/// equal lowerings), and every asker receives the same allocation.
///
/// The four asks are then counted in two families, each pinned exactly: the
/// query counters hold one `ItemTree`/`DefMap` execution and one hit for each
/// other asker, and the cache's own columns hold the one build plus exactly one
/// of resident hit and joined flight per other asker. A joined asker appears in
/// both families — a query hit (it did not recompute) and a cache join (it
/// waited) — so the families are not summed; is exactly that
/// conflation.
#[test]
fn concurrent_first_asks_build_one_summary() {
    let (_io, host) = published_host();
    let snapshot = host.snapshot();
    let main = snapshot
        .file_id(&uri(MAIN))
        .expect("main is interned by the load");
    // Parse once, through the shared cache, so the race is over the lowering.
    let parsed = snapshot.parse_id(main).expect("main parses");

    let threads = 4usize;
    let barrier = Arc::new(std::sync::Barrier::new(threads));
    let mut handles = Vec::new();
    for _ in 0..threads {
        let snapshot = snapshot.clone();
        let parsed = parsed.clone();
        let barrier = barrier.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let lowered: Arc<LoweredFile> = snapshot.lowering_of(&parsed);
            lowered
        }));
    }
    let values: Vec<Arc<LoweredFile>> = handles
        .into_iter()
        .map(|handle| handle.join().expect("no thread panics"))
        .collect();
    for value in &values[1..] {
        assert!(
            Arc::ptr_eq(&values[0], value),
            "every asker receives the same lowering"
        );
    }
    assert_eq!(
        stat(&snapshot, QueryKind::ItemTree).executions,
        1,
        "one build for four racing askers"
    );
    let stats = snapshot.semantic_cache().stats();
    assert_eq!(stats.lowering_builds, 1, "the flight built once");

    // Two families count these four asks, and each family is pinned on its own
    // terms. The query counters record the *outcome*: the one ask that ran the
    // builder is an execution and every other asker was served without
    // re-running it, so it is a hit — whether the entry was already resident or
    // the asker joined the one flight.
    assert_eq!(
        stat(&snapshot, QueryKind::ItemTree),
        QueryStat::new(1, threads - 1),
        "one execution for the builder and one hit for each of the other three \
         askers, resident or joined"
    );
    assert_eq!(
        stat(&snapshot, QueryKind::DefMap),
        stat(&snapshot, QueryKind::ItemTree),
        "the DefMap is lowered with the ItemTree it came from"
    );

    // The cache's own columns partition the same asks: the builder plus, for
    // every other asker, exactly one of resident hit and joined flight. The
    // pre- assertion summed a query hit with a cache column
    // (`ItemTree.hits + lowering_joined`), which counts a joined asker once in
    // each family and so reads 6 for four askers; the two families classify that
    // one ask differently and must not be added.
    assert_eq!(
        stats.lowering_hits + stats.lowering_joined,
        threads - 1,
        "every other asker was a resident hit or a joined flight, never both"
    );
    assert!(
        stats.lowering_joined < threads,
        "the builder is not one of the joiners ({} joined of {threads} askers)",
        stats.lowering_joined
    );
    assert_eq!(
        stats.lowering_builds + stats.lowering_hits + stats.lowering_joined + stats.private_builds,
        threads,
        "every ask is exactly one cache disposition, counted once"
    );
}

/// A request that is already cancelled does not join or seed the shared build:
/// it computes the value privately (the answer is still correct), the cache
/// stays empty, and the next uncancelled request builds once and is resident.
#[test]
fn an_already_cancelled_request_seeds_nothing() {
    let (_io, host) = published_host();
    let token = CancelToken::new();
    token.cancel();

    // The parse is taken from a snapshot that is not cancelled — a request that
    // is stopped after its parse is exactly the shape the checkpoint contract
    // describes — and the *lowering* runs under the cancelled one.
    let parsed = host
        .snapshot()
        .file_id(&uri(MAIN))
        .and_then(|main| host.snapshot().parse_id(main))
        .expect("main parses before the cancellation");
    assert!(
        host.snapshot().semantic_cache().is_empty(),
        "parsing alone lowers nothing"
    );

    let cancelled = host.snapshot().with_cancellation(token);
    assert!(cancelled.cancelled(), "the snapshot is stamped cancelled");
    let value = cancelled.lowering_of(&parsed);
    assert!(
        !value.tree().items.is_empty(),
        "the value is a real lowering"
    );
    assert!(
        cancelled.semantic_cache().is_empty(),
        "a cancelled request seeds no entry"
    );
    assert_eq!(cancelled.semantic_cache().stats().private_builds, 1);

    let snapshot = host.snapshot();
    let parsed = snapshot
        .file_id(&uri(MAIN))
        .and_then(|main| snapshot.parse_id(main))
        .expect("main parses");
    let lowered = snapshot.lowering_of(&parsed);
    assert_eq!(
        lowered, value,
        "the private value equals the shared one; it is simply not the same \
         allocation, because the cancelled request did not publish it"
    );
    assert!(
        !Arc::ptr_eq(&lowered, &value),
        "a private build is never handed out to another request"
    );
    assert_eq!(
        snapshot.semantic_cache().stats().lowering_builds,
        1,
        "the shared build happened once, for the uncancelled request"
    );
    assert_eq!(snapshot.semantic_cache().len(), 1);
}

/// A cancelled request's private build is an **execution**, never a hit: the
/// counters keep `executions + hits == asks` for the path that builds outside
/// the cache, for both halves of the summary.
///
/// Before this was fixed, one `lowering_of` ask on a cancelled snapshot reported
/// `ItemTree {1 execution, 1 hit}` (the builder's execution plus a hit the
/// boundary added because the disposition was not `Built`), and one private
/// `semantic_summary_of` ask reported `SemanticSummary {0 executions, 1 hit}` —
/// a hotspot report would have counted a cancelled request as a saving.
#[test]
fn a_cancelled_private_build_is_counted_as_an_execution() {
    let (_io, host) = published_host();
    let parsed = host
        .snapshot()
        .file_id(&uri(MAIN))
        .and_then(|main| host.snapshot().parse_id(main))
        .expect("main parses before the cancellation");
    let token = CancelToken::new();
    token.cancel();

    // The lowering half: one ask, one execution of each kind, no hit.
    let cancelled = host.snapshot().with_cancellation(token.clone());
    let _ = cancelled.lowering_of(&parsed);
    assert_eq!(
        stat(&cancelled, QueryKind::ItemTree),
        QueryStat::new(1, 0),
        "a private lowering is an execution, not a hit"
    );
    assert_eq!(stat(&cancelled, QueryKind::DefMap), QueryStat::new(1, 0));
    assert!(cancelled.semantic_cache().is_empty());

    // The binder half: one ask, one `SemanticSummary` execution, no hit.
    let cancelled = host.snapshot().with_cancellation(token);
    let lookup = cancelled.semantic_summary_of(&parsed, |_| empty_bundle());
    assert_eq!(lookup.source, ProvidedFrom::Private);
    assert_eq!(
        stat(&cancelled, QueryKind::SemanticSummary),
        QueryStat::new(1, 0)
    );
    assert_eq!(stat(&cancelled, QueryKind::ItemTree), QueryStat::new(1, 0));
    assert_eq!(stat(&cancelled, QueryKind::DefMap), QueryStat::new(1, 0));
    for kind in [
        QueryKind::ItemTree,
        QueryKind::DefMap,
        QueryKind::SemanticSummary,
    ] {
        let observed = stat(&cancelled, kind);
        assert_eq!(
            observed.executions + observed.hits,
            1,
            "{}: one ask is one recorded outcome, whatever the disposition",
            kind.name()
        );
    }
    assert!(
        cancelled.semantic_cache().is_empty(),
        "and nothing was seeded"
    );
}

// ------------------------------------------------ 3. public surface vs body

/// A **body** edit rebuilds exactly the edited file's summary. The dependency
/// file keeps the very allocation it already had, the answers do not move, and
/// the counters say which file was rebuilt.
#[test]
fn a_body_edit_rebuilds_only_the_edited_file() {
    let (io, mut host) = published_host();
    io.set_text(MAIN, MAIN_TEXT_BODY_EDIT);
    // A full replacement through the state owner is the same edit the client's
    // `didChange` makes: one new text generation for `main`, nothing for `lib`.
    host.open_document(Document::from_path(
        uri(MAIN),
        Path::new(MAIN),
        1,
        MAIN_TEXT,
    ));
    host.change(
        &uri(MAIN),
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: MAIN_TEXT_BODY_EDIT.to_string(),
        }],
    )
    .expect("the body edit applies");

    let lib_before = host
        .snapshot()
        .file_id(&uri(LIB))
        .and_then(|lib| host.snapshot().parse_id(lib))
        .map(|parsed| host.snapshot().lowering_of(&parsed))
        .expect("lib lowers");

    let snapshot = host.snapshot();
    let after = answers(&snapshot, MAIN, LIB);
    assert!(after.definition.is_some(), "the use site still resolves");
    assert_eq!(
        stat(&snapshot, QueryKind::ItemTree).executions,
        1,
        "only the edited file was lowered again"
    );
    assert!(
        stat(&snapshot, QueryKind::ItemTree).hits >= 1,
        "the dependency was a hit"
    );

    // Pointer identity, not equal values: `lib`'s lowering is the allocation the
    // host already held, which is what "the surface of an unrelated file is not
    // invalidated by a body edit" means observably.
    let lib_after = snapshot
        .file_id(&uri(LIB))
        .and_then(|lib| snapshot.parse_id(lib))
        .map(|parsed| snapshot.lowering_of(&parsed))
        .expect("lib still lowers");
    assert!(
        Arc::ptr_eq(&lib_before, &lib_after),
        "lib's summary is the same allocation after main's body edit"
    );
}

/// A body edit that **can** change a public type propagates across a new
/// snapshot: `make` has no return annotation, so `made`'s type is the body's,
/// and the answer moves from `number` to `string` instead of being served from
/// the generation the old text produced.
#[test]
fn a_body_that_changes_a_public_type_propagates() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, MAIN_TEXT)
        .add_file(LIB, LIB_TEXT_BODY_TYPED_NUMBER);
    let mut host = host_with(single_root_project("semantic-reuse-body-type"), io);
    host.load_reachable(&[PathBuf::from(MAIN)]);
    host.open_document(Document::from_path(
        uri(LIB),
        Path::new(LIB),
        1,
        LIB_TEXT_BODY_TYPED_NUMBER,
    ));

    let made_type = |snapshot: &AnalysisSnapshot, text: &str| {
        let lib = snapshot
            .file_id(&uri(LIB))
            .expect("lib is interned by the load");
        let at = offset_of(text, "made", 0);
        expr_type_in_file(
            snapshot,
            lib,
            TextPosition::new(u32::try_from(at).expect("offset fits")),
        )
        .map(|ty| ty.display)
    };

    let before_snapshot = host.snapshot();
    let before_parsed = before_snapshot
        .file_id(&uri(LIB))
        .and_then(|lib| before_snapshot.parse_id(lib))
        .expect("lib parses");
    let before_lowered = before_snapshot.lowering_of(&before_parsed);
    assert_eq!(
        made_type(&before_snapshot, LIB_TEXT_BODY_TYPED_NUMBER).as_deref(),
        Some("number"),
        "the exported binding's type comes from the body"
    );

    host.change(
        &uri(LIB),
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: LIB_TEXT_BODY_TYPED_STRING.to_string(),
        }],
    )
    .expect("the body edit applies");

    let after_snapshot = host.snapshot();
    let after_parsed = after_snapshot
        .file_id(&uri(LIB))
        .and_then(|lib| after_snapshot.parse_id(lib))
        .expect("lib parses again");
    let after_lowered = after_snapshot.lowering_of(&after_parsed);
    assert!(
        !Arc::ptr_eq(&before_lowered, &after_lowered),
        "the edited generation is a different summary"
    );
    assert_eq!(
        made_type(&after_snapshot, LIB_TEXT_BODY_TYPED_STRING).as_deref(),
        Some("string"),
        "the new body's public type propagated to a **new snapshot**"
    );
}

// ------------------------------------------------------- 4. invalidation

/// A moved parse configuration is a different key: the file is lowered again
/// under the new identity instead of being served from the old entry, and the
/// answer that depends on it stays correct.
#[test]
fn a_moved_parse_config_rebuilds_instead_of_reusing() {
    let (_io, mut host) = published_host();
    let first = host.snapshot();
    let _ = answers(&first, MAIN, LIB);
    assert_eq!(stat(&first, QueryKind::ItemTree).executions, 2);
    assert_eq!(first.semantic_cache().len(), 2, "main and lib are resident");
    let main_body_before = body_map_for(&first, MAIN);
    assert!(
        stat(&first, QueryKind::Body).executions >= 1,
        "the check built main's body map"
    );

    // Rebind `main` to a second root with a different language mode, which moves
    // its `ParseConfig` without moving its text.
    let mut project = (*host.project()).clone();
    project.modules.push(ModuleModel {
        name: "legacy".to_string(),
        root: PathBuf::from(ROOT).join("legacy"),
        source_root: PathBuf::from(LEGACY),
        language: LanguageKind::JavaScript,
        dependencies: BTreeMap::new(),
        oh_modules_roots: Vec::new(),
        sdk: None,
    });
    host.set_project(Arc::new(project))
        .expect("the project generation publishes");
    let root = host
        .snapshot()
        .source_root_for_path(Path::new(LEGACY))
        .expect("the new root is planned");
    host.set_file_source_root(&uri(MAIN), root);
    host.set_source_root_config(root, SourceRootConfig::default());

    let second = host.snapshot();
    let _ = answers(&second, MAIN, LIB);
    assert!(
        stat(&second, QueryKind::ItemTree).executions >= 1,
        "the moved config is a new key: the file is lowered again"
    );
    let main_body_after = body_map_for(&second, MAIN);
    assert!(
        !Arc::ptr_eq(&main_body_before, &main_body_after),
        "the body map follows the same key: a moved config is a new generation"
    );
    assert!(
        stat(&second, QueryKind::Body).executions >= 1,
        "and the moved key re-lowers the body map"
    );
    assert_eq!(
        answers(&second, MAIN, LIB),
        answers(&first, MAIN, LIB),
        "the config move changed no answer"
    );
}

/// Re-parsing never serves the old generation's positions: the new summary's
/// ranges belong to the new text, and the two summaries are different
/// allocations.
#[test]
fn a_reparse_never_serves_the_previous_generation() {
    let (_io, mut host) = published_host();
    host.open_document(Document::from_path(uri(LIB), Path::new(LIB), 1, LIB_TEXT));
    let before_snapshot = host.snapshot();
    let before_parsed = before_snapshot
        .file_id(&uri(LIB))
        .and_then(|lib| before_snapshot.parse_id(lib))
        .expect("lib parses");
    let before_lowered = before_snapshot.lowering_of(&before_parsed);
    let before_range = before_lowered.tree().items[0].signature_range();

    // A longer comment shifts every declaration after it: the same logical
    // declaration now lives at a different offset.
    let shifted = format!("// a longer prologue that shifts every range\n{LIB_TEXT}");
    host.change(
        &uri(LIB),
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: shifted.clone(),
        }],
    )
    .expect("the prologue edit applies");

    let after_snapshot = host.snapshot();
    let after_parsed = after_snapshot
        .file_id(&uri(LIB))
        .and_then(|lib| after_snapshot.parse_id(lib))
        .expect("lib parses again");
    assert!(
        !Arc::ptr_eq(&before_parsed.output, &after_parsed.output),
        "an edit is a new parse generation"
    );
    let after_lowered = after_snapshot.lowering_of(&after_parsed);
    assert!(
        !Arc::ptr_eq(&before_lowered, &after_lowered),
        "and a new summary: the old one is never served for the new text"
    );
    let after_range = after_lowered.tree().items[0].signature_range();
    assert_eq!(
        u32::from(after_range.start()),
        u32::from(before_range.start()) + shifted.len() as u32 - LIB_TEXT.len() as u32,
        "the new summary's range is the new text's range"
    );
}

// ------------------------------------------------------------- 5. budgets

/// The answers are the same whatever the budget does: cache off, a tiny budget
/// that can hold one entry, and the default. Only the counters move.
#[test]
fn every_budget_answers_identically() {
    let mut reference: Option<Answers> = None;
    let mut executions = Vec::new();
    for budget in [0usize, 64 * 1024, 256 * 1024 * 1024] {
        let (_io, host) = published_host();
        let host = host.with_semantic_cache_budget(budget);
        let snapshot = host.snapshot();
        let answers = answers(&snapshot, MAIN, LIB);
        match &reference {
            None => reference = Some(answers),
            Some(first) => assert_eq!(&answers, first, "budget {budget} moved an answer"),
        }
        executions.push((
            budget,
            stat(&snapshot, QueryKind::ItemTree),
            stat(&snapshot, QueryKind::SemanticSummary),
            stat(&snapshot, QueryKind::ModuleGraphLoad),
            snapshot.semantic_cache().stats(),
        ));
        assert_eq!(snapshot.provider_reads(), 0);
    }
    let (_, off_lowering, off_semantic, off_module, off_stats) = executions[0];
    assert_eq!(
        off_lowering,
        QueryStat::new(5, 0),
        "a zero budget retains no lowering; the outer module cache still \
         prevents repeated builds for the same captured snapshot"
    );
    assert_eq!(
        off_semantic,
        QueryStat::new(4, 0),
        "and binds each distinct module load with no retained semantic entry"
    );
    assert_eq!(
        off_module,
        QueryStat::new(2, 24),
        "the separately budgeted module cache still builds each module once \
         and answers every later load, including the loader's two entries"
    );
    assert_eq!(off_stats.entries, 0);
    assert_eq!(off_stats.resident_bytes, 0);
    assert_eq!(off_stats.lowering_hits, 0);
    assert_eq!(off_stats.lowering_builds, 5);
    assert_eq!(off_stats.binder_hits, 0);
    assert_eq!(off_stats.binder_builds, 4);

    let (_, on_lowering, on_semantic, on_module, on_stats) = executions[1];
    assert_eq!(
        on_lowering,
        QueryStat::new(2, 3),
        "a budget that holds both files lowers each once"
    );
    assert_eq!(on_semantic, QueryStat::new(2, 2));
    assert_eq!(on_module, off_module, "the budgets are independent");
    assert_eq!(on_stats.entries, 2);
    assert!(on_stats.resident_bytes > 0);
    assert_eq!(on_stats.lowering_builds, 2);
    assert_eq!(on_stats.lowering_hits, 3);
    assert_eq!(on_stats.binder_builds, 2);
    assert_eq!(on_stats.binder_hits, 2);

    assert_eq!(executions[2].1, on_lowering, "the default budget too");
    assert_eq!(executions[2].2, on_semantic);
    assert_eq!(executions[2].3, on_module);
    assert_eq!(executions[2].4.lowering_hits, on_stats.lowering_hits);
    assert_eq!(executions[2].4.binder_hits, on_stats.binder_hits);
    assert_eq!(
        on_lowering.hits + on_lowering.executions,
        off_lowering.hits + off_lowering.executions,
        "the same asks happened, split into executions and hits differently"
    );
}

/// The cache reports what it retains: entries, acknowledged bytes, budget,
/// pinned parses and strong references — the retained-reference statistics the
/// acceptance criterion asks for.
#[test]
fn the_cache_reports_its_retention() {
    let (_io, host) = published_host();
    let snapshot = host.snapshot();
    let _ = answers(&snapshot, MAIN, LIB);

    let stats = snapshot.semantic_cache().stats();
    assert_eq!(stats.entries, 2, "main and lib, one generation each");
    assert!(stats.resident_bytes > 0, "an entry costs bytes");
    assert!(stats.pinned_parse_bytes > 0, "each entry pins its parse");
    assert_eq!(stats.budget_bytes, 256 * 1024 * 1024);
    assert_eq!(stats.evictions, 0, "the default budget holds both");
    assert!(
        snapshot.semantic_cache().reference_count() >= 2,
        "the cache holds a strong handle per entry"
    );
    assert_eq!(
        snapshot
            .semantic_cache()
            .cache_external_pinned_parse_bytes(snapshot.parse_cache()),
        0,
        "the parse cache still holds both generations"
    );
}

// ------------------------------------------------ 6. body-map reuse

/// The file's shared body map, or a panic naming the path: the fixture
/// publishes every path this scan asks for.
fn body_map_for(snapshot: &AnalysisSnapshot, path: &str) -> Arc<BodyMap> {
    let file = snapshot
        .file_id(&uri(path))
        .unwrap_or_else(|| panic!("{path} is a published input"));
    let parsed = snapshot
        .parse_id(file)
        .unwrap_or_else(|| panic!("{path} parses"));
    snapshot.body_map_of(&parsed)
}

/// The answers a body edit must preserve (diagnostics) or change (the exported
/// binding's inferred type). Equal observations mean the incremental sequence
/// and the cold rebuild agree.
#[derive(Debug, PartialEq, Eq)]
struct Observed {
    main_diagnostics: Vec<Diagnostic>,
    lib_diagnostics: Vec<Diagnostic>,
    made_type: Option<String>,
}

fn observe(snapshot: &AnalysisSnapshot, lib_text: &str) -> Observed {
    let diagnostics = |path: &str| {
        let file = snapshot
            .file_id(&uri(path))
            .unwrap_or_else(|| panic!("{path} is a published input"));
        check_diagnostics(snapshot, file, CheckProfile::Full)
    };
    let lib = snapshot
        .file_id(&uri(LIB))
        .expect("lib is a published input");
    let at = offset_of(lib_text, "made", 0);
    let made_type = expr_type_in_file(
        snapshot,
        lib,
        TextPosition::new(u32::try_from(at).expect("offset fits")),
    )
    .map(|ty| ty.display);
    Observed {
        main_diagnostics: diagnostics(MAIN),
        lib_diagnostics: diagnostics(LIB),
        made_type,
    }
}

/// A fresh host over `texts`: the cold rebuild the incremental answers are
/// compared against. `budget` overrides the semantic cache budget when the
/// caller is measuring the budget-independence of answers.
fn host_over(texts: &[(&str, &str)], budget: Option<usize>) -> AnalysisHost {
    let io = Arc::new(MemLoaderIo::new());
    for (path, text) in texts {
        io.add_file(path, *text);
    }
    let mut host = host_with(single_root_project("semantic-reuse-oracle"), io);
    if let Some(budget) = budget {
        host = host.with_semantic_cache_budget(budget);
    }
    let paths: Vec<PathBuf> = texts.iter().map(|(path, _)| PathBuf::from(path)).collect();
    let report = host.load_reachable(&paths);
    assert!(report.failures.is_empty(), "the fixture loads");
    host
}

/// A body-only edit in one file rebuilds **one** body map and leaves the other
/// file's map the allocation it already was. The counters are the evidence:
/// the first check builds two, a repeat snapshot builds none, and an edit
/// builds exactly one.
#[test]
fn body_maps_are_shared_across_snapshots_and_only_the_edited_file_rebuilds() {
    let (_io, mut host) = published_host();

    let first = host.snapshot();
    let main_first = body_map_for(&first, MAIN);
    let lib_first = body_map_for(&first, LIB);
    assert_eq!(
        stat(&first, QueryKind::Body),
        QueryStat::new(2, 0),
        "the first ask lowers both files' bodies"
    );
    let main_again = body_map_for(&first, MAIN);
    assert!(
        Arc::ptr_eq(&main_first, &main_again),
        "a second consumer in the same snapshot receives the one map"
    );
    assert_eq!(
        stat(&first, QueryKind::Body),
        QueryStat::new(2, 1),
        "the second consumer is a hit, not a second lowering"
    );

    let second = host.snapshot();
    let main_second = body_map_for(&second, MAIN);
    let lib_second = body_map_for(&second, LIB);
    assert!(
        Arc::ptr_eq(&main_first, &main_second),
        "a new snapshot over unchanged inputs shares main's body map"
    );
    assert!(Arc::ptr_eq(&lib_first, &lib_second), "and lib's body map");
    assert_eq!(
        stat(&second, QueryKind::Body),
        QueryStat::new(0, 2),
        "two hits, no rebuild"
    );
    // The cache's counters are host-cumulative: the first snapshot built two,
    // the repeat added none.
    assert_eq!(second.semantic_cache().stats().body_builds, 2);
    assert_eq!(
        second.semantic_cache().stats().body_hits,
        3,
        "the repeat's two hits plus the same-snapshot second consumer"
    );

    // A body edit in lib, through an open overlay, then a new snapshot.
    host.open_document(Document::from_path(uri(LIB), Path::new(LIB), 1, LIB_TEXT));
    let opened = host.snapshot();
    let main_opened = body_map_for(&opened, MAIN);
    assert!(
        Arc::ptr_eq(&main_first, &main_opened),
        "opening lib does not invalidate main's bodies"
    );
    host.change(
        &uri(LIB),
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: LIB_TEXT_BODY_TYPED_NUMBER.to_string(),
        }],
    )
    .expect("the body edit applies");

    let edited = host.snapshot();
    let main_edited = body_map_for(&edited, MAIN);
    let lib_edited = body_map_for(&edited, LIB);
    assert!(
        Arc::ptr_eq(&main_opened, &main_edited),
        "an unrelated file's body map is the same allocation after the edit"
    );
    assert!(
        !Arc::ptr_eq(&lib_second, &lib_edited),
        "the edited file's body map is a different generation"
    );
    assert_eq!(
        stat(&edited, QueryKind::Body),
        QueryStat::new(1, 1),
        "one body map rebuilt, the unrelated one hit"
    );
    // Cumulative again: 2 + the edited file's one build; the open and the edit
    // each hit main's map (plus the repeat's two hits).
    assert_eq!(edited.semantic_cache().stats().body_builds, 3);
    assert_eq!(edited.semantic_cache().stats().body_hits, 5);
}

/// A fixture whose exported binding `made` and exported function `answer` read
/// each other's bodies: a body edit can change what a downstream file sees.
const ORACLE_MAIN: &str = "import { helper, made } from './lib';\n\
export function run(): number {\n  return helper();\n}\n\
export const answer: number = made;\n";
const ORACLE_LIB: &str = "export function helper(): number {\n  return 1;\n}\n\
export function make() {\n  return 1;\n}\n\
export const made = make();\n\
export function outer(): number {\n  function inner(): number {\n    return 1;\n  }\n  return inner();\n}\n\
export class First {\n  get(): number {\n    return 1;\n  }\n}\n\
export class Second {\n  get(): number {\n    return 2;\n  }\n}\n";

/// One edit shape of the sequence: the path it touches, the text it replaces
/// (a unique marker), and its replacement.
struct Edit {
    path: &'static str,
    from: &'static str,
    to: &'static str,
}

/// Every invalidation shape the issue names, in one deterministic order:
/// comment/whitespace/prefix insertion, a local body, an outward-derived return
/// type, an exported initializer, and a signature change.
const BODY_EDIT_SEQUENCE: &[Edit] = &[
    Edit {
        path: MAIN,
        from: "import { helper, made } from './lib';",
        to: "// a prologue comment that shifts every range\n\
             import { helper, made } from './lib';",
    },
    Edit {
        path: LIB,
        from: "export function helper(): number {",
        to: "  \nexport function helper(): number {",
    },
    Edit {
        path: LIB,
        from: "return 1;",
        to: "return 2;",
    },
    Edit {
        path: LIB,
        from: "return 1;",
        to: "return 'one';",
    },
    Edit {
        path: LIB,
        from: "export const made = make();",
        to: "export const made = 'one';",
    },
    Edit {
        path: LIB,
        from: "export function helper(): number",
        to: "export function helper(): string",
    },
    Edit {
        path: LIB,
        from: "    return 1;\n  }\n  return inner();",
        to: "    return 2;\n  }\n  return inner();",
    },
    Edit {
        path: LIB,
        from: "export class First {\n  get(): number {\n    return 1;",
        to: "export class First {\n  get(): number {\n    return 3;",
    },
    Edit {
        path: LIB,
        from: "export function helper(): string",
        to: "export function helperRenamed(): string",
    },
    Edit {
        path: MAIN,
        from: "import { helper, made } from './lib';",
        to: "import { made } from './lib';",
    },
    Edit {
        path: LIB,
        from: "  return inner();\n}\n",
        to: "  return inner();\n",
    },
];

fn apply_edit(text: &str, edit: &Edit) -> String {
    assert!(
        text.contains(edit.from),
        "the edit marker {:?} is present in {}",
        edit.from,
        edit.path
    );
    text.replacen(edit.from, edit.to, 1)
}

/// The incremental sequence and a cold rebuild answer identically after **every**
/// edit shape, including the one that changes an outward type. This is the
/// oracle the issue asks for: the cache may change how much work happens, never
/// what the answer is.
#[test]
fn an_incremental_body_sequence_equals_a_cold_rebuild_at_every_step() {
    let mut host = host_over(&[(MAIN, ORACLE_MAIN), (LIB, ORACLE_LIB)], None);
    let mut texts = BTreeMap::from([
        (MAIN, ORACLE_MAIN.to_string()),
        (LIB, ORACLE_LIB.to_string()),
    ]);
    // Open both overlays once, so the sequence's edits are `didChange` updates
    // rather than an open (which would add an unrelated generation).
    host.open_document(Document::from_path(
        uri(MAIN),
        Path::new(MAIN),
        1,
        ORACLE_MAIN,
    ));
    host.open_document(Document::from_path(uri(LIB), Path::new(LIB), 1, ORACLE_LIB));

    let mut warm_observations = vec![observe(&host.snapshot(), ORACLE_LIB)];
    for (revision, edit) in BODY_EDIT_SEQUENCE.iter().enumerate() {
        let current = &texts[edit.path];
        let next = apply_edit(current, edit);
        host.change(
            &uri(edit.path),
            i32::try_from(revision + 2).expect("revision fits"),
            &[lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: next.clone(),
            }],
        )
        .expect("the edit applies to the open overlay");
        texts.insert(edit.path, next);

        let snapshot = host.snapshot();
        let incremental = observe(&snapshot, &texts[LIB]);
        let cold = host_over(&[(MAIN, &texts[MAIN]), (LIB, &texts[LIB])], None);
        let cold_observation = observe(&cold.snapshot(), &texts[LIB]);
        assert_eq!(
            incremental,
            cold_observation,
            "step {} ({}): the incremental answer equals a cold rebuild",
            revision + 1,
            edit.path
        );
        warm_observations.push(incremental);
    }

    assert_eq!(
        warm_observations[0].made_type.as_deref(),
        Some("number"),
        "the exported binding starts as number"
    );
    let final_observation = warm_observations.last().expect("the sequence ran");
    assert_eq!(
        final_observation.made_type.as_deref(),
        Some("'one'"),
        "the edited exported initializer propagates to the derived binding: a const \
         initializer keeps its literal type, exactly as a cold rebuild reads it"
    );
    assert_ne!(
        final_observation.made_type, warm_observations[0].made_type,
        "the sequence observably changed what a downstream body derives, and every \
         step above still equaled its cold rebuild"
    );

    // The same sequence from scratch produces the same observations: the result
    // is a function of the input sequence, not of scheduling or cache state.
    let mut rerun = host_over(&[(MAIN, ORACLE_MAIN), (LIB, ORACLE_LIB)], None);
    rerun.open_document(Document::from_path(
        uri(MAIN),
        Path::new(MAIN),
        1,
        ORACLE_MAIN,
    ));
    rerun.open_document(Document::from_path(uri(LIB), Path::new(LIB), 1, ORACLE_LIB));
    let mut rerun_texts = BTreeMap::from([
        (MAIN, ORACLE_MAIN.to_string()),
        (LIB, ORACLE_LIB.to_string()),
    ]);
    let mut rerun_observations = vec![observe(&rerun.snapshot(), ORACLE_LIB)];
    for (revision, edit) in BODY_EDIT_SEQUENCE.iter().enumerate() {
        let next = apply_edit(&rerun_texts[edit.path], edit);
        rerun
            .change(
                &uri(edit.path),
                i32::try_from(revision + 2).expect("revision fits"),
                &[lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: next.clone(),
                }],
            )
            .expect("the rerun edit applies");
        rerun_texts.insert(edit.path, next);
        rerun_observations.push(observe(&rerun.snapshot(), &rerun_texts[LIB]));
    }
    assert_eq!(
        warm_observations, rerun_observations,
        "the same input sequence produces the same observations"
    );
}

/// The body stage's answers never depend on the semantic cache's budget: cache
/// off (zero), a budget smaller than one entry (everything is evicted), and the
/// default budget all produce the incremental sequence's answers.
#[test]
fn body_answers_never_depend_on_the_cache_budget() {
    let mut budgets = vec![0usize, 1, 256 * 1024 * 1024];
    let mut observations = Vec::new();
    for budget in budgets.drain(..) {
        let mut host = host_over(&[(MAIN, ORACLE_MAIN), (LIB, ORACLE_LIB)], Some(budget));
        host.open_document(Document::from_path(
            uri(MAIN),
            Path::new(MAIN),
            1,
            ORACLE_MAIN,
        ));
        host.open_document(Document::from_path(uri(LIB), Path::new(LIB), 1, ORACLE_LIB));
        let mut texts = BTreeMap::from([
            (MAIN, ORACLE_MAIN.to_string()),
            (LIB, ORACLE_LIB.to_string()),
        ]);
        let mut seen = Vec::new();
        for (revision, edit) in BODY_EDIT_SEQUENCE.iter().enumerate() {
            let next = apply_edit(&texts[edit.path], edit);
            host.change(
                &uri(edit.path),
                i32::try_from(revision + 2).expect("revision fits"),
                &[lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: next.clone(),
                }],
            )
            .expect("the edit applies");
            texts.insert(edit.path, next);
            let snapshot = host.snapshot();
            assert_eq!(
                snapshot.semantic_cache().stats().budget_bytes,
                budget,
                "the fixture really runs under the requested budget"
            );
            seen.push(observe(&snapshot, &texts[LIB]));
        }
        let stats = host.snapshot().semantic_cache().stats();
        if budget <= 1 {
            assert_eq!(
                stats.body_bytes, 0,
                "a budget smaller than one entry retains no body bytes"
            );
            assert_eq!(stats.diagnostics_bytes, 0, "nor type-stage bytes");
            assert_eq!(
                stats.type_diagnostics_hits, 0,
                "every type stage is evicted before it can answer again"
            );
            assert!(
                stats.body_builds >= BODY_EDIT_SEQUENCE.len(),
                "the zero/evicting budget still built every generation it was asked for"
            );
        } else {
            assert!(
                stats.body_bytes > 0,
                "the default budget retains the resident body maps"
            );
            assert!(
                stats.diagnostics_bytes > 0,
                "the default budget retains the resident type-stage diagnostics"
            );
            assert!(
                stats.type_diagnostics_hits > 0,
                "the repeated checks hit the type-stage cache"
            );
        }
        observations.push(seen);
    }
    assert!(
        observations.windows(2).all(|pair| pair[0] == pair[1]),
        "zero, evicting and default budgets answer identically: {observations:#?}"
    );
    assert_eq!(
        observations[0]
            .last()
            .and_then(|observation| observation.made_type.as_deref()),
        Some("'one'"),
        "the sequence's last step still propagates the exported type under a zero budget"
    );
}

/// A request that is already cancelled builds its body map outside the cache:
/// the answer is the shared one, the cache is not seeded, and the next live
/// request is the one that builds and publishes.
#[test]
fn a_cancelled_body_ask_builds_privately_and_seeds_nothing() {
    let (_io, host) = published_host();
    let token = CancelToken::new();
    token.cancel();
    let parsed = host
        .snapshot()
        .file_id(&uri(MAIN))
        .and_then(|main| host.snapshot().parse_id(main))
        .expect("main parses before the cancellation");
    assert!(
        host.snapshot().semantic_cache().is_empty(),
        "parsing alone lowers and lowers no bodies"
    );

    let cancelled = host.snapshot().with_cancellation(token);
    let private = cancelled.body_map_of(&parsed);
    assert!(
        private.def_count() > 0,
        "the private body map is a real lowering"
    );
    assert!(
        cancelled.semantic_cache().is_empty(),
        "a cancelled ask seeds no entry"
    );
    assert_eq!(
        cancelled.semantic_cache().stats().body_builds,
        0,
        "the private build is not a cache build"
    );
    assert_eq!(
        cancelled.semantic_cache().stats().private_builds,
        2,
        "one private lowering and one private body map"
    );
    assert_eq!(
        stat(&cancelled, QueryKind::Body),
        QueryStat::new(1, 0),
        "the private build is one execution, never a hit"
    );

    let live = host.snapshot();
    let live_parsed = live
        .file_id(&uri(MAIN))
        .and_then(|main| live.parse_id(main))
        .expect("main parses");
    let shared = live.body_map_of(&live_parsed);
    assert_eq!(
        shared, private,
        "the private value equals the shared one; it is simply not the same allocation"
    );
    assert!(
        !Arc::ptr_eq(&shared, &private),
        "a private build is never handed out to another request"
    );
    assert_eq!(live.semantic_cache().stats().body_builds, 1);
    assert_eq!(live.semantic_cache().len(), 1);
}

// --------------------------------------- 7. type-stage reuse

const LOCAL_MAIN: &str =
    "export function work(x: number): number {\n  const n: number = x;\n  return n;\n}\n";
const LOCAL_MAIN_EDIT: &str =
    "export function work(x: number): number {\n  const n: number = x + 1;\n  return n;\n}\n";
const LOCAL_LIB: &str = "export function other(): number {\n  return 2;\n}\n";

fn diagnostics_of(snapshot: &AnalysisSnapshot, path: &str) -> Vec<Diagnostic> {
    let file = snapshot
        .file_id(&uri(path))
        .unwrap_or_else(|| panic!("{path} is a published input"));
    check_diagnostics(snapshot, file, CheckProfile::Full)
}

/// A type stage that asked neither an imported namespace nor the project
/// augmentation fact is a function of the parse alone. The cache answers it
/// across snapshots, so a body edit in one file leaves the other file's stage
/// (and every inference it subsumes) a hit; the edited file alone recomputes.
#[test]
fn a_local_type_stage_is_reused_and_only_the_edited_file_recomputes() {
    let mut host = host_over(&[(MAIN, LOCAL_MAIN), (LIB, LOCAL_LIB)], None);
    host.open_document(Document::from_path(
        uri(MAIN),
        Path::new(MAIN),
        1,
        LOCAL_MAIN,
    ));
    host.open_document(Document::from_path(uri(LIB), Path::new(LIB), 1, LOCAL_LIB));

    let first = host.snapshot();
    let main_before = diagnostics_of(&first, MAIN);
    let lib_before = diagnostics_of(&first, LIB);
    let first_stats = first.semantic_cache().stats();
    assert_eq!(
        first_stats.type_diagnostics_builds, 2,
        "the first check computes both files' type stages"
    );
    assert_eq!(first_stats.type_diagnostics_hits, 0);

    let repeat = host.snapshot();
    assert_eq!(diagnostics_of(&repeat, MAIN), main_before);
    assert_eq!(diagnostics_of(&repeat, LIB), lib_before);
    let repeat_stats = repeat.semantic_cache().stats();
    assert_eq!(
        repeat_stats.type_diagnostics_hits - first_stats.type_diagnostics_hits,
        2,
        "the repeat is two type-stage hits"
    );
    assert_eq!(
        repeat_stats.type_diagnostics_builds, first_stats.type_diagnostics_builds,
        "no type stage recomputed"
    );
    assert_eq!(
        stat(&repeat, QueryKind::Inference),
        QueryStat::ZERO,
        "a type-stage hit answers before any infer_def runs"
    );

    host.change(
        &uri(MAIN),
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: LOCAL_MAIN_EDIT.to_string(),
        }],
    )
    .expect("the body edit applies");
    let edited = host.snapshot();
    let main_after = diagnostics_of(&edited, MAIN);
    let lib_after = diagnostics_of(&edited, LIB);
    let edited_stats = edited.semantic_cache().stats();
    assert_eq!(
        edited_stats.type_diagnostics_builds - repeat_stats.type_diagnostics_builds,
        1,
        "only the edited file's type stage recomputes"
    );
    assert_eq!(
        edited_stats.type_diagnostics_hits - repeat_stats.type_diagnostics_hits,
        1,
        "the untouched file is a hit"
    );
    let inference = stat(&edited, QueryKind::Inference);
    assert!(
        inference.executions > 0 && inference.executions <= 3,
        "only the edited file's defs and module flow are inferred (3), measured {inference:?}"
    );
    assert_eq!(inference.hits, 0, "no Inference hit is fabricated");

    // The incremental answers equal a cold rebuild of the edited texts.
    let cold = host_over(&[(MAIN, LOCAL_MAIN_EDIT), (LIB, LOCAL_LIB)], None);
    let cold_snapshot = cold.snapshot();
    assert_eq!(diagnostics_of(&cold_snapshot, MAIN), main_after);
    assert_eq!(diagnostics_of(&cold_snapshot, LIB), lib_after);
    assert_eq!(
        lib_after, lib_before,
        "the untouched file's answer is unchanged"
    );
}

const QUALIFIED_MAIN: &str =
    "import * as ns from './lib';\nexport function f(): void {\n  const x: ns.Missing = null;\n}\n";
const QUALIFIED_DEP: &str = "export namespace ns {\n  export class Box {}\n}\n";

/// A stage that asks the imported-qualified-member resolver is **not**
/// cacheable: its answer depends on another file's declaration surface, which
/// this per-parse slot does not key. Every ask recomputes, the answer matches a
/// cold rebuild, and the cache reports the uncacheable decision instead of
/// pretending to be a hit.
#[test]
fn a_type_stage_that_reads_an_imported_namespace_is_not_cached() {
    let mut host = host_over(&[(MAIN, QUALIFIED_MAIN), (LIB, QUALIFIED_DEP)], None);
    host.load_reachable(&[PathBuf::from(MAIN)]);

    let first = host.snapshot();
    let first_main = first.file_id(&uri(MAIN)).expect("main is published");
    let first_diagnostics = check_diagnostics(&first, first_main, CheckProfile::Full);
    let first_stats = first.semantic_cache().stats();
    assert_eq!(
        first_stats.type_diagnostics_builds, 1,
        "the first ask computes the stage"
    );
    assert_eq!(
        first_stats.type_diagnostics_uncacheable, 1,
        "the imported-namespace question makes the answer uncacheable"
    );

    let second = host.snapshot();
    let second_main = second.file_id(&uri(MAIN)).expect("main is published");
    let second_diagnostics = check_diagnostics(&second, second_main, CheckProfile::Full);
    let second_stats = second.semantic_cache().stats();
    assert_eq!(
        second_stats.type_diagnostics_builds - first_stats.type_diagnostics_builds,
        1,
        "the second ask recomputes"
    );
    assert_eq!(
        second_stats.type_diagnostics_hits, first_stats.type_diagnostics_hits,
        "and it is not a hit"
    );
    assert_eq!(second_diagnostics, first_diagnostics);

    let cold = host_over(&[(MAIN, QUALIFIED_MAIN), (LIB, QUALIFIED_DEP)], None);
    let cold_snapshot = cold.snapshot();
    let cold_main = cold_snapshot
        .file_id(&uri(MAIN))
        .expect("main is published in the cold host");
    assert_eq!(
        check_diagnostics(&cold_snapshot, cold_main, CheckProfile::Full),
        first_diagnostics,
        "the uncacheable answer still equals a cold rebuild"
    );
}

const AUGMENTED_MAIN: &str = "export function f(n: number): number {\n  return n.length;\n}\n";

/// A stage that asks the project-wide augmentation fact is not cacheable
/// either: the fact can be extended by any project file, so this per-parse slot
/// cannot key it. The repeated check recomputes, reports the uncacheable
/// decision, and still equals a cold rebuild.
#[test]
fn a_type_stage_that_asks_project_augmentations_is_not_cached() {
    let mut host = host_over(&[(MAIN, AUGMENTED_MAIN)], None);
    host.open_document(Document::from_path(
        uri(MAIN),
        Path::new(MAIN),
        1,
        AUGMENTED_MAIN,
    ));
    let first = host.snapshot();
    let first_main = first.file_id(&uri(MAIN)).expect("main is published");
    let first_diagnostics = check_diagnostics(&first, first_main, CheckProfile::Full);
    let first_stats = first.semantic_cache().stats();
    assert_eq!(first_stats.type_diagnostics_builds, 1);
    assert_eq!(
        first_stats.type_diagnostics_uncacheable, 1,
        "the primitive-member absence asked the project augmentation fact"
    );
    let second = host.snapshot();
    let second_main = second.file_id(&uri(MAIN)).expect("main is published");
    let second_diagnostics = check_diagnostics(&second, second_main, CheckProfile::Full);
    let second_stats = second.semantic_cache().stats();
    assert_eq!(
        second_stats.type_diagnostics_builds - first_stats.type_diagnostics_builds,
        1,
        "the second ask recomputes"
    );
    assert_eq!(
        second_stats.type_diagnostics_hits, first_stats.type_diagnostics_hits,
        "and it is not a hit"
    );
    assert_eq!(second_diagnostics, first_diagnostics);

    let cold = host_over(&[(MAIN, AUGMENTED_MAIN)], None);
    let cold_snapshot = cold.snapshot();
    let cold_main = cold_snapshot
        .file_id(&uri(MAIN))
        .expect("main is published in the cold host");
    assert_eq!(
        check_diagnostics(&cold_snapshot, cold_main, CheckProfile::Full),
        first_diagnostics
    );
}
