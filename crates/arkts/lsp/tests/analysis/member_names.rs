//! Member-name follow-ups (gap plan §7 item 10 parser follow-ups): the
//! member-position name grammar shared by classes, structs and interfaces.
//!
//! Reference evidence (DevEco 26.0.0.821, customized TypeScript
//! `4.9.5-h1.AllScenario.devecostudio.r578`, ETS, parse-only probe through the
//! committed oracle driver `tests/reference/syntax/typescript_syntax_oracle.js` against
//! the installed `typescript.js`; every input below was probed and the
//! reference node kind/diagnostics are quoted next to the assertion):
//!
//! * `get`/`set` are accessor keywords only when a declared name and `(`
//!   follow them. `class A { get() {} }`, `class A { set() {} }`,
//!   `interface I { get(): number }` and `struct S { get() {} }` are
//!   `MethodDeclaration`/`MethodSignature` nodes **named `get`/`set`** with
//!   zero parse diagnostics; Rust reported TS 1003 `Identifier expected.` on
//!   the `(` instead.
//! * A computed member name is a `ComputedPropertyName` node holding the
//!   ordinary expression grammar: `['x']() {}`, `[k]: number = 1`,
//!   `[Symbol.iterator]() {}`, `static [k]() {}`, `[a + b]() {}`,
//!   `[a[0]]: number`, `[k]?`, `[k]!`, `get [k]() {}` and `set [k](v) {}` are
//!   clean members there, while `[k]: number` used to be a busted statement
//!   plus a stray `';' expected.` in Rust. An empty group is the odd one out:
//!   the reference parses `[]: number` / `[ ]: number` as an `IndexSignature`
//!   with zero diagnostics.
//! * `export` is a member modifier with the same lookahead as the other
//!   contextual keywords: `class A { export static x = 1 }` is a property `x`
//!   with the export+static modifiers, while `class A { export = 1 }`,
//!   `class A { export() {} }`, `class A { export; }` and
//!   `interface I { export: number }` declare members *named* `export`.
//! * A bare name is a member: `class A { x }`, `struct S { static }` and
//!   `interface I { x }` are properties/signatures named `x`/`static` with
//!   zero diagnostics, and so are the reserved words `if`, `return` and `new`
//!   (`class A { if }`, `class A { return: number }`, `class A { new }`).
//!   Same-line junk keeps the reference ASI shape: `class A { x y }` reports
//!   TS 1005 `';' expected.` on `y` and keeps both names, `class A { x`
//!   reports `'}' expected.` at end of file.
//!
//! The literal-name, member-junk, class-bail-out and `constructor` forms of
//! this file's second slice were probed the same way:
//!
//! * literal member names are properties/methods named by the literal with
//!   zero diagnostics (`class A { 'x': number }`, `interface I { 'a-b':
//!   string }`, `class A { 'x'() {} }`, `class A { 1: number }`,
//!   `class A { 1.5 }`, `class A { 0x10: number }`,
//!   `class A { get 'x'() {} }`, `class A { 'x'?: number }`), while bigint
//!   (`class A { 1n }`) and no-substitution template (`` class A { `x` } ``)
//!   names report TS 1068 and end the class body;
//! * member-start junk reports TS 1068 `Unexpected token. A constructor,
//!   method, accessor, or property was expected.` on the offending token
//!   (`class A { x() {}, y() {} }`, `class A { , x }`, `class A { = 1 }`,
//!   `class A { ) }`); the tokens `,` `=` `)` `]` are then consumed and the
//!   body continues, while `{`/`1n`/template/operator junk ends the body and
//!   is left to the enclosing statement list (`class A { x {} }` is TS 1005
//!   at `{` plus TS 1128 at the stray `}`, with the class node ending before
//!   `{` and the following declaration still a top-level sibling);
//! * a bare `constructor` is a `Constructor` node with TS 1005
//!   `'(' expected.` anchored on the token after the name.
//!
//! Leftovers with probe evidence: `class A { constructor, x }` (reference
//! TS 1068 on `constructor` and a body bail-out; Rust keeps two members),
//! `class A { constructor = 1 }` (reference splits a `Constructor` and a
//! property `1`), interface bodies (`interface I { x {} }` reference reports
//! TS 1131 then bails at `x`, Rust keeps `x` as a field), and the tokens
//! between the skippable and statement-start families whose exact reference
//! recovery was not probed.

use arkts_lsp::analysis::scope::{bind_module, bind_parsed};
use arkts_lsp::syntax::ast::AccessorKind;
use arkts_lsp::syntax::error::SyntaxErrorKind;
use arkts_lsp::syntax::{ItemKind, ParseOutput, SyntaxKind, parse};
use arkts_lsp_test_support::parsing::find_node;

/// `(kind, name, full member text)` for the direct members of the first
/// top-level item, in source order.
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

/// `(kind, message, offending text)` for every parse error.
fn errors(source: &str) -> Vec<(Option<SyntaxErrorKind>, String, String)> {
    parse(source)
        .errors
        .iter()
        .map(|error| {
            (
                error.kind,
                error.message.clone(),
                source[usize::from(error.range.start())..usize::from(error.range.end())]
                    .to_string(),
            )
        })
        .collect()
}

// divergence: the signature differs from arkts_lsp_test_support::parsing::assert_clean (arity or return type).
fn assert_clean(source: &str) -> ParseOutput {
    let output = parse(source);
    assert!(output.errors.is_empty(), "{source}: {:?}", output.errors);
    output
}

/// Assert the exact `(kind, name, text)` member shapes of `source`.
fn assert_members(source: &str, expected: &[(ItemKind, Option<&str>, &str)]) {
    let expected: Vec<(ItemKind, Option<String>, String)> = expected
        .iter()
        .map(|(kind, name, text)| (*kind, name.map(str::to_string), (*text).to_string()))
        .collect();
    assert_eq!(members(source), expected, "{source}");
}

/// The exact source text a member's name range covers.
fn name_text(source: &str, index: usize) -> String {
    let member = &parse(source).module.items[0].members[index];
    let range = member.name_range.expect("member name range");
    source[usize::from(range.start())..usize::from(range.end())].to_string()
}

/// The document-symbol child names the binder projects for the first item.
fn binder_child_names(source: &str) -> Vec<String> {
    let output = parse(source);
    let scope = bind_parsed(&output);
    scope.symbols[0]
        .children
        .iter()
        .map(|symbol| symbol.name.clone())
        .collect()
}

// ------------------------------------------------ get/set as method names

#[test]
fn get_and_set_are_method_names_when_no_member_name_follows() {
    let source = "class A { get() {} set() {} }";
    assert_clean(source);
    assert_members(
        source,
        &[
            (ItemKind::Function, Some("get"), "get() {}"),
            (ItemKind::Function, Some("set"), "set() {}"),
        ],
    );
    assert_eq!(name_text(source, 0), "get");
    assert_eq!(name_text(source, 1), "set");

    let source = "interface I { get(): number; set(): void }";
    assert_clean(source);
    assert_members(
        source,
        &[
            (ItemKind::Function, Some("get"), "get(): number;"),
            (ItemKind::Function, Some("set"), "set(): void"),
        ],
    );
    assert_eq!(binder_child_names(source), ["get", "set"]);

    let source = "struct S { get() {} }";
    assert_clean(source);
    assert_members(source, &[(ItemKind::Function, Some("get"), "get() {}")]);

    for (source, name, text) in [
        (
            "class A { get<T>(): T { return value } }",
            "get",
            "get<T>(): T { return value }",
        ),
        ("class A { static get() {} }", "get", "static get() {}"),
        ("class A { async set() {} }", "set", "async set() {}"),
        (
            "class A { get() {} get real() { return 1 } }",
            "get",
            "get() {}",
        ),
        ("class A { get\n() {} }", "get", "get\n() {}"),
        (
            "class A { get(): number; get(): number { return 1 } }",
            "get",
            "get(): number;",
        ),
    ] {
        assert_clean(source);
        assert_eq!(
            members(source)[0],
            (ItemKind::Function, Some(name.to_string()), text.to_string()),
            "{source}"
        );
    }
}

#[test]
fn accessor_keyword_with_a_declared_name_keeps_its_accessor_shape() {
    // Regression guard for the `get`/`set` fix: a real accessor still records
    // its accessor kind and declared name, in every modifier combination.
    let source = "class A { get x() { return 1 } set x(next: number) {} }";
    let output = assert_clean(source);
    let class = &output.module.items[0];
    assert_eq!(class.members[0].name.as_deref(), Some("x"));
    assert_eq!(
        class.members[0]
            .signature
            .as_ref()
            .expect("getter signature")
            .accessor,
        Some(AccessorKind::Get)
    );
    assert_eq!(class.members[1].name.as_deref(), Some("x"));
    assert_eq!(
        class.members[1]
            .signature
            .as_ref()
            .expect("setter signature")
            .accessor,
        Some(AccessorKind::Set)
    );

    let source = "class A { public get xy() { return 1 } static set z(value: number) {} }";
    let output = assert_clean(source);
    let class = &output.module.items[0];
    assert_eq!(class.members[0].name.as_deref(), Some("xy"));
    assert_eq!(
        class.members[0]
            .signature
            .as_ref()
            .expect("getter signature")
            .accessor,
        Some(AccessorKind::Get)
    );
    assert_eq!(class.members[1].name.as_deref(), Some("z"));
    assert_eq!(
        class.members[1]
            .signature
            .as_ref()
            .expect("setter signature")
            .accessor,
        Some(AccessorKind::Set)
    );

    // `get`/`set` as plain field names keep working.
    let source = "class A { get: number = 1; set = 2 }";
    assert_clean(source);
    assert_members(
        source,
        &[
            (ItemKind::Field, Some("get"), "get: number = 1;"),
            (ItemKind::Field, Some("set"), "set = 2"),
        ],
    );
}

