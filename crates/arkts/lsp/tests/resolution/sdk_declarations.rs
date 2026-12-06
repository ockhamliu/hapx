//! SDK-owned declarations are **read-only analysis inputs, not diagnostic
//! targets** (see `docs/arkts-lsp-design.md`, roadmap
//! `R5-CHECK-SYNTAX`).
//!
//! The rule these tests pin has two halves, and both are asserted here so
//! neither can be mistaken for the other:
//!
//! * **publication** — a `.d.ts`/`.d.ets` file below the SDK's declaration
//!   subroot is excluded from `textDocument/diagnostic` and
//!   `workspace/diagnostic`, whatever its text says. The pull report stays a
//!   *full* report with an empty `items` list on the first request and answers
//!   `Unchanged` on a repeat, so an editor sees a clean file and can clear
//!   whatever it published before;
//! * **analysis** — the same file is still opened, parsed, indexed and
//!   queryable. Its document exists in the snapshot, its outline is projected,
//!   definition/hover/references answer from it (and into it), and opening or
//!   closing it changes no navigation answer. Silencing it by refusing the
//!   `didOpen` or dropping the document would fail these assertions.
//!
//! The SDK fixture's declaration text is deliberately **diagnosable** — it
//! holds a duplicate class member and an explicit `any` — and the same text is
//! placed in a project-local `.d.ts`, which must keep producing diagnostics.
//! That is what makes the SDK report's emptiness a statement about ownership
//! rather than about the text being clean: a filter keyed on the extension, or
//! on "declaration files", would silence the project file too and fail here.
//!
//! Finally, the ownership predicate itself is exercised over the spellings a
//! real client sends: percent-encoded URIs (spaces), non-canonical `.`/`..`
//! segments, and a symlinked SDK root. Ownership is a *lexical* claim over the
//! declaration subroot and the canonical spelling the model recorded at build
//! time ([`SdkModel::owns_declaration_file`]) — the two directions the model
//! can know without reading the filesystem during a request. A spelling that
//! resolves through a symlink the model was never told about is a different
//! path identity for the whole crate (URIs are interned verbatim, see
//! `tests/database/uri_identity.rs`), so it is deliberately not claimed here.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::definition::definitions;
use arkts_lsp::features::diagnostics::{
    document_diagnostics, internal_diagnostics, is_sdk_owned_document, workspace_report_once,
};
use arkts_lsp::features::document_symbols;
use arkts_lsp::features::hover::hover;
use arkts_lsp::features::references::references;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::{SdkArea, SdkModel};
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::{position_of, range_of};
#[cfg(unix)]
use arkts_lsp_test_support::fixtures::copy_dir;
use arkts_lsp_test_support::sdk_fixture::SdkFixture;

/// The SDK declaration every test inspects, relative to the SDK root: a plain
/// `api/@ohos.*` module declaration (not one of the three ambient areas), so
/// the tests also cover the "SDK-owned without being an ambient global" case.
const DECLARATION_REL: &str = "openharmony/ets/api/@ohos.probe.d.ts";

/// The project's own declaration file, relative to the project root. Same text
/// as the SDK one: only its ownership differs.
const PROJECT_DECLARATION_REL: &str = "entry/src/main/ets/pages/local.d.ts";

/// A **diagnosable** declaration body, used for both files:
///
/// * `declare class Dup { x: number; x: string; }` — a real duplicate member
///   (TS 2300, code 3005, from the binder) in every language mode;
/// * `declare const unsafeValue: any = 1;` — the ArkTS explicit-`any`
///   restriction (7001), a declaration-file diagnostic the *project* half
///   keeps.
const DIAGNOSABLE_DECLARATION: &str = "\
export declare const probe: number;
declare class Dup {
  x: number;
  x: string;
}
declare const unsafeValue: any = 1;
";

/// The project page: one import of the SDK declaration and one use site, so
/// definition/hover/references have an SDK answer to give.
const PAGE_REL: &str = "entry/src/main/ets/pages/Index.ets";
const PAGE: &str = "import { probe } from '@ohos.probe';\nconst total = probe;\n";

/// The three roots one hermetic session needs, plus the recording provider the
/// SDK model and the host share.
struct Session {
    host: AnalysisHost,
    /// Kept alive so the materialized tree outlives every path in the session.
    materialized: arkts_lsp_test_support::sdk_fixture::Materialized,
    io: Arc<MemLoaderIo>,
}

