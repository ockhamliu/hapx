//! `window.|)` completes the receiver's **members**, never the ordinary scope
//! keyword list.
//!
//! # The defect these pins guard
//!
//! A user asks for completion on the `window.` of
//! `onWindowStageCreate(windowStage: window.|): void` — with
//! `import { window } from '@kit.ArkUI'` in the file and
//! `windowStage.loadContent(...)` in the body — and gets
//! `abstract`/`any`/`as`/`async`: the plain scope keywords, with no `window`
//! member among them, so the editor happily accepts `window.abstract` into a
//! type annotation. The neighbouring carets answer correctly:
//!
//! ```text
//! window.|)    →  the scope keywords   (the `)` *starts* at the caret and won
//!                                       the "token at the caret" question)
//! window. |)   →  WindowStage          (the caret sits in a gap)
//! window.Win|  →  WindowStage          (the caret sits inside an identifier)
//! window.|     →  WindowStage          (the zero-width end of file was excluded)
//! ```
//!
//! That is a **boundary** question, not a resolution one: the file, the import
//! and the SDK surface all resolve the same way at all four carets. The fix gives
//! completion its own two boundary questions in `features/caret.rs`
//! (`Caret::prefix_token` — the token the caret *extends*, so `window.|)` reads
//! the `.` that ends at the caret — and `Caret::token_before` — the token it
//! *follows* in a gap), leaving the shared "token at the caret" rule that hover
//! and navigation resolve untouched.
//!
//! # What orders the member answer
//!
//! A member request inside a **parameter's type annotation** is a type position,
//! and `features/member_context.rs` reads the caret's own declaration: declared
//! types come before value members, and a type whose declaration carries a member
//! the enclosing body is observed to read through that parameter
//! (`windowStage.loadContent(...)`) comes first. The evidence only **reorders**
//! legal candidates: a type the shared resolver cannot read, and a request with no
//! observed usage, keep every candidate they had — the order flips with the
//! usage, and the candidate set does not shrink with it.
//!
//! # Fixtures
//!
//! The same question is asked twice over, with the same expectations: a **local**
//! `namespace window` whose members are ordinary ArkTS declarations, parsed in
//! memory; and a **hermetic SDK tree** in memory — `@ohos.window.d.ts` declaring
//! the namespace, `@kit.ArkUI` re-exporting it, one project module — imported as
//! the user's file imports it (`import { window } from '@kit.ArkUI'`). Both are
//! temporary, in-memory fixtures: no installed SDK and no project on disk is
//! read, and every label is read back from a declaration. The local fixture also
//! runs with **no SDK at all** (`snapshot_for` over an SDK-less project), so its
//! successes are also the missing-SDK path.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::completion::{completion, completion_outcome};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::coords::position_at;
use arkts_lsp_test_support::snapshot::{empty_project, snapshot_for};

// ------------------------------------------------------------------ shared fixture

const URI: &str = "file:///workspace/project/entry/src/main/ets/Window.ets";
const DIGEST: &str = "window-member-completion";

/// The declaration the user's `window.` names: two interfaces, one of which
/// declares the member the body reads, and one value declaration behind both.
const NAMESPACE: &str = "\
namespace window {
  export interface WindowStage {
    loadContent(path: string): void;
  }
  export interface Window {
    name: string;
  }
  export function getLastWindow(): Window;
}
";

/// The three legal members of the shared fixture in the order a type-position
/// request answers: the type the body's `loadContent` read supports, the other
/// declared type, then the value declaration — which is never a type name.
const MEMBERS_WITH_LOAD_CONTENT: &[&str] = &["WindowStage", "Window", "getLastWindow"];
/// The same three with the body reading `name` instead: the support moves.
const MEMBERS_WITH_NAME: &[&str] = &["Window", "WindowStage", "getLastWindow"];
/// With no usage to read, the declared types keep their declaration order and
/// still precede the value declaration — nothing is dropped for lack of
/// evidence.
const MEMBERS_WITHOUT_USAGE: &[&str] = &["WindowStage", "Window", "getLastWindow"];

/// The ordinary scope keywords the defect answered instead of members — the
/// screenshot's own four and the neighbouring entries of the same list, so a
/// leak back into a member answer names itself.
const SCOPE_KEYWORDS: &[&str] = &[
    "abstract", "any", "as", "async", "await", "boolean", "break", "case", "catch", "class",
];

// ------------------------------------------------------------------ the answer

/// One completion answer: the labels in answer order and whether the surface
/// behind them is provably the whole one.
struct Answer {
    labels: Vec<String>,
    complete: bool,
}

