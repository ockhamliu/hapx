//! Static ETS (ArkTS 1.2) expressions, annotations and ArkUI 1.2 syntax.
//!
//! These tests cover the first static-only expression nodes, structured
//! annotation uses and an explicitly activated ArkUI component context behind
//! [`ParseConfig::ets_static`]. Every test states both halves of the contract:
//!
//! * the static mode accepts the form with the exact node/diagnostic ranges,
//!   and
//! * the same bytes keep their ordinary ArkTS 1.1, TypeScript or JavaScript
//!   reading when the mode is not selected.

use std::fs;
use std::path::Path;

use arkts_syntax::error::SyntaxErrorKind;
use arkts_syntax::{
    GreenElement, GreenNode, ParseConfig, SyntaxKind, TextPosition, TextRange, parse_with_config,
    tree,
};

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/static_ets/grammar")
        .join(name);
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn parse_static(source: &str) -> arkts_syntax::ParseOutput {
    parse_with_config(source, ParseConfig::ets_static())
}

fn assert_lossless(source: &str, parsed: &arkts_syntax::ParseOutput) {
    assert_eq!(
        parsed.green.text(),
        source,
        "the lossless CST must reconstruct the input exactly"
    );
}

fn span(start: u32, end: u32) -> TextRange {
    TextRange::new(TextPosition::new(start), TextPosition::new(end))
}

fn span_of(source: &str, needle: &str) -> TextRange {
    let start = source
        .find(needle)
        .unwrap_or_else(|| panic!("{needle:?} is in the source"));
    span(start as u32, (start + needle.len()) as u32)
}

