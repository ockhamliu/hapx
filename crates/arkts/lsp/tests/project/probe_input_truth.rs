//! R1-PROBE-INPUT-TRUTH: absent-file and SDK-entry probes must be answered by
//! frozen inputs, not by a provider round trip.
//!
//! Two ladders reach the provider on a *preloaded* snapshot today:
//!
//! 1. **absent files.** A path the inputs published as an absent file is not
//!    consulted when the relative-import ladder probes a *directory*
//!    (`LayeredView::answer_dir` already honours `is_absent_dir`, not
//!    `is_absent_file`), and the frozen listing of a directory the inputs hold
//!    is not used to answer "is this entry there at all". So the index rung of
//!    `./ghost` lists `<dir>/ghost` through the provider even though the frozen
//!    input table already answers it (the pin is
//!    `tests/database/no_query_io.rs::a_published_absent_file_answers_its_directory_probe_from_inputs`).
//! 2. **SDK package entries.** `ModuleGraph::resolve_specifier` used to resolve
//!    an SDK import to `ImportResolution::Package(<sdk>/…/api/@ohos.ability.d.ts)`
//!    — a bare path — and then ask `package_entry_in` for an entry *inside* that
//!    declaration **file**, listing the declaration path again on every cold
//!    snapshot. The S1 data-model fix removes the ambiguity at the root: an SDK
//!    specifier resolves to a typed `ModuleTarget::File` naming the declaration
//!    itself, so no consumer probes it as a directory at all and the declaration
//!    *area* listing is not a loader input. What the preload publishes is the
//!    reached declaration's **text** (`docs/arkts-lsp-design.md`).
//!
//! Every test below states the *desired* state of the two measured defects; the
//! pins that carry them live in `r1_no_query_io.rs` and `r1_server_preload.rs`.
//!
//! Measured on the pre-fix revision (restored for the run) and after the fix,
//! one fresh snapshot per query: the five `ModuleGraph`-backed queries
//! (`definition`, `references`, `completion`, `rename`, `document_highlight`)
//! and the reviewed `./ghost` ladder each spent one provider directory listing
//! before the fix and zero after it; `internal_diagnostics` stayed at zero.
//! What is measured, on purpose:
//!
//! * **zero provider reads** on a preloaded snapshot, per query, each query on
//!   its own fresh snapshot (the shape of a real LSP request: one snapshot per
//!   request, so the snapshot-local read memo is cold);
//! * the **negative control** — the same question asked of a provider-backed
//!   view with no frozen inputs really does read, and answers the same thing;
//! * **determinism** — repeating a query on one snapshot repeats its bytes;
//! * **boundaries** — a missing SDK root, an unlistable declaration area, entry
//!   candidates that are all gone, and the priority between a published absent
//!   file and a published directory input. None of them panics.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{
    DirAnswer, InputTransaction, InputView, Inputs, LayeredView, LoadOp, MemLoaderIo, SeamView,
};
use arkts_lsp::features::completion::completion;
use arkts_lsp::features::definition::definitions;
use arkts_lsp::features::diagnostics::internal_diagnostics;
use arkts_lsp::features::highlight::document_highlight;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::rename;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::imports::{ImportResolution, package_entry_in, resolve_import_in};
use arkts_lsp::resolution::packages::PackageIndex;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::resolution::target::ModuleTarget;
use arkts_lsp::text::{LanguageKind, TextRange, path_to_uri};
use arkts_lsp_test_support::answers::codes;
use arkts_lsp_test_support::protocol::path_uri as uri;
use arkts_lsp_test_support::snapshot::document_for;

// ------------------------------------------------------------------ fixture

const ROOT: &str = "/probe/project";
const ETS: &str = "/probe/project/entry/src/main/ets";
const PAGE: &str = "/probe/project/entry/src/main/ets/page.ets";
const LOCAL: &str = "/probe/project/entry/src/main/ets/local.ets";
const GHOST: &str = "/probe/project/entry/src/main/ets/ghost.ets";
const OH_MODULES: &str = "/probe/project/oh_modules";
const PKG_DIR: &str = "/probe/project/oh_modules/some-lib";
const PKG_INDEX: &str = "/probe/project/oh_modules/some-lib/index.ets";
const PKG_MANIFEST: &str = "/probe/project/oh_modules/some-lib/oh-package.json5";

