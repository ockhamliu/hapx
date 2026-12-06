//! The variable declaration list's automatic-semicolon-insertion terminator
//!
//! The reference's `isVariableDeclaratorListTerminator` ends the declarator
//! list at `canParseSemicolon()` — a `;`, a `}`, end of file, **or a line
//! break before the current token** — and at an `=>`. This stage modelled
//! only the first three plus a line-break-preceded *strong declaration*, so a
//! semicolon-less declarator followed by any other statement kept reading
//! into that statement: `let tmp = new Info()` / newline / `RouterMange…(…)`
//! reported "',' expected." on every `.` of the call it had swallowed as
//! fabricated declarators, and the fabricated declarators produced a
//! `duplicate binding identifier` cascade on the `await pref.put(…)` shape.
//! The three sources below are the shapes the checker flagged on
//! `sample-project`, all of them accepted by hvigor's
//! `CompileArkTS` for the same SDK.
//!
//! Every expected diagnostic below is the installed reference compiler's own
//! answer (`api-26.0.0.105-ide-26.0.0.851`, DevEco TypeScript 4.9.5, ETS
//! mode, UTF-16 offsets), recorded by driving
//! `tests/reference/syntax/typescript_syntax_oracle.js` over the same sources. The
//! negation half of each pair is pinned too, so a fix that simply stopped
//! reporting the missing separator cannot pass: a same-line separator gap is
//! still TS 1005 at the offending token's own range, and a real duplicate in
//! one declaration list is still reported at the later name.

use arkts_lsp::syntax::{
    BindingKind, GreenNode, Item, ItemKind, Module, ParseOutput, SyntaxKind,
    error::SyntaxErrorKind, parse,
};
use arkts_lsp::text::TextRange;
use arkts_lsp_test_support::parsing::{assert_clean, errors_of, node_texts};

/// The declaration node's text, in order. A swallowed sibling statement shows
/// up here as a declaration that spans past the line break.
fn declaration_texts(tree: &GreenNode) -> Vec<String> {
    node_texts(tree, SyntaxKind::VariableDeclaration)
}

/// The `function` item named `name`, panicking when the module has none.
fn function_item<'a>(module: &'a Module, name: &str) -> &'a Item {
    module
        .items
        .iter()
        .find(|item| item.kind == ItemKind::Function && item.name.as_deref() == Some(name))
        .unwrap_or_else(|| panic!("function `{name}` is missing from the module"))
}

/// First item of `kind` at or below `item`. An arrow closure is not always a
/// direct member of the body that contains its statement, so the search is
/// depth-first rather than a `members` filter.
fn find_item(item: &Item, kind: ItemKind) -> Option<&Item> {
    if item.kind == kind {
        return Some(item);
    }
    item.members
        .iter()
        .find_map(|member| find_item(member, kind))
}

/// The source text an item's own range covers.
fn item_text<'a>(source: &'a str, item: &Item) -> &'a str {
    range_text(source, item.range)
}

/// The source text a byte range covers.
fn range_text(source: &str, range: TextRange) -> &str {
    &source[u32::from(range.start()) as usize..u32::from(range.end()) as usize]
}

/// Success: a semicolon-less `let` whose initializer is complete at the end of
/// the line ends the declaration there, and the next statement parses as a
/// sibling — the reference reports **no** diagnostics for any of these.
#[test]
fn line_break_ends_a_semicolon_less_declaration_before_the_next_statement() {
    for (source, declaration) in [
        // `sampleFeatureC/AuthenticationPage.ets:97-98` — a call follows.
        (
            "function f() {\n  let tmp = new Info()\n  RouterMange.start()\n}",
            "let tmp = new Info()",
        ),
        // `newsSolutionFeature/components/Comment.ets:13-14` — a `return`.
        (
            "function f() {\n  let tmp = new Info()\n  return tmp\n}",
            "let tmp = new Info()",
        ),
        // An `if` opens a statement just like any value statement does.
        (
            "function f() {\n  let tmp = new Info()\n  if (tmp) { g() }\n}",
            "let tmp = new Info()",
        ),
        // `sampleFeatureI/utils/PreferencesUtil.ets:48-50` — `await`.
        (
            "async function f() {\n  let pref = await get()\n  await pref.put('k')\n}",
            "let pref = await get()",
        ),
        // The module scope takes the same boundary.
        (
            "let tmp = new Info()\nRouterMange.start()",
            "let tmp = new Info()",
        ),
    ] {
        let tree = assert_clean(source);
        assert_eq!(
            declaration_texts(&tree),
            [declaration.to_string()],
            "the declaration must stop at the line break: {source:?}"
        );
    }

    // Class-member `const` declarations take the same boundary: each member is
    // its own declaration rather than one list spanning the line break.
    let members = assert_clean("class C {\n  const x = 1\n  const y = 2\n}");
    assert_eq!(declaration_texts(&members), ["const x = 1", "const y = 2"]);
}