// --------------------------------------------------- computed member names

#[test]
fn computed_method_names_parse_as_first_class_names() {
    for (source, name_text_expected, member_text) in [
        ("class A { ['x']() {} }", "['x']", "['x']() {}"),
        (
            "class A { [Symbol.iterator]() {} }",
            "[Symbol.iterator]",
            "[Symbol.iterator]() {}",
        ),
        ("class A { [a + b]() {} }", "[a + b]", "[a + b]() {}"),
        ("class A { static [k]() {} }", "[k]", "static [k]() {}"),
        ("class A { [k]<T>(v: T) {} }", "[k]", "[k]<T>(v: T) {}"),
        (
            "class A { ['x'](): number { return 1 } }",
            "['x']",
            "['x'](): number { return 1 }",
        ),
    ] {
        let output = assert_clean(source);
        assert_members(source, &[(ItemKind::Function, None, member_text)]);
        let name = find_node(&output.green, SyntaxKind::ComputedPropertyName)
            .unwrap_or_else(|| panic!("computed name node in {source}"));
        assert_eq!(name.text(), name_text_expected, "{source}");
        // The outline keeps the name span even though there is no simple name.
        assert_eq!(name_text(source, 0), name_text_expected, "{source}");
    }

    // The expression inside the name is the ordinary expression grammar.
    let output = assert_clean("class A { [a[0]]: number }");
    assert!(
        find_node(
            &find_node(&output.green, SyntaxKind::ComputedPropertyName).expect("name"),
            SyntaxKind::ElementAccessExpression
        )
        .is_some()
    );
    let output = assert_clean("class A { [a + b]() {} }");
    assert!(
        find_node(
            &find_node(&output.green, SyntaxKind::ComputedPropertyName).expect("name"),
            SyntaxKind::BinaryExpression
        )
        .is_some()
    );
}

#[test]
fn computed_field_names_parse_as_first_class_names() {
    for (source, name_text_expected, member_text) in [
        ("class A { [k]: number = 1 }", "[k]", "[k]: number = 1"),
        ("class A { [k]: number }", "[k]", "[k]: number"),
        ("class A { [k]?: number }", "[k]", "[k]?: number"),
        ("class A { [k]!: number }", "[k]", "[k]!: number"),
        ("class A { [k] = 1 }", "[k]", "[k] = 1"),
        ("class A { [k] }", "[k]", "[k]"),
        ("class A { [a[0]]: number }", "[a[0]]", "[a[0]]: number"),
        ("struct S { [k]: number = 1 }", "[k]", "[k]: number = 1"),
        ("interface I { [k]: number }", "[k]", "[k]: number"),
    ] {
        let output = assert_clean(source);
        assert_members(source, &[(ItemKind::Field, None, member_text)]);
        let name = find_node(&output.green, SyntaxKind::ComputedPropertyName)
            .unwrap_or_else(|| panic!("computed name node in {source}"));
        assert_eq!(name.text(), name_text_expected, "{source}");
        assert_eq!(name_text(source, 0), name_text_expected, "{source}");
    }

    // A neighbouring plain member proves the computed member does not swallow
    // the rest of the body, and the binder still sees the plain name.
    let source = "class A { [k]: number; x: string }";
    let output = assert_clean(source);
    assert_members(
        source,
        &[
            (ItemKind::Field, None, "[k]: number;"),
            (ItemKind::Field, Some("x"), "x: string"),
        ],
    );
    assert_eq!(binder_child_names(source), ["x"]);
    assert!(
        find_node(&output.green, SyntaxKind::ComputedPropertyName).is_some(),
        "computed name node"
    );
}

#[test]
fn computed_accessor_names_carry_the_accessor_kind() {
    let source = "class A { get [k]() { return 1 } set [k](v: number) {} }";
    let output = assert_clean(source);
    let class = &output.module.items[0];
    assert_eq!(class.members.len(), 2);
    assert_eq!(class.members[0].name, None);
    assert_eq!(
        class.members[0]
            .signature
            .as_ref()
            .expect("getter signature")
            .accessor,
        Some(AccessorKind::Get)
    );
    assert_eq!(class.members[1].name, None);
    assert_eq!(
        class.members[1]
            .signature
            .as_ref()
            .expect("setter signature")
            .accessor,
        Some(AccessorKind::Set)
    );
    assert_eq!(
        find_node(&output.green, SyntaxKind::ComputedPropertyName)
            .expect("computed name node")
            .text(),
        "[k]"
    );
}

#[test]
fn index_signatures_keep_their_name_and_empty_group_recovery() {
    // The index-signature shape is unchanged: `[key: string]: number` names
    // the key and consumes both annotations.
    let source = "class A { [key: string]: number }";
    assert_clean(source);
    assert_members(
        source,
        &[(ItemKind::Field, Some("key"), "[key: string]: number")],
    );

    // An empty group is the reference's parameter-less `IndexSignature` with
    // zero diagnostics (`[]: number`, `[ ]: number`).
    for source in ["class A { []: number }", "class A { [ ]: number }"] {
        assert_clean(source);
        assert_eq!(members(source)[0].0, ItemKind::Field, "{source}");
        assert_eq!(members(source)[0].1, None, "{source}");
    }
}

#[test]
fn computed_name_recovery_reports_the_missing_bracket_and_keeps_siblings() {
    // An unclosed computed name reports TS 1005 `']' expected.` on the token
    // that follows and keeps the member; the class body still closes.
    let source = "class A { [k() {} }";
    let output = parse(source);
    assert_eq!(
        errors(source),
        [
            (
                Some(SyntaxErrorKind::LexTokenExpected),
                "']' expected.".to_string(),
                "{".to_string()
            ),
            (
                Some(SyntaxErrorKind::DeclarationExpected),
                "Declaration or statement expected.".to_string(),
                "}".to_string()
            ),
        ]
    );
    assert_eq!(output.module.items[0].members[0].kind, ItemKind::Field);
    // The class body ends at the orphaned `{}` (member-start junk with the
    // report already anchored on it): the block is a sibling and the stray
    // `}` reports TS 1128, matching the reference's bail-out.
    assert_eq!(output.module.items[0].members.len(), 1);
    assert_eq!(
        find_node(&output.green, SyntaxKind::ClassDeclaration)
            .expect("class node")
            .text(),
        "class A { [k()"
    );

    // A following member and a following top-level declaration survive.
    let source = "class A { [k]: number = 1 }\nconst after = 2;";
    let output = assert_clean(source);
    assert_eq!(output.module.items[0].members.len(), 1);
    assert_eq!(output.module.items[1].name.as_deref(), Some("after"));
}

// ------------------------------------------------- export as a member name

#[test]
fn export_is_a_member_name_when_no_member_follows() {
    for (source, kind, name, text) in [
        (
            "class A { export = 1 }",
            ItemKind::Field,
            "export",
            "export = 1",
        ),
        (
            "class A { export: number = 1; }",
            ItemKind::Field,
            "export",
            "export: number = 1;",
        ),
        ("class A { export; }", ItemKind::Field, "export", "export;"),
        ("class A { export }", ItemKind::Field, "export", "export"),
        (
            "class A { export() {} }",
            ItemKind::Function,
            "export",
            "export() {}",
        ),
        (
            "interface I { export: number }",
            ItemKind::Field,
            "export",
            "export: number",
        ),
        (
            "struct S { export: number }",
            ItemKind::Field,
            "export",
            "export: number",
        ),
    ] {
        let output = assert_clean(source);
        assert_members(source, &[(kind, Some(name), text)]);
        assert_eq!(name_text(source, 0), name, "{source}");
        assert!(
            find_node(&output.green, SyntaxKind::ExportAssignment).is_none(),
            "{source}: a member named `export` is not an export assignment"
        );
    }

    // Two members in a row: the name does not swallow the next member.
    let source = "class A { export = 1\nx: number = 2 }";
    assert_clean(source);
    assert_members(
        source,
        &[
            (ItemKind::Field, Some("export"), "export = 1"),
            (ItemKind::Field, Some("x"), "x: number = 2"),
        ],
    );
}

#[test]
fn export_as_a_member_modifier_keeps_its_modifier_shape() {
    // `export` followed by a member stays a member modifier (the reference
    // records `ExportKeyword` in the member's modifier list).
    let source = "class A { export static x = 1 }";
    let output = assert_clean(source);
    assert_members(
        source,
        &[(ItemKind::Field, Some("x"), "export static x = 1")],
    );
    assert!(output.module.items[0].members[0].is_export);

    let source = "class A { export get x() { return 1 } }";
    let output = assert_clean(source);
    assert_eq!(output.module.items[0].members[0].name.as_deref(), Some("x"));
    assert_eq!(
        output.module.items[0].members[0]
            .signature
            .as_ref()
            .expect("getter signature")
            .accessor,
        Some(AccessorKind::Get)
    );

    // A visibility modifier can precede the `export` member name.
    let source = "class A { private export = 1 }";
    assert_clean(source);
    assert_members(
        source,
        &[(ItemKind::Field, Some("export"), "private export = 1")],
    );
}

#[test]
fn top_level_export_forms_are_unaffected_by_the_member_lookahead() {
    for (source, kind, name, is_export) in [
        ("export const x = 1;", ItemKind::Const, Some("x"), true),
        (
            "export function f(): void {}",
            ItemKind::Function,
            Some("f"),
            true,
        ),
        ("export class C {}", ItemKind::Class, Some("C"), true),
        (
            "export default class D {}",
            ItemKind::Class,
            Some("D"),
            true,
        ),
        ("export { a, b } from './m';", ItemKind::Export, None, true),
        ("export * from './m';", ItemKind::Export, None, true),
        (
            "export type { T } from './m';",
            ItemKind::Export,
            None,
            true,
        ),
        ("const local = 1;", ItemKind::Const, Some("local"), false),
    ] {
        let output = assert_clean(source);
        let item = &output.module.items[0];
        assert_eq!(item.kind, kind, "{source}");
        assert_eq!(item.name.as_deref(), name, "{source}");
        assert_eq!(item.is_export, is_export, "{source}");
    }

    // `export =` still lowers as an export assignment, never as a member.
    let output = assert_clean("export = f;");
    assert_eq!(output.module.items[0].kind, ItemKind::ExportAssignment);
    assert!(find_node(&output.green, SyntaxKind::ExportAssignment).is_some());
}

