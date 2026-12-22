//! `namespace`/`module` bodies are statement lists, not member lists (P1
//! regression fix for `4f21e4f`).
//!
//! Reference evidence (DevEco 26.0.0.821, customized TypeScript
//! `4.9.5-h1.AllScenario.devecostudio.r578`, ETS, parse-only via the
//! committed driver `tests/reference/syntax/typescript_syntax_oracle.js`):
//!
//! | source | reference |
//! | --- | --- |
//! | `namespace N { do { } while (a); }` | `DoStatement`, zero diagnostics |
//! | `namespace N { throw e; }` | `ThrowStatement`, zero diagnostics |
//! | `namespace N { try { } catch (e) { } }` | `TryStatement`, zero diagnostics |
//! | `namespace N { try { } finally { } }` | `TryStatement`, zero diagnostics |
//! | `namespace N { loop: while (a) { break loop; } }` | `LabeledStatement`, zero diagnostics |
//! | `namespace A { namespace B { throw e; } }` | nested `ModuleDeclaration`, zero diagnostics |
//! | `namespace N { return; }` | `ReturnStatement`, zero diagnostics |
//! | `module M { throw e; }` | `ThrowStatement`, zero diagnostics |
//! | `namespace N { x: number }` | `LabeledStatement` (`x:` + `number`), zero diagnostics |
//! | `namespace N { foo() {} }` | `ExpressionStatement` + `Block`, TS 1005 on `{` |
//! | `namespace N { x = 1 }` | `ExpressionStatement`, zero diagnostics |
//! | `namespace N { { } }` | `Block`, zero diagnostics |
//! | `namespace N { export const x = 1; }` | `FirstStatement` with the export modifier |
//!
//! `4f21e4f` gave namespace bodies the member-only context, so every one of
//! those statements became a `Field`/`Function` member named `do`/`throw`/
//! `try`/`if`/`loop`/`return`, reported TS 1005 on the statement's `{` (and
//! even bailed the body out, promoting its statements to top level). The
//! class/struct/interface member rules stay exactly as they were: the
//! reference reports TS 1068 / TS 1131 there, so those bodies must keep
//! reporting.

use arkts_lsp::analysis::scope::bind_parsed;
use arkts_lsp::syntax::error::SyntaxErrorKind;
use arkts_lsp::syntax::{ItemKind, ParseOutput, SyntaxKind, parse};
use arkts_lsp_test_support::parsing::{find_node, node_texts};

/// Statement keywords that must never surface as member *names* inside a
/// namespace body (the `4f21e4f` regression read each of them as a field).
const STATEMENT_KEYWORDS: [&str; 15] = [
    "do", "throw", "try", "catch", "finally", "if", "else", "for", "while", "switch", "break",
    "continue", "return", "loop", "case",
];

/// The first declaration's members as `(kind, name, text)`.
fn members(source: &str) -> Vec<(ItemKind, Option<String>, String)> {
    parse(source).module.items[0]
        .members
        .iter()
        .map(|member| {
            (
                member.kind,
                member.name.clone(),
                source[usize::from(member.range.start())..usize::from(member.range.end())]
                    .to_string(),
            )
        })
        .collect()
}

fn errors(source: &str) -> Vec<(Option<SyntaxErrorKind>, String)> {
    parse(source)
        .errors
        .iter()
        .map(|error| (error.kind, error.message.clone()))
        .collect()
}

// divergence: the signature differs from arkts_lsp_test_support::parsing::assert_clean (arity or return type).
fn assert_clean(source: &str) -> ParseOutput {
    let output = parse(source);
    assert!(output.errors.is_empty(), "{source}: {:?}", output.errors);
    output
}

#[test]
fn namespace_statement_shapes_parse_clean_as_statements() {
    for (source, node, text) in [
        (
            "namespace N { do { } while (a); }",
            SyntaxKind::DoWhileStatement,
            "do { } while (a);",
        ),
        (
            "namespace N { throw e; }",
            SyntaxKind::ThrowStatement,
            "throw e;",
        ),
        (
            "namespace N { try { } catch (e) { } }",
            SyntaxKind::TryStatement,
            "try { } catch (e) { }",
        ),
        (
            "namespace N { try { } finally { } }",
            SyntaxKind::TryStatement,
            "try { } finally { }",
        ),
        (
            "namespace N { loop: while (a) { break loop; } }",
            SyntaxKind::LabeledStatement,
            "loop: while (a) { break loop; }",
        ),
        (
            "namespace N { if (a) { b(); } }",
            SyntaxKind::IfStatement,
            "if (a) { b(); }",
        ),
        (
            "namespace N { return; }",
            SyntaxKind::ReturnStatement,
            "return;",
        ),
        (
            "module M { throw e; }",
            SyntaxKind::ThrowStatement,
            "throw e;",
        ),
    ] {
        let output = assert_clean(source);
        // The statement is a member *statement*, not a member named by the
        // keyword: no field/function symbol and no name.
        assert_eq!(
            members(source),
            [(ItemKind::Statement, None, text.to_string())],
            "{source}"
        );
        let statement =
            find_node(&output.green, node).unwrap_or_else(|| panic!("{node:?} node in {source}"));
        assert_eq!(statement.text(), text, "{source}");
        // The binder projects no member symbol for the namespace.
        let scope = bind_parsed(&output);
        assert_eq!(scope.symbols.len(), 1, "{source}");
        assert!(
            scope.symbols[0].children.is_empty(),
            "{source}: {:?}",
            scope.symbols[0].children
        );
    }
}

