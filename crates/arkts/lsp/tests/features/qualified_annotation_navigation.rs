//! A **qualified type annotation** names the whole chain, so a member access on
//! the value it types resolves to that type's member declaration.
//!
//! # The defect these pins guard
//!
//! The annotation readers are handed the annotation's **first** type token and
//! read the dotted chain from there. One of them read it through
//! `identifier_chain`, whose argument is the chain's **last** token, so it
//! answered the single name the annotation starts with and then saw a `.` where
//! a declaration boundary belongs — the whole annotation read as *unreadable*.
//! A parameter typed `windowStage: window.WindowStage` therefore lost its
//! declared type, and `windowStage.loadContent(…)` answered an empty list
//! instead of the SDK's `WindowStage.loadContent` overloads. The reader lives in
//! `navigation::type_syntax`, whose own `#[cfg(test)]` module sits at the
//! family's line ceiling (`layer_guard.rs`'s `NAVIGATION_FILE_CEILING`), so the
//! pin lives here.
//!
//! The real-environment probe on DevEco `26.0.0.851` answered nothing at
//! `loadContent`'s name start and right boundary before the fix, and the three
//! SDK overloads after it; the fixtures below are the hermetic form of that
//! shape (a kit barrel re-exporting an SDK namespace, and a parameter annotated
//! with a member of it).
//!
//! # What is pinned
//!
//! * the cross-file `namespace.Interface` parameter annotation (a project
//!   `./lib`, and the `@kit.*` barrel over a hermetic SDK declaration),
//!   answering **every** overload of the member at the name start, inside it and
//!   at its right boundary;
//! * the shapes that must not change: a single-segment annotation, a `?`/`!`
//!   declarator, and a **nullish** union of a qualified chain;
//! * failure, closed: an unresolvable namespace, a resolved namespace member the
//!   type does not declare, and an annotation this reader does not model
//!   (`Array<ns.Box>`) answer nothing — never a same-named module function;
//! * a **qualified `typeof`** annotation reads its whole chain too, so a member
//!   of the class object it names answers that body's **static** member;
//! * the annotation is read from the **live text** of the document it is asked
//!   about: a `didChange` that rewrites a parameter's type moves the target;
//! * the SDK fixture is read-only: the declaration file is byte-identical after
//!   the queries.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::definition::definitions;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri, uri_to_path};
use arkts_lsp_test_support::coords::{offset_of, position_at, range_of};
use arkts_lsp_test_support::sdk_fixture::SdkFixture;

// ----------------------------------------------------------------- fixture

const PAGE_REL: &str = "entry/src/main/ets/pages/Index.ets";
const LIB_REL: &str = "entry/src/main/ets/pages/lib.ets";

/// A hermetic one-module project on disk: the library is written **and** opened,
/// the page is the open document, and the snapshot is taken over a preloaded
/// project so the file table is provably complete.
struct Workspace {
    temp: tempfile::TempDir,
    host: AnalysisHost,
    page: String,
}

impl Workspace {
    fn new(digest: &str) -> Workspace {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let source_root = root.join("entry/src/main/ets");
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: root.clone(),
            workspace_uri: path_to_uri(&root),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: source_root.clone(),
                source_root,
                language: arkts_lsp::text::LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: digest.to_string(),
        });
        Workspace {
            temp,
            host: AnalysisHost::new(project, Arc::new(SdkModel::empty())),
            page: String::new(),
        }
    }

    /// Write `text` at the module-relative path `rel` and open it. The page's
    /// own path also becomes the workspace's page URI.
    fn write(&mut self, rel: &str, text: &str) -> String {
        let path = self.temp.path().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("the fixture's parent directories");
        }
        std::fs::write(&path, text).expect("the fixture file is written");
        let uri = path_to_uri(&path);
        self.host
            .open(Document::from_path(uri.clone(), &path, 1, text));
        if rel == PAGE_REL {
            self.page = uri.clone();
        }
        uri
    }

    /// Overwrite `rel` on disk and apply the new text as an LSP `didChange` —
    /// the state path an editor edit takes — returning the snapshot over it.
    fn edit(&mut self, rel: &str, text: &str) -> AnalysisSnapshot {
        let path = self.temp.path().join(rel);
        std::fs::write(&path, text).expect("the edited file is written");
        let uri = path_to_uri(&path);
        self.host
            .change(
                &uri,
                2,
                &[lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: text.to_string(),
                }],
            )
            .expect("the change applies");
        self.snapshot()
    }

    fn snapshot(&mut self) -> AnalysisSnapshot {
        let load = self.host.preload_project();
        assert!(
            load.report.failures.is_empty(),
            "the fixture preloads without failures: {:?}",
            load.report.failures
        );
        assert!(
            self.host.project_inputs_complete(),
            "the fixture's source root is the project: {:?}",
            self.host.input_completeness()
        );
        self.host.snapshot()
    }
}

