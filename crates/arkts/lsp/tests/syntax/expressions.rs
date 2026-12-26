use arkts_lsp::analysis::scope::{Scope, bind_parsed, binding_at, find_symbol};
use arkts_lsp::analysis::symbol::SymbolKind;
use arkts_lsp::syntax::{GreenElement, GreenNode, SyntaxKind, parse};
use arkts_lsp::text::{TextPosition, TextRange};
use arkts_lsp_test_support::parsing::assert_clean;
use arkts_lsp_test_support::parsing::node_texts;
use arkts_lsp_test_support::parsing::parse_arkts;
use arkts_lsp_test_support::parsing::root_child_kinds;
use arkts_lsp_test_support::parsing::syntax_errors;

fn first_node(root: &GreenNode, kind: SyntaxKind) -> Option<GreenNode> {
    if root.kind() == kind {
        return Some(root.clone());
    }
    root.children().into_iter().find_map(|child| match child {
        GreenElement::Node(child) => first_node(&child, kind),
        GreenElement::Token(_) => None,
    })
}

fn child_node_texts(node: &GreenNode) -> Vec<String> {
    node.children()
        .iter()
        .filter_map(|child| match child {
            GreenElement::Node(child) => Some(child.text()),
            GreenElement::Token(_) => None,
        })
        .collect()
}

#[test]
fn binary_precedence_builds_tighter_multiplication_child() {
    let tree = assert_clean("const value = a + b * c;");
    let binaries = node_texts(&tree, SyntaxKind::BinaryExpression);
    assert_eq!(binaries, ["a + b * c", "b * c"]);

    let tree = assert_clean("const value = a * b + c;");
    let binaries = node_texts(&tree, SyntaxKind::BinaryExpression);
    assert_eq!(binaries, ["a * b + c", "a * b"]);
}

#[test]
fn assignment_and_exponentiation_are_right_associative() {
    let tree = assert_clean("const value = a = b = c;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::AssignmentExpression),
        ["a = b = c", "b = c"]
    );

    let tree = assert_clean("const value = a ** b ** c;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::BinaryExpression),
        ["a ** b ** c", "b ** c"]
    );
}

#[test]
fn parentheses_prefixes_and_postfix_chains_have_structure() {
    let tree = assert_clean("const value = (a + b) * c;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ParenthesizedExpression),
        ["(a + b)"]
    );
    assert!(node_texts(&tree, SyntaxKind::BinaryExpression).contains(&"a + b".to_string()));

    let tree = assert_clean("const value = !-input;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::PrefixUnaryExpression),
        ["!-input", "-input"]
    );

    let tree = assert_clean("const value = model.items[index].format();");
    assert_eq!(
        node_texts(&tree, SyntaxKind::CallExpression),
        ["model.items[index].format()"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ElementAccessExpression),
        ["model.items[index]"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::MemberExpression),
        ["model.items[index].format", "model.items"]
    );
}

#[test]
fn missing_rhs_is_local_and_preserves_the_next_declaration() {
    let source = "const broken = 1 + ;\nconst after = ok();";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert!(!parsed.errors.is_empty());
    assert!(parsed.green.contains_node(SyntaxKind::Error));
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("after"))
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::CallExpression),
        ["ok()"]
    );
}

#[test]
fn conditional_nullish_optional_and_trivia_remain_lossless() {
    let tree = assert_clean("const value = ready ? first : fallback ? second : third;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        [
            "ready ? first : fallback ? second : third",
            "fallback ? second : third"
        ]
    );

    let source = "const title = model?.header?.title /* gap */ ??\n 'Untitled';";
    let tree = assert_clean(source);
    assert_eq!(tree.text(), source);
    assert_eq!(
        node_texts(&tree, SyntaxKind::OptionalChainExpression),
        ["model?.header?.title", "model?.header"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::BinaryExpression),
        ["model?.header?.title /* gap */ ??\n 'Untitled'"]
    );
}

#[test]
fn array_object_and_sequence_forms_do_not_break_following_declarations() {
    let source = "const values = [1, a + 2, { nested: true }];\nconst pair = (left, right);";
    let tree = assert_clean(source);
    assert_eq!(node_texts(&tree, SyntaxKind::ArrayExpression).len(), 1);
    assert_eq!(
        node_texts(&tree, SyntaxKind::ObjectExpression),
        ["{ nested: true }"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::SequenceExpression),
        ["left, right"]
    );
}

#[test]
fn field_initializers_use_the_shared_expression_grammar() {
    let source = "class Model {\n  value: number = left + right * scale;\n  label = source?.title ?? 'none';\n}";
    let tree = assert_clean(source);
    assert!(
        node_texts(&tree, SyntaxKind::BinaryExpression)
            .contains(&"left + right * scale".to_string())
    );
    assert!(node_texts(&tree, SyntaxKind::BinaryExpression).contains(&"right * scale".to_string()));
    assert_eq!(
        node_texts(&tree, SyntaxKind::OptionalChainExpression),
        ["source?.title"]
    );
}

/// Non-trivia direct token children of `node`, in order (the structured member
/// nodes keep their delimiters and prefix tokens as direct children).
fn direct_token_texts(node: &GreenNode) -> Vec<String> {
    node.children()
        .iter()
        .filter_map(|child| match child {
            GreenElement::Token(token) if !token.kind().is_trivia() => {
                Some(token.text().to_string())
            }
            _ => None,
        })
        .collect()
}

/// An object-literal `key: value` element is a `PropertyAssignment` whose key
/// is a direct token and whose **value is a child node** — the structure issue
///  replaces the flat token run with.
#[test]
fn object_literal_property_assignments_hold_their_value_as_a_child_node() {
    let tree = assert_clean("const o = { a: 1 };");
    let property = first_node(&tree, SyntaxKind::PropertyAssignment).expect("a property node");
    assert_eq!(property.text(), "a: 1");
    assert_eq!(direct_token_texts(&property), ["a", ":"]);
    assert_eq!(child_node_texts(&property), ["1"]);
}

/// A `{ key }` element is a `ShorthandPropertyAssignment` whose key token is a
/// direct child; the tolerated `{ key = default }` form keeps its default as a
/// child node.
#[test]
fn object_literal_shorthands_are_their_own_node() {
    let tree = assert_clean("const o = { a };");
    let shorthand = first_node(&tree, SyntaxKind::ShorthandPropertyAssignment).expect("shorthand");
    assert_eq!(shorthand.text(), "a");
    assert_eq!(direct_token_texts(&shorthand), ["a"]);
    assert!(child_node_texts(&shorthand).is_empty());

    let tree = assert_clean("const o = { a = 1 };");
    let shorthand = first_node(&tree, SyntaxKind::ShorthandPropertyAssignment).expect("default");
    assert_eq!(shorthand.text(), "a = 1");
    assert_eq!(child_node_texts(&shorthand), ["1"]);
}

/// A `[expr]: value` element is a `PropertyAssignment` whose first child is the
/// `ComputedPropertyName` node the expression grammar filled.
#[test]
fn a_computed_object_literal_key_is_a_computed_property_name_child() {
    let tree = assert_clean("const o = { [k]: 1 };");
    let property = first_node(&tree, SyntaxKind::PropertyAssignment).expect("a property node");
    assert_eq!(property.text(), "[k]: 1");
    assert_eq!(node_texts(&tree, SyntaxKind::ComputedPropertyName), ["[k]"]);
    assert_eq!(child_node_texts(&property), ["[k]", "1"]);
    let key = property
        .children()
        .iter()
        .find_map(|child| match child {
            GreenElement::Node(node) => Some(node),
            GreenElement::Token(_) => None,
        })
        .expect("the computed key node");
    assert_eq!(key.kind(), SyntaxKind::ComputedPropertyName);
}

/// Every method-element prefix — plain, accessor, `async`, generator, and their
/// computed-name forms — is a `FunctionDeclaration` whose leading modifier
/// token stays a direct child, and whose body is a real `BlockStatement` with
/// real statements.
#[test]
fn object_literal_methods_are_function_declarations_with_real_block_bodies() {
    for (source, modifier) in [
        ("const o = { m() { return 1; } };", None),
        ("const o = { get a() { return 1; } };", Some("get")),
        ("const o = { set a(v) { return 1; } };", Some("set")),
        ("const o = { async m() { return 1; } };", Some("async")),
        ("const o = { *m() { return 1; } };", Some("*")),
        ("const o = { async *m() { return 1; } };", Some("async")),
        ("const o = { async [k]() { return 1; } };", Some("async")),
    ] {
        let tree = assert_clean(source);
        let method = first_node(&tree, SyntaxKind::FunctionDeclaration)
            .unwrap_or_else(|| panic!("method node: {source}"));
        let first_token = direct_token_texts(&method).into_iter().next();
        assert_eq!(
            first_token.as_deref(),
            modifier.or(Some("m")),
            "the leading modifier token stays a direct child: {source}"
        );
        let body = first_node(&method, SyntaxKind::BlockStatement).expect("a real block body");
        assert!(
            first_node(&body, SyntaxKind::ReturnStatement).is_some(),
            "the body's statements are real nodes: {source}"
        );
    }

    // Return types, labels and `switch` cases inside a method body parse
    // through the ordinary statement grammar.
    for source in [
        "const o = { m(): number { return 1; } };",
        "const o = { m() { T: for (;;) { break T; } } };",
        "const o = { m() { switch (v) { case 1: break; } } };",
    ] {
        let tree = assert_clean(source);
        assert!(
            first_node(&tree, SyntaxKind::FunctionDeclaration).is_some(),
            "method node: {source}"
        );
    }

    // A computed method name is the computed key node, not a token.
    let tree = assert_clean("const o = { [k]() { return 1; } };");
    let method = first_node(&tree, SyntaxKind::FunctionDeclaration).expect("computed method");
    assert_eq!(child_node_texts(&method), ["[k]", "{ return 1; }"]);
    assert_eq!(
        node_texts(&method, SyntaxKind::ComputedPropertyName),
        ["[k]"]
    );
}

/// ArkUI's bodyless child `Name(args)` — a `(`/`<` head whose parameter list is
/// not followed by a body brace or a return type — is an ordinary
/// `CallExpression` directly under the object literal, never a method.
#[test]
fn a_bodyless_object_literal_child_is_a_call_expression_not_a_method() {
    let tree = assert_clean("const o = { f(1) };");
    assert_eq!(node_texts(&tree, SyntaxKind::CallExpression), ["f(1)"]);
    assert!(first_node(&tree, SyntaxKind::FunctionDeclaration).is_none());
    let object = first_node(&tree, SyntaxKind::ObjectExpression).expect("literal");
    assert_eq!(child_node_texts(&object), ["f(1)"]);
}

/// ArkUI's leading-dot attribute element stays on the token path of the object
/// node and keeps parsing with no diagnostic.
#[test]
fn an_arkui_leading_dot_element_stays_clean() {
    let tree =
        assert_clean("@Builder\nfunction styled() { const o = { .width(100).height(20) }; }");
    assert!(first_node(&tree, SyntaxKind::PropertyAssignment).is_none());
    assert_eq!(
        node_texts(&tree, SyntaxKind::ObjectExpression),
        ["{ .width(100).height(20) }"]
    );
}

