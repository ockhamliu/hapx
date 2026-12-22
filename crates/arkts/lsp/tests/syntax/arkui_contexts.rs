//! ArkUI rendering contexts, leading-dot chains, component spans and
//! delimiter recovery.
//!
//! Rendering syntax is enabled in `struct` render methods (`build`,
//! `pageTransition`), in functions/methods carrying bare `@Builder` /
//! `@LocalBuilder` / `@Styles` or call-form `@Extend(...)` /
//! `@AnimatableExtend(...)`, and in the UI callback arguments of
//! `ForEach`/`LazyForEach` (all arguments after the data source) and
//! `Repeat.each`/`Repeat.template`. The same input in an ordinary function,
//! method or callback keeps ordinary grammar: a call followed by a
//! line-broken block is two statements and a leading-dot chain is a syntax
//! error.

use arkts_lsp::syntax::error::SyntaxErrorKind;
use arkts_lsp::syntax::incremental::{IncrementalCounters, ReparseDecision, reparse_after_edit};
use arkts_lsp::syntax::{GreenElement, GreenNode, ParseConfig, ParseOutput, SyntaxKind, parse};
use arkts_lsp::text::ByteEdit;
use arkts_lsp_test_support::parsing::node_texts;

fn first_node(root: &GreenNode, kind: SyntaxKind) -> Option<GreenNode> {
    if root.kind() == kind {
        return Some(root.clone());
    }
    root.children().into_iter().find_map(|child| match child {
        GreenElement::Node(child) => first_node(&child, kind),
        GreenElement::Token(_) => None,
    })
}

/// Whether any `function <name>` declaration node survives in the tree.
fn contains_function_named(node: &GreenNode, name: &str) -> bool {
    if node.kind() == SyntaxKind::FunctionDeclaration
        && node.text().contains(&format!("function {name}"))
    {
        return true;
    }
    node.children().iter().any(|child| match child {
        GreenElement::Node(child) => contains_function_named(&child, name),
        GreenElement::Token(_) => false,
    })
}

fn assert_lossless(source: &str, parsed: &ParseOutput) {
    assert_eq!(parsed.green.text(), source, "the CST must be lossless");
    assert_eq!(
        parsed.green.text_len(),
        arkts_lsp::text::TextPosition::new(u32::try_from(source.len()).expect("source fits")),
        "the root span must cover the input"
    );
}

// ------------------------------------------------------- rendering contexts

#[test]
fn rendering_contexts_recognize_component_blocks_while_ordinary_functions_do_not() {
    let body = "Column()\n  {\n    Text('x')\n  }";
    let render_sources = [
        (
            "struct build",
            format!("@Component\nstruct Page {{\n  build() {{\n    {body}\n  }}\n}}"),
        ),
        (
            "struct pageTransition",
            format!("@Component\nstruct Page {{\n  pageTransition() {{\n    {body}\n  }}\n}}"),
        ),
        (
            "@Builder function",
            format!("@Builder\nfunction render() {{\n  {body}\n}}"),
        ),
        (
            "@LocalBuilder function",
            format!("@LocalBuilder\nfunction render() {{\n  {body}\n}}"),
        ),
        (
            "@Builder exported function",
            format!("@Builder\nexport function render() {{\n  {body}\n}}"),
        ),
        (
            "@Builder struct method",
            format!(
                "@Component\nstruct Page {{\n  @Builder\n  item() {{\n    {body}\n  }}\n  build() {{}}\n}}"
            ),
        ),
        (
            "@Builder class method",
            format!("class Page {{\n  @Builder\n  item() {{\n    {body}\n  }}\n}}"),
        ),
    ];

    for (label, source) in render_sources {
        let parsed = parse(&source);
        assert_lossless(&source, &parsed);
        assert!(parsed.errors.is_empty(), "{label}: {:?}", parsed.errors);
        assert_eq!(
            node_texts(&parsed.green, SyntaxKind::EtsComponentExpression),
            [body],
            "{label}: the component node must span the call and its trailing block"
        );
    }

    // The same input in an ordinary function keeps ordinary expression
    // grammar: a call followed by a line-broken block is two sibling
    // statements, not a component expression.
    let ordinary = format!("function render() {{\n  {body}\n}}");
    let parsed = parse(&ordinary);
    assert_lossless(&ordinary, &parsed);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert!(
        node_texts(&parsed.green, SyntaxKind::EtsComponentExpression).is_empty(),
        "an ordinary function must not produce a component node"
    );
    assert!(
        node_texts(&parsed.green, SyntaxKind::CallExpression)
            .iter()
            .any(|text| text == "Column()"),
        "the call stays an ordinary call expression"
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BlockStatement),
        ["{\n    Text('x')\n  }"],
        "the newline-braced block stays a sibling block statement"
    );
}

