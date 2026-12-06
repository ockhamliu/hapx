//! `export = <expression>;` syntax modeling (gap plan §7 item 10 N3
//! follow-up, §9.10): the reference parser accepts the CommonJS-style export
//! assignment as a first-class `ExportAssignment` node.
//!
//! Reference evidence (DevEco 26.0.0.821, customized TypeScript
//! `4.9.5-h1.AllScenario.devecostudio.r578`, ETS, parse-only probe):
//!
//! * `export = f;` / `export = { a: 1 };` are `ExportAssignment` nodes whose
//!   child is the parsed expression, with **zero parse diagnostics**; the
//!   ESNext checker later reports TS 1203 ("Export assignment cannot be used
//!   when targeting ECMAScript modules").
//! * `export =` at end of file reports TS 1109 `Expression expected.`
//!   zero-width at EOF.
//! * `export = ;` reports TS 1109 anchored on the `;` and still consumes it as
//!   the statement terminator.
//! * `export =\nconst after = 1;` reports TS 1109 anchored on the whole
//!   `const` token and keeps the declaration as a sibling.
//! * `export = f\nconst after = 1;` is clean (the assignment ends at the line
//!   break) and keeps the sibling.
//! * `export = 1, 2;` reports TS 1005 `';' expected.` on the comma: the
//!   assignment expression is assignment-level, so a top-level comma cannot
//!   continue it.

use arkts_lsp::analysis::item_tree::ItemTree;
use arkts_lsp::syntax::error::SyntaxErrorKind;
use arkts_lsp::syntax::{ItemKind, ParseConfig, ParseOutput, SyntaxKind, parse, parse_with_config};
use arkts_lsp::text::TextRange;
use arkts_lsp_test_support::parsing::find_node;
use arkts_lsp_test_support::parsing::root_child_kinds;

fn error_texts(source: &str, output: &ParseOutput) -> Vec<String> {
    output
        .errors
        .iter()
        .map(|error| {
            source[usize::from(error.range.start())..usize::from(error.range.end())].to_string()
        })
        .collect()
}

#[test]
fn export_assignment_parses_clean_with_a_first_class_node() {
    let source = "export = f;";
    let output = parse(source);
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(
        root_child_kinds(&output.green),
        [SyntaxKind::ExportAssignment]
    );
    let assignment = find_node(&output.green, SyntaxKind::ExportAssignment).expect("node");
    assert_eq!(assignment.text(), source);
    assert_eq!(
        find_node(&assignment, SyntaxKind::IdentifierExpression)
            .map(|node| node.text())
            .as_deref(),
        Some("f")
    );

    // The expression is the existing Pratt grammar: object literals,
    // calls/member access and arrow functions all lower inside the node.
    let source = "export = { a: 1 };";
    let output = parse(source);
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    let assignment = find_node(&output.green, SyntaxKind::ExportAssignment).expect("node");
    assert_eq!(assignment.text(), source);
    assert!(find_node(&assignment, SyntaxKind::ObjectExpression).is_some());

    let source = "const before = 1;\nexport = before;\nconst after = 2;\n";
    let output = parse(source);
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(
        root_child_kinds(&output.green),
        [
            SyntaxKind::VariableDeclaration,
            SyntaxKind::ExportAssignment,
            SyntaxKind::VariableDeclaration,
        ]
    );
    let names: Vec<Option<&str>> = output
        .module
        .items
        .iter()
        .map(|item| item.name.as_deref())
        .collect();
    assert_eq!(names, [Some("before"), None, Some("after")]);
    assert_eq!(output.module.items[1].kind, ItemKind::ExportAssignment);

    // Lowering records no declaration and — unlike a bare `export` token —
    // no anonymous default export: the reference `export =` declares no name
    // and never joins the module's named export table.
    let tree = ItemTree::lower(&output);
    assert!(tree.find_by_name("export").is_none(), "{:?}", tree.items);
    assert!(tree.exports.is_empty(), "{:?}", tree.exports);
    assert!(tree.stars.is_empty());
    assert!(tree.imports.is_empty());
    let entry_names: Vec<Option<&str>> =
        tree.items.iter().map(|item| item.name.as_deref()).collect();
    assert_eq!(entry_names, [Some("before"), Some("after")]);

    // The binder and document symbols see the two declarations only: the
    // assignment declares no name, so it adds no symbol and no child scope.
    let scope = arkts_lsp::analysis::scope::bind_parsed(&output);
    let names: Vec<&str> = scope
        .symbols
        .iter()
        .map(|symbol| symbol.name.as_str())
        .collect();
    assert_eq!(names, ["before", "after"]);
}

#[test]
fn export_assignment_expression_shapes_and_asi_stay_clean() {
    for (source, expression) in [
        ("export = ns.member(1);", SyntaxKind::CallExpression),
        ("export = () => 1;", SyntaxKind::ArrowFunctionExpression),
        ("export = 1 + 2;", SyntaxKind::BinaryExpression),
        ("export = [1, 2];", SyntaxKind::ArrayExpression),
    ] {
        let output = parse(source);
        assert!(output.errors.is_empty(), "{source}: {:?}", output.errors);
        let assignment = find_node(&output.green, SyntaxKind::ExportAssignment).expect("node");
        assert_eq!(assignment.text(), source, "{source}");
        assert!(
            find_node(&assignment, expression).is_some(),
            "{source}: missing {expression:?} in {}",
            assignment.text()
        );
    }

    // A leading decorator stays on the item (the reference keeps the
    // `Decorator` child inside its `ExportAssignment` node).
    let source = "@dec export = f;";
    let output = parse(source);
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(output.module.items[0].decorators[0].name, "dec");
    let assignment = find_node(&output.green, SyntaxKind::ExportAssignment).expect("node");
    assert_eq!(assignment.text(), source);

    // No semicolon before a line-break-separated declaration is ASI: the
    // assignment ends at the expression and the declaration stays a sibling.
    let source = "export = f\nconst after = 1;";
    let output = parse(source);
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(
        root_child_kinds(&output.green),
        [
            SyntaxKind::ExportAssignment,
            SyntaxKind::VariableDeclaration
        ]
    );
    let assignment = find_node(&output.green, SyntaxKind::ExportAssignment).expect("node");
    assert_eq!(assignment.text(), "export = f");
}

