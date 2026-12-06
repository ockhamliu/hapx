//! Business information for **imported** and **chained** declarations.
//!
//! Two families are pinned here, and they are pinned apart because the earlier
//! batches of proved they are not one root cause:
//!
//! * **the imported surface** — a named import from an installed dependency
//!   (`@ohos/hypium`) answers the *real module export* as the oracle for
//!   definition (the declaration, never the local binding), hover, signature
//!   help and named-import completion;
//! * **the chained member** — `getWindowAvoidArea(…).topRect.height` reads the
//!   declaration of **each** step, including the last member of a chain whose
//!   intermediate body lives in the SDK rather than in the requesting file, and
//!   whose head is a local that carries a call result.
//!
//! Every expectation is a declaration the fixture itself wrote: the target
//! range is read back from the declaration text, so a fixture edit moves the
//! expectation with it. Nothing asserts an official response's wording or
//! candidate count.
//!
//! Fail-closed cases pin the other half of the contract: a member the declaring
//! body does not carry (a union constituent that lacks it, a name the SDK does
//! not own, an unreadable receiver) answers nothing instead of some same-named
//! declaration, and an edit that removes the export leaves every consumer with
//! no answer — never a stale one.

use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::module_graph::ModuleGraph;
use arkts_lsp::analysis::semantics::{Members, Semantics};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::completion::completion;
use arkts_lsp::features::definition::definitions;
use arkts_lsp::features::hover::hover;
use arkts_lsp::features::lsp_projection::to_lsp_range;
use arkts_lsp::features::signature_help::signature_help;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::resolution::bootstrap::MAX_BOOTSTRAP_FILES;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::ItemKind;
use arkts_lsp::text::{Document, path_to_uri, uri_to_path};
use arkts_lsp_test_support::coords::{offset_of_any, position_at, position_of};
use arkts_lsp_test_support::sdk_fixture::{PAGE_REL, SdkFixture};
use arkts_lsp_test_support::snapshot::single_module_project;
use lsp_types::{Location, Position, Range};

// --------------------------------------------------------------- SDK fixture

/// The SDK-relative path of the `@ohos.window` declaration.
const WINDOW_DTS_REL: &str = "openharmony/ets/api/@ohos.window.d.ts";
/// The SDK-relative path of the `@kit.ArkUI` barrel.
const KIT_REL: &str = "openharmony/ets/kits/@kit.ArkUI.d.ts";

/// The `@ohos.window` declaration: the three bodies a chain walks through, and
/// the factory that returns the middle one.
const WINDOW_DTS: &str = "\
declare namespace window {
  interface Rect {
    height: number;
  }
  interface AvoidArea {
    topRect: Rect;
  }
  interface Window {
    getWindowAvoidArea(type: number): AvoidArea;
  }
  interface WindowStage {
    getMainWindowSync(): Window;
  }
  function getWindowAvoidArea(type: number): AvoidArea;
}
export { window };
";

/// A global-type declaration file: the SDK's second ambient area, present so a
/// fixture's ambient scan reports no unlistable area unless a test makes one.
const GLOBAL_DTS_REL: &str = "openharmony/ets/api/global/globals.d.ts";
const GLOBAL_DTS: &str = "declare const ambientGlobal: number;\n";

/// The kit barrel: the shipped **import-then-forward** shape, so the page reads
/// `window` through the same surface a real project's `@kit.ArkUI` import does.
const KIT: &str = "import { window } from '@ohos.window';\nexport { window };\n";

// --------------------------------------------------------- dependency fixture

/// The project-root manifest that declares the test dependency.
const OH_PACKAGE: &str = "{ name: '@app/entry', devDependencies: { '@ohos/hypium': '1.0.0' } }\n";
/// The dependency's own manifest: a declaration entry point, no runtime code.
const HYPIUM_PACKAGE: &str = "{ name: '@ohos/hypium', types: 'index.d.ts' }\n";
/// The dependency's declaration surface, the shape the shipped framework ships:
/// `expect` is a declared function whose result is `Assert`.
const HYPIUM_DTS: &str = "\
export declare type allExpectType = number | string | boolean;

export declare interface Assert {
  assertEqual(expected: allExpectType): void;
}

export declare function expect(actualValue?: allExpectType): Assert;

export declare function describe(desc: string, func: Function): void;

export declare function it(testName: string, filter: number, testFunc: Function): void;

export declare function beforeAll(testFunc: Function): void;
";
/// The project-relative path of the dependency's declaration.
const HYPIUM_DTS_REL: &str = "oh_modules/@ohos/hypium/index.d.ts";
/// The project-relative path of a project **test** source: the root the issue's
/// evidence lives in.
const TEST_REL: &str = "entry/src/test/ShopModelData.test.ets";

// ---------------------------------------------------------------- the fixture

struct Fixture {
    host: AnalysisHost,
    open_uri: String,
    fixture: SdkFixture,
    /// The fixture's provider, kept so a test can publish a **second** SDK root
    /// into the same session and switch the host onto it.
    io: Arc<MemLoaderIo>,
}

/// A hermetic host over `source` at `open_rel`, with the window SDK and every
/// other project file the caller added present but closed.
fn host_for(fixture: SdkFixture, open_rel: &str, source: &str) -> Fixture {
    host_for_prepared(fixture, open_rel, source, |_| {})
}

/// [`host_for`] with one hook that publishes into the provider **before** the
/// SDK model is loaded, which is the only point where a broken declaration can
/// still change what the model observes.
fn host_for_prepared(
    fixture: SdkFixture,
    open_rel: &str,
    source: &str,
    prepare: impl FnOnce(&MemLoaderIo),
) -> Fixture {
    let io: Arc<MemLoaderIo> = fixture.mem_io();
    prepare(io.as_ref());
    let source_root = fixture.project_path("entry/src/main/ets");
    let project = single_module_project(
        fixture.project_root(),
        &source_root,
        &[],
        SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        "imported-sdk-members",
    );
    let sdk = Arc::new(SdkModel::load(
        io.as_ref(),
        fixture.sdk_root().to_path_buf(),
    ));
    let mut host = AnalysisHost::with_loader_io(project, sdk, io.clone());
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the fixture preload reports no failure: {:?}",
        load.report.failures
    );
    let path = fixture.project_path(open_rel);
    let open_uri = path_to_uri(&path);
    host.open_document(Document::from_path(open_uri.clone(), &path, 1, source));
    Fixture {
        host,
        open_uri,
        fixture,
        io,
    }
}

/// The window SDK plus one open page.
fn sdk_fixture(page: &str) -> Fixture {
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(WINDOW_DTS_REL, WINDOW_DTS)
            .sdk_file(KIT_REL, KIT)
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    assert!(
        fixture.snapshot().sdk.declaration_subroot().is_some(),
        "the fixture SDK exposes its declaration subroot"
    );
    fixture
}

/// The installed `@ohos/hypium` plus one open project **test** source.
fn hypium_fixture(source: &str) -> Fixture {
    host_for(
        SdkFixture::new()
            .project_file("oh-package.json5", OH_PACKAGE)
            .project_file("oh_modules/@ohos/hypium/oh-package.json5", HYPIUM_PACKAGE)
            .project_file(HYPIUM_DTS_REL, HYPIUM_DTS)
            .project_file(TEST_REL, source),
        TEST_REL,
        source,
    )
}

impl Fixture {
    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }

    fn definitions_at(&self, source: &str, needle: &str, occurrence: usize) -> Vec<Location> {
        definitions(
            &self.snapshot(),
            &self.open_uri,
            position_of(source, needle, occurrence),
        )
    }

    /// The single definition target of `needle#occurrence`.
    fn target(&self, source: &str, needle: &str, occurrence: usize) -> Location {
        let mut found = self.definitions_at(source, needle, occurrence);
        assert_eq!(
            found.len(),
            1,
            "`{needle}` #{occurrence} answers exactly one declaration: {found:?}"
        );
        found.pop().expect("one target")
    }

    fn hover_markdown(&self, source: &str, needle: &str, occurrence: usize) -> Option<String> {
        hover(
            &self.snapshot(),
            &self.open_uri,
            position_of(source, needle, occurrence),
        )
        .map(|contents| match contents.contents {
            lsp_types::HoverContents::Markup(markup) => markup.value,
            other => panic!("hover is markdown, got {other:?}"),
        })
    }

    /// Every signature label the help at `at` renders, joined by newlines.
    fn signatures_at(&self, source: &str, at: usize) -> Option<String> {
        signature_help(&self.snapshot(), &self.open_uri, position_at(source, at)).map(|help| {
            help.signatures
                .iter()
                .map(|signature| signature.label.clone())
                .collect::<Vec<_>>()
                .join("\n")
        })
    }

    /// The project-relative declaration URI plus range a step must answer.
    fn location(&self, rel: &str, source: &str, declaration: &str, name: &str) -> Location {
        self.location_nth(rel, source, declaration, 0, name)
    }

    /// [`Self::location`] for the `occurrence`-th `declaration`.
    fn location_nth(
        &self,
        rel: &str,
        source: &str,
        declaration: &str,
        occurrence: usize,
        name: &str,
    ) -> Location {
        Location {
            uri: path_to_uri(&self.fixture.project_path(rel))
                .parse()
                .expect("a valid declaration URI"),
            range: name_in_nth(source, declaration, occurrence, name),
        }
    }

    /// The SDK-relative declaration URI plus range a step must answer.
    fn sdk_location(&self, rel: &str, source: &str, declaration: &str, name: &str) -> Location {
        Location {
            uri: path_to_uri(&self.fixture.sdk_path(rel))
                .parse()
                .expect("a valid declaration URI"),
            range: name_in(source, declaration, name),
        }
    }
}

/// The range of `name` inside the first `declaration` of `source`.
fn name_in(source: &str, declaration: &str, name: &str) -> Range {
    name_in_nth(source, declaration, 0, name)
}

/// The range of `name` inside the `occurrence`-th `declaration` of `source`:
/// how a fixture with two same-named members names the one it means.
fn name_in_nth(source: &str, declaration: &str, occurrence: usize, name: &str) -> Range {
    let base = offset_of_any(source, declaration, occurrence);
    let at = base
        + declaration.find(name).unwrap_or_else(|| {
            panic!("{name:?} is part of the declaration {declaration:?}");
        });
    Range::new(
        position_at(source, at),
        position_at(source, at + name.len()),
    )
}