const SDK_ROOT: &str = "/probe/sdk";
const SDK_SUBROOT: &str = "/probe/sdk/openharmony/ets";
const SDK_API: &str = "/probe/sdk/openharmony/ets/api";
const SDK_DECL: &str = "/probe/sdk/openharmony/ets/api/@ohos.ability.d.ts";
const SDK_DECL_UNUSED: &str = "/probe/sdk/openharmony/ets/api/@ohos.window.d.ts";
const SDK_KITS: &str = "/probe/sdk/openharmony/ets/kits";
const SDK_KIT_DECL: &str = "/probe/sdk/openharmony/ets/kits/@kit.AbilityKit.d.ts";
const SDK_META: &str = "/probe/sdk/default/sdk-pkg.json";
/// The SDK declaration path the third ladder probes, plus the *declaration
/// area* listing the fixed loader publishes for it.
const SDK_PROBE: &str = SDK_DECL;

/// Relative + package + SDK import in one page: the three resolution ladders,
/// and the SDK declaration the `ModuleGraph` entry probe reaches.
const PAGE_TEXT: &str = "import { helper } from './local';\n\
                         import { packed } from 'some-lib';\n\
                         import { ability } from '@ohos.ability';\n\
                         export const total = helper + packed + ability;\n";
const LOCAL_TEXT: &str = "export const helper = 1;\n";
const PKG_INDEX_TEXT: &str = "export const packed = 1;\n";
const PKG_MANIFEST_TEXT: &str = "{ main: './index.ets' }\n";
const SDK_DECL_TEXT: &str = "export declare const ability: number;\n";
const SDK_DECL_UNUSED_TEXT: &str = "export declare const window: number;\n";
const SDK_KIT_TEXT: &str = "export declare const kit: number;\n";
const SDK_META_TEXT: &str = "{\"data\":{\"apiVersion\":\"12\",\"platformVersion\":\"5.0.0\"}}";

fn module_model() -> ModuleModel {
    ModuleModel {
        name: "entry".to_string(),
        root: PathBuf::from(ROOT).join("entry"),
        source_root: PathBuf::from(ETS),
        language: LanguageKind::ArkTs,
        dependencies: BTreeMap::new(),
        oh_modules_roots: vec![PathBuf::from(OH_MODULES)],
        sdk: None,
    }
}

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules: vec![module_model()],
        products: Vec::new(),
        sdk: SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        issues: Vec::new(),
        config_digest: "r1-probe-input-truth".to_string(),
    })
}

/// The synthetic project disk: the page, its relative target, an installed
/// package with a manifest, and an SDK tree in the DevEco shape (a subroot with
/// `api/`, `kits/` and one `sdk-pkg.json` per version).
fn fixture_io() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT)
        .add_file(LOCAL, LOCAL_TEXT)
        .add_file(PKG_INDEX, PKG_INDEX_TEXT)
        .add_file(PKG_MANIFEST, PKG_MANIFEST_TEXT)
        .add_file(SDK_META, SDK_META_TEXT)
        .add_file(SDK_DECL, SDK_DECL_TEXT)
        .add_file(SDK_DECL_UNUSED, SDK_DECL_UNUSED_TEXT)
        .add_file(SDK_KIT_DECL, SDK_KIT_TEXT);
    io
}

/// The SDK model of the synthetic tree, built through the same provider (an SDK
/// tree is a project-load input, never a query read).
fn sdk_for(io: &Arc<MemLoaderIo>) -> Arc<SdkModel> {
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
    assert!(
        sdk.resolve_package("@ohos.ability").is_some(),
        "the fixture SDK declares the imported package"
    );
    sdk
}

// divergence: same signature as arkts_lsp_test_support::snapshot::host_with, but the body means something the shared one must not.
fn host_with(io: &Arc<MemLoaderIo>, sdk: Arc<SdkModel>) -> AnalysisHost {
    AnalysisHost::with_loader_io(project(), sdk, io.clone())
}

// divergence: the signature differs from arkts_lsp_test_support::snapshot::preloaded_host (arity or return type).
/// A host that preloaded the project and has the page open, the state a server
/// request runs against.
fn preloaded_host(io: &Arc<MemLoaderIo>) -> AnalysisHost {
    let mut host = host_with(io, sdk_for(io));
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the fixture preload is clean: {:?}",
        load.report
    );
    host.open(document_for(PAGE, PAGE_TEXT));
    host
}

// divergence: the signature differs from arkts_lsp_test_support::coords::position_of (arity or return type).
fn position_of(text: &str, needle: &str) -> lsp_types::Position {
    let offset = text.find(needle).expect("needle");
    let prefix = &text[..offset];
    let line = prefix.matches('\n').count() as u32;
    let line_start = prefix.rfind('\n').map(|index| index + 1).unwrap_or(0);
    lsp_types::Position {
        line,
        character: (offset - line_start) as u32,
    }
}

