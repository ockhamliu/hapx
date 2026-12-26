use arkts_lsp::analysis::diagnostics::DiagnosticCode;
use arkts_lsp::features::diagnostics::stages::syntax_diagnostics;
use arkts_lsp::syntax::{
    GreenElement, GreenNode, ItemKind, ParseConfig, SyntaxKind, error::SyntaxErrorKind, parse,
    parse_with_config,
};
use arkts_lsp_test_support::parsing::assert_clean;
use arkts_lsp_test_support::parsing::node_texts;
use arkts_lsp_test_support::parsing::root_child_kinds;

/// Count the missing-close-brace diagnoses, both shapes: the spanning
/// `MissingBrace` report for a body unclosed at a non-EOF boundary and the
/// zero-width TS 1005 "'}' expected." the reference anchors at end of file
/// (oracle `arkui-component-unclosed-body`).
fn missing_brace_count(errors: &[arkts_lsp::syntax::SyntaxError]) -> usize {
    errors
        .iter()
        .filter(|error| {
            error.kind == Some(SyntaxErrorKind::MissingBrace)
                || (error.kind == Some(SyntaxErrorKind::LexTokenExpected)
                    && error.message == "'}' expected.")
        })
        .count()
}

fn assert_contains_node_text(root: &GreenNode, kind: SyntaxKind, expected: &str) {
    let texts = node_texts(root, kind);
    assert!(
        texts.iter().any(|text| text == expected),
        "expected {kind:?} containing {expected:?}, got {texts:?}"
    );
}

#[test]
fn control_flow_and_value_statements_have_native_nodes() {
    let tree = assert_clean(
        "if (ready) { return value; } else { throw failure; }\nwhile (pending) { continue; }\ndo { break; } while (again);",
    );
    assert_eq!(node_texts(&tree, SyntaxKind::IfStatement).len(), 1);
    assert_eq!(node_texts(&tree, SyntaxKind::WhileStatement).len(), 1);
    assert_eq!(node_texts(&tree, SyntaxKind::DoWhileStatement).len(), 1);
    assert_eq!(
        node_texts(&tree, SyntaxKind::ReturnStatement),
        ["return value;"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ThrowStatement),
        ["throw failure;"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ContinueStatement),
        ["continue;"]
    );
    assert_eq!(node_texts(&tree, SyntaxKind::BreakStatement), ["break;"]);
}

/// Every statement owns exactly one statement-layer node (plan §7.9 item 3):
/// a plain expression statement is a single `ExpressionStatement` whose
/// child is its expression, and control-flow statements appear directly
/// without an extra `ExpressionStatement` wrapper around them.
#[test]
fn statements_have_a_single_statement_layer() {
    let source = "ready();";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ExpressionStatement),
        ["ready();"]
    );
    let statement =
        first_node(&parsed.green, SyntaxKind::ExpressionStatement).expect("expression statement");
    assert_eq!(
        child_node_kinds(&statement),
        [SyntaxKind::CallExpression],
        "the statement must not nest a second statement layer"
    );

    let source = "function f() {\n  if (ready) { work(); }\n  return value;\n}";
    let tree = assert_clean(source);
    let function = first_node(&tree, SyntaxKind::FunctionDeclaration).expect("function");
    assert_eq!(
        child_node_kinds(&function),
        [SyntaxKind::IfStatement, SyntaxKind::ReturnStatement,],
        "control-flow statements stand alone in the body without an extra wrapper"
    );
}

fn first_node(root: &GreenNode, kind: SyntaxKind) -> Option<GreenNode> {
    if root.kind() == kind {
        return Some(root.clone());
    }
    root.children().into_iter().find_map(|child| match child {
        GreenElement::Node(child) => first_node(&child, kind),
        GreenElement::Token(_) => None,
    })
}

fn child_node_kinds(node: &GreenNode) -> Vec<SyntaxKind> {
    node.children()
        .iter()
        .filter_map(|child| match child {
            GreenElement::Node(child) => Some(child.kind()),
            GreenElement::Token(_) => None,
        })
        .collect()
}

#[test]
fn for_switch_and_try_forms_are_structural_and_lossless() {
    let tree = assert_clean(
        "for (let i = 0; i < 3; i++) { run(i); }\nfor (const item of items) { use(item); }\nfor (const key in map) { use(key); }\nswitch (kind) { case 1: break; default: throw failure; }\ntry { work(); } catch (error) { recover(error); } finally { cleanup(); }",
    );
    assert_eq!(node_texts(&tree, SyntaxKind::ForStatement).len(), 1);
    assert_eq!(node_texts(&tree, SyntaxKind::ForOfStatement).len(), 1);
    assert_eq!(node_texts(&tree, SyntaxKind::ForInStatement).len(), 1);
    assert_eq!(node_texts(&tree, SyntaxKind::SwitchStatement).len(), 1);
    assert_eq!(node_texts(&tree, SyntaxKind::TryStatement).len(), 1);
}

#[test]
fn malformed_condition_does_not_swallow_following_declaration() {
    let source = "if (ready { return value; }\nconst after = ready;";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert!(!parsed.errors.is_empty());
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("after"))
    );
}

#[test]
fn function_and_method_bodies_use_the_statement_parser() {
    let source = "function run(ready: boolean): void { if (ready) { return; } let value = 1; value = value + 1; }\nclass Worker { work(): void { while (active) { tick(); } } }";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert_eq!(node_texts(&parsed.green, SyntaxKind::IfStatement).len(), 1);
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::WhileStatement).len(),
        1
    );

    let function = &parsed.module.items[0];
    assert_eq!(function.kind, ItemKind::Function);
    assert!(
        function
            .members
            .iter()
            .any(|item| item.kind == ItemKind::Let),
        "{:?}",
        function.members
    );
    assert!(
        function
            .members
            .iter()
            .all(|item| item.kind != ItemKind::Field),
        "block assignments must not be classified as class fields"
    );
}

#[test]
fn malformed_function_statement_preserves_the_next_declaration() {
    let source = "function run() { if (ready { return; } }\nconst after = ready;";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert!(!parsed.errors.is_empty());
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("after"))
    );
}

#[test]
fn missing_function_body_brace_recovers_at_module_only_declaration() {
    let source = "function broken() { return value;\nexport const after = value;";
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
fn nested_missing_braces_recover_at_static_import() {
    let source = "function broken() { if (ready) { work();\nimport { value } from './model';";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source);
    assert!(
        parsed
            .errors
            .iter()
            .filter(|error| {
                error.kind == Some(arkts_lsp::syntax::error::SyntaxErrorKind::MissingBrace)
            })
            .count()
            >= 2
    );
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.kind == ItemKind::Import)
    );
}