// ---------------------------------------------------------- bare-name members

#[test]
fn bare_member_names_become_fields_with_names_and_ranges() {
    for (source, name) in [
        ("class A { x }", "x"),
        ("struct S { static }", "static"),
        ("interface I { x }", "x"),
        ("class A { new }", "new"),
        ("class A { if }", "if"),
        ("class A { return }", "return"),
    ] {
        assert_clean(source);
        assert_members(source, &[(ItemKind::Field, Some(name), name)]);
        assert_eq!(name_text(source, 0), name, "{source}");
        assert_eq!(binder_child_names(source), [name], "{source}");
    }

    // Reserved words are member names too, with a type annotation.
    let source = "class A { if: number = 1; return: number }";
    assert_clean(source);
    assert_members(
        source,
        &[
            (ItemKind::Field, Some("if"), "if: number = 1;"),
            (ItemKind::Field, Some("return"), "return: number"),
        ],
    );

    // A line break is ASI: two bare members, no diagnostic.
    let source = "class A { x\ny }";
    assert_clean(source);
    assert_members(
        source,
        &[
            (ItemKind::Field, Some("x"), "x"),
            (ItemKind::Field, Some("y"), "y"),
        ],
    );
}

#[test]
fn bare_member_name_recovery_keeps_following_members_and_declarations() {
    // Same-line junk keeps the reference ASI shape: TS 1005 on the junk token
    // and both names stay separate named members (no swallowing).
    let source = "class A { x y }";
    let output = parse(source);
    assert_eq!(
        errors(source),
        [(
            Some(SyntaxErrorKind::LexTokenExpected),
            "';' expected.".to_string(),
            "y".to_string()
        )]
    );
    assert_members(
        source,
        &[
            (ItemKind::Field, Some("x"), "x"),
            (ItemKind::Field, Some("y"), "y"),
        ],
    );
    assert_eq!(output.module.items[0].members.len(), 2);

    // An unclosed body reports at end of file and keeps the member name.
    let source = "class A { x";
    assert_eq!(
        errors(source),
        [(
            Some(SyntaxErrorKind::LexTokenExpected),
            "'}' expected.".to_string(),
            String::new()
        )]
    );
    assert_members(source, &[(ItemKind::Field, Some("x"), "x")]);

    // Comma-separated members: one TS 1005 on the comma with the comma
    // consumed, then both members (reference shape).
    let source = "class A { x, y }";
    assert_eq!(
        errors(source),
        [(
            Some(SyntaxErrorKind::LexTokenExpected),
            "';' expected.".to_string(),
            ",".to_string()
        )]
    );
    assert_members(
        source,
        &[
            (ItemKind::Field, Some("x"), "x"),
            (ItemKind::Field, Some("y"), "y"),
        ],
    );

    // Same-line member junk after a type annotation behaves the same.
    let source = "class A { x: number y: string }";
    assert_eq!(
        errors(source),
        [(
            Some(SyntaxErrorKind::LexTokenExpected),
            "';' expected.".to_string(),
            "y".to_string()
        )]
    );
    assert_members(
        source,
        &[
            (ItemKind::Field, Some("x"), "x: number"),
            (ItemKind::Field, Some("y"), "y: string"),
        ],
    );
    let source = "class A { x = 1, y = 2 }";
    assert_eq!(parse(source).errors.len(), 1, "{:?}", parse(source).errors);
    assert_members(
        source,
        &[
            (ItemKind::Field, Some("x"), "x = 1"),
            (ItemKind::Field, Some("y"), "y = 2"),
        ],
    );

    // The following top-level declaration survives every shape.
    for source in [
        "class A { x }\nconst after = 1;",
        "class A { x y }\nconst after = 1;",
        "class A { x, y }\nconst after = 1;",
    ] {
        let output = parse(source);
        assert_eq!(
            output.module.items[1].name.as_deref(),
            Some("after"),
            "{source}"
        );
    }

    let source = "struct S { x y }";
    let output = parse(source);
    assert_eq!(output.errors.len(), 1, "{:?}", output.errors);
    assert!(
        output.module.items[0].members.len() >= 2,
        "{:?}",
        output.module
    );
}

// ------------------------------------------------------ literal member names

#[test]
fn literal_member_names_become_named_members() {
    for (source, kind, name, text) in [
        (
            "class A { 'x': number }",
            ItemKind::Field,
            "'x'",
            "'x': number",
        ),
        (
            "interface I { 'a-b': string }",
            ItemKind::Field,
            "'a-b'",
            "'a-b': string",
        ),
        ("class A { 1: number }", ItemKind::Field, "1", "1: number"),
        ("class A { 1.5 }", ItemKind::Field, "1.5", "1.5"),
        (
            "class A { 0x10: number }",
            ItemKind::Field,
            "0x10",
            "0x10: number",
        ),
        (
            "class A { 'x'() {} }",
            ItemKind::Function,
            "'x'",
            "'x'() {}",
        ),
        (
            "class A { 'x'<T>(v: T) {} }",
            ItemKind::Function,
            "'x'",
            "'x'<T>(v: T) {}",
        ),
        (
            "interface I { 'x'(): void }",
            ItemKind::Function,
            "'x'",
            "'x'(): void",
        ),
        (
            "class A { public static readonly 'x': number = 1 }",
            ItemKind::Field,
            "'x'",
            "public static readonly 'x': number = 1",
        ),
        (
            "class A { 'x'?: number }",
            ItemKind::Field,
            "'x'",
            "'x'?: number",
        ),
        (
            "class A { 'x'!: number }",
            ItemKind::Field,
            "'x'",
            "'x'!: number",
        ),
        (
            "struct S { 'x': number }",
            ItemKind::Field,
            "'x'",
            "'x': number",
        ),
        (
            "class A { static 1: number }",
            ItemKind::Field,
            "1",
            "static 1: number",
        ),
    ] {
        assert_clean(source);
        assert_members(source, &[(kind, Some(name), text)]);
        assert_eq!(name_text(source, 0), name, "{source}");
        assert_eq!(binder_child_names(source), [name], "{source}");
    }

    // A literal accessor keeps its accessor kind.
    let source = "class A { get 'x'() { return 1 } }";
    let output = assert_clean(source);
    assert_eq!(
        output.module.items[0].members[0].name.as_deref(),
        Some("'x'")
    );
    assert_eq!(
        output.module.items[0].members[0]
            .signature
            .as_ref()
            .expect("getter signature")
            .accessor,
        Some(AccessorKind::Get)
    );

    // The following member and top-level declaration survive.
    let source = "class A { 'x': number; y: string }\nconst after = 1;";
    let output = assert_clean(source);
    assert_members(
        source,
        &[
            (ItemKind::Field, Some("'x'"), "'x': number;"),
            (ItemKind::Field, Some("y"), "y: string"),
        ],
    );
    assert_eq!(output.module.items[1].name.as_deref(), Some("after"));
}

#[test]
fn literal_member_name_recovery_keeps_siblings() {
    // Same-line junk after a literal name follows the ASI shape.
    let source = "class A { 'x' y }";
    let _output = parse(source);
    assert_eq!(
        errors(source),
        [(
            Some(SyntaxErrorKind::LexTokenExpected),
            "';' expected.".to_string(),
            "y".to_string()
        )]
    );
    assert_members(
        source,
        &[
            (ItemKind::Field, Some("'x'"), "'x'"),
            (ItemKind::Field, Some("y"), "y"),
        ],
    );

    let source = "class A { 'x': number, y: string }";
    let output = parse(source);
    assert_eq!(output.errors.len(), 1, "{:?}", output.errors);
    assert_members(
        source,
        &[
            (ItemKind::Field, Some("'x'"), "'x': number"),
            (ItemKind::Field, Some("y"), "y: string"),
        ],
    );

    // A missing type keeps the literal name and reports TS 1110.
    let source = "class A { 'x': }";
    let output = parse(source);
    assert_eq!(
        errors(source),
        [(
            Some(SyntaxErrorKind::TypeExpected),
            "Type expected.".to_string(),
            "}".to_string()
        )]
    );
    assert_eq!(
        output.module.items[0].members[0].name.as_deref(),
        Some("'x'")
    );

    // An unclosed body keeps the field and the top-level sibling.
    let source = "class A { 'x': number\n}\nconst after = 1;";
    let output = assert_clean(source);
    assert_eq!(output.module.items[0].members.len(), 1);
    assert_eq!(output.module.items[1].name.as_deref(), Some("after"));
}

// --------------------------------------- member-start junk and class bail-out