/// Boundary (legal): a genuine multi-declarator list is not broken by the line
/// break — the comma is tested before the terminator, exactly as the
/// reference's `parseDelimitedList` does, so a separator on either side of the
/// break keeps one declaration with both declarators.
#[test]
fn multi_declarator_lists_span_line_breaks_in_both_directions() {
    for source in ["let a = 1,\n b = 2", "let a = 1\n, b = 2"] {
        let tree = assert_clean(source);
        assert_eq!(
            declaration_texts(&tree),
            [source.to_string()],
            "one declaration list: {source:?}"
        );
        assert_eq!(
            node_texts(&tree, SyntaxKind::VariableDeclarator).len(),
            2,
            "both declarators belong to the one list: {source:?}"
        );
    }
}

/// Boundary (legal): a token that continues the initializer is consumed by the
/// expression, so no boundary is ever tested — the reference is silent for
/// all of these too.
#[test]
fn line_break_before_a_continuation_token_does_not_end_the_declaration() {
    let operator = assert_clean("function f() { let a = 1\n+ 2 }");
    assert_eq!(
        declaration_texts(&operator),
        ["let a = 1\n+ 2"],
        "the binary operator continues the initializer"
    );

    let call = assert_clean("function f() { let a = g()\n(x) }");
    assert_eq!(declaration_texts(&call), ["let a = g()\n(x)"]);

    let member = assert_clean("function f() { let a = b\n.c }");
    assert_eq!(declaration_texts(&member), ["let a = b\n.c"]);

    let index = assert_clean("function f() { let a = b\n[0] }");
    assert_eq!(declaration_texts(&index), ["let a = b\n[0]"]);

    // A type-only declarator has no initializer, so the boundary is the
    // following statement's first token: `next` still ends the list.
    let typed = assert_clean("function f() { let a: number\nnext() }");
    assert_eq!(declaration_texts(&typed), ["let a: number"]);
}

/// Failure: the separator is still required *within* one line. The reference
/// anchors TS 1005 "',' expected." on the offending token, so the assertion
/// pins the exact range rather than only the code — a fix that widened the
/// terminator to every token would lose the diagnostic entirely.
#[test]
fn same_line_missing_separator_still_reports_the_comma_at_the_token() {
    // The reference's own offsets (0-based UTF-16, half-open): `b` is
    // `[25,26)`. Every source here is ASCII, so the parser's byte offsets are
    // the same numbers.
    assert_eq!(
        errors_of("function f() { let a = 1 b = 2 }"),
        ["LexCommaExpected 25..26 ',' expected."]
    );
    // Later in a real list: the first comma is fine, `c` is the gap.
    assert_eq!(
        errors_of("function f() { let a = 1, b = 2 c = 3 }"),
        ["LexCommaExpected 32..33 ',' expected."]
    );
    // The strong-declaration shape the checker already pinned keeps its
    // whole-token anchor.
    assert_eq!(
        errors_of("const a = 1 const b = 2"),
        ["LexCommaExpected 12..17 ',' expected."]
    );
}

/// Failure: the duplicate-binding check belongs to one declaration list and
/// must survive the wider terminator. `let a = 1, a = 2` binds `a` twice in
/// one list (the reference reports it in the binder, not the parser, so no
/// parse diagnostic exists to compare with — this stage's parse-level check
/// is the pinned one).
#[test]
fn duplicate_name_in_one_declaration_list_is_still_reported() {
    assert_eq!(
        errors_of("function f() { let a = 1, a = 2 }"),
        ["UnexpectedToken 26..27 duplicate binding identifier 'a'"]
    );
    // A duplicate across two *statements* is a different scope question and
    // stays out of this check: the line break now ends the first list, so the
    // second `a` is a fresh declaration with a fresh name vec.
    assert!(
        errors_of("let a = 1\nlet a = 2")
            .iter()
            .all(|error| !error.contains("duplicate binding")),
        "separate statements must not share the within-list duplicate check"
    );
}

