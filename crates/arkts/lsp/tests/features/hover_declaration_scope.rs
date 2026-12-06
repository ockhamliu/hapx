//! hover resolves its declaration through the **declaration-set
//! query**.
//!
//! Hover answers the declaration the caret binds. Until this issue it read that
//! declaration out of the *complete reverse query*: `navigation_declaration`
//! called `Navigation::occurrences(&anchor, true)` and took the first
//! `Role::Declaration` of the result, so a hover paid for the same project-wide
//! enumeration `references` and `rename` need — a walk of
//! `snapshot.known_paths()`, a load of every published file, a resolution of
//! every import/export row, and, for an SDK declaration, a second bare-name
//! sweep of the whole table (`ambient_uses_in_other_files`) — only to drop every
//! use site the enumeration had just collected.
//!
//! `definition` had the same defect and was fixed by: it now asks
//! [`Navigation::declarations`], the declaration-set query whose answer is
//! exactly the declaration role of the complete query. This file pins the same
//! property for hover, with the repository's own seam:
//! [`QueryCounters`]' `ModuleGraphLoad` counter, which counts the module graph's
//! per-file load (parse, `ItemTree`, `DefMap`, binder). A hover that walks the
//! table and drops the uses cannot hide behind the counter — the loads happened.
//!
//! What this file pins:
//!
//! * **cost** — a single hover's `ModuleGraphLoad` executions do not grow with
//!   the number of unrelated published files, at two table sizes, with the exact
//!   counts stated, for a cross-file declaration reached through a re-export
//!   chain and for an SDK ambient declaration alike, and `provider_reads()`
//!   stays at zero throughout (`R1-NO-QUERY-IO`);
//! * **answer** — the hover body is pinned byte for byte at every caret this
//!   file covers. Hover follows a re-export to the declaring file. Definition
//!   at the call site follows the local import binding, and Definition at
//!   that binding reaches the declaring file;
//! * **coverage** — success (cross-file import, a merged overload group, an SDK
//!   ambient name), boundary (a same-file declaration, shadowing, UTF-16
//!   columns over a multi-byte table, an open overlay over a published input, a
//!   declaration hovered inside its own closed file), failure (a position with
//!   no identifier, an unpublished input, an unresolved import binding), and
//!   cleanup (a fresh snapshot answers the new text while the old snapshot keeps
//!   its own answer, and a repeated hover costs exactly what the first cost).
//!
//! The fixture is hermetic: [`MemLoaderIo`] holds the "disk" and the project is
//! preloaded (roadmap R1), so `known_paths()` holds every published source file.
//! No assertion measures wall-clock time: the counter is the measurement.
//!
//! Depends on: `analysis::query`, `analysis::snapshot`, `base_db::MemLoaderIo`,
//! and `features::{definition, hover}`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::query::{QueryKind, QueryStat};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::definition::definitions;
use arkts_lsp::features::hover::hover;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::coords::position_of;
use arkts_lsp_test_support::coords::range_of;
use arkts_lsp_test_support::protocol::uri_of;
use arkts_lsp_test_support::sdk_fixture::SdkFixture;
use arkts_lsp_test_support::snapshot::host_with;

// ---------------------------------------------------------------- fixture

const ROOT: &str = "/h233/project";
const ETS: &str = "/h233/project/entry/src/main/ets";
const MAIN: &str = "/h233/project/entry/src/main/ets/main.ets";
const LIB: &str = "/h233/project/entry/src/main/ets/lib.ets";
const BARREL: &str = "/h233/project/entry/src/main/ets/barrel.ets";
const RELAY: &str = "/h233/project/entry/src/main/ets/relay.ets";
/// A path the project does not publish: hover must answer `None` without
/// probing the provider for it.
const ABSENT: &str = "/h233/project/entry/src/main/ets/absent.ets";

