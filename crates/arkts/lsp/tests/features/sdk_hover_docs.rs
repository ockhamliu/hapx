//! The declaration-bound **JSDoc model** at the hover boundary, hermetic
//! (see `docs/arkts-lsp-design.md`).
//!
//! `analysis/sdk_surface/docs.rs` owns the extraction model; this file pins its
//! user-visible projection through `textDocument/hover` over an in-memory SDK
//! tree and an in-memory project, exactly as `tests/resolution/sdk_type_surface.rs` does
//! for the rest of the surface. Every assertion is a structural substring, not
//! `Some`, and the whole file proves the query reads no provider.
//!
//! # Coverage
//!
//! * **empty JSDoc** — a declaration without leading documentation still
//!   renders its declared value type and overloads;
//! * **deduplication** — the real SDK's repeated versioned blocks (one comment
//!   per `@since`) contribute their description once;
//! * **tags** — `@param`, `@returns`, `@deprecated` and `@since` survive,
//!   `@syscap`/`@crossplatform`/`@form` are dropped;
//! * **escaping** — documentation backticks and fences cannot escape the
//!   hover's own Markdown;
//! * **completeness** — a documentation past the *old* 600-character/24-line
//!   display budget, and the *old* 16-shape overload render cap, come back
//!   whole: the tail, the trailing tags and the second of two merged documents
//!   survive, and no cut marker is emitted;
//! * **inline links ** — every documentation path (local,
//!   cross-file, SDK value, SDK member) renders `{@link …}` through the shared
//!   model, in the markup kind the client negotiated, and an unnamed declaring
//!   file degrades to its literal documentation rather than dropping it;
//! * **zero provider reads** — every hover above reads the frozen snapshot.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::doc_links::{DocSource, render_docs_linked};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::sdk_surface::{DocMarkup, extract_doc, render_docs_as};
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::hover::{hover, hover_as};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, TextPosition, TextRange, path_to_uri};
use arkts_lsp_test_support::coords::position_of;

// ------------------------------------------------------------------ fixture

const ROOT: &str = "/docs/project";
const ETS: &str = "/docs/project/entry/src/main/ets";
const PAGE: &str = "/docs/project/entry/src/main/ets/Index.ets";
const OTHER: &str = "/docs/project/entry/src/main/ets/Other.ets";

const SDK_ROOT: &str = "/docs/sdk";
const SDK_PKG: &str = "/docs/sdk/sdk-pkg.json";
const DOCS_DTS: &str = "/docs/sdk/openharmony/ets/component/docs.d.ts";

const PAGE_TEXT: &str = "\
const documented = Documented;
const deprecated = Deprecated;
const escaped = Escaped;
const overlong = Overlong;
const undocumented = Undocumented;
const duplicated = Duplicated;
";

const SDK_PKG_TEXT: &str = "{\"data\":{\"apiVersion\":\"12\",\"platformVersion\":\"5.0.0\"}}\n";

/// The last description line of [`docs_dts_text`]'s overlong block. It sits far
/// past the old 600-character/24-line budget, so its presence is the proof that
/// nothing was cut.
const OVERLONG_TAIL: &str = "Overlong description line 79";

/// The declaration file the tests hover over. Each declaration isolates one
/// documentation shape, so an assertion about one cannot be satisfied by
/// another.
fn docs_dts_text() -> String {
    let mut text = String::new();
    // Two versioned blocks: the same description under `@since 7` and
    // `@since 11`, because that is exactly how the real SDK repeats an API.
    for (extra, since) in [("", "7"), (" * @crossplatform\n * @form\n", "11")] {
        text.push_str("/**\n");
        text.push_str(" * Builds the documented widget.\n");
        text.push_str(" *\n");
        text.push_str(" * @param { number | string } value - the widget size.\n");
        text.push_str(" * @returns { DocumentedAttribute } The attribute of the widget.\n");
        text.push_str(" * @syscap SystemCapability.ArkUI.ArkUI.Full\n");
        text.push_str(extra);
        text.push_str(&format!(" * @since {since}\n"));
        text.push_str(" */\n");
    }
    text.push_str("declare const Documented: DocumentedInterface;\n");
    text.push_str("interface DocumentedInterface {\n");
    text.push_str("  (value?: number | string): DocumentedAttribute;\n");
    text.push_str("}\n");
    text.push_str("declare class DocumentedAttribute {\n");
    text.push_str("  resize(value: number | string): DocumentedAttribute;\n");
    text.push_str("}\n");

    // A deprecated declaration with no duplicate block.
    text.push_str("/**\n");
    text.push_str(" * The old widget.\n");
    text.push_str(" *\n");
    text.push_str(" * @deprecated since 9; use Documented instead.\n");
    text.push_str(" * @since 7\n");
    text.push_str(" */\n");
    text.push_str("declare const Deprecated: DeprecatedInterface;\n");
    text.push_str("interface DeprecatedInterface {\n");
    text.push_str("  (): DeprecatedAttribute;\n");
    text.push_str("}\n");
    text.push_str("declare class DeprecatedAttribute {\n");
    text.push_str("  resize(value: number): DeprecatedAttribute;\n");
    text.push_str("}\n");

    // Documentation that writes Markdown code and a fence of its own.
    text.push_str("/**\n");
    text.push_str(" * Renders `inline` code and a fenced block:\n");
    text.push_str(" *\n");
    text.push_str(" * ```ets\n");
    text.push_str(" * const x = 1;\n");
    text.push_str(" * ```\n");
    text.push_str(" *\n");
    text.push_str(" * @since 7\n");
    text.push_str(" */\n");
    text.push_str("declare const Escaped: EscapedInterface;\n");
    text.push_str("interface EscapedInterface {\n");
    text.push_str("  (): EscapedAttribute;\n");
    text.push_str("}\n");
    text.push_str("declare class EscapedAttribute {\n");
    text.push_str("  resize(value: number): EscapedAttribute;\n");
    text.push_str("}\n");

    // A documentation far past the old 600-character/24-line budget, with a
    // recognizable tail.
    text.push_str("/**\n");
    text.push_str(" * Overlong documentation follows.\n");
    for index in 0..=79 {
        text.push_str(&format!(
            " * Overlong description line {index:02} with enough words to consume the budget.\n"
        ));
    }
    text.push_str(" *\n");
    text.push_str(" * @since 7\n");
    text.push_str(" */\n");
    text.push_str("declare const Overlong: OverlongInterface;\n");
    text.push_str("interface OverlongInterface {\n");
    text.push_str("  (): OverlongAttribute;\n");
    text.push_str("}\n");
    text.push_str("declare class OverlongAttribute {\n");
    text.push_str("  resize(value: number): OverlongAttribute;\n");
    text.push_str("}\n");

    // No leading JSDoc at all.
    text.push_str("declare const Undocumented: UndocumentedInterface;\n");
    text.push_str("interface UndocumentedInterface {\n");
    text.push_str("  (): UndocumentedAttribute;\n");
    text.push_str("}\n");
    text.push_str("declare class UndocumentedAttribute {\n");
    text.push_str("  resize(value: number): UndocumentedAttribute;\n");
    text.push_str("}\n");

    // A documented **type alias**, verbatim-shaped like the real SDK's
    // `SizeChangeCallback`: its own leading JSDoc is the declaration surface of
    // the in-file declaration path, and the packaging noise tags must drop.
    text.push_str("/**\n");
    text.push_str(" * Defines the callback type used in onSizeChange.\n");
    text.push_str(" * The value of oldValue is last size of the component.\n");
    text.push_str(" * The value of newValue is new size of the component.\n");
    text.push_str(" *\n");
    text.push_str(" * @syscap SystemCapability.ArkUI.ArkUI.Full\n");
    text.push_str(" * @stagemodelonly\n");
    text.push_str(" * @crossplatform\n");
    text.push_str(" * @form\n");
    text.push_str(" * @atomicservice\n");
    text.push_str(" * @since 12\n");
    text.push_str(" */\n");
    text.push_str(
        "declare type SizeChangeCallback = (oldValue: SizeOptions, newValue: SizeOptions) => void;\n",
    );

    // The same comment verbatim on both a value and its annotated type: the
    // value path is documented by both, and the identical block must render
    // once.
    text.push_str("/**\n");
    text.push_str(" * The duplicated widget.\n");
    text.push_str(" *\n");
    text.push_str(" * @since 7\n");
    text.push_str(" */\n");
    text.push_str("declare const Duplicated: DuplicatedInterface;\n");
    text.push_str("/**\n");
    text.push_str(" * The duplicated widget.\n");
    text.push_str(" *\n");
    text.push_str(" * @since 7\n");
    text.push_str(" */\n");
    text.push_str("interface DuplicatedInterface {\n");
    text.push_str("  (): DuplicatedAttribute;\n");
    text.push_str("}\n");
    text.push_str("declare class DuplicatedAttribute {\n");
    text.push_str("  resize(value: number): DuplicatedAttribute;\n");
    text.push_str("}\n");
    text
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
        sdk: SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        issues: Vec::new(),
        config_digest: "sdk-hover-docs".to_string(),
    })
}

/// The preloaded host with the page open: the model build, the project preload
/// and the page's document all read through the same in-memory provider.
struct Fixture {
    host: AnalysisHost,
    page: String,
}

fn fixture() -> Fixture {
    fixture_over(PAGE, PAGE_TEXT, &[], &docs_dts_text())
}

/// The preloaded host over a caller-supplied page, its extra in-memory project
/// files and the SDK declaration file. Still hermetic — every byte comes from
/// the in-memory provider — so a boundary fixture needs no real SDK.
fn fixture_over(page: &str, page_text: &str, extra: &[(&str, &str)], dts: &str) -> Fixture {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(page, page_text)
        .add_file(DOCS_DTS, dts.to_string())
        .add_file(SDK_PKG, SDK_PKG_TEXT);
    for (path, text) in extra {
        io.add_file(*path, *text);
    }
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
    let page_uri = path_to_uri(Path::new(page));
    host.open(Document::from_path(
        page_uri.clone(),
        Path::new(page),
        1,
        page_text,
    ));
    Fixture {
        host,
        page: page_uri,
    }
}

/// **.** The overloaded ArkUI container constructor keeps the shared
/// `ColumnOptions` member when both historical and widened option types carry
/// the hovered key.
#[test]
fn overloaded_column_options_keep_the_shared_contextual_member() {
    const PAGE_TEXT: &str = "\
@Component
struct Page {
  build() {
    Column({ space: 5 }) {
      Text('item')
    }
  }
}
";
    const DTS: &str = "\
declare const Column: ColumnInterface;
interface ColumnInterface {
  (options?: ColumnOptions): ColumnAttribute;
  (options?: ColumnOptions | ColumnOptionsV2): ColumnAttribute;
}
interface ColumnOptions {
  space?: string | number;
}
interface ColumnOptionsV2 {
  space?: string | number | Resource;
}
declare class ColumnAttribute {
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let value = hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "space", 0))
        .expect("the shared option member answers");
    let lsp_types::HoverContents::Markup(value) = value.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        value
            .value
            .contains("(property) ColumnOptions.space?: string | number | undefined"),
        "{:?}",
        value.value
    );
}

/// One hover's markdown at the first whole-word `name` in `text`, read from an
/// already-built fixture.
fn markdown_at(fixture: &Fixture, uri: &str, text: &str, name: &str) -> String {
    let snapshot = fixture.host.snapshot();
    let hovered = hover(&snapshot, uri, position_of(text, name, 0))
        .unwrap_or_else(|| panic!("hover on {name}"));
    match hovered.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => panic!("hover uses markdown contents, got {other:?}"),
    }
}

/// The hover markdown on the page's use of `name`.
fn markdown(name: &str) -> String {
    let fixture = fixture();
    markdown_at(&fixture, &fixture.page, PAGE_TEXT, name)
}

/// The hover markdown on the **declaration** of `name` inside its own
/// declaring file (`docs.d.ts`). The SDK declaration never opens as a client
/// document, so this is the in-file path over the frozen input — the exact
/// path that used to drop the declaration's own JSDoc.
fn in_file_markdown(name: &str) -> String {
    let fixture = fixture();
    let text = docs_dts_text();
    let dts = path_to_uri(Path::new(DOCS_DTS));
    markdown_at(&fixture, &dts, &text, name)
}

/// The `declared at …` location line of a hover value.
fn location_line(value: &str) -> &str {
    value
        .lines()
        .find(|line| line.starts_with("declared at line"))
        .unwrap_or_else(|| panic!("the hover carries a location line: {value:?}"))
}

/// The documentation slice of a hover value: between the declaration's closing
/// fence and the `declared at` line. `None` when the hover carries no
/// documentation.
fn documentation(value: &str) -> Option<&str> {
    let after = value.find("\n```\n\n")? + "\n```\n\n".len();
    let end = value.find("\n\ndeclared at line")?;
    (after <= end).then(|| &value[after..end])
}

/// The documentation of a value whose name is `Boundary`, one source line per
/// element of `lines`, with no `@tag`: the rendered documentation is exactly
/// these lines, so a boundary assertion measures the block and nothing else.
fn boundary_dts_text(lines: &[String]) -> String {
    let mut text = String::from("/**\n");
    for line in lines {
        text.push_str(&format!(" * {line}\n"));
    }
    text.push_str(" */\n");
    text.push_str("declare const Boundary: BoundaryInterface;\n");
    text.push_str("interface BoundaryInterface {\n  (): BoundaryAttribute;\n}\n");
    text.push_str("declare class BoundaryAttribute {\n");
    text.push_str("  resize(value: number): BoundaryAttribute;\n}\n");
    text
}

/// A declaration file whose `Overloaded` value publishes `count` call shapes
/// through the interface it is annotated with — the shape the real ArkUI SDK
/// uses for a callable value (`declare const Text: TextInterface`).
fn overload_dts_text(count: usize) -> String {
    let mut text = String::from(
        "declare const Overloaded: OverloadedInterface;\ninterface OverloadedInterface {\n",
    );
    for index in 0..count {
        text.push_str(&format!("  (option{index:02}: number): string;\n"));
    }
    text.push_str("}\n");
    text
}

/// The `Want.parameters` documentation, reduced from the real
/// `@ohos.app.ability.Want.d.ts`: point 1 is long enough that the old
/// 600-character budget never reached points 2–3, the NOTEs, the 100 KB limit
/// or the trailing tag.
fn want_parameters_doc() -> String {
    let mut doc = String::new();
    doc.push_str(" * Want is a carrier for information transfer between objects.\n");
    doc.push_str(" *\n");
    doc.push_str(" * 1. Explicit parameters: the caller supplies the parameter keys,\n");
    for index in 0..24 {
        doc.push_str(&format!(
            " *    documented as explicit parameter key {index:02} of the table.\n"
        ));
    }
    doc.push_str(" * 2. Implicit parameters: the system fills in the implicit keys.\n");
    doc.push_str(" * 3. Data types: only the basic data types are supported.\n");
    doc.push_str(" *\n");
    doc.push_str(" * NOTE: 1. the `ohos.aafwk.param.*` keys are reserved.\n");
    doc.push_str(" * NOTE: 2. the size of the parameters must be less than 100 KB.\n");
    doc.push_str(" *\n");
    doc.push_str(" * @since 9\n");
    doc
}

/// The hermetic SDK declaration file of the `Want` case: an ambient `want`
/// value whose `Want` interface documents `parameters` with
/// [`want_parameters_doc`].
fn want_dts_text() -> String {
    let mut text = String::from("declare const want: Want;\n");
    text.push_str("interface Want {\n  /**\n");
    text.push_str(&want_parameters_doc());
    text.push_str("   */\n  parameters: Record<string, Object>;\n}\n");
    text
}

/// The same documentation shape declared in a **project** file, so the
/// cross-file (not SDK-owned) hover path renders it too.
fn want_other_ets_text() -> String {
    let mut text = String::from("/**\n");
    text.push_str(&want_parameters_doc());
    text.push_str(" */\nexport const PROJECT_DOC = 1;\n");
    text
}

/// The tail the old budget dropped, present in every render of the `Want`
/// documentation above: point 1's own heading, points 2 and 3, every NOTE, the
/// 100 KB limit and the data-type sentence, and the trailing tag.
const WANT_TAIL_MARKERS: &[&str] = &[
    "1. Explicit parameters",
    "2. Implicit parameters",
    "3. Data types",
    "ohos.aafwk.param.*",
    "NOTE: 2. the size of the parameters must be less than 100 KB",
    "only the basic data types",
    "@since 9",
];

/// The page of the `Boundary` fixtures: an ambient reference the surface
/// resolves to the SDK declaration.
const BOUNDARY_PAGE: &str = "const boundary = Boundary;\n";

/// The page of the merged-document fixture.
const TWO_DOCS_PAGE: &str = "const twoDocs = TwoDocs;\n";

/// The page of the overload fixture.
const OVERLOAD_PAGE: &str = "const picked = Overloaded;\n";