impl Answer {
    /// The labels, in order, are exactly `expected`.
    fn wants(&self, expected: &[&str]) {
        assert_eq!(self.labels, expected, "the answer's order");
    }

    /// The answer carries no ordinary scope keyword. Stated as its own
    /// assertion so the defect's own failure mode names itself instead of
    /// showing up as an order difference.
    fn refuses_scope_keywords(&self) {
        for keyword in SCOPE_KEYWORDS {
            assert!(
                !self.labels.iter().any(|label| label == keyword),
                "the member answer carries the scope keyword {keyword:?}: {:?}",
                self.labels
            );
        }
    }

    /// Every label is one of `members`: the answer never leaves the member
    /// surface, whatever it does about its order.
    fn only_members(&self, members: &[&str]) {
        for label in &self.labels {
            assert!(
                members.contains(&label.as_str()),
                "the answer left the member surface with {label:?}: {:?}",
                self.labels
            );
        }
    }
}

/// The answer at the byte `offset` of `text` through the **real** completion
/// entry points, both of which must agree on the order.
fn answer(snapshot: &AnalysisSnapshot, uri: &str, text: &str, offset: usize) -> Answer {
    let position = position_at(text, offset);
    let outcome = completion_outcome(snapshot, uri, position);
    let labels: Vec<String> = outcome
        .items
        .iter()
        .map(|item| {
            item.filter_text
                .clone()
                .unwrap_or_else(|| item.label.clone())
        })
        .collect();
    let legacy: Vec<String> = completion(snapshot, uri, position)
        .into_iter()
        .map(|item| {
            item.filter_text
                .clone()
                .unwrap_or_else(|| item.label.clone())
        })
        .collect();
    assert_eq!(
        legacy, labels,
        "the item-only entry answers the outcome's order"
    );
    Answer {
        labels,
        complete: outcome.complete,
    }
}

/// `source` without its inline caret marker, and the marker's byte offset.
fn split_caret(source: &str) -> (String, usize) {
    let offset = source.find('|').expect("the caret marker");
    (source.replacen('|', "", 1), offset)
}

/// The answer at the inline `|` of `source`, over the local-namespace fixture
/// and an in-memory project with **no SDK** (the missing-SDK path is this
/// fixture's normal state).
fn answer_in_file(source: &str) -> Answer {
    let (text, offset) = split_caret(source);
    let snapshot = snapshot_for(empty_project(DIGEST), URI, &text);
    answer(&snapshot, URI, &text, offset)
}

/// The caret of `source` answered over `host`, `source` being the text the host
/// holds for `uri`.
fn answer_on(host: &AnalysisHost, uri: &str, source: &str) -> Answer {
    let (text, offset) = split_caret(source);
    answer(&host.snapshot(), uri, &text, offset)
}

/// A local-fixture page in the user's shape: the parameter's annotation, whose
/// member position is `member` (an inline `|` may sit in it), then `usage` in
/// the body.
fn file_page(member: &str, usage: &str) -> String {
    format!("{NAMESPACE}function f(windowStage: window.{member}) {{\n  {usage}\n}}\n")
}

// ------------------------------------------------------------------ SDK fixture

const SDK_PROJECT_ROOT: &str = "/members/project";
const SDK_ETS: &str = "/members/project/entry/src/main/ets";
const SDK_PAGE: &str = "/members/project/entry/src/main/ets/Window.ets";
const SDK_ROOT: &str = "/members/sdk";
const SDK_PKG: &str = "/members/sdk/sdk-pkg.json";
const SDK_KIT: &str = "/members/sdk/openharmony/ets/kits/@kit.ArkUI.d.ts";
const SDK_API: &str = "/members/sdk/openharmony/ets/api/@ohos.window.d.ts";

/// The API declaration file: the same three members as [`NAMESPACE`], spelled
/// as an ambient `declare namespace` and default-exported the way the real
/// `@ohos.window` is.
const SDK_API_TEXT: &str = "\
declare namespace window {
  interface WindowStage {
    loadContent(path: string): void;
  }
  interface Window {
    name: string;
  }
  function getLastWindow(): Window;
}
export default window;
";

/// The kit file: a re-export of the API module's default binding under the
/// name the user imports.
const SDK_KIT_TEXT: &str = "import window from '@ohos.window';\nexport { window };\n";

/// The user's own import clause.
const SDK_IMPORT: &str = "import { window } from '@kit.ArkUI';\n";

const SDK_PKG_TEXT: &str = "{\"data\":{\"apiVersion\":\"12\",\"platformVersion\":\"5.0.0\"}}\n";