/// An SDK namespace member completes, defines and hovers the same declaration.
#[test]
fn an_sdk_member_completion_definition_and_hover_agree() {
    let page = "import { window } from '@kit.ArkUI';\nwindow.getWindowAvoidArea(0);\n";
    let fixture = sdk_fixture(page);
    let after_dot = offset_of_any(page, "window.", 0) + "window.".len();
    let items = completion(
        &fixture.snapshot(),
        &fixture.open_uri,
        position_at(page, after_dot),
    );
    assert!(
        items
            .iter()
            .any(|item| item.filter_text.as_deref() == Some("getWindowAvoidArea")),
        "the namespace member completion offers the SDK member"
    );
    let target = fixture.target(page, "getWindowAvoidArea", 0);
    assert_eq!(
        target,
        fixture.sdk_location(
            WINDOW_DTS_REL,
            WINDOW_DTS,
            "function getWindowAvoidArea",
            "getWindowAvoidArea"
        ),
        "the definition lands on the member declaration"
    );
    let snapshot = fixture.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let main = graph.load_uri(&fixture.open_uri).expect("the page loads");
    let semantics = Semantics::with_graph(&snapshot, &graph);
    let Members::Set(members) = semantics.members_of_name(&main, "window") else {
        panic!("the imported namespace answers a member surface");
    };
    let member = members
        .members()
        .iter()
        .find(|member| member.name() == "getWindowAvoidArea")
        .expect("the facade names the SDK member");
    let sdk_file = graph
        .load_uri(target.uri.as_str())
        .expect("the SDK declaration loads");
    assert_eq!(
        to_lsp_range(&sdk_file.document, member.site().name_range),
        target.range,
        "the SDK member handle's site is the definition's target token"
    );
    assert_eq!(
        snapshot.path(member.site().file),
        uri_to_path(target.uri.as_str()),
        "and its file is the SDK declaration"
    );
    assert_eq!(member.kind(), ItemKind::Function);
    let hover = fixture
        .hover_markdown(page, "getWindowAvoidArea", 0)
        .expect("the member use hovers its declaration");
    assert!(
        hover.contains("getWindowAvoidArea"),
        "the hover names the same declaration: {hover:?}"
    );
}

// ------------------------------------------------------------ the SDK chain

/// The chain a window-avoidance call spells: `getWindowAvoidArea(…)` answers
/// the factory, `.topRect` answers `AvoidArea`'s member, and `.height` answers
/// `Rect`'s — each in `@ohos.window.d.ts`, the file that declares it.
#[test]
fn an_sdk_call_chain_reaches_every_declared_step() {
    let page = "import { window } from '@kit.ArkUI';\n\
                const h = window.getWindowAvoidArea(0).topRect.height;\n";
    let fixture = sdk_fixture(page);
    assert_eq!(
        fixture.target(page, "getWindowAvoidArea", 0),
        fixture.sdk_location(
            WINDOW_DTS_REL,
            WINDOW_DTS,
            "function getWindowAvoidArea",
            "getWindowAvoidArea"
        ),
        "the called factory answers its declaration"
    );
    assert_eq!(
        fixture.target(page, "topRect", 0),
        fixture.sdk_location(WINDOW_DTS_REL, WINDOW_DTS, "topRect: Rect", "topRect"),
        "the intermediate member answers AvoidArea's declaration"
    );
    assert_eq!(
        fixture.target(page, "height", 0),
        fixture.sdk_location(WINDOW_DTS_REL, WINDOW_DTS, "height: number", "height"),
        "the chain's last member answers Rect's declaration"
    );
}

/// The same chain through a **local that carries the call result**: the
/// declarator's own type is the factory's declared `AvoidArea`, so both
/// remaining steps still answer the SDK's declarations.
#[test]
fn a_local_carrying_an_sdk_call_reaches_the_chains_last_member() {
    let page = "import { window } from '@kit.ArkUI';\n\
                const area = window.getWindowAvoidArea(0);\n\
                const h = area.topRect.height;\n";
    let fixture = sdk_fixture(page);
    assert_eq!(
        fixture.target(page, "topRect", 0),
        fixture.sdk_location(WINDOW_DTS_REL, WINDOW_DTS, "topRect: Rect", "topRect")
    );
    assert_eq!(
        fixture.target(page, "height", 0),
        fixture.sdk_location(WINDOW_DTS_REL, WINDOW_DTS, "height: number", "height"),
        "the chain's last member answers Rect.height"
    );
}

/// The same shape with the receiver read off an SDK **interface** value: a
/// declared `window.Window` whose method returns `AvoidArea`.
#[test]
fn an_sdk_interface_receiver_reaches_the_chains_last_member() {
    let page = "import { window } from '@kit.ArkUI';\n\
                declare const w: window.Window;\n\
                const h = w.getWindowAvoidArea(0).topRect.height;\n";
    let fixture = sdk_fixture(page);
    for (needle, declaration, name) in [
        (
            "getWindowAvoidArea",
            "getWindowAvoidArea(type: number): AvoidArea;",
            "getWindowAvoidArea",
        ),
        ("topRect", "topRect: Rect", "topRect"),
        ("height", "height: number", "height"),
    ] {
        assert_eq!(
            fixture.target(page, needle, 0),
            fixture.sdk_location(WINDOW_DTS_REL, WINDOW_DTS, declaration, name),
            "`{needle}` answers the SDK declaration"
        );
    }
}

/// A member the declaring body does not carry is not invented: `Rect` declares
/// no `width` in this SDK, so the access answers nothing rather than the first
/// same-named member of some other body.
#[test]
fn an_sdk_member_the_declaring_body_does_not_carry_is_not_invented() {
    let page = "import { window } from '@kit.ArkUI';\n\
                const w0 = window.getWindowAvoidArea(0).topRect.width;\n";
    let fixture = sdk_fixture(page);
    assert!(
        fixture.definitions_at(page, "width", 0).is_empty(),
        "no declaration is proved for a member the declaring body lacks"
    );
}

/// A **union** whose one constituent lacks the member refuses the whole access:
/// answering the constituent that declares it would place the caret on a branch
/// the access does not belong to.
#[test]
fn a_chained_member_a_union_constituent_lacks_refuses_the_whole_access() {
    let page = "\
interface Rect {
  height: number;
}
interface AvoidArea {
  topRect: Rect;
}
interface OtherArea {
  bottomRect: Rect;
}
function make(): AvoidArea | OtherArea {
  throw new Error();
}
const h = make().topRect.height;
";
    let fixture = sdk_fixture(page);
    assert!(
        fixture.definitions_at(page, "topRect", 1).is_empty(),
        "the union's member is not answered from the one constituent that declares it"
    );
}

/// A receiver this layer cannot name answers nothing: the chain never guesses a
/// body from a same-named declaration elsewhere.
#[test]
fn an_unreadable_receiver_answers_no_chained_member() {
    let page = "declare const value: unknown;\nconst h = value.topRect.height;\n";
    let fixture = sdk_fixture(page);
    assert!(fixture.definitions_at(page, "height", 0).is_empty());
}

/// The in-project sibling of the same chain: three declared members compose
/// exactly as the SDK's do, and each step answers its own declaration.
#[test]
fn an_in_project_chain_composes_every_step() {
    let page = "\
class Rect {
  height: number = 0;
}
class AvoidArea {
  topRect: Rect = new Rect();
}
class Holder {
  area: AvoidArea = new AvoidArea();
}
const holder = new Holder();
const h = holder.area.topRect.height;
";
    let fixture = sdk_fixture(page);
    assert_eq!(
        fixture.target(page, "topRect", 1),
        fixture.location(PAGE_REL, page, "topRect: Rect", "topRect"),
        "the intermediate member answers the page's own declaration"
    );
    assert_eq!(
        fixture.target(page, "height", 1),
        fixture.location(PAGE_REL, page, "height: number", "height"),
        "the last member answers Rect's declaration in the requesting file"
    );
}

/// A **declared** local (not a construction initializer) reaches the same
/// chain: the member read composes the prefix `holder.area` before asking for
/// the member the last step names.
#[test]
fn a_declared_local_reaches_the_chains_last_member() {
    let page = "\
class Rect {
  height: number = 0;
}
class AvoidArea {
  topRect: Rect = new Rect();
}
class Holder {
  area: AvoidArea = new AvoidArea();
}
declare const holder: Holder;
const h = holder.area.topRect.height;
";
    let fixture = sdk_fixture(page);
    assert_eq!(
        fixture.target(page, "height", 1),
        fixture.location(PAGE_REL, page, "height: number", "height"),
        "the chain's last member answers Rect's declaration"
    );
}

/// A same-named member on an unrelated body is never the answer: the chain
/// answers the declaration its **provable** receiver reaches, and nothing else.
#[test]
fn a_same_named_member_on_an_unrelated_body_is_never_answered() {
    let page = "\
class Decoy {
  height: number = 0;
}
class Rect {
  height: number = 0;
}
class AvoidArea {
  topRect: Rect = new Rect();
}
class Holder {
  area: AvoidArea = new AvoidArea();
}
declare const holder: Holder;
const h = holder.area.topRect.height;
";
    let fixture = sdk_fixture(page);
    assert_eq!(
        fixture.target(page, "height", 2),
        fixture.location_nth(PAGE_REL, page, "height: number", 1, "height"),
        "the chain answers Rect's height, not the decoy's"
    );
}

// -------------------------------------------------- the imported hypium surface

/// The `expect` a project test source writes answers the **dependency's own**
/// declaration — not the local import binding — and the call site carries the
/// declared result shape.
#[test]
fn the_installed_expect_answers_its_declaration_and_result_member() {
    let source = "\
import { expect } from '@ohos/hypium';

const value = expect(1);
value.assertEqual(1);
";
    let fixture = hypium_fixture(source);
    assert_eq!(
        fixture.target(source, "expect", 1),
        fixture.location(HYPIUM_DTS_REL, HYPIUM_DTS, "function expect", "expect"),
        "the call answers the dependency's declaration, not its binding"
    );
    assert_eq!(
        fixture.target(source, "assertEqual", 0),
        fixture.location(HYPIUM_DTS_REL, HYPIUM_DTS, "assertEqual", "assertEqual"),
        "the result's member answers the result body's declaration"
    );
    let markdown = fixture
        .hover_markdown(source, "expect", 1)
        .expect("the imported callable's hover answers");
    for required in ["expect", "boolean", "number", "string", "Assert"] {
        assert!(
            markdown.contains(required),
            "the `expect` hover states the declared {required:?} fact: {markdown:?}"
        );
    }
}

/// The call site's **signature help** carries the parameter the dependency
/// declares, at the argument the caret sits on.
#[test]
fn the_installed_expect_call_answers_its_declared_signature() {
    let source = "\
import { expect } from '@ohos/hypium';

const value = expect(1);
";
    let fixture = hypium_fixture(source);
    let at = offset_of_any(source, "expect(1)", 0) + "expect(".len();
    let signatures = fixture
        .signatures_at(source, at)
        .expect("the imported call's signature help answers");
    assert!(
        signatures.contains("expect(")
            && signatures.contains("boolean")
            && signatures.contains("number")
            && signatures.contains("string"),
        "the signature is the declared one: {signatures:?}"
    );
}