/// The page of the `Want` fixture: a project-file import (the cross-file path)
/// and an SDK member read (the `want.parameters` path). `Want` is spelled
/// because the loader's ambient bootstrap scan reads **capitalized** global
/// candidates, and naming the SDK type is what publishes the declaration file.
const WANT_PAGE: &str = "\
import { PROJECT_DOC } from \"./Other\";
const wantValue: Want = want;
const params = want.parameters;
const imported = PROJECT_DOC;
";

// ------------------------------------------------------------------- tests

/// The declaration keyword itself answers with the declaration it introduces.
/// DevEco returns this shape when a caret starts at column 1 of a function or
/// class declaration, while the range remains on the keyword token.
#[test]
fn function_and_class_keyword_hover_describe_the_following_declaration() {
    const TEXT: &str = "\
function declaredFunction(): number {
  return 1;
}
class DeclaredClass {
}
";
    let fixture = fixture_over(PAGE, TEXT, &[], "");
    let snapshot = fixture.host.snapshot();
    for (keyword, headline) in [
        ("function", "function declaredFunction(): number"),
        ("class", "class DeclaredClass"),
    ] {
        let hovered = hover(&snapshot, &fixture.page, position_of(TEXT, keyword, 0))
            .unwrap_or_else(|| panic!("{keyword} keyword answers"));
        let lsp_types::HoverContents::Markup(value) = hovered.contents else {
            panic!("hover uses markdown contents");
        };
        assert!(
            value.value.contains(headline),
            "the keyword names the declaration it introduces: {:?}",
            value.value
        );
        let range = hovered.range.expect("the keyword range is explicit");
        assert_eq!(
            range.start,
            position_of(TEXT, keyword, 0),
            "the hover starts on the keyword"
        );
        assert_eq!(
            range.end,
            lsp_types::Position {
                line: range.start.line,
                character: range.start.character + keyword.encode_utf16().count() as u32,
            }
        );
    }
}

/// **Contract (P0-C item 1).** The two versioned blocks contribute one
/// description; `@param`, `@returns` and both `@since` values survive; the
/// `@syscap`/`@crossplatform`/`@form` noise is dropped; and the declaration's
/// value type and call overload are rendered beside the documentation.
#[test]
fn a_documented_declaration_deduplicates_versioned_blocks_and_drops_noise() {
    let value = markdown("Documented");
    assert_eq!(
        value.matches("Builds the documented widget.").count(),
        1,
        "the repeated versioned description is rendered once: {value:?}"
    );
    for required in [
        "@param value - the widget size.",
        "@returns The attribute of the widget.",
        "@since 7",
        "@since 11",
    ] {
        assert!(
            value.contains(required),
            "the hover keeps {required:?}, got {value:?}"
        );
    }
    for dropped in ["@syscap", "@crossplatform", "@form"] {
        assert!(
            !value.contains(dropped),
            "the noise tag {dropped:?} is dropped, got {value:?}"
        );
    }
    for shape in [
        "const Documented: DocumentedInterface",
        "(value?: number | string): DocumentedAttribute",
        "docs.d.ts",
    ] {
        assert!(
            value.contains(shape),
            "the documented value keeps its declared shape {shape:?}, got {value:?}"
        );
    }
}

/// **Contract (P0-C item 1).** A declaration with no leading JSDoc still renders
/// its declared value type and call overload — documentation never gates the
/// signature — and carries no documentation block at all.
#[test]
fn an_undocumented_declaration_still_renders_its_signature() {
    let value = markdown("Undocumented");
    assert!(
        value.contains(
            "```ets\nconst Undocumented: UndocumentedInterface\n(): UndocumentedAttribute\n```"
        ),
        "the undeclared-doc value renders its type and overload: {value:?}"
    );
    assert!(
        value.contains("declared at line") && value.contains("docs.d.ts"),
        "the hover names the declaring file: {value:?}"
    );
    assert!(
        documentation(&value).is_none(),
        "no documentation block is invented: {value:?}"
    );
    assert!(
        !value.contains("documentation truncated"),
        "a documentation-free hover carries no cut marker: {value:?}"
    );
}

/// **Contract (P0-C item 1).** `@deprecated` is a reader-facing tag and reaches
/// the hover with its text, while the packaging tags stay dropped.
#[test]
fn a_deprecated_declaration_keeps_its_tag() {
    let value = markdown("Deprecated");
    assert!(
        value.contains("@deprecated since 9; use Documented instead."),
        "the deprecation text is rendered: {value:?}"
    );
    assert!(
        !value.contains("@syscap"),
        "the noise tag is still dropped: {value:?}"
    );
}

/// **Contract (P0-C item 1).** Documentation backticks and fences are escaped,
/// so they cannot end the hover's own fenced block or open a new one; the
/// documented text itself is preserved.
#[test]
fn documentation_backticks_and_fences_are_escaped() {
    let value = markdown("Escaped");
    assert!(
        value.contains("\\`inline\\`"),
        "inline code backticks are escaped: {value:?}"
    );
    assert!(
        value.contains("\\`\\`\\`ets"),
        "a documentation fence is escaped: {value:?}"
    );
    assert!(
        !value.contains("```ets\nconst x = 1;"),
        "the escaped fence cannot open a nested code block: {value:?}"
    );
    assert!(
        value.contains("const x = 1;"),
        "the documented text is still readable: {value:?}"
    );
}

/// **Contract.** Documentation far past the old 600-character and
/// 24-line display budgets is returned in full: the head and the tail both
/// reach the hover, the trailing `@since` still closes the block, and no cut
/// marker is emitted.
#[test]
fn an_overlong_documentation_is_rendered_in_full() {
    let value = markdown("Overlong");
    let doc = documentation(&value).expect("the overlong declaration has documentation");
    assert!(
        doc.contains("Overlong documentation follows."),
        "the head of the documentation survives: {doc:?}"
    );
    assert!(
        doc.contains(OVERLONG_TAIL),
        "the tail past the old budget survives: {doc:?}"
    );
    assert!(
        doc.trim_end().ends_with("@since 7"),
        "the trailing tag of the block survives: {doc:?}"
    );
    assert!(
        !value.contains("documentation truncated"),
        "a complete documentation carries no cut marker: {value:?}"
    );
    assert!(
        doc.lines().count() > 80,
        "the whole eighty-line documentation is rendered: {}",
        doc.lines().count()
    );
}

/// **Contract.** A documentation
/// whose first point already exhausts the old budget — written in Chinese with
/// an emoji, a numbered list, a Markdown link and a fenced block — is rendered
/// whole. Nothing is cut mid-structure, and the renderer still escapes only
/// backticks, so the prose, the emoji and the link survive verbatim.
#[test]
fn a_utf8_documentation_with_markdown_structure_is_rendered_whole() {
    let mut dts = String::from("/**\n");
    dts.push_str(" * UTF-8 文档：中文、emoji 😀 与 Markdown 结构。\n *\n");
    dts.push_str(" * 1. 第一点：中文描述足够长以填满旧的 600 字符预算。\n");
    for index in 0..30 {
        dts.push_str(&format!(
            " *    中文填充行 {index:02} 继续填充文档预算直到越过阈值。\n"
        ));
    }
    dts.push_str(" * 2. 第二点：中文列表继续。\n");
    dts.push_str(" * 3. 第三点：中文列表结束。\n *\n");
    dts.push_str(" * See [the guide](https://example.com/guide) for details.\n *\n");
    dts.push_str(" * ```ets\n * const value = 1;\n * ```\n *\n");
    dts.push_str(" * @since 12\n */\n");
    dts.push_str("declare const Utf8Doc: Utf8DocInterface;\n");
    dts.push_str("interface Utf8DocInterface {\n  (): string;\n}\n");
    let page = "const utf8 = Utf8Doc;\n";
    let fixture = fixture_over(PAGE, page, &[], &dts);
    let value = markdown_at(&fixture, &fixture.page, page, "Utf8Doc");
    for marker in [
        "😀",
        "1. 第一点",
        "中文填充行 29",
        "3. 第三点",
        "[the guide](https://example.com/guide)",
        "const value = 1;",
        "@since 12",
    ] {
        assert!(
            value.contains(marker),
            "the whole documentation keeps {marker:?}: {value:?}"
        );
    }
    assert!(
        !value.contains("documentation truncated"),
        "a complete documentation carries no cut marker: {value:?}"
    );
}

/// **Contract.** A one-line documentation of
/// exactly 599, 600 and 601 characters — the old `MAX_DOC_CHARS` boundary — is
/// rendered whole, including the tail that used to sit past the cut.
#[test]
fn documentation_at_the_old_character_boundary_is_rendered_whole() {
    const TAIL: &str = "TAIL";
    for length in [599usize, 600, 601] {
        let line = format!("{}{TAIL}", "C".repeat(length - TAIL.len()));
        let dts = boundary_dts_text(std::slice::from_ref(&line));
        let fixture = fixture_over(PAGE, BOUNDARY_PAGE, &[], &dts);
        let value = markdown_at(&fixture, &fixture.page, BOUNDARY_PAGE, "Boundary");
        let doc = documentation(&value)
            .unwrap_or_else(|| panic!("the {length}-character declaration has documentation"));
        assert_eq!(
            doc.chars().count(),
            length,
            "the whole {length}-character documentation is rendered"
        );
        assert!(
            doc.ends_with(TAIL),
            "the tail of the {length}-character documentation survives: {doc:?}"
        );
    }
}

/// **Contract.** A documentation of exactly 23, 24
/// and 25 lines — the old `MAX_DOC_LINES` boundary — is rendered whole: the
/// last line is present, so the 25-line block is not cut at 24.
#[test]
fn documentation_at_the_old_line_boundary_is_rendered_whole() {
    const LAST: &str = "END-OF-DOCUMENT";
    for count in [23usize, 24, 25] {
        let mut lines: Vec<String> = (0..count)
            .map(|index| format!("boundary description line {index:02}"))
            .collect();
        if let Some(last) = lines.last_mut() {
            last.push(' ');
            last.push_str(LAST);
        }
        let dts = boundary_dts_text(&lines);
        let fixture = fixture_over(PAGE, BOUNDARY_PAGE, &[], &dts);
        let value = markdown_at(&fixture, &fixture.page, BOUNDARY_PAGE, "Boundary");
        let doc = documentation(&value)
            .unwrap_or_else(|| panic!("the {count}-line declaration has documentation"));
        assert_eq!(
            doc.lines().count(),
            count,
            "the whole {count}-line documentation is rendered: {doc:?}"
        );
        assert!(
            doc.ends_with(LAST),
            "the last of the {count} lines survives: {doc:?}"
        );
    }
}

/// **.** The official hover documents a callable value with the
/// value's own comment and the first call signature's comment. An interface
/// comment does not replace either.
#[test]
fn a_callable_value_renders_its_signature_document_not_the_interface_document() {
    let mut dts = String::from("/**\n");
    dts.push_str(" * The value's own document.\n");
    for index in 0..40 {
        dts.push_str(&format!(
            " * value document filler line {index:02} with enough words to exhaust the old budget.\n"
        ));
    }
    dts.push_str(" *\n * @since 7\n */\n");
    dts.push_str("declare const TwoDocs: TwoDocsInterface;\n");
    dts.push_str("/**\n * The interface's own document.\n *\n * @since 6\n */\n");
    dts.push_str("interface TwoDocsInterface {\n");
    dts.push_str("  /**\n   * The first call signature's document.\n   *\n   * @since 9\n   */\n");
    dts.push_str("  (): TwoDocsAttribute;\n}\n");
    dts.push_str(
        "declare class TwoDocsAttribute {\n  resize(value: number): TwoDocsAttribute;\n}\n",
    );
    let fixture = fixture_over(PAGE, TWO_DOCS_PAGE, &[], &dts);
    let value = markdown_at(&fixture, &fixture.page, TWO_DOCS_PAGE, "TwoDocs");
    assert!(
        value.contains("value document filler line 39"),
        "the value document's tail is rendered: {value:?}"
    );
    assert!(
        value.contains("The first call signature's document."),
        "the first call signature's document is rendered: {value:?}"
    );
    assert!(
        !value.contains("The interface's own document."),
        "the interface comment does not stand in for the signature: {value:?}"
    );
    let first = value
        .find("value document filler line 39")
        .expect("the value document's tail");
    let second = value
        .find("The first call signature's document.")
        .expect("the signature document");
    assert!(
        first < second,
        "the value document precedes the signature document: {value:?}"
    );
}

/// **.** A comment's own prose can spell `/**` — `file://**` in a
/// documented URL does — and the block walk must not mistake that tail for a
/// nested opener. The whole comment, including the text after the URL and its
/// `@param`, stays one block.
#[test]
fn a_documented_url_double_star_does_not_split_its_block() {
    const PAGE_TEXT: &str = "const roundTrip = RoundTrip;\n";
    const DTS: &str = "\
/**
 * Obtains an image source.
 *
 * @param { string } src - Source. The path ends with **file://** prefix. See
 * {@link RoundTripAttribute} for the result.
 * @returns { RoundTripAttribute } The attribute of the source.
 * @since 7
 */
declare const RoundTrip: RoundTripInterface;
interface RoundTripInterface {
  (src: string): RoundTripAttribute;
}
declare class RoundTripAttribute {}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let value = markdown_at(&fixture, &fixture.page, PAGE_TEXT, "RoundTrip");
    let doc = documentation(&value).unwrap_or_else(|| panic!("the signature document: {value:?}"));
    assert!(
        doc.contains("Obtains an image source."),
        "the block's first line survives: {doc:?}"
    );
    assert!(
        doc.contains("@param src - Source. The path ends with **file://** prefix. See"),
        "the parameter after the URL survives: {doc:?}"
    );
    assert!(
        doc.contains("@returns The attribute of the source."),
        "the tags after the URL survive: {doc:?}"
    );
}

/// **.** A `Owner#member(signature)` link is about the member, so
/// the member is the link text; the owner is only where it is declared.
#[test]
fn a_member_link_is_labelled_by_the_member_not_its_owner() {
    const PAGE_TEXT: &str = "\
/** See {@link CommonMethod#onVisibleAreaChange(ratios: number)}. */
declare const owner: CommonMethod;
";
    const DTS: &str = "\
declare class CommonMethod {
  onVisibleAreaChange(ratios: number): void;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let value = markdown_at(&fixture, &fixture.page, PAGE_TEXT, "owner");
    assert!(
        value.contains("[onVisibleAreaChange]("),
        "the member is the link text: {value:?}"
    );
    assert!(
        !value.contains("[CommonMethod]("),
        "the owner is not the link text: {value:?}"
    );
}

/// **.** A parameter has no JSDoc of its own; its documentation is
/// the enclosing callable's `@param` entry, which is what the reference shows.
#[test]
fn a_parameter_is_documented_by_its_callables_param_tag() {
    const PAGE_TEXT: &str = "\
/**
 * Handles one key.
 * @param incoming the key data
 */
function handle(incoming: number): void {
  const copy = incoming;
}
const used = handle(1);
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], "declare const Unused: number;\n");
    let value = hover_value(
        &fixture,
        &fixture.page,
        PAGE_TEXT,
        "incoming",
        2,
        lsp_types::MarkupKind::Markdown,
    );
    let doc = documentation(&value).unwrap_or_else(|| panic!("the parameter document: {value:?}"));
    assert!(
        doc.contains("the key data"),
        "the callable's @param entry is rendered as the parameter's document: {doc:?}"
    );
}

/// **.** A file/prologue comment separated from a declaration's own
/// comment by nothing but whitespace is not declaration documentation; only the
/// nearest tagged block is. The SDK writes module-level tables this way.
#[test]
fn a_prologue_comment_is_not_merged_into_the_declaration_documentation() {
    const PAGE_TEXT: &str = "const prologue = Prologue;\n";
    const DTS: &str = "\
/**
 * # File preamble
 *
 * A module-level table that is not this declaration's documentation.
 */
/**
 * The declaration comment.
 *
 * @since 7
 */
declare const Prologue: PrologueInterface;
interface PrologueInterface {
  (): PrologueAttribute;
}
declare class PrologueAttribute {}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let value = markdown_at(&fixture, &fixture.page, PAGE_TEXT, "Prologue");
    let doc =
        documentation(&value).unwrap_or_else(|| panic!("the declaration document: {value:?}"));
    assert!(
        doc.contains("The declaration comment."),
        "the declaration's own comment is rendered: {doc:?}"
    );
    assert!(
        !doc.contains("# File preamble"),
        "the prologue is not declaration documentation: {doc:?}"
    );
}

/// **Contract.** A callable publishing exactly
/// 15, 16 and 17 overloads renders every one of them: the old renderer stopped
/// after 16 shapes and replaced the rest with `… (more overloads)`.
#[test]
fn every_published_overload_is_rendered_across_the_old_cap() {
    for count in [15usize, 16, 17] {
        let fixture = fixture_over(PAGE, OVERLOAD_PAGE, &[], &overload_dts_text(count));
        let value = markdown_at(&fixture, &fixture.page, OVERLOAD_PAGE, "Overloaded");
        for index in 0..count {
            let label = format!("(option{index:02}: number): string");
            assert!(
                value.contains(&label),
                "the {count}-overload hover names {label:?}: {value:?}"
            );
        }
        assert!(
            !value.contains("more overloads"),
            "a complete overload list carries no omission marker: {value:?}"
        );
    }
}

