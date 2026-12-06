//! The qualified type-name member rule, end to end.
//!
//! `window.abstract` written where `window.WindowStage` belongs is the report:
//! a qualified type name reads its members off the declaration its head names,
//! and a segment that container provably does not declare is
//! `Namespace 'window' has no exported member 'abstract'.` on the missing
//! segment's own token. The rule's unit-level boundaries (segment anchors,
//! nested relative heads) live beside it in
//! `analysis::ty::diagnostics::qualified`; this file pins the pipelines the
//! issue's acceptance criteria name:
//!
//! * **the real import chain** — a page importing `window` from a `@kit.*`
//!   barrel that default-imports it from an `api/@ohos.*` declaration, exactly
//!   the SDK shape `EntryAbility.ets` line 11 uses;
//! * **re-exported namespace members** — the other `api/@ohos.*` shape, where
//!   the namespace declares its members as `export { … }` rows re-exporting
//!   the same file's top-level declarations (`@ohos.file.fs`): the row's
//!   target resolves, and a member the rows do not name still reports;
//! * **profile agreement** — `syntax` stays clean, `semantic` and `full`
//!   report the same one diagnostic with the same anchor;
//! * **conservative degradation** — a valid member, a nested container, a
//!   member that is no container, and an unresolved import head all stay
//!   silent rather than being answered with a wrong code;
//! * **local containers and shadowing** — a namespace/enum declared by the
//!   checked file reports, and a same-named parameter does not hide the
//!   namespace the head resolves through;
//! * **overlay lifecycle** — an edit updates the report and closing the
//!   overlay returns to the published text.
//!
//! The fixture is hermetic: the SDK and the project are in-memory files read
//! through one [`MemLoaderIo`], and the snapshot is taken over the preloaded
//! project, so every assertion is about the frozen inputs rather than a live
//! installation.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use arkts_lsp::analysis::diagnostics::{Diagnostic, DiagnosticCode};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{FileId, FsLoaderIo, MemLoaderIo};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, TextRange, path_to_uri};
use arkts_lsp_test_support::deveco;

// ------------------------------------------------------------------ fixture

const ROOT: &str = "/qmd/project";
const ETS: &str = "/qmd/project/entry/src/main/ets";
const OH_MODULES: &str = "/qmd/project/oh_modules";
const PAGE: &str = "/qmd/project/entry/src/main/ets/EntryAbility.ets";

const SDK_ROOT: &str = "/qmd/sdk";
const SDK_PKG: &str = "/qmd/sdk/sdk-pkg.json";
const WINDOW_DTS: &str = "/qmd/sdk/openharmony/ets/api/@ohos.window.d.ts";
const KIT_DTS: &str = "/qmd/sdk/openharmony/ets/kits/@kit.ArkUI.d.ts";

/// The declaration `window` is published from: the real `@ohos.window` shape —
/// an ambient namespace published through `export default` — reduced to the
/// members these tests name.
const WINDOW_DTS_TEXT: &str = "\
declare namespace window {
  class WindowStage {}
  namespace inner {
    class Deep {}
  }
  function getLastWindow(ctx: number): WindowStage;
  const level: number;
}
export default window;
";

/// The kit barrel: a default import forwarded by a named re-export, which is
/// how the installed `@kit.ArkUI.d.ts` publishes `window`.
const KIT_DTS_TEXT: &str = "\
import window from '@ohos.window';
export { window };
";

/// The declaration `fs` is published from: the real `@ohos.file.fs` shape,
/// reduced to the members these tests name.
///
/// Unlike `@ohos.window`'s, this namespace declares no member of its own: its
/// members are `export { … }` rows that re-export declarations of the same
/// file's top-level scope (`declare function open` / `declare interface File`
/// sit beside the namespace, not inside it), and the namespace is published
/// through `export default`. `fileIo` also keeps one member declared in the
/// body itself (`namespace OpenMode`), so both halves of the surface are
/// exercised.
const FS_DTS: &str = "/qmd/sdk/openharmony/ets/api/@ohos.file.fs.d.ts";
const FS_DTS_TEXT: &str = "\
declare namespace fileIo {
  export { open };
  export { File };
  namespace OpenMode {
    const READ_ONLY = 0;
  }
}
declare function open(path: string): Promise<File>;
declare interface File {
  fd: number;
}
export default fileIo;
";