impl Session {
    /// Materialize the fixture (project discovery reads the manifests from
    /// disk) and hand every source read to the recording provider, so the
    /// provider's call log is the session's whole IO history.
    fn start(sdk_declaration: &str, project_declaration: Option<&str>) -> Session {
        let mut fixture = SdkFixture::new()
            .sdk_file(DECLARATION_REL, sdk_declaration)
            .project_file(PAGE_REL, PAGE);
        if let Some(text) = project_declaration {
            fixture = fixture.project_file(PROJECT_DECLARATION_REL, text);
        }
        let materialized = fixture.materialize().expect("the fixture materializes");
        let io = materialized.mem_io();
        let project = Arc::new(
            ProjectModel::discover_with_error(&materialized.project_root)
                .expect("the fixture project discovers"),
        );
        let sdk = Arc::new(SdkModel::load(io.as_ref(), materialized.sdk_root.clone()));
        let mut host = AnalysisHost::with_loader_io(project, sdk, io.clone());
        let load = host.preload_project();
        assert!(
            load.report.failures.is_empty(),
            "the hermetic fixture preloads without failures: {:?}",
            load.report.failures
        );
        Session {
            host,
            materialized,
            io,
        }
    }

    fn declaration_path(&self) -> PathBuf {
        self.materialized.sdk_path(DECLARATION_REL)
    }

    fn project_declaration_path(&self) -> PathBuf {
        self.materialized.path(PROJECT_DECLARATION_REL)
    }

    fn page_path(&self) -> PathBuf {
        self.materialized.path(PAGE_REL)
    }

    /// Open the project-local declaration and answer its URI.
    fn open_project_declaration(&mut self) -> String {
        let path = self.project_declaration_path();
        let uri = path_to_uri(&path);
        let text = std::fs::read_to_string(&path).expect("the project declaration text");
        self.host
            .open(Document::from_path(uri.clone(), &path, 1, &text));
        uri
    }

    /// Open the page and the declaration, returning the two URIs.
    fn open_page_and_declaration(&mut self) -> (String, String) {
        let page = self.page_path();
        let declaration = self.declaration_path();
        let (page_uri, declaration_uri) = (path_to_uri(&page), path_to_uri(&declaration));
        let page_text = PAGE.to_string();
        self.host
            .open(Document::from_path(page_uri.clone(), &page, 1, &page_text));
        let text = std::fs::read_to_string(&declaration).expect("the declaration text");
        self.host.open(Document::from_path(
            declaration_uri.clone(),
            &declaration,
            1,
            &text,
        ));
        (page_uri, declaration_uri)
    }
}

/// The SDK declaration is excluded from the pull report; the **same text** in a
/// project-local declaration is not.
#[test]
fn an_sdk_declaration_publishes_nothing_while_a_project_declaration_still_diagnoses() {
    let mut session = Session::start(DIAGNOSABLE_DECLARATION, Some(DIAGNOSABLE_DECLARATION));
    let (_, declaration_uri) = session.open_page_and_declaration();
    let project_uri = session.open_project_declaration();
    let snapshot = session.host.snapshot();

    // Ownership: the SDK path is owned, the project path is not, and the answer
    // is the model's, not a path layout re-spelled here.
    assert!(
        snapshot
            .sdk
            .owns_declaration_file(&session.declaration_path())
    );
    assert!(
        !snapshot
            .sdk
            .owns_declaration_file(&session.project_declaration_path())
    );
    assert!(is_sdk_owned_document(&snapshot, &declaration_uri));
    assert!(!is_sdk_owned_document(&snapshot, &project_uri));

    // Publication: this is a *full* report with an empty item list, not an
    // "unchanged" answer and not a missing document.
    let (id, diagnostics) = document_diagnostics(&snapshot, &declaration_uri, None);
    assert!(
        id.is_some(),
        "the first pull of an SDK declaration answers a result id"
    );
    assert!(
        diagnostics.is_empty(),
        "an SDK declaration publishes no diagnostics: {diagnostics:?}"
    );
    let (id_for_project, project_diagnostics) = document_diagnostics(&snapshot, &project_uri, None);
    assert!(id_for_project.is_some());
    assert!(
        !project_diagnostics.is_empty(),
        "the project's own declaration must still diagnose (code 3005 and 7001): {:?}",
        internal_diagnostics(&snapshot, &project_uri)
    );
    assert!(
        project_diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == Some(lsp_types::NumberOrString::Number(3005))),
        "the duplicate member is reported for the project declaration: {project_diagnostics:?}"
    );

    // Analysis: the SDK document is really in the snapshot, parsed and
    // outlined — the silence is publication, not a dropped didOpen.
    assert!(
        snapshot.document(&declaration_uri).is_some(),
        "the SDK declaration is an open document"
    );
    assert!(snapshot.file_id(&declaration_uri).is_some());
    let symbols = document_symbols(&snapshot, &declaration_uri).expect("the SDK outline");
    assert!(
        symbols.iter().any(|symbol| symbol.name == "probe"),
        "the SDK declaration's outline projects its own names: {symbols:?}"
    );
    assert!(
        symbols.iter().any(|symbol| symbol.name == "Dup"),
        "the SDK declaration's outline projects its classes too: {symbols:?}"
    );
}

