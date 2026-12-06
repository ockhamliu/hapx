//! The ArkUI editor-closure contract, hermetic (see `docs/arkts-lsp-design.md`
//! §5 Public type surface).
//!
//! This file drives the **complete page** from the plan — the one permanent
//! fixture in
//! [`arkts_lsp_test_support::arkui`](arkts_lsp_test_support::arkui) — against a
//! structurally faithful hermetic SDK tree. It is the integration half of the
//! plan: the pages, the chain and the two same-named `Center` members are
//! exactly the ones the in-memory protocol, `arkts-lsp` stdio, `hapx serve lsp
//! --experimental` and real-SDK tests use, so no layer can drift into testing a
//! different page.
//!
//! Every assertion here is **exact**: the definition target is a URI plus a
//! name-token range read back from the declaration text, and hover is a
//! rendered structure whose required clauses (declared value type, call
//! signature, returned attribute type, owner-qualified member, declaring file)
//! are asserted — never `Some`.
//!
//! # Coverage
//!
//! * **component hover** — `Text`/`RelativeContainer` render the declared value
//!   type, the call overloads, the returned attribute type and the declaring
//!   file, plus cleaned documentation;
//! * **the full chain** — `id`, `fontSize`, `fontWeight`, `alignRules`,
//!   `onClick` on the `Text` chain and `height`/`width` on the container each
//!   answer their declared member, with the intermediate chain links also
//!   answerable;
//! * **enum members** — `VerticalAlign.Center` and `HorizontalAlign.Center`
//!   resolve to two distinct declaration ranges and render their owner;
//! * **fail closed** — a local shadow, `obj.fontSize`, an object-literal key,
//!   an unknown member and an incomplete SDK never fall back to a same-named
//!   declaration;
//! * **budget** — no query reads the provider.

use std::sync::Arc;

use arkts_lsp::analysis::ModuleGraph;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::member_candidates::MemberCandidateLimits;
use arkts_lsp::analysis::sdk_surface::SdkSurface;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::definition::definitions;
use arkts_lsp::features::hover::hover;
use arkts_lsp::features::references::{ReferencesGate, cold_gate, references};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::arkui::{
    ARKUI_PAGE, COMMON_DTS, COMMON_DTS_REL, ENUMS_DTS, ENUMS_DTS_REL, TEXT_DTS, TEXT_DTS_REL, arkui,
};
use arkts_lsp_test_support::coords::{offset_of_any, position_at, position_of};
use arkts_lsp_test_support::snapshot::single_module_project;

// ------------------------------------------------------------------ fixture

struct Fixture {
    host: AnalysisHost,
    page: String,
}

/// The preloaded host with the page open, over the shared hermetic fixture.
fn fixture() -> Fixture {
    fixture_page(ARKUI_PAGE)
}

/// [`fixture`] over a caller-supplied page (for the fail-closed shapes), so the
/// declaration tree and the roots stay the same.
fn fixture_page(text: &str) -> Fixture {
    fixture_from(arkui(), text)
}

/// [`fixture_page`] over a caller-built SDK/project tree: the extra files a
/// test needs are part of the same preload, so closed-file scanning is real.
fn fixture_from(fixture: arkts_lsp_test_support::sdk_fixture::SdkFixture, text: &str) -> Fixture {
    let io: Arc<MemLoaderIo> = fixture.mem_io();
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
        "arkui-editor-closure",
    );
    let sdk = Arc::new(SdkModel::load(
        io.as_ref(),
        fixture.sdk_root().to_path_buf(),
    ));
    assert!(
        sdk.declaration_subroot().is_some(),
        "the fixture SDK exposes its declaration subroot"
    );
    let mut host = AnalysisHost::with_loader_io(project, sdk, io);
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the fixture preload reports no failure: {:?}",
        load.report.failures
    );
    let page_path = fixture.project_path(arkts_lsp_test_support::sdk_fixture::PAGE_REL);
    let page = path_to_uri(&page_path);
    host.open(Document::from_path(page.clone(), &page_path, 1, text));
    Fixture { host, page }
}

impl Fixture {
    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }
}

/// The SDK declaration URI for a fixture-relative declaration path.
fn sdk_uri(rel: &str) -> String {
    let fixture = arkui();
    path_to_uri(&fixture.sdk_path(rel))
}