#[test]
fn member_start_junk_reports_ts_1068_and_keeps_both_members() {
    // Comma after a method body: TS 1068 on the comma, both members stay.
    let source = "class A { x() {}, y() {} }";
    let _output = parse(source);
    assert_eq!(
        errors(source),
        [(
            Some(SyntaxErrorKind::ClassMemberExpected),
            "Unexpected token. A constructor, method, accessor, or property was expected."
                .to_string(),
            ",".to_string()
        )]
    );
    assert_members(
        source,
        &[
            (ItemKind::Function, Some("x"), "x() {}"),
            (ItemKind::Function, Some("y"), "y() {}"),
        ],
    );

    // Doubled comma: the first closes the member (TS 1005), the second is
    // member-start junk (TS 1068); both names stay members.
    let source = "class A { x,, y }";
    let _output = parse(source);
    assert_eq!(
        errors(source),
        [
            (
                Some(SyntaxErrorKind::LexTokenExpected),
                "';' expected.".to_string(),
                ",".to_string()
            ),
            (
                Some(SyntaxErrorKind::ClassMemberExpected),
                "Unexpected token. A constructor, method, accessor, or property was expected."
                    .to_string(),
                ",".to_string()
            ),
        ]
    );
    assert_members(
        source,
        &[
            (ItemKind::Field, Some("x"), "x"),
            (ItemKind::Field, Some("y"), "y"),
        ],
    );

    // Leading comma, `=`, and closers are consumed after the report.
    for (source, text, member) in [
        ("class A { , x }", ",", (ItemKind::Field, Some("x"), "x")),
        ("class A { = 1 }", "=", (ItemKind::Field, Some("1"), "1")),
    ] {
        let output = parse(source);
        assert_eq!(
            errors(source),
            [(
                Some(SyntaxErrorKind::ClassMemberExpected),
                "Unexpected token. A constructor, method, accessor, or property was expected."
                    .to_string(),
                text.to_string()
            )],
            "{source}"
        );
        assert_members(source, &[member]);
        assert_eq!(output.module.items[0].members.len(), 1, "{source}");
    }

    let source = "class A { ) }";
    let output = parse(source);
    assert_eq!(
        errors(source),
        [(
            Some(SyntaxErrorKind::ClassMemberExpected),
            "Unexpected token. A constructor, method, accessor, or property was expected."
                .to_string(),
            ")".to_string()
        )]
    );
    assert!(output.module.items[0].members.is_empty());
    assert_eq!(
        find_node(&output.green, SyntaxKind::ClassDeclaration)
            .expect("class node")
            .text(),
        source
    );
}

#[test]
fn class_body_junk_ends_the_body_and_keeps_following_declarations() {
    // Orphan block after a field: TS 1005 on the `{`, the class node ends
    // before it, the block is a sibling and the stray `}` reports TS 1128.
    let source = "class A { x {} }\nconst after = 1;";
    let output = parse(source);
    assert_eq!(
        errors(source),
        [
            (
                Some(SyntaxErrorKind::LexTokenExpected),
                "';' expected.".to_string(),
                "{".to_string()
            ),
            (
                Some(SyntaxErrorKind::DeclarationExpected),
                "Declaration or statement expected.".to_string(),
                "}".to_string()
            ),
        ]
    );
    assert_eq!(
        find_node(&output.green, SyntaxKind::ClassDeclaration)
            .expect("class node")
            .text(),
        "class A { x"
    );
    assert_members(source, &[(ItemKind::Field, Some("x"), "x")]);
    assert!(
        output
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("after")),
        "the following declaration survives: {:?}",
        output.module.items
    );

    // The same shape after a typed field and after an initializer.
    for (source, class_text) in [
        ("class A { x: number {} }", "class A { x: number"),
        ("class A { x = 1 {} }", "class A { x = 1"),
    ] {
        let output = parse(source);
        assert_eq!(
            errors(source),
            [
                (
                    Some(SyntaxErrorKind::LexTokenExpected),
                    "';' expected.".to_string(),
                    "{".to_string()
                ),
                (
                    Some(SyntaxErrorKind::DeclarationExpected),
                    "Declaration or statement expected.".to_string(),
                    "}".to_string()
                ),
            ],
            "{source}"
        );
        assert_eq!(
            find_node(&output.green, SyntaxKind::ClassDeclaration)
                .expect("class node")
                .text(),
            class_text,
            "{source}"
        );
    }

    // A line break makes the `{` member-start junk (TS 1068) instead.
    let source = "class A { x\n{} }";
    let _output = parse(source);
    assert_eq!(
        errors(source),
        [
            (
                Some(SyntaxErrorKind::ClassMemberExpected),
                "Unexpected token. A constructor, method, accessor, or property was expected."
                    .to_string(),
                "{".to_string()
            ),
            (
                Some(SyntaxErrorKind::DeclarationExpected),
                "Declaration or statement expected.".to_string(),
                "}".to_string()
            ),
        ]
    );
    assert_members(source, &[(ItemKind::Field, Some("x"), "x")]);

    // Bigint and template member names are not names: TS 1068 and the body
    // ends, leaving the token to the statement list.
    for source in ["class A { 1n }", "class A { `x` }"] {
        let output = parse(source);
        assert_eq!(
            output.errors[0].kind,
            Some(SyntaxErrorKind::ClassMemberExpected),
            "{source}: {:?}",
            output.errors
        );
        assert_eq!(
            output.errors[0].message,
            "Unexpected token. A constructor, method, accessor, or property was expected."
        );
        assert_eq!(
            find_node(&output.green, SyntaxKind::ClassDeclaration)
                .expect("class node")
                .text(),
            "class A {",
            "{source}"
        );
        assert!(output.module.items[0].members.is_empty(), "{source}");
    }

    // A member tail report at junk does not stack a second 1068.
    let source = "class A { x: number 1n }";
    let output = parse(source);
    assert_eq!(output.errors.len(), 2, "{:?}", output.errors);
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::LexTokenExpected),
        "{:?}",
        output.errors
    );
    assert_eq!(
        output.errors[1].kind,
        Some(SyntaxErrorKind::DeclarationExpected),
        "{:?}",
        output.errors
    );
}

// ------------------------------------------------------------ bare constructor

#[test]
fn bare_constructor_is_a_constructor_member_with_a_missing_paren() {
    for (source, anchor) in [
        ("class A { constructor }", "}"),
        ("class A { constructor\n}", "}"),
        ("class A { constructor: number }", ":"),
        ("class A { static constructor }", "}"),
    ] {
        let output = parse(source);
        assert_eq!(
            errors(source),
            [(
                Some(SyntaxErrorKind::LexTokenExpected),
                "'(' expected.".to_string(),
                anchor.to_string()
            )],
            "{source}"
        );
        let member = &output.module.items[0].members[0];
        assert_eq!(member.kind, ItemKind::Function, "{source}");
        assert_eq!(member.name.as_deref(), Some("constructor"), "{source}");
        assert_eq!(name_text(source, 0), "constructor", "{source}");
    }

    // The declared parameter list keeps the ordinary method shape.
    let source = "class A { constructor() {} }";
    let output = assert_clean(source);
    assert_eq!(
        output.module.items[0].members[0].name.as_deref(),
        Some("constructor")
    );
    assert!(output.module.items[0].members[0].signature.is_some());
    assert_eq!(binder_child_names(source), ["constructor"]);

    // A quoted name is a literal member name, not the constructor keyword.
    let source = "class A { 'constructor'() {} }";
    assert_clean(source);
    assert_members(
        source,
        &[(
            ItemKind::Function,
            Some("'constructor'"),
            "'constructor'() {}",
        )],
    );
}

// ------------------------------------------------- statement-keyword bodies

/// Probed reference shapes (DevEco 26.0.0.821, TS 4.9.5-h1, ETS, parse-only)
/// for a class/struct body whose content is a *statement*: the keyword is not
/// a member start unless `(`/`<`/`!`/`:`/`=`/`?` or an ASI boundary follows
/// it, so it becomes member-start junk (TS 1068 on the keyword, the body ends
/// there and the enclosing statement list re-parses the text; the orphan `}`
/// reports TS 1128).
#[test]
fn statement_keywords_in_a_member_body_take_the_junk_path() {
    for (source, keyword, body_text) in [
        ("class A { return 1; }", "return", "class A {"),
        ("class A { throw e; }", "throw", "class A {"),
        ("class A { var x = 1; }", "var", "class A {"),
        ("class A { let x = 1; }", "let", "class A {"),
        ("class A { do { y(); } while (x); }", "do", "class A {"),
        ("class A { try { y(); } catch (e) {} }", "try", "class A {"),
        ("struct S { return 1; }", "return", "struct S {"),
    ] {
        let output = parse(source);
        assert_eq!(
            errors(source),
            [
                (
                    Some(SyntaxErrorKind::ClassMemberExpected),
                    "Unexpected token. A constructor, method, accessor, or property was expected."
                        .to_string(),
                    keyword.to_string()
                ),
                (
                    Some(SyntaxErrorKind::DeclarationExpected),
                    "Declaration or statement expected.".to_string(),
                    "}".to_string()
                ),
            ],
            "{source}: {:?}",
            output.errors
        );
        let kind = if source.starts_with("struct") {
            SyntaxKind::StructDeclaration
        } else {
            SyntaxKind::ClassDeclaration
        };
        assert_eq!(
            find_node(&output.green, kind).expect("body node").text(),
            body_text,
            "{source}"
        );
        assert!(output.module.items[0].members.is_empty(), "{source}");
        // The statement itself is re-parsed as a sibling, not swallowed.
        assert_eq!(output.module.items.len(), 2, "{source}");
    }

    // `else` is not a statement start either: it is consumed after the report
    // and the following `{` is the token that ends the body (probe:
    // `class A { if (x) { return 1; } else { return 2; } }` reports TS 1068
    // twice, on `else` and on `{`).
    let source = "class A { if (x) { return 1; } else { return 2; } }";
    let output = parse(source);
    assert_eq!(
        errors(source),
        [
            (
                Some(SyntaxErrorKind::ClassMemberExpected),
                "Unexpected token. A constructor, method, accessor, or property was expected."
                    .to_string(),
                "else".to_string()
            ),
            (
                Some(SyntaxErrorKind::ClassMemberExpected),
                "Unexpected token. A constructor, method, accessor, or property was expected."
                    .to_string(),
                "{".to_string()
            ),
            (
                Some(SyntaxErrorKind::DeclarationExpected),
                "Declaration or statement expected.".to_string(),
                "}".to_string()
            ),
        ],
        "{:?}",
        output.errors
    );
    assert_eq!(
        find_node(&output.green, SyntaxKind::ClassDeclaration)
            .expect("class node")
            .text(),
        "class A { if (x) { return 1; } else"
    );
    assert_members(
        source,
        &[(ItemKind::Function, Some("if"), "if (x) { return 1; }")],
    );

    // The trailing declaration survives a keyword bail-out.
    for source in [
        "class A { return 1; }\nclass After {}",
        "class A { var x = 1; }\nconst after = 1;",
    ] {
        let output = parse(source);
        assert!(
            output
                .module
                .items
                .iter()
                .any(|item| matches!(item.name.as_deref(), Some("After" | "after"))),
            "{source}: {:?}",
            output.module.items
        );
    }
}