/// A repeat pull is the protocol's `Unchanged`; a stale id is a full report
/// again, so an editor holding a report from an older policy can be corrected.
#[test]
fn repeated_pulls_answer_unchanged_and_a_stale_id_answers_again() {
    let mut session = Session::start(DIAGNOSABLE_DECLARATION, None);
    let (_, declaration_uri) = session.open_page_and_declaration();
    let snapshot = session.host.snapshot();

    let (id, diagnostics) = document_diagnostics(&snapshot, &declaration_uri, None);
    let id = id.expect("a result id");
    assert!(diagnostics.is_empty());

    // The same id comes back unchanged while the inputs do not move.
    assert_eq!(
        document_diagnostics(&snapshot, &declaration_uri, None).0,
        Some(id.clone()),
        "the id is stable within one revision"
    );
    // A matching previous id short-circuits to (None, empty) — the unchanged
    // report, with no analysis run.
    let reads_before = session.io.read_count();
    let (unchanged, diagnostics) = document_diagnostics(&snapshot, &declaration_uri, Some(&id));
    assert_eq!(unchanged, None, "a matching id answers `Unchanged`");
    assert!(diagnostics.is_empty());
    assert_eq!(
        session.io.read_count(),
        reads_before,
        "an unchanged pull reads nothing"
    );

    // A stale id (an older server, an older policy) is a full report again.
    let (stale_id, diagnostics) = document_diagnostics(&snapshot, &declaration_uri, Some("stale"));
    assert_eq!(stale_id, Some(id));
    assert!(diagnostics.is_empty());
}

/// The workspace pull report never carries an SDK red line, and the project
/// document beside it keeps its own.
#[test]
fn workspace_diagnostics_never_publish_an_sdk_declaration_diagnostic() {
    let mut session = Session::start(DIAGNOSABLE_DECLARATION, Some(DIAGNOSABLE_DECLARATION));
    let (page_uri, declaration_uri) = session.open_page_and_declaration();
    let project_uri = session.open_project_declaration();
    let snapshot = session.host.snapshot();

    let report = workspace_report_once(&snapshot, &[], &[]);
    let by_uri: std::collections::BTreeMap<String, Vec<lsp_types::Diagnostic>> = report
        .reports
        .iter()
        .map(|item| match item {
            lsp_types::WorkspaceDocumentDiagnosticReport::Full(full) => (
                full.uri.to_string(),
                full.full_document_diagnostic_report.items.clone(),
            ),
            lsp_types::WorkspaceDocumentDiagnosticReport::Unchanged(unchanged) => {
                (unchanged.uri.to_string(), Vec::new())
            }
        })
        .collect();
    assert!(
        by_uri.contains_key(&declaration_uri),
        "the open SDK declaration is still reported as a document: {:?}",
        by_uri.keys().collect::<Vec<_>>()
    );
    assert!(
        by_uri[&declaration_uri].is_empty(),
        "the SDK declaration carries no workspace diagnostics: {:?}",
        by_uri[&declaration_uri]
    );
    assert!(
        !by_uri[&project_uri].is_empty(),
        "the project declaration keeps its workspace diagnostics"
    );
    assert!(by_uri.contains_key(&page_uri));
}