/// The definitions of the member name at `offset` (a byte offset of `page`),
/// over `lib`.
fn member_at(page: &str, lib: &str, offset: usize) -> Vec<lsp_types::Location> {
    member_at_position(page, lib, position_at(page, offset))
}

/// [`member_at`] with the caret already in LSP coordinates, so a test can ask
/// the question in the UTF-16 positions a client actually sends.
fn member_at_position(
    page: &str,
    lib: &str,
    position: lsp_types::Position,
) -> Vec<lsp_types::Location> {
    let mut workspace = Workspace::new("qualified-annotation-navigation");
    workspace.write(LIB_REL, lib);
    let page_uri = workspace.write(PAGE_REL, page);
    let snapshot = workspace.snapshot();
    definitions(&snapshot, &page_uri, position)
}

/// A definition answer as `(file name, range)`: an assertion names the file a
/// target lives in without repeating a temporary absolute path.
fn answered(locations: &[lsp_types::Location]) -> Vec<(String, lsp_types::Range)> {
    locations
        .iter()
        .map(|location| (file_name(location.uri.as_str()), location.range))
        .collect()
}

fn file_name(uri: &str) -> String {
    uri_to_path(uri)
        .and_then(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_default()
}

/// Every `loadContent` declaration of `source`, in declaration order.
fn load_content_overloads(source: &str) -> Vec<lsp_types::Range> {
    (0..3)
        .map(|index| range_of(source, "loadContent", index))
        .collect()
}

/// [`load_content_overloads`] as the `(file, range)` pairs an answer carries.
fn expected_overloads(file: &str, source: &str) -> Vec<(String, lsp_types::Range)> {
    load_content_overloads(source)
        .into_iter()
        .map(|range| (file.to_string(), range))
        .collect()
}

// ------------------------------------------------------------------- success

/// The defect itself: a cross-file `namespace.Interface` parameter annotation
/// reaches the member's declaration, from the name start, from inside the name
/// and from its right boundary alike.
#[test]
fn a_qualified_parameter_type_navigates_to_the_member_from_every_caret() {
    let page = qualified_page("windowStage: window.WindowStage", "windowStage.loadContent");
    let at = offset_of(&page, "loadContent", 0);
    let width = "loadContent".len();
    for (caret, label) in [
        (at, "the name start"),
        (at + width / 2, "inside the name"),
        (at + width, "the right boundary"),
    ] {
        assert_eq!(
            answered(&member_at(&page, LIB, caret)),
            expected_overloads("lib.ets", LIB),
            "the caret at {label} of `loadContent` answers every overload declared in the \
             qualified annotation's namespace"
        );
    }
}

/// The same member through a **`@kit.*` barrel** re-exporting an SDK namespace:
/// the user's `import { window } from '@kit.ArkUI'` over a hermetic
/// `@ohos.window.d.ts`, answered from the SDK declaration and never from the
/// barrel or the import site.
#[test]
fn a_kit_reexported_sdk_namespace_member_answers_its_overloads() {
    let (snapshot, page_uri, declaration, materialized) = kit_session();
    assert!(
        materialized.sdk_path(ARKUI_KIT_REL).exists(),
        "the barrel the page imports re-exports the namespace and is never the answer"
    );
    let page = KIT_PAGE;
    let at = offset_of(page, "loadContent", 0);
    let width = "loadContent".len();
    for caret in [at, at + width / 2, at + width] {
        let answer = definitions(&snapshot, &page_uri, position_at(page, caret));
        assert_eq!(
            answered(&answer),
            expected_overloads(
                declaration
                    .file_name()
                    .expect("the declaration has a file name")
                    .to_str()
                    .expect("the declaration file name is UTF-8"),
                WINDOW_DECLARATION
            ),
            "the kit-imported `window.WindowStage` parameter answers the SDK's own overloads"
        );
        assert!(
            answer
                .iter()
                .all(|location| location.uri.as_str() == path_to_uri(&declaration)),
            "every answer is the declaring `.d.ts`, never the barrel or the import site"
        );
    }
    assert!(
        std::fs::read_to_string(&declaration).expect("the declaration is readable")
            == WINDOW_DECLARATION,
        "the queries write nothing to the SDK declaration"
    );
}

// ----------------------------------------------------------------- boundaries

/// A single-segment annotation, a `?`/`!` declarator and the nullish union of a
/// qualified chain read the same way and keep answering the member.
#[test]
fn single_segment_optional_and_nullish_qualified_annotations_keep_their_member() {
    let single_lib = "\
export interface WindowStage {
  loadContent(path: string, storage: LocalStorage): void;
  loadContent(path: string, callback: AsyncCallback<void>): void;
  loadContent(path: string): Promise<void>;
}
export interface LocalStorage {
  value: number;
}
export type AsyncCallback<T> = (value: T) => void;
";
    let single_page = "\
import { WindowStage } from './lib';
function f(windowStage: WindowStage): void {
  windowStage.loadContent('pages/Index');
}
";
    assert_eq!(
        answered(&member_at(
            single_page,
            single_lib,
            offset_of(single_page, "loadContent", 0)
        )),
        expected_overloads("lib.ets", single_lib),
        "a single-segment annotation keeps its member"
    );

    for (label, annotation, access) in [
        (
            "an optional declarator",
            "windowStage?: window.WindowStage",
            "windowStage!.loadContent",
        ),
        (
            "a nullish union of a qualified chain",
            "windowStage: window.WindowStage | null | undefined",
            "windowStage.loadContent",
        ),
    ] {
        let page = qualified_page(annotation, access);
        assert_eq!(
            answered(&member_at(&page, LIB, offset_of(&page, "loadContent", 0))),
            expected_overloads("lib.ets", LIB),
            "{label} still answers the member"
        );
    }
}