#[test]
fn an_sdk_callable_const_keeps_its_callee_prefix() {
    const DEMO_DTS_REL: &str = "openharmony/ets/api/@ohos.demo.d.ts";
    const DEMO_DTS: &str = "export declare interface Maker {\n  (value: number): string;\n}\nexport declare const make: Maker;\n";
    let page = "import { make } from '@ohos.demo';\nmake(1);\n";
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(DEMO_DTS_REL, DEMO_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let at = offset_of_any(page, "make(", 0) + "make(".len();
    let signatures = fixture
        .signatures_at(page, at)
        .expect("the callable const answers its call signature");
    assert_eq!(
        signatures, "make(value: number): string",
        "a nameless SDK call signature is presented under the written callee"
    );
}

#[test]
fn an_overloaded_sdk_callee_keeps_every_declared_signature() {
    const DEMO_DTS_REL: &str = "openharmony/ets/api/@ohos.demo.d.ts";
    const DEMO_DTS: &str = "export declare function pick(value: string): string;\nexport declare function pick(value: number): number;\n";
    let page = "import { pick } from '@ohos.demo';\npick(1);\n";
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(DEMO_DTS_REL, DEMO_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let at = offset_of_any(page, "pick(", 0) + "pick(".len();
    let signatures = fixture
        .signatures_at(page, at)
        .expect("the overloaded imported call answers its signatures");
    assert!(
        signatures.contains("pick(value: string): string")
            && signatures.contains("pick(value: number): number"),
        "the facade's callee signature query keeps the whole declared overload group: {signatures:?}"
    );
}

/// `it` is the dependency's real export, so named-import completion at the
/// precise prefix offers it — and applies as **one** replacement, never a
/// duplicated import clause.
#[test]
fn the_installed_it_is_offered_by_named_import_completion() {
    let source = "import { i } from '@ohos/hypium';\n";
    let mut fixture = hypium_fixture(source);
    let path = fixture.fixture.project_path(TEST_REL);
    fixture.host.prepare_import_surface(&path);
    let items = completion(&fixture.snapshot(), &fixture.open_uri, Position::new(0, 10));
    let item = items
        .iter()
        .find(|item| label_head(&item.label) == "it")
        .unwrap_or_else(|| panic!("`it` is offered from the installed export: {items:#?}"));
    assert!(
        item.additional_text_edits
            .as_ref()
            .is_none_or(Vec::is_empty),
        "the import clause is not duplicated"
    );
    let Some(lsp_types::CompletionTextEdit::Edit(edit)) = &item.text_edit else {
        panic!("one primary replacement, got {:?}", item.text_edit);
    };
    assert_eq!(edit.new_text, "it");
    assert_eq!(
        edit.range,
        Range::new(Position::new(0, 9), Position::new(0, 10)),
        "only the prefix is replaced"
    );
}

/// An edit that removes the dependency's export leaves every consumer with no
/// answer — and the older snapshot keeps its own.
#[test]
fn removing_the_dependency_export_invalidates_every_consumer() {
    let source = "\
import { expect } from '@ohos/hypium';

const value = expect(1);
";
    let mut fixture = hypium_fixture(source);
    let path = fixture.fixture.project_path(HYPIUM_DTS_REL);
    // The overlay edit below needs the declaration open, exactly as an editor
    // that has the dependency's file in a tab does.
    let declaration_uri = path_to_uri(&path);
    fixture.host.open_document(Document::from_path(
        declaration_uri.clone(),
        &path,
        1,
        HYPIUM_DTS,
    ));
    let at = position_of(source, "expect", 1);
    let before = fixture.snapshot();
    assert!(
        !definitions(&before, &fixture.open_uri, at).is_empty(),
        "the fixture starts from a proved declaration"
    );
    let without_expect = HYPIUM_DTS
        .lines()
        .filter(|line| !line.starts_with("export declare function expect"))
        .collect::<Vec<_>>()
        .join("\n");
    fixture
        .host
        .change(
            &declaration_uri,
            2,
            &[lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: without_expect,
            }],
        )
        .expect("edit the dependency overlay");
    let dependency: lsp_types::Uri = declaration_uri.parse().expect("a valid declaration URI");
    let after = fixture.definitions_at(source, "expect", 1);
    assert!(
        after.iter().all(|location| location.uri != dependency),
        "the removed export answers no declaration of the dependency: {after:?}"
    );
    if let Some(markdown) = fixture.hover_markdown(source, "expect", 1) {
        assert!(
            !markdown.contains("Assert"),
            "and no hover claims the removed declaration's result: {markdown:?}"
        );
    }
    assert!(
        !definitions(&before, &fixture.open_uri, at).is_empty(),
        "the older snapshot retains its own inputs"
    );
}

// ------------------------------------------------------------ budget probes

/// The shape a real `EntryAbility` spells: the receiver is a local whose own
/// initializer is a method call on an annotated parameter, so the chain asks
/// the declaration layer for the call result before it can read the chain.
#[test]
fn a_local_from_a_method_call_reaches_the_chains_last_member() {
    let page = "\
import { window } from '@kit.ArkUI';

function probe(stage: window.WindowStage): number {
  const win = stage.getMainWindowSync();
  return win.getWindowAvoidArea(0).topRect.height;
}
";
    let fixture = sdk_fixture(page);
    let target = fixture.target(page, "height", 0);
    assert_eq!(
        target,
        fixture.sdk_location(WINDOW_DTS_REL, WINDOW_DTS, "height: number;", "height")
    );
}

/// The same read one hop further: the local carries the **call result** the
/// chain then reads two members past.
#[test]
fn a_carried_call_result_reaches_the_chains_last_member() {
    let page = "\
import { window } from '@kit.ArkUI';

function probe(w: window.Window): number {
  const area = w.getWindowAvoidArea(0);
  return area.topRect.height;
}
";
    let fixture = sdk_fixture(page);
    let target = fixture.target(page, "height", 0);
    assert_eq!(
        target,
        fixture.sdk_location(WINDOW_DTS_REL, WINDOW_DTS, "height: number;", "height")
    );
}

/// One hop past the pinned `EntryAbility` shape: the carried local (`area`)
/// adds a value hop, so the chain needs a fifth one and the axis refuses —
/// the boundary this budget exists for. The refusal is "no answer", never a
/// same-named declaration.
#[test]
fn a_chain_past_the_budget_still_answers_nothing() {
    let page = "\
import { window } from '@kit.ArkUI';

function probe(stage: window.WindowStage): number {
  const win = stage.getMainWindowSync();
  const area = win.getWindowAvoidArea(0);
  return area.topRect.height;
}
";
    let fixture = sdk_fixture(page);
    assert!(
        fixture.definitions_at(page, "height", 0).is_empty(),
        "a fifth value hop is past the budget: {}",
        fixture.definitions_at(page, "height", 0).len()
    );
}

/// Switching the SDK model replaces the declaration the chain points into: the
/// new answer names the new root, and the old location is not retained.
#[test]
fn switching_the_sdk_model_moves_the_chain_answer() {
    let page = "\
import { window } from '@kit.ArkUI';

function probe(w: window.Window): number {
  return w.getWindowAvoidArea(0).topRect.height;
}
";
    let mut fixture = sdk_fixture(page);
    let before = fixture.target(page, "height", 0);

    // The replacement SDK declares the same members one line lower, so the
    // answered range must move with the declaration rather than repeat.
    let shifted = WINDOW_DTS.replace("declare namespace window {", "declare namespace window {\n");
    // A second SDK root inside the session's own provider: switching roots must
    // move the answer to the new declaration, not repeat the old one.
    fixture
        .io
        .add_file(
            "/arkts-sdk-fixture/sdk2/openharmony/ets/api/@ohos.window.d.ts",
            shifted.clone(),
        )
        .add_file(
            "/arkts-sdk-fixture/sdk2/openharmony/ets/kits/@kit.ArkUI.d.ts",
            KIT,
        );
    fixture
        .host
        .set_sdk(Arc::new(SdkModel::load(
            fixture.io.as_ref(),
            PathBuf::from("/arkts-sdk-fixture/sdk2"),
        )))
        .expect("the SDK generation publishes");
    // A replaced SDK is a new input generation: the server republishes the
    // project's inputs before it answers again, and the test models that step.
    let reload = fixture.host.preload_project();
    assert!(
        reload.report.failures.is_empty(),
        "the reload reports no failure: {:?}",
        reload.report.failures
    );

    let after = fixture.target(page, "height", 0);
    let second_root = PathBuf::from("/arkts-sdk-fixture/sdk2");
    assert_eq!(
        after.uri,
        path_to_uri(&second_root.join(WINDOW_DTS_REL))
            .parse::<lsp_types::Uri>()
            .expect("a valid declaration URI"),
        "the answer names the new root's declaration file"
    );
    assert_ne!(
        after.range, before.range,
        "and the declaration's own range moves with the new content"
    );
    assert_eq!(after.range, name_in(&shifted, "height: number;", "height"));
}

/// An edit that removes the declaration the chain reads leaves no stale
/// location behind: the declaration is a real input, not a cached answer.
#[test]
fn editing_the_declaring_sdk_file_drops_the_chain_answer() {
    let page = "\
import { window } from '@kit.ArkUI';

function probe(w: window.Window): number {
  return w.getWindowAvoidArea(0).topRect.height;
}
";
    let mut fixture = sdk_fixture(page);
    assert!(
        !fixture.definitions_at(page, "height", 0).is_empty(),
        "the fixture starts from a proved declaration"
    );
    let path = fixture.fixture.sdk_path(WINDOW_DTS_REL);
    let uri = path_to_uri(&path);
    fixture
        .host
        .open_document(Document::from_path(uri.clone(), &path, 1, WINDOW_DTS));
    let without_height = WINDOW_DTS.replace("    height: number;\n", "");
    fixture
        .host
        .change(
            &uri,
            2,
            &[lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: without_height,
            }],
        )
        .expect("edit the SDK declaration overlay");
    assert!(
        fixture.definitions_at(page, "height", 0).is_empty(),
        "the removed member answers no location: {:?}",
        fixture.definitions_at(page, "height", 0)
    );
}

/// The dependency's own package entry is a **re-export**; removing that
/// re-export removes the import's answer with it, and no hover of the removed
/// declaration's result survives.
#[test]
fn removing_a_dependency_reexport_invalidates_the_import() {
    const BARREL: &str = "export { expect, it } from './surface';\n";
    const SURFACE: &str = "\
export declare interface Assert {
  assertEqual(expected: number): void;
}

export declare function expect(actualValue?: number): Assert;

export declare function it(name: string, filter: number, func: Function): void;
";
    const PACKAGE: &str = "{ name: '@ohos/hypium', types: 'index.d.ts' }\n";
    let source = "\
import { expect } from '@ohos/hypium';

const value = expect(1);
";
    let mut fixture = host_for(
        SdkFixture::new()
            .project_file("oh-package.json5", OH_PACKAGE)
            .project_file("oh_modules/@ohos/hypium/oh-package.json5", PACKAGE)
            .project_file("oh_modules/@ohos/hypium/index.d.ts", BARREL)
            .project_file("oh_modules/@ohos/hypium/surface.d.ts", SURFACE)
            .project_file(TEST_REL, source),
        TEST_REL,
        source,
    );
    let surface_rel = "oh_modules/@ohos/hypium/surface.d.ts";
    let surface_uri = path_to_uri(&fixture.fixture.project_path(surface_rel));
    let at = position_of(source, "expect", 1);
    let before = definitions(&fixture.snapshot(), &fixture.open_uri, at);
    assert!(
        before
            .iter()
            .any(|location| location.uri.as_str() == surface_uri),
        "the re-export forwards the import to its declaration: {before:?}"
    );

    let barrel_path = fixture
        .fixture
        .project_path("oh_modules/@ohos/hypium/index.d.ts");
    let barrel_uri = path_to_uri(&barrel_path);
    fixture.host.open_document(Document::from_path(
        barrel_uri.clone(),
        &barrel_path,
        1,
        BARREL,
    ));
    fixture
        .host
        .change(
            &barrel_uri,
            2,
            &[lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "export { it } from './surface';\n".to_string(),
            }],
        )
        .expect("edit the package entry overlay");

    let after = definitions(&fixture.snapshot(), &fixture.open_uri, at);
    assert!(
        after
            .iter()
            .all(|location| location.uri.as_str() != surface_uri),
        "the removed re-export answers no declaration of the dependency: {after:?}"
    );
    if let Some(markdown) = fixture.hover_markdown(source, "expect", 1) {
        assert!(
            !markdown.contains("Assert"),
            "and no hover claims the removed declaration's result: {markdown:?}"
        );
    }
}