#[test]
fn export_assignment_without_expression_reports_expression_expected() {
    // EOF: TS 1109 anchored zero-width at end of file, the node still ends
    // the statement.
    let source = "export =";
    let output = parse(source);
    assert_eq!(output.errors.len(), 1, "{:?}", output.errors);
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::ExpressionExpected)
    );
    assert_eq!(error_texts(source, &output), [""]);
    assert_eq!(
        u32::from(output.errors[0].range.start()),
        source.len() as u32
    );
    let assignment = find_node(&output.green, SyntaxKind::ExportAssignment).expect("node");
    assert_eq!(assignment.text(), source);

    // A `;` right after `=` anchors the report on the `;` and still consumes
    // it as the statement terminator (the reference node spans the `;`).
    let source = "export = ;";
    let output = parse(source);
    assert_eq!(output.errors.len(), 1, "{:?}", output.errors);
    assert_eq!(error_texts(source, &output), [";"]);
    let assignment = find_node(&output.green, SyntaxKind::ExportAssignment).expect("node");
    assert_eq!(assignment.text(), source);

    // A broken operand keeps the assignment-level expression recovery: one
    // 1109 on the `;`, the partial binary expression stays in the node.
    let source = "export = 1 + ;";
    let output = parse(source);
    assert_eq!(output.errors.len(), 1, "{:?}", output.errors);
    assert_eq!(error_texts(source, &output), [";"]);
    let assignment = find_node(&output.green, SyntaxKind::ExportAssignment).expect("node");
    assert_eq!(assignment.text(), source);
    assert!(find_node(&assignment, SyntaxKind::BinaryExpression).is_some());

    // A top-level comma cannot continue the assignment expression: TS 1005
    // `';' expected.` on the comma, and the statement ends at its expression
    // so the `2;` remainder re-parses as the next item.
    let source = "export = 1, 2;";
    let output = parse(source);
    assert_eq!(output.errors.len(), 1, "{:?}", output.errors);
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::LexTokenExpected)
    );
    assert_eq!(output.errors[0].message, "';' expected.");
    assert_eq!(error_texts(source, &output), [","]);
    let assignment = find_node(&output.green, SyntaxKind::ExportAssignment).expect("node");
    assert_eq!(assignment.text(), "export = 1");
}

#[test]
fn export_assignment_recovery_keeps_following_declarations() {
    // A newline followed by a declaration: the report is anchored on the
    // `const` token (the reference range), the assignment ends before it,
    // and the declaration survives as a sibling.
    let source = "export =\nconst after = 1;";
    let output = parse(source);
    assert_eq!(output.errors.len(), 1, "{:?}", output.errors);
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::ExpressionExpected)
    );
    assert_eq!(error_texts(source, &output), ["const"]);
    assert_eq!(
        root_child_kinds(&output.green),
        [
            SyntaxKind::ExportAssignment,
            SyntaxKind::VariableDeclaration
        ]
    );
    // The item span stops at the `=` (the reference node is `[0, 8)`); the
    // statement-terminating newline is trivia the empty missing-expression
    // node carries inside the lossless node text.
    let assignment = find_node(&output.green, SyntaxKind::ExportAssignment).expect("node");
    assert_eq!(assignment.text().trim_end(), "export =");
    assert_eq!(
        output.module.items[0].range,
        TextRange::new(0u32.into(), 8u32.into())
    );
    assert!(output.module.items[1].name.as_deref() == Some("after"));
    let tree = ItemTree::lower(&output);
    assert!(tree.find_by_name("after").is_some(), "{:?}", tree.items);
    assert!(tree.exports.is_empty(), "{:?}", tree.exports);

    // A broken operand before the sibling declaration: only the expression
    // report, and the sibling stays.
    let source = "export = 1 + ;\nconst after = 1;";
    let output = parse(source);
    assert_eq!(output.errors.len(), 1, "{:?}", output.errors);
    assert_eq!(error_texts(source, &output), [";"]);
    assert_eq!(
        root_child_kinds(&output.green),
        [
            SyntaxKind::ExportAssignment,
            SyntaxKind::VariableDeclaration
        ]
    );
    assert!(output.module.items[1].name.as_deref() == Some("after"));

    // The configuration-typed sibling shape stays clean and complete.
    let source = "export = f;\nconst after: number = 1;";
    let output = parse_with_config(source, ParseConfig::arkts());
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    let tree = ItemTree::lower(&output);
    let after = tree.find_by_name("after").expect("sibling entry");
    assert_eq!(
        output.module.items[1].name_range,
        Some(after.name_range),
        "the ItemTree entry keeps the declaration's name span"
    );
}