/// The declaration hover must name: a same-scope `function` overload group
/// (three declarations, one identity).
const LIB_TEXT: &str = "\
export function pick(value: number): number;
export function pick(value: string): string;
export function pick(value: number | string): number | string {
  return value;
}
";

/// The anchor document: one named import (the import specifier and the call use
/// are the two cross-file carets), a same-file function, and a parameter that
/// **shadows** the import inside its own scope.
const MAIN_TEXT: &str = "\
import { pick } from './barrel';
export function run(): number | string {
  return pick(1);
}
export function shadow(pick: string): string {
  return pick;
}
";

/// The re-export chain the import resolves through: `main` imports the
/// `barrel`, the barrel re-exports from `relay`, and the relay re-exports from
/// the declaring `lib`. A reader that stops at the first hop answers a wrong
/// identity.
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
        config_digest: "h233-hover-declaration-scope".to_string(),
    })
}

/// Register the table's texts in the recording provider: the declaring `lib`,
/// the `relay`/`barrel` re-export chain, and `noise` **unrelated** published
/// files that nothing imports.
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

/// The hermetic table the measurements run over, built the way the server
/// builds it: the project is **preloaded** (roadmap R1), so `known_paths()`
/// holds every published source file — the declaring `lib`, the re-export
/// chain, and every unrelated `noise` file. Only `main` is an open document;
/// `lib` is a **closed** published input, which is the cross-file case hover
/// must answer from the frozen table.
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
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.known_paths().len(),
        noise + 4,
        "the table holds main, lib, relay, barrel and every unrelated published file"
    );
    (io, snapshot)
}

fn table(noise: usize) -> (Arc<MemLoaderIo>, AnalysisSnapshot) {
    table_with(noise, LIB_TEXT)
}

// -------------------------------------------------------------- counters

/// The graph's per-file load counter: one execution per file the request
/// actually loaded (a failed load counts too), one hit per repeat inside the
/// request.
fn loads(snapshot: &AnalysisSnapshot) -> QueryStat {
    snapshot
        .query_counters()
        .snapshot_of(QueryKind::ModuleGraphLoad)
}

/// Run `query` and return its answer with the logical module loads and the
/// provider reads it added. A logical load is a physical shell build or a
/// host-cache hit; repeating one path inside the request's graph remains
/// request-local and is not a second logical load.
fn cost<T>(snapshot: &AnalysisSnapshot, query: impl FnOnce() -> T) -> (T, usize, usize) {
    let before_loads = loads(snapshot);
    let before_cache_hits = snapshot.query_counters().module_graph_cache_hits();
    let before_reads = snapshot.provider_reads();
    let answer = query();
    let after_loads = loads(snapshot);
    let after_cache_hits = snapshot.query_counters().module_graph_cache_hits();
    (
        answer,
        after_loads.executions - before_loads.executions + after_cache_hits - before_cache_hits,
        snapshot.provider_reads() - before_reads,
    )
}

// -------------------------------------------------------------- hover helpers

/// One hover's markdown body, or `None` when the answer is `None`.
fn markdown(answer: &Option<lsp_types::Hover>) -> Option<&str> {
    match answer.as_ref()?.contents {
        lsp_types::HoverContents::Markup(ref markup) => Some(markup.value.as_str()),
        lsp_types::HoverContents::Scalar(_) | lsp_types::HoverContents::Array(_) => {
            panic!("hover answers one markdown block: {answer:?}")
        }
    }
}

/// The `declared at line <L>, character <C>[ in <file>]` line of a hover body.
/// A test that reads the location line can compare it with the control query's
/// location without depending on the headline or the docs.
fn declared_line(body: &str) -> &str {
    body.lines()
        .find(|line| line.starts_with("declared at line "))
        .unwrap_or_else(|| panic!("every hover body carries a location line: {body:?}"))
}

/// The location line of an in-file declaration at the `occurrence`-th
/// `needle`: the projection of that token's own start through its document.
fn in_file_declared_line(text: &str, needle: &str, occurrence: usize) -> String {
    let position = position_of(text, needle, occurrence);
    format!(
        "declared at line {}, character {}",
        position.line, position.character
    )
}