/// The **independent** attribution of an `sdk_ambient_complete=false` session
/// the missing SDK ambient surface is its own axis — an
/// unreadable ambient declaration makes the surface unknown, so an ambient name
/// lookup must fail closed — while the imported-dependency and chained-member
/// answers are read from the module graph and the declaration bodies, and keep
/// answering in that same session. The two causes are therefore never merged.
#[test]
fn an_incomplete_ambient_session_still_answers_imports_and_chains() {
    const TEST_IMPORT: &str = "\
import { expect } from '@ohos/hypium';

const value = expect(1);
";
    let page = "\
import { window } from '@kit.ArkUI';

function probe(w: window.Window): number {
  return w.getWindowAvoidArea(0).topRect.height;
}
";
    let fixture = SdkFixture::new()
        .sdk_file(WINDOW_DTS_REL, WINDOW_DTS)
        .sdk_file(KIT_REL, KIT)
        .sdk_file(
            "openharmony/ets/component/broken.d.ts",
            "declare class BrokenComponent {}\n",
        )
        .project_file("oh-package.json5", OH_PACKAGE)
        .project_file("oh_modules/@ohos/hypium/oh-package.json5", HYPIUM_PACKAGE)
        .project_file(HYPIUM_DTS_REL, HYPIUM_DTS)
        .project_file(TEST_REL, TEST_IMPORT)
        .project_file(PAGE_REL, page);
    let broken = fixture.sdk_path("openharmony/ets/component/broken.d.ts");
    let mut fixture = host_for_prepared(fixture, PAGE_REL, page, |io| {
        io.fail(&broken, "the ambient declaration cannot be read");
    });
    assert!(
        !fixture.snapshot().sdk_ambient_complete(),
        "an unreadable ambient declaration makes the surface unknown"
    );
    assert_eq!(
        fixture.target(page, "height", 0),
        fixture.sdk_location(WINDOW_DTS_REL, WINDOW_DTS, "height: number;", "height"),
        "the chained member is still read from the declaration body"
    );

    // The same session, the imported dependency: its declaration is a module
    // surface, not an ambient one, so the incomplete ambient axis is irrelevant.
    let test_path = fixture.fixture.project_path(TEST_REL);
    let test_uri = path_to_uri(&test_path);
    fixture.host.open_document(Document::from_path(
        test_uri.clone(),
        &test_path,
        1,
        TEST_IMPORT,
    ));
    let found = definitions(
        &fixture.snapshot(),
        &test_uri,
        position_of(TEST_IMPORT, "expect", 1),
    );
    let dependency_uri = path_to_uri(&fixture.fixture.project_path(HYPIUM_DTS_REL));
    assert!(
        found
            .iter()
            .any(|location| location.uri.as_str() == dependency_uri),
        "the installed export still answers its declaration: {found:?}"
    );
}

/// The other half of the `sdk_ambient_complete=false` attribution: an
/// **incomplete ambient bootstrap plan** over a **complete** SDK surface. The
/// plan is the load's own bounded batch (`MAX_BOOTSTRAP_FILES`), and when a
/// page names more ambient declarations than one batch may publish the plan
/// reports itself incomplete even though the SDK index saw every file.
///
/// This is the axis a real multi-module session trips (the page-side candidate
/// set is the project's, the SDK surface is complete), and it is deliberately
/// separate from the unreadable-declaration case above: both make
/// `sdk_ambient_complete` false, and neither changes the module-graph or
/// declaration-body answers pinned here.
#[test]
fn a_truncated_ambient_bootstrap_plan_keeps_import_and_chain_answers() {
    // One ambient declaration file per name, one more than the plan may
    // publish. The bound is read from the owner so this test does not need a
    // second copy of the number when the measured cap changes.
    let ambient_files = MAX_BOOTSTRAP_FILES + 1;
    let mut builder = SdkFixture::new()
        .sdk_file(WINDOW_DTS_REL, WINDOW_DTS)
        .sdk_file(KIT_REL, KIT)
        .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
        .project_file("oh-package.json5", OH_PACKAGE)
        .project_file("oh_modules/@ohos/hypium/oh-package.json5", HYPIUM_PACKAGE)
        .project_file(HYPIUM_DTS_REL, HYPIUM_DTS);
    let mut declarations = String::new();
    for index in 0..ambient_files {
        let name = format!("Ambient{index:02}");
        builder = builder.sdk_file(
            format!("openharmony/ets/component/ambient{index:02}.d.ts"),
            format!("declare class {name} {{}}\n"),
        );
        declarations.push_str(&format!("declare const value{index:02}: {name};\n"));
    }
    let source = format!(
        "\
import {{ window }} from '@kit.ArkUI';
import {{ expect }} from '@ohos/hypium';

{declarations}
function probe(w: window.Window): number {{
  const value = expect(1);
  const top = w.getWindowAvoidArea(0).topRect.height;
  return top + value;
}}
"
    );
    let fixture = host_for(builder.project_file(PAGE_REL, &source), PAGE_REL, &source);
    let snapshot = fixture.snapshot();
    assert!(
        snapshot.sdk.ambient_index().is_complete(),
        "the SDK's ambient surface was observed completely"
    );
    assert!(
        !snapshot.sdk_ambient_complete(),
        "the load's ambient bootstrap plan is the incomplete observation"
    );
    assert_eq!(
        fixture.target(&source, "height", 0),
        fixture.sdk_location(WINDOW_DTS_REL, WINDOW_DTS, "height: number;", "height"),
        "the chained member still answers its SDK declaration"
    );
    let found = fixture.definitions_at(&source, "expect", 1);
    let dependency_uri = path_to_uri(&fixture.fixture.project_path(HYPIUM_DTS_REL));
    assert!(
        found
            .iter()
            .any(|location| location.uri.as_str() == dependency_uri),
        "the installed dependency still answers its declaration: {found:?}"
    );
}

#[test]
fn sdk_throws_diagnostics_follow_the_bound_call_and_its_catch() {
    let page = concat!(
        "import { run } from '@ohos.throwing';\n",
        "run();\n",
        "try { run(); } catch (_) {}\n",
        "try { run(); } catch (_) { run(); }\n",
        "function shadow(run: () => void): void { run(); }\n",
    );
    let mut fixture = host_for(
        SdkFixture::new()
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                "/**\n * @throws {BusinessError} Invalid argument.\n */\nexport declare function run(): void;\n",
            )
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let (_, diagnostics) = arkts_lsp::features::diagnostics::document_diagnostics(
        &fixture.snapshot(),
        &fixture.open_uri,
        None,
    );

    let positions: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| {
            diagnostic.code == Some(lsp_types::NumberOrString::String("addTryCatch".into()))
        })
        .map(|diagnostic| {
            (
                diagnostic.range.start.line,
                diagnostic.range.start.character,
            )
        })
        .collect();
    assert_eq!(positions, [(1, 0), (3, 27)], "{diagnostics:?}");
    let diagnostic = diagnostics
        .into_iter()
        .find(|item| item.range.start.line == 1)
        .unwrap();
    let params = lsp_types::CodeActionParams {
        text_document: lsp_types::TextDocumentIdentifier::new(fixture.open_uri.parse().unwrap()),
        range: diagnostic.range,
        context: lsp_types::CodeActionContext {
            diagnostics: vec![diagnostic],
            only: Some(vec![lsp_types::CodeActionKind::QUICKFIX]),
            trigger_kind: None,
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    let actions = arkts_lsp::features::routing::document_code_actions(&fixture.snapshot(), &params);
    let [action] = actions.as_slice() else {
        panic!("expected one quickfix: {actions:?}");
    };
    assert_eq!(action.title, "Wrap with try/catch");
    let Some(lsp_types::DocumentChanges::Edits(changes)) = action
        .edit
        .as_ref()
        .and_then(|edit| edit.document_changes.as_ref())
    else {
        panic!("expected a versioned edit");
    };
    assert_eq!(changes[0].text_document.version, Some(1));
    let [lsp_types::OneOf::Left(edit)] = changes[0].edits.as_slice() else {
        panic!("expected one text edit");
    };
    let doc = Document::from_path(
        fixture.open_uri.clone(),
        &fixture.fixture.project_path(PAGE_REL),
        1,
        page,
    );
    let start = doc.line_index().offset(page, edit.range.start);
    let end = doc.line_index().offset(page, edit.range.end);
    let mut fixed = page.to_owned();
    assert_eq!(&page[usize::from(start)..usize::from(end)], "run();");
    fixed.replace_range(usize::from(start)..usize::from(end), &edit.new_text);
    assert!(fixed.contains("throw error as Error;"));
    fixture.host.open_document(Document::from_path(
        fixture.open_uri.clone(),
        &fixture.fixture.project_path(PAGE_REL),
        2,
        &fixed,
    ));
    let snapshot = fixture.snapshot();
    assert!(arkts_lsp::features::routing::document_code_actions(&snapshot, &params).is_empty());
    let (_, checked) =
        arkts_lsp::features::diagnostics::document_diagnostics(&snapshot, &fixture.open_uri, None);
    assert_eq!(
        checked.iter().filter(|item| matches!(&item.code, Some(lsp_types::NumberOrString::String(code)) if code == "addTryCatch")).count(),
        1,
        "{checked:?}",
    );
}

#[test]
fn sdk_throws_diagnostics_follow_typed_local_receivers() {
    let page = concat!(
        "import { Service } from '@ohos.throwing';\n",
        "function call(service: Service): void { service.run(); }\n",
        "function fake(service: { run: () => void }): void { service.run(); }\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                "export declare class Service {\n/**\n * @throws {BusinessError} Invalid argument.\n */\nrun(): void;\n}\n",
            )
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let (_, diagnostics) = arkts_lsp::features::diagnostics::document_diagnostics(
        &fixture.snapshot(),
        &fixture.open_uri,
        None,
    );
    let exceptions: Vec<_> = diagnostics.iter().filter(|item| {
        matches!(&item.code, Some(lsp_types::NumberOrString::String(code)) if code == "addTryCatch")
    }).collect();
    assert_eq!(exceptions.len(), 1, "{diagnostics:?}");
    assert_eq!(exceptions[0].range.start.line, 1);
}

#[test]
fn sdk_throws_diagnostics_follow_call_result_locals() {
    let page = concat!(
        "import { createRandom } from '@ohos.crypto';\n",
        "function random(): number {\n",
        "  let source = createRandom();\n",
        "  return source.generateRandomSync(1).data[0];\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(
                "openharmony/ets/api/@ohos.crypto.d.ts",
                concat!(
                    "export declare interface Random {\n",
                    "/**\n * @throws {BusinessError} 1400001 - invalid argument\n */\n",
                    "generateRandomSync(length: number): { data: Uint8Array };\n",
                    "}\n",
                    "export declare function createRandom(): Random;\n",
                ),
            )
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let [diagnostic] = exceptions.as_slice() else {
        panic!("expected the local call-result receiver: {exceptions:?}");
    };
    assert_eq!(diagnostic.range.start.line, 3);
    assert_eq!(diagnostic.range.start.character, 16);
}

#[test]
fn sdk_throws_diagnostics_follow_nullable_annotated_locals() {
    let page = concat!(
        "import * as sdk from '@ohos.throwing';\n",
        "function call(): void {\n",
        "  let service: sdk.Service | null = sdk.factory();\n",
        "  service.run();\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "export declare class Service {\n",
                    "/**\n * @throws {BusinessError} Invalid argument.\n */\n",
                    "run(): void;\n",
                    "}\n",
                    "export declare function factory(): Service;\n",
                ),
            )
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let [diagnostic] = exceptions.as_slice() else {
        panic!("expected the annotated local receiver: {exceptions:?}");
    };
    assert_eq!(diagnostic.range.start.line, 3);
    assert_eq!(diagnostic.range.start.character, 10);
}

#[test]
fn sdk_throws_diagnostics_follow_optional_component_fields() {
    let page = concat!(
        "import { Service } from '@ohos.throwing';\n",
        "@Component\n",
        "struct Page {\n",
        "  source?: Service;\n",
        "  build() {\n",
        "    this.source?.run();\n",
        "  }\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(CONTEXT_COMMON_REL, CONTEXT_COMMON)
            .sdk_file(CONTEXT_API_REL, CONTEXT_API)
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "export declare class Service {\n",
                    "/**\n * @throws {BusinessError} Invalid argument.\n */\n",
                    "run(): void;\n",
                    "}\n",
                ),
            )
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let [diagnostic] = exceptions.as_slice() else {
        panic!("expected the optional component field: {exceptions:?}");
    };
    assert_eq!(diagnostic.range.start.line, 5);
    assert_eq!(diagnostic.range.start.character, 17);
}