/// `...expr` stays a `SpreadElement`, and a nested literal is the value child of
/// its property.
#[test]
fn object_literal_spreads_and_nested_literals_keep_their_own_structure() {
    let tree = assert_clean("const o = { a: { b: 1 }, ...rest };");
    assert_eq!(node_texts(&tree, SyntaxKind::SpreadElement), ["...rest"]);

    let property = first_node(&tree, SyntaxKind::PropertyAssignment).expect("outer property");
    assert_eq!(property.text(), "a: { b: 1 }");
    assert_eq!(child_node_texts(&property), ["{ b: 1 }"]);
    let nested = first_node(&property, SyntaxKind::ObjectExpression).expect("nested literal");
    assert_eq!(nested.kind(), SyntaxKind::ObjectExpression);
    assert_eq!(nested.text(), "{ b: 1 }");
}

/// An object literal's **first** member has no separator to miss, whatever its
/// name is — including the words the parser also reads as declarations.
///
/// `XComponent({ … })` and the ArkUI attribute chain put that first member on a
/// line of its own, so the literal's opening `{` is the only token before it.
/// The member-level recovery used to treat the following word as a declaration
/// swallowed by a still-open literal and reported TS 1005 `',' expected.` on a
/// perfectly good property name. The
/// real shapes from `sample-project`, whose `hvigor`
/// `assembleHap` builds these two modules cleanly, are the success case.
#[test]
fn an_arkui_object_argument_names_its_first_member_without_a_separator_report() {
    for (source, properties) in [
        (
            "@Component\nstruct Page {\n  build() {\n    Column() {\n      XComponent({\n        type: XComponentType.SURFACE,\n        controller: this.controller\n      })\n    }\n  }\n}",
            [
                "type: XComponentType.SURFACE",
                "controller: this.controller",
            ],
        ),
        (
            "Text('x')\n  .decoration({\n    type: TextDecorationType.LineThrough,\n    color: Color.Red\n  })",
            ["type: TextDecorationType.LineThrough", "color: Color.Red"],
        ),
    ] {
        let parsed = parse_arkts(source);
        assert_eq!(parsed.green.text(), source);
        assert!(parsed.errors.is_empty(), "{source}: {:?}", parsed.errors);
        assert_eq!(
            node_texts(&parsed.green, SyntaxKind::PropertyAssignment),
            properties,
            "{source}"
        );
    }
}

/// …and that holds for every declaration word, and for the same literal written
/// on one line or with explicit separators. The shorthand `{ type }` keeps its
/// own node.
#[test]
fn a_keyword_named_first_member_needs_no_separator_in_any_object_literal() {
    for member in [
        "type: 1",
        "interface: 1",
        "namespace: 1",
        "module: 1",
        "struct: 1",
        "const: 1",
        "let: 1",
        "var: 1",
        "function: 1",
        "import: 1",
        "export: 1",
        "class: 1",
        "enum: 1",
    ] {
        let source = format!("const o = {{\n  {member}\n}};");
        let parsed = parse_arkts(&source);
        assert!(parsed.errors.is_empty(), "{source}: {:?}", parsed.errors);
    }

    let parsed = parse_arkts("const o = {\n  type\n};");
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ShorthandPropertyAssignment),
        ["type"]
    );

    for source in [
        "const o = { type: 1, namespace: 2 };",
        "const o = {\n  type: 1,\n  controller: 2\n};",
        "const o = {\n  type: 1,\n  type: 2\n};",
    ] {
        let parsed = parse_arkts(source);
        assert!(parsed.errors.is_empty(), "{source}: {:?}", parsed.errors);
    }
}

/// Once the literal *has* read a member, the boundary anchor and the member
/// recovery are unchanged: the declaration word still marks the missing
/// separator, and the recovered run keeps its exact `:` / `,` / `}` anchors.
#[test]
fn a_swallowed_declaration_after_a_member_still_anchors_the_missing_separator() {
    let parsed = parse_arkts("const v = { a: 1\nconst after = 3; }");
    assert_eq!(
        syntax_errors(&parsed),
        [
            "LexCommaExpected 17..22 ',' expected.",
            "LexTokenExpected 23..28 ':' expected.",
            "LexCommaExpected 32..33 ',' expected.",
        ]
    );

    let parsed = parse_arkts("const v = { a: 1,\nconst after = 3; }");
    assert_eq!(
        syntax_errors(&parsed),
        [
            "LexTokenExpected 24..29 ':' expected.",
            "LexCommaExpected 33..34 ',' expected.",
        ]
    );

    let parsed = parse_arkts("const value = { key: 1;\nconst after = 3;");
    // The committed `expr-unclosed-object` baseline (0:22, 1:6..1:11,
    // 1:15..1:16, 1:16..1:16) in byte offsets.
    assert_eq!(
        syntax_errors(&parsed),
        [
            "LexCommaExpected 22..23 ',' expected.",
            "LexTokenExpected 30..35 ':' expected.",
            "LexCommaExpected 39..40 ',' expected.",
            "LexTokenExpected 40..40 '}' expected.",
        ]
    );
}

/// The first member's own value is still a real production: a missing `)` or a
/// missing `}` keeps its diagnostic, and the literal is still lossless.
#[test]
fn a_keyword_named_first_member_keeps_the_diagnostics_inside_its_value() {
    let parsed = parse_arkts("const o = {\n  type: (1\n};");
    assert_eq!(parsed.green.text(), "const o = {\n  type: (1\n};");
    assert_eq!(
        syntax_errors(&parsed),
        ["LexTokenExpected 23..24 ')' expected."]
    );

    let parsed = parse_arkts("const o = {\n  type: 1");
    assert_eq!(
        syntax_errors(&parsed),
        ["LexTokenExpected 21..21 '}' expected."]
    );
}

#[test]
fn parameter_defaults_use_the_shared_expression_grammar() {
    let source = "function select(value = left + right * scale, fallback = source?.value) {}";
    let tree = assert_clean(source);
    assert!(
        node_texts(&tree, SyntaxKind::BinaryExpression)
            .contains(&"left + right * scale".to_string())
    );
    assert!(node_texts(&tree, SyntaxKind::BinaryExpression).contains(&"right * scale".to_string()));
    assert_eq!(
        node_texts(&tree, SyntaxKind::OptionalChainExpression),
        ["source?.value"]
    );
}

#[test]
fn field_and_parameter_initializers_support_new_and_typed_arrows() {
    let source = "class Factory { value = new Model(); }\nfunction map(fn = (value: number) => value + 1) {}";
    let tree = assert_clean(source);
    assert_eq!(
        node_texts(&tree, SyntaxKind::NewExpression),
        ["new Model()"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["(value: number) => value + 1"]
    );
}

#[test]
fn new_template_and_simple_arrow_expressions_have_native_nodes() {
    let source = "const model = new Model(input).child;\nconst label = `name: ${model.name}, ${count + 1}`;\nconst add = (left, right) => left + right;";
    let tree = assert_clean(source);
    assert_eq!(
        node_texts(&tree, SyntaxKind::NewExpression),
        ["new Model(input)"]
    );
    assert!(
        node_texts(&tree, SyntaxKind::MemberExpression)
            .contains(&"new Model(input).child".to_string())
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::TemplateExpression),
        ["`name: ${model.name}, ${count + 1}`"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["(left, right) => left + right"]
    );
}

#[test]
fn arrow_expression_supports_block_and_right_associative_bodies() {
    let source = "const nested = left => right => left + right;\nconst action = () => { return nested(1)(2); };";
    let tree = assert_clean(source);
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        [
            "left => right => left + right",
            "right => left + right",
            "() => { return nested(1)(2); }"
        ]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::BlockStatement),
        ["{ return nested(1)(2); }"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ReturnStatement),
        ["return nested(1)(2);"]
    );
}

#[test]
fn arrow_block_bodies_use_the_statement_grammar() {
    let source = "const run = (ready: boolean): void => { if (ready) { work(); } else { throw failure; } try { finish(); } finally { cleanup(); } };";
    let tree = assert_clean(source);

    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression).len(),
        1
    );
    assert_eq!(node_texts(&tree, SyntaxKind::IfStatement).len(), 1);
    assert_eq!(
        node_texts(&tree, SyntaxKind::ThrowStatement),
        ["throw failure;"]
    );
    assert_eq!(node_texts(&tree, SyntaxKind::TryStatement).len(), 1);
    assert_eq!(node_texts(&tree, SyntaxKind::FinallyClause).len(), 1);
}

#[test]
fn missing_arrow_body_brace_recovers_at_module_only_declaration() {
    let source = "const broken = () => { return value;\nexport const after = value;";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source);
    assert!(parsed.errors.iter().any(|error| {
        error.kind == Some(arkts_lsp::syntax::error::SyntaxErrorKind::MissingBrace)
    }));
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("after") && item.is_export)
    );
}

#[test]
fn missing_new_target_and_arrow_body_recover_at_the_next_declaration() {
    for source in [
        "const broken = new;\nconst after = ready;",
        "const broken = value =>;\nconst after = ready;",
    ] {
        let parsed = parse(source);
        assert_eq!(parsed.green.text(), source);
        assert!(!parsed.errors.is_empty(), "source: {source}");
        assert!(parsed.green.contains_node(SyntaxKind::Error));
        assert!(
            parsed
                .module
                .items
                .iter()
                .any(|item| item.name.as_deref() == Some("after")),
            "source: {source}"
        );
    }
}

#[test]
fn a_conditional_group_inside_a_construction_is_not_an_arrow_parameter_list() {
    // `new (c ? (d ? A : B) : C)()`: the inner group's `)` is followed by the
    // outer conditional's `:`, which used to be read as a return-type
    // annotation on an arrow parameter list (`(d ? A : B)` → `(A: B)`).
    let source = "const x = new (c ? (d ? A : B) : C)();";
    let tree = assert_clean(source);
    assert_eq!(
        node_texts(&tree, SyntaxKind::ParenthesizedExpression),
        ["(c ? (d ? A : B) : C)", "(d ? A : B)"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["c ? (d ? A : B) : C", "d ? A : B"]
    );
    assert!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression).is_empty(),
        "a conditional group must not become an arrow parameter list"
    );
}