fn sdk_project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(SDK_PROJECT_ROOT),
        workspace_uri: path_to_uri(Path::new(SDK_PROJECT_ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(SDK_PROJECT_ROOT).join("entry"),
            source_root: PathBuf::from(SDK_ETS),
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
        config_digest: DIGEST.to_string(),
    })
}

/// A preloaded host over the SDK fixture whose page overlay is `overlay`, with
/// `disk` as the published text the page falls back to once the overlay is
/// closed. Both texts may carry an inline caret marker, which is stripped
/// before either is read.
fn sdk_host(disk: &str, overlay: &str) -> (AnalysisHost, String) {
    let (disk, _) = split_caret(disk);
    let (overlay, _) = split_caret(overlay);
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(SDK_PAGE, disk)
        .add_file(SDK_PKG, SDK_PKG_TEXT)
        .add_file(SDK_KIT, SDK_KIT_TEXT)
        .add_file(SDK_API, SDK_API_TEXT);
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
    let mut host = AnalysisHost::with_loader_io(sdk_project(), sdk, io);
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "{:?}",
        load.report.failures
    );
    let page = path_to_uri(Path::new(SDK_PAGE));
    host.open(Document::from_path(
        page.clone(),
        Path::new(SDK_PAGE),
        1,
        &overlay,
    ));
    (host, page)
}

/// An SDK-fixture page in the user's shape, `member` and `usage` as in
/// [`file_page`].
fn sdk_page(member: &str, usage: &str) -> String {
    format!("{SDK_IMPORT}function f(windowStage: window.{member}) {{\n  {usage}\n}}\n")
}

/// The answer at the inline `|` of `source` over a freshly opened SDK fixture
/// whose page text is `source`.
fn answer_in_sdk(source: &str) -> Answer {
    let (host, page) = sdk_host(source, source);
    answer_on(&host, &page, source)
}

// ------------------------------------------------------------------ success paths

#[test]
fn the_member_dot_before_the_closing_paren_answers_window_members() {
    // The user's own shape: the caret is immediately before the `)` that closes
    // the parameter list, the body then reads `loadContent` through the
    // parameter.
    let answer = answer_in_file(&format!(
        "{NAMESPACE}function onWindowStageCreate(windowStage: window.|): void {{\n  windowStage.loadContent('pages/Index');\n}}\n"
    ));
    answer.refuses_scope_keywords();
    answer.wants(MEMBERS_WITH_LOAD_CONTENT);
    assert!(answer.complete, "the local namespace is fully declared");
}

#[test]
fn the_scope_keyword_list_still_answers_a_plain_scope_prefix() {
    // The negative control for the tests above: the fix must not have removed
    // keywords from completion, only stopped them from answering a member
    // request. `abs|` in a block is a scope prefix, and `abstract` is one of
    // the keywords the defect used to leak into the member answer.
    let answer = answer_in_file(&format!("{NAMESPACE}function f(): void {{\n  abs|\n}}\n"));
    assert!(
        answer.labels.iter().any(|label| label == "abstract"),
        "a plain scope prefix still offers keywords: {:?}",
        answer.labels
    );
}

#[test]
fn the_sdk_kit_reexport_answers_the_declared_types() {
    let answer = answer_in_sdk(&sdk_page("|", "windowStage.loadContent('pages/Index');"));
    answer.refuses_scope_keywords();
    answer.wants(MEMBERS_WITH_LOAD_CONTENT);
    assert!(answer.complete, "the hermetic SDK tree is complete");
}

#[test]
fn a_partial_member_name_filters_to_members_only() {
    // The caret before the `)`: the whole typed identifier (`WindowSt`) is the
    // prefix, so only the member carrying it survives the match. (`Win` is
    // deliberately not the case here: it is a prefix of `WindowStage` and
    // `Window` and a substring of `getLastWindow`, so it legitimately answers
    // all three.)
    let before_paren = answer_in_file(&file_page("WindowSt|", ""));
    before_paren.refuses_scope_keywords();
    before_paren.wants(&["WindowStage"]);
    // The caret *inside* an already-written member name: the prefix is that
    // whole name, which is what a client replaces.
    let inside = answer_in_file(&file_page("WindowSt|age", ""));
    inside.refuses_scope_keywords();
    inside.wants(&["WindowStage"]);
    // A caret at the start of an existing member has an empty prefix, so every
    // receiver member remains available for insertion there.
    let at_start = answer_in_file(&file_page("|WindowStage", ""));
    at_start.refuses_scope_keywords();
    at_start.wants(MEMBERS_WITHOUT_USAGE);
    // The same two carets through the SDK surface answer the same way.
    let sdk_before = answer_in_sdk(&sdk_page("WindowSt|", ""));
    sdk_before.refuses_scope_keywords();
    sdk_before.wants(&["WindowStage"]);
    let sdk_inside = answer_in_sdk(&sdk_page("WindowSt|age", ""));
    sdk_inside.refuses_scope_keywords();
    sdk_inside.wants(&["WindowStage"]);
}