#[test]
fn unclosed_nested_block_keeps_sibling_statements_as_distinct_nodes() {
    // The nested block is never closed, so the following `}` closes the block
    // and the function body itself stays open until the end of the file. The
    // statements must survive as distinct nodes and the recovery must not
    // turn them into error soup or promote them past the function.
    let source = "function f() {\n  { prepare();\n  finish();\n}\nconst b = 2;\n";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(
        missing_brace_count(&parsed.errors),
        1,
        "exactly the unclosed function body is diagnosed: {:?}",
        parsed.errors
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BlockStatement),
        ["{ prepare();\n  finish();\n}"]
    );
    // Call statements own a single statement layer each (plan §7.9 item 3):
    // the `CallExpression` item wrapper spans the statement including the
    // semicolon, the Pratt call node sits inside it, and no redundant
    // `ExpressionStatement` remains.
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::CallExpression),
        ["prepare();", "prepare()", "finish();", "finish()"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::VariableDeclaration),
        ["const b = 2;"],
        "the following declaration must survive as its own node"
    );
    assert_eq!(
        root_child_kinds(&parsed.green),
        [SyntaxKind::FunctionDeclaration],
        "brace counting keeps the trailing statement inside the recovered body"
    );
}

#[test]
fn unclosed_nested_block_recovers_at_static_import_without_losing_module_items() {
    let source =
        "function f() {\n  { prepare();\nimport { value } from './model';\nconst after = value;\n";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(
        missing_brace_count(&parsed.errors),
        2,
        "the nested block and the function body are both unclosed: {:?}",
        parsed.errors
    );
    assert_eq!(
        root_child_kinds(&parsed.green),
        [
            SyntaxKind::FunctionDeclaration,
            SyntaxKind::ImportDeclaration,
            SyntaxKind::VariableDeclaration,
        ]
    );
    let import = parsed
        .module
        .items
        .iter()
        .find(|item| item.kind == ItemKind::Import)
        .expect("import must be its own top-level item");
    assert_eq!(import.name.as_deref(), Some("value"));
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("after")),
        "module top level after the function must survive recovery"
    );
}

#[test]
fn unclosed_module_block_recovers_at_static_import_boundary() {
    let source = "{ prepare();\nimport { x } from './x';\nconst after = x;\n";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(
        missing_brace_count(&parsed.errors),
        1,
        "{:?}",
        parsed.errors
    );
    assert_eq!(
        root_child_kinds(&parsed.green),
        [
            SyntaxKind::BlockStatement,
            SyntaxKind::ImportDeclaration,
            SyntaxKind::VariableDeclaration,
        ]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BlockStatement),
        ["{ prepare();"]
    );
}

#[test]
fn missing_function_brace_recovers_at_static_import_and_keeps_following_items() {
    let source = "function f() { const a = 1; return a;\nimport { x } from './x';\nconst b = 2;\n";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(
        missing_brace_count(&parsed.errors),
        1,
        "the boundary must stay stable instead of cascading: {:?}",
        parsed.errors
    );
    let function = &parsed.module.items[0];
    assert_eq!(function.kind, ItemKind::Function);
    assert_eq!(
        function
            .members
            .iter()
            .map(|member| member.kind)
            .collect::<Vec<_>>(),
        [ItemKind::Const, ItemKind::Statement],
        "the function body keeps the statements before the boundary"
    );
    assert_eq!(function.members[0].name.as_deref(), Some("a"));
    let error = parsed
        .errors
        .iter()
        .find(|error| error.kind == Some(SyntaxErrorKind::MissingBrace))
        .expect("missing brace error");
    assert_eq!(
        usize::from(error.range.start()),
        source.find('{').expect("body brace"),
        "the error range starts at the unclosed body brace"
    );
    assert_eq!(
        usize::from(error.range.end()),
        source.find("\nimport").expect("import boundary") + 1,
        "the error range ends at the static import boundary"
    );
    assert_eq!(
        root_child_kinds(&parsed.green),
        [
            SyntaxKind::FunctionDeclaration,
            SyntaxKind::ImportDeclaration,
            SyntaxKind::VariableDeclaration,
        ]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ImportDeclaration),
        ["import { x } from './x';"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::VariableDeclaration),
        ["const a = 1;", "const b = 2;"],
        "the local const and the following top-level const are distinct nodes"
    );
}

#[test]
fn missing_function_brace_recovers_at_static_export_item() {
    let source = "function f() { const a = 1;\nexport function next() {}\n";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(
        missing_brace_count(&parsed.errors),
        1,
        "{:?}",
        parsed.errors
    );
    assert_eq!(
        root_child_kinds(&parsed.green),
        [
            SyntaxKind::FunctionDeclaration,
            SyntaxKind::FunctionDeclaration
        ],
        "`export function` is projected as a function declaration item"
    );
    let next = &parsed.module.items[1];
    assert_eq!(next.kind, ItemKind::Function);
    assert_eq!(next.name.as_deref(), Some("next"));
    assert!(next.is_export);
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ExportDeclaration).len(),
        0,
        "the braced export form is the only ExportDeclaration node"
    );
}

#[test]
fn missing_arrow_body_brace_recovers_at_static_import_and_export() {
    for source in [
        "const g = () => { const a = 1;\nimport { x } from './x';\n",
        "const g = () => { const a = 1;\nexport const b = 2;\n",
    ] {
        let parsed = parse(source);
        assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
        assert_eq!(
            missing_brace_count(&parsed.errors),
            1,
            "arrow body: {source:?}, errors: {:?}",
            parsed.errors
        );
        let error = parsed
            .errors
            .iter()
            .find(|error| error.kind == Some(SyntaxErrorKind::MissingBrace))
            .expect("missing arrow body brace");
        assert_eq!(
            error.message, "expected '}' after arrow function body",
            "{source:?}"
        );
        assert_eq!(
            node_texts(&parsed.green, SyntaxKind::BlockStatement),
            ["{ const a = 1;"],
            "the arrow body keeps only the statements before the boundary: {source:?}"
        );
        let expected = if source.contains("import {") {
            [
                SyntaxKind::VariableDeclaration,
                SyntaxKind::ImportDeclaration,
            ]
        } else {
            [
                SyntaxKind::VariableDeclaration,
                SyntaxKind::VariableDeclaration,
            ]
        };
        assert_eq!(root_child_kinds(&parsed.green), expected, "{source:?}");
        if source.contains("export") {
            let exported = &parsed.module.items[1];
            assert!(exported.is_export);
            assert_eq!(exported.name.as_deref(), Some("b"));
        }
    }
}