/// **Contract.** The real
/// `@ohos.app.ability.Want.d.ts:161` `parameters` documentation, reduced to a
/// hermetic fixture whose first point exhausts the old budget. Points 2 and 3,
/// the NOTEs, the 100 KB limit, the data-type sentence and the trailing tag
/// must reach the hover on **every** path: the declaration in its own file, the
/// same shape declared in another project file, and the SDK member the page
/// reads through `want.parameters`.
#[test]
fn the_want_parameters_documentation_reaches_every_hover_path() {
    let dts = want_dts_text();
    let other = want_other_ets_text();
    let fixture = fixture_over(PAGE, WANT_PAGE, &[(OTHER, other.as_str())], &dts);
    let in_file = markdown_at(
        &fixture,
        &path_to_uri(Path::new(DOCS_DTS)),
        &dts,
        "parameters: Record",
    );
    let cross_file = markdown_at(&fixture, &fixture.page, WANT_PAGE, "PROJECT_DOC");
    let member = markdown_at(&fixture, &fixture.page, WANT_PAGE, "parameters");
    for (path, value) in [
        ("in-file", &in_file),
        ("cross-file", &cross_file),
        ("sdk member", &member),
    ] {
        for marker in WANT_TAIL_MARKERS {
            assert!(
                value.contains(marker),
                "the {path} hover keeps {marker:?}: {value:?}"
            );
        }
    }
}

/// **Contract (P0-C item 1, in-file path).** The declaration-bound JSDoc is
/// rendered for a hover on the declaration **inside its own declaring file**,
/// not only for an ambient use site: the description, `@param`, `@returns` and
/// both `@since` values survive, the packaging noise drops, the documentation
/// sits between the closing fence and the location line, and the location line
/// keeps the in-file shape (no ` in <file>` clause).
///
/// This is the reported bug: before the fix the in-file path emitted only
/// `fence -> declared at …` and the same declaration reached from another file
/// was the only answer carrying docs.
#[test]
fn an_in_file_declaration_renders_its_bound_documentation() {
    let value = in_file_markdown("Documented");
    assert_eq!(
        value.matches("Builds the documented widget.").count(),
        1,
        "the repeated versioned description is rendered once: {value:?}"
    );
    for required in [
        "@param value - the widget size.",
        "@returns The attribute of the widget.",
        "@since 7",
        "@since 11",
    ] {
        assert!(
            value.contains(required),
            "the in-file hover keeps {required:?}, got {value:?}"
        );
    }
    for dropped in ["@syscap", "@crossplatform", "@form"] {
        assert!(
            !value.contains(dropped),
            "the noise tag {dropped:?} is dropped, got {value:?}"
        );
    }
    assert!(
        value.contains("```ets\nconst Documented: DocumentedInterface\n```"),
        "the in-file hover still renders the declaration headline: {value:?}"
    );
    let fence = value
        .find("\n```\n\n")
        .expect("the closing fence exists in the hover");
    let docs = value
        .find("Builds the documented widget.")
        .expect("the description is rendered");
    let declared = value
        .find("\n\ndeclared at line")
        .expect("the location line exists");
    assert!(
        fence < docs && docs < declared,
        "the documentation sits between the closing fence and the location line: {value:?}"
    );
    assert!(
        !location_line(&value).contains(" in "),
        "the in-file location line carries no ` in <file>` clause: {value:?}"
    );
}

/// **Contract (the reported bug).** A `declare type` declaration hovered inside
/// its own `.d.ts` — the real `SizeChangeCallback` shape — renders its bound
/// JSDoc and drops every packaging noise tag, with the type-alias headline and
/// no ` in <file>` clause.
#[test]
fn an_in_file_type_alias_renders_its_bound_documentation() {
    let value = in_file_markdown("SizeChangeCallback");
    assert!(
        value.contains("```ets\ntype SizeChangeCallback\n```"),
        "the type-alias headline is rendered: {value:?}"
    );
    assert!(
        value.contains("Defines the callback type used in onSizeChange."),
        "the declaration's description is rendered: {value:?}"
    );
    assert!(
        value.contains("The value of newValue is new size of the component."),
        "every description line is rendered: {value:?}"
    );
    assert!(
        value.contains("@since 12"),
        "the semantic `@since` tag survives: {value:?}"
    );
    for dropped in [
        "@syscap",
        "@stagemodelonly",
        "@crossplatform",
        "@form",
        "@atomicservice",
    ] {
        assert!(
            !value.contains(dropped),
            "the noise tag {dropped:?} is dropped, got {value:?}"
        );
    }
    assert!(
        !location_line(&value).contains(" in "),
        "the in-file location line carries no ` in <file>` clause: {value:?}"
    );
}

/// **Contract (P0-C item 1, in-file path).** The in-file counterpart of
/// [`an_undocumented_declaration_still_renders_its_signature`]: a declaration
/// with no leading JSDoc keeps its exact signature-and-location output — no
/// documentation block is invented and none is truncated.
#[test]
fn an_undocumented_in_file_declaration_still_renders_its_signature() {
    let value = in_file_markdown("Undocumented");
    assert!(
        value.contains("```ets\nconst Undocumented: UndocumentedInterface\n```"),
        "the declaration headline is unchanged: {value:?}"
    );
    assert!(
        value.contains("declared at line"),
        "the location line is unchanged: {value:?}"
    );
    assert!(
        documentation(&value).is_none(),
        "no documentation block is invented: {value:?}"
    );
    assert!(
        !value.contains("documentation truncated"),
        "a documentation-free hover carries no cut marker: {value:?}"
    );
}

/// **Contract (secondary finding).** An annotated type that repeats its value's
/// comment **verbatim** contributes it once: the value path documents both the
/// value declaration and the type it is annotated with, so an identical pair
/// must not print the same block twice.
#[test]
fn an_identical_value_and_type_documentation_renders_once() {
    let value = markdown("Duplicated");
    assert_eq!(
        value.matches("The duplicated widget.").count(),
        1,
        "the identical value/type description is rendered once: {value:?}"
    );
    assert_eq!(
        value.matches("@since 7").count(),
        1,
        "the identical value/type `@since` is rendered once: {value:?}"
    );
}

/// **Contract (P0-A item 4, P0-C item 6).** Every hover above reads the frozen
/// snapshot and never the provider; a repeated query reads again at most zero
/// times.
#[test]
fn documentation_hovers_read_no_provider() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();
    let before = snapshot.provider_reads();
    for name in [
        "Documented",
        "Deprecated",
        "Escaped",
        "Overlong",
        "Undocumented",
    ] {
        let first = hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, name, 0));
        let second = hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, name, 0));
        assert!(
            first.is_some(),
            "hover on {name} answers from the frozen inputs"
        );
        assert_eq!(
            first.map(|hover| format!("{:?}", hover.contents)),
            second.map(|hover| format!("{:?}", hover.contents)),
            "the hover on {name} is deterministic"
        );
    }
    // The in-file path over the frozen SDK declaration reads no provider either:
    // the declaring file is a preloaded input, not a disk read.
    let dts = path_to_uri(Path::new(DOCS_DTS));
    let text = docs_dts_text();
    let first = hover(&snapshot, &dts, position_of(&text, "SizeChangeCallback", 0));
    let second = hover(&snapshot, &dts, position_of(&text, "SizeChangeCallback", 0));
    assert!(
        first.is_some(),
        "the in-file declaration hover answers from the frozen inputs"
    );
    assert_eq!(
        first.map(|hover| format!("{:?}", hover.contents)),
        second.map(|hover| format!("{:?}", hover.contents)),
        "the in-file declaration hover is deterministic"
    );
    assert_eq!(
        snapshot.provider_reads(),
        before,
        "the documentation hovers read no provider"
    );
}

/// **.** An object literal passed to a projected call names the
/// call parameter type's member. The lexical name is irrelevant: the local
/// `duration` below must not win against `AnimateParam.duration`.
#[test]
fn a_call_argument_object_key_hovers_its_contextual_member() {
    const PAGE_TEXT: &str = "\
const duration = 99;
Animate.animateTo({ duration: 300 }, () => {
});
function shadowed(Animate: { animateTo: (value: Object) => void }): void {
  Animate.animateTo({ fallbackDuration: 300 });
}
";
    const DTS: &str = "\
declare const Animate: AnimateHost;
interface AnimateHost {
  animateTo(param: AnimateParam, callback: () => void): void;
}
interface AnimateParam {
  /** Animation duration in milliseconds. */
  duration?: number;
  fallbackDuration?: number;
  onFinish?: () => void;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let provider_reads = snapshot.provider_reads();
    let position = position_of(PAGE_TEXT, "duration", 1);
    let first =
        hover(&snapshot, &fixture.page, position).expect("the contextual object key answers");
    assert_eq!(
        Some(first.clone()),
        hover(&snapshot, &fixture.page, position)
    );
    assert_eq!(snapshot.provider_reads(), provider_reads);
    assert!(
        hover(
            &snapshot,
            &fixture.page,
            position_of(PAGE_TEXT, "fallbackDuration", 0)
        )
        .is_none(),
        "a parameter shadowing the SDK name does not inherit its call signature"
    );
    let value = first.contents;
    let lsp_types::HoverContents::Markup(value) = value else {
        panic!("hover uses markdown contents");
    };
    let value = value.value;
    assert!(
        value.contains("```ets\n(property) AnimateParam.duration?: number | undefined\n```"),
        "the call parameter member wins over the lexical name: {value:?}"
    );
    assert!(
        value.contains("Animation duration in milliseconds."),
        "the member documentation is rendered: {value:?}"
    );
}

/// **.** When several overload parameter types declare the caret's
/// key, the complete object literal selects the overload. Keys shared by both
/// alternatives must not make Hover fail even when a sibling key proves one.
#[test]
fn object_literal_shape_selects_the_call_overload() {
    const PAGE_TEXT: &str = "\
Text('x').alignRules({
  center: { anchor: 'name' },
  left: { anchor: 'other' }
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  alignRules(value: AlignRuleOption): T;
  alignRules(value: LocalizedAlignRuleOptions): T;
}
interface AlignRuleOption {
  /** Legacy horizontal alignment. */
  left?: HorizontalAlignParam;
  /** Legacy vertical alignment. */
  center?: VerticalAlignParam;
}
interface LocalizedAlignRuleOptions {
  /** Localized horizontal alignment. */
  start?: LocalizedHorizontalAlignParam;
  /** Localized vertical alignment. */
  center?: LocalizedVerticalAlignParam;
}
interface HorizontalAlignParam {
  anchor: string;
}
interface VerticalAlignParam {
  anchor: string;
}
interface LocalizedHorizontalAlignParam {
  anchor: string;
}
interface LocalizedVerticalAlignParam {
  anchor: string;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    for name in ["center", "left"] {
        let value = hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, name, 0))
            .unwrap_or_else(|| panic!("{name} resolves through the complete literal"));
        let lsp_types::HoverContents::Markup(value) = value.contents else {
            panic!("hover uses markdown contents");
        };
        assert!(
            value
                .value
                .contains(&format!("(property) AlignRuleOption.{name}?:")),
            "the legacy overload owns {name}: {:?}",
            value.value
        );
        assert!(
            !value.value.contains("LocalizedAlignRuleOptions"),
            "the incompatible overload is removed: {:?}",
            value.value
        );
    }
}

/// **.** Two overloads may declare the caret's nested key with different
/// types. The literal's own structural value proves which overload accounts,
/// and the first applicable declaration owns the key — never an empty answer.
#[test]
fn nested_object_keys_answer_the_first_applicable_overload() {
    const PAGE_TEXT: &str = "\
Text('x').alignRules({
  middle: { anchor: 'container', align: HorizontalAlign.Center },
  center: { anchor: 'back', align: VerticalAlign.Center }
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  alignRules(value: AlignRuleOption): T;
  alignRules(value: LocalizedAlignRuleOptions): T;
}
interface AlignRuleOption {
  /** Legacy horizontal. */
  middle?: HorizontalAlignParam;
  /** Legacy vertical. */
  center?: VerticalAlignParam;
}
interface LocalizedAlignRuleOptions {
  middle?: LocalizedHorizontalAlignParam;
  center?: LocalizedVerticalAlignParam;
}
interface HorizontalAlignParam {
  /** The anchor. */
  anchor: string;
  /** Horizontal alignment. */
  align: HorizontalAlign;
}
interface VerticalAlignParam {
  anchor: string;
  align: VerticalAlign;
}
interface LocalizedHorizontalAlignParam {
  anchor: string;
  align: HorizontalAlign;
}
interface LocalizedVerticalAlignParam {
  anchor: string;
  align: VerticalAlign;
}
declare enum HorizontalAlign { Start, Center, End }
declare enum VerticalAlign { Top, Center, Bottom }
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let cases = [
        (
            "align",
            0,
            "(property) HorizontalAlignParam.align: HorizontalAlign",
        ),
        ("anchor", 1, "(property) VerticalAlignParam.anchor: string"),
    ];
    for (name, occurrence, expected) in cases {
        let hover = hover(
            &snapshot,
            &fixture.page,
            position_of(PAGE_TEXT, name, occurrence),
        )
        .unwrap_or_else(|| panic!("{name} resolves through its nested literal"));
        let lsp_types::HoverContents::Markup(value) = hover.contents else {
            panic!("hover uses markdown contents");
        };
        assert!(
            value.value.contains(expected),
            "the first applicable overload owns {name}: {:?}",
            value.value
        );
        assert!(
            !value.value.contains("Localized"),
            "the localized sibling is not mixed in: {:?}",
            value.value
        );
    }
}

/// **.** A nested literal inside an array element keeps the same
/// structural proof: the array's element type decides the overload.
#[test]
fn nested_array_elements_keep_the_overload_context() {
    const PAGE_TEXT: &str = "\
Text('x').applyRules({
  rules: [{ align: HorizontalAlign.Center }]
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  applyRules(value: AlignRuleOptions): T;
  applyRules(value: LocalizedAlignRuleOptions): T;
}
interface AlignRuleOptions {
  rules: AlignRuleOption[];
}
interface LocalizedAlignRuleOptions {
  rules: LocalizedAlignRuleOption[];
}
interface AlignRuleOption {
  align?: HorizontalAlign;
}
interface LocalizedAlignRuleOption {
  align?: HorizontalAlign;
  start: string;
}
declare enum HorizontalAlign { Start, Center, End }
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let hover = hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "align", 0))
        .expect("the array element's nested key resolves");
    let lsp_types::HoverContents::Markup(value) = hover.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        value
            .value
            .contains("(property) AlignRuleOption.align?: HorizontalAlign"),
        "the legacy overload owns the array element key: {:?}",
        value.value
    );
}

/// **.** A literal shape neither overload accounts for stays unproved: it
/// must not borrow a same-named declaration from one branch.
#[test]
fn an_unaccounted_nested_shape_names_no_overload() {
    const PAGE_TEXT: &str = "\
Text('x').alignRules({
  middle: { anchor: 'container', extra: 1 }
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  alignRules(value: AlignRuleOption): T;
  alignRules(value: LocalizedAlignRuleOptions): T;
}
interface AlignRuleOption {
  middle?: HorizontalAlignParam;
}
interface LocalizedAlignRuleOptions {
  middle?: LocalizedHorizontalAlignParam;
}
interface HorizontalAlignParam {
  anchor: string;
  align: HorizontalAlign;
}
interface LocalizedHorizontalAlignParam {
  anchor: string;
  align: HorizontalAlign;
}
declare enum HorizontalAlign { Start, Center, End }
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let value = hover(
        &snapshot,
        &fixture.page,
        position_of(PAGE_TEXT, "anchor", 0),
    )
    .map(|hover| match hover.contents {
        lsp_types::HoverContents::Markup(value) => value.value,
        lsp_types::HoverContents::Scalar(_) | lsp_types::HoverContents::Array(_) => String::new(),
    });
    assert!(
        value
            .as_deref()
            .is_none_or(|value| !value.contains("HorizontalAlignParam")),
        "an unaccounted shape does not borrow an overload declaration: {value:?}"
    );
}

/// ** Hover residual.** Repeated overloads with the same parameter
/// type retain that one context even when an open value relation cannot prove
/// the object shape.
#[test]
fn identical_contextual_overloads_keep_the_shared_member() {
    const PAGE_TEXT: &str = "\
declare const value: unknown;
Text('x').borderRadius({ topRight: value });
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  borderRadius(value: Length | BorderRadiuses | LocalizedBorderRadiuses): T;
  borderRadius(value: Length | BorderRadiuses | LocalizedBorderRadiuses): T;
}
type Length = string | number | Resource;
interface Resource {
  id: number;
}
interface BorderRadiuses {
  topRight?: Length;
}
interface LocalizedBorderRadiuses {
  topRight?: Length;
}
";
    let value = reviewer_hover_markdown(PAGE_TEXT, DTS, "topRight")
        .expect("the repeated overloads name one context");
    assert!(
        value.contains("topRight?: Length | undefined"),
        "the repeated context keeps the shared member type: {value:?}"
    );
}

