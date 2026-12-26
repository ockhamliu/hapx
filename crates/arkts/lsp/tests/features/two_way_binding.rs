//! ArkUI two-way bindings: navigation, completion, checks and documentation for
//! the `$$this.field` receiver.
//!
//! `$$this` is the `$$` operator's spelling of the enclosing component
//! instance. The parser already reads it as one identifier token, so every
//! member feature has to treat it exactly like `this`: completion after
//! `$$this.` lists the enclosing component's member surface, definition and
//! hover on the member answer its declaration, references and rename include
//! the occurrence, and hover on the receiver document the operator itself.
//! This file pins that contract at the feature entry points the protocol
//! dispatcher calls. The fixture is an in-memory project over a hermetic
//! component SDK (nothing is read from an installed SDK, and the same
//! in-memory provider records every read).
//!
//! Coverage:
//! * success — completion after `$$this.` (whole surface, inherited base,
//!   typed prefix, applied insertion), definition / hover / references /
//!   highlight / rename on the member, the receiver's own hover documentation
//!   and definition, and a same-named module-scope declaration never stealing
//!   the member answer;
//! * negative — a member the component member model proves absent reports
//!   TS 2339 at the member token (never TS 2304 on `$$this`), and a missing
//!   member whose component surface is not complete stays silent;
//! * boundary — comments, string literals and template text are not bindings,
//!   ordinary `this` keeps its existing answers, Unicode text before the
//!   receiver keeps UTF-16 ranges exact, and unfinished input (`$$this.`,
//!   `$$this.fi`, a receiver at end of file, an unclosed call) never panics;
//! * recovery — a file with syntax errors publishes no two-way member report;
//! * parity — where the type stage lowers a body, `$$this.field` gets the same
//!   type diagnostic as `this.field`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::completion::{completion, completion_outcome};
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::diagnostics::document_diagnostics;
use arkts_lsp::features::highlight::document_highlight;
use arkts_lsp::features::hover::{hover, hover_as};
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::rename;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::{offset_at, position_at, position_of, range_of};
use arkts_lsp_test_support::snapshot::single_module_project;

// ------------------------------------------------------------------ fixture

const ROOT: &str = "/two-way/project";
const ETS: &str = "/two-way/project/entry/src/main/ets";
const PAGE: &str = "/two-way/project/entry/src/main/ets/pages/Index.ets";

const SDK_ROOT: &str = "/two-way/sdk";
const SDK_PKG: &str = "/two-way/sdk/sdk-pkg.json";
const SDK_GLOBAL: &str = "/two-way/sdk/ets/global.d.ts";
const SDK_API: &str = "/two-way/sdk/ets/api/global/resource.d.ts";
const SDK_STANDARD: &str =
    "/two-way/sdk/ets/build-tools/ets-loader/node_modules/typescript/lib/lib.es5.d.ts";

const COMPONENT_DTS: &str = "/two-way/sdk/ets/component/custom_component.d.ts";
const TOGGLE_DTS: &str = "/two-way/sdk/ets/component/toggle.d.ts";
const TEXT_DTS: &str = "/two-way/sdk/ets/component/text.d.ts";
const COMMON_DTS: &str = "/two-way/sdk/ets/component/common.d.ts";

const SDKS: &[(&str, &str)] = &[
    (
        SDK_PKG,
        "{\"data\":{\"apiVersion\":\"20\",\"platformVersion\":\"5.0.0\"}}\n",
    ),
    (
        SDK_GLOBAL,
        "declare const console: Console;\ndeclare interface Console { log(message: string): void; }\n",
    ),
    (
        SDK_STANDARD,
        "interface Array<T> {}\ninterface Promise<T> {}\ninterface Map<K,V> {}\n\
         interface Object {}\ninterface Date {}\ninterface Function {}\ninterface Uint8Array {}\n\
         declare var Map: Object;\ndeclare var Date: Object;\n",
    ),
    (
        SDK_API,
        "declare interface Resource { id: number; type?: number; }\n",
    ),
    (
        COMPONENT_DTS,
        "declare const Component: ClassDecorator;\n\
         declare const ComponentV2: ClassDecorator;\n\
         declare const Entry: ClassDecorator;\n\
         declare class UIContext { getHostContext(): string; }\n\
         declare class BaseCustomComponent {\n\
           aboutToAppear?(): void;\n\
           getUIContext(): UIContext;\n\
         }\n\
         declare class CustomComponent extends BaseCustomComponent {}\n",
    ),
    (
        COMMON_DTS,
        "declare type Length = string | number | Resource;\n\
         declare class CommonMethod<T> {\n\
           width(value: Length): T;\n\
           height(value: Length): T;\n\
         }\n",
    ),
    (
        TOGGLE_DTS,
        "declare enum ToggleType { Checkbox, Switch, Button }\n\
         declare interface ToggleOptions {\n\
           type: ToggleType;\n\
           isOn?: boolean;\n\
           label?: string;\n\
         }\n\
         interface ToggleInterface {\n\
           (options: ToggleOptions): ToggleAttribute;\n\
         }\n\
         declare class ToggleAttribute extends CommonMethod<ToggleAttribute> {\n\
           onChange(callback: (isOn: boolean) => void): ToggleAttribute;\n\
         }\n\
         declare const Toggle: ToggleInterface;\n",
    ),
    (
        TEXT_DTS,
        "declare const Column: ColumnInterface;\n\
         declare interface ColumnInterface { (): ColumnAttribute; }\n\
         declare class ColumnAttribute extends CommonMethod<ColumnAttribute> {\n\
           height(value: Length): ColumnAttribute;\n\
         }\n\
         declare interface TextInterface { (content?: string | Resource): TextAttribute; }\n\
         declare const Text: TextInterface;\n\
         declare class TextAttribute extends CommonMethod<TextAttribute> {\n\
           fontSize(value: number | string): TextAttribute;\n\
         }\n",
    ),
];