/// Opening and closing the SDK declaration changes no navigation answer, and
/// the SDK file itself is navigable while it is open.
#[test]
fn open_and_close_of_an_sdk_declaration_change_no_navigation_answer() {
    let mut session = Session::start(DIAGNOSABLE_DECLARATION, None);
    let page = session.page_path();
    let page_uri = path_to_uri(&page);
    session
        .host
        .open(Document::from_path(page_uri.clone(), &page, 1, PAGE));

    // Occurrence 1 is the name inside the `@ohos.probe` specifier; the use
    // site is occurrence 2.
    let at_use = position_of(PAGE, "probe", 2);
    let at_import = position_of(PAGE, "probe", 0);
    let before = (
        definitions(&session.host.snapshot(), &page_uri, at_use),
        definitions(&session.host.snapshot(), &page_uri, at_import),
        references(&session.host.snapshot(), &page_uri, at_use, true),
        hover(&session.host.snapshot(), &page_uri, at_use).expect("hover before"),
    );
    assert_eq!(
        before.0.len(),
        1,
        "the use site resolves into the SDK declaration: {:?}",
        before.0
    );
    assert_eq!(
        before.0[0].uri.as_str(),
        path_to_uri(&session.declaration_path()),
        "the definition answer is the declaring file"
    );

    // Open the declaration (the editor followed the definition) and query
    // *inside* it: the file is parsed and indexed like any other.
    let (_, declaration_uri) = session.open_page_and_declaration();
    let snapshot = session.host.snapshot();
    let declaration_text = std::fs::read_to_string(session.declaration_path()).expect("text");
    let inside = position_of(&declaration_text, "probe", 0);
    let declaration_symbols = definitions(&snapshot, &declaration_uri, inside);
    assert_eq!(
        declaration_symbols.as_slice(),
        [lsp_types::Location::new(
            lsp_types::Uri::from_str(&declaration_uri).expect("a URI"),
            range_of(&declaration_text, "probe", 0)
        )],
        "definition inside the SDK declaration answers its own token"
    );
    let markdown = match hover(&snapshot, &declaration_uri, inside)
        .expect("hover inside")
        .contents
    {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => panic!("markdown hover expected, got {other:?}"),
    };
    assert!(
        markdown.contains("probe"),
        "hover inside the SDK declaration renders its declaration: {markdown:?}"
    );
    assert!(
        references(&snapshot, &declaration_uri, inside, true)
            .iter()
            .any(|location| location.uri.as_str() == page_uri),
        "references from inside the SDK declaration reach the project use site"
    );

    // While open, the page's answers are identical to the closed-file answers.
    assert_eq!(
        (
            definitions(&snapshot, &page_uri, at_use),
            definitions(&snapshot, &page_uri, at_import),
            references(&snapshot, &page_uri, at_use, true),
            hover(&snapshot, &page_uri, at_use).expect("hover while open"),
        ),
        before,
        "opening the declaration must not change the page's answers"
    );

    // ...and closing it restores the same answers once more.
    assert!(session.host.close(&declaration_uri));
    let after_close = session.host.snapshot();
    assert_eq!(
        (
            definitions(&after_close, &page_uri, at_use),
            definitions(&after_close, &page_uri, at_import),
            references(&after_close, &page_uri, at_use, true),
            hover(&after_close, &page_uri, at_use).expect("hover after close"),
        ),
        before,
        "closing the declaration must not change the page's answers"
    );
}

/// The diagnosis and the ownership answer are the same for `.d.ts` and `.d.ets`
/// and depend on the **root**, not on the extension: a declaration outside the
/// SDK tree is never silenced.
#[test]
fn ownership_is_about_the_sdk_root_not_the_extension() {
    let mut session = Session::start(DIAGNOSABLE_DECLARATION, Some(DIAGNOSABLE_DECLARATION));
    // A second project declaration with the `.d.ets` suffix.
    let extra_rel = "entry/src/main/ets/pages/local.d.ets";
    std::fs::write(
        session.materialized.path(extra_rel),
        DIAGNOSABLE_DECLARATION,
    )
    .expect("write the .d.ets declaration");
    let extra = session.materialized.path(extra_rel);
    let extra_uri = path_to_uri(&extra);
    let text = std::fs::read_to_string(&extra).expect("text");
    session
        .host
        .open(Document::from_path(extra_uri.clone(), &extra, 1, &text));

    let (_, declaration_uri) = session.open_page_and_declaration();
    let snapshot = session.host.snapshot();

    assert!(!snapshot.sdk.owns_declaration_file(&extra));
    assert!(
        !document_diagnostics(&snapshot, &extra_uri, None)
            .1
            .is_empty(),
        "a project `.d.ets` declaration keeps its diagnostics"
    );
    assert!(
        document_diagnostics(&snapshot, &declaration_uri, None)
            .1
            .is_empty(),
        "the SDK declaration publishes nothing"
    );

    // The SDK root's own **non-declaration** files are not owned either: a
    // `.ets` file dropped into the declaration tree is not a declaration, so
    // the suffix test is part of the predicate rather than a caller's habit.
    let stray = session
        .materialized
        .sdk_path("openharmony/ets/api/stray.ets");
    assert!(
        !snapshot.sdk.owns_declaration_file(&stray),
        "a non-declaration file inside the SDK root is not an SDK declaration"
    );
    assert!(
        snapshot.sdk.owns_declaration_path(&stray),
        "...though it is still inside the SDK's declaration tree"
    );
}