#[test]
fn a_conditional_branch_that_is_an_arrow_leaves_the_groups_as_expressions() {
    // Boundary: the enclosing conditional's `:` is followed by a genuine
    // arrow (`x => y`); the inner group must still not absorb that `=>`.
    // The arrow is the conditional's false branch: the reference reads a false
    // branch as an `AssignmentExpression`, so the conditional spans
    // `c? (d? A: B): x => y` and `x => y` sits inside it.
    let source = "const f = c ? (d ? A : B) : x => y;";
    let tree = assert_clean(source);
    assert_eq!(
        node_texts(&tree, SyntaxKind::ParenthesizedExpression),
        ["(d ? A : B)"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["c ? (d ? A : B) : x => y", "d ? A : B"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["x => y"],
        "the arrow binds inside the conditional's false branch"
    );
    let conditional = first_node(&tree, SyntaxKind::ConditionalExpression)
        .expect("the statement is one conditional expression");
    assert_eq!(
        root_child_kinds(&conditional),
        [
            SyntaxKind::IdentifierExpression,
            SyntaxKind::ParenthesizedExpression,
            SyntaxKind::ArrowFunctionExpression,
        ],
        "the group is the true branch, the arrow the false branch"
    );
}

#[test]
fn a_conditional_false_branch_binds_a_bare_arrow_inside_the_conditional() {
    // Success: the reference reads a conditional's false branch as
    // an `AssignmentExpression`, so the bare arrows below are that branch —
    // `c ? b : (y => z)` — instead of taking the whole conditional as their
    // single parameter (`(c? b: y) => z`, the pre- reading). Both sources
    // are diagnostic-free in the reference parser.
    for (source, conditional_text, arrow) in [
        ("const f = c ? b : y => z;", "c ? b : y => z", "y => z"),
        ("const f = c ? d : e => f;", "c ? d : e => f", "e => f"),
    ] {
        let tree = assert_clean(source);
        let conditional = first_node(&tree, SyntaxKind::ConditionalExpression)
            .expect("the statement is one conditional expression");
        assert_eq!(
            conditional.text(),
            conditional_text,
            "{source}: the conditional spans its false branch"
        );
        assert_eq!(
            root_child_kinds(&conditional),
            [
                SyntaxKind::IdentifierExpression,
                SyntaxKind::IdentifierExpression,
                SyntaxKind::ArrowFunctionExpression,
            ],
            "{source}: the arrow is the conditional's false branch"
        );
        assert_eq!(
            node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
            [arrow],
            "{source}"
        );
    }
}

#[test]
fn a_conditional_false_branch_reads_the_assignment_level() {
    // Boundary: the false branch is the reference's `AssignmentExpression`
    // position, so an assignment and the right-associative conditional spine
    // stay inside it, an annotated or generic arrow keeps its header, and the
    // arrow's own body takes the conditional it contains. A comma still ends
    // the branch (its binding power stays below the assignment level).
    let tree = assert_clean("const f = c ? b : y = z;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["c ? b : y = z"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::AssignmentExpression),
        ["y = z"]
    );

    let tree = assert_clean("const f = a ? b : c ? d : e => f;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["a ? b : c ? d : e => f", "c ? d : e => f"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["e => f"]
    );

    // Both branches may be bare arrows and the conditional still owns both.
    let tree = assert_clean("const f = c ? y => z : y => z;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["y => z", "y => z"]
    );
    let conditional = first_node(&tree, SyntaxKind::ConditionalExpression)
        .expect("the statement is one conditional expression");
    assert_eq!(conditional.text(), "c ? y => z : y => z");

    // The true branch's arrow classification is untouched.
    let tree = assert_clean("const f = c ? y => z : b;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["y => z"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["c ? y => z : b"]
    );

    let tree = assert_clean("const f = c ? b : (y): T => z;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["(y): T => z"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["c ? b : (y): T => z"]
    );

    let tree = assert_clean("const f = c ? b : <T>(y: T): T => y;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["<T>(y: T): T => y"]
    );

    // The arrow body is its own assignment-level expression, so the nested
    // conditional belongs to the arrow, not to the enclosing conditional.
    let tree = assert_clean("const f = c ? b : y => z ? w : v;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["c ? b : y => z ? w : v", "z ? w : v"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["y => z ? w : v"]
    );
    let arrow = first_node(&tree, SyntaxKind::ArrowFunctionExpression).expect("the arrow");
    assert_eq!(
        root_child_kinds(&arrow),
        [
            SyntaxKind::IdentifierExpression,
            SyntaxKind::ConditionalExpression,
        ],
        "the arrow's body holds the nested conditional"
    );

    // A comma is below the assignment level: the declarator separator still
    // ends the conditional and the next declarator stays a sibling.
    let tree = assert_clean("const f = c ? b : y => z, d;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["c ? b : y => z"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["y => z"]
    );

    // The false branch nested in a true branch (and inside a call argument)
    // still binds its own arrow.
    let tree = assert_clean("const f = a ? c ? b : y => z : d;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["a ? c ? b : y => z : d", "c ? b : y => z"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["y => z"]
    );

    let tree = assert_clean("call(c ? b : y => z);");
    assert_eq!(
        node_texts(&tree, SyntaxKind::CallExpression),
        ["call(c ? b : y => z)"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["y => z"]
    );
}

/// Failure/regression: the reference reads a conditional's **true**
/// branch with `parseAssignmentExpressionOrHigher` too
/// (`parseConditionalExpressionRest` uses it for both branches), so a comma
/// ends the branch instead of being folded into a `SequenceExpression`.
///
/// DevEco 26.0.0.851 custom TypeScript (`compilerSha256=a5edb97f…d514`,
/// `packageVersion=4.9.5-h1.AllScenario.devecostudio.r578`) answers
/// `const f = c ? y, z : b;` with one TS 1005 **"':' expected."** anchored one
/// character wide on the comma — the conditional's own `:` is what is missing —
/// and ends the conditional at `c ? y`; `z : b` then re-enters the declarator
/// list as its second declarator, `z` with the type annotation `: b`. The
/// message carries a **colon**, not a comma; see
/// `recovery_emissions_match_deveco_codes_ranges_and_messages` for the
/// committed reference pin.
#[test]
fn a_conditional_true_branch_comma_ends_the_branch_with_ts1005() {
    use arkts_lsp::analysis::diagnostics::DiagnosticCode;
    use arkts_lsp::features::diagnostics::stages::syntax_diagnostics;

    let source = "const f = c ? y, z : b;";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(
        syntax_errors(&parsed),
        ["LexTokenExpected 15..16 ':' expected."],
        "one report, on the comma, not a silent SequenceExpression"
    );
    assert_eq!(&source[15..16], ",");
    assert_eq!(
        syntax_diagnostics(&parsed.errors)
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect::<Vec<_>>(),
        [DiagnosticCode::LexCommaExpected],
        "TS 1005"
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ConditionalExpression),
        ["c ? y"],
        "the conditional ends at the comma"
    );
    assert!(
        node_texts(&parsed.green, SyntaxKind::SequenceExpression).is_empty(),
        "the true branch must not fold the comma into a sequence"
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::VariableDeclarator),
        ["f = c ? y", "z : b"],
        "the reference re-enters the declarator list at `z : b`"
    );

    // Without the trailing `: b` the comma still ends the branch and the next
    // declarator is `z` alone; the same single TS 1005 is the only report.
    let source = "const f = c ? y, z;";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert_eq!(
        syntax_errors(&parsed),
        ["LexTokenExpected 15..16 ':' expected."]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::VariableDeclarator),
        ["f = c ? y", "z"]
    );

    // The same boundary for an arrow branch: `(a) => a` is the reference's
    // assignment-level branch, the comma ends it, and the missing `:` is
    // reported on that comma.
    let source = "const f = c ? (a) => a, z : b;";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert_eq!(
        syntax_errors(&parsed),
        ["LexTokenExpected 22..23 ':' expected."]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ConditionalExpression),
        ["c ? (a) => a"]
    );

    // A nested conditional's true branch is at the same level, so the inner
    // conditional also stops at the comma and the outer `:` is what is missing.
    let source = "const f = a ? b ? c, d : e : g;";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert_eq!(
        syntax_errors(&parsed),
        [
            "LexTokenExpected 19..20 ':' expected.",
            "LexCommaExpected 27..28 ',' expected."
        ]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ConditionalExpression),
        ["a ? b ? c", "b ? c"]
    );
}

/// The contrast that keeps the fix from being a global comma ban (
/// risk): the parenthesized group and the false-branch comma are
/// diagnostic-free, and an ordinary comma expression outside a branch is still
/// read as a `SequenceExpression`.
#[test]
fn a_conditional_comma_is_not_globally_forbidden() {
    // Success: the group re-enters the expression grammar at power `0`, so
    // `(y, z)` is a `SequenceExpression` inside it — exactly the branch the
    // reference accepts.
    let tree = assert_clean("const f = c ? (y, z) : b;");
    assert_eq!(node_texts(&tree, SyntaxKind::SequenceExpression), ["y, z"]);
    assert_eq!(
        node_texts(&tree, SyntaxKind::ParenthesizedExpression),
        ["(y, z)"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["c ? (y, z) : b"]
    );

    // The false branch is unchanged: the comma ends it and the next token
    // re-enters the declarator list.
    let tree = assert_clean("const f = c ? y : z, w;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["c ? y : z"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::VariableDeclarator),
        ["f = c ? y : z", "w"]
    );

    // A comma expression in statement-expression position keeps its
    // `SequenceExpression`; only the conditional's own branch stopped consuming
    // the comma.
    let tree = assert_clean("a, b, c;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::SequenceExpression),
        ["a, b, c", "a, b"]
    );

    // The statement-level form still reads the trailing comma run as the
    // sequence's own operator after the conditional's branch stopped: the
    // reference reports the same two TS 1005s (probe
    // `expr-conditional-true-comma`) and reads `c ? y , z` as one comma
    // expression, so the comma expression stays available.
    let source = "c ? y, z : b;";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert_eq!(
        syntax_errors(&parsed),
        [
            "LexTokenExpected 5..6 ':' expected.",
            "LexTokenExpected 9..10 ';' expected."
        ]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::SequenceExpression),
        ["c ? y, z"]
    );
}

/// Success/boundary: the true branch still owns the assignment
/// level, the right-associative conditional spine and the arrow forms, so
/// reading it below a comma only removed the comma fold.
#[test]
fn a_conditional_true_branch_keeps_the_assignment_level_forms() {
    let tree = assert_clean("const f = c ? y = z : b;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["c ? y = z : b"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::AssignmentExpression),
        ["y = z"]
    );

    let tree = assert_clean("const f = a ? b ? c : d : e;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["a ? b ? c : d : e", "b ? c : d"]
    );

    let tree = assert_clean("const f = c ? y => z : b;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["y => z"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["c ? y => z : b"]
    );
}

#[test]
fn a_conditional_false_branch_arrow_binds_only_its_own_parameter() {
    // Failure/regression: while the arrow took the whole
    // conditional as its parameter, the binder opened an arrow scope over
    // `c ? b : y` and bound the conditional's constituents as that arrow's
    // parameter, shadowing the module `c` and `b`. The arrow's only parameter
    // is its own `y`; the conditional's constituents stay module bindings.
    let source = "const c = 1;\nconst b = 2;\nconst f = c ? b : y => z;";
    let scope = bind_parsed(&parse(source));
    assert_eq!(parameter_names(&scope), ["y"], "{:?}", scope.child_scopes);
    assert_eq!(scope.child_scopes.len(), 1, "{:?}", scope.child_scopes);
    for name in ["c", "b"] {
        let symbol = find_symbol(&scope, name).expect("the module const stays bound");
        assert_eq!(symbol.kind, SymbolKind::Const, "{name}");
    }
    let parameter = binding_at(
        &scope,
        TextPosition::new(source.find("y =>").expect("the arrow parameter") as u32),
    )
    .expect("the arrow's parameter token");
    assert_eq!(parameter.kind, SymbolKind::Parameter);
}