#[test]
fn sdk_throws_diagnostics_follow_optional_class_fields() {
    let page = concat!(
        "import { Service } from '@ohos.throwing';\n",
        "class Caller {\n",
        "  source?: Service;\n",
        "  run(): void {\n",
        "    this.source?.run();\n",
        "  }\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "export declare class Service {\n",
                    "/**\n * @throws {BusinessError} Invalid argument.\n */\n",
                    "run(): void;\n",
                    "}\n",
                ),
            )
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let [diagnostic] = exceptions.as_slice() else {
        panic!("expected the optional class field: {exceptions:?}");
    };
    assert_eq!(diagnostic.range.start.line, 4);
    assert_eq!(diagnostic.range.start.character, 17);
}

#[test]
fn sdk_throws_diagnostics_follow_kit_namespace_types() {
    let page = concat!(
        "import { camera } from '@kit.CameraKit';\n",
        "@Component\n",
        "struct Page {\n",
        "  source?: camera.Service;\n",
        "  build() {\n",
        "    let local: camera.Service | null = this.source ?? null;\n",
        "    local?.run();\n",
        "    this.source?.run();\n",
        "  }\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(CONTEXT_COMMON_REL, CONTEXT_COMMON)
            .sdk_file(CONTEXT_API_REL, CONTEXT_API)
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .sdk_file(
                "openharmony/ets/api/@kit.CameraKit.d.ts",
                concat!(
                    "export namespace camera {\n",
                    "  export class Service {\n",
                    "    /**\n",
                    "     * @throws {BusinessError} Invalid argument.\n",
                    "     */\n",
                    "    run(): void;\n",
                    "  }\n",
                    "}\n",
                ),
            )
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let lines: Vec<_> = exceptions
        .iter()
        .map(|diagnostic| diagnostic.range.start.line)
        .collect();
    assert_eq!(lines, [6, 7], "{exceptions:?}");
}

#[test]
fn sdk_throws_diagnostics_follow_typed_callbacks_of_kit_namespaces() {
    let page = concat!(
        "import { window } from '@kit.ArkUI';\n",
        "window.getLastWindow().then((windowStage: window.Window) => {\n",
        "  windowStage.setWindowPrivacyMode(true);\n",
        "});\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(
                "openharmony/ets/api/@kit.ArkUI.d.ts",
                concat!(
                    "export namespace window {\n",
                    "  export class Window {\n",
                    "    /**\n",
                    "     * @throws {BusinessError} Invalid argument.\n",
                    "     */\n",
                    "    setWindowPrivacyMode(isPrivacyMode: boolean): Promise<void>;\n",
                    "  }\n",
                    "  export function getLastWindow(): Promise<Window>;\n",
                    "}\n",
                ),
            )
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let [diagnostic] = exceptions.as_slice() else {
        panic!("expected the typed kit callback parameter: {exceptions:?}");
    };
    assert_eq!(diagnostic.range.start.line, 2);
    assert_eq!(diagnostic.range.start.character, 14);
    assert_eq!(
        diagnostic.code,
        Some(lsp_types::NumberOrString::String("addAsyncCatch".into()))
    );
}

#[test]
fn sdk_throws_diagnostics_follow_typed_callback_parameters() {
    let page = concat!(
        "import { Service } from '@ohos.throwing';\n",
        "function accept(callback: (service: Service) => void): void {\n",
        "  callback;\n",
        "}\n",
        "accept((service: Service) => {\n",
        "  service.run();\n",
        "});\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "export declare class Service {\n",
                    "/**\n * @throws {BusinessError} Invalid argument.\n */\n",
                    "run(): void;\n",
                    "}\n",
                ),
            )
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let [diagnostic] = exceptions.as_slice() else {
        panic!("expected the typed callback parameter: {exceptions:?}");
    };
    assert_eq!(diagnostic.range.start.line, 5);
    assert_eq!(diagnostic.range.start.character, 10);
}

#[test]
fn sdk_throws_diagnostics_distinguish_awaited_and_callback_overloads() {
    let page = concat!(
        "import * as sdk from '@ohos.throwing';\n",
        "async function run(input: sdk.Input, output: sdk.Output, settings: sdk.Setting): Promise<void> {\n",
        "  await input.open();\n",
        "  output.capture(settings);\n",
        "  output.capture((_err: Error) => {});\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "export type AsyncCallback<T> = (err: Error, data: T) => void;\n",
                    "export interface Setting { quality: number }\n",
                    "export declare class Input {\n",
                    "/**\n * @throws {BusinessError} camera unavailable\n */\n",
                    "open(): Promise<void>;\n",
                    "}\n",
                    "export declare class Output {\n",
                    "/**\n * @throws {BusinessError} camera unavailable\n */\n",
                    "capture(callback: AsyncCallback<void>): void;\n",
                    "/**\n * @throws {BusinessError} camera unavailable\n */\n",
                    "capture(): Promise<void>;\n",
                    "/**\n * @throws {BusinessError} camera unavailable\n */\n",
                    "capture(setting: Setting, callback: AsyncCallback<void>): void;\n",
                    "/**\n * @throws {BusinessError} camera unavailable\n */\n",
                    "capture(setting: Setting): Promise<void>;\n",
                    "}\n",
                ),
            )
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let found: Vec<_> = exceptions
        .iter()
        .map(|item| (item.range.start.line, item.code.clone()))
        .collect();
    assert_eq!(
        found,
        [
            (
                2,
                Some(lsp_types::NumberOrString::String("addTryCatch".into()))
            ),
            (
                3,
                Some(lsp_types::NumberOrString::String("addAsyncCatch".into()))
            ),
        ]
    );
}

#[test]
fn sdk_throws_diagnostics_scope_await_to_the_operand_call() {
    let page = concat!(
        "import { promiseArg, wrapper } from '@ohos.throwing';\n",
        "async function run(): Promise<void> {\n",
        "  await wrapper(promiseArg());\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "/**\n * @throws {BusinessError} wrapper failed\n */\n",
                    "export declare function wrapper(value: object): void;\n",
                    "/**\n * @throws {BusinessError} argument failed\n */\n",
                    "export declare function promiseArg(): Promise<void>;\n",
                ),
            )
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let found: Vec<_> = exceptions
        .iter()
        .map(|diagnostic| (diagnostic.range.start.character, diagnostic.code.clone()))
        .collect();
    assert_eq!(
        found,
        [
            (
                8,
                Some(lsp_types::NumberOrString::String("addTryCatch".into()))
            ),
            (
                16,
                Some(lsp_types::NumberOrString::String("addAsyncCatch".into()))
            ),
        ],
        "{exceptions:?}"
    );
}

#[test]
fn sdk_throws_diagnostics_fail_closed_for_malformed_or_unknown_signatures() {
    let page = concat!(
        "import { ambiguous, malformed, unknown } from '@ohos.throwing';\n",
        "malformed(1);\n",
        "unknown(1);\n",
        "ambiguous(1);\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "/**\n * @throws {BusinessError} malformed declaration\n */\n",
                    "export declare function malformed(value): void;\n",
                    "/**\n * @throws {BusinessError} unknown declaration\n */\n",
                    "export declare function unknown(value: MissingType): void;\n",
                    "/**\n * @throws {BusinessError} sync overload\n */\n",
                    "export declare function ambiguous(value: number): void;\n",
                    "/**\n * @throws {BusinessError} async overload\n */\n",
                    "export declare function ambiguous(value: string): Promise<void>;\n",
                ),
            )
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let [diagnostic] = exceptions.as_slice() else {
        panic!("expected only the literal-compatible overload: {exceptions:?}");
    };
    assert_eq!(diagnostic.range.start.line, 3);
    assert_eq!(
        diagnostic.code,
        Some(lsp_types::NumberOrString::String("addTryCatch".into()))
    );
}

#[test]
fn sdk_throws_diagnostics_resolve_error_first_callback_aliases() {
    let page = concat!(
        "import { errorFirst, ErrorFirst } from '@ohos.throwing';\n",
        "function run(callback: ErrorFirst<void>): void {\n",
        "  errorFirst(callback);\n",
        "  errorFirst((_err: BusinessError) => {});\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "export type ErrorFirst<T> = (err: BusinessError, data: T) => void;\n",
                    "/**\n * @throws {BusinessError} operation failed\n */\n",
                    "export declare function errorFirst(callback: ErrorFirst<void>): void;\n",
                ),
            )
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    assert!(
        exception_diagnostics(&fixture).is_empty(),
        "an error-first callback alias owns the failure"
    );
}

#[test]
fn sdk_throws_diagnostics_keep_event_callbacks_synchronous() {
    let page = concat!(
        "import { watch } from '@ohos.throwing';\n",
        "function run(): void {\n",
        "  watch('gravity', (_value: number) => {});\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "export type Callback<T> = (value: T) => void;\n",
                    "/**\n * @throws {BusinessError} registration failed\n */\n",
                    "export declare function watch(event: string, callback: Callback<number>): void;\n",
                ),
            )
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let [diagnostic] = exceptions.as_slice() else {
        panic!("expected the synchronous event registration: {exceptions:?}");
    };
    assert_eq!(diagnostic.range.start.line, 2);
    assert_eq!(diagnostic.range.start.character, 2);
    assert_eq!(
        diagnostic.code,
        Some(lsp_types::NumberOrString::String("addTryCatch".into()))
    );
}