/// Ownership survives the spellings a client actually sends: percent-encoded
/// URIs (spaces), `.`/`..` segments, and a symlinked SDK root.
///
/// The symlink half is the model's **build-time** canonical alias: the model
/// records the subroot's canonical spelling once, so a client that spells the
/// same tree canonically is recognized even when the server was configured with
/// the link (and the other way round). No request reads the filesystem to ask.
#[cfg(unix)]
#[test]
fn ownership_survives_uri_encoding_non_canonical_segments_and_symlinks() {
    // 1. URI spelling: a directory with a space, percent-encoded, plus `.` and
    //    `..` segments that resolve back into the tree.
    let session = Session::start(DIAGNOSABLE_DECLARATION, None);
    let declaration = session.declaration_path();
    let uri = path_to_uri(&declaration);
    assert!(
        uri.contains("%20") || !uri.contains(' '),
        "the URI never carries a raw space: {uri}"
    );
    let from_uri = arkts_lsp::text::uri_to_path(&uri).expect("the URI decodes");
    assert_eq!(from_uri, declaration);
    let snapshot = session.host.snapshot();
    assert!(is_sdk_owned_document(&snapshot, &uri));

    // A non-canonical spelling with a `..` that walks out and back in.
    let messy = declaration
        .parent()
        .expect("parent")
        .join("..")
        .join("api")
        .join(declaration.file_name().expect("name"));
    assert!(snapshot.sdk.owns_declaration_file(&messy), "{messy:?}");
    // ...and one with a `.` segment.
    let dotted = declaration
        .parent()
        .expect("parent")
        .join(".")
        .join(declaration.file_name().expect("name"));
    assert!(snapshot.sdk.owns_declaration_file(&dotted), "{dotted:?}");

    // A path that only *looks* adjacent is not inside the tree: components are
    // compared, not string prefixes, so `<root>/openharmony/api2/...` is
    // outside the `<root>/openharmony/ets` subroot even though the string
    // `<root>/openharmony/` prefixes both.
    let adjacent = declaration
        .parent()
        .expect("api directory")
        .parent()
        .expect("ets directory")
        .parent()
        .expect("subroot")
        .join("api2")
        .join(declaration.file_name().expect("name"));
    assert!(
        !snapshot.sdk.owns_declaration_file(&adjacent),
        "{adjacent:?} is outside the declaration tree"
    );
    // The same through a `..` that walks out of the subroot.
    let escaping = declaration
        .parent()
        .expect("parent")
        .join("..")
        .join("..")
        .join("api2")
        .join(declaration.file_name().expect("name"));
    assert!(
        !snapshot.sdk.owns_declaration_file(&escaping),
        "{escaping:?} normalizes out of the declaration tree"
    );

    // 2. A directory whose name has a space, addressed through its URI.
    let spaced_root = session.materialized.root.join("sdk with space");
    copy_dir(&session.materialized.sdk_root, &spaced_root);
    let spaced_declaration = spaced_root.join("openharmony/ets/api/@ohos.probe.d.ts");
    let spaced_uri = path_to_uri(&spaced_declaration);
    assert!(spaced_uri.contains("%20"), "{spaced_uri}");
    let spaced_model = SdkModel::new(spaced_root.clone());
    let spaced_path = arkts_lsp::text::uri_to_path(&spaced_uri).expect("decodes");
    assert!(
        spaced_model.owns_declaration_file(&spaced_path),
        "the decoded URI path is inside the spaced SDK root"
    );

    // 3. Symlinked SDK root: the model is built from the link, and both the
    //    link spelling and the canonical spelling it recorded are owned.
    let link = session.materialized.root.join("sdk-link");
    symlink_dir(&session.materialized.sdk_root, &link);
    let linked_model = SdkModel::new(link.clone());
    let canonical_root = canonical_link(&link);
    let via_link = link.join("openharmony/ets/api/@ohos.probe.d.ts");
    let via_canonical = canonical_root.join("openharmony/ets/api/@ohos.probe.d.ts");
    assert!(
        linked_model.owns_declaration_file(&via_link),
        "the configured (linked) spelling is owned"
    );
    assert!(
        linked_model.owns_declaration_file(&via_canonical),
        "the canonical spelling the model recorded at build time is owned"
    );
    // A third spelling of the same root, which this model never saw, is not
    // claimed: the predicate is lexical over the spellings the model recorded.
    // That spelling has to be built here rather than taken from the fixture's
    // own root, which is only a fourth spelling while the ambient temp path is
    // non-canonical (macOS) and is the recorded canonical spelling on Linux.
    // `a_symlink_spelling_the_model_never_saw_is_not_claimed` pins the same
    // boundary from the canonical model's side.
    let unseen = session.materialized.root.join("sdk-unseen");
    symlink_dir(&session.materialized.sdk_root, &unseen);
    assert!(
        !linked_model.owns_declaration_file(&unseen.join("openharmony/ets/api/@ohos.probe.d.ts")),
        "a spelling the linked model never saw is not claimed"
    );
}