#[test]
fn nested_namespace_keeps_its_own_statement_body() {
    let source = "namespace A { namespace B { throw e; } }";
    let output = assert_clean(source);
    assert_eq!(
        members(source),
        [(
            ItemKind::Namespace,
            Some("B".to_string()),
            "namespace B { throw e; }".to_string()
        )]
    );
    let throw = find_node(&output.green, SyntaxKind::ThrowStatement).expect("throw node");
    assert_eq!(throw.text(), "throw e;");
    let scope = bind_parsed(&output);
    assert_eq!(scope.symbols[0].name, "A");
    assert_eq!(scope.symbols[0].children[0].name, "B");
}

#[test]
fn namespace_declarations_keep_their_declaration_shapes() {
    let source = "namespace N { export const x = 1; function f() {} }";
    let output = assert_clean(source);
    assert_eq!(
        members(source),
        [
            (
                ItemKind::Const,
                Some("x".to_string()),
                "export const x = 1;".to_string()
            ),
            (
                ItemKind::Function,
                Some("f".to_string()),
                "function f() {}".to_string()
            ),
        ]
    );
    let scope = bind_parsed(&output);
    let names: Vec<&str> = scope.symbols[0]
        .children
        .iter()
        .map(|symbol| symbol.name.as_str())
        .collect();
    assert_eq!(names, ["x", "f"]);

    // An export assignment stays an export assignment inside a namespace.
    let source = "namespace N { export = f; }";
    let output = assert_clean(source);
    assert_eq!(
        output.module.items[0].members[0].kind,
        ItemKind::ExportAssignment
    );
}

#[test]
fn namespace_body_matches_module_scope_for_the_same_statements() {
    // The namespace body is the module-like context: the same text at module
    // scope and inside a namespace produces the same diagnostics and the same
    // item/member kinds (offsets differ by the prefix).
    for body in [
        "do { } while (a);",
        "throw e;",
        "try { } catch (e) { }",
        "try { } finally { }",
        "loop: while (a) { break loop; }",
        "const x = 1;",
        "{ const inner = 1; }",
        "{}",
        "foo() {}",
        "x: number",
        "x = 1",
        ", x",
    ] {
        let module_source = format!("{body}\n");
        let namespace_source = format!("namespace N {{ {body} }}\n");
        let module = parse(&module_source);
        let namespace = parse(&namespace_source);
        assert_eq!(
            errors(&namespace_source),
            errors(&module_source),
            "diagnostics differ for {body:?}"
        );
        let namespace_members: Vec<Option<String>> = namespace.module.items[0]
            .members
            .iter()
            .map(|member| member.name.clone())
            .collect();
        let module_items: Vec<Option<String>> = module
            .module
            .items
            .iter()
            .map(|item| item.name.clone())
            .collect();
        assert_eq!(
            namespace_members, module_items,
            "item names differ for {body:?}"
        );
        // No statement may be read as a member *named* by its keyword (the
        // 4f21e4f regression produced `Field`/`Function` members named `do`,
        // `throw`, `try`, `if`, `loop`, `return`, …).
        for member in &namespace.module.items[0].members {
            if let Some(name) = member.name.as_deref() {
                assert!(
                    !STATEMENT_KEYWORDS.contains(&name),
                    "{body:?} produced a member named {name:?}: {member:?}"
                );
            }
            assert_ne!(
                member.kind,
                ItemKind::Field,
                "{body:?} produced a field member: {member:?}"
            );
        }
    }
}

#[test]
fn class_struct_and_interface_bodies_keep_reporting() {
    // The member-only rules stay untouched: the reference reports TS 1068 /
    // TS 1131 for these shapes, so they must not become silent. The exact
    // reference records (`class C { throw e; }` -> 1068 on `throw` + 1128 on
    // the stray `}` with the body ending before it) are a separate leftover;
    // this test pins the current, non-silent behaviour.
    for source in [
        "class C { throw e; }",
        "struct S { throw e; }",
        "interface I { throw e; }",
    ] {
        let output = parse(source);
        assert!(
            !output.errors.is_empty(),
            "{source} must keep reporting: {:?}",
            output.errors
        );
    }

    // A statement keyword followed by a parameter list is a method in a class
    // body, exactly like the reference (`MethodDeclaration` named `while`).
    let source = "class C { while (a) { } }";
    let output = assert_clean(source);
    assert_eq!(
        members(source),
        [(
            ItemKind::Function,
            Some("while".to_string()),
            "while (a) { }".to_string()
        )]
    );
    assert_eq!(output.module.items[0].kind, ItemKind::Class);
}

// ---------------------------------------------------------------------------
// Identifier module declarations
// ---------------------------------------------------------------------------
//
// Top-level identifier `namespace`/`module` declarations survive parsing. The
// string-literal external-module form (`declare module 'test';`) is not
// modeled by HAPX's namespace parser; that positive case is omitted here and
// recorded as a known limitation rather than committed as an expected error.
//
// HAPX also flattens the dotted `Foo.Bar` spelling into one `Foo` item
// (`ItemKind::Namespace`) and collapses `module`/`namespace` onto the same
// kind; no separate `Bar` kind is modeled, so this test asserts only the
// top-level facts. Coverage:
// `identifier_module_declarations_keep_their_top_level_shapes`.

#[test]
fn identifier_module_declarations_keep_their_top_level_shapes() {
    let source = "namespace Foo.Bar {}\nmodule Baz {}\n";
    let output = assert_clean(source);
    assert_eq!(
        output
            .module
            .items
            .iter()
            .map(|item| (item.kind, item.name.as_deref()))
            .collect::<Vec<_>>(),
        [
            (ItemKind::Namespace, Some("Foo")),
            (ItemKind::Namespace, Some("Baz")),
        ]
    );
    assert_eq!(
        node_texts(&output.green, SyntaxKind::NamespaceDeclaration),
        ["namespace Foo.Bar {}", "module Baz {}"]
    );
}