#[test]
fn sdk_throws_diagnostics_follow_nested_component_field_types() {
    let page = concat!(
        "import { Holder } from '@ohos.throwing';\n",
        "@Component\n",
        "struct Page {\n",
        "  holder?: Holder;\n",
        "  run() {\n",
        "    this.holder?.surface?.scaleSync(1, 1);\n",
        "  }\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(CONTEXT_COMMON_REL, CONTEXT_COMMON)
            .sdk_file(CONTEXT_API_REL, CONTEXT_API)
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "export declare class Surface {\n",
                    "/**\n * @throws {BusinessError} invalid argument.\n */\n",
                    "scaleSync(x: number, y: number): void;\n",
                    "}\n",
                    "export declare class Holder { surface?: Surface; }\n",
                ),
            )
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let [diagnostic] = exceptions.as_slice() else {
        panic!("expected the nested component field receiver: {exceptions:?}");
    };
    assert_eq!(diagnostic.range.start.line, 5);
    assert_eq!(diagnostic.range.start.character, 26);
}

#[test]
fn sdk_throws_diagnostics_follow_parameter_call_result_members() {
    let page = concat!(
        "import { UIContext } from '@ohos.throwing';\n",
        "function show(ctx: UIContext): void {\n",
        "  ctx.getPromptAction().showToast({ message: 'hi' });\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "export declare class PromptAction {\n",
                    "/**\n * @throws {BusinessError} invalid argument.\n */\n",
                    "showToast(message: string): void;\n",
                    "}\n",
                    "export declare class UIContext {\n",
                    "getPromptAction(): PromptAction;\n",
                    "}\n",
                ),
            )
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let [diagnostic] = exceptions.as_slice() else {
        panic!("expected the parameter call-result receiver: {exceptions:?}");
    };
    assert_eq!(diagnostic.range.start.line, 2);
    assert_eq!(diagnostic.range.start.character, 24);
}

#[test]
fn sdk_throws_diagnostics_keep_known_scalar_signatures() {
    let page = concat!(
        "import { UIContext } from '@ohos.throwing';\n",
        "function closeDialog(context: UIContext, dialogId: number): void {\n",
        "  context.getPromptAction().closeCustomDialog(dialogId);\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "export declare class PromptAction {\n",
                    "/**\n * @throws {BusinessError} invalid argument.\n */\n",
                    "closeCustomDialog(dialogId: number): void;\n",
                    "}\n",
                    "export declare class UIContext {\n",
                    "getPromptAction(): PromptAction;\n",
                    "}\n",
                ),
            )
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let [diagnostic] = exceptions.as_slice() else {
        panic!("expected the known scalar signature: {exceptions:?}");
    };
    assert_eq!(diagnostic.range.start.line, 2);
    assert_eq!(diagnostic.range.start.character, 28);
}

#[test]
fn sdk_throws_diagnostics_follow_struct_field_annotation_chains() {
    let page = concat!(
        "import { Comp } from '@ohos.throwing';\n",
        "@Component\n",
        "struct Page {\n",
        "  utils?: Comp.Utils;\n",
        "  run() {\n",
        "    this.utils?.getRectangleById('area');\n",
        "  }\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(CONTEXT_COMMON_REL, CONTEXT_COMMON)
            .sdk_file(CONTEXT_API_REL, CONTEXT_API)
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "export namespace Comp {\n",
                    "  export class Utils {\n",
                    "    /**\n     * @throws {BusinessError} missing component\n     */\n",
                    "    getRectangleById(id: string): object;\n",
                    "  }\n",
                    "}\n",
                ),
            )
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let [diagnostic] = exceptions.as_slice() else {
        panic!("expected the struct field annotation chain: {exceptions:?}");
    };
    assert_eq!(diagnostic.range.start.line, 5);
    assert_eq!(diagnostic.range.start.character, 16);
}

#[test]
fn sdk_throws_diagnostics_follow_nested_call_result_members() {
    let page = concat!(
        "import { createAtManager } from '@ohos.throwing';\n",
        "function run(): void {\n",
        "  createAtManager().requestPermissionsFromUser('camera');\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "export declare class AtManager {\n",
                    "  /**\n   * @throws {BusinessError} permission failure\n   */\n",
                    "  requestPermissionsFromUser(permissions: string): Promise<void>;\n",
                    "}\n",
                    "export declare function createAtManager(): AtManager;\n",
                ),
            )
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let [diagnostic] = exceptions.as_slice() else {
        panic!("expected the nested call-result receiver: {exceptions:?}");
    };
    assert_eq!(diagnostic.range.start.line, 2);
    assert_eq!(diagnostic.range.start.character, 20);
    assert_eq!(
        diagnostic.code,
        Some(lsp_types::NumberOrString::String("addAsyncCatch".into()))
    );
}

#[test]
fn sdk_throws_diagnostics_bind_imported_sync_functions() {
    let page = concat!(
        "import fs from '@ohos.throwing';\n",
        "function run(path: string): void {\n",
        "  fs.openSync(path);\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "declare namespace fileIo {\n",
                    "  export class File { fd: number; }\n",
                    "  /**\n   * @throws {BusinessError} open failure\n   */\n",
                    "  export function openSync(path: string): File;\n",
                    "}\n",
                    "export default fileIo;\n",
                ),
            )
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let [diagnostic] = exceptions.as_slice() else {
        panic!("expected the imported synchronous function: {exceptions:?}");
    };
    assert_eq!(diagnostic.range.start.line, 2);
    assert_eq!(diagnostic.range.start.character, 5);
}

#[test]
fn sdk_throws_diagnostics_ignore_401_only_declarations() {
    let page = concat!(
        "import { closePreview, createAnimator } from '@ohos.throwing';\n",
        "class Page {\n",
        "  animator = createAnimator();\n",
        "  close(context: Context): void {\n",
        "    closePreview(context);\n",
        "  }\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "export interface Context {}\n",
                    "export interface AnimatorResult {}\n",
                    "/**\n * @throws { BusinessError } 401 - Invalid parameter.\n */\n",
                    "export declare function createAnimator(): AnimatorResult;\n",
                    "/**\n * @throws { BusinessError } 401 - Invalid parameter.\n */\n",
                    "export declare function closePreview(context: Context): Promise<void>;\n",
                ),
            )
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    assert!(
        exception_diagnostics(&fixture).is_empty(),
        "an SDK declaration whose active claims are only BusinessError 401 is not checked"
    );
}

#[test]
fn sdk_throws_diagnostics_ignore_only_the_exact_401_code() {
    // 401 is ignored as a parameter-validation code, but 4010/4011 are
    // distinct failures: a prefix test would silently drop their `@throws`.
    let page = concat!(
        "import { only401, code4010, code4011 } from '@ohos.throwing';\n",
        "function run(): void {\n",
        "  only401();\n",
        "  code4010();\n",
        "  code4011();\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "/**\n * @throws { BusinessError } 401 - Invalid parameter.\n */\n",
                    "export declare function only401(): void;\n",
                    "/**\n * @throws { BusinessError } 4010 - Service exception.\n */\n",
                    "export declare function code4010(): void;\n",
                    "/**\n * @throws { BusinessError } 4011 - Another failure.\n */\n",
                    "export declare function code4011(): void;\n",
                ),
            )
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let lines: Vec<_> = exceptions
        .iter()
        .map(|diagnostic| diagnostic.range.start.line)
        .collect();
    assert_eq!(lines, [3, 4], "{exceptions:?}");
}

#[test]
fn sdk_throws_diagnostics_use_the_selected_overload_throw_claims() {
    let page = concat!(
        "import { off, SensorId } from '@ohos.throwing';\n",
        "function run(): void {\n",
        "  off(SensorId.GRAVITY);\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "export enum SensorId { GRAVITY }\n",
                    "/**\n * @throws { BusinessError } 401 - Parameter error.\n */\n",
                    "export declare function off(type: SensorId.GRAVITY, callback?: () => void): void;\n",
                    "/**\n * @throws { BusinessError } 14500101 - Service exception.\n */\n",
                    "export declare function off(type: SensorId.GRAVITY, info?: object, callback?: () => void): void;\n",
                ),
            )
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    assert!(
        exception_diagnostics(&fixture).is_empty(),
        "the selected one-argument overload has only a 401 claim"
    );
}

#[test]
fn sdk_throws_diagnostics_require_awaited_promises_inside_try() {
    let page = concat!(
        "import { capture } from '@ohos.throwing';\n",
        "async function run(): Promise<void> {\n",
        "  try {\n",
        "    capture();\n",
        "    await capture();\n",
        "  } catch (_) {}\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "/**\n * @throws { BusinessError } 1400001 - Capture failed.\n */\n",
                    "export declare function capture(): Promise<void>;\n",
                ),
            )
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let [diagnostic] = exceptions.as_slice() else {
        panic!("expected only the unawaited promise: {exceptions:?}");
    };
    assert_eq!(diagnostic.range.start.line, 3);
    assert_eq!(
        diagnostic.code,
        Some(lsp_types::NumberOrString::String("addAsyncCatch".into()))
    );
}

#[test]
fn sdk_throws_diagnostics_preserve_asserted_local_types() {
    let page = concat!(
        "import { getContext, UIAbilityContext, Want } from '@ohos.throwing';\n",
        "function run(): void {\n",
        "  const context = getContext() as UIAbilityContext;\n",
        "  context.startAbility({} as Want);\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "export interface Context {}\n",
                    "export interface Want {}\n",
                    "export interface UIAbilityContext extends Context {\n",
                    "  /**\n   * @throws { BusinessError } 16000001 - Ability not found.\n   */\n",
                    "  startAbility(want: Want): Promise<void>;\n",
                    "}\n",
                    "export declare function getContext(): Context;\n",
                ),
            )
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let [diagnostic] = exceptions.as_slice() else {
        panic!("expected the asserted UIAbilityContext call: {exceptions:?}");
    };
    assert_eq!(diagnostic.range.start.line, 3);
    assert_eq!(
        diagnostic.code,
        Some(lsp_types::NumberOrString::String("addAsyncCatch".into()))
    );
}

#[test]
fn sdk_throws_diagnostics_resolve_namespace_export_rows() {
    let page = concat!(
        "import fs from '@ohos.throwing';\n",
        "function run(path: string): void {\n",
        "  fs.openSync(path);\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "interface File { fd: number; }\n",
                    "declare namespace fileIo { export { File, openSync }; }\n",
                    "/**\n * @throws { BusinessError } 13900002 - No such file or directory.\n */\n",
                    "declare function openSync(path: string): File;\n",
                    "export default fileIo;\n",
                ),
            )
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let [diagnostic] = exceptions.as_slice() else {
        panic!("expected the namespace re-exported function: {exceptions:?}");
    };
    assert_eq!(diagnostic.range.start.line, 2);
    assert_eq!(diagnostic.range.start.character, 5);
}