#[test]
fn dynamic_import_is_not_a_module_recovery_boundary() {
    // `import(...)` is an expression; an unclosed body must keep consuming it
    // instead of returning to module top level at the newline.
    let source = "function f() { const a = 1;\nimport('./model');\n";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(
        missing_brace_count(&parsed.errors),
        1,
        "{:?}",
        parsed.errors
    );
    assert_eq!(
        root_child_kinds(&parsed.green),
        [SyntaxKind::FunctionDeclaration],
        "the dynamic import call stays inside the recovered function body"
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::CallExpression),
        ["import('./model');", "import('./model')"]
    );
}

#[test]
fn static_import_boundary_asi_keeps_following_module_items() {
    // A semicolon-less static import must still end at the newline boundary;
    // it must not silently absorb the following declaration.
    let parsed = parse("import { x } from './x'\nconst b = 2\n");
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert_eq!(parsed.module.items.len(), 2);
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ImportDeclaration),
        ["import { x } from './x'"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::VariableDeclaration),
        ["const b = 2"]
    );

    let exported = parse("export { value }\nconst b = 2\n");
    assert!(exported.errors.is_empty(), "{:?}", exported.errors);
    assert_eq!(exported.module.items.len(), 2);
    assert_eq!(
        node_texts(&exported.green, SyntaxKind::ExportDeclaration),
        ["export { value }"]
    );
    assert_eq!(
        node_texts(&exported.green, SyntaxKind::VariableDeclaration),
        ["const b = 2"]
    );
}

#[test]
fn static_import_boundary_asi_recovers_after_unclosed_body() {
    let source = "function f() { const a = 1;\nimport { x } from './x'\nconst b = 2\n";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(
        missing_brace_count(&parsed.errors),
        1,
        "{:?}",
        parsed.errors
    );
    assert_eq!(
        root_child_kinds(&parsed.green),
        [
            SyntaxKind::FunctionDeclaration,
            SyntaxKind::ImportDeclaration,
            SyntaxKind::VariableDeclaration,
        ]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ImportDeclaration),
        ["import { x } from './x'"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::VariableDeclaration),
        ["const a = 1;", "const b = 2"]
    );
}

#[test]
fn function_local_const_is_not_promoted_to_module_scope() {
    let source = "function f() { const a = 1; return a; }\nconst b = 2;\n";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);

    assert_eq!(
        parsed
            .module
            .items
            .iter()
            .map(|item| item.name.as_deref())
            .collect::<Vec<_>>(),
        [Some("f"), Some("b")],
        "the module item list is exactly the function and the top-level const"
    );
    assert_eq!(
        root_child_kinds(&parsed.green),
        [
            SyntaxKind::FunctionDeclaration,
            SyntaxKind::VariableDeclaration
        ],
        "the local const must not be promoted into the module top level"
    );
    let function = &parsed.module.items[0];
    assert_eq!(
        function
            .members
            .iter()
            .map(|member| member.kind)
            .collect::<Vec<_>>(),
        [ItemKind::Const, ItemKind::Statement],
        "`const a = 1;` stays inside f's body as a statement"
    );
    assert_eq!(function.members[0].name.as_deref(), Some("a"));
    assert!(
        parsed
            .module
            .items
            .iter()
            .all(|item| item.name.as_deref() != Some("a")),
        "no duplicate promotion of the local const"
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::VariableDeclaration),
        ["const a = 1;", "const b = 2;"]
    );
}

#[test]
fn missing_body_brace_does_not_promote_local_or_following_consts() {
    // A local `const` followed by more statements is not a module boundary:
    // missing-brace recovery keeps consuming, so neither const is hoisted and
    // no duplicate module item appears.
    let source = "function f() { const a = 1; return a;\nconst b = 2;\n";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(
        missing_brace_count(&parsed.errors),
        1,
        "{:?}",
        parsed.errors
    );
    assert_eq!(
        root_child_kinds(&parsed.green),
        [SyntaxKind::FunctionDeclaration],
        "no local or following const may be promoted to module scope"
    );
    let function = &parsed.module.items[0];
    assert_eq!(function.kind, ItemKind::Function);
    assert_eq!(
        function
            .members
            .iter()
            .map(|member| member.kind)
            .collect::<Vec<_>>(),
        [ItemKind::Const, ItemKind::Statement, ItemKind::Const],
        "both consts remain statements inside the recovered body"
    );
    assert_eq!(function.members[0].name.as_deref(), Some("a"));
    assert_eq!(function.members[2].name.as_deref(), Some("b"));
    assert!(
        parsed
            .module
            .items
            .iter()
            .all(|item| item.name.as_deref() != Some("a") && item.name.as_deref() != Some("b")),
        "no duplicate promotion into the module item list"
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::VariableDeclaration),
        ["const a = 1;", "const b = 2;"]
    );
}

#[test]
fn unclosed_arrow_body_keeps_local_and_following_consts_nested() {
    let source = "const g = () => { const a = 1; return a;\nconst top = 3;\n";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(
        missing_brace_count(&parsed.errors),
        1,
        "{:?}",
        parsed.errors
    );
    assert_eq!(
        root_child_kinds(&parsed.green),
        [SyntaxKind::VariableDeclaration],
        "only the arrow variable remains a module item"
    );
    assert_eq!(
        parsed
            .module
            .items
            .iter()
            .filter(|item| item.kind == ItemKind::Const)
            .count(),
        1,
        "no duplicate promotion of the arrow's own const"
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BlockStatement),
        ["{ const a = 1; return a;\nconst top = 3;"],
        "the local const and the following declaration stay inside the arrow body"
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::VariableDeclaration),
        [
            "const g = () => { const a = 1; return a;\nconst top = 3;",
            "const a = 1;",
            "const top = 3;",
        ],
        "the arrow variable spans both nested declarations: nothing is promoted"
    );
}

#[test]
fn well_formed_nested_blocks_and_local_consts_parse_without_errors() {
    let nested = assert_clean("function nested() { { { deep(); } } return 1; }");
    assert_eq!(
        node_texts(&nested, SyntaxKind::BlockStatement).len(),
        2,
        "both nested block levels are structural"
    );

    assert_clean(
        "function guard(ready: boolean): void { if (ready) { while (pending) { tick(); } } else { stop(); } }",
    );

    let balanced = assert_clean("function f() {\n  { prepare();\n}\n}\nconst b = 2;\n");
    assert_eq!(
        node_texts(&balanced, SyntaxKind::BlockStatement),
        ["{ prepare();\n}"],
        "the first brace closes the nested block, the second closes the body"
    );
    assert_eq!(
        root_child_kinds(&balanced),
        [
            SyntaxKind::FunctionDeclaration,
            SyntaxKind::VariableDeclaration
        ],
        "the trailing declaration stays a module item without false recovery"
    );

    assert_clean("function f() { const a = 1; if (a) { return a; } return a; }\nconst b = 2;\n");
}