#[test]
fn ui_callbacks_enter_rendering_contexts_and_ordinary_callbacks_reset_them() {
    let row_body = "Row()\n      {\n        Text(item)\n      }";
    let for_each = format!("ForEach(items, item => {{\n      {row_body}\n    }})");
    let lazy_for_each = format!("LazyForEach(source, item => {{\n      {row_body}\n    }})");
    let repeat_each = format!("Repeat(items).each(item => {{\n      {row_body}\n    }})");
    let repeat_template =
        format!("Repeat(items).template('card', item => {{\n      {row_body}\n    }})");

    for (label, statement) in [
        ("ForEach", &for_each),
        ("LazyForEach", &lazy_for_each),
        ("Repeat.each", &repeat_each),
        ("Repeat.template", &repeat_template),
    ] {
        let render = format!("@Component\nstruct Page {{\n  build() {{\n    {statement}\n  }}\n}}");
        let parsed = parse(&render);
        assert_lossless(&render, &parsed);
        assert!(parsed.errors.is_empty(), "{label}: {:?}", parsed.errors);
        assert_eq!(
            node_texts(&parsed.green, SyntaxKind::EtsComponentExpression),
            [row_body],
            "{label}: the UI callback body must keep the rendering context"
        );

        // Same callback input in an ordinary function: the callback is not a
        // UI callback there, so no component node appears.
        let ordinary = format!("function plain() {{\n  {statement}\n}}");
        let parsed = parse(&ordinary);
        assert_lossless(&ordinary, &parsed);
        assert!(
            parsed.errors.is_empty(),
            "{label} ordinary: {:?}",
            parsed.errors
        );
        assert!(
            node_texts(&parsed.green, SyntaxKind::EtsComponentExpression).is_empty(),
            "{label}: an ordinary function's callback must not enter ArkUI context"
        );
    }

    // An ordinary callback nested in a rendering context resets the context:
    // the `helper` arrow, `Repeat.key` callback, and `ForEach` first-argument
    // mapping arrow are ordinary expressions.
    let ordinary_callback = "Row()\n      {\n        Text('plain')\n      }";
    let source = format!(
        "@Component\nstruct Page {{\n  build() {{\n    helper(() => {{\n      {ordinary_callback}\n    }})\n    Repeat(items).key(item => {{\n      {ordinary_callback}\n      return item.id\n    }})\n    ForEach(items.map(item => {{\n      {ordinary_callback}\n      return item\n    }}), item => {{\n      {row_body}\n    }})\n  }}\n}}"
    );
    let parsed = parse(&source);
    assert_lossless(&source, &parsed);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::EtsComponentExpression),
        [row_body],
        "only the ForEach UI callback enters the rendering context"
    );
}

/// An object literal may be a UI callback argument, but its methods are
/// ordinary functions: they must consume the pending callback flag without
/// inheriting rendering syntax.
#[test]
fn object_literal_methods_clear_the_pending_ui_callback_context() {
    let source = "@Builder\nfunction render() {\n  ForEach(items, { m() { Row() { Text('x') } } })\n}\nexport function after() {}\n";
    let parsed = parse(source);
    assert_lossless(source, &parsed);
    assert!(
        node_texts(&parsed.green, SyntaxKind::EtsComponentExpression).is_empty(),
        "an object-literal method must not inherit the ForEach UI callback context"
    );
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    assert_eq!(parsed.errors[0].message, "';' expected.");
    assert!(
        node_texts(&parsed.green, SyntaxKind::CallExpression)
            .iter()
            .any(|text| text == "Row()")
    );
    assert!(
        node_texts(&parsed.green, SyntaxKind::BlockStatement)
            .iter()
            .any(|text| text == "{ Text('x') }"),
        "the same-line block stays an ordinary following statement"
    );
    assert!(
        contains_function_named(&parsed.green, "after"),
        "the following declaration survives"
    );
}