/// Cleanup: the module item list keeps both statements, so nothing the fix
/// ends early is dropped from the tree or re-promoted into the wrong owner.
#[test]
fn the_following_statement_stays_a_sibling_statement() {
    let parsed = parse("function f() {\n  let tmp = new Info()\n  RouterMange.start()\n}");
    assert_eq!(
        parsed.green.text(),
        "function f() {\n  let tmp = new Info()\n  RouterMange.start()\n}"
    );
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);

    let function = &parsed.module.items[0];
    assert_eq!(function.members.len(), 2, "the body keeps both statements");
    assert_eq!(function.members[0].name.as_deref(), Some("tmp"));
    assert_eq!(
        function.members[1].kind,
        arkts_lsp::syntax::ItemKind::Statement
    );
}

/// The parse-level error kind is the one the checker maps to TS 1005, so the
/// boundary tests above assert the same fact the CLI publishes.
#[test]
fn the_same_line_separator_report_keeps_its_error_kind() {
    let parsed = parse("function f() { let a = 1 b = 2 }");
    assert_eq!(
        parsed
            .errors
            .iter()
            .map(|error| error.kind)
            .collect::<Vec<_>>(),
        [Some(SyntaxErrorKind::LexCommaExpected)]
    );
}

/// `SamplePage.ets:28-34` of `sample-project` at
/// `398dd98e6b7f292d00b8cdfcf3a343ef55d97dce`, byte for byte — the case issue
///  added to its acceptance list.
///
/// The reference parser is silent for it (recorded with
/// `tests/reference/syntax/typescript_syntax_oracle.js` against the installed
/// `api-26.0.0.105-ide-26.0.0.851` TypeScript 4.9.5 in ETS mode), and adding
/// the `;` to the declaration changes nothing, so both the diagnostics and the
/// tree shape are pinned below.
const SAMPLE_PAGE: &str = concat!(
    "function formatData(data: SampleData[]) {\n",
    "  let sampleData: ArrayList<SampleData> = new ArrayList()\n",
    "  data.forEach(item => {\n",
    "    sampleData.add(item)\n",
    "  })\n",
    "  return sampleData\n",
    "}\n",
);

/// The semicolon variant of [`SAMPLE_PAGE`]: the same source with the
/// one `;` the acceptance criterion contrasts against.
fn sample_page_with_semicolon() -> String {
    SAMPLE_PAGE.replace("= new ArrayList()\n", "= new ArrayList();\n")
}