/// The URI + range of the `name` token inside the **first** occurrence of
/// `declaration` in `source`.
///
/// This is how this file states a declaration target: it names the declaration
/// text, not a byte offset, so a fixture edit that moves a declaration moves
/// the expected location with it.
fn name_in(source: &str, declaration: &str, name: &str) -> lsp_types::Range {
    let base = offset_of_any(source, declaration, 0);
    let within = declaration
        .find(name)
        .unwrap_or_else(|| panic!("{name:?} is part of the declaration {declaration:?}"));
    let at = base + within;
    lsp_types::Range {
        start: position_at(source, at),
        end: position_at(source, at + name.len()),
    }
}

/// The URI + range of `name` inside the first `needle` after `anchor` in
/// `source`: how the two same-named `Center` members get distinct ranges.
fn name_after(source: &str, anchor: &str, needle: &str, name: &str) -> lsp_types::Range {
    let base = offset_of_any(source, anchor, 0);
    let at = base
        + source[base..]
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} follows {anchor:?}"));
    let within = source[at..]
        .find(name)
        .unwrap_or_else(|| panic!("{name:?} is part of {needle:?}"));
    lsp_types::Range {
        start: position_at(source, at + within),
        end: position_at(source, at + within + name.len()),
    }
}

fn location(uri: &str, range: lsp_types::Range) -> lsp_types::Location {
    lsp_types::Location {
        uri: uri.parse().expect("valid URI"),
        range,
    }
}

fn markdown(source: &str, needle: &str, occurrence: usize) -> String {
    let fixture = fixture_page(source);
    let snapshot = fixture.snapshot();
    let hover = hover(
        &snapshot,
        &fixture.page,
        position_of(source, needle, occurrence),
    )
    .unwrap_or_else(|| panic!("hover on {needle:?} #{occurrence} answers"));
    match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => panic!("hover is markdown, got {other:?}"),
    }
}

fn definition_of(source: &str, needle: &str, occurrence: usize) -> Vec<lsp_types::Location> {
    let fixture = fixture_page(source);
    let snapshot = fixture.snapshot();
    definitions(
        &snapshot,
        &fixture.page,
        position_of(source, needle, occurrence),
    )
}

/// Every declaration target the full page's chain must answer, as
/// `(page needle, declaration URI, declaration range)`.
fn chain_targets() -> Vec<(&'static str, String, lsp_types::Range)> {
    let common = sdk_uri(COMMON_DTS_REL);
    let text = sdk_uri(TEXT_DTS_REL);
    vec![
        (
            "id",
            common.clone(),
            name_in(COMMON_DTS, "id(value: string): T;", "id"),
        ),
        (
            "fontSize",
            text.clone(),
            name_in(
                TEXT_DTS,
                "fontSize(value: number | string | Resource): TextAttribute;",
                "fontSize",
            ),
        ),
        (
            "fontWeight",
            text.clone(),
            name_in(
                TEXT_DTS,
                "fontWeight(value: number | FontWeight | ResourceStr): TextAttribute;",
                "fontWeight",
            ),
        ),
        (
            "alignRules",
            common.clone(),
            name_in(
                COMMON_DTS,
                "alignRules(value: AlignRuleOption): T;",
                "alignRules",
            ),
        ),
        (
            "onClick",
            common.clone(),
            name_in(
                COMMON_DTS,
                "onClick(event: (event: ClickEvent) => void): T;",
                "onClick",
            ),
        ),
        (
            "height",
            common.clone(),
            name_in(COMMON_DTS, "height(value: Length): T;", "height"),
        ),
        (
            "width",
            common.clone(),
            name_in(COMMON_DTS, "width(value: Length): T;", "width"),
        ),
    ]
}

// ------------------------------------------------------------ component hover

/// **Contract (P0-C).** A bare ambient component's hover is not `const Text`:
/// it carries the declared value type, the call overloads, the returned
/// attribute type and the declaring file, so a reader learns the whole shape
/// from the hover alone.
#[test]
fn the_text_component_hover_carries_its_declared_call_shape() {
    let value = markdown(ARKUI_PAGE, "Text", 0);
    for required in [
        "TextInterface",
        "(content?: string | Resource, value?: TextOptions): TextAttribute",
        "TextAttribute",
        "text.d.ts",
    ] {
        assert!(
            value.contains(required),
            "the `Text` hover must contain {required:?}, got {value:?}"
        );
    }
    // The `const`-only form the defect produced is gone: the headline names the
    // declared type, not just the binder's kind and name.
    assert!(
        !value
            .trim_start_matches("```ets\n")
            .starts_with("const Text\n"),
        "the `Text` hover must not be the bare `const Text` headline, got {value:?}"
    );
}