/// The location line of a declaration in **another file**, with the file's name
/// appended (`declared at line <L>, character <C> in <file name>`).
fn cross_file_declared_line(text: &str, needle: &str, occurrence: usize, file: &str) -> String {
    format!(
        "{} in {file}",
        in_file_declared_line(text, needle, occurrence)
    )
}

// ---------------------------------------------------------------- cost gates

/// The core `` gate: **one hover does not enumerate the project**.
///
/// The caret is the import specifier of a symbol reached through the `barrel` →
/// `relay` → `lib` chain, so the answer is the declaration in the closed
/// `lib.ets`. Whatever the table holds, the request may load the anchor document
/// and the files its identity resolution needs — never one unrelated published
/// file.
#[test]
fn hover_does_not_scan_unrelated_published_files() {
    let (_small_io, small_snapshot) = table(2);
    let position = position_of(MAIN_TEXT, "pick", 0);
    let (small, small_loads, small_reads) = cost(&small_snapshot, || {
        hover(&small_snapshot, &main_uri(), position)
    });

    let (_large_io, large_snapshot) = table(64);
    let (large, large_loads, large_reads) = cost(&large_snapshot, || {
        hover(&large_snapshot, &main_uri(), position)
    });

    assert_eq!(
        small_loads, large_loads,
        "hover's module loads must not grow with the number of unrelated \
         published files (2 files: {small_loads} loads, 64 files: {large_loads} loads)"
    );
    assert_eq!(
        (small_reads, large_reads),
        (0, 0),
        "hover reads no provider text at either table size"
    );
    assert_eq!(
        large_loads, 4,
        "hover loads exactly the anchor document and the three files of the \
         re-export chain its declaration lookup resolves through (main, barrel, \
         relay, lib); the 64 unrelated published files add not one load"
    );
    // The answer is the declaration, byte-identical at both table sizes: the fix
    // narrows the *scan*, never the hover.
    assert_eq!(small, large);
    let body = markdown(&large).expect("the cross-file hover answers");
    assert_eq!(
        body,
        format!(
            "```ets\nfunction pick\n```\n\n{}",
            cross_file_declared_line(LIB_TEXT, "pick", 0, "lib.ets")
        ),
        "the hover describes the declaration in the closed sibling file"
    );
    assert_eq!(
        large.as_ref().expect("a hover").range,
        Some(range_of(MAIN_TEXT, "pick", 0)),
        "the hover range covers the identifier under the cursor in the anchor document"
    );
}

#[test]
fn hover_follows_the_barrel_from_the_binding_and_call() {
    let (_io, snapshot) = table(64);
    let uri = main_uri();
    let binding = position_of(MAIN_TEXT, "pick", 0);
    let control = definitions(&snapshot, &uri, binding);
    let first = control.first().expect("definition answers the declaration");
    assert_eq!(first.uri.as_str(), uri_of(Path::new(LIB)).as_str());
    assert_eq!(first.range, range_of(LIB_TEXT, "pick", 0));
    let expected = cross_file_declared_line(LIB_TEXT, "pick", 0, "lib.ets");
    for occurrence in [0, 1] {
        let position = position_of(MAIN_TEXT, "pick", occurrence);
        let answer = hover(&snapshot, &uri, position);
        let line = declared_line(markdown(&answer).expect("hover answers"));
        assert_eq!(
            line, expected,
            "hover at `pick` #{occurrence} names the first overload in lib.ets"
        );
    }
    let call = definitions(&snapshot, &uri, position_of(MAIN_TEXT, "pick", 1));
    let first = call.first().expect("definition answers the import binding");
    assert_eq!(first.uri.as_str(), uri.as_str());
    assert_eq!(first.range, range_of(MAIN_TEXT, "pick", 0));
}