/// The same keyword rule keeps the forms the reference *does* read as
/// members: a keyword followed by a member continuation or an ASI boundary is
/// a member name, so `if (x) {}` is a method named `if` and the body keeps
/// parsing after it.
#[test]
fn statement_keywords_with_a_member_continuation_stay_members() {
    // Probed: MethodDeclaration named `if`/`while`, PropertyDeclaration named
    // `return`/`break`/`continue`, and a following member that stays inside.
    for (source, members) in [
        (
            "class A { if (x) { y(); } z = 1; }",
            vec![
                (ItemKind::Function, "if", "if (x) { y(); }"),
                (ItemKind::Field, "z", "z = 1;"),
            ],
        ),
        (
            "class A { while (x) {} y = 1; }",
            vec![
                (ItemKind::Function, "while", "while (x) {}"),
                (ItemKind::Field, "y", "y = 1;"),
            ],
        ),
        (
            "class A { a = 1; if (c) { y(); } z = 2; }",
            vec![
                (ItemKind::Field, "a", "a = 1;"),
                (ItemKind::Function, "if", "if (c) { y(); }"),
                (ItemKind::Field, "z", "z = 2;"),
            ],
        ),
    ] {
        assert_clean(source);
        let expected: Vec<(ItemKind, Option<&str>, &str)> = members
            .iter()
            .map(|(kind, name, text)| (*kind, Some(*name), *text))
            .collect();
        assert_members(source, &expected);
    }

    // Reserved-word names with an ASI boundary stay properties.
    for (source, name, text) in [
        ("class A { return }", "return", "return"),
        ("class A { return; }", "return", "return;"),
        ("class A { break; }", "break", "break;"),
        ("class A { continue; }", "continue", "continue;"),
        ("class A { if }", "if", "if"),
        ("class A { new }", "new", "new"),
    ] {
        assert_clean(source);
        assert_members(source, &[(ItemKind::Field, Some(name), text)]);
    }

    // A keyword with a continuation is a member even when the body then ends.
    let source = "class A { if (x) {} }\nclass After {}";
    assert_clean(source);
    assert_members(source, &[(ItemKind::Function, Some("if"), "if (x) {}")]);
}

/// Reference recovery for junk tokens that cannot start a statement or
/// declaration: TS 1068 is reported once and the token is *consumed*, so the
/// body keeps parsing. Probed tokens: `,` `=` `)` `]` `:` `?` `=>` `else`
/// `case` `extends` `.` `...` `?.`.
#[test]
fn non_statement_junk_is_consumed_after_the_report() {
    for (source, junk, member) in [
        ("class A { , x }", ",", (ItemKind::Field, Some("x"), "x")),
        ("class A { = 1 }", "=", (ItemKind::Field, Some("1"), "1")),
        ("class A { . x }", ".", (ItemKind::Field, Some("x"), "x")),
        ("class A { : x }", ":", (ItemKind::Field, Some("x"), "x")),
        ("class A { ? x }", "?", (ItemKind::Field, Some("x"), "x")),
        (
            "class A { else x }",
            "else",
            (ItemKind::Field, Some("x"), "x"),
        ),
        (
            "class A { extends 1 }",
            "extends",
            (ItemKind::Field, Some("1"), "1"),
        ),
        (
            "class A { ?. y = 1 }",
            "?.",
            (ItemKind::Field, Some("y"), "y = 1"),
        ),
    ] {
        let output = parse(source);
        assert_eq!(
            errors(source),
            [(
                Some(SyntaxErrorKind::ClassMemberExpected),
                "Unexpected token. A constructor, method, accessor, or property was expected."
                    .to_string(),
                junk.to_string()
            )],
            "{source}: {:?}",
            output.errors
        );
        assert_members(source, &[member]);
        assert_eq!(output.module.items.len(), 1, "{source}");
    }
}

// ------------------------------------------------------------ interface body

/// Probed reference shape for `interface I { x {} }`: TS 1131 `Property or
/// signature expected.` anchored on the name, the interface body ends there,
/// and the outer statement list re-parses `x` (TS 1005 on the `{`, a sibling
/// block, TS 1128 on the orphan `}`).
#[test]
fn interface_body_member_junk_reports_ts_1131_and_ends_the_body() {
    let source = "interface I { x {} }";
    let output = parse(source);
    assert_eq!(
        errors(source),
        [
            (
                Some(SyntaxErrorKind::PropertyOrSignatureExpected),
                "Property or signature expected.".to_string(),
                "x".to_string()
            ),
            (
                // The re-parsed `x` statement owns this report; both
                // syntactic kinds carry TS 1005 "';' expected.".
                Some(SyntaxErrorKind::LexCommaExpected),
                "';' expected.".to_string(),
                "{".to_string()
            ),
            (
                Some(SyntaxErrorKind::DeclarationExpected),
                "Declaration or statement expected.".to_string(),
                "}".to_string()
            ),
        ],
        "{:?}",
        output.errors
    );
    assert_eq!(
        find_node(&output.green, SyntaxKind::InterfaceDeclaration)
            .expect("interface node")
            .text(),
        "interface I {"
    );
    assert!(
        output.module.items[0].members.is_empty(),
        "{:?}",
        output.module
    );
    assert!(find_node(&output.green, SyntaxKind::BlockStatement).is_some());

    // Same shape with a later member and a later declaration.
    let source = "interface I { a: number; x {} b: string }";
    let output = parse(source);
    assert_eq!(
        errors(source),
        [
            (
                Some(SyntaxErrorKind::PropertyOrSignatureExpected),
                "Property or signature expected.".to_string(),
                "x".to_string()
            ),
            (
                // The re-parsed `x` statement owns this report; both
                // syntactic kinds carry TS 1005 "';' expected.".
                Some(SyntaxErrorKind::LexCommaExpected),
                "';' expected.".to_string(),
                "{".to_string()
            ),
            (
                Some(SyntaxErrorKind::DeclarationExpected),
                "Declaration or statement expected.".to_string(),
                "}".to_string()
            ),
        ],
        "{:?}",
        output.errors
    );
    assert_members(source, &[(ItemKind::Field, Some("a"), "a: number;")]);

    let source = "interface I { x {} }\ninterface After {}";
    let output = parse(source);
    assert_eq!(output.errors.len(), 3, "{:?}", output.errors);
    assert!(
        output
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("After")),
        "{:?}",
        output.module.items
    );

    // `=` is not a type-member continuation either: TS 1131 on the name and
    // the body ends (no TS 1005, because `}` terminates the re-parsed
    // statement silently).
    let source = "interface I { x = 1 }";
    let output = parse(source);
    assert_eq!(
        errors(source),
        [
            (
                Some(SyntaxErrorKind::PropertyOrSignatureExpected),
                "Property or signature expected.".to_string(),
                "x".to_string()
            ),
            (
                Some(SyntaxErrorKind::DeclarationExpected),
                "Declaration or statement expected.".to_string(),
                "}".to_string()
            ),
        ],
        "{:?}",
        output.errors
    );
    assert!(output.module.items[0].members.is_empty());

    // A `!` is not a type-member continuation (probe: TS 1131 then the
    // non-null expression is re-parsed as a sibling).
    let source = "interface I { x! }";
    let output = parse(source);
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::PropertyOrSignatureExpected),
        "{:?}",
        output.errors
    );
    assert!(output.module.items[0].members.is_empty());

    // The type-member rule keeps the shapes that *are* signatures.
    for source in [
        "interface I { x; }",
        "interface I { x }",
        "interface I { x: number }",
        "interface I { x?: number }",
        "interface I { x, y: number }",
        "interface I { (value: string): number }",
        "interface I { [key: string]: number }",
        "interface I { get y(): number }",
        "interface I { readonly x: number }",
        "interface I { static: number }",
    ] {
        assert_clean(source);
    }

    // Type literals use the same rule (probe: `type T = { x {} };` reports
    // TS 1131 at `x` and the literal ends before it).
    let source = "type T = { x {} };";
    let output = parse(source);
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::PropertyOrSignatureExpected),
        "{:?}",
        output.errors
    );
    assert_eq!(
        find_node(&output.green, SyntaxKind::TypeLiteral)
            .expect("type literal")
            .text(),
        "{"
    );
}

// ------------------------------------------------------- constructor junk