/// **Contract (P0-C).** The container's hover is the same shape: declared value
/// type, call overloads, returned attribute type and declaring file.
#[test]
fn the_relative_container_hover_carries_its_declared_call_shape() {
    let value = markdown(ARKUI_PAGE, "RelativeContainer", 0);
    for required in [
        "RelativeContainerInterface",
        "(): RelativeContainerAttribute",
        "RelativeContainerAttribute",
        "relative_container.d.ts",
    ] {
        assert!(
            value.contains(required),
            "the `RelativeContainer` hover must contain {required:?}, got {value:?}"
        );
    }
}

/// **Contract (P0-C).** The official hover documents a callable value with the
/// value declaration and its first call signature, with repeated versioned
/// blocks deduplicated and the `@syscap` noise dropped.
#[test]
fn component_hover_carries_cleaned_documentation() {
    let value = markdown(ARKUI_PAGE, "Text", 0);
    assert!(
        value.contains("component value the page calls."),
        "the value declaration's description is rendered, got {value:?}"
    );
    assert!(
        value.contains("Called when writing text."),
        "the first call signature's description is rendered, got {value:?}"
    );
    let occurrences = value.matches("Called when writing text.").count();
    assert_eq!(
        occurrences, 1,
        "the repeated versioned JSDoc blocks are deduplicated, got {value:?}"
    );
    assert!(
        !value.contains("@syscap"),
        "the noise tag is filtered, got {value:?}"
    );
    assert!(
        !value.contains("Provides an interface for writing texts."),
        "the annotated interface's own comment does not replace the signature, got {value:?}"
    );
}

// ----------------------------------------------------------- attribute chain

/// **Contract (P0-B).** Every attribute of the complete page's chain navigates
/// to its real declaration: the `Text` chain's `id`/`fontSize`/`fontWeight`/
/// `alignRules`/`onClick` and the container's `height`/`width`. The members
/// `id`/`height`/`width`/`alignRules`/`onClick` come from the **cross-file
/// generic `CommonMethod<T>`** and the `T` must be substituted so the target is
/// the member declaration itself.
#[test]
fn every_page_attribute_navigates_to_its_declared_member() {
    for (needle, uri, range) in chain_targets() {
        let answers = definition_of(ARKUI_PAGE, needle, 0);
        assert_eq!(
            answers.first(),
            Some(&location(&uri, range)),
            "`{needle}` must navigate to its declared member, got {answers:?}"
        );
    }
}

/// **Contract (P0-B).** The chain is resolved segment by segment, so an
/// intermediate link answers too — not only the final attribute.
#[test]
fn an_intermediate_chain_link_navigates() {
    // `Text(...).id` — the first link after the component call.
    let common = sdk_uri(COMMON_DTS_REL);
    let answers = definition_of(ARKUI_PAGE, "id", 0);
    assert_eq!(
        answers.first(),
        Some(&location(
            &common,
            name_in(COMMON_DTS, "id(value: string): T;", "id")
        )),
        "the first chain link navigates, got {answers:?}"
    );
    // `...fontSize` — a link reached only through the two links before it.
    let text = sdk_uri(TEXT_DTS_REL);
    let answers = definition_of(ARKUI_PAGE, "fontSize", 0);
    assert_eq!(
        answers.first(),
        Some(&location(
            &text,
            name_in(
                TEXT_DTS,
                "fontSize(value: number | string | Resource): TextAttribute;",
                "fontSize"
            )
        )),
        "a deep chain link navigates, got {answers:?}"
    );
}

/// **Contract (P0-B/P0-C).** A member hover shows the owner-qualified member
/// and its declared signature, so `fontSize` is not an unqualified `fontSize`.
#[test]
fn an_attribute_hover_names_its_owner_and_signature() {
    let value = markdown(ARKUI_PAGE, "fontSize", 0);
    for required in ["TextAttribute", "fontSize", "text.d.ts"] {
        assert!(
            value.contains(required),
            "the `fontSize` hover must contain {required:?}, got {value:?}"
        );
    }
}

/// **Contract (P0-B).** The container's inherited members (`height`/`width`
/// come from `CommonMethod<RelativeContainerAttribute>`) resolve with the
/// container's own attribute type substituted, not the base's bare `T`.
#[test]
fn an_inherited_container_attribute_hover_names_the_container_attribute() {
    let value = markdown(ARKUI_PAGE, "height", 0);
    assert!(
        value.contains("RelativeContainerAttribute"),
        "the inherited `height` hover names the substituted owner, got {value:?}"
    );
}