/// A **same-file** declaration never enters the cross-file question, so it pays
/// no module load at all — and its hover is byte-identical to the pre-cross-file
/// one. The file table's size is irrelevant to it.
#[test]
fn a_same_file_declaration_hover_pays_no_module_load() {
    let (_io, snapshot) = table(64);
    let uri = main_uri();
    let position = position_of(MAIN_TEXT, "run", 0);
    let (answer, executed, reads) = cost(&snapshot, || hover(&snapshot, &uri, position));
    assert_eq!(
        (executed, reads),
        (0, 0),
        "the in-file path builds no module graph at all over a {} entry table",
        snapshot.known_paths().len()
    );
    let body = markdown(&answer).expect("a same-file declaration answers");
    assert!(
        body.starts_with("```ets\nfunction run\n```"),
        "the headline is the declaration's own: {body:?}"
    );
    assert_eq!(
        declared_line(body),
        in_file_declared_line(MAIN_TEXT, "run", 0),
        "the location line carries no file name for a same-file answer"
    );
    assert_eq!(
        answer.expect("a hover").range,
        Some(range_of(MAIN_TEXT, "run", 0))
    );
}

/// The **merged declaration group**: hover answers the *first* declaration of
/// the group (the single-location form `definition` also projects), not a later
/// signature and not the implementation. The declaration-set query owns the
/// group walk, so hover cannot answer a different member of it.
#[test]
fn a_merged_declaration_group_keeps_the_first_declaration() {
    let (_io, snapshot) = table(8);
    let uri = main_uri();
    let position = position_of(MAIN_TEXT, "pick", 0);
    let answer = hover(&snapshot, &uri, position);
    let declared = position_of(LIB_TEXT, "pick", 0);
    assert_eq!(
        declared_line(markdown(&answer).expect("hover answers")),
        format!(
            "declared at line {}, character {} in lib.ets",
            declared.line, declared.character
        ),
        "the first signature of the overload group is the declaration hover names"
    );
    assert!(
        !markdown(&answer)
            .expect("hover answers")
            .contains("value: string"),
        "hover never renders a later overload's signature in this body"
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

fn ambient_noise_text(index: usize) -> String {
    format!("export const noise_{index} = ProbeName;\n")
}

fn ambient_noise_rel(index: usize) -> String {
    format!("entry/src/main/ets/noise/noise_{index}.ets")
}

/// The two manifests [`SdkFixture::new`] ships before any builder runs (the
/// `` fixture's convention): the load publishes them as frozen inputs.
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
        config_digest: "h233-hover-declaration-scope-sdk".to_string(),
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
    assert_eq!(
        snapshot.known_paths().len(),
        noise + 2 + SKELETON_MANIFESTS.len(),
        "the table holds the page, the ambient declaration the preload published, \
         every unrelated published file, and the skeleton manifests"
    );
    (io, snapshot, page_uri)
}

/// An **SDK ambient** declaration is the case the old query paid for twice: the
/// declaration is SDK-owned, so `declaration_occurrences` re-asked the bare-name
/// question of every file of the table. Hover now answers the declaration set
/// without either sweep, and the answer stays the SDK surface's own.
#[test]
fn an_sdk_ambient_hover_does_not_sweep_the_table() {
    let (_small_io, small_snapshot, small_uri) = ambient_host(2);
    let position = position_of(AMBIENT_PAGE, "ProbeName", 0);
    let (small, small_loads, small_reads) = cost(&small_snapshot, || {
        hover(&small_snapshot, &small_uri, position)
    });
    let (small_definition, small_definition_loads, _) = cost(&small_snapshot, || {
        definitions(&small_snapshot, &small_uri, position)
    });

    let (_large_io, large_snapshot, large_uri) = ambient_host(40);
    let position = position_of(AMBIENT_PAGE, "ProbeName", 0);
    let (large, large_loads, large_reads) = cost(&large_snapshot, || {
        hover(&large_snapshot, &large_uri, position)
    });
    let (large_definition, large_definition_loads, _) = cost(&large_snapshot, || {
        definitions(&large_snapshot, &large_uri, position)
    });

    assert_eq!(
        (small_reads, large_reads),
        (0, 0),
        "hover reads no provider text at either table size"
    );
    assert_eq!(
        small_loads, large_loads,
        "hover's module loads must not grow with the number of unrelated \
         published files (3-entry table: {small_loads} loads, 41-entry table: \
         {large_loads} loads)"
    );
    assert_eq!(
        (small_definition_loads, large_definition_loads),
        (2, 2),
        "the declaration-set query itself loads the anchor document and the SDK \
         declaration the ambient index names — the  gate, re-measured here \
         as hover's control"
    );
    assert_eq!(
        large_loads, 4,
        "hover loads four files: the two the declaration-set query needs (the \
         anchor document and the SDK declaration) plus the two the SDK surface's \
         own projection reads to render that declaration; the 39 unrelated \
         published files add not one load"
    );
    assert_eq!(small, large, "the answer is the same at both table sizes");
    assert_eq!(
        small_definition, large_definition,
        "the control query answers the same at both table sizes"
    );
    let body = markdown(&large).expect("the ambient hover answers");
    assert_eq!(
        body,
        format!(
            "```ets\nconst ProbeName: number\n```\n\n{}\n\ntype: number",
            cross_file_declared_line(AMBIENT_DECL, "ProbeName", 0, "Probe.d.ts")
        ),
        "the SDK surface renders the declaration's own headline and the ambient \
         use's inferred type, exactly as before the narrowing"
    );
}

// -------------------------------------------------------------- boundary

/// **Shadowing**: the parameter `pick` of `shadow` is a different symbol from
/// the import binding, and the navigation identity rule still decides that —
/// `definition` answers the parameter's own token. The *query* must keep that
/// rule; the fix narrows where the declaration is read from, never which
/// declaration it is.
///
/// Hover reads the same lexical precedence as navigation, so both declaration
/// and use describe the shadowing parameter rather than the module import. The
/// narrowed query still reads only the anchor document and parses it once.
#[test]
fn a_shadowing_local_keeps_its_own_identity_without_a_table_walk() {
    let (_io, snapshot) = table(64);
    let uri = main_uri();
    // `pick` is the parameter's declaration token, its use.
    for occurrence in [2usize, 3] {
        let position = position_of(MAIN_TEXT, "pick", occurrence);
        let (answer, executed, reads) = cost(&snapshot, || hover(&snapshot, &uri, position));
        assert_eq!(
            (executed, reads),
            (1, 0),
            "the parameter's own document is all `pick` #{occurrence} loads over a \
             {} entry table",
            snapshot.known_paths().len()
        );
        assert_eq!(
            markdown(&answer).expect("the shadowing caret answers"),
            format!(
                "```ets\n(parameter) pick: string\n```\n\n{}",
                in_file_declared_line(MAIN_TEXT, "pick", 2)
            ),
            "the shadowing parameter answers `pick` #{occurrence}"
        );
        assert_eq!(
            answer.expect("a hover").range,
            Some(range_of(MAIN_TEXT, "pick", occurrence))
        );
        // The navigation layer still resolves the caret to the parameter: the
        // shadow's identity is the narrowed query's own answer, not the
        // import's.
        let control = definitions(&snapshot, &uri, position);
        assert_eq!(
            control
                .first()
                .expect("definition answers the parameter")
                .range,
            range_of(MAIN_TEXT, "pick", 2),
            "the shadowed parameter is the declaration navigation resolves"
        );
        assert_eq!(control.len(), 1, "the parameter stands alone");
    }
}

/// **UTF-16 columns**: a multi-byte unrelated file must not shift the projected
/// location. The declaration's position is measured in the *declaring* document
/// and projected through its own line index; the anchor's range in the anchor
/// document.
#[test]
fn positions_stay_utf16_correct_with_a_multibyte_table() {
    let io = register(0, LIB_TEXT);
    io.add_file(noise_path(0), "const \u{1f980} = 1;\n");
    io.add_file(noise_path(1), "const \u{4e2d}\u{6587} = '\u{1f980}';\n");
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
    let answer = hover(&snapshot, &uri, position_of(MAIN_TEXT, "pick", 0));
    let declared = position_of(LIB_TEXT, "pick", 0);
    assert_eq!(
        declared_line(markdown(&answer).expect("hover answers")),
        format!(
            "declared at line {}, character {} in lib.ets",
            declared.line, declared.character
        ),
        "the declaration's column is UTF-16 in its own document"
    );
    assert_eq!(
        answer.expect("a hover").range,
        Some(range_of(MAIN_TEXT, "pick", 0)),
        "the anchor range is UTF-16 in the anchor document"
    );
}

/// **Overlay**: an open document's text is authoritative over the published
/// input. The published `lib.ets` declares the three-signature group; the
/// overlay adds a fourth signature, so the fresh snapshot answers the new
/// declaration and the old snapshot keeps its own.
#[test]
fn an_open_overlay_is_authoritative_over_the_published_input() {
    let (_io, snapshot) = table_with(8, LIB_TEXT);
    let uri = main_uri();
    let position = position_of(MAIN_TEXT, "pick", 0);
    let before = hover(&snapshot, &uri, position);
    assert_eq!(
        declared_line(markdown(&before).expect("hover answers")),
        cross_file_declared_line(LIB_TEXT, "pick", 0, "lib.ets")
    );

    let edited = format!("{LIB_TEXT}export function pick(value: boolean): boolean;\n");
    let mut host = host_with(project(), register(8, LIB_TEXT));
    host.open(Document::from_path(
        main_uri(),
        Path::new(MAIN),
        1,
        MAIN_TEXT,
    ));
    let load = host.preload_project();
    assert!(load.report.failures.is_empty(), "{:?}", load.report);
    host.open(Document::from_path(
        lib_uri(),
        Path::new(LIB),
        2,
        edited.clone(),
    ));
    let fresh = host.snapshot();
    assert!(
        fresh.revision > snapshot.revision,
        "the overlay publishes a newer revision"
    );
    let newest = hover(&fresh, &uri, position);
    assert_eq!(
        declared_line(markdown(&newest).expect("hover answers over the overlay")),
        cross_file_declared_line(&edited, "pick", 0, "lib.ets"),
        "the fresh snapshot reads the overlay's declaration, projected through its \
         own line index"
    );
}

/// **A declaration hovered inside its own closed file**: `lib.ets` is a
/// published input, not an open document, and hover still answers from the
/// snapshot's input document with no provider read.
#[test]
fn a_closed_declaring_file_answers_its_own_declaration() {
    let (_io, snapshot) = table(64);
    let lib = lib_uri();
    let position = position_of(LIB_TEXT, "pick", 0);
    let (answer, executed, reads) = cost(&snapshot, || hover(&snapshot, &lib, position));
    assert_eq!(
        reads, 0,
        "a closed published input is read through the snapshot, never the provider"
    );
    assert_eq!(
        executed, 0,
        "a declaration of the anchor's own file builds no module graph"
    );
    let body = markdown(&answer).expect("the closed file's declaration answers");
    assert!(
        body.starts_with("```ets\nfunction pick\n```"),
        "the headline is the declaration's own: {body:?}"
    );
    assert_eq!(
        declared_line(body),
        in_file_declared_line(LIB_TEXT, "pick", 0),
        "a declaration in the anchor file carries no file-name clause"
    );
}

// ---------------------------------------------------------- failure/cleanup

/// **Failure**: an unresolved import binding keeps the import-statement hover it
/// has always answered, and it costs no table walk — the declaration-set query
/// answers the binding's own token without collecting its use sites.
#[test]
fn an_unresolved_import_keeps_its_import_statement_hover() {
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
    // `absent` is the import specifier, the use.
    let position = position_of(MISSING_TEXT, "absent", 1);
    let (answer, executed, reads) = cost(&snapshot, || hover(&snapshot, &uri, position));
    assert_eq!(
        reads, 0,
        "an unresolved binding answers without reading the provider"
    );
    assert!(
        executed <= 2,
        "the fallback never enumerates the table: {executed} loads over a {} entry \
         table",
        snapshot.known_paths().len()
    );
    let body = markdown(&answer).expect("an unresolved import still answers");
    assert_eq!(
        declared_line(body),
        in_file_declared_line(MISSING_TEXT, "absent", 0),
        "the binding token in the import statement is the declaration"
    );
    assert_eq!(
        answer.expect("a hover").range,
        Some(range_of(MISSING_TEXT, "absent", 1)),
        "the range still covers the identifier under the cursor"
    );
    assert_eq!(
        definitions(&snapshot, &uri, position)
            .first()
            .expect("definition answers the binding token")
            .range,
        range_of(MISSING_TEXT, "absent", 0),
        "definition agrees with hover about the unresolved binding"
    );
}

/// **Failure**: a position that names no identifier answers `None`, and an
/// unpublished input answers `None` too — fail closed, without probing the
/// provider (the honest empty answer, not a cheaper one).
#[test]
fn a_position_with_no_identifier_and_an_unpublished_input_answer_none() {
    let (io, snapshot) = table(4);
    let uri = main_uri();
    // The `return` keyword is a token, not an identifier.
    let keyword = position_of(MAIN_TEXT, "return", 0);
    let (answer, executed, reads) = cost(&snapshot, || hover(&snapshot, &uri, keyword));
    assert!(answer.is_none(), "a keyword is not a navigable identifier");
    assert_eq!((executed, reads), (0, 0), "the refusal pays nothing");

    // Nothing published this path: the provider holds it, but a query cannot
    // read, so the answer is `None` rather than a provider round-trip.
    io.add_file(ABSENT, LIB_TEXT);
    let (missing, executed, reads) = cost(&snapshot, || {
        hover(
            &snapshot,
            &path_to_uri(Path::new(ABSENT)),
            position_of(LIB_TEXT, "pick", 0),
        )
    });
    assert!(
        missing.is_none(),
        "an unpublished input has no document to answer from"
    );
    assert_eq!(
        (executed, reads),
        (0, 0),
        "the unpublished path is refused before any load or provider read"
    );
}

/// **Cleanup**: a repeated hover over one snapshot costs exactly what the first
/// one cost, and a **newer revision of the same host** — the declaring file
/// opened as an edited overlay — answers the new declaration while the snapshot
/// the caller already holds keeps answering its own. A stale answer is never
/// published into a newer revision.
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
    assert!(load.report.failures.is_empty(), "{:?}", load.report);
    let snapshot = host.snapshot();
    let uri = main_uri();
    let position = position_of(MAIN_TEXT, "pick", 0);
    let (first, first_loads, first_reads) = cost(&snapshot, || hover(&snapshot, &uri, position));
    assert!(first.is_some());
    let (again, again_loads, again_reads) = cost(&snapshot, || hover(&snapshot, &uri, position));
    assert_eq!(first, again, "a repeated hover answers the same body");
    assert_eq!(
        (again_loads, again_reads),
        (first_loads, first_reads),
        "a repeated hover pays exactly its own scope, no more"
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
    let newest = hover(&fresh, &uri, position);
    assert_eq!(
        declared_line(markdown(&newest).expect("the fresh hover answers")),
        cross_file_declared_line(&edited, "pick", 0, "lib.ets"),
        "the fresh snapshot answers the overlay's declaration"
    );
    assert_eq!(
        hover(&snapshot, &uri, position),
        first,
        "the old snapshot still answers its own revision"
    );
}