#[test]
fn an_optional_member_access_asks_the_same_question() {
    let answer = answer_in_file(&format!(
        "{NAMESPACE}function f(windowStage: window?.|) {{\n  windowStage.loadContent('x');\n}}\n"
    ));
    answer.refuses_scope_keywords();
    answer.wants(MEMBERS_WITH_LOAD_CONTENT);
}

// ------------------------------------------------------------------ boundaries

#[test]
fn every_boundary_next_to_the_member_dot_asks_the_same_question() {
    // The right hairpin of punctuation, whitespace, a line break, and the
    // zero-width end of file: all of them sit after the same `.` and must
    // answer the same members, in the same order — the body supports
    // `WindowStage` through `loadContent` in each.
    for source in [
        // The defect's own caret, and the punctuation the parameter list can
        // continue with.
        file_page("|", "windowStage.loadContent('x');"),
        format!("{NAMESPACE}function f(windowStage: window.|, other: number) {{}}\n"),
        format!("{NAMESPACE}function f(windowStage: window.|;\n"),
        // A signature with no body (an overload/declaration member), before and
        // after the `)`.
        format!("{NAMESPACE}function f(windowStage: window.|);\n"),
        // Whitespace and a line break between the dot and the closing paren.
        format!(
            "{NAMESPACE}function f(windowStage: window. |) {{\n  windowStage.loadContent('x');\n}}\n"
        ),
        format!(
            "{NAMESPACE}function f(windowStage: window.  |) {{\n  windowStage.loadContent('x');\n}}\n"
        ),
        format!(
            "{NAMESPACE}function f(windowStage: window. |\n) {{\n  windowStage.loadContent('x');\n}}\n"
        ),
        // The zero-width end of file directly after the dot.
        format!("{NAMESPACE}function f(windowStage: window.|"),
    ] {
        let answer = answer_in_file(&source);
        answer.refuses_scope_keywords();
        answer.wants(MEMBERS_WITH_LOAD_CONTENT);
    }
}

#[test]
fn utf16_positions_after_wide_characters_ask_the_same_question() {
    // Two CJK characters (two UTF-16 units, six UTF-8 bytes) sit between the
    // line's start and the caret, so the caret's UTF-16 column and its byte
    // column differ; the parameter's own name is wide too, which the usage scan
    // compares by text. The expected answer is unchanged.
    let wide = answer_in_file(&format!(
        "{NAMESPACE}function f(窗口: window.|) {{\n  窗口.loadContent('x');\n}}\n"
    ));
    wide.refuses_scope_keywords();
    wide.wants(MEMBERS_WITH_LOAD_CONTENT);

    // An astral character (one code point, two UTF-16 units) on the same line
    // as the caret, with the usage read through a plain-name parameter.
    let astral = answer_in_file(&format!(
        "{NAMESPACE}const 图标 = '😀';\nfunction f(windowStage: window.|) {{\n  windowStage.loadContent(图标);\n}}\n"
    ));
    astral.refuses_scope_keywords();
    astral.wants(MEMBERS_WITH_LOAD_CONTENT);
}

// ------------------------------------------------------------------ ordering

#[test]
fn the_read_usage_orders_the_declared_types_and_keeps_every_candidate() {
    // `loadContent` is declared by `WindowStage` alone, so that type leads.
    let load_content = answer_in_file(&file_page("|", "windowStage.loadContent('pages/Index');"));
    load_content.wants(MEMBERS_WITH_LOAD_CONTENT);
    // The same request with `name` read instead: `Window` leads, and the set is
    // the same three members — the evidence reorders, it never removes.
    let name = answer_in_file(&file_page("|", "windowStage.name;"));
    name.wants(MEMBERS_WITH_NAME);
    // No body read at all, and a body reading a member neither type declares:
    // both keep the declared types first, in declaration order, and keep the
    // value declaration behind them.
    let unused = answer_in_file(&file_page("|", ""));
    unused.wants(MEMBERS_WITHOUT_USAGE);
    let unsatisfied = answer_in_file(&file_page("|", "windowStage.nothingAtAll();"));
    unsatisfied.refuses_scope_keywords();
    unsatisfied.wants(MEMBERS_WITHOUT_USAGE);
}