/// The position of the *use* of `needle` — the last occurrence, so a binding
/// and its use site are never confused.
fn use_position(text: &str, needle: &str) -> lsp_types::Position {
    let offset = text.rfind(needle).expect("needle");
    let prefix = &text[..offset];
    let line = prefix.matches('\n').count() as u32;
    let line_start = prefix.rfind('\n').map(|index| index + 1).unwrap_or(0);
    lsp_types::Position {
        line,
        character: (offset - line_start) as u32,
    }
}

/// One provider call, rendered for the report: `dir:<path>` / `text:<path>`.
fn render(op: &LoadOp) -> String {
    match op {
        LoadOp::ReadDir { path, .. } => format!("dir:{}", path.display()),
        LoadOp::ReadText { path, .. } => format!("text:{}", path.display()),
        LoadOp::ReadBytes { path, .. } => format!("bytes:{}", path.display()),
    }
}

/// One measured query: its name, the provider reads its own fresh snapshot
/// performed, and the calls those reads were.
type Row = (&'static str, usize, Vec<String>);

/// Run one query on a **fresh** snapshot and measure the provider reads it
/// caused. A fresh snapshot per query is the model a real request follows: the
/// snapshot-local memo is cold, so a read here is a read the *inputs* did not
/// answer.
fn measure(
    io: &MemLoaderIo,
    host: &AnalysisHost,
    name: &'static str,
    body: impl FnOnce(&AnalysisSnapshot, &str),
) -> Row {
    let snapshot = host.snapshot();
    let watermark = io.log().len();
    let before = snapshot.provider_reads();
    body(&snapshot, &uri(PAGE));
    let reads = snapshot.provider_reads() - before;
    let calls: Vec<String> = io
        .log()
        .into_iter()
        .skip(watermark)
        .map(|op| render(&op))
        .collect();
    println!("R1PROBE-QUERY {name} reads={reads} calls={calls:?}");
    (name, reads, calls)
}

/// The query surface measured for the SDK defect: the five `ModuleGraph`-backed
/// navigation queries the review found reading, plus the diagnostic pipeline
/// and the resolution stage as the zero-read controls. `helper`/`total` match
/// the reviewed measurement; `ability` adds the SDK symbol's own use site.
fn query_surface(io: &MemLoaderIo, host: &AnalysisHost) -> Vec<Row> {
    let helper = use_position(PAGE_TEXT, "helper");
    let ability = use_position(PAGE_TEXT, "ability");
    let total = position_of(PAGE_TEXT, "total");
    vec![
        measure(io, host, "internal_diagnostics", |snapshot, page_uri| {
            let _ = internal_diagnostics(snapshot, page_uri);
        }),
        measure(io, host, "definition@helper", |snapshot, page_uri| {
            let _ = definitions(snapshot, page_uri, helper);
        }),
        measure(io, host, "definition@ability", |snapshot, page_uri| {
            let _ = definitions(snapshot, page_uri, ability);
        }),
        measure(io, host, "references@helper", |snapshot, page_uri| {
            let _ = references(snapshot, page_uri, helper, true);
        }),
        measure(io, host, "references@ability", |snapshot, page_uri| {
            let _ = references(snapshot, page_uri, ability, true);
        }),
        measure(io, host, "completion@total", |snapshot, page_uri| {
            let _ = completion(snapshot, page_uri, total);
        }),
        measure(io, host, "rename@helper", |snapshot, page_uri| {
            let _ = rename(snapshot, page_uri, helper, "renamed");
        }),
        measure(io, host, "rename@ability", |snapshot, page_uri| {
            let _ = rename(snapshot, page_uri, ability, "renamed");
        }),
        measure(io, host, "highlight@helper", |snapshot, page_uri| {
            let _ = document_highlight(snapshot, page_uri, helper);
        }),
        measure(io, host, "highlight@ability", |snapshot, page_uri| {
            let _ = document_highlight(snapshot, page_uri, ability);
        }),
    ]
}

/// The offenders of one surface: rows that reached the provider, with the paths
/// they asked for.
fn offenders(rows: &[Row]) -> Vec<(&'static str, usize, Vec<String>)> {
    rows.iter()
        .filter(|(_, reads, _)| *reads > 0)
        .cloned()
        .collect()
}

/// The resolution verdict of `specifier` over the snapshot's frozen inputs
/// alone (no provider layer): what "answered from inputs" has to mean.
fn frozen_verdict(snapshot: &AnalysisSnapshot, specifier: &str) -> ImportResolution {
    let view = snapshot.input_view();
    let packages = PackageIndex::scan_from(&view, &[PathBuf::from(OH_MODULES)]);
    resolve_import_in(
        &view,
        &snapshot.project,
        &snapshot.sdk,
        &packages,
        specifier,
        Path::new(PAGE),
        TextRange::empty(0u32.into()),
    )
    .expect("resolution")
}

/// The same verdict through a provider with no frozen inputs in front of it.
fn provider_verdict(io: &MemLoaderIo, sdk: &SdkModel, specifier: &str) -> ImportResolution {
    let view = SeamView::new(io);
    let packages = PackageIndex::scan_from(&view, &[PathBuf::from(OH_MODULES)]);
    resolve_import_in(
        &view,
        &project(),
        sdk,
        &packages,
        specifier,
        Path::new(PAGE),
        TextRange::empty(0u32.into()),
    )
    .expect("resolution")
}

// --------------------------------------------- defect 1: absent-file probes

/// The reviewed absent-file rule, at its narrowest: once the inputs publish
/// `p` as an absent **file**, the directory question about `p` itself is
/// answered `Missing` from the inputs, with no provider round trip.
///
/// The control is the same question with nothing published: the provider is
/// consulted for real and answers the same thing (`Missing`), which is what
/// makes "answered from the inputs" a change of *source*, not of result.
#[test]
fn a_published_absent_file_answers_its_own_directory_probe_from_the_inputs() {
    let io = MemLoaderIo::new();
    let mut inputs = Inputs::new();
    inputs.set_absent_file(Path::new("/probe/ghost"));

    let view = LayeredView::new(&inputs, &io);
    assert_eq!(
        view.answer_dir(Path::new("/probe/ghost")),
        DirAnswer::Missing,
        "the frozen absence answers the directory probe"
    );
    assert!(view.dir(Path::new("/probe/ghost")).is_none());
    assert!(view.text(Path::new("/probe/ghost")).is_none());
    assert_eq!(view.misses(), 0, "no provider round trip");
    assert_eq!(io.read_count(), 0, "the provider was never called");

    // Negative control: nothing published, the provider really is consulted and
    // gives the same answer.
    let control_io = MemLoaderIo::new();
    let control_inputs = Inputs::new();
    let control = LayeredView::new(&control_inputs, &control_io);
    assert_eq!(
        control.answer_dir(Path::new("/probe/ghost")),
        DirAnswer::Missing
    );
    assert_eq!(control.misses(), 1, "the control read the provider");
    assert_eq!(
        control_io.dir_reads(),
        vec![PathBuf::from("/probe/ghost")],
        "and the read is the directory probe itself"
    );
}

/// The boundary the reviewed fix must not cross: `SetAbsentFile(p)` withdraws
/// `p`, not its parent directory and not the subtree below it. A probe of the
/// parent and a probe *inside* `p` still reach the provider, and a published
/// directory input for `p` still wins over the absence.
#[test]
fn an_absent_file_neither_withdraws_its_parent_nor_its_subtree() {
    let io = MemLoaderIo::new();
    io.add_dir("/probe/src/nested");
    let mut inputs = Inputs::new();
    inputs.set_absent_file(Path::new("/probe/src/ghost.ets"));

    let view = LayeredView::new(&inputs, &io);
    // The parent directory is a real directory and was never probed: the
    // absence below it says nothing about it.
    assert!(
        view.dir(Path::new("/probe/src")).is_some(),
        "the parent directory is still listed"
    );
    // A probe inside the absent path is not the absent path: the absence
    // withdraws the path itself, never the subtree below it, so this probe goes
    // to the provider (and finds nothing there).
    assert!(view.dir(Path::new("/probe/src/ghost.ets/child")).is_none());
    assert_eq!(
        view.misses(),
        2,
        "the parent and the child probe were provider reads: {:?}",
        io.dir_reads()
    );
    assert_eq!(
        io.dir_reads(),
        vec![
            PathBuf::from("/probe/src"),
            PathBuf::from("/probe/src/ghost.ets/child")
        ]
    );

    // A published directory input wins over an absence for the same path: the
    // store keeps one entry per path and the listing is the stronger fact.
    let mut both = Inputs::new();
    both.set_absent_file(Path::new("/probe/src/ghost.ets"));
    both.set_dir(
        Path::new("/probe/src/ghost.ets"),
        arkts_lsp::base_db::DirListing::default(),
    );
    let both_view = LayeredView::new(&both, &io);
    assert_eq!(
        both_view.answer_dir(Path::new("/probe/src/ghost.ets")),
        DirAnswer::Listed(arkts_lsp::base_db::DirListing::default()),
        "a published listing is not overridden by an absent input"
    );
    assert_eq!(both_view.misses(), 0);
}

/// The reviewed pin's own scenario, driven end to end: a preloaded project
/// whose open page was edited to import `./ghost`, with `<dir>/ghost.ets`
/// published as an absent file. The whole diagnostic pipeline must answer from
/// the frozen inputs — the index rung of the ladder must not list
/// `<dir>/ghost` — and the verdict must be the one the provider gives for the
/// same tree.
///
/// Measured before the fix: `internal_diagnostics` performed exactly one
/// provider **directory listing** of `…/ets/ghost` and still reported 4002.
#[test]
fn the_reviewed_relative_ladder_scenario_resolves_without_a_provider_read() {
    let io = fixture_io();
    let mut host = host_with(&io, sdk_for(&io));
    let report = host.load_reachable(&[PathBuf::from(PAGE)]);
    assert!(
        !report.truncated,
        "the fixture load is complete: {report:?}"
    );
    host.open(document_for(PAGE, PAGE_TEXT));
    host.change(
        &uri(PAGE),
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: PAGE_TEXT.replace("./local", "./ghost"),
        }],
    )
    .expect("edit");
    let mut absences = InputTransaction::new();
    absences.set_absent_file(GHOST);
    host.apply(absences);
    let snapshot = host.snapshot();
    assert!(
        snapshot.inputs().is_absent_file(Path::new(GHOST)),
        "the absence is published"
    );

    let before = snapshot.provider_reads();
    let diagnostics = internal_diagnostics(&snapshot, &uri(PAGE));
    let reads = snapshot.provider_reads() - before;
    println!(
        "R1PROBE-ABSENT-LADDER reads={reads} codes={:?}",
        codes(&diagnostics)
    );
    assert_eq!(
        codes(&diagnostics),
        vec![4002],
        "the ghost import is unresolved: {:?}",
        codes(&diagnostics)
    );
    assert_eq!(
        reads, 0,
        "a published absent file must not send the ladder back to the provider"
    );

    // The frozen verdict equals the live provider's verdict for the same tree:
    // only the *source* of the answer changed.
    let sdk = sdk_for(&io);
    assert_eq!(
        frozen_verdict(&snapshot, "./ghost"),
        provider_verdict(&io, &sdk, "./ghost"),
        "the frozen answer and the provider answer agree"
    );
    assert_eq!(
        frozen_verdict(&snapshot, "./ghost"),
        ImportResolution::NotFound(relative_ghost_candidates()),
        "and it is the ladder's own candidate list"
    );
}