/// The canonical same-line `Column() { … }` shape is a component only where
/// the rendering context is active. The identical statement in an ordinary
/// function (or an ordinary callback) reports the missing `;` on `{` and
/// keeps the block as the following statement.
#[test]
fn same_line_component_blocks_pair_with_the_same_input_in_ordinary_functions() {
    let body = "Column() { Text('x') }";
    let render_sources = [
        (
            "build",
            format!("@Component\nstruct Page {{\n  build() {{\n    {body}\n  }}\n}}"),
        ),
        (
            "@Builder",
            format!("@Builder\nfunction render() {{\n  {body}\n}}"),
        ),
        (
            "@Styles does not block elements",
            format!("@Styles\nfunction style() {{\n  {body}\n}}"),
        ),
        (
            "@Extend does not block elements",
            format!("@Extend(Text)\nfunction extend() {{\n  {body}\n}}"),
        ),
    ];
    for (label, source) in render_sources {
        let parsed = parse(&source);
        assert_lossless(&source, &parsed);
        assert!(parsed.errors.is_empty(), "{label}: {:?}", parsed.errors);
        assert_eq!(
            node_texts(&parsed.green, SyntaxKind::EtsComponentExpression),
            [body],
            "{label}"
        );
    }
    let ordinary = format!("function render() {{\n  {body}\n}}");
    let parsed = parse(&ordinary);
    assert_lossless(&ordinary, &parsed);
    assert!(node_texts(&parsed.green, SyntaxKind::EtsComponentExpression).is_empty());
    let brace = ordinary.find('{').expect("function brace")
        + ordinary[ordinary.find('{').expect("function brace") + 1..]
            .find('{')
            .expect("block brace")
        + 1;
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    assert_eq!(parsed.errors[0].message, "';' expected.");
    assert_eq!(
        usize::from(parsed.errors[0].range.start()),
        brace,
        "the ASI failure anchors on the component-style block's `{{`"
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BlockStatement),
        ["{ Text('x') }"],
        "the brace still opens the following ordinary block statement"
    );

    let callback_body = "Row() { Text(item) }";
    for (label, render_statement, ordinary_statement) in [
        (
            "ForEach",
            format!("ForEach(items, item => {{ {callback_body} }})"),
            format!("ForEach(items, item => {{ {callback_body} }})"),
        ),
        (
            "Repeat.each",
            format!("Repeat(items).each(item => {{ {callback_body} }})"),
            format!("Repeat(items).each(item => {{ {callback_body} }})"),
        ),
    ] {
        let rendered =
            format!("@Component\nstruct Page {{\n  build() {{\n    {render_statement}\n  }}\n}}");
        let parsed = parse(&rendered);
        assert_lossless(&rendered, &parsed);
        assert!(parsed.errors.is_empty(), "{label}: {:?}", parsed.errors);
        assert_eq!(
            node_texts(&parsed.green, SyntaxKind::EtsComponentExpression),
            [callback_body],
            "{label}"
        );

        let ordinary = format!("function render() {{\n  {ordinary_statement}\n}}");
        let parsed = parse(&ordinary);
        assert_lossless(&ordinary, &parsed);
        assert!(
            node_texts(&parsed.green, SyntaxKind::EtsComponentExpression).is_empty(),
            "{label}: ordinary callback must not produce a component"
        );
        assert_eq!(parsed.errors.len(), 1, "{label}: {:?}", parsed.errors);
        assert_eq!(parsed.errors[0].message, "';' expected.");
    }
}

#[test]
fn generic_ui_callback_calls_keep_the_same_context_boundaries() {
    let row_body = "Row()\n      {\n        Text(item.label)\n      }";
    let calls = [
        format!("ForEach<Item>(items, item => {{\n      {row_body}\n    }})"),
        format!("LazyForEach<Item>(data, item => {{\n      {row_body}\n    }})"),
        format!("Repeat<Item>(items).each(item => {{\n      {row_body}\n    }})"),
        format!("Repeat<Item>(items).each<Item>(item => {{\n      {row_body}\n    }})"),
        format!("Repeat<Item>(items).template<Item>('card', item => {{\n      {row_body}\n    }})"),
        format!("Repeat<Item>(items).each?.(item => {{\n      {row_body}\n    }})"),
    ];
    let source = format!(
        "@Component\nstruct Page {{\n  build() {{\n    {}\n  }}\n}}",
        calls.join("\n    ")
    );
    let parsed = parse(&source);
    assert_lossless(&source, &parsed);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::EtsComponentExpression),
        [row_body, row_body, row_body, row_body, row_body, row_body]
    );

    let ordinary = format!("function plain() {{\n  {}\n}}", calls.join("\n  "));
    let parsed = parse(&ordinary);
    assert_lossless(&ordinary, &parsed);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert!(node_texts(&parsed.green, SyntaxKind::EtsComponentExpression).is_empty());
}