/// Success, CST and binding coverage for the acceptance item adds:
/// a typed, semicolon-less declaration, then a `forEach` whose
/// argument is a single-parameter arrow closure over the declared binding,
/// then the `return` of that binding.
///
/// Everything the criterion asks for is asserted here: the declaration ends at
/// the line break (it neither swallows the call nor re-reads the arrow as a
/// declarator), the arrow keeps its parameter binding and brace body, the
/// closure body keeps its statement, and the `return` is a sibling of the call
/// rather than part of the closure.
#[test]
fn the_sample_page_shape_keeps_its_arrow_parameter_body_and_return() {
    let source = SAMPLE_PAGE;

    // The declaration ends at the line break, and the closure is one
    // `ArrowFunctionExpression` with its parameter, arrow and body.
    let tree = assert_clean(source);
    assert_eq!(
        declaration_texts(&tree),
        ["let sampleData: ArrayList<SampleData> = new ArrayList()"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["item => {\n    sampleData.add(item)\n  }"]
    );

    let parsed = parse(source);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    let function = function_item(&parsed.module, "formatData");

    // The declaration's binding range covers exactly the bound name, and the
    // declaration is one member of the function body.
    let declaration = function
        .members
        .iter()
        .find(|member| member.kind == ItemKind::Let)
        .expect("the `let sampleData` declaration is a member of the function body");
    assert_eq!(
        item_text(source, declaration),
        "let sampleData: ArrayList<SampleData> = new ArrayList()"
    );
    let binding_at = source
        .find("sampleData")
        .expect("the binding is in the source");
    let binding_range = declaration
        .name_range
        .expect("the declaration binds a name");
    assert_eq!(
        (
            u32::from(binding_range.start()) as usize,
            u32::from(binding_range.end()) as usize,
        ),
        (binding_at, binding_at + "sampleData".len()),
        "the declaration's binding range covers exactly `sampleData`"
    );
    assert_eq!(
        declaration
            .members
            .iter()
            .map(|member| member.name.as_deref())
            .collect::<Vec<_>>(),
        [Some("sampleData")],
        "the declaration list keeps exactly the one declarator"
    );

    // The arrow closure: one parameter, its own binding range, and a brace
    // body that covers the body statement.
    let arrow = find_item(function, ItemKind::ArrowFunction)
        .expect("the `forEach` argument's arrow closure is recorded");
    assert_eq!(
        item_text(source, arrow),
        "item => {\n    sampleData.add(item)\n  }"
    );
    let signature = arrow
        .signature
        .as_ref()
        .expect("the arrow carries its parameter list");
    assert_eq!(
        signature.parameters.len(),
        1,
        "the arrow takes one parameter"
    );
    let parameter = &signature.parameters[0];
    assert_eq!(parameter.binding.kind, BindingKind::Identifier);
    assert_eq!(parameter.binding.name.as_deref(), Some("item"));
    let parameter_at = source
        .find("item =>")
        .expect("the parameter is in the source");
    let parameter_range = parameter
        .binding
        .name_range
        .expect("the arrow parameter binds a name");
    assert_eq!(
        (
            u32::from(parameter_range.start()) as usize,
            u32::from(parameter_range.end()) as usize,
        ),
        (parameter_at, parameter_at + "item".len()),
        "the arrow parameter's binding range covers exactly `item`"
    );
    let body_range = arrow.body_range.expect("the arrow body is a brace block");
    assert_eq!(
        range_text(source, body_range),
        "{\n    sampleData.add(item)\n  }",
        "the arrow's body range covers the whole closure body"
    );
    assert!(
        arrow.range.start() <= body_range.start() && body_range.end() <= arrow.range.end(),
        "the closure body range is inside the arrow's range"
    );
    let body_statement =
        find_item(arrow, ItemKind::Statement).expect("the closure body keeps its statement");
    assert_eq!(
        item_text(source, body_statement),
        "sampleData.add(item)",
        "the closure body's statement is the captured `add` call"
    );

    // The call and the `return` are the siblings of the declaration: the
    // `return` is a direct member of the function body, it follows the call,
    // and it is not inside the closure.
    let call = function
        .members
        .iter()
        .find(|member| {
            member.kind == ItemKind::Statement
                && item_text(source, member).starts_with("data.forEach")
        })
        .expect("the `forEach` call is a sibling statement");
    let returned = function
        .members
        .iter()
        .find(|member| {
            member.kind == ItemKind::Statement && item_text(source, member) == "return sampleData"
        })
        .expect("the `return sampleData` is a sibling statement of the call");
    assert!(declaration.range.start() < call.range.start());
    assert!(call.range.end() <= returned.range.start());
    assert!(
        !item_text(source, arrow).contains("return"),
        "the `return` must not be inside the arrow closure"
    );
}

/// Boundary: the acceptance criterion's own contrast — the same source with
/// the declaration's `;` present parses to the same items after the
/// declaration, so the fix adds no behavior the semicolon form did not have.
#[test]
fn the_semicolon_variant_of_the_sample_page_shape_parses_identically() {
    let with_semicolon = sample_page_with_semicolon();
    let without = parse(SAMPLE_PAGE);
    let with = parse(&with_semicolon);
    assert!(without.errors.is_empty(), "{:?}", without.errors);
    assert!(with.errors.is_empty(), "{:?}", with.errors);

    // The declaration text is the one difference a reader sees.
    assert_eq!(
        declaration_texts(&without.green),
        ["let sampleData: ArrayList<SampleData> = new ArrayList()"]
    );
    assert_eq!(
        declaration_texts(&with.green),
        ["let sampleData: ArrayList<SampleData> = new ArrayList();"]
    );

    // Every item after it is the same shape: the closure and its binding, the
    // statement kinds and the sibling texts.
    assert_eq!(
        node_texts(&without.green, SyntaxKind::ArrowFunctionExpression),
        node_texts(&with.green, SyntaxKind::ArrowFunctionExpression)
    );
    let shape = |source: &str| {
        let parsed = parse(source);
        let function = function_item(&parsed.module, "formatData");
        let arrow = find_item(function, ItemKind::ArrowFunction).expect("the arrow closure");
        let signature = arrow.signature.as_ref().expect("the parameter list");
        (
            item_text(source, arrow).to_string(),
            range_text(source, arrow.body_range.expect("the brace body")).to_string(),
            signature.parameters.len(),
            signature.parameters[0].binding.name.clone(),
            signature.parameters[0]
                .binding
                .name_range
                .map(|range| range_text(source, range).to_string()),
            function
                .members
                .iter()
                .filter(|member| member.kind != ItemKind::ArrowFunction)
                .map(|member| item_text(source, member).to_string())
                .collect::<Vec<_>>(),
        )
    };
    let without_shape = shape(SAMPLE_PAGE);
    let with_shape = shape(&with_semicolon);
    assert_eq!(
        without_shape.0, with_shape.0,
        "the closure text is the same"
    );
    assert_eq!(
        without_shape.1, with_shape.1,
        "the closure body is the same"
    );
    assert_eq!(without_shape.2, with_shape.2, "one parameter either way");
    assert_eq!(
        without_shape.3, with_shape.3,
        "the parameter binds `item` either way"
    );
    assert_eq!(
        without_shape.5[1..],
        with_shape.5[1..],
        "the call and the `return` after the declaration are the same statements"
    );
    assert_eq!(
        with_shape.5,
        [
            "let sampleData: ArrayList<SampleData> = new ArrayList();",
            "data.forEach(item => {\n    sampleData.add(item)\n  })",
            "return sampleData",
        ],
        "the semicolon form keeps the call and the `return` as siblings"
    );
    assert_eq!(
        without_shape.4, with_shape.4,
        "the parameter's binding range covers `item` in both sources"
    );
}

/// Boundary: the minimal forms of the same construct — a `forEach` whose only
/// argument is a one-parameter arrow closure, with a brace body and with an
/// expression body — end the preceding declaration at the line break and stay
/// sibling statements. The reference parser is silent for both.
#[test]
fn a_minimal_single_parameter_arrow_closure_is_a_sibling_statement() {
    let brace = concat!(
        "function f() {\n",
        "  let acc = 0\n",
        "  list.forEach(item => {\n",
        "    acc += item\n",
        "  })\n",
        "  return acc\n",
        "}",
    );
    let tree = assert_clean(brace);
    assert_eq!(declaration_texts(&tree), ["let acc = 0"]);
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["item => {\n    acc += item\n  }"]
    );
    let parsed = parse(brace);
    let function = function_item(&parsed.module, "f");
    let arrow = find_item(function, ItemKind::ArrowFunction).expect("the arrow closure");
    assert_eq!(
        arrow
            .signature
            .as_ref()
            .expect("the parameter list")
            .parameters
            .len(),
        1
    );
    assert_eq!(
        arrow
            .signature
            .as_ref()
            .expect("the parameter list")
            .parameters[0]
            .binding
            .name
            .as_deref(),
        Some("item")
    );
    assert!(
        function
            .members
            .iter()
            .any(|member| item_text(brace, member) == "return acc"),
        "the `return` is a direct sibling of the call"
    );

    let expression = concat!(
        "function f() {\n",
        "  let acc = 0\n",
        "  list.forEach(item => item)\n",
        "  return acc\n",
        "}",
    );
    let tree = assert_clean(expression);
    assert_eq!(declaration_texts(&tree), ["let acc = 0"]);
    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["item => item"]
    );
    let parsed: ParseOutput = parse(expression);
    let function = function_item(&parsed.module, "f");
    assert!(
        function
            .members
            .iter()
            .any(|member| item_text(expression, member) == "return acc"),
        "the expression-bodied closure leaves the `return` a sibling too"
    );
}