/// The kit barrel: the installed `@kit.CoreFileKit.d.ts` forwards the module's
/// default import under the name `fileIo`, which is how the same declaration
/// is reached by a **named** import.
const KIT_FS_DTS: &str = "/qmd/sdk/openharmony/ets/kits/@kit.CoreFileKit.d.ts";
const KIT_FS_DTS_TEXT: &str = "\
import fileIo from '@ohos.file.fs';
export { fileIo };
";

const SDK_PKG_TEXT: &str = "{\"data\":{\"apiVersion\":\"12\",\"platformVersion\":\"5.0.0\"}}\n";

/// The page the tests diagnose: `EntryAbility.ets` line 11's own shape — a
/// class member whose parameter carries the qualified annotation, with a body
/// (a member with an empty body owns no lowered body `Def`). `annotation` is
/// the one thing a test changes.
fn page_text(annotation: &str) -> String {
    format!(
        "import {{ window }} from '@kit.ArkUI';\n\
         export default class EntryAbility {{\n  \
           onWindowStageCreate(windowStage: {annotation}): void {{\n    \
             windowStage.loadContent('pages/Index');\n  }}\n}}\n"
    )
}

/// The page the fs tests diagnose: the issue's own shape — a **default**
/// import of the module, whose binding is the namespace the annotation's head
/// names. `annotation` is the one thing a test changes.
fn fs_page(annotation: &str) -> String {
    format!(
        "import fs from '@ohos.file.fs';\n\
         export function f(file: {annotation}): void {{}}\n"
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
            oh_modules_roots: vec![PathBuf::from(OH_MODULES)],
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        issues: Vec::new(),
        config_digest: "qualified-member-diagnostics".to_string(),
    })
}

/// The project and SDK every test shares: the two SDK declarations and a page
/// whose text is the caller's.
fn io_with(page: &str, extra: &[(&str, &str)]) -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, page)
        .add_file(WINDOW_DTS, WINDOW_DTS_TEXT)
        .add_file(KIT_DTS, KIT_DTS_TEXT)
        .add_file(SDK_PKG, SDK_PKG_TEXT);
    for (path, text) in extra {
        io.add_file(*path, *text);
    }
    io
}

/// The preloaded fixture with the page open as a document.
struct Fixture {
    host: AnalysisHost,
}

impl Fixture {
    fn new(page: &str) -> Fixture {
        Fixture::with_extra(page, &[])
    }

    fn with_extra(page: &str, extra: &[(&str, &str)]) -> Fixture {
        let io = io_with(page, extra);
        let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
        assert!(
            sdk.declaration_subroot().is_some(),
            "the fixture SDK exposes its declaration subroot"
        );
        let mut host = AnalysisHost::with_loader_io(project(), sdk, io);
        let load = host.preload_project();
        assert!(
            load.report.failures.is_empty(),
            "the fixture preload reports no failure: {:?}",
            load.report.failures
        );
        // Publish the page (and, through its import, the two SDK declarations)
        // as frozen inputs: the overlay tests need the published text to fall
        // back to once the document closes.
        let published = host.load_reachable(&[PathBuf::from(PAGE)]);
        assert!(
            published.failures.is_empty(),
            "the page and its import chain publish: {:?}",
            published.failures
        );
        host.open(Document::from_path(
            path_to_uri(Path::new(PAGE)),
            Path::new(PAGE),
            1,
            page,
        ));
        Fixture { host }
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }
}

/// `check::diagnostics` for the open page at `profile`.
fn page_diagnostics(fixture: &Fixture, profile: CheckProfile) -> Vec<Diagnostic> {
    let snapshot = fixture.snapshot();
    check_page(&snapshot, profile)
}

fn check_page(snapshot: &AnalysisSnapshot, profile: CheckProfile) -> Vec<Diagnostic> {
    check_page_at(snapshot, PAGE, profile)
}

/// [`check_page`] for a file other than the fixture page (the opt-in real-SDK
/// gate opens its probe documents in a temporary project).
fn check_page_at(
    snapshot: &AnalysisSnapshot,
    path: &str,
    profile: CheckProfile,
) -> Vec<Diagnostic> {
    let file_id: FileId = snapshot
        .file_id(&path_to_uri(Path::new(path)))
        .expect("the file is interned");
    check_diagnostics(snapshot, file_id, profile)
}