#[test]
fn an_ambient_import_type_alias_exposes_the_exported_members() {
    let page =
        "function notify(context: UIContext): void { context.getPromptAction().showToast(); }";
    let common = "declare type UIContext = import('../api/@ohos.arkui.UIContext').UIContext;\n";
    let api_rel = "openharmony/ets/api/@ohos.arkui.UIContext.d.ts";
    let api = "export declare class UIContext { getPromptAction(): PromptAction; }\nexport declare class PromptAction { showToast(): void; }\n";
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file("openharmony/ets/component/common.d.ts", common)
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .sdk_file(api_rel, api)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );

    let snapshot = fixture.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let api_path = fixture.fixture.sdk_path(api_rel);
    assert!(
        snapshot.file_id_for_path(&api_path).is_some(),
        "the type import publishes its dependency"
    );
    assert!(
        graph.resolve_export(&api_path, "UIContext").is_some(),
        "the API exports its class"
    );
    let surface = arkts_lsp::analysis::sdk_surface::SdkSurface::new(&snapshot, &graph);
    let aliases = surface.ambient_group("UIContext");
    assert_eq!(aliases.len(), 1);
    assert!(
        surface.member_of(&aliases[0], "getPromptAction").is_some(),
        "the alias exposes its SDK class members"
    );

    for name in ["getPromptAction", "showToast"] {
        assert_eq!(
            fixture.target(page, name, 0),
            fixture.sdk_location(api_rel, api, name, name)
        );
        assert!(
            fixture
                .hover_markdown(page, name, 0)
                .is_some_and(|hover| hover.contains(name))
        );
    }
}

#[test]
fn a_component_instance_inherits_the_sdk_context_chain() {
    let page =
        "@Component struct Page { build() { this.getUIContext().getPromptAction().showToast(); } }";
    let common_rel = "openharmony/ets/component/common.d.ts";
    let common = "declare type UIContext = import('../api/@ohos.arkui.UIContext').UIContext;\ndeclare class BaseCustomComponent { getUIContext(): UIContext; }\n";
    let api_rel = "openharmony/ets/api/@ohos.arkui.UIContext.d.ts";
    let api = "export declare class UIContext { getPromptAction(): PromptAction; }\nexport declare class PromptAction { showToast(): void; }\n";
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(common_rel, common)
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .sdk_file(api_rel, api)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );

    for (path, declaration, name) in [
        (common_rel, common, "getUIContext"),
        (api_rel, api, "getPromptAction"),
        (api_rel, api, "showToast"),
    ] {
        assert_eq!(
            fixture.target(page, name, 0),
            fixture.sdk_location(path, declaration, name, name)
        );
    }
}

#[test]
fn every_component_decorator_inherits_the_sdk_context_chain() {
    let common_rel = "openharmony/ets/component/common.d.ts";
    let common = "declare type UIContext = import('../api/@ohos.arkui.UIContext').UIContext;\ndeclare class BaseCustomComponent { getUIContext(): UIContext; }\ndeclare class CustomComponent extends BaseCustomComponent {}\n";
    let api_rel = "openharmony/ets/api/@ohos.arkui.UIContext.d.ts";
    let api = "export declare class UIContext { getPromptAction(): PromptAction; }\nexport declare class PromptAction { showToast(): void; }\n";

    // `@Component`, `@ComponentV2` and `@CustomDialog` all compile to a
    // `BaseCustomComponent` instance, so every step of the chain defines to
    // the SDK declaration in each of them.
    for decorator in ["@Component", "@ComponentV2", "@CustomDialog"] {
        let page = format!(
            "{decorator}\nstruct Dialog {{\n  build() {{\n    this.getUIContext().getPromptAction().showToast();\n  }}\n}}\n"
        );
        let fixture = host_for(
            SdkFixture::new()
                .sdk_file(common_rel, common)
                .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
                .sdk_file(api_rel, api)
                .project_file(PAGE_REL, &page),
            PAGE_REL,
            &page,
        );
        for (path, declaration, name) in [
            (common_rel, common, "getUIContext"),
            (api_rel, api, "getPromptAction"),
            (api_rel, api, "showToast"),
        ] {
            assert_eq!(
                fixture.target(&page, name, 0),
                fixture.sdk_location(path, declaration, name, name),
                "{decorator} instance answers the {name} declaration"
            );
        }
    }

    // The contrast: the inheritance is the decorator's fact. A struct without
    // a component decorator and a class are not component instances, so no
    // step of the same chain is answered — the walk never guesses a body.
    for plain in [
        "struct Plain {\n  build() {\n    this.getUIContext().getPromptAction().showToast();\n  }\n}\n",
        "class Plain {\n  run() {\n    this.getUIContext().getPromptAction().showToast();\n  }\n}\n",
    ] {
        let fixture = host_for(
            SdkFixture::new()
                .sdk_file(common_rel, common)
                .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
                .sdk_file(api_rel, api)
                .project_file(PAGE_REL, plain),
            PAGE_REL,
            plain,
        );
        for name in ["getUIContext", "getPromptAction", "showToast"] {
            assert!(
                fixture.definitions_at(plain, name, 0).is_empty(),
                "a non-component receiver answers no {name} declaration: {:?}",
                fixture.definitions_at(plain, name, 0)
            );
        }
    }
}

#[test]
fn an_import_type_alias_requires_a_real_export() {
    let page = "function run(context: Context): void { context.runTask(); }";
    let common = "declare type Context = import('../api/@ohos.context').TaskContext;\ndeclare class TaskContext { runTask(): void; }\n";
    let api = "declare class TaskContext { runTask(): void; }\nexport {};\n";
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file("openharmony/ets/component/common.d.ts", common)
            .sdk_file("openharmony/ets/api/@ohos.context.d.ts", api)
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );

    assert!(fixture.definitions_at(page, "runTask", 0).is_empty());
}

/// The SDK shape a custom component instance reaches its context through: the
/// ambient `UIContext` alias and the instance base, then the context classes.
const CONTEXT_COMMON: &str = "declare type UIContext = import('../api/@ohos.arkui.UIContext').UIContext;\ndeclare class BaseCustomComponent { getUIContext(): UIContext; }\n";
const CONTEXT_COMMON_REL: &str = "openharmony/ets/component/common.d.ts";
const CONTEXT_API_REL: &str = "openharmony/ets/api/@ohos.arkui.UIContext.d.ts";
const CONTEXT_API: &str = "export declare class UIContext {\n  getPromptAction(): PromptAction;\n}\nexport declare class PromptAction {\n/**\n * @throws {BusinessError} 1400001 - parameter error\n */\n  showToast(options: object): void;\n}\n";

fn context_fixture(page: &str) -> Fixture {
    host_for(
        SdkFixture::new()
            .sdk_file(CONTEXT_COMMON_REL, CONTEXT_COMMON)
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .sdk_file(CONTEXT_API_REL, CONTEXT_API)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    )
}

fn exception_diagnostics(fixture: &Fixture) -> Vec<lsp_types::Diagnostic> {
    diagnostics_with_exception_code(fixture, &["addTryCatch", "addAsyncCatch"])
}

fn diagnostics_with_exception_code(
    fixture: &Fixture,
    codes: &[&str],
) -> Vec<lsp_types::Diagnostic> {
    let (_, diagnostics) = arkts_lsp::features::diagnostics::document_diagnostics(
        &fixture.snapshot(),
        &fixture.open_uri,
        None,
    );
    diagnostics
        .into_iter()
        .filter(|item| {
            matches!(&item.code, Some(lsp_types::NumberOrString::String(code)) if codes.contains(&code.as_str()))
        })
        .collect()
}