#[test]
fn the_sdk_usage_read_orders_the_declared_types_the_same_way() {
    let load_content = answer_in_sdk(&sdk_page("|", "windowStage.loadContent('pages/Index');"));
    load_content.wants(MEMBERS_WITH_LOAD_CONTENT);
    let name = answer_in_sdk(&sdk_page("|", "windowStage.name;"));
    name.wants(MEMBERS_WITH_NAME);
    let unused = answer_in_sdk(&sdk_page("|", ""));
    unused.wants(MEMBERS_WITHOUT_USAGE);
    let unsatisfied = answer_in_sdk(&sdk_page("|", "windowStage.nothingAtAll();"));
    unsatisfied.refuses_scope_keywords();
    unsatisfied.wants(MEMBERS_WITHOUT_USAGE);
}

#[test]
fn a_value_position_member_request_still_answers_members() {
    // Outside a parameter's type annotation the request keeps the shared
    // surface's own order — and it is still a member request: `w` is not a
    // type, and no keyword may appear here either.
    let variable = answer_in_file(&format!("{NAMESPACE}const w = window.|;\n"));
    variable.refuses_scope_keywords();
    variable.wants(&["WindowStage", "Window", "getLastWindow"]);
    // The `this.` arm takes the same candidate type through the same rendering
    // step without any type-position ordering; its answer must be exactly the
    // enclosing class' own members, unchanged.
    let this = answer_in_file("class K {\n  m(): void {\n    this.|\n  }\n}\n");
    this.refuses_scope_keywords();
    this.wants(&["m"]);
}

// ------------------------------------------------------------------ failure paths

#[test]
fn an_unresolvable_receiver_answers_no_keywords() {
    // `missing` names nothing the file declares and no SDK publishes. The
    // request stays a member request with no target, and the honest answer is
    // nothing at all — never the global keyword list, which is what the defect
    // fell back to, and never a claim that an empty list is the whole surface.
    let answer = answer_in_file(&format!("{NAMESPACE}function f(x: missing.|) {{}}\n"));
    answer.refuses_scope_keywords();
    assert!(
        answer.labels.is_empty(),
        "an unresolvable receiver answers no candidate: {:?}",
        answer.labels
    );
    assert!(
        !answer.complete,
        "and it does not claim to know the whole surface"
    );
}

#[test]
fn an_unresolved_import_receiver_never_answers_keywords() {
    // The page imports `window` from a kit the fixture does not publish, so the
    // import binding resolves to nothing. Whatever the receiver falls back to,
    // it is a member surface — not the global keyword list.
    let source =
        "import { window } from '@kit.NotPublished';\nfunction f(windowStage: window.|) {}\n"
            .to_string();
    let (host, page) = sdk_host(&source, &source);
    let answer = answer_on(&host, &page, &source);
    answer.refuses_scope_keywords();
    answer.only_members(&["WindowStage", "Window", "getLastWindow"]);
}

// ------------------------------------------------------------------ cleanup

#[test]
fn did_change_and_did_close_drop_the_usage_evidence() {
    // The published text reads `name`; the overlay's body reads `loadContent`.
    let published = file_page("|", "windowStage.name;");
    let overlay = file_page("|", "windowStage.loadContent('pages/Index');");
    let (mut host, page) = sdk_host(&published, &overlay);
    let opened = answer_on(&host, &page, &overlay);
    opened.wants(MEMBERS_WITH_LOAD_CONTENT);

    // A full-document `didChange` to a body reading `name` re-reads the usage
    // evidence instead of keeping the old order...
    let (replacement, _) = split_caret(&published);
    host.change(
        &page,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: replacement,
        }],
    )
    .expect("the open page accepts a full change");
    let changed = answer_on(&host, &page, &published);
    changed.wants(MEMBERS_WITH_NAME);

    // ...and it changes back, so the evidence is recomputed rather than
    // accumulated.
    let (replacement, _) = split_caret(&overlay);
    host.change(
        &page,
        3,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: replacement,
        }],
    )
    .expect("the open page accepts a full change");
    let restored = answer_on(&host, &page, &overlay);
    restored.wants(MEMBERS_WITH_LOAD_CONTENT);

    // `didClose` drops the overlay, and with it the parameter usage and the
    // candidate set ordered by it. A closed document is not answered from the
    // dropped overlay — and the gap is not filled with the pre- keyword
    // list either: the answer is nothing at all, the conservative direction.
    assert!(host.close(&page), "the overlay was open");
    let closed = answer_on(&host, &page, &published);
    closed.refuses_scope_keywords();
    assert!(
        closed.labels.is_empty(),
        "a closed document answers no stale candidate: {:?}",
        closed.labels
    );
}