/// **.** An overload that accepts the concrete options type owns a
/// key before a later overload whose parameter adds another union alternative.
/// The repeated concrete candidate is one proof, not a disagreement.
#[test]
fn shared_overload_candidate_keeps_the_callback_member() {
    const PAGE_TEXT: &str = "\
const ui: UIContext = getUIContext();
ui.showTextPickerDialog({
  onChange: () => {}
});
";
    const DTS: &str = "\
interface UIContext {
  showTextPickerDialog(options: TextPickerDialogOptions): void;
  showTextPickerDialog(style: TextPickerDialogOptions | TextPickerDialogOptionsExt): void;
}
declare function getUIContext(): UIContext;
interface TextPickerDialogOptions {
  /** The picker callback. */
  onChange?: () => void;
  onCancel?: () => void;
}
interface TextPickerDialogOptionsExt {
  onAccept?: () => void;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let value = hover(
        &snapshot,
        &fixture.page,
        position_of(PAGE_TEXT, "onChange", 0),
    )
    .expect("the concrete overload supplies the callback member");
    let lsp_types::HoverContents::Markup(value) = value.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        value
            .value
            .contains("(property) TextPickerDialogOptions.onChange?: (() => void) | undefined"),
        "the concrete overload owns onChange: {:?}",
        value.value
    );
    assert!(
        value.value.contains("The picker callback."),
        "the member documentation is retained: {:?}",
        value.value
    );
}

/// **.** A literal key with no proved contextual type still names
/// the property the literal itself declares. The value expression supplies its
/// type, and the fallback does not attach an unrelated lexical or ambient
/// symbol with the same spelling.
#[test]
fn uncontextual_quoted_object_literal_keys_keep_their_inferred_property_identity() {
    const PAGE_TEXT: &str = "\
const options: Record<string, Object> = {
  'speed': 1
};
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], &docs_dts_text());
    let snapshot = fixture.host.snapshot();
    {
        let (name, occurrence, expected) = ("speed", 0, "(property) 'speed': number");
        let start = position_of(PAGE_TEXT, name, occurrence);
        let hover = hover_as(
            &snapshot,
            &fixture.page,
            start,
            lsp_types::MarkupKind::Markdown,
        )
        .unwrap_or_else(|| panic!("{name} keeps its literal property identity"));
        let expected_range = lsp_types::Range::new(
            lsp_types::Position {
                line: start.line,
                character: start.character - 1,
            },
            lsp_types::Position {
                line: start.line,
                character: start.character + name.len() as u32 + 1,
            },
        );
        assert_eq!(hover.range, Some(expected_range));
        let lsp_types::HoverContents::Markup(value) = hover.contents else {
            panic!("hover uses markdown contents");
        };
        assert!(
            value.value.contains(expected),
            "the literal property and value type are rendered for {name}: {:?}",
            value.value
        );
    }
}

/// **.** An overload whose parameter type is not modelled can still
/// win overload selection. A sibling with readable members cannot prove the
/// call on its own.
#[test]
fn an_unmodelled_overload_competitor_keeps_the_context_unresolved() {
    const PAGE_TEXT: &str = "\
Text('x').contextShape({
  left: 1
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  contextShape(value: KnownOptions): T;
  contextShape(value): T;
}
interface KnownOptions {
  left?: number;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    assert!(
        hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "left", 0),).is_none(),
        "the bodyless sibling parameter makes the overload set unprovable"
    );
}

/// **.** A key declared by one overload's parameter does not prove
/// that an empty structural competitor was not selected first.
#[test]
fn an_empty_structural_overload_keeps_the_context_unresolved() {
    const PAGE_TEXT: &str = "\
Text('x').contextShape({
  left: 1
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  contextShape(value: BroadOptions): T;
  contextShape(value: KnownOptions): T;
}
interface BroadOptions {
}
interface KnownOptions {
  left?: number;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    assert!(
        hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "left", 0),).is_none(),
        "an empty interface accepts the literal shape, so no overload is proven"
    );
}

/// **.** A complete inline object type without the literal key is a
/// provable excess-property rejection, so it does not block a known candidate.
#[test]
fn an_inline_object_overload_without_the_key_is_rejected() {
    const PAGE_TEXT: &str = "\
Text('x').contextShape({
  left: 1
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  contextShape(value: { id: string; type: string }): T;
  contextShape(value: KnownOptions): T;
}
interface KnownOptions {
  left?: number;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let hover = hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "left", 0))
        .expect("the complete inline object cannot accept the extra key");
    let lsp_types::HoverContents::Markup(value) = hover.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        value
            .value
            .contains("(property) KnownOptions.left?: number"),
        "the remaining overload owns the key: {:?}",
        value.value
    );
}

/// **.** `Object` is the same open-shape case as an empty interface.
#[test]
fn an_object_overload_keeps_the_context_unresolved() {
    const PAGE_TEXT: &str = "\
Text('x').contextShape({
  left: 1
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  contextShape(value: Object): T;
  contextShape(value: KnownOptions): T;
}
interface Object {
  toString(): string;
}
interface KnownOptions {
  left?: number;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    assert!(
        hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "left", 0),).is_none(),
        "Object accepts the literal shape, so no overload is proven"
    );
}

/// **.** Expanding an `Object` alias must retain the intrinsic open
/// shape, including through more than one alias hop.
#[test]
fn an_object_alias_chain_keeps_the_context_unresolved() {
    const PAGE_TEXT: &str = "\
Text('x').contextShape({
  left: 1
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  contextShape(value: AnyObject): T;
  contextShape(value: KnownOptions): T;
}
type AnyObject = ObjectAlias;
type ObjectAlias = Object;
interface Object {
  toString(): string;
}
interface KnownOptions {
  left?: number;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    assert!(
        hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "left", 0),).is_none(),
        "the expanded Object surface accepts the unlisted key, so no overload is proven"
    );
}

/// **.** A quoted member in an inline object denotes the same
/// property key as the unquoted key in the literal.
#[test]
fn a_quoted_inline_member_retains_the_named_context_identity() {
    const PAGE_TEXT: &str = "\
Text('x').contextShape({
  left: 1
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  contextShape(value: { 'left': string }): T;
  contextShape(value: KnownOptions): T;
}
interface KnownOptions {
  left?: number;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let hover = hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "left", 0))
        .expect("the quoted key identifies the only complete overload");
    let lsp_types::HoverContents::Markup(value) = hover.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        value
            .value
            .contains("(property) KnownOptions.left?: number"),
        "the named overload keeps its identity beside the quoted inline member: {:?}",
        value.value
    );
}

/// **.** A complete named target with a missing required member is
/// inapplicable even when it declares the literal's key as optional.
#[test]
fn a_missing_required_member_rejects_the_overload() {
    const PAGE_TEXT: &str = "\
Text('x').contextShape({
  left: 1
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  contextShape(value: NarrowOptions): T;
  contextShape(value: KnownOptions): T;
}
interface NarrowOptions {
  id: string;
  left?: number;
}
interface KnownOptions {
  left?: number;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let hover = hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "left", 0))
        .expect("KnownOptions is the only applicable overload");
    let lsp_types::HoverContents::Markup(value) = hover.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        value
            .value
            .contains("(property) KnownOptions.left?: number"),
        "the required member proves NarrowOptions inapplicable: {:?}",
        value.value
    );
}

/// **.** A string index signature can account for keys that are not
/// enumerated as named members, so it also blocks an earlier member hit.
#[test]
fn an_index_signature_overload_keeps_the_context_unresolved() {
    const PAGE_TEXT: &str = "\
Text('x').contextShape({
  left: 1
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  contextShape(value: IndexedOptions): T;
  contextShape(value: KnownOptions): T;
}
interface IndexedOptions {
  center?: number;
  [key: string]: number;
}
interface KnownOptions {
  left?: number;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    assert!(
        hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "left", 0),).is_none(),
        "the index signature accepts arbitrary keys, so no overload is proven"
    );
}

/// **.** A call in a property value belongs to that value and is not
/// a sibling object key. Both candidates then apply with the same common member
/// shape, and declaration order selects the first one.
#[test]
fn a_property_value_call_does_not_select_an_overload() {
    const PAGE_TEXT: &str = "\
Text('x').contextShape({
  left: compute(),
  center: 1
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  contextShape(value: FirstOptions): T;
  contextShape(value: SecondOptions): T;
}
declare function compute(): number;
interface FirstOptions {
  left?: number;
  center?: number;
}
interface SecondOptions {
  left?: number;
  center?: number;
  compute?: number;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let hover = hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "left", 0))
        .expect("the actual literal shape still proves the common member");
    let lsp_types::HoverContents::Markup(value) = hover.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        value.value.contains("FirstOptions.left?: number"),
        "the first applicable overload remains provable: {:?}",
        value.value
    );
    assert!(
        !value.value.contains("SecondOptions"),
        "the property value's call is not a sibling key: {:?}",
        value.value
    );
}

/// **.** A parameter union commonly carries a structured alternative
/// beside primitives (`Margin | Length | LocalizedMargin`). Receiver-union
/// member access requires every constituent to have the member, but a contextual
/// object key is proved by the structured alternative that declares it.
#[test]
fn a_call_argument_object_key_searches_structured_union_alternatives() {
    const PAGE_TEXT: &str = "\
Text('union').margin({ left: 8 });
Row() {
  Text('nested')
}
.margin({ right: 8 });
Row() {}
.rowStyle()
.margin({ right: 9 });
Row() {}
.rowStyle(8)
.margin({ right: 10 });
Row() {}
.nestedRowStyle({ size: 8 })
.margin({ right: 11 });
@Extend(Row)
function rowStyle(radius?: number) {
  .margin({ left: 6 });
}
@Extend(Row)
function nestedRowStyle(options?: { size: number }) {
  .margin({ left: 7 });
}
@Styles
function commonStyle() {
  .padding({ left: 4, right: 2 });
}
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare const Row: RowInterface;
interface RowInterface {
  (): RowAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class RowAttribute extends CommonMethod<RowAttribute> {
}
declare class CommonMethod<T> {
  margin(value: Margin | Length | LocalizedMargin): T;
  padding(value: Padding | Length | LocalizedPadding): T;
}
declare class CommonAttribute extends CommonMethod<CommonAttribute> {
}
declare type Margin = Padding;
declare type Padding = {
  /** The left margin. */
  left?: Length;
  nested?: Box<Array<number>>;
  /** The right margin. */
  right?: Length;
};
interface Box<T> {
  value: T;
}
interface LocalizedMargin {
  start?: Length;
}
interface LocalizedPadding {
  start?: Length;
  end?: Length;
}
type Length = string | number;
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let text = hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "left", 0))
        .expect("the structured union alternative supplies the key context");
    let lsp_types::HoverContents::Markup(text) = text.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        text.value.contains("(property) left?: Length | undefined"),
        "the anonymous object member keeps the reference headline: {:?}",
        text.value
    );
    assert!(
        text.value.contains("The left margin."),
        "the structured alternative's documentation is retained: {:?}",
        text.value
    );
    let nested = hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "right", 0))
        .expect("a chain after a component body keeps the argument context");
    let lsp_types::HoverContents::Markup(nested) = nested.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        nested
            .value
            .contains("(property) right?: Length | undefined"),
        "the trailing UI body does not hide the attribute call: {:?}",
        nested.value
    );
    for (index, kind) in [
        (1, "zero-argument @Extend call"),
        (2, "positional @Extend call"),
        (3, "nested-argument @Extend call"),
        (4, "@Styles call"),
    ] {
        let implicit = hover(
            &snapshot,
            &fixture.page,
            position_of(PAGE_TEXT, "right", index),
        )
        .unwrap_or_else(|| panic!("{kind} resolves its implicit attribute receiver"));
        let lsp_types::HoverContents::Markup(implicit) = implicit.contents else {
            panic!("hover uses markdown contents");
        };
        assert!(
            implicit
                .value
                .contains("(property) right?: Length | undefined"),
            "{kind} uses the same structured member proof: {:?}",
            implicit.value
        );
    }
}

/// A projected SDK method carries the concrete receiver owner, renders its
/// first overload, summarizes the rest, and keeps the first declaration's docs.
#[test]
fn projected_sdk_method_hover_names_instantiated_owner_and_overloads() {
    const PAGE_TEXT: &str = "Button().margin(8).width('wide').backgroundColor('#fff');\n";
    const DTS: &str = "\
declare const Button: ButtonInterface;
interface ButtonInterface {
  (label?: string): ButtonAttribute;
}
declare class ButtonAttribute extends CommonMethod<ButtonAttribute> {}
declare class CommonMethod<T> {
  /** Numeric margin. */
  margin(value: number): T;
  /** Numeric width. */
  width(value: number): T;
  /** String width. */
  width(value: string): T;
  /** First color. */
  backgroundColor(value: string): T;
  backgroundColor(value: number): T;
  backgroundColor(value: boolean): T;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let hir_before = snapshot.query_stat(arkts_lsp::analysis::query::QueryKind::ArkUiHir);
    for (name, expected, first_doc, later_doc) in [
        (
            "margin",
            "(method) CommonMethod<ButtonAttribute>.margin(value: number): ButtonAttribute",
            "Numeric margin.",
            None,
        ),
        (
            "width",
            "(method) CommonMethod<ButtonAttribute>.width(value: number): ButtonAttribute (+1 overload)",
            "Numeric width.",
            Some("String width."),
        ),
        (
            "backgroundColor",
            "(method) CommonMethod<ButtonAttribute>.backgroundColor(value: string): ButtonAttribute (+2 overloads)",
            "First color.",
            None,
        ),
    ] {
        let hovered = hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, name, 0))
            .unwrap_or_else(|| panic!("{name} hover answers"));
        let lsp_types::HoverContents::Markup(value) = hovered.contents else {
            panic!("hover uses markdown contents");
        };
        assert!(
            value.value.contains(expected),
            "the projected method surface is {expected:?}, got {:?}",
            value.value
        );
        assert!(
            value.value.contains(first_doc),
            "the first overload contributes its documentation: {:?}",
            value.value
        );
        if let Some(later_doc) = later_doc {
            assert!(
                !value.value.contains(later_doc),
                "a later overload contributes no documentation: {:?}",
                value.value
            );
        }
    }
    assert_eq!(
        snapshot.query_stat(arkts_lsp::analysis::query::QueryKind::ArkUiHir),
        hir_before
    );
}

#[test]
fn omitted_attribute_chains_use_the_projected_common_method_owner() {
    const PAGE_TEXT: &str = "\
@Extend(Text)
function textStyle() {
  .width('wide')
}

@Styles
function commonStyle() {
  .width(1)
}
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (label?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {}
declare class CommonAttribute extends CommonMethod<CommonAttribute> {}
declare class CommonMethod<T> {
  /** String width. */
  width(value: string): T;
  /** Numeric width. */
  width(value: number): T;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    for (occurrence, owner) in [(0, "TextAttribute"), (1, "CommonAttribute")] {
        let hovered = hover(
            &snapshot,
            &fixture.page,
            position_of(PAGE_TEXT, "width", occurrence),
        )
        .expect("the omitted attribute receiver resolves its SDK member");
        let lsp_types::HoverContents::Markup(value) = hovered.contents else {
            panic!("hover uses markdown contents");
        };
        assert!(
            value.value.contains(&format!(
                "(method) CommonMethod<{owner}>.width(value: string): {owner} (+1 overload)"
            )),
            "the first overload and receiver owner are projected: {:?}",
            value.value
        );
        assert!(
            value.value.contains("String width."),
            "the first declaration supplies the documentation: {:?}",
            value.value
        );
        assert!(
            !value.value.contains("Numeric width."),
            "a later overload contributes no documentation: {:?}",
            value.value
        );
    }
}

#[test]
fn an_extend_call_does_not_expose_another_component_base() {
    const PAGE_TEXT: &str = "\
@Component
struct Page {
  build() {
    Text('x').relativeOnly().guideLine([]);
  }
}

@Extend(RelativeContainer)
function relativeOnly() {
  .height(10);
}
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute {
  relativeOnly(): TextAttribute;
}
declare const RelativeContainer: RelativeContainerInterface;
interface RelativeContainerInterface {
  (): RelativeContainerAttribute;
}
declare class RelativeContainerAttribute {
  guideLine(value: RelativeContainerGuideLineOption): RelativeContainerAttribute;
}
interface RelativeContainerGuideLineOption {}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    assert!(
        hover(
            &snapshot,
            &fixture.page,
            position_of(PAGE_TEXT, "guideLine", 0)
        )
        .is_none(),
        "a RelativeContainer extension must not make guideLine reachable from Text"
    );
}

#[test]
fn a_local_extend_does_not_shadow_the_matching_sdk_method() {
    const PAGE_TEXT: &str = "\
Text('x').relativeOnly().realOnly();

@Extend(Text)
function relativeOnly() {
  .height(10);
}
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute {
  relativeOnly(): TextShadowAttribute;
}
declare class TextShadowAttribute {
  realOnly(): TextShadowAttribute;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let value = hover(
        &snapshot,
        &fixture.page,
        position_of(PAGE_TEXT, "realOnly", 0),
    )
    .expect("the real SDK method result carries the next member");
    let lsp_types::HoverContents::Markup(value) = value.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        value.value.contains("realOnly(): TextShadowAttribute"),
        "the SDK method, not the local @Extend, supplies the receiver: {:?}",
        value.value
    );
}

/// An anonymous object type keeps method syntax distinct from a
/// function-valued property. Both are callable, but only the former has a
/// method declaration and a concrete callable signature.
#[test]
fn anonymous_object_methods_keep_their_callable_identity() {
    const PAGE_TEXT: &str = "\
Host.run({ execute() {}, value: () => 1 });
";
    const DTS: &str = "\
declare const Host: HostInterface;
interface HostInterface {
  run(value: Options): void;
}
type Options = {
  /** Runs the option. */
  execute(input: string): number;
  /** Supplies the value. */
  value: (input: string) => number;
};
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let method = hover(
        &snapshot,
        &fixture.page,
        position_of(PAGE_TEXT, "execute", 0),
    )
    .expect("the anonymous object method resolves");
    let lsp_types::HoverContents::Markup(method) = method.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        method
            .value
            .contains("(method) execute(input: string): number"),
        "method syntax keeps its kind and signature: {:?}",
        method.value
    );
    assert!(
        method.value.contains("Runs the option."),
        "the method documentation is retained: {:?}",
        method.value
    );

    let property = hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "value", 0))
        .expect("the function-valued property still resolves");
    let lsp_types::HoverContents::Markup(property) = property.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        property
            .value
            .contains("(property) value: (string) => number"),
        "function-valued property syntax remains a property: {:?}",
        property.value
    );
}