/// The candidate ladder of `./ghost` from the page's directory, in
/// [`arkts_lsp::resolution::imports`] order: the exact target, the four
/// suffixes, then the four index names.
fn relative_ghost_candidates() -> Vec<PathBuf> {
    let target = PathBuf::from(ETS).join("ghost");
    let mut out = vec![target.clone()];
    for suffix in [".ets", ".ts", ".d.ets", ".d.ts"] {
        let mut name = target.file_name().expect("name").to_os_string();
        name.push(suffix);
        out.push(target.with_file_name(name));
    }
    for index in ["index.ets", "index.ts", "index.d.ets", "index.d.ts"] {
        out.push(target.join(index));
    }
    out
}

// --------------------------------------------- defect 2: SDK entry probes

/// The SDK defect's acceptance test: with a non-empty SDK model in the real
/// declaration shape, a preloaded project answers every measured query on a
/// **fresh snapshot** without touching the provider.
///
/// The pre-fix numbers of this same surface (measured on the pre-fix revision
/// by the independent review and reproduced by the failing run of this test)
/// are one provider directory listing of the SDK declaration path per cold
/// snapshot for `definition`, `references`, `completion`, `rename` and
/// `document_highlight`, and zero for `internal_diagnostics`.
#[test]
fn the_preloaded_sdk_entry_is_answered_without_a_provider_read() {
    let io = fixture_io();
    let host = preloaded_host(&io);
    let rows = query_surface(&io, &host);
    let offenders = offenders(&rows);
    assert!(
        offenders.is_empty(),
        "every query must answer from the frozen inputs: {offenders:?}"
    );
    // The preload must have published the entry answer, not merely cached it.
    let snapshot = host.snapshot();
    assert!(
        snapshot.inputs().file(Path::new(SDK_DECL)).is_some(),
        "the resolved SDK declaration text is an input"
    );
    assert!(
        snapshot.inputs().dir(Path::new(PKG_DIR)).is_some(),
        "the installed package directory listing is an input"
    );
    // The declaration *area* listing is deliberately **not** an input: an SDK
    // specifier resolves to a typed `ModuleTarget::File`, so neither the loader
    // nor a query ever probes the declaration as a directory. Before typed
    // targets this listing was the make-work the old
    // `package_entry_in(decl_path)` probe published
    // (`docs/arkts-lsp-design.md`).
    assert!(
        snapshot.inputs().dir(Path::new(SDK_API)).is_none(),
        "the declaration area listing is not read: the target states it is a file"
    );
    // The residual, pinned: only the declaration the closure reached is frozen.
    // The subroot and the `kits/` area are read by the SDK model, not by the
    // loader, so a `@kit.*` import that no project file spells yet still asks
    // the provider for that kit's text.
    assert!(
        snapshot.inputs().dir(Path::new(SDK_SUBROOT)).is_none(),
        "the declaration subroot itself is not a loader input"
    );
    assert!(
        snapshot.inputs().dir(Path::new(SDK_KITS)).is_none(),
        "the kits area is frozen only when a `@kit.*` import reaches it"
    );
}