#[test]
fn leading_dot_chains_need_a_rendering_context() {
    let chain = ".fontSize(12).fontWeight(FontWeight.Bold)";
    for (label, source) in [
        (
            "@Styles function",
            format!("@Styles\nfunction styled() {{\n  {chain}\n}}"),
        ),
        (
            "@Styles struct method",
            format!(
                "@Component\nstruct Page {{\n  @Styles\n  styled() {{\n    {chain}\n  }}\n  build() {{}}\n}}"
            ),
        ),
        (
            "@Extend function",
            format!("@Extend(Text)\nfunction extended() {{\n  {chain}\n}}"),
        ),
        (
            "@AnimatableExtend function",
            format!("@AnimatableExtend(Text)\nfunction extended() {{\n  {chain}\n}}"),
        ),
    ] {
        let parsed = parse(&source);
        assert_lossless(&source, &parsed);
        assert!(parsed.errors.is_empty(), "{label}: {:?}", parsed.errors);
        assert_eq!(
            node_texts(&parsed.green, SyntaxKind::ExpressionStatement),
            [chain],
            "{label}: the leading-dot chain is one statement spanning the whole chain"
        );
    }

    let ordinary = format!("function plain() {{\n  {chain}\n}}");
    let parsed = parse(&ordinary);
    assert_lossless(&ordinary, &parsed);
    assert!(
        !parsed.errors.is_empty(),
        "ordinary leading dot must be rejected"
    );
    let first = &parsed.errors[0];
    assert_eq!(first.kind, Some(SyntaxErrorKind::ExpressionExpected));
    let dot = ordinary.find('.').expect("dot");
    assert_eq!(
        (
            usize::from(first.range.start()),
            usize::from(first.range.end())
        ),
        (dot, dot + 1),
        "the report anchors on the leading dot"
    );
    assert!(node_texts(&parsed.green, SyntaxKind::EtsComponentExpression).is_empty());

    // Object-literal leading-dot elements follow the same context rule.
    let object_body = "const o = { .width(100).height(20) };\n  return o;";
    let rendered =
        format!("@Builder\nfunction styled() {{\n  {object_body}\n}}\nfunction after() {{}}");
    let parsed = parse(&rendered);
    assert_lossless(&rendered, &parsed);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ObjectExpression),
        ["{ .width(100).height(20) }"]
    );
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("after"))
    );

    let ordinary = format!("function plain() {{\n  {object_body}\n}}\nfunction after() {{}}");
    let parsed = parse(&ordinary);
    assert_lossless(&ordinary, &parsed);
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    let first = &parsed.errors[0];
    assert_eq!(first.kind, Some(SyntaxErrorKind::UnexpectedToken));
    let dot = ordinary.find('.').expect("dot");
    assert_eq!(
        (
            usize::from(first.range.start()),
            usize::from(first.range.end())
        ),
        (dot, dot + 1)
    );
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("after")),
        "the following declaration must survive the rejected leading dot"
    );
}

// ---------------------------------------------------------- component spans