/// Probed constructor recovery: the keyword needs `(`/`<`/`!`/`:`/`=`/`?` or
/// an ASI boundary to start a member, so `constructor, x` / `constructor foo`
/// / `constructor {` are member-start junk (TS 1068 + body bail-out) while
/// `constructor = 1` keeps a `Constructor` member that ends before the `=`
/// and re-parses the initializer as the next member.
#[test]
fn constructor_junk_follows_the_member_start_rule() {
    // Junk forms: TS 1068 on `constructor`, class body ends, siblings.
    for source in [
        "class A { constructor, x }",
        "class A { constructor foo }",
        "class A { constructor { }",
        "class A { constructor 1 }",
        "class A { constructor + 1 }",
    ] {
        let output = parse(source);
        assert_eq!(
            output.errors[0].kind,
            Some(SyntaxErrorKind::ClassMemberExpected),
            "{source}: {:?}",
            output.errors
        );
        assert_eq!(
            output.errors[0].message,
            "Unexpected token. A constructor, method, accessor, or property was expected.",
            "{source}"
        );
        assert_eq!(
            find_node(&output.green, SyntaxKind::ClassDeclaration)
                .expect("class node")
                .text(),
            "class A {",
            "{source}"
        );
        assert!(output.module.items[0].members.is_empty(), "{source}");
        assert!(output.module.items.len() > 1, "{source}");
    }

    // `constructor = 1`: one report on the `=`, the Constructor member ends
    // before it and the initializer is re-parsed as a literal-named member.
    // The body stays open around both members (probe: one `ClassDeclaration`
    // spanning the whole source).
    let source = "class A { constructor = 1 }";
    let output = parse(source);
    assert_eq!(
        errors(source),
        [(
            Some(SyntaxErrorKind::LexTokenExpected),
            "'(' expected.".to_string(),
            "=".to_string()
        )]
    );
    assert_eq!(
        find_node(&output.green, SyntaxKind::ClassDeclaration)
            .expect("class node")
            .text(),
        source
    );
    assert_members(
        source,
        &[
            (ItemKind::Function, Some("constructor"), "constructor"),
            (ItemKind::Field, Some("1"), "1"),
        ],
    );

    // With a comma-separated initializer list the following members stay.
    let source = "class A { constructor = 1, y = 2 }";
    let output = parse(source);
    assert_eq!(
        errors(source),
        [
            (
                Some(SyntaxErrorKind::LexTokenExpected),
                "'(' expected.".to_string(),
                "=".to_string()
            ),
            (
                Some(SyntaxErrorKind::LexTokenExpected),
                "';' expected.".to_string(),
                ",".to_string()
            ),
        ],
        "{:?}",
        output.errors
    );
    assert_members(
        source,
        &[
            (ItemKind::Function, Some("constructor"), "constructor"),
            (ItemKind::Field, Some("1"), "1"),
            (ItemKind::Field, Some("y"), "y = 2"),
        ],
    );

    // `?` and `[` are member starts, so the constructor ends before them and
    // the generic junk/consume path keeps the body going: the body stays open
    // around the constructor and the following member (probe: one
    // `ClassDeclaration` spanning the whole source).
    let source = "class A { constructor? x = 1 }";
    let output = parse(source);
    assert_eq!(
        errors(source),
        [(
            Some(SyntaxErrorKind::LexTokenExpected),
            "'(' expected.".to_string(),
            "?".to_string()
        )]
    );
    assert_eq!(
        find_node(&output.green, SyntaxKind::ClassDeclaration)
            .expect("class node")
            .text(),
        source
    );
    assert_members(
        source,
        &[
            (ItemKind::Function, Some("constructor"), "constructor"),
            (ItemKind::Field, Some("x"), "x = 1"),
        ],
    );
}

/// End of file inside a member body: the missing closer is reported once, at
/// the end-of-file position, and does not stack on an earlier zero-width
/// report at the same position (DevEco probes `class A { return` → one
/// TS 1005 "'}' expected.", `class A { constructor` → one TS 1005
/// "'(' expected.", `class A { if (x) {` → one TS 1005 "'}' expected.",
/// `struct S { if (x) {` and `interface I { x` the same), while a keyword
/// bail-out leaves no closer report at all (`class A { var x = 1;` → TS 1068
/// only).
#[test]
fn end_of_file_inside_a_member_body_reports_one_closer() {
    // The property-shaped `return` member ends by ASI; the body then reports
    // the missing `}` at end of file.
    let source = "class A { return";
    let output = parse(source);
    assert_eq!(output.errors.len(), 1, "{source}: {:?}", output.errors);
    assert_eq!(output.errors[0].message, "'}' expected.");
    assert_members(source, &[(ItemKind::Field, Some("return"), "return")]);

    let source = "class A { constructor";
    let output = parse(source);
    assert_eq!(output.errors.len(), 1, "{source}: {:?}", output.errors);
    assert_eq!(output.errors[0].message, "'(' expected.");
    assert_members(
        source,
        &[(ItemKind::Function, Some("constructor"), "constructor")],
    );

    for source in [
        "class A { if (x) {",
        "struct S { if (x) {",
        "interface I { x",
    ] {
        let output = parse(source);
        assert_eq!(output.errors.len(), 1, "{source}: {:?}", output.errors);
        assert_eq!(output.errors[0].message, "'}' expected.", "{source}");
    }

    // A keyword bail-out leaves the closer to the (absent) rest of the file:
    // only the TS 1068 report.
    for source in ["class A { var x = 1;", "class A { 1n"] {
        let output = parse(source);
        assert_eq!(output.errors.len(), 1, "{source}: {:?}", output.errors);
        assert_eq!(
            output.errors[0].kind,
            Some(SyntaxErrorKind::ClassMemberExpected),
            "{source}"
        );
    }
}

/// A `[` right after a member *name* is a member continuation, whatever the
/// name is (the reference's `isClassMemberStart` accepts the bracket group
/// after the name it just consumed). DevEco probes: `class A { if[1] = 2 }`,
/// `class A { while[ ] }`, `class A { return[1] = 2 }`, `class A { case[1] =
/// 2 }`, `class A { var[ ] }`, `class A { typeof[1] = 2 }` and
/// `class A { do[1] = 2 }` all report exactly one TS 1005 `';' expected.` on
/// the `[` (the member tail's missing terminator), keep the keyword-named
/// member and the bracket group as the next member, and close the body;
/// `class A { constructor[ ] }` reports TS 1005 `'(' expected.` on the `[`
/// instead, because the `Constructor` node owns that report. Rust took every
/// one of these for member-start junk (TS 1068) and lost the body.
#[test]
fn a_bracket_group_after_a_member_name_keeps_the_member() {
    for (source, name) in [
        ("class A { if[1] = 2 }", "if"),
        ("class A { if[ ] }", "if"),
        ("class A { while[1] = 2 }", "while"),
        ("class A { return[1] = 2 }", "return"),
        ("class A { throw[ ] }", "throw"),
        ("class A { do[1] = 2 }", "do"),
        ("class A { var[1] = 2 }", "var"),
        ("class A { let[ ] }", "let"),
        ("class A { case[1] = 2 }", "case"),
        ("class A { typeof[1] = 2 }", "typeof"),
        ("class A { delete[ ] }", "delete"),
    ] {
        let output = parse(source);
        assert_eq!(
            errors(source),
            [(
                Some(SyntaxErrorKind::LexTokenExpected),
                "';' expected.".to_string(),
                "[".to_string()
            )],
            "{source}: {:?}",
            output.errors
        );
        assert_eq!(
            find_node(&output.green, SyntaxKind::ClassDeclaration)
                .expect("class node")
                .text(),
            source,
            "{source}"
        );
        assert_eq!(
            name_text(source, 0),
            name,
            "{source}: the keyword stays the member name"
        );
    }

    // The `Constructor` node owns the `(` report, so the bracket group is a
    // separate member of a body that still closes.
    for source in [
        "class A { constructor[ ] }",
        "class A { constructor[ ]: number }",
    ] {
        let output = parse(source);
        assert_eq!(
            errors(source),
            [(
                Some(SyntaxErrorKind::LexTokenExpected),
                "'(' expected.".to_string(),
                "[".to_string()
            )],
            "{source}: {:?}",
            output.errors
        );
        assert_eq!(
            find_node(&output.green, SyntaxKind::ClassDeclaration)
                .expect("class node")
                .text(),
            source,
            "{source}"
        );
        assert_eq!(
            members(source)
                .first()
                .map(|(kind, name, _)| (*kind, name.as_deref())),
            Some((ItemKind::Function, Some("constructor"))),
            "{source}"
        );
    }
}

/// `let` and `var` are *not* member modifiers: inside a class/struct/interface
/// body they are the member name itself, so the declaration forms never fire
/// (DevEco probes: `class A { var; }`, `class A { let = 1 }`,
/// `class A { var: number }`, `class A { var! }`, `class A { var? }`,
/// `class A { var() {} }` and `class A { let<T>() {} }` are all clean
/// members named `var`/`let`). Only `class A { var x = 1 }` — where `x` is not
/// a member continuation — is junk, and that path is unchanged. Rust used to
/// report TS 1134 `Variable declaration expected.` on the declaration tail.
#[test]
fn let_and_var_are_member_names_in_a_member_body() {
    for (source, name, text) in [
        ("class A { var; }", "var", "var;"),
        ("class A { let; }", "let", "let;"),
        ("class A { var = 1 }", "var", "var = 1"),
        ("class A { let = 1 }", "let", "let = 1"),
        ("class A { var: number }", "var", "var: number"),
        ("class A { var! }", "var", "var!"),
        ("class A { var? }", "var", "var?"),
        ("struct S { var = 1 }", "var", "var = 1"),
        ("interface I { var: number }", "var", "var: number"),
        ("interface I { let; }", "let", "let;"),
    ] {
        assert_clean(source);
        assert_members(source, &[(ItemKind::Field, Some(name), text)]);
    }

    // A method name keeps the method shape.
    for (source, name) in [
        ("class A { var() {} }", "var"),
        ("class A { let() {} }", "let"),
        ("class A { var<T>() {} }", "var"),
        ("class A { let<T>() {} }", "let"),
    ] {
        assert_clean(source);
        let expected = source
            .trim_start_matches("class A { ")
            .trim_end_matches(" }")
            .to_string();
        assert_members(source, &[(ItemKind::Function, Some(name), &expected)]);
    }

    // The junk path is unchanged where the name is followed by a non-member
    // token: TS 1068, and the body bails out.
    for source in ["class A { var x = 1 }", "class A { let x = 1 }"] {
        let output = parse(source);
        assert_eq!(
            output.errors[0].kind,
            Some(SyntaxErrorKind::ClassMemberExpected),
            "{source}: {:?}",
            output.errors
        );
        assert_eq!(
            find_node(&output.green, SyntaxKind::ClassDeclaration)
                .expect("class node")
                .text(),
            "class A {",
            "{source}"
        );
    }

    // `const` stays a member modifier, so its declaration shape is untouched:
    // the outline keeps the historical `Const` item kind for the member, whose
    // text is the whole `const x = 1` (the reference's node is a
    // `PropertyDeclaration`; the CST node text is what the outline records).
    for (source, name, text) in [
        ("class A { const x = 1 }", "x", "const x = 1"),
        ("struct S { const x = 1 }", "x", "const x = 1"),
    ] {
        assert_clean(source);
        assert_members(source, &[(ItemKind::Const, Some(name), text)]);
    }
}