/// The same surface with **no frozen SDK entry**: nothing published the SDK
/// declaration, and the module-graph navigation queries have no provider seam
/// (`R1-NO-QUERY-IO`). Those queries therefore **fail closed** — they read
/// nothing at all, and none of them probes the declaration path. The
/// provider-backed control below shows the provider really holds the declaration
/// and would read it if asked, so the zero is the query contract, not an empty
/// fixture.
///
/// OLD PREMISE: this test asserted each measured query read the SDK declaration
/// path (`reads > 0`, a call ending at `SDK_DECL`), because a query load used to
/// fall back to the provider. That fallback is exactly what `R1-NO-QUERY-IO`
/// removed; the honest new statement is the fail-closed zero. (The diagnostic
/// pipeline's *resolution stage* is a separate, documented transitional reader
/// that still uses the snapshot's provider-backed view, so it is not asserted
/// here; `the_preloaded_sdk_entry_is_answered_without_a_provider_read` covers
/// the preloaded zero-read contract for the whole surface.)
#[test]
fn without_the_frozen_sdk_entry_the_same_queries_fail_closed_without_reading() {
    let io = fixture_io();
    let sdk = sdk_for(&io);
    let mut host = host_with(&io, sdk.clone());
    // No preload: nothing about the project or the SDK is a frozen input.
    host.open(document_for(PAGE, PAGE_TEXT));
    let rows = query_surface(&io, &host);
    for name in [
        "definition@helper",
        "definition@ability",
        "references@helper",
        "references@ability",
        "rename@helper",
        "rename@ability",
        "highlight@helper",
        "highlight@ability",
    ] {
        let (_, reads, calls) = rows
            .iter()
            .find(|(row, _, _)| *row == name)
            .expect("measured row");
        assert_eq!(
            *reads, 0,
            "{name} must not read the provider without a frozen entry: {calls:?}"
        );
        assert!(
            !calls.iter().any(|call| call.ends_with(SDK_PROBE)),
            "{name} must not probe the SDK declaration path: {calls:?}"
        );
    }

    // Sensitivity control: the provider really holds the declaration, and a
    // provider-backed view *does* read it. The zero above is the query
    // contract, not a provider that cannot answer.
    let before = io.read_count();
    let provider_entry = package_entry_in(&SeamView::new(io.as_ref()), Path::new(SDK_DECL));
    assert_eq!(provider_entry, None);
    assert!(
        io.read_count() > before,
        "the provider-backed control read the declaration path"
    );
}