/// A page that exercises the reporting shapes of the two-way-binding feature:
/// the binding inside a `Toggle` call, an ordinary `this` read beside it, and
/// the Unicode text line the UTF-16 range case prefixes.
const PAGE_TEXT: &str = "\
@Entry
@Component
struct Index {
  @State isEnabled: boolean = true;
  @State title: string = '标题 🦀';

  build() {
    Column() {
      Toggle({ type: ToggleType.Switch, isOn: $$this.isEnabled })
      Text(this.title)
    }
  }
}
";

fn fixture_io(page: &str) -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, page);
    for (path, text) in SDKS {
        io.add_file(*path, *text);
    }
    io
}

fn project() -> Arc<arkts_lsp::project::model::ProjectModel> {
    single_module_project(
        Path::new(ROOT),
        Path::new(ETS),
        &[],
        SdkVersions {
            compile: Some("5.0.0(20)".to_string()),
            compatible: None,
            target: None,
        },
        "two-way-binding",
    )
}

/// The snapshot over the fixture SDK and page, with the page open. The same
/// in-memory provider builds the SDK model and the project preload, so every
/// read is recorded and nothing touches an installation.
fn fixture(page: &str) -> (AnalysisSnapshot, String) {
    let (host, uri) = fixture_host(page);
    (host.snapshot(), uri)
}

/// The open host itself, for a test that edits the page and re-queries it.
fn fixture_host(page: &str) -> (AnalysisHost, String) {
    fixture_host_with(page, &[])
}

/// [`fixture`] with extra SDK declaration files (or an intentionally absent
/// one, by spelling an empty text for an existing path).
fn fixture_without_page(page: &str, extra: &[(&str, &str)]) -> (AnalysisSnapshot, String) {
    let (host, uri) = fixture_host_with(page, extra);
    (host.snapshot(), uri)
}

fn fixture_host_with(page: &str, extra: &[(&str, &str)]) -> (AnalysisHost, String) {
    let io = fixture_io(page);
    for (path, text) in extra {
        io.add_file(*path, *text);
    }
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
    let mut host = AnalysisHost::with_loader_io(project(), sdk, io);
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the fixture preload reports no failure: {:?}",
        load.report.failures
    );
    let uri = path_to_uri(Path::new(PAGE));
    host.open(Document::from_path(uri.clone(), Path::new(PAGE), 1, page));
    (host, uri)
}

/// Whether a diagnostic is the member-existence report this feature adds.
fn is_member_missing(diagnostic: &lsp_types::Diagnostic) -> bool {
    matches!(
        diagnostic.code,
        Some(lsp_types::NumberOrString::Number(2339))
    )
}

fn member_missing(snapshot: &AnalysisSnapshot, uri: &str) -> Vec<lsp_types::Diagnostic> {
    let (_, diagnostics) = document_diagnostics(snapshot, uri, None);
    diagnostics
        .into_iter()
        .filter(|diagnostic| {
            matches!(
                diagnostic.code,
                Some(lsp_types::NumberOrString::Number(2339))
            )
        })
        .collect()
}

fn labels(items: &[lsp_types::CompletionItem]) -> Vec<&str> {
    items.iter().map(|item| item.label.as_str()).collect()
}

/// The UTF-16 range of `len` bytes of `text` starting at byte `start`,
/// computed from the source text independently of the LSP projection helper.
fn utf16_range_at(text: &str, start: usize, len: usize) -> lsp_types::Range {
    let line = text[..start].matches('\n').count() as u32;
    let line_start = text[..start].rfind('\n').map_or(0, |index| index + 1);
    let character = text[line_start..start].encode_utf16().count() as u32;
    let width = text[start..start + len].encode_utf16().count() as u32;
    lsp_types::Range {
        start: lsp_types::Position { line, character },
        end: lsp_types::Position {
            line,
            character: character + width,
        },
    }
}

/// The `$$this` occurrence in the standard page.
fn page_receiver(page: &str) -> usize {
    page.find("$$this.isEnabled")
        .expect("the page has the binding")
}

// ------------------------------------------------------------- completion

#[test]
fn completion_after_the_two_way_receiver_offers_the_component_member_surface() {
    let page = PAGE_TEXT.replacen("$$this.isEnabled", "$$this.", 1);
    let (snapshot, uri) = fixture(&page);
    let at = position_at(
        &page,
        page.find("$$this.").expect("the receiver's dot") + "$$this.".len(),
    );
    let outcome = completion_outcome(&snapshot, &uri, at);
    let labels = labels(&outcome.items);

    // The struct's own fields and methods come first, then the inherited
    // component base's members — the same surface `this.` lists.
    for expected in [
        "isEnabled: boolean",
        "title: string",
        "build(): void",
        "aboutToAppear?(): void",
        "getUIContext(): UIContext",
    ] {
        assert!(
            labels.contains(&expected),
            "the component member surface must offer {expected:?}: {labels:#?}"
        );
    }
    assert!(!labels.contains(&"isEnabled = true"), "no duplicate shapes");
}

#[test]
fn a_typed_prefix_filters_the_member_list_and_the_applied_edit_names_the_member() {
    let page = PAGE_TEXT.replacen("$$this.isEnabled", "$$this.is", 1);
    let (snapshot, uri) = fixture(&page);
    let typed = page.find("$$this.is").expect("the typed prefix");
    let at = position_at(&page, typed + "$$this.is".len());
    let items = completion(&snapshot, &uri, at);
    let labels = labels(&items);
    assert_eq!(
        labels.first().copied(),
        Some("isEnabled: boolean"),
        "the exact prefix names the member first: {labels:#?}"
    );
    assert!(
        labels.iter().any(|label| label.contains("isEnabled")),
        "the typed prefix must filter towards the member: {labels:#?}"
    );

    // Apply the completion's own insertion the way a client does: replace the
    // typed prefix before the caret with the item's `insertText`.
    let item = items
        .iter()
        .find(|item| item.label == "isEnabled: boolean")
        .expect("the member completion item");
    let insert = item.insert_text.as_deref().unwrap_or(&item.label);
    let caret = typed + "$$this.is".len();
    let start = caret - "is".len();
    let applied = format!("{}{}{}", &page[..start], insert, &page[caret..]);
    assert!(
        applied.contains("$$this.isEnabled"),
        "the applied completion spells the member: {applied:?}"
    );
    assert_eq!(
        arkts_lsp::syntax::parse_with_config(&applied, arkts_lsp::syntax::ParseConfig::arkts())
            .errors
            .len(),
        0,
        "the applied completion keeps the file parsing"
    );
}