#[test]
fn a_false_branch_arrow_before_a_stray_colon_keeps_local_recovery() {
    use arkts_lsp::syntax::error::SyntaxErrorKind;

    // Failure: `c ? b : x => y : z` has one colon too many. The false branch is
    // still the arrow, the conditional ends after it, and the stray `: z` is
    // the reference's TS 1005 "',' expected." recovery. The CST stays lossless,
    // the diagnostic is not suppressed, and the recovery invents no second
    // parameter list for the conditional (its only arrow parameter is `x`).
    let source = "const f = c ? b : x => y : z;";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ConditionalExpression),
        ["c ? b : x => y"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ArrowFunctionExpression),
        ["x => y"]
    );
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    assert_eq!(
        parsed.errors[0].kind,
        Some(SyntaxErrorKind::LexCommaExpected)
    );
    assert_eq!(parsed.errors[0].message, "',' expected.");

    let scope = bind_parsed(&parsed);
    assert_eq!(parameter_names(&scope), ["x"], "{:?}", scope.child_scopes);
}

#[test]
fn typed_arrow_headers_keep_their_arrow_classification() {
    // Success + boundary: a parameter list with a return-type annotation, a
    // return type that itself contains `=>`, a generic arrow, a plain
    // parameter list, and a parenthesized arrow whose group is not a header.
    let source = concat!(
        "const typed = (value: number): number => value;\n",
        "const fn = (): (x: number) => void => x => {};\n",
        "const generic = <T>(value: T): T => value;\n",
        "const plain = (value) => value;\n",
        "const wrapped = ((value: number): number => value);\n",
    );
    let tree = assert_clean(source);
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        [
            "(value: number): number => value",
            "(): (x: number) => void => x => {}",
            "x => {}",
            "<T>(value: T): T => value",
            "(value) => value",
            "(value: number): number => value",
        ]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ParenthesizedExpression),
        ["((value: number): number => value)"]
    );
}

#[test]
fn a_return_type_look_alike_without_an_arrow_stays_parenthesized() {
    // Failure: `) : T` with no `=>` is a conservative non-arrow. The group
    // stays an expression and no arrow node is invented for it.
    let source = "const bad = (a): number;";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ParenthesizedExpression),
        ["(a)"]
    );
    assert!(
        node_texts(&parsed.green, SyntaxKind::ArrowFunctionExpression).is_empty(),
        "a return-type annotation without `=>` is not an arrow header"
    );
    assert!(
        !parsed.errors.is_empty(),
        "the illegal form is still reported"
    );
}

#[test]
fn conditional_expression_branches_may_be_arrows() {
    // The inline conditional form: each branch's group is directly followed
    // by `=>`, so both stay arrows while the conditional itself is unchanged.
    let tree = assert_clean("const cond = ready ? (a) => a : (b) => b;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["ready ? (a) => a : (b) => b"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["(a) => a", "(b) => b"]
    );
}

#[test]
fn a_conditional_true_branch_group_is_not_an_arrow_parameter_list() {
    // `(a)` is a well-formed parameter list and the statement still
    // holds an `=>` (`x => y`), so the tail search used to read the
    // conditional's `:` as `(a)`'s return-type annotation. The `:` that closes
    // a true branch belongs to the conditional, so the group's arrow evidence
    // has to be its own: without a directly following `=>` it stays a
    // parenthesized expression, and the arrow that follows the `:` is the
    // false branch — `c? (a): (x => y)` in the reference ( moved
    // that arrow inside the conditional).
    let tree = assert_clean("const f = c ? (a) : x => y;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ParenthesizedExpression),
        ["(a)"]
    );
    let conditional = first_node(&tree, SyntaxKind::ConditionalExpression)
        .expect("the statement is one conditional expression");
    assert_eq!(conditional.text(), "c ? (a) : x => y");
    assert_eq!(
        root_child_kinds(&conditional),
        [
            SyntaxKind::IdentifierExpression,
            SyntaxKind::ParenthesizedExpression,
            SyntaxKind::ArrowFunctionExpression,
        ],
        "`(a)` is the conditional's true branch, `x => y` its false branch"
    );
    let group = first_node(&tree, SyntaxKind::ParenthesizedExpression)
        .expect("the true branch is a parenthesized group");
    assert_eq!(
        root_child_kinds(&group),
        [SyntaxKind::IdentifierExpression],
        "the group holds an expression, not a parameter list"
    );
    assert!(
        node_texts(&tree, SyntaxKind::TypeAnnotation).is_empty(),
        "no pseudo return-type annotation is attached to the group"
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["x => y"],
        "the only arrow is the genuine false branch, not a pseudo header"
    );
    assert!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression)
            .iter()
            .all(|arrow| !arrow.starts_with("(a)")),
        "no pseudo arrow header or function body starts at the group"
    );
}

#[test]
fn conditional_branches_that_are_genuine_arrows_stay_arrows() {
    // Boundary: the annotation ban applies only where the conditional owns the
    // `:`. A branch whose group is directly followed by `=>` is still an arrow,
    // and an annotated arrow is untouched in the false branch and everywhere
    // nested inside the true branch (a wrapping group, a call argument) — the
    // restriction is not inherited by those inner positions.
    let tree = assert_clean("const f = c ? (a) => b : d;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["(a) => b"]
    );

    let tree = assert_clean("const f = c ? d : (a) => b;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["(a) => b"]
    );

    let tree = assert_clean("const f = c ? d : (a): T => b;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["(a): T => b"]
    );

    let tree = assert_clean("const f = c ? ((a): T => b) : d;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["(a): T => b"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ParenthesizedExpression),
        ["((a): T => b)"]
    );

    let tree = assert_clean("const f = c ? g((a): T => b) : d;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["(a): T => b"]
    );

    let tree = assert_clean("const f = c ? [(a): T => b] : d;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["(a): T => b"]
    );
}

#[test]
fn generic_arrow_branches_keep_their_classification() {
    // Boundary: the generic arrow form is a different prefix production and
    // keeps its classification in both branches.
    let tree = assert_clean("const f = c ? <T>(v: T): T => v : d;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["<T>(v: T): T => v"]
    );

    let tree = assert_clean("const f = c ? d : <T>(v: T): T => v;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["<T>(v: T): T => v"]
    );
}