/// The frozen answer for the SDK entry, question by question, with the provider
/// consulted exactly once for the comparison — and the two answers agreeing.
#[test]
fn the_frozen_sdk_entry_answers_agree_with_the_provider() {
    let io = fixture_io();
    let host = preloaded_host(&io);
    let snapshot = host.snapshot();
    let view = snapshot.input_view();

    // `<decl>` is a published *file*, so it is known not to be a directory: the
    // index rung of `package_entry_in` is answered `Missing` from the inputs.
    assert_eq!(view.answer_dir(Path::new(SDK_DECL)), DirAnswer::Missing);
    assert_eq!(package_entry_in(&view, Path::new(SDK_DECL)), None);
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "all of the above read nothing"
    );

    // The provider-backed control: the same two questions, really read.
    let control_io = fixture_io();
    let control = SeamView::new(control_io.as_ref());
    assert_eq!(package_entry_in(&control, Path::new(SDK_DECL)), None);
    assert!(
        control_io.read_count() > 0,
        "the control really consulted the provider"
    );

    // The S1 contract: an SDK specifier is answered by the SDK model as a
    // typed **file** target, so neither the imported declaration nor an
    // un-imported one in the same area is ever probed as a directory. The
    // model indexed both while it was built, so resolution answers from memory
    // with no read — what the preload adds is the reached declaration's text.
    let before = snapshot.provider_reads();
    let window_decl = PathBuf::from(SDK_DECL_UNUSED);
    let expected = ImportResolution::Found(vec![ModuleTarget::File(window_decl.clone())]);
    assert_eq!(
        frozen_verdict(&snapshot, "@ohos.window"),
        expected,
        "the un-imported declaration resolves from the SDK model, not from a listing"
    );
    let sdk = sdk_for(&io);
    assert_eq!(
        provider_verdict(&io, &sdk, "@ohos.window"),
        expected,
        "and the provider-backed world answers the same target"
    );
    assert_eq!(
        snapshot.provider_reads(),
        before,
        "resolution names the declaration file; it never lists the declaration area"
    );
    assert!(
        snapshot.inputs().file(&window_decl).is_none(),
        "only the declaration the closure reached has frozen text; the un-imported one is \
         resolved as a target, and its text is read lazily by whichever query needs it"
    );
}