/// The TS 2694 reports of one run: what this file is about.
fn missing_member_reports(diagnostics: &[Diagnostic]) -> Vec<&Diagnostic> {
    diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code == DiagnosticCode::TypeNamespaceMemberMissing)
        .collect()
}

/// The exact range of the `occurrence`-th `needle` in `text`.
fn node_range(text: &str, needle: &str, occurrence: usize) -> TextRange {
    let mut from = 0usize;
    let mut found = None;
    for _ in 0..=occurrence {
        let start = text[from..].find(needle).expect("the needle is present") + from;
        found = Some(start);
        from = start + needle.len();
    }
    let start = found.expect("the needle is present") as u32;
    TextRange::new(start.into(), (start + needle.len() as u32).into())
}

/// The one TS 2694 report of a page that has exactly one, asserted positionally.
fn one_report(fixture: &Fixture, profile: CheckProfile, text: &str, member: &str) -> Diagnostic {
    let diagnostics = page_diagnostics(fixture, profile);
    let reports = missing_member_reports(&diagnostics);
    assert_eq!(
        reports.len(),
        1,
        "exactly one 2694 report expected, got {diagnostics:?}"
    );
    let report = reports[0].clone();
    assert_eq!(
        report.range,
        node_range(text, member, 0),
        "the anchor is the missing segment"
    );
    report
}

// ------------------------------------------------------------- SDK/kit chain

/// **Contract.** A member the kit-imported namespace provably does not declare
/// is TS 2694 on its own token, with the reference's message and anchor
/// (DevEco 26.0.0.851 / TS 4.9.5 strict: `Namespace 'window' has no exported
/// member 'abstract'.` on `abstract`, length 8).
#[test]
fn a_kit_namespace_reports_a_missing_member_on_its_own_segment() {
    let text = page_text("window.abstract");
    let fixture = Fixture::new(&text);
    let report = one_report(&fixture, CheckProfile::Full, &text, "abstract");
    assert_eq!(
        report.message,
        "Namespace 'window' has no exported member 'abstract'."
    );
    assert_eq!(report.code.number(), 2694);
}

/// **Contract.** A spaced spelling is one qualified type name to the parser, so
/// the anchor must still be `abstract` alone rather than the last segment by
/// length or the whole node.
#[test]
fn a_spaced_spelling_is_anchored_on_the_missing_segment() {
    let text = page_text("window . abstract");
    let fixture = Fixture::new(&text);
    let report = one_report(&fixture, CheckProfile::Full, &text, "abstract");
    assert_eq!(
        report.message,
        "Namespace 'window' has no exported member 'abstract'."
    );
}

/// **Contract.** The valid member, a nested container's valid member, and a
/// container reached through the import all report nothing.
#[test]
fn valid_kit_members_and_nested_containers_report_nothing() {
    for annotation in [
        "window.WindowStage",
        "window.inner.Deep",
        "window.WindowStage[]",
        "window.level",
    ] {
        let text = page_text(annotation);
        let fixture = Fixture::new(&text);
        let diagnostics = page_diagnostics(&fixture, CheckProfile::Full);
        assert!(
            missing_member_reports(&diagnostics).is_empty(),
            "{annotation} must not report: {diagnostics:?}"
        );
    }
}

/// **Contract.** A missing segment below an **imported** container names the
/// written container path, which for a nested namespace is the declared one.
#[test]
fn a_nested_container_through_the_import_reports_the_written_path() {
    let text = page_text("window.inner.missing");
    let fixture = Fixture::new(&text);
    let report = one_report(&fixture, CheckProfile::Full, &text, "missing");
    assert_eq!(
        report.message,
        "Namespace 'window.inner' has no exported member 'missing'."
    );
}

/// **Contract.** A present member that is no container of the rule (a class)
/// stops the walk: `window.WindowStage.missing` is the reference's 2713/2702
/// family, and reporting 2694 there would be a wrong code rather than a
/// missing one.
#[test]
fn a_present_non_container_member_keeps_the_walk_silent() {
    let text = page_text("window.WindowStage.missing");
    let fixture = Fixture::new(&text);
    let diagnostics = page_diagnostics(&fixture, CheckProfile::Full);
    assert!(
        missing_member_reports(&diagnostics).is_empty(),
        "a class member stops the walk: {diagnostics:?}"
    );
}