/// The ownership question and the pull report perform **no** provider read:
/// every declaration file was published by the preload, and the predicate is a
/// lexical comparison over the model.
#[test]
fn sdk_ownership_and_the_empty_report_read_nothing() {
    let mut session = Session::start(DIAGNOSABLE_DECLARATION, None);
    let (_, declaration_uri) = session.open_page_and_declaration();
    let snapshot = session.host.snapshot();
    let reads_before = session.io.read_count();

    for _ in 0..8 {
        assert!(is_sdk_owned_document(&snapshot, &declaration_uri));
        assert!(
            document_diagnostics(&snapshot, &declaration_uri, None)
                .1
                .is_empty()
        );
        assert!(internal_diagnostics(&snapshot, &declaration_uri).is_empty());
        let _ = workspace_report_once(&snapshot, &[], &[]);
    }
    assert_eq!(
        session.io.read_count(),
        reads_before,
        "the ownership question and the empty report read nothing"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the snapshot performed no query-time provider read of its own"
    );
}

/// Two `SdkModel`s that were never told about a symlink cannot own its
/// spelling: the predicate is lexical over the spellings the model knows, and
/// this test records the boundary instead of pretending otherwise.
#[test]
fn a_symlink_spelling_the_model_never_saw_is_not_claimed() {
    let session = Session::start(DIAGNOSABLE_DECLARATION, None);
    let link = session.materialized.root.join("sdk-unseen-link");
    symlink_dir(&session.materialized.sdk_root, &link);
    // The model is built from the *canonical* root, so the link spelling is a
    // different path identity for the whole crate (URIs are interned verbatim).
    let canonical = std::fs::canonicalize(&session.materialized.sdk_root).expect("canonical");
    let model = SdkModel::new(canonical);
    let via_link = link.join("openharmony/ets/api/@ohos.probe.d.ts");
    assert!(
        !model.owns_declaration_file(&via_link),
        "an unknown symlink spelling is not silently claimed"
    );
    // The classification agrees with ownership: a spelling the model never saw
    // is not silently placed in an SDK area or called ambient either.
    assert_eq!(model.area_of(&via_link), SdkArea::Other);
    assert!(!model.is_ambient_declaration(&via_link));
}