#[test]
fn component_node_spans_cover_pre_and_post_block_attribute_chains() {
    let source = "@Builder\nfunction page() {\n  Column().width(12) { Text('a') }.height(20).backgroundColor(Color.White)\n}";
    let parsed = parse(source);
    assert_lossless(source, &parsed);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    let expected = "Column().width(12) { Text('a') }.height(20).backgroundColor(Color.White)";
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::EtsComponentExpression),
        [expected]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BlockStatement),
        ["{ Text('a') }"]
    );

    // Leading and trailing chains written across lines stay in the same
    // component node; the trailing chain's comments/trivia remain lossless.
    let multiline = "@Component\nstruct Page {\n  build() {\n    Column() {\n      Text('a')\n    }\n    .width('100%')\n    .height('100%')\n  }\n}";
    let parsed = parse(multiline);
    assert_lossless(multiline, &parsed);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    let components = node_texts(&parsed.green, SyntaxKind::EtsComponentExpression);
    assert_eq!(components.len(), 1);
    assert!(
        components[0].starts_with("Column() {") && components[0].ends_with(".height('100%')"),
        "component span must include the trailing chain: {:?}",
        components[0]
    );
    let component =
        first_node(&parsed.green, SyntaxKind::EtsComponentExpression).expect("component node");
    assert_eq!(
        first_node(&component, SyntaxKind::BlockStatement)
            .expect("body block")
            .text(),
        "{\n      Text('a')\n    }",
        "the block node itself covers only the body braces"
    );

    // Same statement in an ordinary function: the call and block are separate
    // statements and no component node exists.
    let ordinary = "function page() {\n  Column().width(12)\n  {\n    Text('a')\n  }\n}";
    let parsed = parse(ordinary);
    assert_lossless(ordinary, &parsed);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert!(node_texts(&parsed.green, SyntaxKind::EtsComponentExpression).is_empty());
    assert!(
        node_texts(&parsed.green, SyntaxKind::CallExpression)
            .iter()
            .any(|text| text == "Column().width(12)")
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BlockStatement),
        ["{\n    Text('a')\n  }"]
    );
}

/// Only these ArkUI decorator shapes enable a rendering context: bare
/// `@Builder`, `@LocalBuilder` and `@Styles`, and call-form `@Extend(...)` /
/// `@AnimatableExtend(...)`. Call-form `@Builder()` and bare `@Extend` do
/// not, and ordinary functions/methods with no decorating or render-method
/// name never do.
#[test]
fn decorator_shapes_and_ordinary_named_methods_do_not_enable_rendering() {
    let body = "Column()\n  {\n    Text('x')\n  }";
    for (label, source) in [
        (
            "@Builder() call form",
            format!("@Builder()\nfunction render() {{\n  {body}\n}}"),
        ),
        (
            "bare @Extend",
            format!("@Extend\nfunction render() {{\n  {body}\n}}"),
        ),
        (
            "ordinary function named build",
            format!("function build() {{\n  {body}\n}}"),
        ),
        (
            "class method named build",
            format!("class Page {{\n  build() {{\n    {body}\n  }}\n}}"),
        ),
        (
            "struct helper method",
            format!("struct Page {{\n  helper() {{\n    {body}\n  }}\n  build() {{}}\n}}"),
        ),
    ] {
        let parsed = parse(&source);
        assert_lossless(&source, &parsed);
        assert!(parsed.errors.is_empty(), "{label}: {:?}", parsed.errors);
        assert!(
            node_texts(&parsed.green, SyntaxKind::EtsComponentExpression).is_empty(),
            "{label}: must not enable a rendering context"
        );
        assert!(
            node_texts(&parsed.green, SyntaxKind::CallExpression)
                .iter()
                .any(|text| text == "Column()"),
            "{label}: the call stays ordinary"
        );
    }

    for (label, source) in [
        (
            "@Builder() with leading dot",
            "@Builder()\nfunction render() {\n  .fontSize(12)\n}",
        ),
        (
            "bare @Extend with leading dot",
            "@Extend\nfunction render() {\n  .fontSize(12)\n}",
        ),
    ] {
        let parsed = parse(source);
        assert_lossless(source, &parsed);
        assert!(
            parsed
                .errors
                .iter()
                .any(|error| error.kind == Some(SyntaxErrorKind::ExpressionExpected)),
            "{label}: {:?}",
            parsed.errors
        );
        assert!(node_texts(&parsed.green, SyntaxKind::EtsComponentExpression).is_empty());
    }
}

// ------------------------------------------------------- delimiter recovery