/// **Contract.** The head's namespace resolution is what this rule needs; an
/// import whose module does not resolve proves nothing, so the qualified name
/// stays silent and the import-resolution stage owns the report.
#[test]
fn an_unresolved_import_head_stays_silent() {
    let text = "import { ghost } from './nowhere';\n\
                export function f(value: ghost.missing): void {}\n";
    let fixture = Fixture::new(text);
    let diagnostics = page_diagnostics(&fixture, CheckProfile::Full);
    assert!(
        missing_member_reports(&diagnostics).is_empty(),
        "an unresolved head is not answered: {diagnostics:?}"
    );
}

/// **Contract.** An aliased import binding is the same container: the alias
/// resolves to the declaration the kit publishes, so a valid member reports
/// nothing and the alias itself is never mistaken for an unresolved head.
#[test]
fn an_aliased_import_binding_is_not_a_false_report() {
    let text = "import { window as w } from '@kit.ArkUI';\n\
                export function f(value: w.WindowStage): void {}\n";
    let fixture = Fixture::new(text);
    let diagnostics = page_diagnostics(&fixture, CheckProfile::Full);
    assert!(
        missing_member_reports(&diagnostics).is_empty(),
        "the alias reaches the same namespace: {diagnostics:?}"
    );
}

/// **Contract.** A whole-module head (`import * as all`) reports a member its
/// target's export table provably lacks, and stays silent when that table is
/// incomplete (`export *` falls through to a module the walk cannot enumerate):
/// an incomplete table cannot prove absence.
#[test]
fn a_whole_module_head_reports_only_from_a_complete_export_table() {
    const LIB: &str = "/qmd/project/entry/src/main/ets/lib.ets";
    const OTHER: &str = "/qmd/project/entry/src/main/ets/other.ets";
    let page = "import * as all from './lib';\n\
                export function f(value: all.Missing): void {}\n";

    let complete = Fixture::with_extra(
        page,
        &[(
            LIB,
            "export namespace Geometry {\n  export class Point {}\n}\n",
        )],
    );
    let report = one_report(&complete, CheckProfile::Full, page, "Missing");
    assert_eq!(
        report.message,
        "Namespace 'all' has no exported member 'Missing'."
    );

    let incomplete = Fixture::with_extra(
        page,
        &[
            (LIB, "export * from './other';\n"),
            (OTHER, "export class Point {}\n"),
        ],
    );
    let diagnostics = page_diagnostics(&incomplete, CheckProfile::Full);
    assert!(
        missing_member_reports(&diagnostics).is_empty(),
        "an `export *` table cannot prove absence: {diagnostics:?}"
    );
}

// ------------------------------------------------- re-exported namespace members

/// **Contract.** A default-imported namespace may publish its members as
/// `export { … }` rows that re-export the *enclosing file's* declarations (the
/// `@ohos.file.fs` shape: `fs.File` where `File` is a top-level
/// `declare interface` beside `declare namespace fileIo`). Such a row makes
/// the name a member of the namespace, so `fs.File` must not report — the
/// missing-member rule must read the row's target, not stop at the row.
#[test]
fn a_default_imported_namespace_resolves_a_reexported_member() {
    let text = fs_page("fs.File");
    let fixture = Fixture::with_extra(&text, &[(FS_DTS, FS_DTS_TEXT)]);
    let diagnostics = page_diagnostics(&fixture, CheckProfile::Full);
    assert!(
        missing_member_reports(&diagnostics).is_empty(),
        "a re-exported member is present: {diagnostics:?}"
    );
}

/// **Contract.** The named-import route to the same declaration — the
/// installed `@kit.CoreFileKit` barrel forwarding the default import under
/// `fileIo` — resolves identically, so the fix belongs to the namespace's
/// member surface rather than to one binding shape.
#[test]
fn a_named_import_of_the_namespace_resolves_the_same_member() {
    let text = "import { fileIo } from '@kit.CoreFileKit';\n\
                export function f(file: fileIo.File): void {}\n";
    let fixture = Fixture::with_extra(
        text,
        &[(FS_DTS, FS_DTS_TEXT), (KIT_FS_DTS, KIT_FS_DTS_TEXT)],
    );
    let diagnostics = page_diagnostics(&fixture, CheckProfile::Full);
    assert!(
        missing_member_reports(&diagnostics).is_empty(),
        "the kit barrel reaches the same namespace: {diagnostics:?}"
    );
}