#[test]
fn nested_conditional_true_branches_are_not_arrow_parameter_lists() {
    // Boundary: the reservation follows the conditional spine. A conditional
    // nested in a true branch owns its own `:`, so the groups there stay
    // expressions too, and the switch back to the false branch re-allows the
    // annotation reading. The arrow each spine ends with is the innermost
    // false branch, so every conditional here spans it.
    let tree = assert_clean("const f = a ? (b) : c ? (d) : e => g;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ParenthesizedExpression),
        ["(b)", "(d)"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["a ? (b) : c ? (d) : e => g", "c ? (d) : e => g"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["e => g"]
    );
    assert!(node_texts(&tree, SyntaxKind::TypeAnnotation).is_empty());

    let tree = assert_clean("const f = a ? b : c ? (d) : e => g;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ParenthesizedExpression),
        ["(d)"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["a ? b : c ? (d) : e => g", "c ? (d) : e => g"]
    );

    let tree = assert_clean("const f = a ? b ? (c) : d : e => g;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ParenthesizedExpression),
        ["(c)"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["a ? b ? (c) : d : e => g", "b ? (c) : d"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["e => g"]
    );
}

#[test]
fn a_conditional_group_does_not_absorb_an_outer_arrow() {
    // Boundary: the only `=>` after the group belongs to the enclosing arrow
    // (the conditional sits in a parameter default's expression), so the group
    // must not read it — while the outer arrow is still recognised.
    let tree = assert_clean("const f = (p = c ? (a) : b) => d;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["(p = c ? (a) : b) => d"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["c ? (a) : b"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ParenthesizedExpression),
        ["(a)"]
    );

    let tree = assert_clean("const f = (a): R => c ? (b) : d;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["(a): R => c ? (b) : d"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ParenthesizedExpression),
        ["(b)"]
    );
}

#[test]
fn an_annotated_arrow_in_a_conditional_true_branch_keeps_its_annotation() {
    // Boundary (reference `typescript.js` 4.9.5-h1.AllScenario.devecostudio.r578,
    // zero parse diagnostics for every source here): the true branch may read
    // its own return-type annotation while the conditional still closes with
    // its own `:` afterwards. `c ? (a): T => b : d` is the annotated arrow
    // `(a): T => b` followed by `: d`, in both the tight and the spaced form,
    // and the same holds one conditional deeper.
    let tree = assert_clean("const f = c ? (a): T => b : d;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["(a): T => b"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["c ? (a): T => b : d"]
    );
    assert!(node_texts(&tree, SyntaxKind::ParenthesizedExpression).is_empty());

    let tree = assert_clean("const f = c ? (a) : T => b : d;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["(a) : T => b"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["c ? (a) : T => b : d"]
    );

    let tree = assert_clean("const f = c ? d ? (b): T => e : f : g;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["(b): T => e"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["c ? d ? (b): T => e : f : g", "d ? (b): T => e : f"]
    );

    // The annotated arrow's body is an assignment-level expression, so its own
    // conditional stays inside the arrow and the outer `: z` still closes the
    // enclosing conditional (reference: `ArrowFunction (a): T => b ? x : y`).
    let tree = assert_clean("const f = c ? (a): T => b ? x : y : z;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["(a): T => b ? x : y"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["c ? (a): T => b ? x : y : z", "b ? x : y"]
    );
}

#[test]
fn a_true_branch_group_falls_back_when_the_conditional_cannot_close() {
    // Failure/fallback path: here the annotated-arrow reading consumes the
    // only `:`, so the conditional could not close itself. The reference then
    // reads `(a)` as an ordinary parenthesized expression and lets the
    // conditional own the colon (`c ? (a) : (x => y)` /
    // `c ? (a) : (T => b), d`); both sources stay diagnostic-free, the group
    // gains no parameter list and no return-type annotation, and the arrow
    // after the colon is the conditional's false branch.
    let tree = assert_clean("const f = c ? (a): x => y;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ParenthesizedExpression),
        ["(a)"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["c ? (a): x => y"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["x => y"],
        "the genuine arrow is the false branch, not the group's annotation"
    );
    assert!(
        node_texts(&tree, SyntaxKind::TypeAnnotation).is_empty(),
        "the group owns no pseudo return-type annotation"
    );

    let tree = assert_clean("const f = c ? (a): T => b, d;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ParenthesizedExpression),
        ["(a)"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["c ? (a): T => b"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["T => b"],
        "the false branch is the bare arrow the fallback left to it"
    );
    assert!(node_texts(&tree, SyntaxKind::TypeAnnotation).is_empty());
}

#[test]
fn a_chain_of_fallback_true_branches_parses_each_level_once() {
    // Every level of this chain is the fallback shape: the annotated reading of
    // `(a_i)` would consume that conditional's only `:`. Re-deciding each
    // nested conditional while re-reading the branch doubles the work per
    // level — this 20-level chain took ~10 s before the decision was memoized
    // and is now under a millisecond, and it stays clean either way.
    let mut source = String::from("const f = ");
    for index in 0..20 {
        source.push_str(&format!("c{index} ? (a{index}): x{index} => "));
    }
    source.push_str("y;");
    let tree = assert_clean(&source);
    assert_eq!(
        node_texts(&tree, SyntaxKind::ParenthesizedExpression).len(),
        20,
        "every level's annotated reading falls back to a group"
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression).len(),
        20
    );
    assert!(node_texts(&tree, SyntaxKind::TypeAnnotation).is_empty());
}

/// Every `Parameter` name the scope tree binds, module scope first.
fn parameter_names(scope: &Scope) -> Vec<String> {
    let mut names: Vec<String> = scope
        .symbols
        .iter()
        .filter(|symbol| symbol.kind == SymbolKind::Parameter)
        .map(|symbol| symbol.name.clone())
        .collect();
    for child in &scope.child_scopes {
        names.extend(parameter_names(child));
    }
    names
}

#[test]
fn a_conditional_true_branch_group_binds_no_arrow_scope() {
    //  "no pseudo parameter / pseudo function body may shadow a
    // same-named declaration" is an outline claim, not only a CST one: the
    // speculative annotated-arrow read completes an arrow body, and `Snapshot`
    // does not cover `nested_bodies`, so a rolled-back read used to leave a
    // phantom `FunctionBody` + `Parameter a` behind while the CST already read
    // `(a)` as a group. The group's `a` is therefore a use of the module
    // `const a`, and no arrow scope may be opened for it. Since the
    // arrow after that `:` belongs to the conditional's false branch, so the
    // one scope these sources may open is that genuine arrow's — its parameter
    // is the arrow's own name, never a conditional constituent.
    for (source, arrow_parameter) in [
        ("const a = 1;\nconst f = c ? (a) : x => y;", "x"),
        ("const a = 1;\nconst f = c ? (a): T => b;", "T"),
    ] {
        let scope = bind_parsed(&parse(source));
        let group_a = source.find("(a)").expect("the group") as u32 + 1;
        assert_eq!(parameter_names(&scope), [arrow_parameter], "{source}");
        assert_eq!(
            scope.child_scopes.len(),
            1,
            "{source}: only the genuine false-branch arrow opens a scope: {:?}",
            scope.child_scopes
        );
        assert!(
            binding_at(&scope, TextPosition::new(group_a)).is_none(),
            "{source}: no declaration token sits inside the group"
        );
        let module_a = find_symbol(&scope, "a").expect("the module const is still bound");
        assert_eq!(module_a.kind, SymbolKind::Const, "{source}");
        assert_eq!(
            u32::from(module_a.name_range.start()),
            source.find("a = 1").expect("the module declaration") as u32,
            "{source}: `a` stays the module binding"
        );
    }

    // The kept (annotated) read hands the speculative bodies back to the
    // enclosing frame, so the genuine arrow still opens its own scope there.
    let source = "const a = 1;\nconst f = c ? (a): T => b : d;";
    let scope = bind_parsed(&parse(source));
    assert_eq!(parameter_names(&scope), ["a"], "{:?}", scope.child_scopes);
    assert_eq!(scope.child_scopes.len(), 1, "{:?}", scope.child_scopes);
    let parameter = binding_at(
        &scope,
        TextPosition::new(source.find("(a)").expect("the group") as u32 + 1),
    )
    .expect("the arrow's parameter token");
    assert_eq!(parameter.kind, SymbolKind::Parameter);
}

#[test]
fn optional_calls_and_element_accesses_parse_without_diagnostics() {
    let tree = assert_clean("const found = store?.find?.(id);");
    assert_eq!(
        node_texts(&tree, SyntaxKind::CallExpression),
        ["store?.find?.(id)"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::OptionalChainExpression),
        ["store?.find"]
    );

    let tree = assert_clean("const invoked = a?.b?.();");
    assert_eq!(node_texts(&tree, SyntaxKind::CallExpression), ["a?.b?.()"]);

    let tree = assert_clean("const f = a?.[key]?.(v);");
    assert_eq!(
        node_texts(&tree, SyntaxKind::CallExpression),
        ["a?.[key]?.(v)"]
    );

    let tree = assert_clean("const nested = a?.b?.(1)?.(2);");
    assert_eq!(node_texts(&tree, SyntaxKind::CallExpression).len(), 2);

    // A line break before the optional-call parenthesis stays accepted.
    assert_clean("const g = a?.\n();");
}

#[test]
fn spread_arguments_parse_inside_calls() {
    let tree = assert_clean("log(...merged);");
    assert_eq!(
        node_texts(&tree, SyntaxKind::CallExpression),
        ["log(...merged)"]
    );

    let tree = assert_clean("log(first, ...merged, last);");
    assert_eq!(
        node_texts(&tree, SyntaxKind::CallExpression),
        ["log(first, ...merged, last)"]
    );
    assert!(node_texts(&tree, SyntaxKind::IdentifierExpression).contains(&"merged".to_string()));

    let tree = assert_clean("store?.find?.(id, ...extra);");
    assert_eq!(
        node_texts(&tree, SyntaxKind::CallExpression),
        ["store?.find?.(id, ...extra)"]
    );
}

#[test]
fn optional_calls_and_spread_keep_following_statements_as_siblings() {
    let tree = assert_clean("log(...merged);\nbar();");
    assert_eq!(
        node_texts(&tree, SyntaxKind::CallExpression),
        ["log(...merged)", "bar()"]
    );

    let tree = assert_clean("store?.find?.(id);\nbar();");
    assert_eq!(
        node_texts(&tree, SyntaxKind::CallExpression),
        ["store?.find?.(id)", "bar()"]
    );
}

#[test]
fn dangling_optional_member_and_spread_stay_single_local_errors() {
    use arkts_lsp::syntax::error::SyntaxErrorKind;

    // `a?.;` is genuinely malformed: one recovery error, no swallowed sibling.
    // DevEco anchors TS 1003 "Identifier expected." on the token that should
    // have named the member (baseline `expr-invalid-optional-chain`).
    let source = "a?.;\nbar();";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    assert_eq!(
        parsed.errors[0].kind,
        Some(SyntaxErrorKind::IdentifierExpected)
    );
    assert_eq!(parsed.errors[0].message, "Identifier expected.");
    assert_eq!(
        parsed.errors[0].range,
        TextRange::new(3_u32.into(), 4_u32.into())
    );
    assert_eq!(&source[3..4], ";");
    assert!(node_texts(&parsed.green, SyntaxKind::CallExpression).contains(&"bar()".to_string()));

    // `...` without an operand inside a call stays one local error, now in
    // the reference form TS 1109 "Expression expected." anchored on the
    // closing paren.
    let source = "log(first, ...);";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    assert_eq!(
        parsed.errors[0].kind,
        Some(SyntaxErrorKind::ExpressionExpected)
    );
    assert_eq!(parsed.errors[0].message, "Expression expected.");
    assert_eq!(
        parsed.errors[0].range,
        TextRange::new(14_u32.into(), 15_u32.into())
    );
    assert_eq!(&source[14..15], ")");

    // Spread outside a call is a statement-position error: DevEco reports
    // "Declaration or statement expected." (TS 1128) anchored on the `...`
    // token, and the operand statement stays a sibling of what follows.
    let source = "...merged;\nbar();";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    assert_eq!(
        parsed.errors[0].kind,
        Some(SyntaxErrorKind::DeclarationExpected)
    );
    assert_eq!(
        parsed.errors[0].message,
        "Declaration or statement expected."
    );
    assert_eq!(
        parsed.errors[0].range,
        TextRange::new(0_u32.into(), 3_u32.into())
    );
    assert_eq!(&source[0..3], "...");
    assert!(node_texts(&parsed.green, SyntaxKind::CallExpression).contains(&"bar()".to_string()));
}

/// `...` in a bare expression position reports TS 1109 "Expression
/// expected." anchored on the `...` token (§7.8 probe: DevEco reports
/// `const not = ...merged;` at 1109/12-15 instead of parsing it silently).
/// Recovery keeps the operand and the following declaration intact.
#[test]
fn spread_initializer_reports_expression_expected() {
    use arkts_lsp::analysis::diagnostics::DiagnosticCode;
    use arkts_lsp::features::diagnostics::stages::syntax_diagnostics;
    use arkts_lsp::syntax::error::SyntaxErrorKind;

    let source = "const not = ...merged;\nconst after = 1;";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    assert_eq!(
        parsed.errors[0].kind,
        Some(SyntaxErrorKind::ExpressionExpected)
    );
    assert_eq!(parsed.errors[0].message, "Expression expected.");
    assert_eq!(
        parsed.errors[0].range,
        TextRange::new(12_u32.into(), 15_u32.into())
    );
    assert_eq!(&source[12..15], "...");
    let codes: Vec<DiagnosticCode> = syntax_diagnostics(&parsed.errors)
        .iter()
        .map(|diagnostic| diagnostic.code)
        .collect();
    assert_eq!(codes, [DiagnosticCode::SyntaxExpressionExpected]);
    assert!(
        node_texts(&parsed.green, SyntaxKind::VariableDeclarator)
            .iter()
            .any(|text| text.contains("after")),
        "the following declarator must survive: {:?}",
        node_texts(&parsed.green, SyntaxKind::VariableDeclarator)
    );
}

/// The assignment-RHS and `return`-operand positions report the same TS
/// 1109 anchored on the `...` token, and a missing operand stays the single
/// local report instead of stacking a second error on the terminator.
#[test]
fn spread_in_other_bare_expression_positions_reports_expression_expected() {
    use arkts_lsp::syntax::error::SyntaxErrorKind::ExpressionExpected;

    let source = "x = ...merged;";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    assert_eq!(parsed.errors[0].kind, Some(ExpressionExpected));
    assert_eq!(parsed.errors[0].message, "Expression expected.");
    assert_eq!(
        parsed.errors[0].range,
        TextRange::new(4_u32.into(), 7_u32.into())
    );
    assert_eq!(&source[4..7], "...");

    let source = "function f() { return ...merged; }";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    assert_eq!(parsed.errors[0].kind, Some(ExpressionExpected));
    assert_eq!(
        parsed.errors[0].range,
        TextRange::new(22_u32.into(), 25_u32.into())
    );
    assert_eq!(&source[22..25], "...");

    let source = "const a = ...;";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    assert_eq!(parsed.errors[0].kind, Some(ExpressionExpected));
    assert_eq!(
        parsed.errors[0].range,
        TextRange::new(10_u32.into(), 13_u32.into())
    );
}

/// Spread stays accepted in the positions that own it: call arguments,
/// array literals, and object literals parse with zero diagnostics.
#[test]
fn spread_in_owned_positions_stays_clean() {
    assert_clean("const a = [...merged];");
    assert_clean("const b = {first: 1, ...merged};");
    assert_clean("log(...merged);");
    assert_clean("log(first, ...merged, last);");
    assert_clean("function f(...rest) { return rest; }");
    assert_clean("const [...head] = values;");
}

/// Spread elements in the positions that own them are first-class
/// `SpreadElement` nodes wrapping their operand (plan §7.9 item 3). Rest
/// entries keep their dedicated nodes: binding rest stays a
/// `BindingRestElement` inside its binding pattern, and rest parameters
/// stay parameter metadata.
#[test]
fn spread_elements_are_first_class_nodes() {
    let tree = assert_clean("log(first, ...merged, last);");
    assert_eq!(node_texts(&tree, SyntaxKind::SpreadElement), ["...merged"]);
    let spread = first_node(&tree, SyntaxKind::SpreadElement).expect("spread element");
    assert_eq!(
        child_node_texts(&spread),
        ["merged"],
        "the spread operand is the spread element's child"
    );

    let tree = assert_clean("const values = [...head, ...tail];");
    assert_eq!(
        node_texts(&tree, SyntaxKind::SpreadElement),
        ["...head", "...tail"]
    );

    let tree = assert_clean("const merged = {first: 1, ...rest};");
    assert_eq!(node_texts(&tree, SyntaxKind::SpreadElement), ["...rest"]);
    assert_eq!(
        node_texts(&tree, SyntaxKind::ObjectExpression),
        ["{first: 1, ...rest}"]
    );

    // Binding rest keeps its dedicated node; no spread element appears.
    let tree = assert_clean("const [...head] = values;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::BindingRestElement),
        ["...head"]
    );
    assert!(node_texts(&tree, SyntaxKind::SpreadElement).is_empty());

    // Rest parameters stay parameter metadata; no spread element appears.
    let tree = assert_clean("function f(...rest) { return rest; }");
    assert!(node_texts(&tree, SyntaxKind::SpreadElement).is_empty());
    assert!(node_texts(&tree, SyntaxKind::BindingIdentifier).contains(&"rest".to_string()));
}

#[test]
fn tagged_templates_have_first_class_tag_and_template_nodes() {
    let tree = assert_clean("tag`x${1}y`;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::TaggedTemplateExpression),
        ["tag`x${1}y`"]
    );
    // The tag and the template literal are first-class children; the
    // template node spans only the literal, not the tag.
    assert_eq!(
        node_texts(&tree, SyntaxKind::TemplateExpression),
        ["`x${1}y`"]
    );
    assert_eq!(node_texts(&tree, SyntaxKind::IdentifierExpression), ["tag"]);

    let tree = assert_clean("const v = tag`plain`;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::TaggedTemplateExpression),
        ["tag`plain`"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::TemplateExpression),
        ["`plain`"]
    );

    // The tagged template also works as a call argument.
    let tree = assert_clean("log(tag`x${1}`, other);");
    assert_eq!(
        node_texts(&tree, SyntaxKind::TaggedTemplateExpression),
        ["tag`x${1}`"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::TemplateExpression),
        ["`x${1}`"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::CallExpression),
        ["log(tag`x${1}`, other)"]
    );

    // The tag may be a member chain.
    let tree = assert_clean("obj.method`raw`;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::TaggedTemplateExpression),
        ["obj.method`raw`"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::MemberExpression),
        ["obj.method"]
    );

    // Untagged templates stay plain template expressions.
    let tree = assert_clean("const label = `untagged ${value}`;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::TemplateExpression),
        ["`untagged ${value}`"]
    );
    assert!(
        node_texts(&tree, SyntaxKind::TaggedTemplateExpression).is_empty(),
        "an untagged template must not become a tagged template"
    );
}

#[test]
fn new_expressions_accept_missing_argument_parens() {
    let tree = assert_clean("new Marker;");
    assert_eq!(node_texts(&tree, SyntaxKind::NewExpression), ["new Marker"]);

    let source = "new Marker;\nconst after = ready;";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::NewExpression),
        ["new Marker"]
    );
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("after"))
    );
}

#[test]
fn arkui_component_trailing_blocks_parse_without_diagnostics() {
    // A component call followed by a trailing block is accepted; the block
    // hangs off the call and inner components stay call statements.
    let source =
        "@Component\nstruct ProbePage { build() { Column() { Text('hi').fontSize(12) } } }";
    let tree = assert_clean(source);
    let calls = node_texts(&tree, SyntaxKind::CallExpression);
    assert_eq!(
        calls.first().map(String::as_str),
        Some("Column() { Text('hi').fontSize(12) }")
    );
    assert!(calls.contains(&"Column()".to_string()));
    assert!(calls.contains(&"Text('hi').fontSize(12)".to_string()));
    assert!(calls.contains(&"Text('hi')".to_string()));
    assert_eq!(
        node_texts(&tree, SyntaxKind::BlockStatement),
        ["{ Text('hi').fontSize(12) }"]
    );

    // A component call may combine an argument list with a trailing block.
    let source =
        "@Component\nstruct ProbeArgs { build() { Column({ space: 8 }) { Row() { Text('a') } } } }";
    let tree = assert_clean(source);
    let calls = node_texts(&tree, SyntaxKind::CallExpression);
    assert_eq!(
        calls.first().map(String::as_str),
        Some("Column({ space: 8 }) { Row() { Text('a') } }")
    );
    assert!(calls.contains(&"Column({ space: 8 })".to_string()));
    assert!(calls.contains(&"Row() { Text('a') }".to_string()));
    assert!(calls.contains(&"Text('a')".to_string()));
    let blocks = node_texts(&tree, SyntaxKind::BlockStatement);
    assert_eq!(
        blocks.first().map(String::as_str),
        Some("{ Row() { Text('a') } }")
    );
    assert!(blocks.contains(&"{ Text('a') }".to_string()));
}

#[test]
fn arkui_trailing_block_siblings_stay_in_the_same_block() {
    let source =
        "@Component\nstruct ProbeSiblings { build() { Column() { Text('a') }\nText('b') } }";
    let tree = assert_clean(source);
    let calls = node_texts(&tree, SyntaxKind::CallExpression);
    assert!(calls.contains(&"Column() { Text('a') }".to_string()));
    assert!(calls.contains(&"Text('a')".to_string()));
    assert!(calls.contains(&"Text('b')".to_string()));
    // Only the component's trailing block is a nested block statement; the
    // following component stays a direct sibling of it inside build().
    assert_eq!(
        node_texts(&tree, SyntaxKind::BlockStatement),
        ["{ Text('a') }"]
    );
}

/// The ArkUI trailing-block statement wrapper must not double-nest the
/// statement (plan §7.9 item 3): the item's `CallExpression` wrapper is the
/// single statement layer for the component call, and inner component
/// statements keep their own single `CallExpression` layer. Zero-diagnostics
/// behavior and the component/block structure are unchanged.
#[test]
fn arkui_trailing_block_statement_has_a_single_statement_layer() {
    let source =
        "@Component\nstruct ProbePage { build() { Column() { Text('hi').fontSize(12) } } }";
    let tree = assert_clean(source);
    let calls = node_texts(&tree, SyntaxKind::CallExpression);
    assert_eq!(
        calls.first().map(String::as_str),
        Some("Column() { Text('hi').fontSize(12) }"),
        "the wrapper CallExpression remains the component statement's layer"
    );
    assert!(calls.contains(&"Column()".to_string()));
    assert!(calls.contains(&"Text('hi').fontSize(12)".to_string()));

    // Neither the component statement nor the inner component statement
    // appears as a (second) ExpressionStatement layer any more.
    let statements = node_texts(&tree, SyntaxKind::ExpressionStatement);
    assert!(
        statements.is_empty(),
        "the trailing-block statements must not keep a redundant ExpressionStatement layer: {statements:?}"
    );
}

/// Explicit type arguments in call position (gap plan §9.17 leftover). DevEco
/// parses `<`…`>` after a left-hand-side expression as a type-argument list
/// when the token after `>` is `(`, a template, or a token that cannot start
/// an expression (probes: `id<number>(1);`, `obj.id<number>(1);`,
/// `f<number>(1, 2);`, `f<Array<number>>(1);`, `f<{a: number}>(1);`,
/// `f<number, string>(1);`, `f<>();`, `(f)<number>(1);`, `f<number>(1)(2);`,
/// `new C<number>();`, `new C<number>;`, `id<number>;`,
/// `const d = f<number>;`, `f<string>`tpl`;`),
/// and keeps the comparison otherwise (`a < b > 1`, `f<number> + 1`,
/// `f < number > (c)` still *is* a call with type arguments because of the
/// trailing `(`). Rust used to parse every one of these as a comparison and
/// reported TS 1109 on the bare `id<number>;` / `new C<number>();` forms.
#[test]
fn call_type_arguments_build_call_tagged_template_and_instantiation_shapes() {
    let tree = assert_clean("id<number>(1);");
    assert_eq!(
        node_texts(&tree, SyntaxKind::CallExpression),
        ["id<number>(1)"]
    );
    assert_eq!(node_texts(&tree, SyntaxKind::TypeArguments), ["<number>"]);

    let tree = assert_clean("obj.id<number>(1);");
    assert_eq!(
        node_texts(&tree, SyntaxKind::CallExpression),
        ["obj.id<number>(1)"]
    );
    assert_eq!(node_texts(&tree, SyntaxKind::MemberExpression), ["obj.id"]);

    let tree = assert_clean("f<Array<number>>(1);");
    assert_eq!(
        node_texts(&tree, SyntaxKind::TypeArguments),
        ["<Array<number>>"]
    );

    let tree = assert_clean("f<number, string>(1);");
    assert_eq!(
        node_texts(&tree, SyntaxKind::TypeArguments),
        ["<number, string>"]
    );

    // Nested calls chain through the ordinary postfix path.
    let tree = assert_clean("f<number>(1)(2);");
    assert_eq!(
        node_texts(&tree, SyntaxKind::CallExpression),
        ["f<number>(1)(2)", "f<number>(1)"]
    );

    // A bare instantiation expression is its own node.
    for source in ["id<number>;", "const d = f<number>;"] {
        let tree = assert_clean(source);
        assert_eq!(
            node_texts(&tree, SyntaxKind::ExpressionWithTypeArguments),
            ["f<number>".replace('f', if source.starts_with("id") { "id" } else { "f" })],
            "{source}"
        );
        assert_eq!(
            node_texts(&tree, SyntaxKind::TypeArguments),
            ["<number>"],
            "{source}"
        );
    }

    // `new` keeps the type arguments on its callee chain.
    for source in ["new C<number>();", "new C<number>;"] {
        let tree = assert_clean(source);
        assert_eq!(
            node_texts(&tree, SyntaxKind::TypeArguments),
            ["<number>"],
            "{source}"
        );
        assert_eq!(
            node_texts(&tree, SyntaxKind::NewExpression),
            [source.trim_end_matches(';')],
            "{source}"
        );
    }

    // Tagged templates carry type arguments too.
    let tree = assert_clean("f<string>`tpl`;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::TaggedTemplateExpression),
        ["f<string>`tpl`"]
    );
    assert_eq!(node_texts(&tree, SyntaxKind::TypeArguments), ["<string>"]);

    // The comparison reading is unchanged where the reference keeps it.
    for source in ["const c = a < b > 1;", "const c = a < b > x;"] {
        let tree = assert_clean(source);
        assert!(
            node_texts(&tree, SyntaxKind::TypeArguments).is_empty(),
            "{source}: {:?}",
            node_texts(&tree, SyntaxKind::TypeArguments)
        );
        assert!(
            !node_texts(&tree, SyntaxKind::BinaryExpression).is_empty(),
            "{source}"
        );
    }

    // `a < b > (c)` *is* a call with type arguments, like the reference.
    let tree = assert_clean("const b = a < b > (c);");
    assert_eq!(
        node_texts(&tree, SyntaxKind::CallExpression),
        ["a < b > (c)"]
    );
    assert_eq!(node_texts(&tree, SyntaxKind::TypeArguments), ["< b >"]);
}

/// The `?.` forms of the same lookahead (gap plan §9.17 leftover). DevEco
/// probes: `obj.f?.<number>(1);`, `a?.<number>(1);`, `a?.b?.<number>(1);`,
/// `a?.<number>(1).x;`, `a?.<number>(1)(2);` and `` a?.<number>`t`; `` are
/// clean — the group is type arguments of an *optional call* (or of an
/// optional tagged template) — while `a?.<number>;` keeps a `CallExpression`
/// whose missing `(` is reported on the `;`, and `a?.<number> 1;` /
/// `a?.<number> + 1;` stay a broken member access (TS 1003 on the `<`).
/// Rust used to report TS 1003 on every one of the accepted forms.
#[test]
fn optional_chain_type_arguments_build_optional_calls_and_tagged_templates() {
    for (source, call) in [
        ("obj.f?.<number>(1);", "obj.f?.<number>(1)"),
        ("a?.<number>(1);", "a?.<number>(1)"),
        ("a?.b?.<number>(1);", "a?.b?.<number>(1)"),
        ("a?.<number>(1)(2);", "a?.<number>(1)(2)"),
        ("a?.[0]<number>(1);", "a?.[0]<number>(1)"),
    ] {
        let tree = assert_clean(source);
        assert!(
            node_texts(&tree, SyntaxKind::CallExpression).contains(&call.to_string()),
            "{source}: {:?}",
            node_texts(&tree, SyntaxKind::CallExpression)
        );
        assert_eq!(
            node_texts(&tree, SyntaxKind::TypeArguments),
            ["<number>"],
            "{source}"
        );
    }

    // The member access around the optional call stays intact.
    let tree = assert_clean("a?.<number>(1).x;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::MemberExpression),
        ["a?.<number>(1).x"]
    );

    // A template after `?.<T>` makes it an optional tagged template.
    let tree = assert_clean("a?.<number>`t`;");
    assert_eq!(
        node_texts(&tree, SyntaxKind::TaggedTemplateExpression),
        ["a?.<number>`t`"]
    );
    assert_eq!(node_texts(&tree, SyntaxKind::TypeArguments), ["<number>"]);

    // No argument list: the group is still type arguments and the missing `(`
    // is reported on the following token.
    let parsed = parse("a?.<number>;");
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    assert_eq!(parsed.errors[0].message, "'(' expected.");
    assert_eq!(
        &"a?.<number>;"[usize::from(parsed.errors[0].range.start())
            ..usize::from(parsed.errors[0].range.end())],
        ";"
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::CallExpression),
        ["a?.<number>"]
    );

    // A token that can start an expression keeps the comparison/member-access
    // reading, with TS 1003 on the `<`.
    for source in ["a?.<number> 1;", "a?.<number> + 1;"] {
        let parsed = parse(source);
        assert_eq!(parsed.errors.len(), 1, "{source}: {:?}", parsed.errors);
        assert_eq!(
            parsed.errors[0].kind,
            Some(arkts_lsp::syntax::error::SyntaxErrorKind::IdentifierExpected),
            "{source}"
        );
        assert_eq!(
            &source[usize::from(parsed.errors[0].range.start())
                ..usize::from(parsed.errors[0].range.end())],
            "<",
            "{source}"
        );
        assert!(
            node_texts(&parsed.green, SyntaxKind::TypeArguments).is_empty(),
            "{source}"
        );
    }

    // The ordinary optional chain shapes are unaffected (the CST models the
    // optional element access as an `OptionalChainExpression`).
    let tree = assert_clean("obj.f?.(1);");
    assert_eq!(
        node_texts(&tree, SyntaxKind::CallExpression),
        ["obj.f?.(1)"]
    );
    let tree = assert_clean("obj.f?.[0];");
    assert_eq!(
        node_texts(&tree, SyntaxKind::OptionalChainExpression),
        ["obj.f?.[0]"]
    );
}

/// A bare instantiation expression may not be the callee of a property access
/// (gap plan §9.17 leftover). DevEco probes: `a<b>.c;`, `a<b>\n.c;`,
/// `obj.f<number>.c;`, `a<b>?.c;`, `a<b>?.c.d;`, `f<T>.x = 1;` and
/// `x = a<b>?.c;` report TS 1477 "An instantiation expression cannot be
/// followed by a property access." anchored on the `<…>` group, while the
/// element access `a<b>?.[0];`, the calls `a<b>?.();` / `a<b>();` /
/// `new a<b>().c;` and the parenthesized form `(a<b>).c;` are clean.
#[test]
fn instantiation_expression_property_access_reports_ts_1477() {
    for (source, group) in [
        ("a<b>.c;", "<b>"),
        ("a<b>\n.c;", "<b>"),
        ("obj.f<number>.c;", "<number>"),
        ("a<b>?.c;", "<b>"),
        ("a<b>?.c.d;", "<b>"),
        ("a<b>?.c();", "<b>"),
        ("f<T>.x = 1;", "<T>"),
        ("x = a<b>?.c;", "<b>"),
    ] {
        let parsed = parse(source);
        assert_eq!(parsed.errors.len(), 1, "{source}: {:?}", parsed.errors);
        assert_eq!(
            parsed.errors[0].kind,
            Some(arkts_lsp::syntax::error::SyntaxErrorKind::InstantiationExpressionPropertyAccess),
            "{source}"
        );
        assert_eq!(
            parsed.errors[0].message,
            "An instantiation expression cannot be followed by a property access.",
            "{source}"
        );
        assert_eq!(
            &source[usize::from(parsed.errors[0].range.start())
                ..usize::from(parsed.errors[0].range.end())],
            group,
            "{source}"
        );
    }

    // The instantiation expression itself stays a first-class node (the
    // report does not change the tree).
    let parsed = parse("a<b>.c;");
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ExpressionWithTypeArguments),
        ["a<b>"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::MemberExpression),
        ["a<b>.c"]
    );

    for source in [
        "a<b>?.[0];",
        "a<b>?.();",
        "(a<b>).c;",
        "a<b> as any;",
        "a<b>();",
        "new a<b>().c;",
        "f<number>(1).c;",
        "a<b>;",
        "f<number>(1);",
    ] {
        assert_clean(source);
    }
}

/// A declarator whose initializer is a *generic* `new` used to abort the
/// statement: `initializer_is_pratt_candidate` refused every initializer that
/// contained `new` before a `<`, and the fallback raw-token scan
/// (`parse_parameter_segment`) consumed the rest of the scope without opening
/// a single node — so `const cache = new Map<string, number>();` swallowed
/// every following declaration and its `TypeArguments` never became a node.
/// Probes against DevEco 26.0.0.821 report no diagnostics and a plain
/// `NewExpression` statement here.
#[test]
fn generic_new_initializers_end_their_own_statement() {
    let source = "const cache = new Map<string, number>();\nlet next = 1;\nreturn cache;\n";
    let tree = assert_clean(source);

    // The declaration owns exactly its own statement.
    assert_eq!(
        node_texts(&tree, SyntaxKind::VariableDeclarator),
        ["cache = new Map<string, number>()", "next = 1"]
    );
    // The type-argument group is a node, not a flat token run: the namespace
    // index reads `new X<T>()` off the CST.
    assert_eq!(
        node_texts(&tree, SyntaxKind::TypeArguments),
        ["<string, number>"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::NewExpression),
        ["new Map<string, number>()"]
    );
    // The statements after it are their own items.
    assert_eq!(
        node_texts(&tree, SyntaxKind::ReturnStatement),
        ["return cache;"]
    );
}

/// The same absorption inside a function body, in the exact shape the review
/// reported: `let a = new Foo<T>();` used to make `let b` and `return a`
/// disappear from the item tree.
#[test]
fn generic_new_initializers_keep_following_body_declarations() {
    let source = "function f() {\n  let a = new Foo<T>();\n  let b = 1;\n  return a;\n}\n";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);

    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::VariableDeclarator),
        ["a = new Foo<T>()", "b = 1"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ReturnStatement),
        ["return a;"]
    );
    let body = parsed
        .module
        .items
        .iter()
        .find(|item| item.name.as_deref() == Some("f"))
        .expect("the function item is projected");
    let names: Vec<Option<&str>> = body
        .members
        .iter()
        .map(|member| member.name.as_deref())
        .collect();
    assert!(
        names.contains(&Some("a")) && names.contains(&Some("b")),
        "both locals stay body items: {names:?}"
    );
}