#[test]
fn dynamic_import_and_local_declarations_remain_inside_function_bodies() {
    let source = "function load() { const local = import('./model'); use(import.meta.url); }\nconst outside = ready;";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert_eq!(parsed.module.items.len(), 2);
    assert_eq!(parsed.module.items[0].members.len(), 2);
    assert_eq!(
        parsed.module.items[0].members[0].name.as_deref(),
        Some("local")
    );
    assert_eq!(parsed.module.items[1].name.as_deref(), Some("outside"));
    assert!(
        !parsed
            .module
            .items
            .iter()
            .any(|item| item.kind == ItemKind::Import)
    );
}

#[test]
fn arkui_trailing_blocks_and_attribute_chains_are_feature_gated() {
    let source = "@Builder\nfunction build() { Column() { Text('value') }.width(100).onClick(() => { run(); }) }";
    assert_clean(source);

    let typescript = parse_with_config(source, ParseConfig::typescript());
    assert_eq!(typescript.green.text(), source);
    assert!(
        typescript
            .errors
            .iter()
            .any(|error| error.message.contains("ArkUI DSL"))
    );
}

#[test]
fn labels_debugger_and_javascript_with_are_structural() {
    let source = "outer: for (const item of items) { if (skip) continue outer; debugger; }";
    let tree = assert_clean(source);
    assert_eq!(node_texts(&tree, SyntaxKind::LabeledStatement).len(), 1);
    assert_eq!(
        node_texts(&tree, SyntaxKind::DebuggerStatement),
        ["debugger;"]
    );

    let javascript = parse_with_config(
        "with (environment) { run(value); }",
        ParseConfig::javascript(),
    );
    assert!(javascript.errors.is_empty(), "{:?}", javascript.errors);
    assert_eq!(
        node_texts(&javascript.green, SyntaxKind::WithStatement).len(),
        1
    );
}

#[test]
fn with_statement_is_rejected_outside_javascript_mode_without_losing_its_tree() {
    for config in [ParseConfig::arkts(), ParseConfig::typescript()] {
        let source = "with (environment) { run(value); }\nconst after = ready;";
        let parsed = parse_with_config(source, config);
        assert_eq!(parsed.green.text(), source);
        assert!(parsed.green.contains_node(SyntaxKind::WithStatement));
        assert!(
            parsed
                .errors
                .iter()
                .any(|error| error.message.contains("JavaScript mode")),
            "{:?}",
            parsed.errors
        );
        assert!(
            parsed
                .module
                .items
                .iter()
                .any(|item| item.name.as_deref() == Some("after"))
        );
    }
}

#[test]
fn multiple_and_destructured_variable_declarators_are_structural() {
    let source = "const first: number = 1, { value: alias, nested = 2 } = source, [head, ...tail] = values;\nlet left, right = first + 1;";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::VariableDeclarator),
        [
            "first: number = 1",
            "{ value: alias, nested = 2 } = source",
            "[head, ...tail] = values",
            "left",
            "right = first + 1",
        ]
    );
    assert_eq!(parsed.module.items[0].name.as_deref(), Some("first"));
    assert_eq!(parsed.module.items[1].name.as_deref(), Some("left"));
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ObjectBindingPattern),
        ["{ value: alias, nested = 2 }"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ArrayBindingPattern),
        ["[head, ...tail]"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BindingElement).len(),
        4
    );
}

#[test]
fn object_binding_properties_are_structural_and_lossless() {
    let source = "const { title: heading = 'untitled', [fieldKey]: selected, ...rest } = model;";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ObjectBindingPattern),
        ["{ title: heading = 'untitled', [fieldKey]: selected, ...rest }"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BindingElement),
        [
            "title: heading = 'untitled'",
            "[fieldKey]: selected",
            "...rest",
        ]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BindingIdentifier),
        ["heading", "selected", "rest"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ObjectBindingProperty),
        ["title: heading = 'untitled'"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ComputedBindingProperty),
        ["[fieldKey]: selected"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BindingDefaultValue),
        ["= 'untitled'"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BindingRestElement),
        ["...rest"]
    );
}

#[test]
fn array_binding_holes_defaults_rest_and_nested_patterns_are_structural() {
    let source = "const [first = 1, , [nested = 2], { value: alias }, ...tail] = values;";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ArrayBindingPattern),
        [
            "[first = 1, , [nested = 2], { value: alias }, ...tail]",
            "[nested = 2]",
        ]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ObjectBindingPattern),
        ["{ value: alias }"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BindingElement),
        [
            "first = 1",
            "[nested = 2]",
            "nested = 2",
            "{ value: alias }",
            "value: alias",
            "...tail",
        ]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BindingIdentifier),
        ["first", "nested", "alias", "tail"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BindingDefaultValue),
        ["= 1", "= 2"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BindingRestElement),
        ["...tail"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ArrayBindingHole),
        [","]
    );
}

#[test]
fn malformed_binding_defaults_preserve_following_declarators_and_declarations() {
    let source = "const { broken =, kept } = object, next = 1;\nconst [head =, tail] = values, last = 2;\nconst finalValue = next + last;";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert!(!parsed.errors.is_empty());
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::VariableDeclarator),
        [
            "{ broken =, kept } = object",
            "next = 1",
            "[head =, tail] = values",
            "last = 2",
            "finalValue = next + last",
        ]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BindingElement),
        ["broken =", "kept", "head =", "tail"]
    );
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("finalValue"))
    );
}

#[test]
fn binding_rest_position_and_initializer_are_diagnosed_without_losing_structure() {
    let source = "const [...tail, extra] = values;\nconst { ...rest, value } = model;\nconst [...invalid = fallback] = values;\nconst after = ready;";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source);
    assert!(
        parsed
            .errors
            .iter()
            .filter(|error| error.message.contains("rest element"))
            .count()
            >= 3,
        "{:?}",
        parsed.errors
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BindingRestElement),
        ["...tail", "...rest", "...invalid = fallback"]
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
fn missing_variable_initializer_recovers_at_the_next_declarator_and_declaration() {
    let source = "const broken =, after = 1;\nconst finalValue = after;";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert!(!parsed.errors.is_empty());
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::VariableDeclarator),
        ["broken =", "after = 1", "finalValue = after"]
    );
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("finalValue"))
    );
}