/// **Contract.** Reading the rows must not turn the rule off: a member the
/// namespace neither declares in its body nor re-exports is still TS 2694 on
/// its own segment.
#[test]
fn a_default_imported_namespace_still_reports_a_missing_member() {
    let text = fs_page("fs.Missing");
    let fixture = Fixture::with_extra(&text, &[(FS_DTS, FS_DTS_TEXT)]);
    let report = one_report(&fixture, CheckProfile::Full, &text, "Missing");
    assert_eq!(
        report.message,
        "Namespace 'fs' has no exported member 'Missing'."
    );
    assert_eq!(report.code.number(), 2694);
}

/// **Contract.** The two halves of one surface behave the same: a member
/// declared in the namespace body (`namespace OpenMode`) and its own member
/// resolve, while a missing member below it reports against the written
/// container path.
#[test]
fn a_body_declared_container_and_a_reexported_member_agree() {
    let resolving = fs_page("fs.OpenMode.READ_ONLY");
    let fixture = Fixture::with_extra(&resolving, &[(FS_DTS, FS_DTS_TEXT)]);
    let diagnostics = page_diagnostics(&fixture, CheckProfile::Full);
    assert!(
        missing_member_reports(&diagnostics).is_empty(),
        "the body-declared container resolves: {diagnostics:?}"
    );

    let text = fs_page("fs.OpenMode.MISSING");
    let fixture = Fixture::with_extra(&text, &[(FS_DTS, FS_DTS_TEXT)]);
    let report = one_report(&fixture, CheckProfile::Full, &text, "MISSING");
    assert_eq!(
        report.message,
        "Namespace 'fs.OpenMode' has no exported member 'MISSING'."
    );
}

/// **Contract.** A row publishes the name it **writes**: an alias
/// (`export { File as FsFile }`) publishes `FsFile` alone — so the pre-alias
/// name stays absent and reports — and an entry-level `type` modifier
/// (`export { type Stat }`) is not part of the name it precedes.
#[test]
fn a_row_publishes_the_name_it_writes() {
    const ROW_DTS: &str = "/qmd/sdk/openharmony/ets/api/@ohos.filerow.d.ts";
    const ROW_DTS_TEXT: &str = "\
declare namespace fileIo {
  export { File as FsFile };
  export { type Stat };
}
declare interface File {
  fd: number;
}
declare interface Stat {
  size: number;
}
export default fileIo;
";
    let resolving = "import fs from '@ohos.filerow';\n\
                     export function f(file: fs.FsFile, size: fs.Stat): void {}\n";
    let fixture = Fixture::with_extra(resolving, &[(ROW_DTS, ROW_DTS_TEXT)]);
    let diagnostics = page_diagnostics(&fixture, CheckProfile::Full);
    assert!(
        missing_member_reports(&diagnostics).is_empty(),
        "the written names resolve: {diagnostics:?}"
    );

    let text = "import fs from '@ohos.filerow';\n\
                export function f(file: fs.File): void {}\n";
    let fixture = Fixture::with_extra(text, &[(ROW_DTS, ROW_DTS_TEXT)]);
    let report = one_report(&fixture, CheckProfile::Full, text, "File");
    assert_eq!(
        report.message,
        "Namespace 'fs' has no exported member 'File'."
    );
}

/// **Contract.** A row whose target the file scope cannot answer still names a
/// member: the row *is* the assertion, so it must not become a missing member.
/// A name neither a row nor the body names is still reported, so the fallback
/// does not turn the rule off.
#[test]
fn a_row_with_no_target_still_names_a_member() {
    const GHOST_DTS: &str = "/qmd/sdk/openharmony/ets/api/@ohos.fileghost.d.ts";
    const GHOST_DTS_TEXT: &str = "\
declare namespace fileIo {
  export { Ghost };
}
export default fileIo;
";
    let quiet = "import fs from '@ohos.fileghost';\n\
                 export function f(ghost: fs.Ghost): void {}\n";
    let fixture = Fixture::with_extra(quiet, &[(GHOST_DTS, GHOST_DTS_TEXT)]);
    let diagnostics = page_diagnostics(&fixture, CheckProfile::Full);
    assert!(
        missing_member_reports(&diagnostics).is_empty(),
        "a row names its member whatever it resolves to: {diagnostics:?}"
    );

    let text = "import fs from '@ohos.fileghost';\n\
                export function f(ghost: fs.Missing): void {}\n";
    let fixture = Fixture::with_extra(text, &[(GHOST_DTS, GHOST_DTS_TEXT)]);
    let report = one_report(&fixture, CheckProfile::Full, text, "Missing");
    assert_eq!(
        report.message,
        "Namespace 'fs' has no exported member 'Missing'."
    );
}