/// A local `@Extend` call is transparent between the component result and the
/// SDK attributes that follow it. This is the real-world
/// `TextInput(...).textBgColorStyle().layoutWeight(...)` shape.
#[test]
fn a_decorated_extension_call_preserves_the_attribute_chain() {
    const PAGE: &str = "\
@Component
struct Extended {
  build() {
    Text('x')
      .emphasized(8)
      .fontSize(20);
  }
}

@Extend(Text)
function emphasized(weight: number) {
  .fontWeight(weight);
}
";
    let text = sdk_uri(TEXT_DTS_REL);
    let font_size = name_in(
        TEXT_DTS,
        "fontSize(value: number | string | Resource): TextAttribute;",
        "fontSize",
    );
    assert_eq!(
        definition_of(PAGE, "fontSize", 0).first(),
        Some(&location(&text, font_size)),
        "the SDK attribute after @Extend keeps the TextAttribute receiver"
    );
    let value = markdown(PAGE, "fontSize", 0);
    assert!(
        value.contains("TextAttribute"),
        "the owner remains the component attribute: {value:?}"
    );
    let font_weight = name_in(
        TEXT_DTS,
        "fontWeight(value: number | FontWeight | ResourceStr): TextAttribute;",
        "fontWeight",
    );
    assert_eq!(
        definition_of(PAGE, "fontWeight", 0).first(),
        Some(&location(&text, font_weight)),
        "the omitted receiver inside @Extend resolves its declared component base"
    );
}

/// Repeated requests for one ubiquitous SDK attribute share the exact
/// declaration identity's complete answer. The second request may start from
/// either another use or the declaration itself, and the cached answer remains
/// item-for-item equal to the index-off full-table oracle.
#[test]
fn repeated_arkui_attribute_references_reuse_the_exact_set() {
    let mut actual = fixture();
    let snapshot = actual.snapshot();
    let use_position = position_of(ARKUI_PAGE, "width", 0);
    let first = references(&snapshot, &actual.page, use_position, true);
    let after_first = snapshot.member_candidate_stats();
    assert_eq!(after_first.member_reference_cache_misses, 1);
    assert_eq!(after_first.member_reference_cache_inserts, 1);
    assert_eq!(after_first.member_reference_cache_hits, 0);
    assert!(
        after_first.query_text_bytes > 0,
        "the miss performs the complete receiver proof"
    );

    let page_path = arkui().project_path(arkts_lsp_test_support::sdk_fixture::PAGE_REL);
    actual.host.open(Document::from_path(
        actual.page.clone(),
        &page_path,
        2,
        ARKUI_PAGE,
    ));
    let moved = actual.snapshot();
    assert_eq!(
        cold_gate(&moved, &actual.page, use_position),
        ReferencesGate::ExactCache,
        "a same-content buffer republish is not a semantic overlay change"
    );
    assert_eq!(
        references(&moved, &actual.page, use_position, true),
        first,
        "the semantic cache survives a same-content overlay and global revision move"
    );
    let after_move = moved.member_candidate_stats();
    assert_eq!(after_move.member_reference_cache_hits, 2);
    assert_eq!(after_move.member_reference_cache_revision_reuses, 2);

    let common = sdk_uri(COMMON_DTS_REL);
    let declaration_position = position_at(
        COMMON_DTS,
        offset_of_any(COMMON_DTS, "width(value: Length): T;", 0)
            + "width(value: Length): T;".find("width").unwrap(),
    );
    let second = references(&snapshot, &common, declaration_position, true);
    let after_second = snapshot.member_candidate_stats();
    assert_eq!(second, first, "the cached reference set is exact");
    assert_eq!(after_second.member_reference_cache_hits, 3);
    assert_eq!(after_second.member_reference_cache_misses, 1);
    assert_eq!(
        after_second.query_text_bytes, after_first.query_text_bytes,
        "a cache hit does not repeat the project-wide receiver proof"
    );

    let without_declarations = references(&snapshot, &actual.page, use_position, false);
    let oracle_fixture = fixture();
    let oracle_snapshot = oracle_fixture
        .snapshot()
        .with_member_candidate_limits(MemberCandidateLimits::new(0));
    let exact_with_declarations =
        references(&oracle_snapshot, &oracle_fixture.page, use_position, true);
    assert_eq!(
        first, exact_with_declarations,
        "the complete cached set equals the index-off oracle item for item"
    );
    let exact_without_declarations =
        references(&oracle_snapshot, &oracle_fixture.page, use_position, false);
    assert_eq!(
        without_declarations, exact_without_declarations,
        "the cached set filters declarations exactly when the request asks"
    );

    let edited = ARKUI_PAGE.replacen(".width('100%')", ".width('100%')\n    .width('90%')", 1);
    let page_path = arkui().project_path(arkts_lsp_test_support::sdk_fixture::PAGE_REL);
    actual.host.open(Document::from_path(
        actual.page.clone(),
        &page_path,
        2,
        &edited,
    ));
    let edited_snapshot = actual.snapshot();
    let edited_result = references(
        &edited_snapshot,
        &actual.page,
        position_of(&edited, "width", 1),
        true,
    );
    let edited_oracle_fixture = fixture_page(&edited);
    let edited_oracle = edited_oracle_fixture
        .snapshot()
        .with_member_candidate_limits(MemberCandidateLimits::new(0));
    assert_eq!(
        edited_result,
        references(
            &edited_oracle,
            &edited_oracle_fixture.page,
            position_of(&edited, "width", 1),
            true,
        ),
        "a changed view cannot reuse the previous full reference set"
    );
    let after_edit = edited_snapshot.member_candidate_stats();
    assert_eq!(after_edit.member_reference_cache_hits, 4);
    assert_eq!(after_edit.member_reference_cache_misses, 2);
    assert_eq!(after_edit.member_reference_cache_inserts, 2);
}