#[test]
fn sdk_throws_diagnostics_reach_component_context_chains_and_their_quickfix() {
    // The receiver chain starts at a component instance's `this`: the body map
    // must lower a struct's method body, the projection must give `this` the
    // SDK component base, and every call result must resolve in the module that
    // declares it (`getPromptAction(): PromptAction` is written in the SDK API
    // file, not in the requesting page).
    let page = "@Component struct Page { build() { this.getUIContext().getPromptAction().showToast({ message: 'hi' }); } }";
    let mut fixture = context_fixture(page);

    let snapshot = fixture.snapshot();
    let file = snapshot
        .file_id_for_path(&fixture.fixture.project_path(PAGE_REL))
        .unwrap();
    let parsed = snapshot.parse_id(file).unwrap();
    assert_eq!(
        snapshot.body_map_of(&parsed).defs().len(),
        0,
        "the shared body map keeps its pre-struct contract"
    );
    assert_eq!(
        arkts_lsp::analysis::body::BodyMap::lower_struct_members(
            &parsed.output,
            &snapshot.lowering_of(&parsed),
        )
        .defs()
        .len(),
        1,
        "the SDK-exception stage lowers the struct's method body itself"
    );

    let exceptions = exception_diagnostics(&fixture);
    assert_eq!(exceptions.len(), 1, "{exceptions:?}");
    assert_eq!(
        exceptions[0].range.start,
        lsp_types::Position::new(0, 73),
        "the diagnostic covers the throwing callee `showToast`"
    );

    // The quickfix is offered for that exact diagnostic and carries a
    // version-bound edit that wraps the whole expression statement.
    let params = lsp_types::CodeActionParams {
        text_document: lsp_types::TextDocumentIdentifier::new(fixture.open_uri.parse().unwrap()),
        range: exceptions[0].range,
        context: lsp_types::CodeActionContext {
            diagnostics: vec![exceptions[0].clone()],
            only: Some(vec![lsp_types::CodeActionKind::QUICKFIX]),
            trigger_kind: None,
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    let actions = arkts_lsp::features::routing::document_code_actions(&snapshot, &params);
    let [action] = actions.as_slice() else {
        panic!("expected one quickfix: {actions:?}");
    };
    assert_eq!(action.title, "Wrap with try/catch");
    let Some(lsp_types::DocumentChanges::Edits(changes)) = action
        .edit
        .as_ref()
        .and_then(|edit| edit.document_changes.as_ref())
    else {
        panic!("expected a versioned edit");
    };
    assert_eq!(changes[0].text_document.version, Some(1));
    let [lsp_types::OneOf::Left(edit)] = changes[0].edits.as_slice() else {
        panic!("expected one text edit");
    };
    let doc = Document::from_path(
        fixture.open_uri.clone(),
        &fixture.fixture.project_path(PAGE_REL),
        1,
        page,
    );
    let start = doc.line_index().offset(page, edit.range.start);
    let end = doc.line_index().offset(page, edit.range.end);
    assert_eq!(
        &page[usize::from(start)..usize::from(end)],
        "this.getUIContext().getPromptAction().showToast({ message: 'hi' });"
    );
    assert!(edit.new_text.starts_with("try {\n"));
    assert!(edit.new_text.contains("throw error as Error;"));

    // Applying it and re-checking removes exactly this diagnostic and leaves no
    // stale action behind.
    let mut fixed = page.to_owned();
    fixed.replace_range(usize::from(start)..usize::from(end), &edit.new_text);
    fixture.host.open_document(Document::from_path(
        fixture.open_uri.clone(),
        &fixture.fixture.project_path(PAGE_REL),
        2,
        &fixed,
    ));
    let snapshot = fixture.snapshot();
    assert!(exception_diagnostics(&fixture).is_empty());
    assert!(
        arkts_lsp::features::routing::document_code_actions(&snapshot, &params).is_empty(),
        "the applied diagnostic must not produce a second edit"
    );
}

#[test]
fn sdk_throws_diagnostics_reach_component_callback_chains() {
    let page = concat!(
        "@Component\n",
        "struct Page {\n",
        "  build() {\n",
        "    Column() {\n",
        "      Button('go').onClick(() => {\n",
        "        this.getUIContext().getPromptAction().showToast({ message: 'hi' });\n",
        "      });\n",
        "    }\n",
        "  }\n",
        "}\n",
    );
    let fixture = context_fixture(page);
    let exceptions = exception_diagnostics(&fixture);
    let [diagnostic] = exceptions.as_slice() else {
        panic!("expected one component-callback exception: {exceptions:?}");
    };

    let offset = page.find("showToast").unwrap();
    let before = &page[..offset];
    let line = before.bytes().filter(|byte| *byte == b'\n').count();
    let character = before.rsplit('\n').next().unwrap().len();
    assert_eq!(
        diagnostic.range,
        lsp_types::Range::new(
            lsp_types::Position::new(line as u32, character as u32),
            lsp_types::Position::new(line as u32, character as u32 + "showToast".len() as u32),
        )
    );
    assert_eq!(
        diagnostic.code,
        Some(lsp_types::NumberOrString::String("addTryCatch".into()))
    );
}

#[test]
fn sdk_throws_diagnostics_reach_component_callbacks_in_builders() {
    let page = concat!(
        "@Component\n",
        "struct Page {\n",
        "  @Builder\n",
        "  MenuBuilder() {\n",
        "    if (this.visible) {\n",
        "      Row() {\n",
        "        Text('go')\n",
        "      }.onClick(() => {\n",
        "        this.getUIContext().getPromptAction().showToast({ message: 'hi' });\n",
        "      });\n",
        "    }\n",
        "  }\n",
        "  build() {\n",
        "    Column()\n",
        "  }\n",
        "}\n",
    );
    let fixture = context_fixture(page);
    let exceptions = exception_diagnostics(&fixture);
    let [diagnostic] = exceptions.as_slice() else {
        panic!("expected one builder-callback exception: {exceptions:?}");
    };
    let offset = page.find("showToast").unwrap();
    let before = &page[..offset];
    let line = before.bytes().filter(|byte| *byte == b'\n').count();
    let character = before.rsplit('\n').next().unwrap().len();
    assert_eq!(diagnostic.range.start.line, line as u32);
    assert_eq!(diagnostic.range.start.character, character as u32);
}

#[test]
fn sdk_throws_diagnostics_lower_component_field_initializers() {
    let page = concat!(
        "import { createRandom } from '@ohos.crypto';\n",
        "@Component\n",
        "struct Page {\n",
        "  source = createRandom();\n",
        "  value = this.source.generateRandomSync(1).data[0];\n",
        "  build() {\n",
        "    Column()\n",
        "  }\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(CONTEXT_COMMON_REL, CONTEXT_COMMON)
            .sdk_file(CONTEXT_API_REL, CONTEXT_API)
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .sdk_file(
                "openharmony/ets/api/@ohos.crypto.d.ts",
                concat!(
                    "export declare interface Random {\n",
                    "/**\n * @throws {BusinessError} 1400001 - invalid argument\n */\n",
                    "generateRandomSync(length: number): { data: Uint8Array };\n",
                    "}\n",
                    "/**\n * @throws {BusinessError} 17630001 - crypto error\n */\n",
                    "export declare function createRandom(): Random;\n",
                ),
            )
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let lines: Vec<_> = exceptions
        .iter()
        .map(|diagnostic| diagnostic.range.start.line)
        .collect();
    assert_eq!(lines, [3, 4], "{exceptions:?}");
}

#[test]
fn a_non_component_receiver_stays_off_the_sdk_context_chain() {
    // The inheritance is the decorator's fact: the same chain in a plain struct
    // and in a class is not a component instance and gets no diagnostic (and
    // no borrowed SDK declaration).
    for page in [
        "struct Plain { build() { this.getUIContext().getPromptAction().showToast({}); } }",
        "class Plain { run() { this.getUIContext().getPromptAction().showToast({}); } }",
    ] {
        let fixture = context_fixture(page);
        assert!(
            exception_diagnostics(&fixture).is_empty(),
            "no SDK exception may be invented for a non-component receiver"
        );
    }
}

#[test]
fn only_the_statement_level_call_is_a_throw_site() {
    // The reference never reports a call that another call continues
    // (`api().then(…)`, `api().catch(…)`): the continuation owns the
    // asynchronous failure, so the inner call is not a second site. A
    // `.then(…)` without a `.catch(…)` is still the continuation's promise.
    // A call whose result is only *read* (`getRectangleById(id).size`) is
    // still reported, and the sync/async split follows the matched overload's
    // promise wrapper.
    let page = concat!(
        "import { runAsync, runSync, runValue, runExpired } from '@ohos.throwing';\n",
        "function caught(): void { runAsync().catch(() => {}); }\n",
        "function caughtAfterThen(): void { runAsync().then(() => {}).catch(() => {}); }\n",
        "function chained(): void { runAsync().then(() => {}); }\n",
        "function consumed(): void { runValue().toString(); }\n",
        "function statement(): void { runSync(); }\n",
        "function floating(): void { runAsync(); }\n",
        "function expired(): void { runExpired(); }\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                concat!(
                    "/**\n * @throws {BusinessError} 1400001 - invalid argument\n */\n",
                    "export declare function runSync(): void;\n",
                    "/**\n * @throws {BusinessError} 1400001 - invalid argument\n */\n",
                    "export declare function runAsync(): Promise<void>;\n",
                    "/**\n * @throws {BusinessError} 1400001 - invalid argument\n */\n",
                    "export declare function runValue(): { toString(): string };\n",
                    "/**\n * @throws {BusinessError} 1400001 - removed API failure [since 1 - 2]\n */\n",
                    "export declare function runExpired(): void;\n",
                ),
            )
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let found: Vec<_> = exceptions
        .iter()
        .map(|item| (item.range.start.line, item.code.clone()))
        .collect();
    assert_eq!(
        found,
        vec![
            (
                4,
                Some(lsp_types::NumberOrString::String("addTryCatch".into()))
            ),
            (
                5,
                Some(lsp_types::NumberOrString::String("addTryCatch".into()))
            ),
            (
                6,
                Some(lsp_types::NumberOrString::String("addAsyncCatch".into()))
            ),
        ],
        "{exceptions:?}"
    );
}

#[test]
fn a_then_continuation_owns_the_promise_failure() {
    // The two branches of the `.then(…)` decision: the continued inner call is
    // owned by the continuation and stays silent, while a floating call still
    // reports the asynchronous failure.
    let page = concat!(
        "import { runAsync } from '@ohos.throwing';\n",
        "function continued(): void { runAsync().then(() => {}); }\n",
        "function floating(): void { runAsync(); }\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                "/**\n * @throws {BusinessError} 1400001 - invalid argument\n */\nexport declare function runAsync(): Promise<void>;\n",
            )
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = exception_diagnostics(&fixture);
    let found: Vec<_> = exceptions
        .iter()
        .map(|item| (item.range.start.line, item.code.clone()))
        .collect();
    assert_eq!(
        found,
        vec![(
            2,
            Some(lsp_types::NumberOrString::String("addAsyncCatch".into()))
        )],
        "{exceptions:?}"
    );
}

#[test]
fn sdk_throws_diagnostics_preserve_an_outer_try_across_an_inner_catch() {
    let page = concat!(
        "import { runSync } from '@ohos.throwing';\n",
        "function run(): void {\n",
        "  try {\n",
        "    try { runSync(); } catch (_) { runSync(); }\n",
        "  } catch (_) {}\n",
        "}\n",
    );
    let fixture = host_for(
        SdkFixture::new()
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                "/**\n * @throws {BusinessError} 1400001 - failed\n */\nexport declare function runSync(): void;\n",
            )
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    assert!(
        exception_diagnostics(&fixture).is_empty(),
        "the inner catch remains inside the outer try"
    );
}

#[test]
fn an_async_throw_site_gets_a_catch_continuation_quickfix() {
    let page = concat!(
        "import { runAsync } from '@ohos.throwing';\n",
        "function floating(): void { runAsync(); }\n",
    );
    let mut fixture = host_for(
        SdkFixture::new()
            .sdk_file(
                "openharmony/ets/api/@ohos.throwing.d.ts",
                "/**\n * @throws {BusinessError} 1400001 - invalid argument\n */\nexport declare function runAsync(): Promise<void>;\n",
            )
            .sdk_file(GLOBAL_DTS_REL, GLOBAL_DTS)
            .project_file(PAGE_REL, page),
        PAGE_REL,
        page,
    );
    let exceptions = diagnostics_with_exception_code(&fixture, &["addAsyncCatch"]);
    let [diagnostic] = exceptions.as_slice() else {
        panic!("expected one addAsyncCatch: {exceptions:?}");
    };
    let params = lsp_types::CodeActionParams {
        text_document: lsp_types::TextDocumentIdentifier::new(fixture.open_uri.parse().unwrap()),
        range: diagnostic.range,
        context: lsp_types::CodeActionContext {
            diagnostics: vec![diagnostic.clone()],
            only: Some(vec![lsp_types::CodeActionKind::QUICKFIX]),
            trigger_kind: None,
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    let snapshot = fixture.snapshot();
    let actions = arkts_lsp::features::routing::document_code_actions(&snapshot, &params);
    let [action] = actions.as_slice() else {
        panic!("expected one quickfix: {actions:?}");
    };
    assert_eq!(action.title, "Add catch Block");
    let Some(lsp_types::DocumentChanges::Edits(changes)) = action
        .edit
        .as_ref()
        .and_then(|edit| edit.document_changes.as_ref())
    else {
        panic!("expected a versioned edit");
    };
    assert_eq!(changes[0].text_document.version, Some(1));
    let [lsp_types::OneOf::Left(edit)] = changes[0].edits.as_slice() else {
        panic!("expected one text edit");
    };
    assert_eq!(edit.range.start, edit.range.end, "a zero-width insertion");
    let doc = Document::from_path(
        fixture.open_uri.clone(),
        &fixture.fixture.project_path(PAGE_REL),
        1,
        page,
    );
    let at = doc.line_index().offset(page, edit.range.start);
    let mut fixed = page.to_owned();
    let at = usize::from(at);
    fixed.insert_str(at, &edit.new_text);
    assert!(
        fixed.contains("runAsync().catch(() => {"),
        "the continuation attaches to the call: {fixed}"
    );
    fixture.host.open_document(Document::from_path(
        fixture.open_uri.clone(),
        &fixture.fixture.project_path(PAGE_REL),
        2,
        &fixed,
    ));
    assert!(exception_diagnostics(&fixture).is_empty());
    let snapshot = fixture.snapshot();
    assert!(arkts_lsp::features::routing::document_code_actions(&snapshot, &params).is_empty());
}

/// The declaration name an item's label starts with: a rendered label keeps
/// the plain name first (`it(testName: string): void`).
fn label_head(label: &str) -> &str {
    let end = label.find([':', '(', '<']).unwrap_or(label.len());
    &label[..end]
}