/// Determinism: on one snapshot, two runs of every measured query produce the
/// same bytes, and the second run reads nothing.
#[test]
fn repeated_queries_on_one_snapshot_repeat_their_bytes() {
    let io = fixture_io();
    let host = preloaded_host(&io);
    let snapshot = host.snapshot();
    let helper = use_position(PAGE_TEXT, "helper");
    let ability = use_position(PAGE_TEXT, "ability");
    let total = position_of(PAGE_TEXT, "total");
    let page_uri = uri(PAGE);

    let first = serde_json::json!({
        "diagnostics": internal_diagnostics(&snapshot, &page_uri)
            .iter()
            .map(|diagnostic| format!("{:?}", diagnostic.code))
            .collect::<Vec<_>>(),
        "definition": definitions(&snapshot, &page_uri, helper),
        "definition_sdk": definitions(&snapshot, &page_uri, ability),
        "references": references(&snapshot, &page_uri, helper, true),
        "completion": completion(&snapshot, &page_uri, total).len(),
        "rename": rename(&snapshot, &page_uri, helper, "renamed")
            .map_err(|error| format!("{error:?}")),
        "highlight": document_highlight(&snapshot, &page_uri, ability),
    });
    let after_first = snapshot.provider_reads();
    let second = serde_json::json!({
        "diagnostics": internal_diagnostics(&snapshot, &page_uri)
            .iter()
            .map(|diagnostic| format!("{:?}", diagnostic.code))
            .collect::<Vec<_>>(),
        "definition": definitions(&snapshot, &page_uri, helper),
        "definition_sdk": definitions(&snapshot, &page_uri, ability),
        "references": references(&snapshot, &page_uri, helper, true),
        "completion": completion(&snapshot, &page_uri, total).len(),
        "rename": rename(&snapshot, &page_uri, helper, "renamed")
            .map_err(|error| format!("{error:?}")),
        "highlight": document_highlight(&snapshot, &page_uri, ability),
    });
    assert_eq!(first, second, "the same snapshot repeats its answers");
    assert_eq!(
        snapshot.provider_reads(),
        after_first,
        "the second pass read nothing new"
    );
}

// ----------------------------------------------------- boundary / failure

/// A missing SDK root is inert: the model is empty, the SDK specifier is an
/// ordinary unresolved bare import, and no query reads or panics.
#[test]
fn a_missing_sdk_root_is_inert_and_never_panics() {
    let io = fixture_io();
    let sdk = Arc::new(SdkModel::load(
        io.as_ref(),
        PathBuf::from("/probe/sdk-absent"),
    ));
    assert!(!sdk.is_available());
    let mut host = host_with(&io, sdk);
    host.preload_project();
    host.open(document_for(PAGE, PAGE_TEXT));
    let snapshot = host.snapshot();
    assert_eq!(
        codes(&internal_diagnostics(&snapshot, &uri(PAGE))),
        vec![4001],
        "an unresolvable SDK specifier is an unresolved bare import"
    );
    let rows = query_surface(&io, &host);
    assert_eq!(
        offenders(&rows),
        Vec::new(),
        "nothing is left to probe without an SDK model"
    );
}