/// **.** A written array context already proves the element body
/// before Hover runs. Hover must consume that proof for both identifier and
/// quoted keys, including a nested array, and report the key's own source range
/// with the member's documentation.
#[test]
fn written_array_context_hovers_quoted_and_unquoted_keys() {
    const PAGE_TEXT: &str = "\
class Detail {
  /** The detail description. */
  desc: string = '';
  note: string = '';
}
class Row {
  /** The row category. */
  category: string = '';
  items: Detail[] = [];
  label: string = '';
  notes: Detail[] = [];
}
const quotedRows: Row[] = [{
  \"category\": \"quoted\",
  \"items\": [{ \"desc\": \"nested\" }]
}]
const plainRows: Row[] = [{
  label: 'plain',
  notes: [{ note: 'nested' }]
}];
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], &docs_dts_text());
    let snapshot = fixture.host.snapshot();
    for (name, occurrence, quoted, headline, documentation) in [
        (
            "category",
            2,
            true,
            "(property) Row.category: string",
            "The row category.",
        ),
        (
            "desc",
            1,
            true,
            "(property) Detail.desc: string",
            "The detail description.",
        ),
        ("label", 1, false, "(property) Row.label: string", ""),
        ("note", 1, false, "(property) Detail.note: string", ""),
    ] {
        let hover = hover_as(
            &snapshot,
            &fixture.page,
            position_of(PAGE_TEXT, name, occurrence),
            lsp_types::MarkupKind::Markdown,
        )
        .unwrap_or_else(|| panic!("written context resolves {name}"));
        let start = position_of(PAGE_TEXT, name, occurrence);
        let end = lsp_types::Position {
            line: start.line,
            character: start.character + name.len() as u32,
        };
        let expected_range = if quoted {
            lsp_types::Range::new(
                lsp_types::Position {
                    line: start.line,
                    character: start.character - 1,
                },
                lsp_types::Position {
                    line: end.line,
                    character: end.character + 1,
                },
            )
        } else {
            lsp_types::Range::new(start, end)
        };
        assert_eq!(
            hover.range,
            Some(expected_range),
            "the hover range stays on the key: {name}"
        );
        let lsp_types::HoverContents::Markup(value) = hover.contents else {
            panic!("hover uses markdown contents");
        };
        assert!(
            value.value.contains(headline),
            "the written member identity is rendered for {name}: {:?}",
            value.value
        );
        if !documentation.is_empty() {
            assert!(
                value.value.contains(documentation),
                "the member documentation is rendered for {name}: {:?}",
                value.value
            );
        }
    }
}

/// **.** When a contextual union proves several declarations for
/// the same key, Hover reads the object literal's own value type. It does not
/// pick an arbitrary SDK branch or attach that branch's declaration/docs.
#[test]
fn a_call_argument_object_key_uses_its_value_when_union_branches_disagree() {
    const PAGE_TEXT: &str = "\
Text('conflict').margin({ top: 10, bottom: 5 });
Text('string').margin({ top: '8vp', bottom: '4vp' });
Text('resource').margin({ left: $r('app.integer.padding') });
Text('arithmetic').margin({ left: CommonConstants.PADDING / 3 });
Text('callback').margin({ callback: (e) => {} });
declare const CommonConstants: { PADDING: number };
function shadowed($r: (name: string) => number): void {
  Text('shadow').margin({ left: $r('app.integer.shadowed') });
}
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute {
  margin(value: Margin | Padding): TextAttribute;
}
interface Margin {
  /** Top margin. */
  top?: number;
  /** Bottom margin. */
  bottom?: number;
  left?: number;
  callback?: (e: { isVisible: boolean }) => void;
}
interface Padding {
  /** Top padding. */
  top?: string;
  /** Bottom padding. */
  bottom?: string;
  left?: string;
  callback?: (e: { isVisible: boolean }) => void;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    for (occurrence, name, expected) in [
        (0, "top", "number"),
        (0, "bottom", "number"),
        (1, "top", "string"),
        (1, "bottom", "string"),
        (0, "left", "Resource"),
        (1, "left", "number"),
        (1, "callback", "(e: {\n    isVisible: boolean;\n}) => void"),
    ] {
        let value = hover(
            &snapshot,
            &fixture.page,
            position_of(PAGE_TEXT, name, occurrence),
        )
        .unwrap_or_else(|| panic!("{name} occurrence {occurrence} answers from its source value"));
        let lsp_types::HoverContents::Markup(value) = value.contents else {
            panic!("hover uses markdown contents");
        };
        assert!(
            value
                .value
                .contains(&format!("(property) {name}: {expected}")),
            "the literal value supplies the type: {:?}",
            value.value
        );
        assert!(
            !value.value.contains("Top margin.")
                && !value.value.contains("Top padding.")
                && !value.value.contains("Bottom margin.")
                && !value.value.contains("Bottom padding."),
            "no union branch contributes a guessed declaration or docs: {:?}",
            value.value
        );
    }
    let shadowed = hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "left", 2));
    if let Some(shadowed) = shadowed {
        let lsp_types::HoverContents::Markup(shadowed) = shadowed.contents else {
            panic!("hover uses markdown contents");
        };
        assert!(
            !shadowed.value.contains("left: Resource"),
            "a locally bound $r is not the built-in resource function: {:?}",
            shadowed.value
        );
    }
}

/// ** review.** A semicolon-less field initializer is still one
/// complete value when the next declaration begins with a decorator on the
/// following line. The contextual member, not a same-named lexical symbol,
/// owns its object key.
#[test]
fn semicolonless_written_context_survives_a_following_decorator() {
    const PAGE_TEXT: &str = "\
class Row {
  /** The row category. */
  category: string = '';
}
@Entry
@Component
struct Index {
  rows: Row[] = [{
    category: 'field'
  }]

  @State title: string = '';
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], &docs_dts_text());
    let snapshot = fixture.host.snapshot();
    let start = position_of(PAGE_TEXT, "category", 2);
    let hover = hover_as(
        &snapshot,
        &fixture.page,
        start,
        lsp_types::MarkupKind::Markdown,
    )
    .expect("the written array context survives the semicolon-less boundary");
    assert_eq!(
        hover.range,
        Some(lsp_types::Range::new(
            start,
            lsp_types::Position {
                line: start.line,
                character: start.character + "category".len() as u32,
            }
        )),
        "the hover range stays on the object key"
    );
    let lsp_types::HoverContents::Markup(value) = hover.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        value.value.contains("(property) Row.category: string"),
        "the contextual member wins over the same-named lexical field: {:?}",
        value.value
    );
    assert!(
        value.value.contains("The row category."),
        "the contextual member keeps its documentation: {:?}",
        value.value
    );
}

/// ** review.** A statically computed quoted key is the same object
/// member as a direct key, while a dynamic computed key retains its ordinary
/// expression identity.
#[test]
fn static_computed_written_key_uses_the_contextual_member() {
    const PAGE_TEXT: &str = "\
class Row {
  category: string = '';
}
const field = 'category';
const rows: Row[] = [{
  ['category']: 'static'
}];
const dynamicRows: Row[] = [{
  [field]: 'dynamic'
}];
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], &docs_dts_text());
    let snapshot = fixture.host.snapshot();
    let start = position_of(PAGE_TEXT, "category", 2);
    let hover = hover_as(
        &snapshot,
        &fixture.page,
        start,
        lsp_types::MarkupKind::Markdown,
    )
    .expect("the statically computed keyword is a contextual object key");
    assert_eq!(
        hover.range,
        Some(lsp_types::Range::new(
            lsp_types::Position {
                line: start.line,
                character: start.character - 1,
            },
            lsp_types::Position {
                line: start.line,
                character: start.character + "category".len() as u32 + 1,
            }
        )),
        "the hover range covers the whole quoted key token"
    );
    let lsp_types::HoverContents::Markup(value) = hover.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        value.value.contains("(property) Row.category: string"),
        "the static computed key resolves the contextual member: {:?}",
        value.value
    );

    let dynamic = hover_as(
        &snapshot,
        &fixture.page,
        position_of(PAGE_TEXT, "field", 1),
        lsp_types::MarkupKind::Markdown,
    )
    .expect("the dynamic key expression keeps its lexical hover");
    let lsp_types::HoverContents::Markup(dynamic) = dynamic.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        dynamic.value.contains("const field"),
        "a dynamic computed key is not folded into the contextual member: {:?}",
        dynamic.value
    );
    assert!(
        !dynamic.value.contains("Row.category"),
        "a dynamic computed key keeps its expression identity: {:?}",
        dynamic.value
    );
}

/// ** review.** Nested generic commas in an earlier argument are not
/// outer call separators. Parsing the call's argument nodes must bind the same
/// key in the second and third object literals to each parameter's own member.
#[test]
fn nested_generic_commas_do_not_shift_call_argument_context() {
    const PAGE_TEXT: &str = "\
accept(make<Pair<string, number>>(), { value: 'second' }, { value: 3 });
";
    const DTS: &str = "\
declare function accept(first: Pair<string, number>, second: Second, third: Third): void;
declare function make<T>(): T;
interface Pair<A, B> {
  first?: A;
  second?: B;
}
interface Second {
  /** The second argument's string value. */
  value?: string;
}
interface Third {
  /** The third argument's numeric value. */
  value?: number;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let second = hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "value", 0))
        .expect("the second argument key resolves");
    let third = hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "value", 1))
        .expect("the third argument key resolves");
    let lsp_types::HoverContents::Markup(second) = second.contents else {
        panic!("hover uses markdown contents");
    };
    let lsp_types::HoverContents::Markup(third) = third.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        second
            .value
            .contains("(property) Second.value?: string | undefined"),
        "the nested generic comma does not shift the second argument: {:?}",
        second.value
    );
    assert!(
        second.value.contains("The second argument's string value."),
        "the second argument's documentation is used: {:?}",
        second.value
    );
    assert!(
        third
            .value
            .contains("(property) Third.value?: number | undefined"),
        "the third argument keeps its own identity: {:?}",
        third.value
    );
    assert!(
        third.value.contains("The third argument's numeric value."),
        "the third argument's documentation is used: {:?}",
        third.value
    );
}

/// The same proof recursively follows an object-valued member and an array
/// element. A context that is not complete, or signatures that name different
/// member declarations, stay silent.
#[test]
fn call_argument_context_descends_through_members_and_arrays_without_guessing() {
    const TEXT: &str = "\
BorderHost.border({ color: { top: 1 } });
ListHost.items([{ name: 'first' }]);
AmbiguousHost.take({ shared: 1 });
";
    const DTS: &str = "\
declare const BorderHost: BorderHostInterface;
interface BorderHostInterface {
  border(value: BorderOptions): void;
}
interface BorderOptions {
  color?: EdgeColors;
}
interface EdgeColors {
  top?: string;
}
declare const ListHost: ListHostInterface;
interface ListHostInterface {
  items(value: Item[]): void;
}
interface Item {
  name: string;
}
declare const AmbiguousHost: AmbiguousHostInterface;
interface AmbiguousHostInterface {
  take(value: First): void;
  take(value: Second): void;
}
interface First {
  shared: number;
}
interface Second {
  shared: string;
}
";
    let fixture = fixture_over(PAGE, TEXT, &[], DTS);
    let nested = markdown_at(&fixture, &fixture.page, TEXT, "top");
    assert!(
        nested.contains("(property) EdgeColors.top?: string | undefined"),
        "the nested member context is projected: {nested:?}"
    );
    let array = markdown_at(&fixture, &fixture.page, TEXT, "name");
    assert!(
        array.contains("(property) Item.name: string"),
        "the array element context is projected: {array:?}"
    );
    let snapshot = fixture.host.snapshot();
    let ambiguous = hover(&snapshot, &fixture.page, position_of(TEXT, "shared", 0))
        .expect("the source value answers a contextual union");
    let lsp_types::HoverContents::Markup(ambiguous) = ambiguous.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        ambiguous.value.contains("(property) shared: number"),
        "overloads that name different member declarations use the source value: {:?}",
        ambiguous.value
    );
}

// -------------------------------------------: JSDoc inline links
//
// The documentation renderer consumes the shared inline-link model
// (`analysis/doc_links`), so every test below asserts a *rendered* link, not a
// model value: the label a reader sees, the destination it points at, and the
// tags that must **not** reach a hover. The fixtures cover the four render
// paths the issue names — local, cross-file, SDK member and SDK value — plus
// the boundary, failure and invalidation cases.