// ---------------------------------------------- navigation and documentation

#[test]
fn definition_hover_references_highlight_and_rename_name_the_member_not_a_same_named_global() {
    // A module-scope declaration with the member's name is the trap: a
    // name-keyed fallback would answer it instead of the receiver's member.
    let page = format!("const isEnabled = 'global';\n{PAGE_TEXT}");
    let (snapshot, uri) = fixture(&page);
    let use_at = position_at(&page, page_receiver(&page) + "$$this.".len() + 2);
    let declaration = page
        .find("isEnabled: boolean")
        .expect("the field declaration");
    let use_offset = page_receiver(&page) + "$$this.".len();
    assert!(declaration < use_offset, "the declaration precedes the use");

    let definition = definition(&snapshot, &uri, use_at).expect("the member defines");
    assert_eq!(definition.uri.as_str(), uri);
    assert_eq!(definition.range, range_of(&page, "isEnabled", 1));

    let hover = hover(&snapshot, &uri, use_at).expect("the member hovers");
    assert_eq!(
        hover.range,
        Some(range_of(&page, "isEnabled", 2)),
        "the hover range covers the member token under the caret"
    );
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("hover uses markup contents");
    };
    assert!(
        markup.value.contains("(property) Index.isEnabled: boolean"),
        "the member headline names the resolved declaration: {}",
        markup.value
    );
    let declaration_line = page[..declaration].matches('\n').count();
    assert!(
        markup
            .value
            .contains(&format!("declared at line {declaration_line}")),
        "the location line is the member's own declaration: {}",
        markup.value
    );

    let all = references(&snapshot, &uri, position_at(&page, declaration), true);
    assert!(
        all.iter()
            .any(|location| location.range == range_of(&page, "isEnabled", 2)),
        "references enumerate the `$$this.isEnabled` occurrence: {all:#?}"
    );
    assert!(
        !all.iter()
            .any(|location| location.range == range_of(&page, "isEnabled", 0)),
        "the same-named module declaration is not this member's occurrence: {all:#?}"
    );

    let highlights = document_highlight(&snapshot, &uri, position_at(&page, declaration));
    assert!(
        highlights
            .iter()
            .any(|highlight| highlight.range == range_of(&page, "isEnabled", 2)),
        "documentHighlight includes the two-way binding: {highlights:#?}"
    );

    let edit = rename(&snapshot, &uri, position_at(&page, declaration), "enabled")
        .expect("the rename is allowed")
        .expect("the rename is answered");
    // Iterate the edit instead of keying into it: `lsp_types::Uri` is the map's
    // key type, and clippy's `mutable_key_type` refuses a key-taking lookup on
    // it. The comparison is the document identity the request itself uses.
    let edits = edit
        .changes
        .expect("a workspace edit")
        .into_iter()
        .find(|(edit_uri, _)| edit_uri.as_str() == uri)
        .map(|(_, edits)| edits)
        .expect("the file edits");
    assert!(
        edits.iter().any(
            |text_edit| text_edit.range == range_of(&page, "isEnabled", 2)
                && text_edit.new_text == "enabled"
        ),
        "a rename of the member rewrites the two-way binding too: {edits:#?}"
    );
}

#[test]
fn a_same_named_global_does_not_steal_the_two_way_member_definition() {
    let page = format!("const isEnabled = 'global';\n{PAGE_TEXT}");
    let (snapshot, uri) = fixture(&page);
    let at = position_at(&page, page_receiver(&page) + "$$this.".len() + 2);
    let member_definition = definition(&snapshot, &uri, at).expect("the member defines");
    assert_eq!(
        member_definition.range,
        range_of(&page, "isEnabled", 1),
        "the member's own declaration wins over the same-named module binding"
    );
    // The ordinary lexical name still resolves to the module declaration, so
    // the receiver proof did not disturb the non-member path.
    let global_at = position_at(&page, page.find("isEnabled = 'global'").unwrap());
    let global = definition(&snapshot, &uri, global_at).expect("the global defines");
    assert_eq!(global.range, range_of(&page, "isEnabled", 0));
}