/// The same guard also silenced the initializer of a *class field*, whose
/// caller has no fallback at all: `x = new Bar<T>();` was simply not parsed.
#[test]
fn generic_new_initializers_parse_as_class_field_values() {
    let source = "class Holder {\n  first = new Bar<T>();\n  second = 2;\n}\n";
    let tree = assert_clean(source);
    assert_eq!(
        node_texts(&tree, SyntaxKind::NewExpression),
        ["new Bar<T>()"]
    );
    assert_eq!(node_texts(&tree, SyntaxKind::TypeArguments), ["<T>"]);
    assert_eq!(node_texts(&tree, SyntaxKind::LiteralExpression), ["2"]);
}

/// A parameter default is the third caller of the same gate; the generic
/// `new` must not cut the parameter list short.
#[test]
fn generic_new_parameter_defaults_keep_the_parameter_list() {
    let source = "function f(first = new Box<T>(), second = 2) {\n  return second;\n}\n";
    let tree = assert_clean(source);
    assert_eq!(
        node_texts(&tree, SyntaxKind::NewExpression),
        ["new Box<T>()"]
    );
    assert_eq!(node_texts(&tree, SyntaxKind::TypeArguments), ["<T>"]);
    assert_eq!(node_texts(&tree, SyntaxKind::LiteralExpression), ["2"]);
}