#[test]
fn duplicate_binding_targets_are_diagnosed_within_one_pattern() {
    let source = "const { value, value } = model;\nconst [first, [second, second]] = pairs;\nconst after = ready;";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(
        parsed
            .errors
            .iter()
            .filter(|error| error.message.contains("duplicate binding identifier"))
            .count(),
        2,
        "{:?}",
        parsed.errors
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BindingIdentifier),
        ["value", "value", "first", "second", "second", "after"]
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
fn distinct_binding_targets_do_not_report_duplicates() {
    let tree = assert_clean(
        "const { key: first, ...rest } = model;\nconst [head, [inner], ...tail] = values;\nconst after = ready;",
    );

    assert_eq!(
        node_texts(&tree, SyntaxKind::BindingIdentifier),
        ["first", "rest", "head", "inner", "tail", "after"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::BindingRestElement),
        ["...rest", "...tail"]
    );
    assert_eq!(node_texts(&tree, SyntaxKind::ArrayBindingHole).len(), 0);
}

#[test]
fn computed_binding_property_expressions_are_structural() {
    let source = "const { [fieldKey]: selected, ['fallback']: alias, [`temp${index}`]: warm, ...rest } = model;";
    let tree = assert_clean(source);

    assert_contains_node_text(&tree, SyntaxKind::IdentifierExpression, "fieldKey");
    assert_eq!(
        node_texts(&tree, SyntaxKind::ComputedBindingProperty),
        [
            "[fieldKey]: selected",
            "['fallback']: alias",
            "[`temp${index}`]: warm",
        ]
    );
}

#[test]
fn malformed_computed_binding_properties_recover_without_swallowing_declarations() {
    let source =
        "const { []: empty, [key key]: broken, valid: kept } = model;\nconst after = ready;";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert!(
        parsed
            .errors
            .iter()
            .any(|error| error.message == "Expression expected."),
        "{:?}",
        parsed.errors
    );
    assert!(
        parsed
            .errors
            .iter()
            .any(|error| error.message == "expected ']' after computed binding property"),
        "{:?}",
        parsed.errors
    );
    assert!(
        node_texts(&parsed.green, SyntaxKind::ObjectBindingProperty)
            .iter()
            .any(|text| text == "valid: kept"),
        "member recovery swallowed the following property: {:?}",
        node_texts(&parsed.green, SyntaxKind::ObjectBindingProperty)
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
fn rest_parameter_position_initializer_and_optionality_are_diagnosed() {
    let source = "function brokenRest(...values, extra) {}\n\
                  function brokenInit(...values = fallback) {}\n\
                  function brokenOptional(...values?) {}\n\
                  function brokenOrder(first?: string, second: string) {}\n\
                  const after = ready;";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    for expected in [
        "a rest parameter must be last in a parameter list",
        "a rest parameter cannot have an initializer",
        "a rest parameter cannot be optional",
        "a required parameter cannot follow an optional parameter",
    ] {
        assert!(
            parsed.errors.iter().any(|error| error.message == expected),
            "missing {expected:?} in {:?}",
            parsed.errors
        );
    }
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("after"))
    );
}

#[test]
fn well_formed_rest_and_optional_parameters_stay_clean() {
    assert_clean(
        "function pick(...values: string[]) {}\n\
         function hydrate(first: string, ...others: string[]) {}\n\
         function optional(first?: string, second = 1) {}\n\
         function defaulted(first = 1, second: string) {}\n\
         function guarded(value: unknown): value is string { return false; }",
    );
}

#[test]
fn accessor_parameter_shapes_are_validated() {
    let source = "class Store {\n\
                  get broken(value: number): number { return value; }\n\
                  set empty() {}\n\
                  set wide(first: string, second: string) {}\n\
                  set rest(...values: string[]) {}\n\
                  get good(): number { return 1; }\n\
                  }\n\
                  const after = ready;";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    for expected in [
        "a 'get' accessor cannot have parameters",
        "a 'set' accessor must have exactly one parameter",
        "a 'set' accessor parameter cannot be a rest parameter",
    ] {
        assert!(
            parsed.errors.iter().any(|error| error.message == expected),
            "missing {expected:?} in {:?}",
            parsed.errors
        );
    }
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("after"))
    );
}

#[test]
fn type_literal_accessors_validate_parameter_counts() {
    let source = "type Broken = { get sized(value: number): number; set empty(); set paired(a: string, b: string) };\n\
         type Valid = { get size(): number; set size(value: number) };";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(
        parsed
            .errors
            .iter()
            .filter(|error| error.message.contains("accessor"))
            .count(),
        3,
        "{:?}",
        parsed.errors
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::TypeAccessorSignature),
        [
            "get sized(value: number): number",
            "set empty()",
            "set paired(a: string, b: string)",
            "get size(): number",
            "set size(value: number)"
        ]
    );
}

#[test]
fn type_predicates_outside_return_types_are_diagnosed_with_structured_nodes() {
    let source = "let guarded: value is string = input;\n\
                  class Store { flagged: value is string; }\n\
                  const after = ready;";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(
        parsed
            .errors
            .iter()
            .filter(|error| error.message
                == "type predicates are only allowed in function and method return types")
            .count(),
        2,
        "{:?}",
        parsed.errors
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::TypePredicate),
        ["value is string", "value is string"]
    );
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("after"))
    );
}

// ---------------------------------------------------------------------------
// DevEco statement recovery (gap plan §7 item 2).
//
// Every expectation below is byte-copied from the committed DevEco baseline
// `tests/reference/syntax/syntax_baseline.json`. The sources are single-line ASCII, so
// byte offsets equal the baseline's UTF-16 columns on line 0.
// ---------------------------------------------------------------------------

fn find_error<'a>(
    errors: &'a [arkts_lsp::syntax::SyntaxError],
    message: &str,
) -> &'a arkts_lsp::syntax::SyntaxError {
    errors
        .iter()
        .find(|error| error.message == message)
        .unwrap_or_else(|| panic!("missing error {message:?} in {errors:?}"))
}

fn assert_error_codes(parsed: &arkts_lsp::syntax::ParseOutput, codes: &[DiagnosticCode]) {
    let diagnostics = syntax_diagnostics(&parsed.errors);
    let actual: Vec<DiagnosticCode> = diagnostics.iter().map(|diag| diag.code).collect();
    assert_eq!(actual, codes, "{:?}", parsed.errors);
}