/// Every node of `kind`, in document order, with its absolute byte range.
fn nodes(root: &GreenNode, kind: SyntaxKind) -> Vec<(GreenNode, TextRange)> {
    fn walk(
        root: &GreenNode,
        kind: SyntaxKind,
        start: TextPosition,
        out: &mut Vec<(GreenNode, TextRange)>,
    ) {
        for (child, range) in tree::children_with_ranges(root, start) {
            if let GreenElement::Node(node) = child {
                if node.kind() == kind {
                    out.push((node.clone(), range));
                }
                walk(&node, kind, range.start(), out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, kind, TextPosition::new(0), &mut out);
    out
}

fn texts(root: &GreenNode, kind: SyntaxKind) -> Vec<String> {
    nodes(root, kind)
        .into_iter()
        .map(|(node, _)| node.text().to_string())
        .collect()
}

fn errors_of_kind(
    parsed: &arkts_syntax::ParseOutput,
    kind: SyntaxErrorKind,
) -> Vec<&arkts_syntax::SyntaxError> {
    parsed
        .errors
        .iter()
        .filter(|error| error.kind == Some(kind))
        .collect()
}

// ---------------------------------------------------------------------------
// Static expressions
// ---------------------------------------------------------------------------

#[test]
fn static_expression_forms_record_their_own_nodes_and_ranges() {
    let source = fixture("expressions.ets");
    let parsed = parse_static(&source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_lossless(&source, &parsed);

    let class_instances = nodes(&parsed.green, SyntaxKind::EtsNewClassInstanceExpression);
    assert_eq!(
        class_instances
            .iter()
            .map(|(node, _)| node.text())
            .collect::<Vec<_>>(),
        ["new Value()", "new Value"]
    );
    assert_eq!(
        class_instances[0].1,
        span_of(&source, "new Value()"),
        "the node covers `new`, the constructed type and the argument list"
    );
    let bare_start = source.find("new Value\n").expect("bare new") as u32;
    assert_eq!(
        class_instances[1].1,
        span(bare_start, bare_start + "new Value".len() as u32),
        "a bare `new Value` has no argument list"
    );

    let arrays = nodes(&parsed.green, SyntaxKind::EtsNewArrayInstanceExpression);
    assert_eq!(arrays.len(), 1);
    assert_eq!(arrays[0].0.text(), "new int[3]");
    assert_eq!(arrays[0].1, span_of(&source, "new int[3]"));

    let matrices = nodes(
        &parsed.green,
        SyntaxKind::EtsNewMultiDimArrayInstanceExpression,
    );
    assert_eq!(matrices.len(), 1);
    assert_eq!(matrices[0].0.text(), "new int[2][3]");
    assert_eq!(matrices[0].1, span_of(&source, "new int[2][3]"));

    let instances = nodes(&parsed.green, SyntaxKind::EtsInstanceOfExpression);
    assert_eq!(instances.len(), 1);
    assert_eq!(instances[0].0.text(), "value instanceof Value");
    assert_eq!(instances[0].1, span_of(&source, "value instanceof Value"));
    assert_eq!(
        texts(&instances[0].0, SyntaxKind::TypeReference),
        ["Value"],
        "the right operand is a type, not an identifier expression"
    );

    let trailing = nodes(&parsed.green, SyntaxKind::EtsTrailingBlockExpression);
    assert_eq!(trailing.len(), 1);
    assert_eq!(
        trailing[0].0.text(),
        "consume() {\n  let nested: int = 1\n}"
    );
    assert_eq!(
        trailing[0].1,
        span_of(&source, "consume() {\n  let nested: int = 1\n}")
    );
    assert_eq!(
        texts(&trailing[0].0, SyntaxKind::BlockStatement),
        ["{\n  let nested: int = 1\n}"]
    );
}

#[test]
fn ordinary_modes_keep_their_expression_nodes() {
    let source = fixture("expressions.ets");
    for config in [
        ParseConfig::arkts(),
        ParseConfig::typescript(),
        ParseConfig::javascript(),
    ] {
        let parsed = parse_with_config(&source, config);
        for kind in [
            SyntaxKind::EtsNewClassInstanceExpression,
            SyntaxKind::EtsNewArrayInstanceExpression,
            SyntaxKind::EtsNewMultiDimArrayInstanceExpression,
            SyntaxKind::EtsInstanceOfExpression,
            SyntaxKind::EtsTrailingBlockExpression,
            SyntaxKind::EtsLeadingDotExpression,
        ] {
            assert!(
                nodes(&parsed.green, kind).is_empty(),
                "{config:?} must not produce {kind:?}"
            );
        }
        assert!(
            nodes(&parsed.green, SyntaxKind::NewExpression).len() >= 2,
            "{config:?} keeps the ordinary `new` expression nodes"
        );
        if config != ParseConfig::arkts() {
            assert!(
                nodes(&parsed.green, SyntaxKind::EtsComponentExpression).is_empty(),
                "{config:?} must not produce the ArkTS 1.1 ArkUI component node"
            );
        }
        assert_lossless(&source, &parsed);
    }
}

#[test]
fn trailing_blocks_nest_inside_initializers() {
    let source = fixture("nested_trailing_blocks.ets");
    let parsed = parse_static(&source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_lossless(&source, &parsed);

    let trailing = nodes(&parsed.green, SyntaxKind::EtsTrailingBlockExpression);
    assert_eq!(trailing.len(), 2, "outer and inner trailing lambdas");
    assert_eq!(
        trailing[0].0.text(),
        "inner() {\n    return 2 * outer() {\n      return 3\n    }\n  }"
    );
    assert_eq!(trailing[1].0.text(), "outer() {\n      return 3\n    }");
    assert_eq!(
        trailing[0].1,
        span_of(
            &source,
            "inner() {\n    return 2 * outer() {\n      return 3\n    }\n  }"
        )
    );
}

// ---------------------------------------------------------------------------
// Annotations
// ---------------------------------------------------------------------------

#[test]
fn static_annotations_and_uses_are_structured_nodes() {
    let source = fixture("annotations.ets");
    let parsed = parse_static(&source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_lossless(&source, &parsed);
    assert_eq!(
        texts(&parsed.green, SyntaxKind::AnnotationDeclaration),
        ["@interface Mark {\n  value: string = \"ok\"\n  count: number = 1\n}"]
    );
    let decorators = nodes(&parsed.green, SyntaxKind::Decorator);
    assert_eq!(
        decorators
            .iter()
            .map(|(node, _)| node.text())
            .collect::<Vec<_>>(),
        [
            "@Mark(\"ok\")",
            "@Mark({ value: \"ok\", count: 1 })",
            "@Mark({ value: Color.Red })",
            "@Mark(\"field\")",
            "@Mark(\"member\")",
            "@Mark(\"method\")",
            "@Mark(\"parameter\")",
        ]
    );
    assert_eq!(
        decorators[1].1,
        span_of(&source, "@Mark({ value: \"ok\", count: 1 })")
    );
    assert_eq!(
        texts(&decorators[1].0, SyntaxKind::PropertyAssignment),
        ["value: \"ok\"", "count: 1"]
    );
}

#[test]
fn an_annotation_declaration_may_carry_decorators() {
    let source = fixture("decorated_annotation.ets");
    let parsed = parse_static(&source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_lossless(&source, &parsed);
    assert_eq!(
        texts(&parsed.green, SyntaxKind::Decorator),
        ["@Retention(\"SOURCE\")", "@Mark(\"ok\")"]
    );
    assert_eq!(
        texts(&parsed.green, SyntaxKind::AnnotationDeclaration),
        ["@Retention(\"SOURCE\")\n@interface Mark { value: string = \"ok\" }"]
    );
}

#[test]
fn an_exported_annotation_declaration_keeps_its_export_flag() {
    let source = "export @interface Exported { value: number = 1 }\n";
    let parsed = parse_static(source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_lossless(source, &parsed);
    assert_eq!(
        texts(&parsed.green, SyntaxKind::AnnotationDeclaration),
        ["export @interface Exported { value: number = 1 }"]
    );
    let item = parsed
        .module
        .items
        .iter()
        .find(|item| item.kind == arkts_syntax::ItemKind::Annotation)
        .expect("the annotation declaration is an item");
    assert!(item.is_export, "the export modifier belongs to the item");
}

#[test]
fn a_nested_annotation_declaration_is_reported_at_the_at_interface_tokens() {
    let source = fixture("nested_annotation.ets");
    let parsed = parse_static(&source);
    let errors = errors_of_kind(&parsed, SyntaxErrorKind::EtsAnnotationNotTopLevel);
    assert_eq!(errors.len(), 1, "{:#?}", parsed.errors);
    assert_eq!(
        errors[0].range,
        span_of(&source, "@interface"),
        "the declaration head anchors the diagnostic"
    );
    assert_eq!(
        errors[0].message,
        "Annotation declarations are only allowed at the top level"
    );
    assert_eq!(
        texts(&parsed.green, SyntaxKind::AnnotationDeclaration).len(),
        1,
        "the nested declaration is still recorded for recovery"
    );
    assert_lossless(&source, &parsed);
}

#[test]
fn whitespace_between_at_and_interface_is_reported_on_the_gap() {
    let source = "@ interface Mark {}\n";
    let parsed = parse_static(source);
    let errors = errors_of_kind(&parsed, SyntaxErrorKind::EtsAnnotationWhitespace);
    assert_eq!(errors.len(), 1, "{:#?}", parsed.errors);
    assert_eq!(errors[0].range, span(1, 2));
    assert_eq!(
        errors[0].message,
        "Whitespace is not allowed between `@` and `interface`"
    );
    assert_lossless(source, &parsed);
}

#[test]
fn annotation_arguments_reject_non_constant_values() {
    let source = fixture("invalid_annotation_value.ets");
    let parsed = parse_static(&source);
    let errors = errors_of_kind(&parsed, SyntaxErrorKind::EtsInvalidAnnotationValue);
    assert_eq!(errors.len(), 1, "{:#?}", parsed.errors);
    assert_eq!(
        errors[0].range,
        span_of(&source, "new Value()"),
        "the diagnostic anchors on the offending value expression"
    );
    assert_eq!(
        errors[0].message,
        "Invalid value for annotation field; expected a constant literal in static ETS"
    );
    assert_lossless(&source, &parsed);
}

#[test]
fn annotation_arguments_reject_extra_values_and_missing_initializers() {
    let source = fixture("invalid_annotation_arguments.ets");
    let parsed = parse_static(&source);
    let extra = errors_of_kind(&parsed, SyntaxErrorKind::EtsAnnotationSingleArgument);
    assert_eq!(extra.len(), 1, "{:#?}", parsed.errors);
    assert_eq!(extra[0].range, span_of(&source, "\"two\""));
    assert_eq!(
        extra[0].message,
        "Static ETS annotation parentheses accept one value or one named-argument object"
    );

    let shorthand = errors_of_kind(&parsed, SyntaxErrorKind::EtsAnnotationArgumentInitializer);
    assert_eq!(shorthand.len(), 1, "{:#?}", parsed.errors);
    let shorthand_start = source.find("value }").expect("shorthand") as u32;
    assert_eq!(
        shorthand[0].range,
        span(shorthand_start, shorthand_start + "value".len() as u32)
    );
    assert_eq!(
        shorthand[0].message,
        "Static ETS annotation arguments must have initializers"
    );
    assert_lossless(&source, &parsed);
}

#[test]
fn annotation_values_reject_non_constant_identifier_and_template_shapes() {
    let source =
        "@interface Mark { value: string }\n@Mark(this)\nclass A {}\n@Mark(`x`)\nclass B {}\n";
    let parsed = parse_static(source);
    let errors = errors_of_kind(&parsed, SyntaxErrorKind::EtsInvalidAnnotationValue);
    assert_eq!(errors.len(), 2, "{:#?}", parsed.errors);
    assert_eq!(errors[0].range, span_of(source, "this"));
    assert_eq!(errors[1].range, span_of(source, "`x`"));
    assert_lossless(source, &parsed);
}

#[test]
fn annotation_diagnostics_follow_source_order_across_siblings() {
    let source = "class C {
  @Mark(new X()) value: number = 1
}
@interface B { x: string = new Y() }
";
    let parsed = parse_static(source);
    let errors = errors_of_kind(&parsed, SyntaxErrorKind::EtsInvalidAnnotationValue);
    assert_eq!(errors.len(), 2, "{:#?}", parsed.errors);
    assert_eq!(errors[0].range, span_of(source, "new X()"));
    assert_eq!(errors[1].range, span_of(source, "new Y()"));
    assert!(errors[0].range.start() < errors[1].range.start());
    assert_lossless(source, &parsed);
}

#[test]
fn annotation_defaults_and_nested_values_use_the_constant_value_rule() {
    let source = "@interface Mark {
  fromNew: string = new Foo()
  nested: string = { a: 1 }
  big: bigint = 1n
  ch: char = c'a'
  optional: string = obj?.value
  angle: string = <string>value
}
";
    let parsed = parse_static(source);
    let errors = errors_of_kind(&parsed, SyntaxErrorKind::EtsInvalidAnnotationValue);
    assert_eq!(errors.len(), 6, "{:#?}", parsed.errors);
    for (error, expression) in errors.iter().zip([
        "new Foo()",
        "{ a: 1 }",
        "1n",
        "c'a'",
        "obj?.value",
        "<string>value",
    ]) {
        assert_eq!(error.range, span_of(source, expression), "{expression}");
    }
    assert_lossless(source, &parsed);
}

#[test]
fn annotation_named_arguments_accept_the_ets_equals_spelling() {
    let source = "@interface Mark { value: string = \"ok\" }
@Mark({ value = \"ok\" })
@Mark({ value: \"ok\" })
@Mark(value as string)
@Mark({ value: other as string })
@Mark(true)
class C {}
";
    let parsed = parse_static(source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_lossless(source, &parsed);
}

#[test]
fn annotation_array_holes_are_invalid_values() {
    let source = "@interface Mark { value: string }\n@Mark([1,, 2])\nclass C {}\n";
    let parsed = parse_static(source);
    let errors = errors_of_kind(&parsed, SyntaxErrorKind::EtsInvalidAnnotationValue);
    assert_eq!(errors.len(), 1, "{:#?}", parsed.errors);
    let second_comma = source.find(",, ").expect("two commas") as u32 + 1;
    assert_eq!(errors[0].range, span(second_comma, second_comma + 1));
    assert_lossless(source, &parsed);
}

#[test]
fn annotation_named_argument_methods_need_an_initializer() {
    let source = "@interface Mark { value: string }\n@Mark({ m() {} })\nclass C {}\n";
    let parsed = parse_static(source);
    let errors = errors_of_kind(&parsed, SyntaxErrorKind::EtsAnnotationArgumentInitializer);
    assert_eq!(errors.len(), 1, "{:#?}", parsed.errors);
    assert_eq!(errors[0].range, span_of(source, "m() {}"));
    assert_lossless(source, &parsed);
}

#[test]
fn annotation_named_arguments_reject_a_nested_object_value() {
    let source = "@interface Mark { value: string }
@Mark({ value: { nested: 1 } })
class C {}
";
    let parsed = parse_static(source);
    let errors = errors_of_kind(&parsed, SyntaxErrorKind::EtsInvalidAnnotationValue);
    assert_eq!(errors.len(), 1, "{:#?}", parsed.errors);
    assert_eq!(errors[0].range, span_of(source, "{ nested: 1 }"));
    assert_lossless(source, &parsed);
}

#[test]
fn a_nested_decorated_annotation_spans_from_the_first_decorator() {
    let source = "function f() {
  @Retention(\"SOURCE\")
  @interface Mark {}
}
";
    let parsed = parse_static(source);
    let errors = errors_of_kind(&parsed, SyntaxErrorKind::EtsAnnotationNotTopLevel);
    assert_eq!(errors.len(), 1, "{:#?}", parsed.errors);
    let start = source.find("@Retention").expect("@Retention") as u32;
    let interface_end =
        source.find("interface").expect("interface") as u32 + "interface".len() as u32;
    assert_eq!(errors[0].range, span(start, interface_end));
    assert_lossless(source, &parsed);
}

#[test]
fn ordinary_arkts_does_not_accept_a_decorated_annotation_declaration() {
    let source = "@Retention(\"SOURCE\")\n@interface Mark { value: string = \"ok\" }\n";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    assert!(
        !parsed.errors.is_empty(),
        "the decorated annotation declaration keeps its ordinary reading"
    );
    assert!(
        nodes(&parsed.green, SyntaxKind::AnnotationDeclaration).is_empty(),
        "ordinary ArkTS must not gain the static decorated annotation branch"
    );
    assert!(
        nodes(&parsed.green, SyntaxKind::Decorator).is_empty(),
        "ordinary decorators stay a flat token run"
    );
}

#[test]
fn ordinary_arkts_keeps_its_flat_decorator_reading() {
    let source = "@Mark({ value: new Value() })\nclass C {}\n";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    assert!(
        nodes(&parsed.green, SyntaxKind::Decorator).is_empty(),
        "ordinary ArkTS keeps decorators as flat tokens"
    );
    assert!(
        nodes(&parsed.green, SyntaxKind::EtsNewClassInstanceExpression).is_empty(),
        "the static `new` node must not leak"
    );
    assert!(
        nodes(&parsed.green, SyntaxKind::NewExpression).is_empty(),
        "ordinary ArkTS skips decorator arguments, so the nested `new` is not an expression node there"
    );
    let plain = "let value = new Value()\n";
    assert_eq!(
        nodes(
            &parse_with_config(plain, ParseConfig::arkts()).green,
            SyntaxKind::NewExpression
        )
        .len(),
        1,
        "ordinary ArkTS keeps its `new` expression"
    );
    assert_lossless(source, &parsed);
}

// ---------------------------------------------------------------------------
// ArkUI 1.2
// ---------------------------------------------------------------------------

#[test]
fn static_arkui_components_are_explicit_nodes() {
    let source = fixture("arkui_component.ets");
    let parsed = parse_static(&source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_lossless(&source, &parsed);

    let components = nodes(&parsed.green, SyntaxKind::EtsComponentExpression);
    let component_texts: Vec<_> = components.iter().map(|(node, _)| node.text()).collect();
    assert!(
        component_texts.iter().any(|text| text == "Text(label)"),
        "the @Builder method body is a component context: {component_texts:#?}"
    );
    assert!(
        component_texts
            .iter()
            .any(|text| text.starts_with("Column() {")),
        "{component_texts:#?}"
    );
    assert!(
        component_texts
            .iter()
            .any(|text| text.starts_with("List({")),
        "{component_texts:#?}"
    );
    assert!(
        component_texts.iter().any(|text| text == "Text(value)"),
        "the ForEach callback body is a component context: {component_texts:#?}"
    );
    assert!(
        !component_texts
            .iter()
            .any(|text| text.starts_with("ForEach(")),
        "the data-source call is not a component itself: {component_texts:#?}"
    );
    assert_eq!(
        nodes(&parsed.green, SyntaxKind::Decorator)
            .iter()
            .map(|(node, _)| node.text())
            .collect::<Vec<_>>(),
        ["@Entry", "@Component", "@Builder"],
        "@Entry and @Component are structured on the struct, and @Builder on the method"
    );
    let callback_text = span_of(&source, "Text(value)");
    assert!(
        components.iter().any(|(_, range)| *range == callback_text),
        "the callback component keeps the exact source range"
    );
}

#[test]
fn static_arkui_component_detection_uses_a_bare_callee() {
    let source = "@Component\nstruct C {
  build() {
    this.Create()
    foo.Bar()
    this?.Create()
    foo?.Bar()
    (Create)()
    Create!()
    Text<string>('x')
    ForEach<number>(this.values, (value: number) => {
      Text('item')
    })
  }
}

function plain() {
  ForEach<number>(values, (value: number) => {
    Text('typed')
  })
}
";
    let parsed = parse_static(source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_lossless(source, &parsed);
    let component_texts = texts(&parsed.green, SyntaxKind::EtsComponentExpression);
    assert!(
        component_texts
            .iter()
            .any(|text| text == "Text<string>('x')"),
        "a bare callee with type arguments is a component: {component_texts:#?}"
    );
    assert!(
        component_texts.iter().any(|text| text == "Text('item')"),
        "the typed ForEach callback enters the UI context: {component_texts:#?}"
    );
    assert!(
        !component_texts.iter().any(|text| text == "Text('typed')"),
        "a typed ForEach outside the ArkUI DSL does not mark its callback: {component_texts:#?}"
    );
    assert!(
        !component_texts.iter().any(|text| {
            text.contains("this.Create")
                || text.contains("foo.Bar")
                || text.contains("this?.Create")
                || text.contains("foo?.Bar")
                || text.starts_with("(Create)()")
                || text.starts_with("Create!()")
        }),
        "member, optional-chain, parenthesized and non-null calls are not components: {component_texts:#?}"
    );
    assert!(
        !component_texts
            .iter()
            .any(|text| text.starts_with("ForEach")),
        "ForEach is a data-source call, not a component: {component_texts:#?}"
    );
}

#[test]
fn every_documented_arkui_context_activates_its_body() {
    let source = fixture("arkui_contexts.ets");
    let parsed = parse_static(&source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_lossless(&source, &parsed);
    let component_texts = texts(&parsed.green, SyntaxKind::EtsComponentExpression);
    for expected in [
        "Text('v2')",
        "Text('dialog')",
        "Text('transition')",
        "Text('local')",
        "Text('lazy-ui')",
        "Text('each-ui')",
    ] {
        assert!(
            component_texts.iter().any(|text| text == expected),
            "{expected} must be a component in its documented context: {component_texts:#?}"
        );
    }
    assert_eq!(
        texts(&parsed.green, SyntaxKind::EtsLeadingDotExpression),
        [".opacity(0.5)"],
        "@AnimatableExtend activates the leading-dot body"
    );
    assert!(
        !component_texts
            .iter()
            .any(|text| text.starts_with("ForEach") || text.starts_with("LazyForEach")),
        "the data-source calls themselves stay calls: {component_texts:#?}"
    );
    assert!(
        !component_texts
            .iter()
            .any(|text| text == "Text('lazy')" || text == "Text('each')"),
        "callbacks in a plain function stay ordinary: {component_texts:#?}"
    );
}

#[test]
fn ui_context_matrix_covers_arrow_and_function_expression_bodies() {
    let source = "@Component
struct C {
  build() {
    Column() {
      const arrowExpr = () => Text('arrow-expr')
      const arrowBlock = () => {
        Text('arrow-block')
      }
      const fnExpr = function () {
        Text('fn-expr')
      }
      ForEach(values, (value: number) => Text('callback-expr'))
      Text('outer')
    }
  }
}
";
    let parsed = parse_static(source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_lossless(source, &parsed);
    let component_texts = texts(&parsed.green, SyntaxKind::EtsComponentExpression);
    for expected in ["Text('outer')", "Text('callback-expr')"] {
        assert!(
            component_texts.iter().any(|text| text == expected),
            "{expected} must stay in the UI context: {component_texts:#?}"
        );
    }
    for ordinary in [
        "Text('arrow-expr')",
        "Text('arrow-block')",
        "Text('fn-expr')",
    ] {
        assert!(
            !component_texts.iter().any(|text| text == ordinary),
            "{ordinary} is an ordinary nested body: {component_texts:#?}"
        );
    }
}

#[test]
fn nested_non_ui_function_and_arrow_bodies_reset_the_ui_context() {
    let source = "@Component
struct C {
  build() {
    Column() {
      function nested() {
        Text('nested')
      }
      const arrow = () => {
        Text('arrow')
      }
      Text('yes')
    }
  }
}
";
    let parsed = parse_static(source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_lossless(source, &parsed);
    let component_texts = texts(&parsed.green, SyntaxKind::EtsComponentExpression);
    assert!(
        component_texts.iter().any(|text| text == "Text('yes')"),
        "the child block remains a UI context: {component_texts:#?}"
    );
    assert!(
        !component_texts
            .iter()
            .any(|text| text == "Text('nested')" || text == "Text('arrow')"),
        "nested ordinary bodies do not inherit the UI context: {component_texts:#?}"
    );
}

#[test]
fn an_entry_only_struct_activates_its_build_body() {
    let source = fixture("entry_only.ets");
    let parsed = parse_static(&source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_lossless(&source, &parsed);
    assert_eq!(
        texts(&parsed.green, SyntaxKind::EtsComponentExpression),
        ["Text('entry')"]
    );
}

#[test]
fn a_plain_call_from_build_stays_a_syntax_parse() {
    // Calling an ordinary function from `build` is a semantic error, but the
    // syntax layer records the parse and does not invent a diagnostic that
    // belongs to the compiler.
    let source = fixture("call_from_build.ets");
    let parsed = parse_static(&source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_lossless(&source, &parsed);
    assert!(
        nodes(&parsed.green, SyntaxKind::EtsComponentExpression).is_empty(),
        "a lowercase call is not a component"
    );
    assert_eq!(
        nodes(&parsed.green, SyntaxKind::Decorator).len(),
        1,
        "the @Component decorator is still structured"
    );
}

#[test]
fn arkui_context_is_not_inferred_from_a_struct_or_function_alone() {
    let source = "struct Plain {\n  build() {\n    Text('hi')\n  }\n}\n";
    let parsed = parse_static(source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert!(
        nodes(&parsed.green, SyntaxKind::EtsComponentExpression).is_empty(),
        "an undecorated struct does not activate ArkUI 1.2"
    );
    assert!(nodes(&parsed.green, SyntaxKind::CallExpression).len() >= 2);

    let plain = "function plain() {\n  Text('hi')\n}\n";
    let parsed = parse_static(plain);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert!(
        nodes(&parsed.green, SyntaxKind::EtsComponentExpression).is_empty(),
        "an ordinary function does not activate ArkUI 1.2"
    );
}

#[test]
fn builder_and_extend_decorators_activate_their_bodies() {
    let source = fixture("arkui_builders.ets");
    let parsed = parse_static(&source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_lossless(&source, &parsed);
    assert_eq!(
        texts(&parsed.green, SyntaxKind::EtsComponentExpression),
        ["Text(label)"]
    );
    let leading = nodes(&parsed.green, SyntaxKind::EtsLeadingDotExpression);
    assert_eq!(
        leading
            .iter()
            .map(|(node, _)| node.text())
            .collect::<Vec<_>>(),
        [".fontSize(16)", ".width(100)"]
    );
    assert_eq!(leading[0].1, span_of(&source, ".fontSize(16)"));
    assert_eq!(leading[1].1, span_of(&source, ".width(100)"));
}

#[test]
fn ordinary_modes_do_not_enter_the_static_arkui_context() {
    let source = fixture("arkui_builders.ets");
    let parsed = parse_with_config(&source, ParseConfig::arkts());
    assert!(
        nodes(&parsed.green, SyntaxKind::EtsLeadingDotExpression).is_empty(),
        "the static leading-dot node must not leak into ArkTS 1.1"
    );
    assert!(
        nodes(&parsed.green, SyntaxKind::Decorator).is_empty(),
        "ordinary ArkTS decorators stay flat"
    );
    assert_lossless(&source, &parsed);
}

// ---------------------------------------------------------------------------
// Static array creation diagnostics
// ---------------------------------------------------------------------------

#[test]
fn an_empty_array_dimension_is_reported_on_the_closing_bracket() {
    let source = fixture("invalid_array_dimension.ets");
    let parsed = parse_static(&source);
    let errors = errors_of_kind(&parsed, SyntaxErrorKind::EtsArrayDimensionRequired);
    assert_eq!(errors.len(), 1, "{:#?}", parsed.errors);
    let dimension_start =
        source.find("new int[]").expect("dimension") as u32 + "new int[".len() as u32;
    assert_eq!(errors[0].range, span(dimension_start, dimension_start + 1));
    assert_eq!(
        errors[0].message,
        "Expression to initialize array element is missing"
    );
    assert_lossless(&source, &parsed);
}

#[test]
fn static_expression_recovery_stays_local_and_lossless() {
    let source =
        "let bare = new;\nlet kind = value instanceof;\nconst block = foo() {\n  let inner = 1\n";
    let parsed = parse_static(source);
    assert!(!parsed.errors.is_empty(), "the damaged forms report");
    assert_lossless(source, &parsed);
    assert_eq!(
        texts(&parsed.green, SyntaxKind::EtsNewClassInstanceExpression),
        ["new"],
        "a bare `new` still owns the keyword and its error child"
    );
    assert_eq!(
        texts(&parsed.green, SyntaxKind::EtsInstanceOfExpression),
        ["value instanceof"],
        "a missing type still keeps the instanceof node"
    );
    assert_eq!(
        texts(&parsed.green, SyntaxKind::EtsTrailingBlockExpression).len(),
        1,
        "the unclosed trailing block stays one node"
    );
    assert!(
        parsed
            .errors
            .iter()
            .any(|error| error.message == "'}' expected."),
        "the unclosed trailing block reports its missing brace: {:#?}",
        parsed.errors
    );

    let leading = "@Extend(Text)\nfunction f() {\n  .fontSize(16\n}\n";
    let parsed = parse_static(leading);
    assert!(
        !parsed.errors.is_empty(),
        "the unclosed leading dot reports"
    );
    assert_lossless(leading, &parsed);
    let leading_dots = texts(&parsed.green, SyntaxKind::EtsLeadingDotExpression);
    assert_eq!(leading_dots.len(), 1);
    assert!(
        leading_dots[0].starts_with(".fontSize(16"),
        "the unclosed leading dot keeps its node: {leading_dots:#?}"
    );
}

// ---------------------------------------------------------------------------
// The mode is still explicit
// ---------------------------------------------------------------------------

#[test]
fn the_same_text_answers_differently_in_the_two_modes() {
    let source = fixture("arkui_component.ets");
    let static_ets = parse_static(&source);
    let arkts = parse_with_config(&source, ParseConfig::arkts());
    assert_ne!(
        static_ets.green, arkts.green,
        "the explicit modes build different static nodes for the same text"
    );
    assert!(
        static_ets.errors.is_empty(),
        "fixture sanity: the static mode is the clean reading: {:#?}",
        static_ets.errors
    );
}