// -------------------------------------------------------------- profile gate

/// **Contract.** `syntax` reports no type diagnostic at all, `semantic` and
/// `full` report the same one — same code, message and anchor — so the profile
/// gates rather than changes the answer.
#[test]
fn the_profiles_agree_on_the_report() {
    let text = page_text("window.abstract");
    let fixture = Fixture::new(&text);
    let syntax = page_diagnostics(&fixture, CheckProfile::SyntaxOnly);
    assert!(
        missing_member_reports(&syntax).is_empty(),
        "the syntax profile has no type stage: {syntax:?}"
    );
    let semantic = one_report(&fixture, CheckProfile::Semantic, &text, "abstract");
    let full = one_report(&fixture, CheckProfile::Full, &text, "abstract");
    assert_eq!(semantic, full, "semantic and full agree exactly");
}

// ------------------------------------------------------------ local containers

/// **Contract.** A namespace the checked file declares is a container of the
/// rule, and a same-named **parameter** does not hide it: the head of a
/// qualified name resolves in the namespace meaning, so the outer namespace
/// still answers (probed against DevEco 26.0.0.851 / TS 4.9.5 strict).
#[test]
fn a_local_namespace_reports_and_a_shadowing_parameter_does_not_hide_it() {
    let text = "namespace Geometry {\n  export class Point {}\n}\n\
                export function f(Geometry: number, value: Geometry.missing): void {}\n";
    let fixture = Fixture::new(text);
    let report = one_report(&fixture, CheckProfile::Full, text, "missing");
    assert_eq!(
        report.message,
        "Namespace 'Geometry' has no exported member 'missing'."
    );
}

/// **Contract.** A local enum is a container and a local **value** member read
/// in a type position is not: `E.Missing` reports, `N.level` — present, but a
/// value — stays silent (`N.level` is the reference's 2749 family).
#[test]
fn an_enum_member_reports_and_a_value_member_stays_silent() {
    let reporting = "enum E { Member }\nexport function f(value: E.Missing): void {}\n";
    let fixture = Fixture::new(reporting);
    let report = one_report(&fixture, CheckProfile::Full, reporting, "Missing");
    assert_eq!(
        report.message,
        "Namespace 'E' has no exported member 'Missing'."
    );

    let silent = "namespace N {\n  export const level: number = 1;\n}\n\
                  export function f(value: N.level): void {}\n";
    let fixture = Fixture::new(silent);
    let diagnostics = page_diagnostics(&fixture, CheckProfile::Full);
    assert!(
        missing_member_reports(&diagnostics).is_empty(),
        "a value member is not a namespace member: {diagnostics:?}"
    );
}

// ----------------------------------------------------------- overlay updates

/// **Contract.** The report follows the overlay: the published text reports,
/// the overlay's fix removes it, an edit re-introduces it, and closing the
/// overlay returns to the published text.
#[test]
fn an_overlay_edit_and_its_close_update_the_report() {
    let published = page_text("window.abstract");
    let fixed = page_text("window.WindowStage");
    let mut host = Fixture::new(&published).host;
    let page_uri = path_to_uri(Path::new(PAGE));

    let snapshot = host.snapshot();
    assert_eq!(
        missing_member_reports(&check_page(&snapshot, CheckProfile::Full)).len(),
        1,
        "the published text reports"
    );

    let change = |text: &str| lsp_types::TextDocumentContentChangeEvent {
        range: None,
        range_length: None,
        text: text.to_string(),
    };
    host.change(&page_uri, 2, &[change(&fixed)])
        .expect("the overlay edit applies");
    let snapshot = host.snapshot();
    let after_fix = check_page(&snapshot, CheckProfile::Full);
    assert!(
        missing_member_reports(&after_fix).is_empty(),
        "the fixed overlay reports nothing: {after_fix:?}"
    );

    host.change(&page_uri, 3, &[change(&published)])
        .expect("the overlay edit applies");
    let snapshot = host.snapshot();
    let edited = check_page(&snapshot, CheckProfile::Full);
    assert_eq!(
        missing_member_reports(&edited).len(),
        1,
        "the edited overlay reports again: {edited:?}"
    );

    assert!(host.close(&page_uri), "the page closes");
    let snapshot = host.snapshot();
    assert!(
        snapshot.document(&page_uri).is_none(),
        "the overlay is gone; the published text is the input"
    );
    let closed = check_page(&snapshot, CheckProfile::Full);
    assert_eq!(
        missing_member_reports(&closed).len(),
        1,
        "the published text reports after the close: {closed:?}"
    );
}