#[test]
fn for_head_missing_second_separator_matches_deveco_recovery() {
    let source = "function f() { for (let i = 0 i < 2; i++) { use(i); } return 1; }";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(parsed.errors.len(), 3, "{:?}", parsed.errors);
    let expected = [
        (
            SyntaxErrorKind::LexCommaExpected,
            30usize,
            31usize,
            "',' expected.",
        ),
        (SyntaxErrorKind::LexCommaExpected, 32, 33, "',' expected."),
        (SyntaxErrorKind::LexTokenExpected, 35, 36, "'>' expected."),
    ];
    for ((kind, start, end, message), error) in expected.iter().zip(&parsed.errors) {
        assert_eq!(error.kind, Some(*kind), "{error:?}");
        assert_eq!(usize::from(error.range.start()), *start, "{error:?}");
        assert_eq!(usize::from(error.range.end()), *end, "{error:?}");
        assert_eq!(&error.message, message, "{error:?}");
    }
    assert_error_codes(&parsed, &[DiagnosticCode::LexCommaExpected; 3]);

    // cleanup: the loop body and the following statement stay siblings.
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ForStatement),
        ["for (let i = 0 i < 2; i++) { use(i); }"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BlockStatement),
        ["{ use(i); }"]
    );
    // The for statement and the trailing return own their own statement
    // layers; the loop-body call owns a single CallExpression layer.
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::CallExpression),
        ["use(i);", "use(i)"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ReturnStatement),
        ["return 1;"]
    );
    assert_eq!(
        root_child_kinds(&parsed.green),
        [SyntaxKind::FunctionDeclaration]
    );
}

#[test]
fn for_head_missing_third_separator_matches_deveco() {
    let source = "function f() { for (let i = 0; i < 2 i++) { use(i); } return 1; }";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    let error = find_error(&parsed.errors, "';' expected.");
    assert_eq!(error.kind, Some(SyntaxErrorKind::LexTokenExpected));
    assert_eq!(usize::from(error.range.start()), 37);
    assert_eq!(usize::from(error.range.end()), 38);
    assert_error_codes(&parsed, &[DiagnosticCode::LexCommaExpected]);

    // cleanup: the increment became the loop's update and the following
    // statement survived as a sibling.
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ForStatement),
        ["for (let i = 0; i < 2 i++) { use(i); }"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::CallExpression),
        ["use(i);", "use(i)"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ReturnStatement),
        ["return 1;"]
    );
    assert_eq!(
        root_child_kinds(&parsed.green),
        [SyntaxKind::FunctionDeclaration]
    );
}

#[test]
fn for_head_missing_close_paren_matches_deveco() {
    let source = "function f() { for (let i = 0; i < 2; i++ { use(i); } return 2; }";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    let error = find_error(&parsed.errors, "')' expected.");
    assert_eq!(error.kind, Some(SyntaxErrorKind::LexTokenExpected));
    let start = source.find("{ use(i); }").expect("body brace");
    assert_eq!(usize::from(error.range.start()), start);
    assert_eq!(usize::from(error.range.end()), start + 1);
    assert_error_codes(&parsed, &[DiagnosticCode::LexCommaExpected]);

    // cleanup: the braces after the unclosed head still form the loop body
    // and the following statement stays a sibling.
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ForStatement),
        ["for (let i = 0; i < 2; i++ { use(i); }"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BlockStatement),
        ["{ use(i); }"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::CallExpression),
        ["use(i);", "use(i)"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ReturnStatement),
        ["return 2;"]
    );
    assert_eq!(
        root_child_kinds(&parsed.green),
        [SyntaxKind::FunctionDeclaration]
    );
}

#[test]
fn for_head_separators_stay_clean_when_well_formed() {
    assert_clean("for (let i = 0; i < 2; i++) { use(i); }");
    assert_clean("for (i = 0; i < 2; i++) use(i);");
    assert_clean("for (;;) { tick(); }");
    assert_clean("for (let i = 0; ; i++) { tick(); }");
    assert_clean("for (let i = 0; i < 2; ) { tick(); }");
    assert_clean("for (let i: number = 0; i < 2; i++) { tick(i); }");
    assert_clean("for (const item of items) { use(item); }");
    assert_clean("for (const key in map) { use(key); }");
    assert_clean("for (const [head, tail] of pairs) { use(head, tail); }");
    assert_clean("for (const { value } of models) { use(value); }");
    assert_clean("function f() { for await (const chunk of stream) { drain(chunk); } }");
}

#[test]
fn orphan_else_reports_declaration_or_statement_expected() {
    let source = "function f() { else { return 1; } return 2; }";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    let error = find_error(&parsed.errors, "Declaration or statement expected.");
    assert_eq!(error.kind, Some(SyntaxErrorKind::DeclarationExpected));
    let start = source.find("else").unwrap();
    assert_eq!(usize::from(error.range.start()), start);
    assert_eq!(usize::from(error.range.end()), start + "else".len());
    assert_error_codes(&parsed, &[DiagnosticCode::SyntaxDeclarationExpected]);

    // cleanup: the orphan block and the following return stay siblings.
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BlockStatement),
        ["{ return 1; }"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ReturnStatement),
        ["return 1;", "return 2;"]
    );
    assert_eq!(
        root_child_kinds(&parsed.green),
        [SyntaxKind::FunctionDeclaration]
    );
}

#[test]
fn duplicate_else_reports_declaration_or_statement_expected() {
    let source = "function f(ready: boolean) { if (ready) { return 1; } else { return 2; } else { return 3; } }";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    let error = find_error(&parsed.errors, "Declaration or statement expected.");
    assert_eq!(error.kind, Some(SyntaxErrorKind::DeclarationExpected));
    let start = source.rfind("else").unwrap();
    assert_eq!(usize::from(error.range.start()), start);
    assert_eq!(usize::from(error.range.end()), start + "else".len());
    assert_error_codes(&parsed, &[DiagnosticCode::SyntaxDeclarationExpected]);

    // cleanup: the duplicate `else` is dropped and its block stays a sibling
    // of the if/else statement.
    assert_eq!(node_texts(&parsed.green, SyntaxKind::IfStatement).len(), 1);
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BlockStatement),
        ["{ return 1; }", "{ return 2; }", "{ return 3; }"]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ReturnStatement),
        ["return 1;", "return 2;", "return 3;"]
    );
    assert_eq!(
        root_child_kinds(&parsed.green),
        [SyntaxKind::FunctionDeclaration]
    );
}

#[test]
fn else_after_if_stays_clean() {
    assert_clean("if (ready) { run(); } else { stop(); }");
    assert_clean("if (ready) { run(); } else if (slow) { crawl(); } else { stop(); }");
    assert_clean("function f() { if (ready) return 1; else return 2; }");
    assert_clean("if (ready) { run(); }\nelse { stop(); }");
}