/// Junk at the *end* of a member body and the members the reference keeps
/// around it stay usable downstream: the binder still projects the members
/// that survived and the declarations that follow the bail-out. DevEco probe
/// `class A { a: number = 1; return 2; }\nclass After { b = 3 }`: one TS 1068
/// on `return`, TS 1128 on the orphan `}`, `class A` ends after `a`'s
/// declaration and `class After` binds normally.
#[test]
fn members_around_member_junk_stay_usable_downstream() {
    let source = "class A { a: number = 1; return 2; }\nclass After { b = 3 }";
    let output = parse(source);
    assert_eq!(
        errors(source),
        [
            (
                Some(SyntaxErrorKind::ClassMemberExpected),
                "Unexpected token. A constructor, method, accessor, or property was expected."
                    .to_string(),
                "return".to_string()
            ),
            (
                Some(SyntaxErrorKind::DeclarationExpected),
                "Declaration or statement expected.".to_string(),
                "}".to_string()
            ),
        ],
        "{:?}",
        output.errors
    );
    // Junk in the middle of a body: the member before it survives and the
    // member-shaped text after it is a sibling statement, exactly like the
    // reference re-parse.
    assert_members(source, &[(ItemKind::Field, Some("a"), "a: number = 1;")]);
    assert_eq!(
        binder_child_names(source),
        ["a"],
        "class A keeps its member"
    );

    // The following declaration and its members are untouched by the bail-out.
    let parsed = parse(source);
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("After")),
        "{:?}",
        parsed.module.items
    );
    let scope = bind_module(&parsed, &[]);
    let after = scope
        .symbols
        .iter()
        .find(|symbol| symbol.name == "After")
        .expect("following declaration binds");
    assert_eq!(after.children.len(), 1);
    assert_eq!(after.children[0].name, "b");

    // The same holds when the junk follows a method and inside a struct.
    let source = "struct S { a = 1; var x = 2; }\nclass After { b = 3 }";
    let output = parse(source);
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::ClassMemberExpected),
        "{:?}",
        output.errors
    );
    assert_members(source, &[(ItemKind::Field, Some("a"), "a = 1;")]);
    assert_eq!(binder_child_names(source), ["a"]);
}

/// Documented exclusions: recovery shapes this slice deliberately leaves at
/// the pre-existing behaviour because the divergence is in another subsystem.
///
/// * `class A { if x = 1 }` — the member-start path is reference-exact (TS
///   1068 on `if`, the body ends there, the text is re-parsed as a sibling).
///   The *statement* recovery of the leftover `if x = 1` differs: the
///   reference reports TS 1005 `')' expected.` on the closing `}`, Rust's
///   if-statement recovery reports TS 1128 there. The same divergence exists
///   for every `if`/`while`/`for`/`do`/`try`/`typeof`/`delete` bail-out and is
///   unchanged from the pre-slice baseline (`function f(;;) {}` and top-level
///   `case 1: break;` carry the same class of pre-existing differences).
/// * `class A { constructor*() {} }` — the member-start path is
///   reference-exact (TS 1068 on `constructor`), while the re-parsed
///   `constructor*() {}` statement keeps the reference's TS 1109 on `)` but
///   not its TS 1005 on the following `{`: this parser only splits an
///   expression statement from a following block when the expression is a
///   lone identifier (the `stmt-try-missing-braces` baseline case depends on
///   that).
/// * an unclosed body at end of file keeps its trailing trivia in the item
///   range (`class A {\n` spans `0..10` here, the reference's node ends at
///   `9`); the diagnostics are exact for every such shape.
#[test]
fn unreached_member_recovery_shapes_stay_honest() {
    // The member-start report and the body extent are the reference's; only
    // the leftover statement's own closer report differs.
    let source = "class A { if x = 1 }";
    let output = parse(source);
    assert_eq!(
        errors(source),
        [
            (
                Some(SyntaxErrorKind::ClassMemberExpected),
                "Unexpected token. A constructor, method, accessor, or property was expected."
                    .to_string(),
                "if".to_string()
            ),
            (
                Some(SyntaxErrorKind::LexTokenExpected),
                "'(' expected.".to_string(),
                "x".to_string()
            ),
            (
                Some(SyntaxErrorKind::DeclarationExpected),
                "Declaration or statement expected.".to_string(),
                "}".to_string()
            ),
        ],
        "{:?}",
        output.errors
    );
    assert_eq!(
        find_node(&output.green, SyntaxKind::ClassDeclaration)
            .expect("class node")
            .text(),
        "class A {"
    );

    // The expression-statement/block split follows the lone-identifier rule.
    let source = "class A { constructor*() {} }";
    let output = parse(source);
    assert_eq!(
        output
            .errors
            .iter()
            .map(|error| error.message.as_str())
            .collect::<Vec<_>>(),
        [
            "Unexpected token. A constructor, method, accessor, or property was expected.",
            "Expression expected.",
            "Declaration or statement expected."
        ],
        "{:?}",
        output.errors
    );

    // Trailing trivia at end of file stays inside the item range; the
    // diagnostic is the reference's single TS 1005 at the end-of-file
    // position.
    let source = "class A {\n";
    let output = parse(source);
    assert_eq!(output.errors.len(), 1, "{:?}", output.errors);
    assert_eq!(output.errors[0].message, "'}' expected.");
    assert_eq!(u32::from(output.errors[0].range.start()), 10);
    assert_eq!(u32::from(output.module.items[0].range.end()), 10);
}

// ------------------------------------- keyword names: `type` is a member name

/// Every keyword of the parser's member-name table (`is_member_name_keyword` in
/// `syntax/parser/item.rs`), quoted here rather than imported: the table is
/// crate-private, and mirroring it is what makes an addition to it fail this
/// test until it is covered.
const KEYWORD_MEMBER_NAMES: &[&str] = &[
    "abstract",
    "accessor",
    "any",
    "as",
    "assert",
    "asserts",
    "async",
    "await",
    "bigint",
    "boolean",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "constructor",
    "continue",
    "debugger",
    "declare",
    "default",
    "delete",
    "do",
    "else",
    "enum",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "from",
    "function",
    "get",
    "global",
    "if",
    "implements",
    "import",
    "in",
    "infer",
    "instanceof",
    "interface",
    "intrinsic",
    "is",
    "keyof",
    "lazy",
    "let",
    "module",
    "namespace",
    "never",
    "new",
    "null",
    "number",
    "object",
    "of",
    "out",
    "override",
    "package",
    "private",
    "protected",
    "public",
    "readonly",
    "require",
    "return",
    "satisfies",
    "set",
    "static",
    "string",
    "struct",
    "super",
    "switch",
    "symbol",
    "this",
    "throw",
    "true",
    "try",
    "type",
    "typeof",
    "undefined",
    "unique",
    "unknown",
    "var",
    "void",
    "while",
    "with",
    "yield",
];