/// The user's shape has the qualified parameter among **other** parameters and
/// the member call inside `try`/`catch`. The parameter's position in the list
/// and the surrounding block must not matter: the receiver's declared type is
/// the parameter's own annotation either way.
#[test]
fn neighbour_parameters_and_a_try_block_keep_the_qualified_receiver() {
    let page = "\
import { window } from './lib';
function report(label: string, code: number): void {}
class EntryAbility {
  onWindowStageCreate(id: number, windowStage: window.WindowStage, label: string): void {
    try {
      windowStage.loadContent(label, () => {});
    } catch (error) {
      report(label, 1);
    }
  }
}
";
    assert_eq!(
        answered(&member_at(page, LIB, offset_of(page, "loadContent", 0))),
        expected_overloads("lib.ets", LIB),
        "a qualified parameter beside its neighbours, reached inside `try`, answers the member"
    );
}

/// The question is asked in the **UTF-16** coordinates a client sends: a
/// non-BMP prefix on the caret's own line (an emoji is four UTF-8 bytes but two
/// UTF-16 units here) must not move the answer. The fixture is only worth its
/// name while the caret's UTF-16 column really does differ from its byte column.
#[test]
fn a_qualified_member_answers_from_utf16_carets_behind_non_bmp_text() {
    let page = "\
import { window } from './lib';
class EntryAbility {
  onWindowStageCreate(windowStage: window.WindowStage): void { const pad = \"\u{1F600}\u{1F600}\"; windowStage.loadContent('pages/Index', () => {}); }
}
";
    let at = offset_of(page, "loadContent", 0);
    let line_start = page[..at].rfind('\n').map_or(0, |index| index + 1);
    assert_ne!(
        usize::try_from(position_at(page, at).character).expect("the column fits in usize"),
        at - line_start,
        "the non-BMP padding makes the caret's UTF-16 column differ from its byte column"
    );
    let width = "loadContent".len();
    for (caret, label) in [(at, "the name start"), (at + width, "the right boundary")] {
        assert_eq!(
            answered(&member_at_position(page, LIB, position_at(page, caret))),
            expected_overloads("lib.ets", LIB),
            "the caret at {label} answers the member from a UTF-16 position behind non-BMP text"
        );
    }
}

/// The third reader of the same family, `typeof`: a **qualified** `typeof`
/// annotation reads its whole chain too, so a member of the class object the
/// annotation names answers that body's **static** member.
#[test]
fn a_qualified_typeof_annotation_navigates_to_the_static_member() {
    let lib = "\
export namespace ns {
  export class Box {
    static create(): Box {
      return new Box();
    }
    run(): void {}
  }
}
";
    let page = "\
import { ns } from './lib';
function f(factory: typeof ns.Box): void {
  factory.create();
}
";
    assert_eq!(
        answered(&member_at(page, lib, offset_of(page, "create", 0))),
        vec![("lib.ets".to_string(), range_of(lib, "create", 0))],
        "`typeof ns.Box` names the class object, so `create` is its static member"
    );
}