#[test]
fn orphan_catch_reports_try_expected() {
    let source = "function f() { catch (error) { handle(error); } }";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    let error = find_error(&parsed.errors, "'try' expected.");
    assert_eq!(error.kind, Some(SyntaxErrorKind::LexTokenExpected));
    let start = source.find("catch").unwrap();
    assert_eq!(usize::from(error.range.start()), start);
    assert_eq!(usize::from(error.range.end()), start + "catch".len());
    assert_error_codes(&parsed, &[DiagnosticCode::LexCommaExpected]);

    // cleanup: the parenthesized parameter and the handler body stay
    // siblings after the recovered keyword.
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BlockStatement),
        ["{ handle(error); }"]
    );
    assert!(
        node_texts(&parsed.green, SyntaxKind::CallExpression)
            .contains(&"handle(error);".to_string()),
        "the recovered body's call keeps its single statement layer: {:?}",
        node_texts(&parsed.green, SyntaxKind::CallExpression)
    );
    assert_eq!(
        root_child_kinds(&parsed.green),
        [SyntaxKind::FunctionDeclaration]
    );
}

#[test]
fn orphan_finally_reports_try_expected() {
    let source = "function f() { finally { reset(); } run(); }";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    let error = find_error(&parsed.errors, "'try' expected.");
    assert_eq!(error.kind, Some(SyntaxErrorKind::LexTokenExpected));
    let start = source.find("finally").unwrap();
    assert_eq!(usize::from(error.range.start()), start);
    assert_eq!(usize::from(error.range.end()), start + "finally".len());
    assert_error_codes(&parsed, &[DiagnosticCode::LexCommaExpected]);

    // cleanup: the finally block and the following call stay siblings.
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BlockStatement),
        ["{ reset(); }"]
    );
    assert!(
        node_texts(&parsed.green, SyntaxKind::CallExpression).contains(&"run();".to_string()),
        "the recovered body's call owns a single statement layer: {:?}",
        node_texts(&parsed.green, SyntaxKind::CallExpression)
    );
    assert_eq!(
        root_child_kinds(&parsed.green),
        [SyntaxKind::FunctionDeclaration]
    );
}

#[test]
fn catch_after_try_stays_clean() {
    assert_clean("try { work(); } catch (error) { recover(error); } finally { cleanup(); }");
    assert_clean("try { work(); } catch { recover(); }");
    assert_clean("try { work(); } finally { cleanup(); }");
    assert_clean("try { work(); } catch (error) { recover(error); }");
}

#[test]
fn c_style_for_head_declarators_become_declaration_items() {
    let source = "function f() {\n  for (let i = 0, j = 1; i < j; i++) { use(i); }\n}\n";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);

    // The for statement owns its head declaration and its body, in order.
    let function = &parsed.module.items[0];
    let for_item = function
        .members
        .iter()
        .find(|item| item.kind == ItemKind::Statement && !item.members.is_empty())
        .expect("for statement item");
    assert_eq!(for_item.members.len(), 2);
    let head = &for_item.members[0];
    assert_eq!(head.kind, ItemKind::Let);
    assert_eq!(head.name.as_deref(), Some("i"));
    // Every declarator of the head is its own item, so the binder can bind
    // both names in the loop scope.
    let declarators: Vec<&str> = head
        .members
        .iter()
        .filter_map(|declarator| declarator.name.as_deref())
        .collect();
    assert_eq!(declarators, ["i", "j"]);
    assert_eq!(for_item.members[1].kind, ItemKind::Block);

    // The head item and the declarators anchor on real source spans.
    let head_start = source.find("let i = 0").expect("head") as u32;
    assert_eq!(u32::from(head.range.start()), head_start);
    let j_start = source.find("j = 1").expect("second declarator") as u32;
    assert_eq!(
        u32::from(head.members[1].name_range.expect("j name").start()),
        j_start
    );
}

#[test]
fn for_of_declaration_lhs_binds_and_keeps_recovery_parity() {
    let source = "for (const item of items) { use(item); }\nfor (const key in map) { use(key); }\n";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);

    // Each top-level for statement owns its head declaration and its body.
    assert_eq!(parsed.module.items.len(), 2);
    for (for_item, expected) in parsed.module.items.iter().zip(["item", "key"]) {
        assert_eq!(for_item.kind, ItemKind::Statement);
        assert_eq!(for_item.members.len(), 2);
        let head = &for_item.members[0];
        assert_eq!(head.kind, ItemKind::Const);
        assert_eq!(head.name.as_deref(), Some(expected));
        assert_eq!(head.members.len(), 1);
        assert_eq!(for_item.members[1].kind, ItemKind::Block);
    }

    // Recovery parity with the previous balanced skip: a missing iterable, a
    // malformed binding, and junk after the iterable stay silent.
    assert_clean("for (const item of) { next(); }");
    assert_clean("for (const of items) { next(); }");
    assert_clean("for (const item of items junk) { next(); }");
    assert_clean("for (entry of entries) { next(); }");
    assert_clean("for (const { a, b } of pairs) { use(a); }");
    assert_clean("for (const value: string of strings) { use(value); }");

    // An unclosed head keeps the missing-closing-delimiter report, and the
    // following declaration stays reachable in the tree (it becomes the
    // recovered loop body item rather than being swallowed by the head).
    let source = "for (const item of items\nconst after = 1;";
    let parsed = parse(source);
    assert!(parsed.errors.iter().any(|error| {
        error.kind == Some(SyntaxErrorKind::MissingParen)
            && error.message == "missing closing delimiter"
    }));
    fn contains_name(item: &arkts_lsp::syntax::Item, name: &str) -> bool {
        item.name.as_deref() == Some(name)
            || item
                .members
                .iter()
                .any(|member| contains_name(member, name))
    }
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| contains_name(item, "after")),
        "{:?}",
        parsed.module.items
    );
}

#[test]
fn catch_clause_items_carry_the_binding_parameter() {
    let source = "function f() {\n  try { work(); } catch (error) { recover(error); }\n}\n";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);

    let function = &parsed.module.items[0];
    let try_item = function
        .members
        .iter()
        .find(|item| item.kind == ItemKind::Statement && item.members.len() == 2)
        .expect("try statement item");
    // try block, then the catch clause with its binding, in source order.
    assert_eq!(try_item.members[0].kind, ItemKind::Block);
    let catch = &try_item.members[1];
    assert_eq!(catch.kind, ItemKind::Statement);
    assert_eq!(catch.name.as_deref(), Some("error"));
    assert_eq!(catch.members.len(), 1);
    assert_eq!(catch.members[0].kind, ItemKind::Block);
    let error_start = source.find("error").expect("catch binding") as u32;
    assert_eq!(
        u32::from(catch.name_range.expect("binding range").start()),
        error_start
    );

    // The CST gained a structured binding inside the catch clause.
    assert!(
        node_texts(&parsed.green, SyntaxKind::CatchClause)
            .iter()
            .any(|text| text.starts_with("catch (error)")),
        "{:?}",
        node_texts(&parsed.green, SyntaxKind::CatchClause)
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BindingIdentifier),
        ["error"]
    );

    // `catch {}` (no binding) and a finally-only try keep their shapes.
    assert_clean("try { work(); } catch { recover(); } finally { cleanup(); }");
}