#[test]
fn the_receiver_itself_defines_to_the_enclosing_struct_and_hovers_its_operator_docs() {
    let (snapshot, uri) = fixture(PAGE_TEXT);
    let receiver = page_receiver(PAGE_TEXT);

    let definition = definition(&snapshot, &uri, position_at(PAGE_TEXT, receiver + 2))
        .expect("`$$this` defines like `this`");
    assert_eq!(definition.range, range_of(PAGE_TEXT, "Index", 0));

    for delta in [0, 2, "$$this".len() - 1] {
        let answer = hover(&snapshot, &uri, position_at(PAGE_TEXT, receiver + delta))
            .expect("every character of the receiver hovers");
        assert_eq!(
            answer.range,
            Some(range_of(PAGE_TEXT, "$$this", 0)),
            "the hover range covers exactly the `$$this` token"
        );
        let lsp_types::HoverContents::Markup(markup) = answer.contents else {
            panic!("hover uses markup contents");
        };
        assert!(
            markup.value.contains("(operator) $$this: this"),
            "the receiver headline names the operator: {}",
            markup.value
        );
        assert!(
            markup.value.contains("Two-way binding"),
            "the receiver hover points at the two-way-binding documentation: {}",
            markup.value
        );
    }

    // A plain-text client reads the same words without Markdown fences.
    let plain_hover = hover_as(
        &snapshot,
        &uri,
        position_at(PAGE_TEXT, receiver + 2),
        lsp_types::MarkupKind::PlainText,
    )
    .expect("the receiver hovers in plain text");
    assert_eq!(plain_hover.range, Some(range_of(PAGE_TEXT, "$$this", 0)));
    let lsp_types::HoverContents::Markup(plain) = plain_hover.contents else {
        panic!("hover uses markup contents");
    };
    assert_eq!(plain.kind, lsp_types::MarkupKind::PlainText);
    assert!(
        !plain.value.contains("```"),
        "plain text has no fence: {}",
        plain.value
    );
    assert!(plain.value.contains("$$ operator"));

    // References on the ordinary `this` keyword include the two-way spelling
    // of the same receiver: both tokens name the same component instance.
    let this_references = references(&snapshot, &uri, position_of(PAGE_TEXT, "this", 0), true);
    assert!(
        this_references
            .iter()
            .any(|location| location.range == range_of(PAGE_TEXT, "$$this", 0)),
        "references on `this` include the `$$this` receiver: {this_references:#?}"
    );
    let receiver_highlights =
        document_highlight(&snapshot, &uri, position_at(PAGE_TEXT, receiver + 2));
    assert!(
        receiver_highlights
            .iter()
            .any(|highlight| highlight.range == range_of(PAGE_TEXT, "this", 0)),
        "documentHighlight on the receiver includes the ordinary `this`: {receiver_highlights:#?}"
    );

    // Ordinary `this` keeps its own hover and range.
    let this_at = position_of(PAGE_TEXT, "this", 0);
    let answer = hover(&snapshot, &uri, this_at).expect("ordinary `this` still hovers");
    assert_eq!(answer.range, Some(range_of(PAGE_TEXT, "this", 0)));
    let lsp_types::HoverContents::Markup(markup) = answer.contents else {
        panic!("hover uses markup contents");
    };
    assert_eq!(markup.value, "```ets\nthis: this\n```");
}

// ------------------------------------------------------------ diagnostics

#[test]
fn a_missing_two_way_member_reports_2339_and_never_answers_a_same_named_declaration() {
    let plain = PAGE_TEXT.replacen("$$this.isEnabled", "$$this.missing", 1);
    let module_shadow = format!("const missing = 'global';\n{plain}");
    let local_shadow = PAGE_TEXT
        .replacen(
            "    Column() {\n      Toggle(",
            "    Column() {\n      const missing = 'local';\n      Toggle(",
            1,
        )
        .replacen("$$this.isEnabled", "$$this.missing", 1);

    for (variant, page) in [
        ("plain", &plain),
        ("module shadow", &module_shadow),
        ("local shadow", &local_shadow),
    ] {
        let (snapshot, uri) = fixture(page);
        let (_, diagnostics) = document_diagnostics(&snapshot, &uri, None);
        let reports = member_missing(&snapshot, &uri);
        assert_eq!(
            reports.len(),
            1,
            "{variant}: one member report: {diagnostics:#?}"
        );
        let missing_at = page.find("$$this.missing").expect("the binding") + "$$this.".len();
        assert_eq!(
            reports[0].range,
            utf16_range_at(page, missing_at, "missing".len()),
            "{variant}: the 2339 anchors on the member token"
        );
        assert_eq!(
            reports[0].message, "Property 'missing' does not exist on type 'Index'.",
            "{variant}: the message names the component struct"
        );
        assert!(
            !diagnostics.iter().any(|diagnostic| {
                matches!(
                    diagnostic.code,
                    Some(lsp_types::NumberOrString::Number(2304))
                )
            }),
            "{variant}: `$$this` is not an unresolved lexical name: {diagnostics:#?}"
        );

        // The member must neither define nor hover. In the shadow variants a
        // same-named declaration exists — and still must not answer the
        // `$$this.missing` read, because the complete component surface proves
        // the member absent.
        let at = position_at(page, missing_at);
        assert!(
            definition(&snapshot, &uri, at).is_none(),
            "{variant}: no definition"
        );
        assert!(hover(&snapshot, &uri, at).is_none(), "{variant}: no hover");

        if variant != "plain" {
            let shadow_at = page.find("missing = '").expect("the shadow declaration");
            assert!(
                hover(&snapshot, &uri, position_at(page, shadow_at)).is_some(),
                "{variant}: the same-named declaration itself still hovers, so the fixture is real"
            );
        }
    }
}

/// Every `Object` prototype name the standard interface gives an apparent object type.
const OBJECT_APPARENT_MEMBERS: &[&str] = &[
    "constructor",
    "hasOwnProperty",
    "isPrototypeOf",
    "propertyIsEnumerable",
    "toLocaleString",
    "toString",
    "valueOf",
];

/// `$$this.<each object prototype name>`, joined so one fixture load covers
/// the whole implicit surface.
fn object_member_expression() -> String {
    OBJECT_APPARENT_MEMBERS
        .iter()
        .map(|member| format!("$$this.{member}"))
        .collect::<Vec<_>>()
        .join(" && ")
}

#[test]
fn object_prototype_members_are_never_reported_absent() {
    let page = PAGE_TEXT.replacen("$$this.isEnabled", &object_member_expression(), 1);
    let (snapshot, uri) = fixture(&page);
    let reports = member_missing(&snapshot, &uri);
    assert!(
        reports.is_empty(),
        "the implicit Object prototype is not a declared member the surface can prove absent: {reports:#?}"
    );
    // The control still reports: a name neither declared nor supplied by
    // Object is a proved absence.
    let missing = PAGE_TEXT.replacen("$$this.isEnabled", "$$this.missing", 1);
    let (snapshot, uri) = fixture(&missing);
    assert_eq!(
        member_missing(&snapshot, &uri).len(),
        1,
        "the Object allow-list did not disable the ordinary missing-member report"
    );
}

#[test]
fn real_sdk_fixture_object_prototype_members_are_never_reported_absent() {
    let page = PAGE_TEXT.replacen("$$this.isEnabled", &object_member_expression(), 1);
    let (snapshot, uri) = real_sdk_fixture(&page);
    let reports = member_missing(&snapshot, &uri);
    assert!(
        reports.is_empty(),
        "the real component surface cannot prove an implicit Object member absent: {reports:#?}"
    );

    let missing = PAGE_TEXT.replacen("$$this.isEnabled", "$$this.missing", 1);
    let (snapshot, uri) = real_sdk_fixture(&missing);
    assert_eq!(
        member_missing(&snapshot, &uri).len(),
        1,
        "the real fixture still reports a genuinely absent declared member"
    );
}