/// Delete one delimiter from a verified clean rendering-context source, check
/// the following declaration survives recovery, then restore the exact bytes
/// and assert the clean baseline tree, diagnostics and outline come back.
#[test]
fn deleting_and_restoring_delimiters_keeps_the_following_declaration() {
    let struct_call_args = "@Component\nstruct Page {\n  build() {\n    Column({ space: 8 }) {\n      Text('x')\n    }\n  }\n}\nexport function after() {}\n";
    let struct_component_body = "@Component\nstruct Page {\n  build() {\n    Column() {\n      Text('x')\n    }\n  }\n}\nexport function after() {}\n";
    let builder_body = "@Builder\nfunction card() {\n  Column() {\n    Text('x')\n  }\n}\nexport function after() {}\n";
    let styles_chain = "@Styles\nfunction cardStyle() {\n  .width('100%').padding(12)\n}\nexport function after() {}\n";
    let extend_chain = "@Extend(Text)\nfunction emphasis() {\n  .fontSize(12).fontWeight(FontWeight.Bold)\n}\nexport function after() {}\n";
    let foreach_call = "@Component\nstruct Page {\n  build() {\n    ForEach(items, item => {\n      Text(item)\n    })\n  }\n}\nexport function after() {}\n";
    let foreach_callback = foreach_call;
    let repeat_each = "@Component\nstruct Page {\n  build() {\n    Repeat(items).each(item => {\n      Text(item)\n    })\n  }\n}\nexport function after() {}\n";
    let repeat_template = "@Component\nstruct Page {\n  build() {\n    Repeat(items).template('card', item => {\n      Text(item)\n    })\n  }\n}\nexport function after() {}\n";
    let object_leading_dot = "@Builder\nfunction styled() {\n  const o = { .width(10).height(20) };\n  return o;\n}\nexport function after() {}\n";

    let cases = [
        (
            "build component argument close",
            struct_call_args,
            "Column({ space: 8 })",
            "Column({ space: 8 }",
        ),
        (
            "build component body close",
            struct_component_body,
            "Text('x')\n    }",
            "Text('x')",
        ),
        (
            "Builder function body close",
            builder_body,
            "  }\n}\nexport",
            "  }\nexport",
        ),
        (
            "Styles leading-dot call close",
            styles_chain,
            ".width('100%')",
            ".width('100%'",
        ),
        (
            "Extend leading-dot call close",
            extend_chain,
            ".fontSize(12)",
            ".fontSize(12",
        ),
        ("ForEach call close", foreach_call, "    })\n", "    }\n"),
        (
            "ForEach callback body close",
            foreach_callback,
            "Text(item)\n    })",
            "Text(item)\n    )",
        ),
        (
            "Repeat.each call close",
            repeat_each,
            ".each(item => {\n      Text(item)\n    })",
            ".each(item => {\n      Text(item)\n    }",
        ),
        (
            "Repeat.template call close",
            repeat_template,
            "      Text(item)\n    })\n  }",
            "      Text(item)\n    }\n  }",
        ),
        (
            "object leading-dot call close",
            object_leading_dot,
            ".width(10)",
            ".width(10",
        ),
    ];

    for (label, valid, delete, replacement) in cases {
        assert!(valid.contains(delete), "{label}: pattern must exist");
        let baseline = parse(valid);
        assert_lossless(valid, &baseline);
        assert!(baseline.errors.is_empty(), "{label}: {:?}", baseline.errors);
        assert!(contains_function_named(&baseline.green, "after"));

        let mutated_text = valid.replacen(delete, replacement, 1);
        assert_ne!(mutated_text, valid, "{label}: mutation must change text");
        let mutated = parse(&mutated_text);
        assert_eq!(
            mutated.green.text(),
            mutated_text,
            "{label}: lossless recovery"
        );
        assert!(
            !mutated.errors.is_empty(),
            "{label}: deleting a delimiter must report: {mutated_text:?}"
        );
        assert!(
            contains_function_named(&mutated.green, "after"),
            "{label}: following declaration must survive recovery: {mutated_text:?}"
        );
        assert!(
            parsed_item_is_recoverable(&mutated, "after"),
            "{label}: the following declaration stays a reachable outline item"
        );

        let restored_text = mutated_text.replacen(replacement, delete, 1);
        assert_eq!(restored_text, valid, "{label}: restore the exact bytes");
        let restored = parse(&restored_text);
        assert_eq!(restored.green, baseline.green, "{label}: restored tree");
        assert_eq!(restored.errors, baseline.errors, "{label}: restored errors");
        assert_eq!(
            restored.module.items, baseline.module.items,
            "{label}: restored outline"
        );
    }
}