/// The project module the cross-file link fixtures import. Its own
/// documentation carries all three link shapes a reader meets: a local one, a
/// `module:symbol` one into a sibling module, and a URL. Lines are counted from
/// 1 in the assertions below (`util` at 6, `LocalHelper` at 11).
const LINKS_UTILS: &str = "\
/**
 * A project utility.
 * {@link LocalHelper} is declared right here and {@link ./Index:shared|the shared value} is a sibling.
 * The outside world is {@link https://example.com/util|the util docs}.
 */
export const util = 1;

/**
 * The helper the utility links to.
 */
export interface LocalHelper {
  value: number;
}
";

const LINKS_UTILS_PATH: &str = "/docs/project/entry/src/main/ets/Utils.ets";

/// The page of [`LINKS_UTILS`]. It declares a **same-named** `LocalHelper`
/// (`shared` at 7, the page's `LocalHelper` at 12, the import's use at 16): a
/// link rendered in the imported declaration must resolve in *that* file, so a
/// renderer that read the hover's own file would point at 12 instead of 11.
const LINKS_PAGE: &str = "\
import { util } from \"./Utils\";

/**
 * The page's own value.
 * {@link LocalHelper} names this file's helper.
 */
export const shared = 1;

/**
 * The page's helper.
 */
export interface LocalHelper {
  page: number;
}

export const used = util;
";

/// The SDK declaration the link hovers read: an ambient value whose own JSDoc
/// carries a local link (1's interface, declared at 9), a URL, an unresolved
/// `module:symbol` target and a refused scheme.
fn links_dts_text() -> String {
    let mut text = String::from("/**\n");
    text.push_str(" * The linked widget.\n");
    text.push_str(" * {@link LinkedWidgetInterface} is its own interface.\n");
    text.push_str(" * The outside world is {@link https://example.com/widget|the widget docs}.\n");
    text.push_str(" * {@link ./@ohos.missing:Nothing} names nothing at all.\n");
    text.push_str(" * {@link javascript:alert(1)} is a scheme the model refuses.\n");
    text.push_str(" */\n");
    text.push_str("declare const LinkedWidget: LinkedWidgetInterface;\n");
    text.push_str("interface LinkedWidgetInterface {\n");
    text.push_str("  (): string;\n");
    text.push_str("}\n");
    text
}

/// The SDK file [`links_dts_text`]'s page reads, extended with the **member**
/// path's documentation so the `sdk_member_value` renderer is covered too.
fn links_member_dts_text() -> String {
    let mut text = String::from("/**\n");
    text.push_str(" * The linked widget.\n");
    text.push_str(" * {@link LinkedWidgetInterface} is its own interface.\n");
    text.push_str(" */\n");
    text.push_str("declare const LinkedWidget: LinkedWidgetInterface;\n");
    text.push_str("interface LinkedWidgetInterface {\n");
    text.push_str("  (): string;\n");
    text.push_str("  /**\n");
    text.push_str("   * The member documentation.\n");
    text.push_str("   * {@link LinkedWidgetInterface} is the interface again.\n");
    text.push_str("   */\n");
    text.push_str("  member(): string;\n");
    text.push_str("}\n");
    text
}

/// The page of the SDK link fixtures: an ambient read (the value path) and a
/// member read (the member path).
const LINKS_SDK_PAGE: &str = "\
const widgetValue: LinkedWidgetInterface = LinkedWidget;
const memberRead = widgetValue.member;
";

/// The SDK documentation whose links exercise every label boundary at once:
/// brackets, parentheses, a backtick and a pipe inside one label, a `linkcode`
/// label that itself contains backticks, and a URL destination with
/// parentheses.
fn links_boundary_dts_text() -> String {
    let mut text = String::from("/**\n");
    text.push_str(" * The boundary labels.\n");
    text.push_str(
        " * {@link LinkedWidgetInterface|[brackets] (parens) `backtick` | pipe 😀 中文}\n",
    );
    text.push_str(" * {@linkcode LinkedWidgetInterface|`code` label}\n");
    text.push_str(" * {@linkplain https://example.com/a(b)c|the (a) link}\n");
    text.push_str(" */\n");
    text.push_str("declare const LinkedWidget: LinkedWidgetInterface;\n");
    text.push_str("interface LinkedWidgetInterface {\n");
    text.push_str("  (): string;\n");
    text.push_str("}\n");
    text
}

/// The SDK documentation whose single tag wraps across two comment lines: the
/// model folds the gutter away, and the renderer must render **one** link from
/// it, not two broken halves.
fn links_wrapped_dts_text() -> String {
    let mut text = String::from("/**\n");
    text.push_str(" * The wrapped label.\n");
    text.push_str(" * {@link LinkedWidgetInterface|the interface\n");
    text.push_str(" * written across two lines} names the interface.\n");
    text.push_str(" */\n");
    text.push_str("declare const LinkedWidget: LinkedWidgetInterface;\n");
    text.push_str("interface LinkedWidgetInterface {\n");
    text.push_str("  (): string;\n");
    text.push_str("}\n");
    text
}

/// The SDK documentation of the long-document regression: a link in the middle
/// of an eighty-line block, whose tail must still reach the hover.
fn links_long_dts_text() -> String {
    let mut text = String::from("/**\n");
    text.push_str(" * The long documented widget.\n");
    for index in 0..40 {
        text.push_str(&format!(
            " * long link documentation filler line {index:02} with enough words to fill a budget.\n"
        ));
    }
    text.push_str(" * {@link LinkedWidgetInterface|the linked interface} sits in the middle.\n");
    for index in 40..80 {
        text.push_str(&format!(
            " * long link documentation filler line {index:02} with enough words to fill a budget.\n"
        ));
    }
    text.push_str(" *\n * @since 12\n */\n");
    text.push_str("declare const LinkedWidget: LinkedWidgetInterface;\n");
    text.push_str("interface LinkedWidgetInterface {\n");
    text.push_str("  (): string;\n");
    text.push_str("}\n");
    text
}

/// The SDK documentation of the duplicate-document case: the value and the type
/// it is annotated with carry the **same** comment verbatim, link included, so
/// the link must render once.
fn links_duplicate_dts_text() -> String {
    let text = " * The duplicated document.\n * {@link LinkedWidgetInterface} is the interface.\n *\n * @since 7\n";
    let mut out = String::from("/**\n");
    out.push_str(text);
    out.push_str(" */\n");
    out.push_str("declare const LinkedWidget: LinkedWidgetInterface;\n");
    out.push_str("/**\n");
    out.push_str(text);
    out.push_str(" */\n");
    out.push_str("interface LinkedWidgetInterface {\n");
    out.push_str("  (): string;\n");
    out.push_str("}\n");
    out
}

/// The SDK declaration file every SDK link fixture replaces.
fn docs_uri() -> String {
    path_to_uri(Path::new(DOCS_DTS))
}

/// The hover on the `occurrence`-th (0-based) whole-word `name` in `text`, in
/// the markup `markup` names.
fn hover_in_markup(
    fixture: &Fixture,
    uri: &str,
    text: &str,
    name: &str,
    occurrence: usize,
    markup: lsp_types::MarkupKind,
) -> lsp_types::Hover {
    let snapshot = fixture.host.snapshot();
    hover_as(&snapshot, uri, position_of(text, name, occurrence), markup)
        .unwrap_or_else(|| panic!("hover on {name} #{occurrence}"))
}

/// The hover **value** of the `occurrence`-th whole-word `name` in `text`.
fn hover_value(
    fixture: &Fixture,
    uri: &str,
    text: &str,
    name: &str,
    occurrence: usize,
    markup: lsp_types::MarkupKind,
) -> String {
    match hover_in_markup(fixture, uri, text, name, occurrence, markup).contents {
        lsp_types::HoverContents::Markup(content) => content.value,
        other => panic!("hover uses markup contents, got {other:?}"),
    }
}

/// **.** A value whose declared type contributes a callable member
/// renders that member's owner, as DevEco does for `Math.abs`.
#[test]
fn a_callable_member_of_an_ambient_value_keeps_its_owner() {
    const TEXT: &str = "const value = Math.abs(-1);\n";
    const DTS: &str = "\
interface Math {
  abs(x: number): number;
}
declare var Math: Math;
";
    let fixture = fixture_over(PAGE, TEXT, &[], DTS);
    let value = hover_value(
        &fixture,
        &fixture.page,
        TEXT,
        "abs",
        0,
        lsp_types::MarkupKind::Markdown,
    );
    assert!(
        value.contains("(method) Math.abs(x: number): number"),
        "the ambient value owns the callable member: {value:?}"
    );
}

/// **.** A local `@Extend` method is a callable declaration. Hover
/// keeps that identity and synthesizes the component attribute return type,
/// matching the reference instead of replacing it with `ArkUI attribute`.
#[test]
fn a_local_extend_hover_renders_its_callable_declaration() {
    const TEXT: &str = "\
@Component
struct Page {
  build() {
    Row() {
      Text('x');
    }
    .listItemStyle();
  }
}

@Extend(Row)
function listItemStyle() {
}
";
    const DTS: &str = "\
declare const Row: RowInterface;
interface RowInterface {
  (): RowAttribute;
}
declare class RowAttribute {}
";
    let fixture = fixture_over(PAGE, TEXT, &[], DTS);
    let value = hover_value(
        &fixture,
        &fixture.page,
        TEXT,
        "listItemStyle",
        0,
        lsp_types::MarkupKind::Markdown,
    );
    assert_eq!(value, "```ets\nfunction listItemStyle(): RowAttribute\n```");
}

/// **.** A merged ambient name has separate value and type sites.
/// A value occurrence describes the value declaration, not the interface that
/// happens to be published first.
#[test]
fn an_ambient_value_prefers_the_value_site_over_its_interface() {
    const TEXT: &str = "const math = Math;\n";
    const DTS: &str = "\
interface Math {
  abs(x: number): number;
}
declare var Math: Math;
";
    let fixture = fixture_over(PAGE, TEXT, &[], DTS);
    let value = hover_value(
        &fixture,
        &fixture.page,
        TEXT,
        "Math",
        0,
        lsp_types::MarkupKind::Markdown,
    );
    assert!(
        value.contains("var Math: Math"),
        "the value occurrence resolves the value declaration: {value:?}"
    );
    assert!(
        !value.contains("interface Math"),
        "the type-only merged site does not replace the value: {value:?}"
    );
}

/// The markup kind of the hover on the `occurrence`-th whole-word `name`.
fn hover_markup_kind(
    fixture: &Fixture,
    uri: &str,
    text: &str,
    name: &str,
    occurrence: usize,
    markup: lsp_types::MarkupKind,
) -> lsp_types::MarkupKind {
    match hover_in_markup(fixture, uri, text, name, occurrence, markup).contents {
        lsp_types::HoverContents::Markup(content) => content.kind,
        other => panic!("hover uses markup contents, got {other:?}"),
    }
}

/// The project fixture shared by the cross-file and local link tests.
fn links_fixture() -> Fixture {
    fixture_over(
        PAGE,
        LINKS_PAGE,
        &[(LINKS_UTILS_PATH, LINKS_UTILS)],
        &links_dts_text(),
    )
}

/// **Contract.** A
/// hover on the page's use of the imported `util` renders the **declaring**
/// file's documentation, and every link in it resolves in that file: the local
/// `LocalHelper` points at 11 (Utils.ets), not at the page's same-named one at
/// 12; the `module:symbol` target points at the sibling page's own declaration;
/// the URL stays clickable; and no raw tag survives.
#[test]
fn a_cross_file_hover_renders_links_in_the_declaring_file() {
    let fixture = links_fixture();
    let utils = path_to_uri(Path::new(LINKS_UTILS_PATH));
    let page = path_to_uri(Path::new(PAGE));
    // The second `util` is the use site (`export const used = util;`), not the
    // import binding: both resolve to the declaring file, and the value
    // assertion below pins which declaration answered.
    let value = hover_value(
        &fixture,
        &fixture.page,
        LINKS_PAGE,
        "util",
        1,
        lsp_types::MarkupKind::Markdown,
    );
    for expected in [
        format!("[LocalHelper]({utils}#L11)"),
        format!("[the shared value]({page}#L7)"),
        "[the util docs](https://example.com/util)".to_string(),
    ] {
        assert!(
            value.contains(&expected),
            "the cross-file hover renders {expected:?}: {value:?}"
        );
    }
    assert!(
        !value.contains("{@link"),
        "no raw inline tag survives: {value:?}"
    );
    assert!(
        !value.contains(&format!("{page}#L12")),
        "the link resolves in the declaring file, not the hover's page: {value:?}"
    );
}

/// **Contract.** A hover on a declaration renders its
/// own documentation with its own links: the page's `{@link LocalHelper}`
/// points at the page's helper, and the raw tag is gone.
#[test]
fn a_local_hover_renders_its_own_links() {
    let fixture = links_fixture();
    let page = path_to_uri(Path::new(PAGE));
    let value = hover_value(
        &fixture,
        &fixture.page,
        LINKS_PAGE,
        "shared",
        0,
        lsp_types::MarkupKind::Markdown,
    );
    assert!(
        value.contains(&format!("[LocalHelper]({page}#L12)")),
        "the local link names the local declaration: {value:?}"
    );
    assert!(
        value.contains("names this file's helper."),
        "the rest of the documentation is rendered around the link: {value:?}"
    );
    assert!(
        !value.contains("{@link"),
        "no raw inline tag survives: {value:?}"
    );
}

/// **Contract.** The SDK declaration's own
/// documentation is rendered with links that point **into the SDK file**: the
/// interface link carries the declaring file's URI and its own line, an
/// unresolved target and a refused `javascript:` scheme stay readable text and
/// become no link at all.
#[test]
fn an_sdk_hover_renders_sdk_links_and_refuses_non_links() {
    let fixture = fixture_over(PAGE, LINKS_SDK_PAGE, &[], &links_dts_text());
    let docs = docs_uri();
    let value = hover_value(
        &fixture,
        &fixture.page,
        LINKS_SDK_PAGE,
        "LinkedWidget",
        0,
        lsp_types::MarkupKind::Markdown,
    );
    assert!(
        value.contains(&format!("[LinkedWidgetInterface]({docs}#L9)")),
        "the SDK link points at the SDK declaration's own line: {value:?}"
    );
    assert!(
        value.contains("[the widget docs](https://example.com/widget)"),
        "an SDK documentation URL stays clickable: {value:?}"
    );
    assert!(
        value.contains("Nothing names nothing at all."),
        "an unresolved target keeps its readable text: {value:?}"
    );
    assert!(
        !value.contains("Nothing]("),
        "an unresolved target is never a link: {value:?}"
    );
    assert!(
        value.contains("javascript:alert(1)"),
        "a refused scheme keeps its text: {value:?}"
    );
    assert!(
        !value.contains("](javascript:"),
        "a refused scheme is never a link: {value:?}"
    );
    assert!(
        !value.contains("{@link"),
        "no raw inline tag survives: {value:?}"
    );
}

/// **Contract.** The member renderer consumes the
/// same model as the value renderer: `widgetValue.member`'s documentation
/// renders its link, with the declaring SDK file as the origin.
#[test]
fn an_sdk_member_hover_renders_its_links() {
    let fixture = fixture_over(PAGE, LINKS_SDK_PAGE, &[], &links_member_dts_text());
    let docs = docs_uri();
    let value = hover_value(
        &fixture,
        &fixture.page,
        LINKS_SDK_PAGE,
        "member",
        0,
        lsp_types::MarkupKind::Markdown,
    );
    assert!(
        value.contains("The member documentation."),
        "the member's own documentation is rendered: {value:?}"
    );
    assert!(
        value.contains(&format!("[LinkedWidgetInterface]({docs}#L6)")),
        "the member's link points at the SDK declaration's own line: {value:?}"
    );
    assert!(
        !value.contains("{@link"),
        "no raw inline tag survives: {value:?}"
    );
}

/// **Contract.** JSDoc's documented
/// `[display text]{@link target}` spelling is one link. The renderer consumes
/// the adjacent Markdown label instead of rendering the tag's target as a
/// second visible fragment.
#[test]
fn an_adjacent_jsdoc_label_is_absorbed_into_the_link() {
    const DTS: &str = "\
/**
 * The linked widget.
 */
declare const LinkedWidget: LinkedWidgetInterface;
interface LinkedWidgetInterface {
  /**
   * See [the member]{@link LinkedWidgetInterface} for the owning interface.
   * The unresolved [attributeModifier]{@link Missing#attributeModifier } stays readable.
   */
  member(): string;
}
";
    let fixture = fixture_over(PAGE, LINKS_SDK_PAGE, &[], DTS);
    let value = hover_value(
        &fixture,
        &fixture.page,
        LINKS_SDK_PAGE,
        "member",
        0,
        lsp_types::MarkupKind::Markdown,
    );
    assert!(
        value.contains("See [the member]("),
        "the author's adjacent label is the link text: {value:?}"
    );
    assert!(
        !value.contains("LinkedWidgetInterface for the owning interface"),
        "the JSDoc target does not leak beside its display text: {value:?}"
    );
    assert_eq!(
        value.matches("the member").count(),
        1,
        "the adjacent display text is rendered once: {value:?}"
    );
    assert!(
        value.contains("The unresolved attributeModifier stays readable."),
        "an unresolved adjacent link keeps only its display text: {value:?}"
    );
    assert!(
        !value.contains("Missing#attributeModifier"),
        "an unresolved target does not leak as prose: {value:?}"
    );
}

/// **Contract.** Versioned `@param` alternatives share one name.
/// The later/current declaration replaces the compatibility range rather than
/// winning only because it appeared first in the comment.
#[test]
fn a_versioned_parameter_uses_the_current_description() {
    const TEXT: &str = "\
/**
 * Sets the font weight.
 *
 * @param { string } value - Old value. [since 7 - 19]
 * @param { ResourceStr } value - Current value. [since 20]
 * @returns { TextAttribute } Current attribute.
 * @since 20
 */
declare const setWeight: SetWeightInterface;
declare class TextAttribute {}
";
    let declaration = TextRange::empty(TextPosition::new(
        TEXT.find("declare const setWeight").unwrap() as u32,
    ));
    let doc = extract_doc(TEXT, declaration).expect("the declaration is documented");
    let value = render_docs_as(&[doc], DocMarkup::Markdown).expect("the documentation renders");
    assert!(
        value.contains("@param value - Current value."),
        "the current parameter description is rendered: {value:?}"
    );
    assert!(
        !value.contains("Old value. [since 7 - 19]"),
        "the superseded parameter description is not rendered: {value:?}"
    );
}

/// **Contract.** A parameter type may contain an object literal,
/// and an obsolete version-only parameter may precede the current named one.
/// The outer type must be balanced and the obsolete placeholder must not leak
/// as a malformed `@param }` entry.
#[test]
fn nested_parameter_types_and_obsolete_version_placeholders_do_not_leak() {
    const TEXT: &str = "\
/**
 * Sets the tab content.
 *
 * @param { string | { icon?: string; text?: string } } value [since 8 - 17]
 * @param { TabBarOptions } options - Current tab options. [since 18]
 * @since 18
 */
declare const tabContent: TabContentInterface;
interface TabContentInterface {
  (options: TabBarOptions): TabContentAttribute;
}
declare class TabBarOptions {}
declare class TabContentAttribute {}
";
    let declaration = TextRange::empty(TextPosition::new(
        TEXT.find("declare const tabContent").unwrap() as u32,
    ));
    let doc = extract_doc(TEXT, declaration).expect("the declaration is documented");
    let value = render_docs_as(&[doc], DocMarkup::Markdown).expect("the documentation renders");
    assert!(
        value.contains("@param options - Current tab options."),
        "the current parameter is rendered: {value:?}"
    );
    for stale in ["@param }", "@param value", "since 8 - 17"] {
        assert!(
            !value.contains(stale),
            "the obsolete placeholder {stale:?} does not leak: {value:?}"
        );
    }
}