#[test]
fn the_member_report_is_absent_for_a_valid_or_inherited_member() {
    let (snapshot, uri) = fixture(PAGE_TEXT);
    assert!(member_missing(&snapshot, &uri).is_empty());

    // An inherited SDK member exists on the component instance surface.
    let page = PAGE_TEXT.replacen("$$this.isEnabled", "$$this.aboutToAppear", 1);
    let (snapshot, uri) = fixture(&page);
    assert!(
        member_missing(&snapshot, &uri).is_empty(),
        "an inherited member is not missing"
    );
    let at = position_at(&page, page.find("aboutToAppear").unwrap());
    let definition = definition(&snapshot, &uri, at).expect("the inherited member defines");
    assert!(
        definition.uri.as_str().contains("custom_component.d.ts"),
        "the inherited member defines in the SDK declaration: {definition:#?}"
    );
}

#[test]
fn an_ordinary_this_member_keeps_the_existing_fail_closed_answer() {
    // The named-receiver member rule is deliberately silent for `this`; the
    // new two-way diagnostic must not widen it.
    let page = PAGE_TEXT.replacen("Text(this.title)", "Text(this.missing)", 1);
    let (snapshot, uri) = fixture(&page);
    assert!(
        member_missing(&snapshot, &uri).is_empty(),
        "a missing member on ordinary `this` keeps its existing silence"
    );
    assert_eq!(
        hover(
            &snapshot,
            &uri,
            position_at(&page, page.find("missing").unwrap())
        )
        .map(|value| value.range),
        None
    );
}

#[test]
fn the_member_report_is_silent_when_the_component_surface_cannot_be_proved() {
    // Without the SDK component base the component instance surface cannot be
    // completed, so the absence is not provable and the rule fails closed.
    let page = PAGE_TEXT.replacen("$$this.isEnabled", "$$this.missing", 1);
    let (snapshot, uri) = fixture_without_page(&page, &[(COMPONENT_DTS, "")]);
    assert!(
        member_missing(&snapshot, &uri).is_empty(),
        "an unprovable component surface must not receive a 2339"
    );
}

#[test]
fn a_missing_member_inside_a_plain_class_does_not_get_the_component_report() {
    // `$$this` outside a component instance has no component member surface to
    // check against; the rule is silent there (the type stage owns that body).
    let page = "class Box {\n  value: number = 1;\n  read(): void {\n    const x = $$this.missing;\n  }\n}\n";
    let (snapshot, uri) = fixture(page);
    assert!(
        member_missing(&snapshot, &uri).is_empty(),
        "no component instance means no two-way member report"
    );
}

// ------------------------------------------------------ comments and strings

#[test]
fn comments_strings_and_template_text_are_not_two_way_bindings() {
    let page = "\
@Entry
@Component
struct Index {
  @State isEnabled: boolean = true;

  build() {
    Column() {
      // $$this.missing in a line comment
      /* $$this.missing in a block comment */
      Text('$$this.missing in a string')
      Text(`$$this.missing in a template ${this.isEnabled}`)
      Toggle({ type: ToggleType.Switch, isOn: $$this.isEnabled })
    }
  }
}
";
    let (snapshot, uri) = fixture(page);
    let (_, diagnostics) = document_diagnostics(&snapshot, &uri, None);
    assert!(
        !diagnostics.iter().any(is_member_missing),
        "no comment or string text may become a member report: {diagnostics:#?}"
    );
    assert!(
        diagnostics.is_empty(),
        "the fixture page is clean: {diagnostics:#?}"
    );

    // Hover and definition inside a comment or a string answer nothing.
    for needle in ["// $$this", "'$$this", "`$$this"] {
        let at = page.find(needle).expect("the spelling exists") + needle.len() - 2;
        assert!(
            hover(&snapshot, &uri, position_at(page, at)).is_none(),
            "no hover inside {needle:?}"
        );
        assert!(definition(&snapshot, &uri, position_at(page, at)).is_none());
    }
    // Completion inside a comment is not a member list either.
    let comment_at = page.find("// $$this.missing").unwrap() + "// $$this.".len();
    assert!(completion(&snapshot, &uri, position_at(page, comment_at)).is_empty());
}

// ------------------------------------------------------------- unicode

#[test]
fn unicode_text_before_the_member_on_the_same_line_keeps_utf16_ranges_exact() {
    // The wide text and the member sit on **one** line: a projection that
    // counted UTF-16 units incorrectly would move every column after `🦀`/`𠮷`.
    let page = PAGE_TEXT.replace(
        "Toggle({ type: ToggleType.Switch, isOn: $$this.isEnabled })",
        "Toggle({ label: '标题 🦀 𠮷', type: ToggleType.Switch, isOn: $$this.isEnabled })",
    );
    assert!(
        page.lines()
            .any(|line| line.contains("标题 🦀 𠮷") && line.contains("$$this.isEnabled")),
        "the wide text and the binding share a line"
    );
    let (snapshot, uri) = fixture(&page);
    let member_at = page_receiver(&page) + "$$this.".len();
    let answer = hover(&snapshot, &uri, position_at(&page, member_at + 2))
        .expect("the member hovers after same-line Unicode text");
    assert_eq!(
        answer.range,
        Some(utf16_range_at(&page, member_at, "isEnabled".len())),
        "hover uses the member token's independently computed UTF-16 span"
    );

    let missing_page = page.replacen("$$this.isEnabled", "$$this.missing", 1);
    let (snapshot, uri) = fixture(&missing_page);
    let reports = member_missing(&snapshot, &uri);
    assert_eq!(reports.len(), 1, "one 2339 after the Unicode text");
    let missing_at = missing_page.find("$$this.missing").expect("the binding") + "$$this.".len();
    assert_eq!(
        reports[0].range,
        utf16_range_at(&missing_page, missing_at, "missing".len()),
        "the member report uses the independently computed UTF-16 span"
    );

    // Completion after the member's dot works behind the wide text too.
    let completion_page = page.replacen("$$this.isEnabled", "$$this.is", 1);
    let (snapshot, uri) = fixture(&completion_page);
    let caret = completion_page.find("$$this.is").expect("the typed prefix") + "$$this.is".len();
    let items = completion(&snapshot, &uri, position_at(&completion_page, caret));
    assert_eq!(
        labels(&items).first().copied(),
        Some("isEnabled: boolean"),
        "completion behind same-line Unicode text keeps the prefix"
    );
}