/// The whole `new`-with-type-arguments family keeps its CST shape when the
/// statement has a sibling to absorb: qualified callees, parenthesised
/// callees, nested generics, a missing argument list, and the non-initializer
/// expression positions.
#[test]
fn generic_new_initializer_shapes_keep_their_siblings() {
    for (source, declarators) in [
        (
            "const a = new a.b.C<T>();\nconst b = 1;\n",
            &["a = new a.b.C<T>()", "b = 1"][..],
        ),
        (
            "const a = new (factory())<T>();\nconst b = 1;\n",
            &["a = new (factory())<T>()", "b = 1"][..],
        ),
        (
            "const a = new Map<Key, Array<Value>>();\nconst b = 1;\n",
            &["a = new Map<Key, Array<Value>>()", "b = 1"][..],
        ),
        (
            "const a = new Foo<T>;\nconst b = 1;\n",
            &["a = new Foo<T>", "b = 1"][..],
        ),
        (
            "const a = new Foo<T>(1).member;\nconst b = 1;\n",
            &["a = new Foo<T>(1).member", "b = 1"][..],
        ),
    ] {
        let tree = assert_clean(source);
        assert_eq!(
            node_texts(&tree, SyntaxKind::VariableDeclarator),
            declarators,
            "{source}"
        );
    }

    // Expression positions around a generic `new` stay intact.
    let source = "function g(x) {\n  return new Foo<T>(x);\n}\nconst arg = h(new Foo<T>(1));\nlet assigned;\nassigned = new Foo<T>();\nconst arrow = () => new Foo<T>();\nconst head = [new Foo<T>(1), new Map<K, V>()];\nconst text = `v=${new Foo<T>()}`;\nconst plain = new Foo();\n";
    let tree = assert_clean(source);
    assert_eq!(
        node_texts(&tree, SyntaxKind::NewExpression),
        [
            "new Foo<T>(x)",
            "new Foo<T>(1)",
            "new Foo<T>()",
            "new Foo<T>()",
            "new Foo<T>(1)",
            "new Map<K, V>()",
            "new Foo<T>()",
            "new Foo()",
        ]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::VariableDeclarator),
        [
            "arg = h(new Foo<T>(1))",
            "assigned",
            "arrow = () => new Foo<T>()",
            "head = [new Foo<T>(1), new Map<K, V>()]",
            "text = `v=${new Foo<T>()}`",
            "plain = new Foo()"
        ]
    );
}