/// **Contract.** A documentation source whose
/// declaring file this snapshot cannot name renders its documentation
/// **literally**: no file means no index to resolve a link in, so the reader
/// keeps the author's own text — including the raw tag the pre- hover
/// showed — rather than losing the documentation for want of a path.
#[test]
fn an_unnamed_declaring_file_keeps_its_literal_documentation() {
    const TEXT: &str = "/**\n * The unnamed document.\n * {@link LocalHelper} is linked.\n */\n";
    let fixture = links_fixture();
    let snapshot = fixture.host.snapshot();
    let declaration = TextRange::empty(TextPosition::new(TEXT.len() as u32));
    let doc = extract_doc(TEXT, declaration).expect("the leading block documents the declaration");
    let source = DocSource {
        doc: doc.clone(),
        text: TEXT,
        path: None,
        declaration,
    };
    let rendered = render_docs_linked(&snapshot, &[source], DocMarkup::Markdown)
        .expect("the documentation is rendered, not dropped");
    assert_eq!(
        rendered,
        render_docs_as(std::slice::from_ref(&doc), DocMarkup::Markdown)
            .expect("the literal documentation renders"),
        "an unnamed declaring file renders exactly the literal documentation"
    );
    assert!(
        rendered.contains("The unnamed document."),
        "the documentation survives: {rendered:?}"
    );
    assert!(
        rendered.contains("{@link LocalHelper}"),
        "no path resolves no link, so the author's tag stays as written: {rendered:?}"
    );
}

#[test]
fn plain_documentation_does_not_index_unrelated_links() {
    const TEXT: &str = concat!(
        "/** See {@link target}. */\n",
        "const other = 1;\n",
        "/** Plain documentation. */\n",
        "const target = 2;\n",
    );
    let fixture = fixture_over(PAGE, TEXT, &[], &docs_dts_text());
    let snapshot = fixture.host.snapshot();
    let declaration =
        TextRange::empty(TextPosition::new(TEXT.find("const target").unwrap() as u32));
    let doc = extract_doc(TEXT, declaration).unwrap();
    let source = DocSource {
        doc: doc.clone(),
        text: TEXT,
        path: Some(Path::new(PAGE)),
        declaration,
    };
    let parse = arkts_lsp::analysis::query::QueryKind::Parse;
    let before = snapshot.query_stat(parse);
    assert_eq!(
        render_docs_linked(&snapshot, &[source], DocMarkup::Markdown),
        render_docs_as(&[doc], DocMarkup::Markdown)
    );
    assert_eq!(snapshot.query_stat(parse), before);
}

#[test]
fn linked_documentation_only_resolves_its_own_targets() {
    const TEXT: &str = concat!(
        "/** See {@link ./Other:unrelated}. */\n",
        "const other = 1;\n",
        "const target = 2;\n",
        "/** See {@link target}. */\n",
        "const documented = 3;\n",
    );
    let fixture = fixture_over(
        PAGE,
        TEXT,
        &[(OTHER, "export const unrelated = 4;")],
        &docs_dts_text(),
    );
    let snapshot = fixture.host.snapshot();
    let declaration = TextRange::empty(TextPosition::new(
        TEXT.find("const documented").unwrap() as u32
    ));
    let doc = extract_doc(TEXT, declaration).unwrap();
    let rendered = render_docs_linked(
        &snapshot,
        &[DocSource {
            doc,
            text: TEXT,
            path: Some(Path::new(PAGE)),
            declaration,
        }],
        DocMarkup::Markdown,
    )
    .unwrap();
    assert!(rendered.contains("[target](file:"), "{rendered}");
    assert!(
        !snapshot
            .recorded_dependency_paths()
            .contains(&PathBuf::from(OTHER)),
        "an unrelated block's link target should not be read"
    );
}

#[test]
fn linked_documentation_keeps_the_file_link_prefix_limit() {
    let tags = "{@link target} ".repeat(arkts_lsp::analysis::doc_links::MAX_DOC_LINKS_PER_FILE);
    let text = format!(
        "/** {tags}*/\nconst other = 1;\nconst target = 2;\n/** See {{@link target}}. */\nconst documented = 3;\n"
    );
    let fixture = fixture_over(PAGE, &text, &[], &docs_dts_text());
    let snapshot = fixture.host.snapshot();
    let declaration = TextRange::empty(TextPosition::new(
        text.find("const documented").unwrap() as u32
    ));
    let doc = extract_doc(&text, declaration).unwrap();
    let rendered = render_docs_linked(
        &snapshot,
        &[DocSource {
            doc,
            text: &text,
            path: Some(Path::new(PAGE)),
            declaration,
        }],
        DocMarkup::Markdown,
    )
    .unwrap();
    assert!(rendered.contains("{@link target}"), "{rendered}");
}

/// **Contract.** Brackets, parentheses, a
/// backtick and a pipe inside a label are escaped (or delimited) so the label
/// cannot end its own link; a `linkcode` label is a code span whose delimiter
/// is longer than the label's own backticks; a URL destination with
/// parentheses is percent-encoded; and the Unicode label survives verbatim.
#[test]
fn link_labels_and_destinations_are_escaped() {
    let fixture = fixture_over(PAGE, LINKS_SDK_PAGE, &[], &links_boundary_dts_text());
    let docs = docs_uri();
    let value = hover_value(
        &fixture,
        &fixture.page,
        LINKS_SDK_PAGE,
        "LinkedWidget",
        0,
        lsp_types::MarkupKind::Markdown,
    );
    let target = format!("{docs}#L8");
    assert!(
        value.contains(&format!(
            "[\\[brackets\\] (parens) \\`backtick\\` | pipe 😀 中文]({target})"
        )),
        "the bracket/backtick label is escaped and stays inside the link: {value:?}"
    );
    assert!(
        value.contains(&format!("[`` `code` label ``]({target})")),
        "the linkcode label is a code span with a longer delimiter: {value:?}"
    );
    assert!(
        value.contains("[the (a) link](https://example.com/a%28b%29c)"),
        "the URL destination is percent-encoded: {value:?}"
    );
}

/// **Contract.** A tag whose label wraps to a
/// second comment line renders as **one** link with the gutter folded away —
/// the model's own folding, applied by the renderer.
#[test]
fn a_wrapped_inline_tag_renders_as_one_link() {
    let fixture = fixture_over(PAGE, LINKS_SDK_PAGE, &[], &links_wrapped_dts_text());
    let docs = docs_uri();
    let value = hover_value(
        &fixture,
        &fixture.page,
        LINKS_SDK_PAGE,
        "LinkedWidget",
        0,
        lsp_types::MarkupKind::Markdown,
    );
    assert!(
        value.contains(&format!(
            "[the interface written across two lines]({docs}#L7)"
        )),
        "the wrapped tag folds into one link: {value:?}"
    );
    assert!(
        !value.contains("lines}"),
        "the raw tag's closing brace is gone: {value:?}"
    );
}

/// **Contract.** A link in the middle of a
/// long documentation neither cuts the block nor is cut: the head, the link and
/// the tail all reach the hover, and the trailing tag still closes it.
#[test]
fn a_long_documentation_with_a_link_is_rendered_whole() {
    let fixture = fixture_over(PAGE, LINKS_SDK_PAGE, &[], &links_long_dts_text());
    let docs = docs_uri();
    let value = hover_value(
        &fixture,
        &fixture.page,
        LINKS_SDK_PAGE,
        "LinkedWidget",
        0,
        lsp_types::MarkupKind::Markdown,
    );
    for marker in [
        "The long documented widget.",
        "long link documentation filler line 00",
        &format!("[the linked interface]({docs}#L88)"),
        "long link documentation filler line 79",
        "@since 12",
    ] {
        assert!(
            value.contains(marker),
            "the long documentation keeps {marker:?}: {value:?}"
        );
    }
    assert!(
        !value.contains("documentation truncated"),
        "a complete documentation carries no cut marker: {value:?}"
    );
}

/// **Contract.** The value and the type it is
/// annotated with carry the same comment verbatim — link included — so the link
/// renders **once**: the link rendering preserves whole-document
/// dedup rather than duplicating a token per declaration.
#[test]
fn a_duplicated_documentation_renders_its_link_once() {
    let fixture = fixture_over(PAGE, LINKS_SDK_PAGE, &[], &links_duplicate_dts_text());
    let value = hover_value(
        &fixture,
        &fixture.page,
        LINKS_SDK_PAGE,
        "LinkedWidget",
        0,
        lsp_types::MarkupKind::Markdown,
    );
    assert_eq!(
        value.matches("The duplicated document.").count(),
        1,
        "the identical value/type description is rendered once: {value:?}"
    );
    assert_eq!(
        value.matches("[LinkedWidgetInterface]").count(),
        1,
        "the identical value/type link is rendered once: {value:?}"
    );
}

/// **Contract.** A client that asked for
/// plain text gets the same documentation and the same readable labels with no
/// Markdown at all: no fence, no link syntax, no code spans and no escape
/// backslashes, each of which it would otherwise show literally.
#[test]
fn a_plain_text_client_reads_labels_without_markdown() {
    let fixture = fixture_over(PAGE, LINKS_SDK_PAGE, &[], &links_dts_text());
    assert_eq!(
        hover_markup_kind(
            &fixture,
            &fixture.page,
            LINKS_SDK_PAGE,
            "LinkedWidget",
            0,
            lsp_types::MarkupKind::PlainText,
        ),
        lsp_types::MarkupKind::PlainText,
        "the hover declares the kind it was asked for"
    );
    let plain = hover_value(
        &fixture,
        &fixture.page,
        LINKS_SDK_PAGE,
        "LinkedWidget",
        0,
        lsp_types::MarkupKind::PlainText,
    );
    for expected in [
        "The linked widget.",
        "LinkedWidgetInterface is its own interface.",
        "the widget docs",
        "Nothing names nothing at all.",
    ] {
        assert!(
            plain.contains(expected),
            "the plain-text hover keeps {expected:?}: {plain:?}"
        );
    }
    for forbidden in ["```", "](", "file:///", "\\`", "#L"] {
        assert!(
            !plain.contains(forbidden),
            "the plain-text hover exposes no Markdown control characters ({forbidden:?}): {plain:?}"
        );
    }
    // The Markdown answer for the same symbol is the fenced, linked one: the
    // two forms describe one declaration.
    let markdown = hover_value(
        &fixture,
        &fixture.page,
        LINKS_SDK_PAGE,
        "LinkedWidget",
        0,
        lsp_types::MarkupKind::Markdown,
    );
    assert!(
        markdown.contains("```ets") && markdown.contains("]("),
        "the Markdown answer keeps its fence and its links: {markdown:?}"
    );
    assert_eq!(
        markdown.contains("The linked widget."),
        plain.contains("The linked widget."),
        "both forms describe the same documentation"
    );
}

/// **Contract.** Editing the declaring
/// file leaves no stale link in the hover: the new text renders, the old link
/// does not; closing the overlay answers from the published input again, and
/// neither path reads the provider.
#[test]
fn an_edited_declaration_leaves_no_stale_link() {
    let mut fixture = links_fixture();
    let utils = path_to_uri(Path::new(LINKS_UTILS_PATH));
    let utils_path = Path::new(LINKS_UTILS_PATH);
    let before = hover_value(
        &fixture,
        &fixture.page,
        LINKS_PAGE,
        "util",
        1,
        lsp_types::MarkupKind::Markdown,
    );
    assert!(
        before.contains("[LocalHelper]("),
        "the untouched declaration renders its link: {before:?}"
    );
    let reads = fixture.host.snapshot().provider_reads();
    let edited = LINKS_UTILS.replace("{@link LocalHelper}", "the local helper");
    fixture.host.open(Document::from_path(
        utils.clone(),
        utils_path,
        2,
        edited.as_str(),
    ));
    let after = hover_value(
        &fixture,
        &fixture.page,
        LINKS_PAGE,
        "util",
        1,
        lsp_types::MarkupKind::Markdown,
    );
    assert!(
        after.contains("the local helper is declared right here"),
        "the edited documentation is rendered: {after:?}"
    );
    assert!(
        !after.contains("[LocalHelper](") && !after.contains("{@link"),
        "the edited declaration leaves no stale link and no raw tag: {after:?}"
    );
    fixture.host.close(&utils);
    let reopened = hover_value(
        &fixture,
        &fixture.page,
        LINKS_PAGE,
        "util",
        1,
        lsp_types::MarkupKind::Markdown,
    );
    assert!(
        reopened.contains("[LocalHelper]("),
        "a closed overlay answers from the published input: {reopened:?}"
    );
    assert_eq!(
        fixture.host.snapshot().provider_reads(),
        reads,
        "the link rendering reads no provider"
    );
}

/// **Contract.** A label carrying a fence
/// cannot end the hover's own documentation or open a code block of its own:
/// every author backtick in a label is escaped, so the declaration fence stays
/// the only fence in the answer and the location line still follows the
/// documentation.
#[test]
fn a_link_label_cannot_break_the_signature_fence() {
    let mut dts = String::from("/**\n");
    dts.push_str(" * The escaping widget.\n");
    dts.push_str(" * {@link LinkedWidgetInterface|```ets const x = 1; ```}\n");
    dts.push_str(" */\n");
    dts.push_str("declare const LinkedWidget: LinkedWidgetInterface;\n");
    dts.push_str("interface LinkedWidgetInterface {\n");
    dts.push_str("  (): string;\n");
    dts.push_str("}\n");
    let fixture = fixture_over(PAGE, LINKS_SDK_PAGE, &[], &dts);
    let docs = docs_uri();
    let value = hover_value(
        &fixture,
        &fixture.page,
        LINKS_SDK_PAGE,
        "LinkedWidget",
        0,
        lsp_types::MarkupKind::Markdown,
    );
    assert_eq!(
        value.matches("```").count(),
        2,
        "the answer carries exactly the declaration's own fence pair: {value:?}"
    );
    assert!(
        value.contains(&format!("[\\`\\`\\`ets const x = 1; \\`\\`\\`]({docs}#L6)")),
        "the label's fence is escaped inside the link text: {value:?}"
    );
    assert!(
        value.contains("\n\ndeclared at line"),
        "the documentation still ends before the location line: {value:?}"
    );
}

fn reviewer_hover_markdown(page_text: &str, dts: &str, name: &str) -> Option<String> {
    let fixture = fixture_over(PAGE, page_text, &[], dts);
    let snapshot = fixture.host.snapshot();
    hover(&snapshot, &fixture.page, position_of(page_text, name, 0)).map(|hover| {
        let lsp_types::HoverContents::Markup(value) = hover.contents else {
            panic!("review probe uses markdown contents");
        };
        value.value
    })
}

#[test]
fn reviewer_object_via_interface_heritage_keeps_open_shape() {
    const PAGE_TEXT: &str = "\
Text('x').contextShape({
  left: 1
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  contextShape(value: AnyObject): T;
  contextShape(value: KnownOptions): T;
}
type AnyObject = MiddleObject;
interface MiddleObject extends RootObject {
}
interface RootObject extends Object {
}
interface Object {
  toString(): string;
}
interface KnownOptions {
  left?: number;
}
";
    assert_eq!(
        reviewer_hover_markdown(PAGE_TEXT, DTS, "left"),
        None,
        "an interface inheriting Object remains open"
    );
}

#[test]
fn reviewer_escaped_x_quoted_keys_follow_the_literal_value() {
    const PAGE_TEXT: &str = "\
Text('x').contextShape({
  left: 1,
  marker: true
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  contextShape(value: { '\\x6c\\x65left': number; marker?: boolean }): T;
  contextShape(value: KnownOptions): T;
}
interface KnownOptions {
  marker?: boolean;
}
";
    let value = reviewer_hover_markdown(PAGE_TEXT, DTS, "left")
        .expect("\\x escapes denote the same property key");
    assert!(
        value.contains("left") && !value.contains("KnownOptions"),
        "the inline overload owns the escaped key: {value:?}"
    );
}

#[test]
fn reviewer_numeric_keys_use_ecmascript_string_conversion() {
    for (numeric, canonical) in [
        ("1e21", "1e+21"),
        ("1e-6", "0.000001"),
        ("1e-7", "1e-7"),
        ("1.23e-6", "0.00000123"),
        ("0x10", "16"),
    ] {
        let page_text = format!(
            "\
declare const value: any;
Text('x').contextShape({{
  {numeric}: value,
  marker: true
}});
"
        );
        let dts = format!(
            "\
declare const Text: TextInterface;
interface TextInterface {{
  (content?: string): TextAttribute;
}}
declare class TextAttribute extends CommonMethod<TextAttribute> {{
}}
declare class CommonMethod<T> {{
  contextShape(value: {{ '{canonical}': number; marker?: boolean }}): T;
  contextShape(value: KnownOptions): T;
}}
interface KnownOptions {{
  marker?: boolean;
}}
"
        );
        let value = reviewer_hover_markdown(&page_text, &dts, numeric)
            .unwrap_or_else(|| panic!("{numeric} canonicalizes to {canonical}"));
        assert!(
            value.contains(&format!("{canonical}: number"))
                && !value.contains("KnownOptions")
                && !value.contains("unknown"),
            "{numeric} must use the inline number context for {canonical}: {value:?}"
        );
    }
}