// ------------------------------------------------------- the installed SDK

/// **Opt-in real-SDK gate** (`HAPX_DEVECO_ROOT`, the convention
/// `real_sdk_e2e.rs` documents; unset is a skip). The issue's own declaration
/// chain — `import { window } from '@kit.ArkUI'` into the installed
/// `@ohos.window` — is asked the same question the hermetic fixture asks: the
/// missing member reports TS 2694 on `abstract` with the reference's message,
/// and the valid member reports nothing. This is what makes the claim
/// reproducible against a real installation rather than only against the
/// in-memory declaration.
#[test]
fn the_installed_sdk_reports_the_issue_and_not_the_valid_member() {
    let Some(contents) = deveco::opt_in_root_or_skip("the qualified-member report") else {
        return;
    };
    let platform = contents
        .platform_dir()
        .unwrap_or_else(|reason| panic!("the opted-in DevEco root is invalid: {reason}"));
    eprintln!("HAPX_DEVECO_ROOT -> {}", platform.display());

    let temp = tempfile::tempdir().expect("a temporary project");
    // The source-root registry canonicalizes its roots, so the project is built
    // over the canonical path too: on macOS a `tempdir` lives under the
    // `/var` -> `/private/var` symlink, and a document opened under the
    // uncanonicalized spelling would sit outside the registered root.
    let root = temp
        .path()
        .canonicalize()
        .expect("the temporary root resolves");
    let ets = root.join("entry/src/main/ets");
    std::fs::create_dir_all(&ets).expect("the source root");
    let project = Arc::new(ProjectModel {
        effective: Default::default(),
        root: root.clone(),
        workspace_uri: path_to_uri(&root),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: root.join("entry"),
            source_root: ets.clone(),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        issues: Vec::new(),
        config_digest: "qualified-member-real-sdk".to_string(),
    });
    let io = Arc::new(FsLoaderIo);
    let sdk = Arc::new(SdkModel::load(io.as_ref(), platform));
    assert!(
        sdk.declaration_subroot().is_some(),
        "the installed SDK publishes its declaration subroot"
    );
    let mut host = AnalysisHost::with_loader_io(project, sdk, io);

    // The probes are **files of the project**, not overlay-only documents: the
    // server's preload publishes a project's check targets and their import
    // closure, so the installed `@kit.ArkUI`/`@ohos.window` declarations are
    // frozen inputs by the time the rule asks (a query performs no provider
    // read of its own). An overlay-only probe would leave the closure
    // unpublished and silence the rule for a reason that has nothing to do
    // with the SDK — the same preload the hermetic fixture performs.
    let mut probes = Vec::new();
    for (index, annotation) in ["window.abstract", "window.WindowStage"]
        .into_iter()
        .enumerate()
    {
        let path = ets.join(format!("Probe{index}.ets"));
        let text = page_text(annotation);
        std::fs::write(&path, &text).expect("the probe source");
        probes.push((annotation, path, text));
    }
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the temporary project preloads without failure: {:?}",
        load.report.failures
    );

    for (annotation, path, text) in probes {
        let path = path.to_string_lossy().into_owned();
        host.open(Document::from_path(
            path_to_uri(Path::new(&path)),
            Path::new(&path),
            1,
            text.clone(),
        ));
        let snapshot = host.snapshot();
        let diagnostics = check_page_at(&snapshot, &path, CheckProfile::Full);
        let reports = missing_member_reports(&diagnostics);
        eprintln!("{annotation} -> {reports:#?}");
        if annotation == "window.abstract" {
            assert_eq!(reports.len(), 1, "one TS 2694 report: {diagnostics:?}");
            assert_eq!(
                reports[0].message,
                "Namespace 'window' has no exported member 'abstract'."
            );
            assert_eq!(
                reports[0].range,
                node_range(&text, "abstract", 0),
                "the anchor is the missing segment"
            );
        } else {
            assert!(
                reports.is_empty(),
                "the valid member reports nothing: {diagnostics:?}"
            );
        }
    }
}