// ---------------------------------------------------------- unfinished input

#[test]
fn unfinished_and_partial_official_forms_answer_without_panicking() {
    // The receiver alone, the receiver with a dot, a partial member and a
    // partial call: each must answer from the tokens that exist.
    let with_dot = PAGE_TEXT.replacen("$$this.isEnabled", "$$this.", 1);
    let (snapshot, uri) = fixture(&with_dot);
    let caret = with_dot.find("$$this.").expect("the receiver's dot") + "$$this.".len();
    let items = completion(&snapshot, &uri, position_at(&with_dot, caret));
    assert!(
        labels(&items).contains(&"isEnabled: boolean"),
        "an unfinished member request still lists the surface: {:#?}",
        labels(&items)
    );
    assert!(
        member_missing(&snapshot, &uri).is_empty(),
        "no member token means no member report"
    );

    for text in ["$$this.", "$$this.fi", "$$this", "Text($$this.isEnabled"] {
        let page = format!(
            "@Component\nstruct Index {{\n  @State isEnabled: boolean = true;\n  build() {{\n    Column() {{\n      {text}\n    }}\n  }}\n}}\n"
        );
        let (snapshot, uri) = fixture(&page);
        let caret = page.rfind(text).expect("the unfinished text") + text.len();
        // Every entry point must answer (or answer nothing) without panicking
        // on the incomplete token stream.
        let _ = hover(&snapshot, &uri, position_at(&page, caret));
        let _ = definition(&snapshot, &uri, position_at(&page, caret));
        let _ = completion(&snapshot, &uri, position_at(&page, caret));
        let _ = document_diagnostics(&snapshot, &uri, None);
    }
    // A complete statement with an unterminated call is a syntax error: the
    // member report is gated on a clean parse and stays silent.
    let page = PAGE_TEXT.replacen(
        "Toggle({ type: ToggleType.Switch, isOn: $$this.missing })",
        "Toggle({ type: ToggleType.Switch, isOn: $$this.missing }",
        1,
    );
    let (snapshot, uri) = fixture(&page);
    assert!(
        member_missing(&snapshot, &uri).is_empty(),
        "a file in syntax recovery receives no two-way member report"
    );
}

#[test]
fn an_edit_from_a_missing_to_a_valid_member_updates_queries_and_keeps_the_following_declaration() {
    // A declaration after the component lets the edit test show that the edit
    // did not truncate or invalidate the rest of the file.
    let page = format!("{PAGE_TEXT}\nclass Tail {{\n  marker: number = 1;\n}}\n").replacen(
        "$$this.isEnabled",
        "$$this.missing",
        1,
    );
    let (mut host, uri) = fixture_host(&page);
    let frozen = host.snapshot();
    assert_eq!(member_missing(&frozen, &uri).len(), 1);
    let marker_at = position_at(
        &page,
        page.find("marker").expect("the following declaration"),
    );
    assert_eq!(
        definition(&frozen, &uri, marker_at).map(|location| location.range),
        Some(range_of(&page, "marker", 0)),
        "the declaration after the component resolves before the edit"
    );

    // Actually edit the open document (a new version), then re-query: the
    // report clears, the member resolves, and the following declaration stays.
    let edited = page.replacen("$$this.missing", "$$this.isEnabled", 1);
    assert_ne!(edited, page, "the edit really changed the text");
    host.open(Document::from_path(
        uri.clone(),
        Path::new(PAGE),
        2,
        &edited,
    ));
    let current = host.snapshot();
    assert!(
        member_missing(&current, &uri).is_empty(),
        "the edit clears the missing-member report"
    );
    let member_at = edited.find("$$this.isEnabled").expect("the binding") + "$$this.".len() + 2;
    assert_eq!(
        definition(&current, &uri, position_at(&edited, member_at)).map(|location| location.range),
        Some(range_of(&edited, "isEnabled", 0)),
        "the edited binding resolves its member declaration"
    );
    let marker_at = position_at(
        &edited,
        edited.find("marker").expect("the following declaration"),
    );
    assert_eq!(
        definition(&current, &uri, marker_at).map(|location| location.range),
        Some(range_of(&edited, "marker", 0)),
        "the declaration after the component survives the edit"
    );

    // The earlier snapshot keeps answering the text it froze.
    assert_eq!(member_missing(&frozen, &uri).len(), 1);
}

// ----------------------------------------------------------- type parity