/// A qualified annotation this layer cannot resolve, one whose namespace member
/// the type does not declare, and one it does not model answer **nothing** —
/// never the same-named module `function loadContent` beside the access.
#[test]
fn an_unreadable_or_unresolved_annotation_answers_nothing() {
    let lib = "\
export namespace window {
  export interface WindowStage {
    loadContent(path: string): void;
  }
}
export namespace other {
  export interface Box {
    other(): void;
  }
}
";
    for (label, annotation) in [
        ("an unresolvable namespace", "unknown.Box"),
        ("a resolved namespace member without the name", "other.Box"),
        (
            "an annotation the reader does not model",
            "Array<window.WindowStage>",
        ),
        ("a type the file does not declare at all", "Missing"),
    ] {
        let page = format!(
            "import {{ window }} from './lib';\n\
             function loadContent(): void {{}}\n\
             function f(value: {annotation}): void {{\n\
             \x20 value.loadContent('pages/Index');\n\
             }}\n"
        );
        assert_eq!(
            member_at(&page, lib, offset_of(&page, "loadContent", 1)),
            Vec::new(),
            "`{label}` (`value: {annotation}`) answers no target rather than the same-named \
             module function"
        );
    }
}

// ---------------------------------------------------------------- annotation

/// The answer is read from the **live text** of the document it is asked
/// about: a `didChange` that rewrites the parameter's annotation moves the
/// target to the new annotation's member and never keeps the old one.
#[test]
fn a_did_change_moves_the_annotation_target() {
    let lib = "\
export namespace window {
  export interface WindowStage {
    loadContent(path: string): void;
  }
}
export namespace other {
  export interface Stage {
    loadContent(path: string): void;
  }
}
";
    let original = "\
import { window } from './lib';
function f(windowStage: window.WindowStage): void {
  windowStage.loadContent('pages/Index');
}
";
    let edited = "\
import { other } from './lib';
function f(windowStage: other.Stage): void {
  windowStage.loadContent('pages/Index');
}
";
    let mut workspace = Workspace::new("qualified-annotation-navigation");
    workspace.write(LIB_REL, lib);
    let page_uri = workspace.write(PAGE_REL, original);
    let snapshot = workspace.snapshot();
    assert_eq!(
        answered(&definitions(
            &snapshot,
            &page_uri,
            position_at(original, offset_of(original, "loadContent", 0))
        )),
        vec![("lib.ets".to_string(), range_of(lib, "loadContent", 0))],
        "the declared annotation's own member is the target before the edit"
    );

    let snapshot = workspace.edit(PAGE_REL, edited);
    assert_eq!(
        answered(&definitions(
            &snapshot,
            &page_uri,
            position_at(edited, offset_of(edited, "loadContent", 0))
        )),
        vec![("lib.ets".to_string(), range_of(lib, "loadContent", 1))],
        "the edited annotation answers its own member and never the old one"
    );
}

// ------------------------------------------------------------------ SDK tree

/// SDK-relative path of the hermetic `@ohos.window` declaration.
const WINDOW_DECLARATION_REL: &str = "openharmony/ets/api/@ohos.window.d.ts";
/// SDK-relative path of the hermetic `@kit.ArkUI` barrel.
const ARKUI_KIT_REL: &str = "openharmony/ets/kits/@kit.ArkUI.d.ts";

