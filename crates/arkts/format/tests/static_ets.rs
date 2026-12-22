//! Formatting round trips for the static ETS (ArkTS 1.2) preview.
//!
//! Accepted static constructs must survive a formatting round trip. The
//! formatter already refuses a candidate whose re-parse or significant-token
//! fingerprint differs; these tests pin that contract for the static fixtures
//! and add idempotence.

use std::fs;
use std::path::Path;

use arkts_format::{FormatBudget, default_options};
use arkts_syntax::{GreenElement, ParseConfig, SyntaxKind, TextPosition, parse_with_config, tree};

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../syntax/tests/fixtures/static_ets/grammar")
        .join(name);
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn format(source: &str) -> Result<String, arkts_format::ArktsFormatError> {
    arkts_format::format(
        source,
        ParseConfig::ets_static(),
        &default_options(),
        FormatBudget::default(),
    )
    .map(|rendered| rendered.text)
}

fn static_parse(source: &str) -> arkts_syntax::ParseOutput {
    parse_with_config(source, ParseConfig::ets_static())
}

/// Significant `(kind, text)` pairs, in source order.
fn fingerprint(source: &str) -> Vec<(SyntaxKind, String)> {
    let parsed = static_parse(source);
    tree::tokens_with_ranges(&parsed.green, TextPosition::new(0))
        .into_iter()
        .filter(|(token, _)| !token.kind().is_trivia())
        .map(|(token, _)| (token.kind(), token.text().to_string()))
        .collect()
}

fn has_error_node(node: &arkts_syntax::GreenNode) -> bool {
    if matches!(node.kind(), SyntaxKind::Error | SyntaxKind::ErrorExpression) {
        return true;
    }
    node.children().into_iter().any(|child| match child {
        GreenElement::Node(child) => has_error_node(&child),
        GreenElement::Token(_) => false,
    })
}

#[test]
fn accepted_static_fixtures_survive_a_formatting_round_trip() {
    for name in [
        "expressions.ets",
        "annotations.ets",
        "decorated_annotation.ets",
        "arkui_component.ets",
        "arkui_builders.ets",
        "arkui_contexts.ets",
        "entry_only.ets",
        "top_level_annotation.ets",
        "nested_trailing_blocks.ets",
        "component_struct.ets",
        "entry_struct.ets",
        "call_from_build.ets",
    ] {
        let source = fixture(name);
        let parsed = static_parse(&source);
        assert!(
            parsed.errors.is_empty(),
            "{name} must parse cleanly before formatting: {:#?}",
            parsed.errors
        );
        assert!(!has_error_node(&parsed.green), "{name} has an error node");

        let rendered = format(&source).unwrap_or_else(|error| {
            panic!("{name} must format: {error}\n--- source ---\n{source}")
        });
        let reparsed = static_parse(&rendered);
        assert!(
            reparsed.errors.is_empty(),
            "{name} must re-parse cleanly: {:#?}\n--- rendered ---\n{rendered}",
            reparsed.errors
        );
        assert!(
            !has_error_node(&reparsed.green),
            "{name} produced an error node after formatting"
        );
        assert_eq!(
            fingerprint(&source),
            fingerprint(&rendered),
            "{name} must preserve every significant token"
        );

        let second = format(&rendered)
            .unwrap_or_else(|error| panic!("{name} must format idempotently: {error}"));
        assert_eq!(second, rendered, "{name} must be idempotent");
    }
}

#[test]
fn rejected_static_fixtures_fail_closed() {
    for name in [
        "invalid_annotation_value.ets",
        "invalid_annotation_arguments.ets",
        "invalid_array_dimension.ets",
        "nested_annotation.ets",
    ] {
        let source = fixture(name);
        assert!(
            format(&source).is_err(),
            "{name} has syntax diagnostics and must not yield a candidate"
        );
    }
}

#[test]
fn a_static_annotation_error_keeps_its_source_order_offset() {
    let source = "class C {
  @Mark(new X()) value: number = 1
}
@interface B { x: string = new Y() }
";
    match arkts_format::format(
        source,
        ParseConfig::ets_static(),
        &default_options(),
        FormatBudget::default(),
    ) {
        Err(arkts_format::ArktsFormatError::Syntax { offset, .. }) => {
            assert_eq!(offset, source.find("new X()").expect("first invalid value"));
        }
        other => panic!("expected the first source-order syntax error, got {other:?}"),
    }
}

/// The static header split is mode-bound: ordinary ArkTS keeps the historical
/// flat-decorator layout, where `@interface` is a decorator run before `A`.
#[test]
fn ordinary_arkts_keeps_its_annotation_header_layout() {
    let rendered = arkts_format::format(
        "@interface A {}\n",
        ParseConfig::arkts(),
        &default_options(),
        FormatBudget::default(),
    )
    .expect("ordinary annotation declaration formats");
    assert_eq!(rendered.text, "@interface\nA {\n}\n");
}