fn parsed_item_is_recoverable(parsed: &ParseOutput, name: &str) -> bool {
    fn walk(items: &[arkts_lsp::syntax::Item], name: &str) -> bool {
        items
            .iter()
            .any(|item| item.name.as_deref() == Some(name) || walk(&item.members, name))
    }
    walk(&parsed.module.items, name)
}

#[test]
fn line_broken_strong_declaration_bounds_attribute_chain_recovery() {
    let valid = "@Styles\nfunction f() {\n  .width('100%')\n  const next = 1;\n}\nexport function after() {}\n";
    let baseline = parse(valid);
    assert_lossless(valid, &baseline);
    assert!(baseline.errors.is_empty(), "{:?}", baseline.errors);

    let mutated_text = valid.replacen(".width('100%')", ".width('100%'", 1);
    let mutated = parse(&mutated_text);
    assert_lossless(&mutated_text, &mutated);
    let open = mutated_text.find(".width(").expect("attribute call") + ".width".len();
    let next = mutated_text.find("const next").expect("following const");
    let error = mutated
        .errors
        .iter()
        .find(|error| error.kind == Some(SyntaxErrorKind::MissingParen))
        .expect("missing closing delimiter");
    assert_eq!(error.message, "missing closing delimiter");
    assert_eq!(
        (
            usize::from(error.range.start()),
            usize::from(error.range.end())
        ),
        (open, next),
        "recovery stops at the line-broken strong declaration, not the enclosing brace"
    );
    assert!(
        parsed_item_is_recoverable(&mutated, "next"),
        "the line-broken const must survive as a declaration"
    );
    assert!(
        contains_function_named(&mutated.green, "after"),
        "the following export must survive"
    );
    assert!(parsed_item_is_recoverable(&mutated, "after"));

    let restored_text = mutated_text.replacen(".width('100%'", ".width('100%')", 1);
    assert_eq!(restored_text, valid);
    let restored = parse(&restored_text);
    assert_eq!(restored.green, baseline.green);
    assert_eq!(restored.errors, baseline.errors);
    assert_eq!(restored.module.items, baseline.module.items);
}

#[test]
fn incremental_reparse_matches_a_whole_file_parse_across_context_edits() {
    let cases = [
        (
            "builder function context stays in the standalone item parse",
            "@Builder\nfunction render() {\n  Column() { Text(label) }\n}\nfunction after() {}\n",
            "label",
            "title",
            true,
        ),
        (
            "ordinary function stays outside the rendering context",
            "function render() {\n  Column()\n  {\n    Text(label)\n  }\n}\nfunction after() {}\n",
            "label",
            "title",
            false,
        ),
        (
            "renaming build to an ordinary method removes the context",
            "@Component\nstruct Page {\n  build() {\n    Column()\n    {\n      Text(label)\n    }\n  }\n}\nfunction after() {}\n",
            "build",
            "helper",
            false,
        ),
    ];

    for (label, source, from, to, expect_component) in cases {
        let previous = parse(source);
        assert!(previous.errors.is_empty(), "{label}: {:?}", previous.errors);
        let start = source.find(from).expect("edit start");
        let edit = ByteEdit::new(
            arkts_lsp::text::TextRange::new(
                (start as u32).into(),
                ((start + from.len()) as u32).into(),
            ),
            to.to_string(),
        );
        let counters = IncrementalCounters::new();
        let outcome = reparse_after_edit(&counters, &previous, source, &edit, ParseConfig::arkts());
        let new_text = source.replacen(from, to, 1);
        let whole = parse(&new_text);
        assert_eq!(outcome.output.green.text(), new_text, "{label}");
        assert_eq!(outcome.output.errors, whole.errors, "{label}");
        assert_eq!(
            outcome.output.green, whole.green,
            "{label}: full tree equivalence"
        );
        assert_eq!(
            outcome.output.module.items, whole.module.items,
            "{label}: outline equivalence"
        );
        assert!(
            matches!(outcome.decision, ReparseDecision::Incremental { .. }),
            "{label}: context edits inside a clean top-level item reparse incrementally: {:?}",
            outcome.decision
        );
        let components = node_texts(&outcome.output.green, SyntaxKind::EtsComponentExpression);
        if expect_component {
            assert_eq!(components.len(), 1, "{label}: {components:?}");
        } else {
            assert!(components.is_empty(), "{label}: {components:?}");
        }
    }
}