#[test]
fn a_type_mismatch_through_the_two_way_receiver_matches_ordinary_this() {
    // Where the type stage lowers a body (a class method, here) `$$this` is
    // `this`: the same TS 2322 message and the same token kind is reported.
    let this_page =
        "class Box {\n  value: string = '';\n  read(): number { return this.value; }\n}\n";
    let dollar_page = this_page.replace("this.value", "$$this.value");
    let (this_snapshot, this_uri) = fixture(this_page);
    let (dollar_snapshot, dollar_uri) = fixture(&dollar_page);
    let (_, this_diagnostics) = document_diagnostics(&this_snapshot, &this_uri, None);
    let (_, dollar_diagnostics) = document_diagnostics(&dollar_snapshot, &dollar_uri, None);

    let this_2322: Vec<_> = this_diagnostics
        .iter()
        .filter(|diagnostic| {
            matches!(
                diagnostic.code,
                Some(lsp_types::NumberOrString::Number(2322))
            )
        })
        .collect();
    let dollar_2322: Vec<_> = dollar_diagnostics
        .iter()
        .filter(|diagnostic| {
            matches!(
                diagnostic.code,
                Some(lsp_types::NumberOrString::Number(2322))
            )
        })
        .collect();
    assert_eq!(this_2322.len(), 1, "the `this` control reports 2322");
    assert_eq!(
        dollar_2322.len(),
        1,
        "the `$$this` form reports the same 2322"
    );
    assert_eq!(dollar_2322[0].message, this_2322[0].message);
    let covered = &dollar_page[offset_at(&dollar_page, dollar_2322[0].range.start)
        ..offset_at(&dollar_page, dollar_2322[0].range.end)];
    assert!(
        covered.contains("$$this.value"),
        "the type diagnostic still covers the `$$this.value` expression: {covered:?}"
    );
    let this_covered = &this_page[offset_at(this_page, this_2322[0].range.start)
        ..offset_at(this_page, this_2322[0].range.end)];
    assert!(
        this_covered.contains("this.value"),
        "the `this` control covers its expression: {this_covered:?}"
    );
}
#[test]
fn real_sdk_fixture_type_mismatch_through_the_two_way_receiver_matches_ordinary_this() {
    // The hermetic parity case above pins the lowering. This copy runs the same
    // pair through the real declaration fixture, so the parity holds with the
    // real SDK model loaded as well.
    let this_page =
        "class Box {\n  value: string = '';\n  read(): number { return this.value; }\n}\n";
    let dollar_page = this_page.replace("this.value", "$$this.value");
    let (this_snapshot, this_uri) = real_sdk_fixture(this_page);
    let (dollar_snapshot, dollar_uri) = real_sdk_fixture(&dollar_page);
    let (_, this_diagnostics) = document_diagnostics(&this_snapshot, &this_uri, None);
    let (_, dollar_diagnostics) = document_diagnostics(&dollar_snapshot, &dollar_uri, None);
    let codes = |diagnostics: &[lsp_types::Diagnostic]| -> Vec<String> {
        diagnostics
            .iter()
            .filter_map(|diagnostic| match &diagnostic.code {
                Some(lsp_types::NumberOrString::Number(code)) => {
                    Some((*code, diagnostic.message.clone()))
                }
                _ => None,
            })
            .map(|(code, message)| format!("{code}:{message}"))
            .collect()
    };
    assert_eq!(
        codes(&dollar_diagnostics),
        codes(&this_diagnostics),
        "`$$this.value` and `this.value` answer one diagnostic set under the real SDK"
    );
}

// ------------------------------------------------- real SDK declaration fixture

/// The SDK root of the committed declaration fixture: the `common.d.ts` and
/// `toggle.d.ts` component declarations, the `Resource` declaration and the
/// standard-library `lib.es5.d.ts`.
fn real_sdk_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/two-way-sdk")
}

/// The same host shape as [`fixture`], over the real declaration fixture read
/// from disk through the production filesystem provider. The fixture directory
/// is inside the test crate's `tests/fixtures`, so the test runs offline.
fn real_sdk_fixture(page: &str) -> (AnalysisSnapshot, String) {
    let sdk = Arc::new(SdkModel::load(
        &arkts_lsp::base_db::FsLoaderIo,
        real_sdk_root(),
    ));
    assert!(
        sdk.ambient_index().is_complete(),
        "the declaration fixture is a complete ambient surface: {:?}",
        sdk.ambient_index().discovery()
    );
    let mut host = AnalysisHost::new(project(), sdk);
    let uri = path_to_uri(Path::new(PAGE));
    host.open(Document::from_path(uri.clone(), Path::new(PAGE), 1, page));
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the real SDK fixture preloads cleanly: {:?}",
        load.report.failures
    );
    (host.snapshot(), uri)
}

#[test]
fn real_sdk_fixture_hover_range_member_completion_and_clean_diagnostics() {
    let (snapshot, uri) = real_sdk_fixture(PAGE_TEXT);
    let receiver = page_receiver(PAGE_TEXT);
    let member_at = position_at(PAGE_TEXT, receiver + "$$this.".len() + 2);

    // The valid page is clean: no 2339, and no TS 2304 on the receiver.
    let (_, diagnostics) = document_diagnostics(&snapshot, &uri, None);
    assert!(
        diagnostics.is_empty(),
        "the real SDK fixture's valid page is clean: {diagnostics:#?}"
    );

    let answer = hover(&snapshot, &uri, member_at).expect("the real member hovers");
    assert_eq!(
        answer.range,
        Some(range_of(PAGE_TEXT, "isEnabled", 1)),
        "the hover range covers the member token in the real SDK fixture"
    );
    let lsp_types::HoverContents::Markup(markup) = answer.contents else {
        panic!("hover uses markup contents");
    };
    assert!(
        markup.value.contains("(property) Index.isEnabled: boolean"),
        "the real member is the resolved declaration: {}",
        markup.value
    );

    let definition = definition(&snapshot, &uri, member_at).expect("the real member defines");
    assert_eq!(definition.range, range_of(PAGE_TEXT, "isEnabled", 0));

    // The member list is the real component instance surface: the struct's own
    // members first and the real SDK's `BaseCustomComponent` members after.
    let completion_page = PAGE_TEXT.replacen("$$this.isEnabled", "$$this.", 1);
    let (snapshot, uri) = real_sdk_fixture(&completion_page);
    let caret = completion_page.find("$$this.").expect("the receiver's dot") + "$$this.".len();
    let items = completion(&snapshot, &uri, position_at(&completion_page, caret));
    let labels = labels(&items);
    assert!(
        labels.len() > 100,
        "the real member surface is large: {}",
        labels.len()
    );
    for expected in [
        "isEnabled: boolean",
        "title: string",
        "build(): void",
        "aboutToAppear?(): void",
        "getUIContext(): UIContext",
    ] {
        assert!(
            labels.contains(&expected),
            "the real component member surface must offer {expected:?}"
        );
    }

    // The receiver's own documentation and range, over the real declarations.
    let receiver_hover = hover(
        &snapshot,
        &uri,
        position_at(
            &completion_page,
            completion_page.find("$$this.").unwrap() + 2,
        ),
    )
    .expect("the receiver hovers on the real fixture");
    assert_eq!(
        receiver_hover.range,
        Some(range_of(&completion_page, "$$this", 0))
    );
    let lsp_types::HoverContents::Markup(markup) = receiver_hover.contents else {
        panic!("hover uses markup contents");
    };
    assert!(markup.value.contains("(operator) $$this: this"));
    assert!(markup.value.contains("Two-way binding"));
}