/// An unlistable declaration area must not panic: the resolution stops being
/// answerable and says so instead of inventing an entry. The answer is
/// deterministic across two runs of the same snapshot.
#[test]
fn an_unlistable_sdk_declaration_area_never_panics() {
    let io = fixture_io();
    let sdk = sdk_for(&io);
    io.fail(SDK_API, "permission denied (chmod 111 shape)");
    let mut host = host_with(&io, sdk);
    host.preload_project();
    host.open(document_for(PAGE, PAGE_TEXT));
    let snapshot = host.snapshot();

    let first = internal_diagnostics(&snapshot, &uri(PAGE));
    let second = internal_diagnostics(&snapshot, &uri(PAGE));
    assert_eq!(
        codes(&first),
        codes(&second),
        "the same snapshot repeats the same verdict"
    );
    for diagnostic in &first {
        assert!(!diagnostic.message.is_empty(), "no empty message");
    }
    let rows = query_surface(&io, &host);
    println!("R1PROBE-SDK-UNLISTABLE {rows:?}");
}

/// Every entry candidate gone (the declaration file was deleted after the SDK
/// model was built): no panic, no fabricated entry, and the probe the load
/// published is what answers the query.
#[test]
fn sdk_entry_candidates_that_are_all_gone_never_panic() {
    let io = fixture_io();
    let sdk = sdk_for(&io);
    assert!(io.remove(SDK_DECL), "the declaration file is gone");
    let mut host = host_with(&io, sdk);
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "a deleted declaration is a removal, not a failed read: {:?}",
        load.report
    );
    host.open(document_for(PAGE, PAGE_TEXT));
    let snapshot = host.snapshot();
    assert_eq!(
        package_entry_in(&snapshot.input_view(), Path::new(SDK_DECL)),
        None
    );
    let rows = query_surface(&io, &host);
    let offenders = offenders(&rows);
    println!("R1PROBE-SDK-GONE {offenders:?}");
    assert!(
        offenders.is_empty(),
        "the load published the negative probes this needs: {offenders:?}"
    );
}

/// The priority rule, stated directly: a later change to a path replaces the
/// earlier one, so a published file or directory input is never overridden by
/// an absence recorded before it — and an absent file's answer for the *file*
/// question survives a published listing for the same path.
#[test]
fn published_inputs_win_over_an_absence_for_the_same_path() {
    let io = MemLoaderIo::new();
    io.add_dir("/probe/real");
    // The absence is applied *first* and the stronger inputs after it, which is
    // the shape a watcher followed by a reload delivers.
    let mut inputs = Inputs::new();
    inputs.set_absent_file(Path::new("/probe/file.ets"));
    inputs.set_absent_dir(Path::new("/probe/real"));
    inputs.set_file(
        Path::new("/probe/file.ets"),
        Arc::from("export const file = 1;\n"),
        None,
        Some(LanguageKind::ArkTs),
    );
    inputs.set_dir(
        Path::new("/probe/real"),
        arkts_lsp::base_db::DirListing::default(),
    );

    let view = LayeredView::new(&inputs, &io);
    assert!(
        !view.is_absent_file(Path::new("/probe/file.ets")),
        "publishing the file cleared its absence"
    );
    assert!(
        !view.is_absent_dir(Path::new("/probe/real")),
        "publishing the listing cleared its absence"
    );
    assert_eq!(
        view.text(Path::new("/probe/file.ets")).as_deref(),
        Some("export const file = 1;\n")
    );
    assert!(view.dir(Path::new("/probe/real")).is_some());
    assert_eq!(view.misses(), 0);

    // An absent *file* and a published listing for the same path coexist: the
    // listing answers the directory question, the absence still answers the
    // file question, and neither needs the provider.
    let mut mixed = Inputs::new();
    mixed.set_absent_file(Path::new("/probe/real"));
    mixed.set_dir(
        Path::new("/probe/real"),
        arkts_lsp::base_db::DirListing::default(),
    );
    let mixed_view = LayeredView::new(&mixed, &io);
    assert_eq!(
        mixed_view.answer_dir(Path::new("/probe/real")),
        DirAnswer::Listed(arkts_lsp::base_db::DirListing::default()),
        "a published listing is not overridden by an absent input"
    );
    assert!(mixed_view.text(Path::new("/probe/real")).is_none());
    assert_eq!(mixed_view.misses(), 0);
}