#[test]
fn switch_case_bodies_attach_to_the_switch_statement_item() {
    let source = "switch (kind) { case 1: let first = 1; break; default: use(first); }";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);

    let switch_item = &parsed.module.items[0];
    assert_eq!(switch_item.kind, ItemKind::Statement);
    // Case bodies are the statement's members, in source order: the `let`,
    // the `break`, and the default-branch call.
    let kinds: Vec<ItemKind> = switch_item.members.iter().map(|item| item.kind).collect();
    assert_eq!(kinds, [ItemKind::Let, ItemKind::Statement, ItemKind::Call]);
    assert_eq!(switch_item.members[0].name.as_deref(), Some("first"));
}

/// A `try` block without a handler reports TS 1472 "'catch' or 'finally'
/// expected." anchored on the first token after the try block (baseline
/// `stmt-try-missing-handler`), and the following statement stays a sibling.
#[test]
fn try_without_handler_reports_catch_or_finally_expected() {
    let source = "function f() { try { work(); } return 1; }";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    let error = find_error(&parsed.errors, "'catch' or 'finally' expected.");
    assert_eq!(error.kind, Some(SyntaxErrorKind::CatchFinallyExpected));
    let start = source.find("return").unwrap();
    assert_eq!(usize::from(error.range.start()), start);
    assert_eq!(usize::from(error.range.end()), start + "return".len());
    assert_error_codes(&parsed, &[DiagnosticCode::SyntaxCatchFinallyExpected]);

    // cleanup: the try block and the following return stay intact.
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ReturnStatement),
        ["return 1;"]
    );
    assert_eq!(
        root_child_kinds(&parsed.green),
        [SyntaxKind::FunctionDeclaration]
    );
}

/// A second handler after a complete try/catch(/finally) is the same
/// orphan-keyword shape DevEco reports at statement position: TS 1005
/// "'try' expected." anchored on the extra keyword (§7.8 probe
/// `probe-duplicate-catch`).
#[test]
fn duplicate_handler_after_complete_try_reports_try_expected() {
    let source = "function f() { try { work(); } catch (e) { work(); } catch (e2) { work(); } }";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    let error = find_error(&parsed.errors, "'try' expected.");
    assert_eq!(error.kind, Some(SyntaxErrorKind::LexTokenExpected));
    let start = source.rfind("catch").unwrap();
    assert_eq!(usize::from(error.range.start()), start);
    assert_eq!(usize::from(error.range.end()), start + "catch".len());
    assert_error_codes(&parsed, &[DiagnosticCode::LexCommaExpected]);

    // cleanup: the try block, the first catch block, and the duplicated
    // handler body all stay reachable as block nodes.
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BlockStatement),
        ["{ work(); }", "{ work(); }", "{ work(); }"]
    );
    assert_eq!(
        root_child_kinds(&parsed.green),
        [SyntaxKind::FunctionDeclaration]
    );
}

/// Accessor members record their keyword on the signature (gap plan §5.9
/// leftovers): `get`/`set` pairs become one property for the binder, while a
/// module-level `function get()` stays a plain function named `get`. The
/// accessor parse diagnostics are unchanged.
#[test]
fn accessors_record_get_and_set_on_the_signature() {
    let source = "class Store {\n\
                  get value(): number { return 1; }\n\
                  set value(v: number) { dump(v); }\n\
                  method(): void {}\n\
                  }\n\
                  function get() { return 0; }";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert!(
        parsed.errors.is_empty(),
        "accessor parsing stays clean: {:?}",
        parsed.errors
    );

    let class = parsed
        .module
        .items
        .iter()
        .find(|item| item.kind == ItemKind::Class)
        .expect("class item");
    let accessors: Vec<Option<arkts_lsp::syntax::ast::AccessorKind>> = class
        .members
        .iter()
        .map(|member| {
            member
                .signature
                .as_ref()
                .and_then(|signature| signature.accessor)
        })
        .collect();
    assert_eq!(
        accessors,
        [
            Some(arkts_lsp::syntax::ast::AccessorKind::Get),
            Some(arkts_lsp::syntax::ast::AccessorKind::Set),
            None,
        ]
    );

    // `function get()` at module level: a plain function named `get`.
    let module_function = parsed
        .module
        .items
        .iter()
        .find(|item| item.kind == ItemKind::Function)
        .expect("module function");
    assert_eq!(module_function.name.as_deref(), Some("get"));
    assert!(
        module_function
            .signature
            .as_ref()
            .and_then(|signature| signature.accessor)
            .is_none()
    );
}

/// Destructured parameters record their leaf binding targets on the
/// parameter (gap plan §5.9 leftovers): object patterns (plain, renamed and
/// computed keys) and array patterns; identifier parameters keep the list
/// empty and `...rest` stays an ordinary named parameter.
#[test]
fn destructured_parameters_record_binding_targets() {
    let source =
        "function f({ x, y: z, [k]: w }, [a, b], plain, ...rest) { return x + a + plain; }";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert!(
        parsed.errors.is_empty(),
        "destructured parameters stay clean: {:?}",
        parsed.errors
    );

    let function = parsed
        .module
        .items
        .iter()
        .find(|item| item.kind == ItemKind::Function)
        .expect("function item");
    let signature = function.signature.as_ref().expect("signature");
    let targets: Vec<Vec<&str>> = signature
        .parameters
        .iter()
        .map(|parameter| {
            parameter
                .binding_targets
                .iter()
                .map(|(name, _)| name.as_str())
                .collect()
        })
        .collect();
    assert_eq!(
        targets,
        [
            vec!["x", "z", "w"],
            vec!["a", "b"],
            Vec::<&str>::new(),
            vec![]
        ]
    );
    // The plain and rest parameters keep their single names.
    assert_eq!(
        signature.parameters[2].binding.name.as_deref(),
        Some("plain")
    );
    assert_eq!(
        signature.parameters[3].binding.name.as_deref(),
        Some("rest")
    );
    assert!(signature.parameters[3].is_rest);
}
