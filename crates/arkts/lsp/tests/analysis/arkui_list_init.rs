//! The `init-list-component` rule (reference `etsLint` id `invalidInitOfList`).
//!
//! Every case pins the reference's two required dimensions, the reported anchor
//! (the `List` callee token), and the enclosing-context gate
//! (`build`/`@Builder`/`@LocalBuilder` only). The extension-chain cases pin the
//! `@Extend(List)`/`@Styles` follow-up the reference performs.

use std::path::PathBuf;

use arkts_lsp::analysis::arkui_list_init::diagnostics;
use arkts_lsp::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use arkts_lsp::analysis::scope::bind_parsed;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::syntax::{ParseConfig, parse};
use arkts_lsp::text::TextRange;
use arkts_lsp_test_support::snapshot::{single_module_project, snapshot_for};

/// Run the rule over `source` with the ArkTS/ArkUI defaults and the file's
/// binder scope (the `.size(id)` path resolves through it).
fn run(source: &str) -> Vec<Diagnostic> {
    let source_root = PathBuf::from("/workspace/project/entry/src/main/ets");
    let project = single_module_project(
        &PathBuf::from("/workspace/project"),
        &source_root,
        &[],
        SdkVersions::default(),
        "arkui-list-init",
    );
    let snapshot = snapshot_for(project, "file:///workspace/project/page.ets", source);
    let parsed = parse(source);
    let scope = bind_parsed(&parsed);
    diagnostics(&snapshot, &parsed, ParseConfig::arkts(), Some(&scope))
}

/// The byte range of the `occurrence`-th `List` component callee token. A
/// component call is spelled `List(`, which the `@Extend(List)` argument is
/// not, so decorator argument lists do not shift the counted occurrence.
fn list_anchor(source: &str, occurrence: usize) -> TextRange {
    let start = source
        .match_indices("List(")
        .nth(occurrence)
        .map(|(offset, _)| offset)
        .expect("the case writes the List component");
    TextRange::new(
        arkts_lsp::text::TextPosition::from(start as u32),
        arkts_lsp::text::TextPosition::from(start as u32 + "List".len() as u32),
    )
}

fn assert_single(source: &str, occurrence: usize) {
    let diagnostics = run(source);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, DiagnosticCode::ArkUiInvalidInitOfList);
    assert_eq!(diagnostics[0].severity, Severity::Warning);
    assert_eq!(diagnostics[0].range, list_anchor(source, occurrence));
    assert_eq!(
        diagnostics[0].message,
        "You are advised to initialize the width and height attributes of the List component."
    );
}

// ------------------------------------------------------------------ positive

#[test]
fn a_build_method_list_with_no_dimensions_is_reported() {
    assert_single("@Component\nstruct Page { build() { List() { } } }", 0);
}

#[test]
fn only_width_is_not_enough_because_the_rule_requires_both() {
    assert_single(
        "@Component\nstruct Page { build() { List() { } .width('100%') } }",
        0,
    );
}

#[test]
fn only_height_is_not_enough() {
    assert_single(
        "@Component\nstruct Page { build() { List() { } .height(100) } }",
        0,
    );
}

#[test]
fn a_size_literal_with_one_dimension_is_not_enough() {
    assert_single(
        "@Component\nstruct Page { build() { List() { } .size({ width: '100%' }) } }",
        0,
    );
}

#[test]
fn a_builder_function_list_is_reported() {
    assert_single("@Builder\nfunction card() { List() { } }", 0);
}

#[test]
fn a_builder_method_list_is_reported() {
    assert_single(
        "@Component\nstruct Page { @Builder card() { List() { } } build() { } }",
        0,
    );
}