// --------------------------------------------------------------- enum members

/// **Contract (P0-C).** The two same-named `Center` members are different
/// declarations and hover shows the owner, so a reader can tell
/// `VerticalAlign.Center` from `HorizontalAlign.Center`.
#[test]
fn the_two_center_members_are_distinct_declarations() {
    let enums = sdk_uri(ENUMS_DTS_REL);
    let vertical = name_after(ENUMS_DTS, "declare enum VerticalAlign", "Center,", "Center");
    let horizontal = name_after(
        ENUMS_DTS,
        "declare enum HorizontalAlign",
        "Center,",
        "Center",
    );
    assert_ne!(vertical, horizontal, "the two members have distinct spans");

    let answers = definition_of(ARKUI_PAGE, "Center", 0);
    assert_eq!(
        answers.first(),
        Some(&location(&enums, vertical)),
        "`VerticalAlign.Center` navigates to its own member, got {answers:?}"
    );
    let answers = definition_of(ARKUI_PAGE, "Center", 1);
    assert_eq!(
        answers.first(),
        Some(&location(&enums, horizontal)),
        "`HorizontalAlign.Center` navigates to its own member, got {answers:?}"
    );
}

/// **Contract (P0-C).** An enum member hover is owner-qualified.
#[test]
fn an_enum_member_hover_names_its_owner() {
    let value = markdown(ARKUI_PAGE, "Center", 0);
    assert!(
        value.contains("VerticalAlign.Center"),
        "the enum member hover is owner-qualified, got {value:?}"
    );
    let value = markdown(ARKUI_PAGE, "Center", 1);
    assert!(
        value.contains("HorizontalAlign.Center"),
        "the other enum member hover is owner-qualified, got {value:?}"
    );
}

// ------------------------------------------------------ fail-closed rearguard

/// The fail-closed page: a local shadow of `Text`, a property read of a
/// same-named member, an object-literal key, and an unknown member on a real
/// component chain.
const GUARD_PAGE: &str = "\
@Component
struct Guard {
  build() {
    const Text = { fontSize: 1 };
    const obj = { fontSize: 2 };
    const a = obj.fontSize;
    const b = Text.fontSize;
  }
}
";

/// **Contract (P0-B).** A local declaration shadows the ambient component and a
/// property read never falls back to a same-named SDK member.
#[test]
fn a_local_shadow_and_a_property_read_do_not_reach_the_sdk() {
    let text_uri = sdk_uri(TEXT_DTS_REL);
    let font_size = name_in(
        TEXT_DTS,
        "fontSize(value: number | string | Resource): TextAttribute;",
        "fontSize",
    );
    for (needle, occurrence) in [("fontSize", 0), ("fontSize", 1), ("Text", 0)] {
        let answers = definition_of(GUARD_PAGE, needle, occurrence);
        assert!(
            answers
                .iter()
                .all(|answer| answer.uri != text_uri.parse::<lsp_types::Uri>().unwrap()),
            "`{needle}` #{occurrence} must not reach the SDK attribute, got {answers:?}"
        );
        assert_ne!(
            answers.first(),
            Some(&location(&text_uri, font_size)),
            "`{needle}` #{occurrence} must not be the SDK attribute declaration"
        );
    }
}