/// `type` — like every other keyword — is a **member name** inside a
/// class/struct/interface body and only opens a type alias where a statement
/// list parses declarations.
///
/// Reference evidence (DevEco 26.0.0.821, customized TypeScript
/// `4.9.5-h1.AllScenario.devcostudio.r578`, ETS, parse-only through the
/// committed `tests/reference/syntax/typescript_syntax_oracle.js`): `declare class A {
/// type: number }`, `interface I { type: number }`, `struct S { type: string =
/// '' }` and `declare class A { type(): void }` all parse with **zero**
/// diagnostics, the member being named `type`; `declare class A { type Alias =
/// string }` is member-start junk (TS 1068 on `type` plus TS 1128 at the stray
/// `}`), while `type A = string;` at module level, inside `namespace N { … }`
/// and inside a function block is a `TypeAliasDeclaration` with zero
/// diagnostics. The Rust parser reported TS 2001 `expected '=' in type alias`
/// on every member-position `type` because the statement-level alias
/// production ran before the member dispatch.
#[test]
fn type_is_a_member_name_in_a_body_and_an_alias_at_statement_level() {
    // A member named `type`: field, optional field, private optional field,
    // method — each the member continuation the name grammar already owns.
    assert_members(
        "class A { type: number }",
        &[(ItemKind::Field, Some("type"), "type: number")],
    );
    assert_members(
        "struct S { type: string = '' }",
        &[(ItemKind::Field, Some("type"), "type: string = ''")],
    );
    assert_members(
        "interface I { type: number }",
        &[(ItemKind::Field, Some("type"), "type: number")],
    );
    assert_members(
        "class A { private type?: T }",
        &[(ItemKind::Field, Some("type"), "private type?: T")],
    );
    assert_members(
        "class A { type?: SharedTransitionEffectType }",
        &[(
            ItemKind::Field,
            Some("type"),
            "type?: SharedTransitionEffectType",
        )],
    );
    assert_members(
        "class A { type(): void }",
        &[(ItemKind::Function, Some("type"), "type(): void")],
    );
    for source in [
        "class A { type: number }",
        "struct S { type: string = '' }",
        "interface I { type: number }",
        "class A { private type?: T }",
        "class A { type(): void }",
    ] {
        assert_clean(source);
        assert_eq!(name_text(source, 0), "type");
    }

    // Every keyword behaves the same way: the member dispatch owns it in a
    // body, and the declaration/statement forms claim none of them. The
    // declaration-shaped keywords are the ones that used to be swallowed
    // (`class`, `struct`, `enum`, `namespace`, `module`, `import`, `function`,
    // `const`); the rest guard the table itself, so a keyword added to it
    // without this behaviour is a red test.
    for keyword in KEYWORD_MEMBER_NAMES {
        // `constructor` is the one keyword with a member-position shape of its
        // own (asserted right below), so it is not part of the generic sweep.
        if *keyword == "constructor" {
            continue;
        }
        for (template, kind, text) in [
            ("class A { %K%: number }", ItemKind::Field, "%K%: number"),
            (
                "interface I { %K%: number }",
                ItemKind::Field,
                "%K%: number",
            ),
            ("struct S { %K%: number }", ItemKind::Field, "%K%: number"),
            ("class A { %K%(): void }", ItemKind::Function, "%K%(): void"),
            (
                "interface I { %K%(): void }",
                ItemKind::Function,
                "%K%(): void",
            ),
            (
                "class A { %K%?(): void }",
                ItemKind::Function,
                "%K%?(): void",
            ),
        ] {
            let source = template.replace("%K%", keyword);
            let text = text.replace("%K%", keyword);
            assert_clean(&source);
            assert_members(&source, &[(kind, Some(keyword), text.as_str())]);
            assert_eq!(name_text(&source, 0), *keyword, "{source}");
        }
    }

    // `constructor` keeps its own shape in both directions: a parameter list is
    // a real constructor method (`constructor(...)`), a bare name (or one
    // followed by a colon/`;`/`=`) is the reference's `Constructor` node with
    // TS 1005 `'(' expected.` anchored on the token after the name.
    assert_members(
        "class A { constructor(private x: number) {} }",
        &[(
            ItemKind::Function,
            Some("constructor"),
            "constructor(private x: number) {}",
        )],
    );
    assert_clean("class A { constructor(private x: number) {} }");
    // A bare `constructor` keeps the reference's `Constructor` node with TS
    // 1005 `'(' expected.` — the one member-position keyword with a shape of
    // its own.
    let source = "class A { constructor: number }";
    assert_eq!(
        errors(source)
            .iter()
            .map(|(_, message, text)| (message.as_str(), text.as_str()))
            .collect::<Vec<_>>(),
        [("'(' expected.", ":")]
    );

    // The alias contexts are untouched: module, namespace and block.
    let module = parse("type A = string;");
    assert!(module.errors.is_empty(), "{:?}", module.errors);
    assert_eq!(module.module.items[0].kind, ItemKind::TypeAlias);
    assert_eq!(module.module.items[0].name.as_deref(), Some("A"));

    let namespace = parse("namespace N { type A = string; }");
    assert!(namespace.errors.is_empty(), "{:?}", namespace.errors);
    assert_eq!(namespace.module.items[0].kind, ItemKind::Namespace);
    assert_eq!(
        namespace.module.items[0].members[0].kind,
        ItemKind::TypeAlias
    );

    let block = parse("function f() { type A = string; }");
    assert!(block.errors.is_empty(), "{:?}", block.errors);
    assert!(
        block.module.items[0]
            .members
            .iter()
            .any(|member| member.kind == ItemKind::TypeAlias),
        "{:?}",
        block.module.items[0].members
    );

    // A type alias shape *inside* a body is member-start junk, and the alias
    // is not swept into the body: the class body ends at `type` and the stray
    // `}` reports TS 1128, exactly like the reference.
    let source = "class A { type Alias = string }";
    let output = parse(source);
    assert_eq!(
        errors(source),
        [
            (
                Some(SyntaxErrorKind::ClassMemberExpected),
                "Unexpected token. A constructor, method, accessor, or property was expected."
                    .to_string(),
                "type".to_string()
            ),
            (
                Some(SyntaxErrorKind::DeclarationExpected),
                "Declaration or statement expected.".to_string(),
                "}".to_string()
            ),
        ],
        "{:?}",
        output.errors
    );

    // The binder projects the member names, not a phantom alias.
    assert_eq!(
        binder_child_names("class A { type: number; other: string }"),
        ["type", "other"]
    );
    assert_eq!(
        binder_child_names("interface I { type: number; other(): void }"),
        ["type", "other"]
    );

    // A member-position `type` never swallows the sibling that follows it.
    assert_members(
        "class A { type: number; after: string }",
        &[
            (ItemKind::Field, Some("type"), "type: number;"),
            (ItemKind::Field, Some("after"), "after: string"),
        ],
    );
    assert_clean("class A { type: number; after: string }");
}

// ------------------------------ optional callable members: `m?(…)`

/// An **optional callable member** — `m?(…)`, `m?<T>(…)` — is a method, not an
/// optional property followed by junk.
///
/// Reference evidence (same probe): `declare class A { m?(x: number): void }`,
/// `declare class A { m?(): void }`, `declare class A { m?<T>(x: T): void }`,
/// `interface I { m?(x: number): void }` and `declare class A { 'm'?(x:
/// number): void }` all parse with **zero** diagnostics as a
/// `MethodDeclaration`/`MethodSignature` carrying the question token — the
/// newline before `(` does not matter (`declare class A { m?\n(x: number):
/// void }` is also clean). `m?: T` stays an optional property. The Rust parser
/// read the `?` as a property marker, reported TS 1005 on the `(`, then bailed
/// the class body out of the member loop, so the parameter list was re-parsed
/// at *statement* level (TS 1128 at the closing brace) and every following
/// member cascaded.
#[test]
fn optional_callable_members_are_methods_not_optional_properties() {
    for (source, name, member_text) in [
        ("class A { m?(): void }", "m", "m?(): void"),
        (
            "class A { m?(x: number): void }",
            "m",
            "m?(x: number): void",
        ),
        ("class A { m?<T>(x: T): T }", "m", "m?<T>(x: T): T"),
        (
            "interface I { m?(x: number): void }",
            "m",
            "m?(x: number): void",
        ),
        ("struct S { m?(): void }", "m", "m?(): void"),
        // A literal member name keeps its written form as the outline name
        // (`'m'`, exactly like a non-optional literal method name).
        (
            "class A { 'm'?(x: number): void }",
            "'m'",
            "'m'?(x: number): void",
        ),
    ] {
        assert_clean(source);
        assert_members(source, &[(ItemKind::Function, Some(name), member_text)]);
        assert_eq!(name_text(source, 0), name);
        // The declared body is absent: the member is a signature.
        let output = parse(source);
        let member = &output.module.items[0].members[0];
        assert!(
            member.signature.is_some(),
            "{source}: a callable member carries a signature"
        );
        assert!(
            member.body_range.is_none(),
            "{source}: `{member_text}` declares no body"
        );
    }

    // The optional marker is a callable's, not a property's: `m?: T` keeps its
    // field shape (and never reaches the method production).
    assert_members(
        "class A { m?: number }",
        &[(ItemKind::Field, Some("m"), "m?: number")],
    );
    assert_clean("class A { m?: (x: number) => void }");

    // A newline between the name and the head is still one member.
    assert_clean("class A { m?\n(x: number): void }");
    assert_members(
        "class A { m?\n(x: number): void }",
        &[(ItemKind::Function, Some("m"), "m?\n(x: number): void")],
    );

    // Recovery boundary: the members *around* an optional callable are not
    // swallowed, and the class body is still closed by its own brace (no
    // TS 1128, which is what the pre-fix cascade produced).
    assert_clean("class A { m?(x: number): void; n(): void }");
    assert_members(
        "class A { m?(x: number): void; n(): void }",
        &[
            (ItemKind::Function, Some("m"), "m?(x: number): void;"),
            (ItemKind::Function, Some("n"), "n(): void"),
        ],
    );
    assert_clean("class A { first: number; m?(): void; last: string }");
    assert_members(
        "class A { first: number; m?(): void; last: string }",
        &[
            (ItemKind::Field, Some("first"), "first: number;"),
            (ItemKind::Function, Some("m"), "m?(): void;"),
            (ItemKind::Field, Some("last"), "last: string"),
        ],
    );

    // An overload group of optional signatures keeps both declarations and
    // binds both names.
    assert_clean("interface I { m?(x: number): void; m?(x: string): void }");
    assert_eq!(
        members("interface I { m?(x: number): void; m?(x: string): void }").len(),
        2
    );
    assert_eq!(
        binder_child_names("interface I { m?(x: number): void; m?(x: string): void }"),
        ["m", "m"]
    );

    // The exact `DrawModifier` shape from the real SDK's `common.d.ts`: three
    // optional callbacks, then two plain bodyless methods and one more — the
    // whole body parses clean and every member keeps its own range.
    let source = "declare class DrawModifier {\n\
                  drawBehind?(drawContext: DrawContext): void;\n\
                  drawContent?(drawContext: DrawContext): void;\n\
                  drawFront?(drawContext: DrawContext): void;\n\
                  drawForeground(drawContext: DrawContext): void;\n\
                  drawOverlay(drawContext: DrawContext): void;\n\
                  invalidate(): void;\n\
                  }";
    assert_clean(source);
    assert_eq!(
        members(source)
            .iter()
            .map(|(_, name, _)| name.clone())
            .collect::<Vec<_>>(),
        [
            Some("drawBehind".to_string()),
            Some("drawContent".to_string()),
            Some("drawFront".to_string()),
            Some("drawForeground".to_string()),
            Some("drawOverlay".to_string()),
            Some("invalidate".to_string()),
        ]
    );
}