/// The declaration package name of [`WINDOW_DECLARATION_REL`].
const WINDOW_DECLARATION_NAME: &str = "@ohos.window";
/// The package name of [`ARKUI_KIT_REL`].
const ARKUI_KIT_NAME: &str = "@kit.ArkUI";

/// The hermetic stand-in for `@ohos.window.d.ts`: the `window` namespace with a
/// `WindowStage` interface and its three `loadContent` overloads, exported the
/// way the real declaration is (`export default window;`).
const WINDOW_DECLARATION: &str = "\
declare namespace window {
  interface WindowStage {
    loadContent(path: string, storage: LocalStorage, callback: AsyncCallback<void>): void;
    loadContent(path: string, storage?: LocalStorage): Promise<void>;
    loadContent(path: string, callback: AsyncCallback<void>): void;
  }
}
interface LocalStorage {
  value: number;
}
type AsyncCallback<T> = (value: T) => void;
export default window;
";

/// The hermetic stand-in for `@kit.ArkUI.d.ts`'s `window` re-export.
const ARKUI_KIT: &str = "\
import window from '@ohos.window';
export { window };
";

/// The page the SDK fixture opens: the user's shape, through the kit barrel.
const KIT_PAGE: &str = "\
import { window } from '@kit.ArkUI';
class EntryAbility {
  onWindowStageCreate(windowStage: window.WindowStage): void {
    windowStage.loadContent('pages/Index', () => {});
  }
}
";

/// The hermetic library of [`qualified_page`]: an exported namespace whose
/// interface declares the three `loadContent` overloads `@ohos.window.d.ts`
/// declares on `WindowStage`.
const LIB: &str = "\
export namespace window {
  export interface WindowStage {
    loadContent(path: string, storage: LocalStorage, callback: AsyncCallback<void>): void;
    loadContent(path: string, storage?: LocalStorage): Promise<void>;
    loadContent(path: string, callback: AsyncCallback<void>): void;
  }
}
export interface LocalStorage {
  value: number;
}
export type AsyncCallback<T> = (value: T) => void;
";

/// A page that imports `window` from [`LIB_REL`], takes `annotation` as its
/// parameter's type and reaches the member through `access`.
fn qualified_page(annotation: &str, access: &str) -> String {
    format!(
        "import {{ window }} from './lib';\n\
         class EntryAbility {{\n\
         \x20 onWindowStageCreate({annotation}): void {{\n\
         \x20   {access}('pages/Index', () => {{}});\n\
         \x20 }}\n\
         }}\n"
    )
}

/// A preloaded host over the hermetic project + SDK fixture, the page open, as
/// `(snapshot, page uri, declaration path, materialized)`. The `Materialized`
/// keeps the temporary tree alive for the caller's assertions.
fn kit_session() -> (
    AnalysisSnapshot,
    String,
    PathBuf,
    arkts_lsp_test_support::sdk_fixture::Materialized,
) {
    let fixture = SdkFixture::new()
        .declaration(WINDOW_DECLARATION_NAME, WINDOW_DECLARATION)
        .kit(ARKUI_KIT_NAME, ARKUI_KIT)
        .project_file(PAGE_REL, KIT_PAGE);
    let materialized = fixture.materialize().expect("the fixture materializes");
    let io: Arc<MemLoaderIo> = materialized.mem_io();
    let project = Arc::new(
        ProjectModel::discover_with_error(&materialized.project_root)
            .expect("the fixture project discovers"),
    );
    let sdk = Arc::new(SdkModel::load(io.as_ref(), materialized.sdk_root.clone()));
    assert!(
        sdk.declaration_subroot().is_some(),
        "the fixture SDK exposes its declaration subroot"
    );
    let mut host = AnalysisHost::with_loader_io(project, sdk, io);
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the hermetic SDK fixture preloads without failures: {:?}",
        load.report.failures
    );
    let page = materialized.path(PAGE_REL);
    let page_uri = path_to_uri(&page);
    host.open(Document::from_path(page_uri.clone(), &page, 1, KIT_PAGE));
    let declaration = materialized.sdk_path(WINDOW_DECLARATION_REL);
    (host.snapshot(), page_uri, declaration, materialized)
}