#[test]
fn reviewer_lower_decimal_boundary_uses_inline_context() {
    const PAGE_TEXT: &str = "\
declare const value: any;
Text('x').contextShape({
  1e-6: value,
  marker: true
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  contextShape(value: { '0.000001': number; marker?: boolean }): T;
  contextShape(value: KnownOptions): T;
}
interface KnownOptions {
  marker?: boolean;
}
";
    let value = reviewer_hover_markdown(PAGE_TEXT, DTS, "1e-6")
        .expect("the ECMAScript lower decimal boundary matches its inline member");
    assert!(
        value.contains("0.000001: number") && !value.contains("unknown"),
        "1e-6 must use the inline number context: {value:?}"
    );
}

#[test]
fn reviewer_inline_value_type_is_not_ignored_for_overload_selection() {
    const PAGE_TEXT: &str = "\
Text('x').contextShape({
  left: 1
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  contextShape(value: { left: number }): T;
  contextShape(value: StringOptions): T;
}
interface StringOptions {
  left?: string;
}
";
    let value = reviewer_hover_markdown(PAGE_TEXT, DTS, "left")
        .expect("the source literal property remains answerable");
    assert!(
        !value.contains("StringOptions"),
        "the incompatible inline overload must not make the named overload win: {value:?}"
    );
}

#[test]
fn reviewer_unknown_property_value_does_not_prove_an_overload() {
    const PAGE_TEXT: &str = "\
declare const value: unknown;
Text('x').contextShape({
  left: value
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  contextShape(value: { left: number }): T;
  contextShape(value: { left: string }): T;
}
";
    let value = reviewer_hover_markdown(PAGE_TEXT, DTS, "left")
        .expect("the source property remains the honest fallback");
    assert!(
        value.contains("left: unknown"),
        "unknown must not prove either overload: {value:?}"
    );
}

#[test]
fn reviewer_single_inline_context_preserves_any_and_unknown() {
    for declared in ["any", "unknown"] {
        let dts = format!(
            "\
declare const Text: TextInterface;
interface TextInterface {{
  (content?: string): TextAttribute;
}}
declare class TextAttribute extends CommonMethod<TextAttribute> {{
}}
declare class CommonMethod<T> {{
  contextShape(value: {{ left?: {declared} }}): T;
}}
"
        );
        let value =
            reviewer_hover_markdown("Text('x').contextShape({\n  left: 1\n});\n", &dts, "left")
                .unwrap_or_else(|| panic!("the inline {declared} member is a valid context"));
        assert!(
            value.contains(&format!("left?: {declared}")),
            "the contextual property preserves {declared}: {value:?}"
        );
    }
}

#[test]
fn reviewer_quoted_method_keys_are_contextual_members() {
    const PAGE_TEXT: &str = "\
Text('x').contextShape({
  'left'() { return 1; },
  marker: true
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  contextShape(value: { left?(): number; marker?: boolean }): T;
  contextShape(value: KnownOptions): T;
}
interface KnownOptions {
  marker?: boolean;
}
";
    let value = reviewer_hover_markdown(PAGE_TEXT, DTS, "left")
        .expect("a quoted method key is a static member key");
    assert!(
        value.contains("left") && !value.contains("KnownOptions"),
        "the inline quoted method is a key, not an unenumerable shape: {value:?}"
    );
}

#[test]
fn reviewer_first_applicable_broad_overload_owns_the_key() {
    const PAGE_TEXT: &str = "\
Text('x').contextShape({
  left: 1,
  marker: true,
  extra: 'value'
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  contextShape(value: BroadOptions): T;
  contextShape(value: NarrowOptions): T;
}
interface BroadOptions {
  left?: number;
  marker?: boolean;
  extra?: string;
}
interface NarrowOptions {
  left: number;
  marker: boolean;
  extra: 'value';
}
";
    let value = reviewer_hover_markdown(PAGE_TEXT, DTS, "left")
        .expect("both overloads apply and the first overload is selected");
    assert!(
        value.contains("BroadOptions.left"),
        "the first applicable overload owns the contextual member: {value:?}"
    );
}

#[test]
fn reviewer_identical_overload_member_shapes_select_first_applicable() {
    const PAGE_TEXT: &str = "\
Text('x').contextShape({
  left: 1
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  contextShape(value: BroadOptions): T;
  contextShape(value: NarrowOptions): T;
}
interface BroadOptions {
  left?: number;
}
interface NarrowOptions {
  left?: number;
}
";
    let value = reviewer_hover_markdown(PAGE_TEXT, DTS, "left")
        .expect("identical applicable overloads preserve the first declaration");
    assert!(
        value.contains("BroadOptions.left?: number"),
        "the first applicable overload owns an identically shaped member: {value:?}"
    );
}

#[test]
fn reviewer_closed_inline_intersection_rejects_missing_required_member() {
    const PAGE_TEXT: &str = "\
Text('x').contextShape({
  left: 1
});
";
    const DTS: &str = "\
declare const Text: TextInterface;
interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
}
declare class CommonMethod<T> {
  contextShape(value: { id: string } & { left?: number }): T;
  contextShape(value: KnownOptions): T;
}
interface KnownOptions {
  left?: number;
}
";
    let value = reviewer_hover_markdown(PAGE_TEXT, DTS, "left")
        .expect("the closed intersection is rejected by its missing required member");
    assert!(
        value.contains("KnownOptions.left"),
        "only KnownOptions remains applicable: {value:?}"
    );
}

/// **.** A key inherited by both overload options keeps the one
/// shared declaration even when the literal's empty array cannot be typed, and
/// the union alternative expands to the same inherited member.
#[test]
fn shared_overload_key_survives_an_unmodelled_empty_array_value() {
    const PAGE_TEXT: &str = "\
getUIContext().showTextPickerDialog({
  range: [],
  selected: []
});
";
    const DTS: &str = "\
interface UIContext {
  showTextPickerDialog(options: TextPickerDialogOptions): void;
  showTextPickerDialog(style: TextPickerDialogOptions | TextPickerDialogOptionsExt): void;
}
declare function getUIContext(): UIContext;
interface TextPickerOptions {
  /** Picker range. */
  range: string[];
  selected?: number[];
}
interface TextPickerDialogOptions extends TextPickerOptions {
  onChange?: () => void;
}
interface TextPickerDialogOptionsExt extends TextPickerOptions {
  textStyle?: TextPickerStyle;
}
interface TextPickerStyle {
  font?: Font;
}
interface Font {
  size?: number;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    for (name, expected) in [
        ("range", "(property) TextPickerOptions.range: string[]"),
        (
            "selected",
            "(property) TextPickerOptions.selected?: number[] | undefined",
        ),
    ] {
        let value = hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, name, 0))
            .unwrap_or_else(|| panic!("{name} names the shared inherited member"));
        let lsp_types::HoverContents::Markup(value) = value.contents else {
            panic!("hover uses markdown contents");
        };
        assert!(
            value.value.contains(expected),
            "{name} keeps {expected}: {:?}",
            value.value
        );
    }
}

/// **.** A key only the first overload declares names that overload
/// when the union alternative rejects the key outright.
#[test]
fn the_only_overload_that_accepts_the_key_owns_it() {
    const PAGE_TEXT: &str = "\
getUIContext().showTextPickerDialog({
  range: [],
  onChange: (value: TextPickerResult) => {}
});
";
    const DTS: &str = "\
interface UIContext {
  showTextPickerDialog(options: TextPickerDialogOptions): void;
  showTextPickerDialog(style: TextPickerDialogOptions | TextPickerDialogOptionsExt): void;
}
declare function getUIContext(): UIContext;
interface TextPickerOptions {
  range: string[];
}
interface TextPickerResult {
  value: string;
}
interface TextPickerDialogOptions extends TextPickerOptions {
  /** The picker callback. */
  onChange?: (value: TextPickerResult) => void;
}
interface TextPickerDialogOptionsExt extends TextPickerOptions {
  textStyle?: TextPickerStyle;
}
interface TextPickerStyle {
  font?: Font;
}
interface Font {
  size?: number;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let value = hover(
        &snapshot,
        &fixture.page,
        position_of(PAGE_TEXT, "onChange", 0),
    )
    .expect("the accepting overload owns onChange");
    let lsp_types::HoverContents::Markup(value) = value.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        value
            .value
            .contains(
                "(property) TextPickerDialogOptions.onChange?: ((value: TextPickerResult) => void) | undefined"
            ),
        "the accepting overload owns onChange: {:?}",
        value.value
    );
    assert!(
        value.value.contains("The picker callback."),
        "the member documentation is retained: {:?}",
        value.value
    );
}

/// **.** Two overloads that declare the key with different types
/// stay unresolved when the value cannot prove which one applies.
#[test]
fn competing_overload_key_types_stay_unresolved_for_an_unmodelled_value() {
    const PAGE_TEXT: &str = "\
declare const value: unknown;
take({ label: value });
";
    const DTS: &str = "\
declare function take(options: First): void;
declare function take(options: Second): void;
interface First {
  label?: string;
}
interface Second {
  label?: number;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let value = hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "label", 0))
        .expect("the literal's own member keeps an unqualified answer");
    let lsp_types::HoverContents::Markup(value) = value.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        !value.value.contains("First.") && !value.value.contains("Second."),
        "an unmodelled value cannot select between competing key declarations: {:?}",
        value.value
    );
}

/// **.** When a union alternative repeats the concrete overload as
/// one branch, the concrete overload's key declaration is the only concrete
/// meaning even if the union's other branch spells the key differently.
#[test]
fn a_concrete_overload_key_wins_over_a_differently_spelled_union_branch() {
    const PAGE_TEXT: &str = "\
getUIContext().showTextPickerDialog({
  range: [],
  onChange: (value) => {}
});
";
    const DTS: &str = "\
interface UIContext {
  showTextPickerDialog(options: TextPickerDialogOptions): void;
  showTextPickerDialog(style: TextPickerDialogOptions | TextPickerDialogOptionsExt): void;
}
declare function getUIContext(): UIContext;
interface TextPickerOptions {
  range: string[];
}
interface TextPickerResult {
  value: string;
}
type Callback<T> = (value: T) => void;
interface TextPickerDialogOptions extends TextPickerOptions {
  /** The concrete callback. */
  onChange?: (value: TextPickerResult) => void;
}
interface TextPickerDialogOptionsExt extends TextPickerOptions {
  onChange?: Callback<TextPickerResult>;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let value = hover(
        &snapshot,
        &fixture.page,
        position_of(PAGE_TEXT, "onChange", 0),
    )
    .expect("the concrete overload owns onChange");
    let lsp_types::HoverContents::Markup(value) = value.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        value.value.contains(
            "(property) TextPickerDialogOptions.onChange?: ((value: TextPickerResult) => void) | undefined"
        ),
        "the concrete declaration is rendered: {:?}",
        value.value
    );
    assert!(
        value.value.contains("The concrete callback."),
        "the concrete documentation is retained: {:?}",
        value.value
    );
}

/// **.** A branch of a competing union that declares the key with a
/// different type makes the concrete overload's declaration a guess: the
/// literal's unmodelled value cannot prove which branch applies, so the key
/// stays unresolved instead of borrowing the concrete branch's answer.
#[test]
fn a_differently_typed_union_branch_keeps_the_key_unresolved() {
    const PAGE_TEXT: &str = "\
declare const value: unknown;
getUIContext().showTextPickerDialog({
  onChange: value
});
";
    const DTS: &str = "\
interface UIContext {
  showTextPickerDialog(options: TextPickerDialogOptions): void;
  showTextPickerDialog(style: TextPickerDialogOptions | TextPickerDialogOptionsExt): void;
}
declare function getUIContext(): UIContext;
interface TextPickerDialogOptions {
  onChange?: string;
}
interface TextPickerDialogOptionsExt {
  onChange?: number;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let value = hover(
        &snapshot,
        &fixture.page,
        position_of(PAGE_TEXT, "onChange", 0),
    )
    .expect("the literal's own member keeps an unqualified answer");
    let lsp_types::HoverContents::Markup(value) = value.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        !value.value.contains("TextPickerDialogOptions."),
        "a differently typed union branch cannot select the concrete declaration: {:?}",
        value.value
    );
    assert!(
        !value.value.contains("TextPickerDialogOptionsExt."),
        "the union branch does not become the answer either: {:?}",
        value.value
    );
}

/// **.** A union branch that widens the concrete member still names
/// the same key, so the concrete overload keeps the member.
#[test]
fn a_widening_union_branch_keeps_the_concrete_key_answer() {
    const PAGE_TEXT: &str = "\
@Component
struct Page {
  build() {
    Column({ space: [] }) {
      Text('item')
    }
  }
}
";
    const DTS: &str = "\
declare const Column: ColumnInterface;
interface ColumnInterface {
  (options?: ColumnOptions): ColumnAttribute;
  (options?: ColumnOptions | ColumnOptionsV2): ColumnAttribute;
}
interface ColumnOptions {
  space?: number;
}
interface ColumnOptionsV2 {
  space?: string | number;
}
declare class ColumnAttribute {
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let value = hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "space", 0))
        .expect("the concrete overload keeps the widened key");
    let lsp_types::HoverContents::Markup(value) = value.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        value
            .value
            .contains("(property) ColumnOptions.space?: number | undefined"),
        "the widening branch does not suppress the concrete declaration: {:?}",
        value.value
    );
}

/// **.** The closed-overload path still answers when every overload
/// declares the key identically: with no union to narrow, the first proven
/// declaration is the only meaning.
#[test]
fn a_key_declared_identically_by_every_closed_overload_keeps_the_first_declaration() {
    const PAGE_TEXT: &str = "\
assemble({ label: [] });
";
    const DTS: &str = "\
declare function assemble(options: First): void;
declare function assemble(options: Second): void;
interface First {
  label?: string[];
}
interface Second {
  label?: string[];
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let value = hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "label", 0))
        .expect("the identical key declarations select the first overload");
    let lsp_types::HoverContents::Markup(value) = value.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        value
            .value
            .contains("(property) First.label?: string[] | undefined"),
        "the first identical declaration owns the key: {:?}",
        value.value
    );
}

/// **.** A component overload that proves the key must not be
/// displaced by an open sibling overload: the synthesized options shape is the
/// exception only while no overload's declaration was proven.
#[test]
fn a_proven_component_options_key_survives_an_open_sibling() {
    const PAGE_TEXT: &str = "\
@Component
struct Page {
  build() {
    Column({ space: 5 }) {
      Text('item')
    }
  }
}
";
    const DTS: &str = "\
declare const Column: ColumnInterface;
interface ColumnInterface {
  (options?: ColumnOptions): ColumnAttribute;
  (options?: OpenOptions): ColumnAttribute;
}
interface ColumnOptions {
  space?: string | number;
}
interface OpenOptions {
  [key: string]: string | number;
}
declare class ColumnAttribute {
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let snapshot = fixture.host.snapshot();
    let value = hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "space", 0))
        .expect("the proven component option answers");
    let lsp_types::HoverContents::Markup(value) = value.contents else {
        panic!("hover uses markdown contents");
    };
    assert!(
        value
            .value
            .contains("(property) ColumnOptions.space?: string | number | undefined"),
        "the proven options declaration survives the open sibling: {:?}",
        value.value
    );
}

/// **.** With no value comment, an undocumented signature lets the
/// annotated interface document the callable: the interface is the fallback.
#[test]
fn an_undocumented_callable_value_falls_back_to_the_interface_document() {
    const PAGE_TEXT: &str = "const interfaceDoc = InterfaceDoc;\n";
    const DTS: &str = "\
declare const InterfaceDoc: InterfaceDocInterface;
/** The interface's own document. */
interface InterfaceDocInterface {
  (): InterfaceDocAttribute;
}
declare class InterfaceDocAttribute {
  resize(value: number): InterfaceDocAttribute;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let value = markdown_at(&fixture, &fixture.page, PAGE_TEXT, "InterfaceDoc");
    assert!(
        value.contains("The interface's own document."),
        "the interface document is the fallback for an undocumented callable: {value:?}"
    );
}

/// **.** With no value comment, the first call signature documents
/// the callable; the annotated interface comment must not replace it.
#[test]
fn an_undocumented_callable_value_prefers_the_first_signature_document() {
    const PAGE_TEXT: &str = "const signatureDoc = SignatureDoc;\n";
    const DTS: &str = "\
declare const SignatureDoc: SignatureDocInterface;
/** The interface's own document. */
interface SignatureDocInterface {
  /** The first call signature's document. */
  (): SignatureDocAttribute;
}
declare class SignatureDocAttribute {
  resize(value: number): SignatureDocAttribute;
}
";
    let fixture = fixture_over(PAGE, PAGE_TEXT, &[], DTS);
    let value = markdown_at(&fixture, &fixture.page, PAGE_TEXT, "SignatureDoc");
    assert!(
        value.contains("The first call signature's document."),
        "the first signature document is rendered: {value:?}"
    );
    assert!(
        !value.contains("The interface's own document."),
        "the interface comment does not replace the signature document: {value:?}"
    );
}