/// **Contract (P0-B).** An attribute the attribute class does not declare
/// answers nothing — never a same-named member of another type.
#[test]
fn an_unknown_chain_member_answers_nothing() {
    let page = "\
@Component
struct Unknown {
  build() {
    Text('x').id('a').noSuchAttribute(1);
  }
}
";
    let answers = definition_of(page, "noSuchAttribute", 0);
    assert!(
        answers.is_empty(),
        "an undeclared chain member answers nothing, got {answers:?}"
    );
}

/// **Contract (P0-B).** With no published SDK there is no ambient surface, and
/// the chain never invents a declaration.
#[test]
fn an_incomplete_sdk_chain_fails_closed() {
    let fixture = arkui();
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(
        fixture.project_path(arkts_lsp_test_support::sdk_fixture::PAGE_REL),
        ARKUI_PAGE,
    );
    let source_root = fixture.project_path("entry/src/main/ets");
    let project = single_module_project(
        fixture.project_root(),
        &source_root,
        &[],
        SdkVersions::default(),
        "arkui-editor-closure-incomplete",
    );
    let mut host = AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), io);
    host.preload_project();
    let page_path = fixture.project_path(arkts_lsp_test_support::sdk_fixture::PAGE_REL);
    let page = path_to_uri(&page_path);
    host.open(Document::from_path(page.clone(), &page_path, 1, ARKUI_PAGE));
    let snapshot = host.snapshot();
    for (needle, occurrence) in [("fontSize", 0), ("Center", 0), ("height", 0)] {
        let answers = definitions(
            &snapshot,
            &page,
            position_of(ARKUI_PAGE, needle, occurrence),
        );
        assert!(
            answers.is_empty(),
            "with no SDK, `{needle}` #{occurrence} answers nothing, got {answers:?}"
        );
    }
}

// ------------------------------------------------------------------- budget

/// **Contract (P0-A item 4).** The whole page's queries read no provider once
/// the page and its declarations are published, and a repeated query reads
/// again at most zero times.
#[test]
fn the_page_queries_do_not_read_the_provider() {
    let fixture = fixture();
    let snapshot = fixture.snapshot();
    let before = snapshot.provider_reads();
    for (needle, occurrence) in [
        ("Text", 0),
        ("RelativeContainer", 0),
        ("id", 0),
        ("fontSize", 0),
        ("fontWeight", 0),
        ("alignRules", 0),
        ("onClick", 0),
        ("height", 0),
        ("width", 0),
        ("Center", 0),
        ("Center", 1),
        ("VerticalAlign", 0),
        ("HorizontalAlign", 0),
    ] {
        let _ = definitions(
            &snapshot,
            &fixture.page,
            position_of(ARKUI_PAGE, needle, occurrence),
        );
        let _ = hover(
            &snapshot,
            &fixture.page,
            position_of(ARKUI_PAGE, needle, occurrence),
        );
    }
    assert_eq!(
        snapshot.provider_reads(),
        before,
        "the page queries read no provider"
    );
}

/// **Contract (P0-A).** The shared surface resolves the chain without a second
/// reading path: the call result of `Text` carries the component's declared
/// members (including the ones inherited from `CommonMethod<T>` through
/// `TextAttribute`), and every one of them names the declaration the feature's
/// `definition` answers.
#[test]
fn the_surface_and_definition_agree_on_the_chain_members() {
    let fixture = fixture();
    let snapshot = fixture.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let main = graph
        .load_uri(&fixture.page)
        .expect("the page is a published module");
    let call_result = surface
        .call_result_members(&main, "Text")
        .unwrap_or_else(|| panic!("the surface resolves the call result"));
    for (needle, uri, range) in chain_targets() {
        let member = call_result
            .member(needle)
            .unwrap_or_else(|| panic!("the call result carries the declared `{needle}`"));
        assert_eq!(
            path_to_uri(&member.declaration.module.path),
            uri,
            "the surface's `{needle}` and `definition` name the same file"
        );
        assert!(
            member.declaration.headline.contains(needle),
            "the surface renders the declared `{needle}` signature, got {:?}",
            member.declaration.headline
        );
        // And the feature's `definition` really answers that same declaration,
        // so the two readers cannot drift.
        let answers = definition_of(ARKUI_PAGE, needle, 0);
        assert_eq!(
            answers.first(),
            Some(&location(&uri, range)),
            "`definition` on `{needle}` agrees with the surface, got {answers:?}"
        );
    }
}