/// The **canonical** spelling of a symlinked SDK root is classified exactly like
/// the configured one: ownership, `area_of` and `is_ambient_declaration` agree
/// across both spellings of a root and across both declaration trees (, PR
///  review).
///
/// Ownership already accepted both spellings, but the area/ambient
/// classification only understood the configured one, so a canonical
/// `<real>/openharmony/ets/kits/@kit.*.d.ts` answered `owned == true` and
/// `SdkArea::Other` — the self-contradiction `sdk_package_is_importable`, the
/// import-catalog tier, completion and the ambient surface branched on. This
/// test builds the model from the **link** and asks every area of both trees
/// with the canonical spelling, then repeats the questions with the configured
/// spelling so neither side regresses.
#[cfg(unix)]
#[test]
fn a_canonical_symlink_spelling_is_classified_in_every_area_of_both_roots() {
    const OH: &str = "openharmony/ets";
    const HMS: &str = "hms/ets";
    /// The five areas, the classification each must answer, and whether it is
    /// ambient. One file per area of each tree, so a root classified against the
    /// wrong spelling cannot pass by luck on the other tree.
    const CASES: &[(&str, SdkArea, bool)] = &[
        ("kits/@kit.probe.d.ts", SdkArea::Kits, false),
        ("api/@ohos.probe.d.ts", SdkArea::Api, false),
        ("api/global/global.d.ts", SdkArea::Global, true),
        ("component/probe.d.ts", SdkArea::Component, true),
        ("top.d.ts", SdkArea::TopLevel, true),
    ];
    let mut fixture = SdkFixture::new();
    for base in [OH, HMS] {
        for (rel, _, _) in CASES {
            fixture = fixture.sdk_file(
                format!("{base}/{rel}"),
                "export declare const probe: number;\n",
            );
        }
    }
    let materialized = fixture.materialize().expect("the fixture materializes");
    let link = materialized.root.join("sdk-canonical-link");
    symlink_dir(&materialized.sdk_root, &link);
    let canonical = canonical_link(&link);

    let model = SdkModel::new(link.clone());
    for base in [OH, HMS] {
        for (rel, area, ambient) in CASES {
            let configured = link.join(base).join(rel);
            let via_canonical = canonical.join(base).join(rel);
            for (spelling, path) in [("configured", &configured), ("canonical", &via_canonical)] {
                assert!(
                    model.owns_declaration_path(path),
                    "the {spelling} spelling {path:?} is owned"
                );
                assert_eq!(
                    model.area_of(path),
                    *area,
                    "the {spelling} spelling {path:?} is in the \
                     {area:?} area, not Other"
                );
                assert_eq!(
                    model.is_ambient_declaration(path),
                    *ambient,
                    "the {spelling} spelling {path:?} ambient classification"
                );
            }
        }
    }
}

/// A model built from a symlinked SDK root and one built from that link's real
/// path agree on `identity()`: each records the same canonical spelling as its
/// stable spelling key, so the persistent build artifact does not fork on how
/// the root was named.
///
/// The link carries the same basename as the real root, so the identity's
/// basename prefix agrees too and the digest is compared as a whole.
#[cfg(unix)]
#[test]
fn identity_agrees_across_a_symlinked_root_and_its_real_path() {
    let fixture = SdkFixture::new().sdk_file(
        "openharmony/ets/api/@ohos.probe.d.ts",
        "export declare const probe: number;\n",
    );
    let materialized = fixture.materialize().expect("the fixture materializes");
    let link_parent = materialized.root.join("link-parent");
    std::fs::create_dir_all(&link_parent).expect("create the link parent");
    let link = link_parent.join("sdk");
    symlink_dir(&materialized.sdk_root, &link);
    let canonical = canonical_link(&link);

    let linked = SdkModel::new(link);
    let real = SdkModel::new(canonical);
    assert_eq!(
        linked.declaration_roots().len(),
        1,
        "the linked model discovers the one declaration root"
    );
    assert_eq!(
        real.declaration_roots().len(),
        1,
        "the real-path model discovers the same one"
    );
    assert_eq!(
        linked.identity(),
        real.identity(),
        "the canonical spelling is the identity's root key in both models"
    );
}

/// The canonical spelling of a fixture link, asserted to differ from it.
///
/// The tests that exercise "two spellings of one root" need the pair to be
/// genuinely different, and canonicalising the *link* is what guarantees that
/// on every platform: the ambient temp path happens to be non-canonical on
/// macOS (`/tmp` and `/var` are symlinks) but is already canonical on Linux, so
/// neither `/tmp` nor a platform check can stand in for this.
#[cfg(unix)]
fn canonical_link(link: &Path) -> PathBuf {
    let canonical = std::fs::canonicalize(link).expect("canonical SDK root");
    assert_ne!(
        canonical, link,
        "the fixture's SDK root must have a canonical spelling that differs"
    );
    canonical
}

/// Create a directory symlink (test-only fixture helper).
#[cfg(unix)]
fn symlink_dir(from: &Path, to: &Path) {
    std::os::unix::fs::symlink(from, to).expect("create symlink");
}

/// Create a directory symlink (test-only fixture helper).
#[cfg(windows)]
fn symlink_dir(from: &Path, to: &Path) {
    std::os::windows::fs::symlink_dir(from, to).expect("create symlink");
}