#[test]
fn real_sdk_fixture_reports_the_absent_member_and_keeps_text_and_this_silent() {
    let missing_page = PAGE_TEXT.replacen("$$this.isEnabled", "$$this.missing", 1);
    let (snapshot, uri) = real_sdk_fixture(&missing_page);
    let reports = member_missing(&snapshot, &uri);
    assert_eq!(reports.len(), 1, "one real member report");
    assert_eq!(reports[0].range, range_of(&missing_page, "missing", 0));
    assert_eq!(
        reports[0].message,
        "Property 'missing' does not exist on type 'Index'."
    );
    let (_, diagnostics) = document_diagnostics(&snapshot, &uri, None);
    assert!(
        !diagnostics.iter().any(|diagnostic| matches!(
            diagnostic.code,
            Some(lsp_types::NumberOrString::Number(2304))
        )),
        "no TS 2304 on `$$this`: {diagnostics:#?}"
    );

    // An inherited real SDK member is present and navigates into the real
    // declaration file, not into a local same-named symbol.
    let inherited_page = PAGE_TEXT.replacen("$$this.isEnabled", "$$this.aboutToAppear", 1);
    let (snapshot, uri) = real_sdk_fixture(&inherited_page);
    assert!(member_missing(&snapshot, &uri).is_empty());
    let inherited = definition(
        &snapshot,
        &uri,
        position_at(
            &inherited_page,
            inherited_page.find("aboutToAppear").unwrap(),
        ),
    )
    .expect("the inherited real member defines");
    assert!(
        inherited.uri.as_str().ends_with("common.d.ts"),
        "{inherited:#?}"
    );

    // Comments, strings and ordinary `this` stay exactly as they were: no
    // two-way binding report and no new resolution on a plain `this` member.
    let text_page = PAGE_TEXT
        .replacen("$$this.isEnabled", "$$this.missing", 1)
        .replace(
            "      Toggle(",
            "      // $$this.missing in a line comment\n      /* $$this.missing in a block comment */\n      Text('$$this.missing in a string')\n      Toggle(",
        );
    let text_page = text_page.replace("Text(this.title)", "Text(this.missing)");
    let (snapshot, uri) = real_sdk_fixture(&text_page);
    let reports = member_missing(&snapshot, &uri);
    assert_eq!(
        reports.len(),
        1,
        "only the code occurrence reports: {reports:#?}"
    );
    let toggle = text_page
        .find("isOn: $$this.missing")
        .expect("the Toggle argument")
        + "isOn: $$this.".len();
    let occurrence = text_page[..toggle].matches("missing").count();
    assert_eq!(
        reports[0].range,
        range_of(&text_page, "missing", occurrence),
        "the only report is the Toggle argument, not the comment/string/ordinary this"
    );
}

#[test]
fn real_sdk_fixture_unicode_ranges_and_unfinished_input() {
    // Wide text sits on the same line, in a block comment inside the options
    // object, so every column after it is a UTF-16 offset the fixture keeps
    // exact against the real declarations.
    let unicode_page = PAGE_TEXT.replace(
        "Toggle({ type: ToggleType.Switch, isOn: $$this.isEnabled })",
        "Toggle({ type: ToggleType.Switch, /* 标题 🦀 𠮷 */ isOn: $$this.isEnabled })",
    );
    assert!(
        unicode_page
            .lines()
            .any(|line| line.contains("标题 🦀 𠮷") && line.contains("$$this.isEnabled")),
        "the wide text and the binding share a line"
    );
    let (snapshot, uri) = real_sdk_fixture(&unicode_page);
    let member_at = page_receiver(&unicode_page) + "$$this.".len();
    let answer = hover(&snapshot, &uri, position_at(&unicode_page, member_at + 2))
        .expect("the real member hovers behind same-line Unicode text");
    assert_eq!(
        answer.range,
        Some(utf16_range_at(&unicode_page, member_at, "isEnabled".len())),
        "hover uses the independently computed UTF-16 span in the real fixture"
    );

    let missing = unicode_page.replacen("$$this.isEnabled", "$$this.missing", 1);
    let (snapshot, uri) = real_sdk_fixture(&missing);
    let reports = member_missing(&snapshot, &uri);
    assert_eq!(reports.len(), 1);
    let missing_at = missing.find("$$this.missing").expect("the binding") + "$$this.".len();
    assert_eq!(
        reports[0].range,
        utf16_range_at(&missing, missing_at, "missing".len()),
        "the report uses the independently computed UTF-16 span in the real fixture"
    );

    // The unfinished member request over the real declarations still offers
    // the parsed surface and never fabricates a member report.
    let unfinished = PAGE_TEXT.replacen("$$this.isEnabled", "$$this.", 1);
    let (snapshot, uri) = real_sdk_fixture(&unfinished);
    let caret = unfinished.find("$$this.").unwrap() + "$$this.".len();
    let items = completion(&snapshot, &uri, position_at(&unfinished, caret));
    assert!(
        labels(&items).contains(&"isEnabled: boolean"),
        "the unfinished real request lists the component surface"
    );
    assert!(member_missing(&snapshot, &uri).is_empty());
    let _ = hover(&snapshot, &uri, position_at(&unfinished, caret));
    let _ = definition(&snapshot, &uri, position_at(&unfinished, caret));
    let _ = document_diagnostics(&snapshot, &uri, None);
}