/// Recovery guard for the generic-`new` initializer: every truncated or
/// damaged shape stays total (no panic) and lossless (`root.text()` is the
/// source, byte for byte). The raw-token fallback this replaced was lossless
/// too, so this case passes before and after the fix; it exists because the
/// fallback was the only thing bounding these inputs, and the Pratt path that
/// replaced it must keep the same guarantee.
#[test]
fn damaged_generic_new_initializers_stay_total_and_lossless() {
    for head in [
        "let a = ",
        "const a = ",
        "class A { x = ",
        "function f(p = ",
        "return ",
        "f(",
    ] {
        for body in [
            "new Foo<T>",
            "new Foo<T>(",
            "new Foo<T>()",
            "new Foo<T>);",
            "new Foo<",
            "new Foo<T",
            "new Foo<T,>",
            "new Foo<<T>>()",
            "new Foo<T>>()",
            "new a.b<T>()",
            "new (x)<T>()",
            "new new Foo<T>()",
            "new Foo<T> []",
            "new Foo<T>() as X",
            "new Foo<T>().",
        ] {
            for tail in ["", ";", "\nlet b = 1;\n", "}\n", ");\n", "];\n", ",\n"] {
                let source = format!("{head}{body}{tail}");
                let parsed = parse(&source);
                assert_eq!(parsed.green.text(), source, "lossless: {source:?}");
            }
        }
    }
    // The re-scanned closer shapes and the type forms with their own
    // delimiters stay lossless and diagnostic-free in initializer position.
    for body in [
        "new Map<A<B>, C<D<E>>>()",
        "new Map<A<B<C>>, D>()",
        "new Foo<{ a: number }>()",
        "new Foo<() => void>()",
        "new Foo<[number, string]>()",
    ] {
        let source = format!("let a = {body};\nlet b = 1;\n");
        assert_clean(&source);
    }
}

/// `assert_clean` with the source quoted in the panic: the newline fixtures
/// below differ only by the line break, so the failing source must be visible.
fn assert_clean_quoted(source: &str) -> GreenNode {
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source, "lossless: {source:?}");
    assert!(parsed.errors.is_empty(), "{source:?}: {:?}", parsed.errors);
    parsed.green
}

/// a line break before a postfix `!` (non-null assertion) ends the
/// preceding expression. The reference's `parsePostfixExpression` reads the
/// assertion only while `!scanner.hasPrecedingLineBreak()`, so the declaration
/// and `!b` become two sibling statements with zero diagnostics (DevEco probes
/// `newline-non-null`, `no-init-newline-bang`, `typed-decl-newline-bang`,
/// `comment-line`, `blank-line` in `logs/oracle-449-fresh.json`).
#[test]
fn line_break_before_postfix_non_null_ends_the_declaration() {
    for (source, declaration) in [
        ("function f() {\n  let a = 1\n  !b\n}", "let a = 1"),
        ("function f() { let a = 1\n!b }", "let a = 1"),
        ("let a = 1\n!b", "let a = 1"),
        ("function f() {\n  let a\n  !b\n}", "let a"),
        (
            "function f() {\n  let a: number = 1\n  !b\n}",
            "let a: number = 1",
        ),
        ("function f() {\n  let a = 1\n\n  !b\n}", "let a = 1"),
    ] {
        let tree = assert_clean_quoted(source);
        assert_eq!(
            node_texts(&tree, SyntaxKind::VariableDeclaration),
            [declaration],
            "declaration ends at the line break: {source:?}"
        );
        assert_eq!(
            node_texts(&tree, SyntaxKind::ExpressionStatement),
            ["!b"],
            "the `!` opens a sibling statement: {source:?}"
        );
        assert_eq!(
            node_texts(&tree, SyntaxKind::PrefixUnaryExpression),
            ["!b"],
            "the `!` is prefix, not postfix: {source:?}"
        );
        assert!(
            node_texts(&tree, SyntaxKind::NonNullExpression).is_empty(),
            "no non-null assertion across the line break: {source:?}"
        );
    }
}

/// The same restricted production for a postfix `++` / `--`
/// (`parsePostfixExpression` requires `!scanner.hasPrecedingLineBreak()`): the
/// declaration ends and the operator opens its own prefix-update statement
/// (DevEco probes `newline-prefix-increment`, `newline-prefix-decrement`).
#[test]
fn line_break_before_postfix_update_ends_the_declaration() {
    for (source, declaration, operator) in [
        ("function f() {\n  let a = 1\n  ++b\n}", "let a = 1", "++b"),
        ("function f() {\n  let a = 1\n  --b\n}", "let a = 1", "--b"),
        ("function f() { let a = 1\n++b }", "let a = 1", "++b"),
        ("let a = 1\n--b", "let a = 1", "--b"),
        ("function f() {\n  let a\n  ++b\n}", "let a", "++b"),
        ("function f() {\n  let a\n  --b\n}", "let a", "--b"),
    ] {
        let tree = assert_clean_quoted(source);
        assert_eq!(
            node_texts(&tree, SyntaxKind::VariableDeclaration),
            [declaration],
            "{source:?}"
        );
        assert_eq!(
            node_texts(&tree, SyntaxKind::ExpressionStatement),
            [operator],
            "{source:?}"
        );
        assert_eq!(
            node_texts(&tree, SyntaxKind::PrefixUnaryExpression),
            [operator],
            "{source:?}"
        );
        assert!(
            node_texts(&tree, SyntaxKind::PostfixUpdateExpression).is_empty(),
            "no postfix update across the line break: {source:?}"
        );
    }
}

/// The line comment and the blank line are still line breaks for the restricted
/// production; and the new statement owns the member chain / call / assertion
/// that follows its operator (DevEco probes `comment-line`,
/// `member-chain-newline-bang`, `call-newline-bang`, `newline-bang-as`).
#[test]
fn line_break_operator_statement_owns_its_chain() {
    let tree = assert_clean("function f() {\n  let a = 1 // trailing\n  !b\n}");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ExpressionStatement),
        ["!b"],
        "a trailing line comment is still a line break"
    );

    let tree = assert_clean("function f() {\n  let a = 1\n  !b.field\n}");
    assert_eq!(
        node_texts(&tree, SyntaxKind::PrefixUnaryExpression),
        ["!b.field"]
    );
    assert_eq!(node_texts(&tree, SyntaxKind::MemberExpression), ["b.field"]);
    assert!(node_texts(&tree, SyntaxKind::NonNullExpression).is_empty());

    let tree = assert_clean("function f() {\n  let a = 1\n  !b()\n}");
    assert_eq!(
        node_texts(&tree, SyntaxKind::PrefixUnaryExpression),
        ["!b()"]
    );
    assert_eq!(node_texts(&tree, SyntaxKind::CallExpression), ["b()"]);

    let tree = assert_clean("function f() {\n  let a = 1\n  !b as boolean\n}");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ExpressionStatement),
        ["!b as boolean"]
    );
    assert!(node_texts(&tree, SyntaxKind::NonNullExpression).is_empty());
}

/// Boundary: without the line break nothing changes. `let a = 1 !b` on one
/// line keeps the reference's single TS 1005 "',' expected." anchored on the
/// `b`, and a postfix `!` / `++` / `--` that *does* follow its operand on the
/// same line still builds its postfix node (DevEco probes `same-line-non-null`,
/// `same-line-non-null-typed`, `same-line-postfix-kept`).
#[test]
fn same_line_postfix_read_is_unchanged() {
    let source = "function f() { let a = 1 !b }";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    let anchor = source.find('b').expect("the anchor is the `b`");
    assert_eq!(
        syntax_errors(&parsed),
        [format!(
            "LexCommaExpected {anchor}..{} ',' expected.",
            anchor + 1
        )],
        "same-line TS 1005 stays anchored on the `b`"
    );

    let source = "function f() {\n  let a: number = 1 !b\n}";
    let parsed = parse(source);
    let anchor = source.find("!b").expect("the `!b` pair") + 1;
    assert_eq!(
        syntax_errors(&parsed),
        [format!(
            "LexCommaExpected {anchor}..{} ',' expected.",
            anchor + 1
        )],
        "the typed declarator keeps the same TS 1005"
    );

    let tree = assert_clean("let a = b!\nlet c = d++\nlet e = f--");
    assert_eq!(node_texts(&tree, SyntaxKind::NonNullExpression), ["b!"]);
    assert_eq!(
        node_texts(&tree, SyntaxKind::PostfixUpdateExpression),
        ["d++", "f--"]
    );
}

/// A postfix update on its own line followed by another one across the line
/// break stays two sibling postfix statements — the restricted production only
/// gates the operator that the *line break precedes* (DevEco probe
/// `postfix-then-newline-prefix`).
#[test]
fn postfix_update_statements_across_lines_stay_siblings() {
    let tree = assert_clean("function f() {\n  a++\n  b--\n}");
    assert_eq!(
        node_texts(&tree, SyntaxKind::PostfixUpdateExpression),
        ["a++", "b--"]
    );
}

/// The declaration-side half of the same restricted production: the
/// definite-assignment `!` is read by the reference's `parseVariableDeclaration`
/// only while `!scanner.hasPrecedingLineBreak()`. On the same line it still
/// marks the declarator; after a line break it opens a prefix statement, so the
/// stray `:` keeps the reference's TS 1109 `Expression expected.` (DevEco
/// probes `var-definite-assign-sameline`, `var-definite-assign-newline`,
/// `no-init-newline-bang`).
#[test]
fn definite_assignment_assertion_needs_the_same_line() {
    let tree = assert_clean_quoted("let a!: number\n");
    assert_eq!(
        node_texts(&tree, SyntaxKind::VariableDeclaration),
        ["let a!: number"],
        "the same-line `!` still marks the declarator"
    );
    assert!(node_texts(&tree, SyntaxKind::ExpressionStatement).is_empty());

    let source = "function f() {\n  let a\n  !: number\n}";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    let anchor = source.find("!:").expect("the `!:` pair") + 1;
    assert_eq!(
        syntax_errors(&parsed),
        [format!(
            "ExpressionExpected {anchor}..{} Expression expected.",
            anchor + 1
        )],
        "the line-broken `!` is a prefix statement and `:` cannot start its operand"
    );
}

/// Failure path: the line-break restriction ends the earlier declaration but
/// does not hide the real error of an operand-free operator. The reference
/// reports TS 1109 "Expression expected." on the `}` that follows the newline
/// `!` / `++` (DevEco probes `error-newline-bang-nothing`,
/// `error-newline-plusplus-nothing`).
#[test]
fn line_break_operator_without_operand_keeps_the_real_error() {
    for source in [
        "function f() {\n  let a = 1\n  !\n}",
        "function f() {\n  let a = 1\n  ++\n}",
    ] {
        let parsed = parse(source);
        assert_eq!(parsed.green.text(), source);
        let anchor = source.rfind('}').expect("the closing brace");
        assert_eq!(
            syntax_errors(&parsed),
            [format!(
                "ExpressionExpected {anchor}..{} Expression expected.",
                anchor + 1
            )],
            "the missing operand is still reported: {source:?}"
        );
    }
}