#[test]
fn mutating_an_owned_projection_does_not_change_later_member_answers() {
    let fixture = fixture();
    let snapshot = fixture.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let main = graph.load_uri(&fixture.page).expect("page");
    let tokens = arkts_lsp::syntax::lex(ARKUI_PAGE).tokens;
    let member_start = offset_of_any(ARKUI_PAGE, "fontSize", 0);
    let member_index = tokens
        .iter()
        .position(|token| u32::from(token.range.start()) as usize == member_start)
        .expect("fontSize token");
    let receiver_end = member_index.checked_sub(2).expect("receiver and dot");
    let mut owned = surface
        .project_expression(&main, ARKUI_PAGE, &tokens, receiver_end)
        .expect("projected receiver");
    let expected = owned
        .members
        .member("fontSize")
        .expect("fontSize")
        .declaration
        .clone();
    owned.members.members.clear();
    let member = surface
        .member_of_expression(&main, ARKUI_PAGE, &tokens, receiver_end, "fontSize")
        .expect("later member survives public value mutation");
    assert_eq!(member.declaration.module.path, expected.module.path);
    assert_eq!(member.declaration.name_range, expected.name_range);
    let again = surface
        .project_expression(&main, ARKUI_PAGE, &tokens, receiver_end)
        .expect("second owned projection");
    assert!(again.members.member("fontSize").is_some());
}

/// An attribute written with an **omitted receiver** in a closed file is the
/// same SDK member: `@Styles` bodies are attribute chains with no expression
/// before their first dot, and `references` enumerates every file of the table,
/// not only the open document.
#[test]
fn references_include_an_omitted_receiver_attribute_in_a_closed_file() {
    const PAGE: &str = "\
@Component
struct Styled {
  build() {
    Text('x').width('100%');
  }
}
";
    const STYLES: &str = "\
@Styles
function cardStyle() {
  .width('100%');
}
";
    const EXTEND: &str = "\
@Extend(Text)
function wideText() {
  .width('100%');
}
";
    let common = COMMON_DTS.replace(
        "declare class CommonMethod<T> {",
        "declare class CommonAttribute extends CommonMethod<CommonAttribute> {}\n\
         declare class CommonMethod<T> {",
    );
    let fixture = arkui()
        .project_file("entry/src/main/ets/view/CardStyles.ets", STYLES)
        .project_file("entry/src/main/ets/view/TextExtensions.ets", EXTEND)
        .sdk_file(COMMON_DTS_REL, common.clone());
    let actual = fixture_from(fixture, PAGE);
    let snapshot = actual.snapshot();
    let declaration = location(
        &sdk_uri(COMMON_DTS_REL),
        name_in(&common, "width(value: Length): T;", "width"),
    );
    let page_use = location(&actual.page, name_in(PAGE, ".width('100%')", "width"));
    let styles_path = arkui().project_path("entry/src/main/ets/view/CardStyles.ets");
    let styles_use = location(
        &path_to_uri(&styles_path),
        name_in(STYLES, ".width('100%')", "width"),
    );
    let extend_path = arkui().project_path("entry/src/main/ets/view/TextExtensions.ets");
    let extend_use = location(
        &path_to_uri(&extend_path),
        name_in(EXTEND, ".width('100%')", "width"),
    );
    let answer = references(&snapshot, &actual.page, position_of(PAGE, "width", 0), true);
    assert_eq!(
        answer,
        vec![declaration, page_use, styles_use, extend_use],
        "the closed @Styles/@Extend occurrences join the SDK member's set"
    );
}

/// A JSDoc `{@link}` inside a loaded SDK declaration is a reference to the
/// **member** it names, at the member token after `#` (the vendor references
/// answer's range), not at the link's owner root.
#[test]
fn references_include_an_sdk_member_documentation_link() {
    let common = format!(
        "{COMMON_DTS}\n/**\n * See {{@link CommonMethod#width(value: Length)}}.\n */\nexport const linkedWidth = 1;\n"
    );
    let fixture = arkui().sdk_file(COMMON_DTS_REL, common.clone());
    let actual = fixture_from(fixture, ARKUI_PAGE);
    let snapshot = actual.snapshot();
    let declaration = location(
        &sdk_uri(COMMON_DTS_REL),
        name_in(&common, "width(value: Length): T;", "width"),
    );
    let link = location(
        &sdk_uri(COMMON_DTS_REL),
        name_in(
            &common,
            "{@link CommonMethod#width(value: Length)}",
            "width",
        ),
    );
    let answer = references(
        &snapshot,
        &actual.page,
        position_of(ARKUI_PAGE, "width", 0),
        true,
    );
    assert!(
        answer.contains(&link),
        "the SDK documentation link to the member is a reference: {answer:?}"
    );
    assert_eq!(
        answer.iter().filter(|location| location == &&link).count(),
        1,
        "the link is reported once"
    );
    assert!(
        answer.contains(&declaration),
        "the member declaration stays in the set"
    );
}