#[test]
fn a_list_outside_a_build_or_builder_body_is_not_reported() {
    let diagnostics = run("@Component\nstruct Page { helper() { List() { } } build() { } }");
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn a_class_build_method_is_not_a_struct_build_method() {
    let diagnostics = run("class Page { build() { List() { } } }");
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn nested_children_dimensions_do_not_initialize_the_list() {
    assert_single(
        "@Component\nstruct Page { build() { List() { Column() { }.width(1).height(2) } } }",
        0,
    );
}

#[test]
fn a_non_literal_size_identifier_without_a_readable_initializer_is_reported() {
    assert_single(
        "@Component\nstruct Page { build() { List() { }.size(this.size) } }",
        0,
    );
}

#[test]
fn every_list_component_in_one_file_gets_its_own_report() {
    let source =
        "@Component\nstruct Page { build() { Column() { List() { } List() { }.width(1) } } }";
    let diagnostics = run(source);
    assert_eq!(diagnostics.len(), 2, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].range, list_anchor(source, 0));
    assert_eq!(diagnostics[1].range, list_anchor(source, 1));
}

#[test]
fn an_extension_body_with_only_a_comment_dimension_initializes_nothing() {
    assert_single(
        "@Styles function card() { /* .width(1) .height(1) */ }\n@Component\nstruct Page { build() { List() { }.card() } }",
        0,
    );
}

// ------------------------------------------------------------------ negative

#[test]
fn direct_width_and_height_initialize_the_list() {
    let diagnostics =
        run("@Component\nstruct Page { build() { List() { } .width('100%').height('100%') } }");
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn dimensions_written_before_the_trailing_block_count() {
    let diagnostics = run(
        "@Component\nstruct Page { build() { List().width(10).height(20) { ListItem() { } } } }",
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn a_size_literal_with_both_dimensions_initializes_the_list() {
    let diagnostics = run(
        "@Component\nstruct Page { build() { List() { }.size({ width: '100%', height: '100%' }) } }",
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn a_size_identifier_initialized_by_a_local_object_literal_initializes_the_list() {
    let diagnostics = run(
        "@Component\nstruct Page { build() { const size = { width: 10, height: 20 }; List() { }.size(size) } }",
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn an_extend_list_function_initializes_the_chain() {
    let diagnostics = run(
        "@Extend(List) function card() { .width(10).height(20) }\n@Component\nstruct Page { build() { List() { }.card() } }",
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn a_struct_styles_method_initializes_the_chain() {
    let diagnostics = run(
        "@Component\nstruct Page { @Styles card() { .width(10).height(20) } build() { List() { }.card() } }",
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn an_arbitrary_function_name_on_the_chain_does_not_initialize() {
    assert_single(
        "@Extend(Column) function card() { .width(10).height(20) }\n@Component\nstruct Page { build() { List() { }.card() } }",
        0,
    );
}

#[test]
fn an_extend_body_size_literal_initializes_the_chain() {
    let diagnostics = run(
        "@Extend(List) function card() { .size({ width: '100%', height: '100%' }) }\n@Component\nstruct Page { build() { List() { }.card() } }",
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn an_extend_body_size_literal_with_one_dimension_does_not_initialize() {
    assert_single(
        "@Extend(List) function card() { .size({ width: '100%' }) }\n@Component\nstruct Page { build() { List() { }.card() } }",
        0,
    );
}

#[test]
fn an_extend_body_size_identifier_initialized_by_a_file_constant_initializes() {
    let diagnostics = run(
        "const SZ = { width: '100%', height: '100%' };\n@Extend(List) function card() { .size(SZ) }\n@Component\nstruct Page { build() { List() { }.card() } }",
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn a_struct_styles_method_size_literal_initializes_the_chain() {
    let diagnostics = run(
        "@Component\nstruct Page { @Styles card() { .size({ width: 10, height: 20 }) } build() { List() { }.card() } }",
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn an_animatable_extend_list_is_not_followed() {
    assert_single(
        "@AnimatableExtend(List) function card(value: number) { .width(value).height(value) }\n@Component\nstruct Page { build() { List() { }.card(10) } }",
        0,
    );
}

#[test]
fn a_parameter_shadowing_a_file_constant_is_not_an_object_initializer() {
    assert_single(
        "const size = { width: 1, height: 2 };\n@Component\nstruct Page { @Builder card(size: number) { List() { }.size(size) } build() { } }",
        0,
    );
}

#[test]
fn a_local_shadowing_a_file_constant_is_the_binding_that_counts() {
    assert_single(
        "const SZ = { width: 1, height: 2 };\n@Component\nstruct Page { build() { const SZ = { width: 1 }; List() { }.size(SZ) } }",
        0,
    );
}