/// A default publication (`export default <expression>;`) publishes the fixed
/// name `default`; the vendor references answer anchors the `default` keyword,
/// not the export expression's identifier.
#[test]
fn references_anchor_a_default_publication_at_its_keyword() {
    const WINDOW: &str =
        "\ndeclare namespace win {\n  const value: number;\n}\nexport default win;\n";
    const PAGE_IMPORT: &str = "\nimport win from '../model/Win';\nwin.value;\n";
    let fixture = arkui().project_file("entry/src/main/ets/model/Win.d.ts", WINDOW);
    let actual = fixture_from(fixture, PAGE_IMPORT);
    let snapshot = actual.snapshot();
    let module_path = arkui().project_path("entry/src/main/ets/model/Win.d.ts");
    let keyword = location(
        &path_to_uri(&module_path),
        name_in(WINDOW, "export default win;", "default"),
    );
    let answer = references(
        &snapshot,
        &actual.page,
        position_of(PAGE_IMPORT, "win", 1),
        true,
    );
    assert!(
        answer.contains(&keyword),
        "the default publication anchors its keyword: {answer:?}"
    );
}

/// A project's plain `export default Name;` publishes `Name`; only an `as`
/// alias or a declaration-file module default publishes the fixed `default`.
/// The old projection rewrote every occurrence on the export line and turned
/// this identifier into `default`.
#[test]
fn references_keep_a_project_named_default_export_on_its_identifier() {
    const NAMED: &str = "\nclass Named {}\nexport default Named;\n";
    const PAGE_NAMED: &str = "\nimport Named from '../model/Named';\nnew Named();\n";
    let fixture = arkui().project_file("entry/src/main/ets/model/Named.ets", NAMED);
    let actual = fixture_from(fixture, PAGE_NAMED);
    let snapshot = actual.snapshot();
    let module_path = arkui().project_path("entry/src/main/ets/model/Named.ets");
    let identifier = location(
        &path_to_uri(&module_path),
        name_in(NAMED, "export default Named;", "Named"),
    );
    let answer = references(
        &snapshot,
        &actual.page,
        position_of(PAGE_NAMED, "Named", 2),
        true,
    );
    assert!(
        answer.contains(&identifier),
        "the export keeps the declared name: {answer:?}"
    );
    assert!(
        !answer.iter().any(|location| {
            location.uri.as_str() == path_to_uri(&module_path).as_str()
                && location.range == name_in(NAMED, "export default Named;", "default")
        }),
        "the export edge is not the default keyword: {answer:?}"
    );
}

/// The omitted-receiver clause is name- and identity-bound: a `@Styles` chain
/// spelling a **different** SDK attribute does not join this member's set.
#[test]
fn an_omitted_receiver_attribute_of_another_member_stays_out() {
    const PAGE: &str = "\
@Component
struct Styled {
  build() {
    Text('x').width('100%');
  }
}
";
    const STYLES: &str = "\
@Styles
function cardStyle() {
  .height(10);
}
";
    let common = COMMON_DTS.replace(
        "declare class CommonMethod<T> {",
        "declare class CommonAttribute extends CommonMethod<CommonAttribute> {}\n\
         declare class CommonMethod<T> {",
    );
    let fixture = arkui()
        .project_file("entry/src/main/ets/view/CardStyles.ets", STYLES)
        .sdk_file(COMMON_DTS_REL, common);
    let actual = fixture_from(fixture, PAGE);
    let answer = references(
        &actual.snapshot(),
        &actual.page,
        position_of(PAGE, "width", 0),
        true,
    );
    let styles_path = arkui().project_path("entry/src/main/ets/view/CardStyles.ets");
    let styles_uri = path_to_uri(&styles_path);
    assert!(
        answer
            .iter()
            .all(|location| location.uri.as_str() != styles_uri),
        "the height spelling is not a width occurrence: {answer:?}"
    );
}
