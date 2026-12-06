//! Focused regression tests for the `.`-qualifier / `<…>`-type-argument
//! postfix restriction ("type postfix entity").
//!
//! `parse_type_atom` applies the `.`-qualifier and the `<…>` type-argument
//! steps only to a completed atom that is an entity name. The reference reads
//! them only where it parses an entity name (`parseTypeReference` /
//! `parseImportType`, both inside `parseNonArrayType`), and its
//! `parsePostfixType` continues a type with `[` / `[K]` alone. Applying the two
//! steps to every atom would silently accept `let x: { v: number }.foo;` as a
//! `QualifiedType` and `let x: (A)<T>;` as a `GenericType`, which the reference
//! rejects; the `[]` / `[K]` suffix, by contrast, stays shared by every atom.
//!
//! Every expectation below is the reference's own diagnostic: its code, range
//! and wording where this stage agrees, and its code and range with this
//! stage's wording wherever the enclosing production chooses a different
//! separator. Where this stage still differs, the difference is pinned with the
//! reference's own output in
//! [`residual_divergences_are_pinned_with_reference_evidence`].

use arkts_lsp::analysis::diagnostics::DiagnosticCode;
use arkts_lsp::syntax::{GreenElement, GreenNode, ParseConfig, SyntaxKind, parse_with_config};
use arkts_lsp_test_support::parsing::count_kind;
use arkts_lsp_test_support::parsing::errors_of;
use arkts_lsp_test_support::parsing::node_texts;
use arkts_lsp_test_support::parsing::parse_default as parse_arkts;
use arkts_lsp_test_support::parsing::syntax_errors;

// --- helpers -------------------------------------------------------------

// divergence: same signature as arkts_lsp_test_support::parsing::fingerprint, but the body means something the shared one must not.
/// Kind-and-text dump of the whole CST; two parses must produce
/// byte-identical strings.
fn fingerprint(root: &GreenNode) -> String {
    fn walk(node: &GreenNode, out: &mut String) {
        out.push_str(&format!("{:?}\u{1}", node.kind()));
        for child in node.children() {
            match child {
                GreenElement::Node(child) => walk(&child, out),
                GreenElement::Token(token) => {
                    out.push_str(&format!("{:?}\u{1}{:?}\u{2}", token.kind(), token.text()));
                }
            }
        }
    }
    let mut out = String::new();
    walk(root, &mut out);
    out
}

/// One expected parser report as `(kind, start, end)`, so a table of them
/// stays readable.
type ExpectedReport = (&'static str, u32, u32);

/// TS 1005 "',' expected." — the diagnostic the reference emits on a `.` the
/// type grammar refuses in the variable-declaration and parameter-list
/// positions, and the code it emits there in every other position too.
fn comma_expected(start: u32, end: u32) -> String {
    format!("LexCommaExpected {start}..{end} ',' expected.")
}

/// TS 1109 "Expression expected." — the reference's second report when the
/// refused `<…>` run is re-read as an angle-bracket type assertion.
fn expression_expected(start: u32, end: u32) -> String {
    format!("ExpressionExpected {start}..{end} Expression expected.")
}

/// Lossless CST with no fabricated qualifier or type-argument wrapper: a
/// refused `.`/`<` must not leave a `QualifiedType` or `GenericType` behind.
fn assert_no_wrapper(source: &str) {
    let parsed = parse_arkts(source);
    assert_eq!(parsed.green.text(), source, "{source}: lossless");
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::QualifiedType),
        Vec::<String>::new(),
        "{source}: no `.` qualifier on a non-entity atom"
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::GenericType),
        Vec::<String>::new(),
        "{source}: no `<…>` arguments on a non-entity atom"
    );
}

// --- the entity-name steps ----------------------------------------------

/// The `.`-chain and the `<…>` group stay on an entity name: an identifier, a
/// qualified chain, or an `import(…)` type (whose qualifier and arguments are
/// its own grammar). Every listed source is silent.
#[test]
fn entity_name_atoms_keep_both_entity_postfix_steps() {
    let silent = [
        "let x: A.foo;",
        "let x: A<T>;",
        "let x: A.foo<T>;",
        "let x: A.B.C;",
        "let x: A.B.C<T>;",
        "let x: A.foo<T>[];",
        "let x: A<T>[];",
        "let x: A<T>[K];",
        "let x: A[K][L];",
        "let x: A.B[];",
        "let x: A & B.foo;",
        "let x: keyof A.foo;",
        "let x: typeof a.foo<T>;",
        "type X = new () => A.foo;",
        "let x: import(\"./a\").Foo;",
        "let x: import(\"./a\").Foo<T>;",
        "let x: import(\"./a\")<T>;",
        "let x: import(\"./a\").Foo.Bar<T>;",
        "let x: import(\"./a\").Foo.foo;",
        "let x: import(\"./a\").Foo[];",
        "let x: import(\"./a\")[];",
        "let x: import(\"./a\")[K];",
        "let x: import(\"./a\").Foo[K];",
        "let x: import(\"./a\").Foo<T>[];",
        "let x: Function.foo;",
        "let x: Function<T>;",
        "let x: function;",
        "let x: function[];",
        "enum E { A = 1 } let x: E.foo;",
        "namespace N { export type T = number } let x: N.T;",
        "f<A.foo<T>>();",
        "let y = (z as A).foo;",
        "let y = (z as A)<T>;",
        "let y = z as A.foo;",
        "let y = z as A<T>;",
    ];
    for source in silent {
        assert_eq!(errors_of(source), Vec::<String>::new(), "{source}");
    }

    // The qualifier stays a `QualifiedType` node here (the reference spells it
    // `QualifiedName` inside the type reference — a pre-existing node-kind
    // divergence, not a diagnostic one), and the arguments a `GenericType`.
    // The chain is left-nested, so the outer node is listed first.
    assert_eq!(
        node_texts(
            &parse_arkts("let x: A.B.C;").green,
            SyntaxKind::QualifiedType
        ),
        vec!["A.B.C".to_string(), "A.B".to_string()],
    );
    assert_eq!(
        node_texts(
            &parse_arkts("let x: A.foo<T>;").green,
            SyntaxKind::GenericType
        ),
        vec!["A.foo<T>".to_string()],
    );
    assert_eq!(
        node_texts(
            &parse_arkts("let x: A.foo<T>[];").green,
            SyntaxKind::ArrayType
        ),
        vec!["A.foo<T>[]".to_string()],
    );
    // The import type's own arguments are still parsed (as this stage's
    // `GenericType` wrapper; the reference keeps them on the `ImportType` —
    // a pre-existing node-kind divergence).
    assert_eq!(
        node_texts(
            &parse_arkts("let x: import(\"./a\").Foo<T>;").green,
            SyntaxKind::GenericType
        ),
        vec!["import(\"./a\").Foo<T>".to_string()],
    );
    assert_eq!(
        node_texts(
            &parse_arkts("let x: import(\"./a\")<T>;").green,
            SyntaxKind::GenericType
        ),
        vec!["import(\"./a\")<T>".to_string()],
    );

    // A legal instantiation survives in front of a refused `.`: only the `.`
    // is reported, and `A<T>` stays a `GenericType`.
    assert_eq!(errors_of("let x: A<T>.foo;"), vec![comma_expected(11, 12)]);
    assert_eq!(
        node_texts(
            &parse_arkts("let x: A<T>.foo;").green,
            SyntaxKind::GenericType
        ),
        vec!["A<T>".to_string()],
    );
    assert_eq!(errors_of("let x: A[K].foo;"), vec![comma_expected(11, 12)]);
    assert_eq!(errors_of("let x: A[].foo;"), vec![comma_expected(10, 11)]);
}

/// The `[]` / `[K]` suffix is *not* an entity-name step and stays shared by
/// every atom — the array-suffix property the restriction must not break.
/// Every listed source is silent and reconstructs byte-for-byte.
#[test]
fn the_array_and_index_suffix_stays_shared_by_every_atom() {
    let silent = [
        "let x: { v: number }[];",
        "let x: { v: number }[number];",
        "let x: { v: number }[][];",
        "let x: { v: number } [];",
        "let x: { [K in keyof T]: T[K] }[];",
        "let x: { [K in keyof T]: T[K] }[number];",
        "let x: [number][];",
        "let x: [number][number];",
        "let x: [string, number][];",
        "let x: `a${string}`[];",
        "let x: import(\"./a\")[];",
        "let x: import(\"./a\").Foo[];",
        "let x: A.foo<T>[];",
        "let x: (number)[];",
        "let x: \"a\"[];",
        "let x: this[];",
        "let x: void[];",
        "let x: null[];",
        "let x: true[];",
        "let x: string[];",
        "let x: string[K];",
        "let x: A[K][];",
        "let x: A[K][L];",
        "type C<T> = T extends { v: number }[] ? 1 : 0;",
        "type C2<T> = T extends { v: number }[number] ? 1 : 0;",
        "type M = { [K in keyof T]: T[K] }[];",
        "function f(n: number, o: { v: number }[]): void {}\nf(1, []);",
    ];
    for source in silent {
        let parsed = parse_arkts(source);
        assert_eq!(syntax_errors(&parsed), Vec::<String>::new(), "{source}");
        assert_eq!(parsed.green.text(), source, "{source}: lossless");
    }

    // The suffix wraps the atom instead of being left to the enclosing
    // production (the phantom-parameter defect the array-suffix fix removed).
    let cases: &[(&str, SyntaxKind, &[&str])] = &[
        (
            "let x: { v: number }[];",
            SyntaxKind::ArrayType,
            &["{ v: number }[]"],
        ),
        (
            "let x: { v: number }[number];",
            SyntaxKind::IndexedAccessType,
            &["{ v: number }[number]"],
        ),
        (
            "type M = { [K in keyof T]: T[K] }[];",
            SyntaxKind::ArrayType,
            &["{ [K in keyof T]: T[K] }[]"],
        ),
        ("let x: [number][];", SyntaxKind::ArrayType, &["[number][]"]),
        (
            "let x: `a${string}`[];",
            SyntaxKind::ArrayType,
            &["`a${string}`[]"],
        ),
        (
            "let x: import(\"./a\").Foo[];",
            SyntaxKind::ArrayType,
            &["import(\"./a\").Foo[]"],
        ),
    ];
    for (source, kind, expected) in cases {
        let parsed = parse_arkts(source);
        assert_eq!(
            node_texts(&parsed.green, *kind)
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            *expected,
            "{source}"
        );
    }

    // Four postfix steps on one literal still behead the phantom parameter:
    // exactly one required parameter, so a one-argument call is legal.
    let parsed = parse_arkts("function f(o: { v: number }[][]): void {}");
    assert_eq!(syntax_errors(&parsed), Vec::<String>::new());
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ArrayType),
        vec![
            "{ v: number }[][]".to_string(),
            "{ v: number }[]".to_string()
        ],
    );
}

// --- the refused steps ---------------------------------------------------

/// A `.` after a non-entity atom is never legal in the reference, which reports
/// TS 1005 at the `.` in every position. This stage reports the same code at
/// the same range in the variable-declaration position (the token stays with
/// the enclosing production, whose own report on the same start is
/// deduplicated), so the headline shapes are field-for-field identical:
///
/// | source                              | reference            | this stage           |
/// |-------------------------------------|----------------------|----------------------|
/// | `let x: { v: number }.foo;`         | 1005 [20,21) `,`     | 1005 20..21 `,`      |
/// | `let x: [number].foo;`              | 1005 [15,16) `,`     | 1005 15..16 `,`      |
/// | ``let x: `a${string}`.foo;``        | 1005 [19,20) `,`     | 1005 19..20 `,`      |
/// | `let x: { v: number }[number].foo;` | 1005 [28,29) `,`     | 1005 28..29 `,`      |
/// | `let x: { [K in keyof T]: T[K] }.foo;` | 1005 [31,32) `,`  | 1005 31..32 `,`      |
#[test]
fn a_refused_dot_reports_the_reference_diagnostic_at_the_token() {
    let cases: &[(&str, u32, u32)] = &[
        ("let x: { v: number }.foo;", 20, 21),
        ("let x: { [K in keyof T]: T[K] }.foo;", 31, 32),
        ("let x: { v: number }[number].foo;", 28, 29),
        ("let x: { [K in keyof T]: T[K] }[number].foo;", 39, 40),
        ("let x: [number].foo;", 15, 16),
        ("let x: [a: number].foo;", 18, 19),
        ("let x: `a${string}`.foo;", 19, 20),
        ("let x: (number).foo;", 15, 16),
        ("let x: (A).foo;", 10, 11),
        ("let x: (A | B).foo;", 14, 15),
        ("let x: (A & B).foo;", 14, 15),
        ("let x: (keyof A).foo;", 16, 17),
        ("let x: keyof {v:number}.foo;", 23, 24),
        ("let x: A[].foo;", 10, 11),
        ("let x: A<T>.foo;", 11, 12),
        ("let x: A[K].foo;", 11, 12),
        ("let x: string[].foo;", 15, 16),
        ("let x: \"a\".foo;", 10, 11),
        ("let x: this.foo;", 11, 12),
        ("let x: function.foo;", 15, 16),
    ];
    for (source, start, end) in cases {
        assert_eq!(
            errors_of(source),
            vec![comma_expected(*start, *end)],
            "{source}"
        );
    }
    // The published code is the reference's own TS 1005.
    assert_eq!(DiagnosticCode::LexCommaExpected.number(), 1005);

    // `function` is a keyword type here — `let x: function;` and
    // `let x: function[];` are silent in the reference, `let x: function.foo;`
    // and `let x: function<T>;` are not — while `Function` is the ordinary
    // interface (`Function.foo` and `Function<T>` are both silent).
    for source in ["let x: function;", "let x: function[];"] {
        assert_eq!(errors_of(source), Vec::<String>::new(), "{source}");
    }
    for source in ["let x: Function.foo;", "let x: Function<T>;"] {
        assert_eq!(errors_of(source), Vec::<String>::new(), "{source}");
    }

    // The refused token is left to the enclosing production: the type node
    // ends at the atom, so no `QualifiedType` swallows the junk and the
    // statement still reconstructs byte-for-byte.
    for source in [
        "let x: { v: number }.foo;",
        "let x: [number].foo;",
        "let x: `a${string}`.foo;",
        "let x: (A).foo;",
    ] {
        assert_no_wrapper(source);
    }
}

/// A `<` after a non-entity atom is refused too, but the type parser does not
/// report it (see [`a_refused_angle_after_an_as_type_is_the_expressions_comparison`]);
/// the enclosing production owns the report, and in the variable-declaration
/// and parameter-list positions it reproduces the reference's own diagnostics.
/// `let x: { v: number }<T>;` therefore leads with the reference's first
/// diagnostic — TS 1005 [20,21) "',' expected." — while its recovery re-reads
/// the `<T>` run as an angle-bracket type assertion whose operand is missing,
/// giving TS 1109 at [23,24).
#[test]
fn a_refused_angle_keeps_the_reference_first_diagnostic() {
    // The reference's pair, code and range, in the plain declarator positions.
    let pairs: &[(&str, u32, u32)] = &[
        ("let x: { v: number }<T>;", 20, 23),
        ("let x: [number]<T>;", 15, 18),
        ("let x: (A)<T>;", 10, 13),
        ("let x: A[]<T>;", 10, 13),
    ];
    for (source, comma_start, expression_start) in pairs {
        assert_eq!(
            errors_of(source),
            vec![
                comma_expected(*comma_start, *comma_start + 1),
                expression_expected(*expression_start, *expression_start + 1),
            ],
            "{source}"
        );
    }
    // The array suffix makes the re-parsed run a valid assertion over `[]`, so
    // the reference reports the missing separator alone.
    assert_eq!(
        errors_of("let x: { v: number }<T>[];"),
        vec![comma_expected(20, 21)],
        "reference: 1005[20,21) only"
    );

    // The class-member position reproduces all three of the reference's
    // reports (the first with the member production's wording).
    assert_eq!(
        errors_of("class C { p: { v: number }<T>; }"),
        vec![
            "LexTokenExpected 26..27 ';' expected.".to_string(),
            expression_expected(29, 30),
            "DeclarationExpected 31..32 Declaration or statement expected.".to_string(),
        ],
        "reference: 1005[26,27) ';' + 1109[29,30) + 1128[31,32)"
    );

    let cases: &[(&str, &[ExpectedReport])] = &[
        (
            "function f(o: { v: number }.foo) {}",
            &[("LexCommaExpected", 27, 28)],
        ),
        (
            "function f(o: { v: number }<T>) {}",
            &[("LexCommaExpected", 27, 28), ("LexCommaExpected", 29, 30)],
        ),
        (
            "for (let x: [number].foo of []) {}",
            &[("LexCommaExpected", 20, 21)],
        ),
        (
            "let y = z as { v: number }.foo;",
            &[("LexCommaExpected", 26, 27)],
        ),
        (
            "let y = <{ v: number }.foo>1;",
            &[("LexCommaExpected", 22, 23)],
        ),
    ];
    for (source, expected) in cases {
        let expected: Vec<String> = expected
            .iter()
            .map(|(kind, start, end)| format!("{kind} {start}..{end} ',' expected."))
            .collect();
        assert_eq!(errors_of(source), expected, "{source}");
    }

    // The parameter-list positions — with and without a return type — keep the
    // reference's first two reports.
    for source in [
        "function f(o: { v: number }<T>) {}",
        "function f(o: { v: number }<T>): void {}",
    ] {
        assert_eq!(
            errors_of(source),
            vec![comma_expected(27, 28), comma_expected(29, 30)],
            "{source}"
        );
    }

    // The headline variable-declaration cell carries the reference's own
    // reading in the message.
    assert_eq!(
        errors_of("let x: { v: number }<T>;"),
        vec![comma_expected(20, 21), expression_expected(23, 24)],
        "reference: 1005[20,21) ',' + 1109[23,24) 'Expression expected.'"
    );

    // No `GenericType` node may wrap a non-entity atom either.
    for source in [
        "let x: { v: number }<T>;",
        "let x: [number]<T>;",
        "let x: (A)<T>;",
        "let x: A[]<T>;",
        "let x: { v: number }<T>[];",
    ] {
        assert_no_wrapper(source);
    }
}

// --- the `as` exception --------------------------------------------------

/// After an `as`/`satisfies` type the `<` is the *expression's* comparison
/// operator, and the reference is silent — so the type parser must leave it
/// both unconsumed and unreported. All cells below are parse-clean in the
/// reference; the same shapes with an entity name are typed (`let y = z as A <
/// T > 1;` is a `TypeReference` `A<T>` followed by the junk `1`, and the
/// reference does report TS 1005 [21,22) "',' expected." there).
#[test]
fn a_refused_angle_after_an_as_type_is_the_expressions_comparison() {
    for source in [
        "let y = z as { v: number } < T > 1;",
        "let y = z as [number] < T > 1;",
        "let y = z as A[] < T > 1;",
        "let y = z as (A) < T > 1;",
        "let y = z as 1 < T > 1;",
        "let y = z as `a${string}` < T > 1;",
        "let y = z as { [K in keyof T]: T[K] } < T > 1;",
        "let y = z as (A | B) < T > 1;",
        "let y = z as (A & B) < T > 1;",
        "let y = z as const;",
        "let y = z < T > 1;",
        "let x = 1 < T > 2;",
    ] {
        assert_eq!(errors_of(source), Vec::<String>::new(), "{source}");
    }

    // The entity-name control: the reference reads `<T>` as the type's
    // arguments and reports only the trailing `1`, at one range.
    assert_eq!(
        errors_of("let y = z as A < T > 1;"),
        vec![comma_expected(21, 22)],
        "reference: 1005[21,22) only"
    );
    assert_eq!(
        node_texts(
            &parse_arkts("let y = z as A < T > 1;").green,
            SyntaxKind::GenericType
        ),
        vec!["A < T >".to_string()],
    );

    // A refused `.` after an `as` type *is* reported by both.
    assert_eq!(
        errors_of("let y = z as { v: number }.foo;"),
        vec![comma_expected(26, 27)]
    );
}

/// The `.` refusal is reported in every type position, with the reference's
/// code and range. The wording differs where the reference's enclosing
/// production expects another separator ("';' expected." in an alias and in a
/// class/interface member, "'>' expected." in a type-argument list, TS 1144
/// "'{' or ';' expected." in a return type); those cells are pinned in
/// [`residual_divergences_are_pinned_with_reference_evidence`].
#[test]
fn the_dot_refusal_is_reported_in_every_type_position() {
    let cases: &[(&str, u32, u32)] = &[
        ("type X = { v: number }.foo;", 22, 23),
        ("type X = [number].foo;", 17, 18),
        ("function f(o: { v: number }.foo) {}", 27, 28),
        ("function f(o: { v: number }.foo): void {}", 27, 28),
        ("declare function f(o: { v: number }.foo): void;", 35, 36),
        ("let x: [{ v: number }.foo];", 21, 22),
        ("interface I { [k: string]: {v:number}.foo; }", 37, 38),
        ("for (let x: [number].foo of []) {}", 20, 21),
        ("for (let x: {v:number}.foo of []) {}", 22, 23),
        ("let y = z as { v: number }.foo;", 26, 27),
        ("let y = <{ v: number }.foo>1;", 22, 23),
        ("class C { p: { v: number }.foo; }", 26, 27),
        ("interface I { p: { v: number }.foo; }", 30, 31),
    ];
    for (source, start, end) in cases {
        assert_eq!(
            errors_of(source),
            vec![comma_expected(*start, *end)],
            "{source}"
        );
    }

    // The type-argument cell: the refusal carries the reference's code on the
    // `.` (`'>' expected.` there), and the junk run that follows re-enters the
    // declarator list, so the reference's second report — TS 1005 `','` on the
    // `>` — is reproduced too.
    assert_eq!(
        errors_of("let x: Array<{ v: number }.foo>;"),
        vec![comma_expected(26, 27), comma_expected(30, 31)],
        "reference: 1005[26,27) '>' expected. + 1005[30,31) ',' expected."
    );

    // The return-type cell: the reference reports TS 1144 "'{' or ';'
    // expected." on the `.` and TS 1005 "';' expected." on the `{` the body
    // should have opened at; this stage reports the same two ranges (its first
    // report is the type-level `',' expected.` rather than 1144 — the 1144
    // entry belongs to the body-open site, the `.` refusal is a different
    // production's report — and the second is `';' expected.` already).
    assert_eq!(
        errors_of("function f(): { v: number }.foo {}"),
        vec![
            comma_expected(27, 28),
            "LexTokenExpected 32..33 ';' expected.".to_string(),
        ],
        "reference: 1144[27,28) + 1005[32,33)"
    );

    // The `|` cell: two refusals, exactly as the reference reports them.
    assert_eq!(
        errors_of("let x: { v: number }.foo | number;"),
        vec![comma_expected(20, 21), comma_expected(25, 26)],
        "reference: 1005[20,21) + 1005[25,26)"
    );
}

// --- keyword types -------------------------------------------------------

/// This lexer gives keyword types the same token kind as identifiers, but the
/// reference's `parseNonArrayType` reads a keyword type only while no `.`
/// follows (`parseKeywordAndNoDot()` then `|| parseTypeReference()`). A `.`
/// therefore demotes the atom to an entity name — and only then may type
/// arguments follow. `void`, `null`, `true`, `false` and `function` have no
/// such fallback and refuse both steps.
#[test]
fn keyword_types_follow_the_reference_dot_fallback() {
    // `.` demotes the keyword to an entity name (reference silent), with or
    // without type arguments.
    for keyword in [
        "any",
        "unknown",
        "never",
        "undefined",
        "string",
        "number",
        "bigint",
        "boolean",
        "symbol",
        "object",
    ] {
        for source in [
            format!("let x: {keyword}.foo;"),
            format!("let x: {keyword}.foo<T>;"),
        ] {
            assert_eq!(errors_of(&source), Vec::<String>::new(), "{source}");
        }
    }
    assert_eq!(
        errors_of("let x: string.foo | number;"),
        Vec::<String>::new()
    );
    assert_eq!(
        node_texts(
            &parse_arkts("let x: string.foo<T>;").green,
            SyntaxKind::GenericType
        ),
        vec!["string.foo<T>".to_string()],
    );

    // Without a `.` the keyword type takes no arguments: the reference reports
    // TS 1005 at the `<` and TS 1109 on the token the missing operand should
    // have been (its `;` in a declaration).
    let cases: &[(&str, u32)] = &[
        ("let x: string<T>;", 13),
        ("let x: number<T>;", 13),
        ("let x: any<T>;", 10),
        ("let x: object<T>;", 13),
        ("let x: undefined<T>;", 16),
        ("let x: void<T>;", 11),
        ("let x: null<T>;", 11),
        ("let x: true<T>;", 11),
        ("let x: false<T>;", 12),
        ("let x: this<T>;", 11),
        ("let x: function<T>;", 15),
        ("let x: unique symbol<T>;", 20),
    ];
    for (source, start) in cases {
        assert_eq!(
            errors_of(source),
            vec![
                comma_expected(*start, *start + 1),
                expression_expected(*start + 3, *start + 4),
            ],
            "{source}"
        );
    }

    // No-fallback atoms refuse the `.` as well.
    let cases: &[(&str, u32, u32)] = &[
        ("let x: void.foo;", 11, 12),
        ("let x: null.foo;", 11, 12),
        ("let x: true.foo;", 11, 12),
        ("let x: false.foo;", 12, 13),
        ("let x: this.foo;", 11, 12),
    ];
    for (source, start, end) in cases {
        assert_eq!(
            errors_of(source),
            vec![comma_expected(*start, *end)],
            "{source}"
        );
    }
    // `this` is refused in the method-return position too, and the member
    // production's own recovery follows.
    assert_eq!(
        errors_of("class C { m(): this.foo {} }"),
        vec![
            comma_expected(19, 20),
            "LexTokenExpected 24..25 ';' expected.".to_string(),
            "DeclarationExpected 27..28 Declaration or statement expected.".to_string(),
        ],
    );

    // `intrinsic` is an ordinary type reference in a project file: both steps
    // stay (reference silent).
    for source in ["let x: intrinsic.foo;", "let x: intrinsic<T>;"] {
        assert_eq!(errors_of(source), Vec::<String>::new(), "{source}");
    }
}

// --- preserved postfixes around the operators ----------------------------

/// The atoms that the reference parses *above* its postfix loop keep their
/// early return, so a suffix binds to their operand and never to the operator
/// (`keyof T.foo` is a `TypeOperator` over the type reference `T.foo`, and the
/// reference is silent). These cells were silent before the restriction and
/// must stay silent after it.
#[test]
fn operator_and_constructor_atoms_keep_the_reference_silence() {
    for source in [
        "let x: keyof T.foo;",
        "let x: keyof T<T>;",
        "let x: keyof T[];",
        "let x: keyof T[][];",
        "let x: typeof v.foo;",
        "let x: typeof v<T>;",
        "let x: typeof v[];",
        "let x: new () => T.foo;",
        "let x: new () => T<T>;",
        "let x: new () => number[];",
        "let ca: (new () => number)[] = [];",
        "let x: () => T.foo;",
        "let x: A | B.foo;",
        "let x: A | B<T>;",
        "let x: T extends U ? X : Y.foo;",
        "let x: T extends U ? X : Y<T>;",
    ] {
        assert_eq!(errors_of(source), Vec::<String>::new(), "{source}");
    }

    // `infer V[]` is the reverse case: this arm keeps its early return on
    // purpose (the reference parses `infer` above its postfix loop), and the
    // reference does report TS 1005 [14,15) "',' expected." on the `[` —
    // field-for-field identical here.
    assert_eq!(
        errors_of("let x: infer V[];"),
        vec![comma_expected(14, 15)],
        "reference: 1005[14,15) ',' expected."
    );

    // A refused suffix inside an expression's type-argument attempt is rolled
    // back with the attempt, so the fallback reading is the reference's:
    // `f<{ v: number }.foo>()` is a comparison chain whose `()` has no operand
    // (TS 1109 at [29,30), field-for-field identical here).
    assert_eq!(
        errors_of("let y = f<{ v: number }.foo>();"),
        vec![expression_expected(29, 30)],
    );
    assert_eq!(
        errors_of("let y = new A<{ v: number }.foo>();"),
        vec![expression_expected(33, 34)],
    );
}

// --- recovery ------------------------------------------------------------

/// The restriction only changes which tokens the type grammar takes; every
/// source must stay lossless and deterministic, a refused suffix must not
/// fabricate a type node, and the damaged shapes must report exactly what the
/// reference reports.
#[test]
fn refusal_recovery_is_lossless_and_deterministic() {
    // Damaged inputs: exact reports, losslessness and determinism.
    let corpus: &[(&str, &[&str])] = &[
        (
            "let x: { v: number }.foo;",
            &["LexCommaExpected 20..21 ',' expected."],
        ),
        (
            "let x: { v: number }<T>;",
            &[
                "LexCommaExpected 20..21 ',' expected.",
                "ExpressionExpected 23..24 Expression expected.",
            ],
        ),
        (
            "let x: { a: { b: { c: number }.foo } };",
            &[
                "LexCommaExpected 30..31 ',' expected.",
                "UnexpectedToken 35..36 expected ':' in property signature",
            ],
        ),
        (
            "type M = { [K in keyof T]: T[K].foo };",
            &[
                "MissingBrace 9..31 expected '}' after mapped type",
                "LexCommaExpected 31..32 ',' expected.",
                "DeclarationExpected 36..37 Declaration or statement expected.",
            ],
        ),
        (
            "let x: { v: number }.foo",
            &["LexCommaExpected 20..21 ',' expected."],
        ),
        (
            "let x: { v: number }.",
            &["LexCommaExpected 20..21 ',' expected."],
        ),
        (
            "let x: { v: number }. | number;",
            &[
                "LexCommaExpected 20..21 ',' expected.",
                "VariableDeclarationExpected 22..23 Variable declaration expected.",
            ],
        ),
        (
            "let x: [number].",
            &["LexCommaExpected 15..16 ',' expected."],
        ),
        (
            "let x: A..B;",
            &["UnexpectedToken 9..10 expected type name"],
        ),
        // Pre-existing: the reference is *silent* on `A.<T>` and reports TS
        // 1003 "Identifier expected." at the same range on `A.`; this stage
        // reports its own wording here.
        (
            "let x: A.<T>;",
            &["UnexpectedToken 9..10 expected type name"],
        ),
        ("let x: A.;", &["UnexpectedToken 9..10 expected type name"]),
        ("let x: A.foo<>;", &[]),
        ("let x: A.foo<T>;", &[]),
        (
            "let x: { v: number }[;",
            &["UnexpectedToken 21..22 expected ']'"],
        ),
        ("let x: { v: number }[1];", &[]),
    ];
    for (source, expected) in corpus {
        let parsed = parse_arkts(source);
        assert_eq!(parsed.green.text(), *source, "{source}: lossless");
        assert_eq!(syntax_errors(&parsed), *expected, "{source}");
        let again = parse_arkts(source);
        assert_eq!(
            fingerprint(&parsed.green),
            fingerprint(&again.green),
            "{source}: deterministic CST"
        );
        assert_eq!(syntax_errors(&parsed), syntax_errors(&again), "{source}");
    }

    // The broader refusal shapes: lossless and deterministic even where the
    // exact report is asserted by the focused tests above.
    let more = [
        "let x: { v: number }[number].foo;",
        "let x: [number]<T>;",
        "let x: `a${string}`.foo;",
        "let x: `a${string}`<T>;",
        "let x: (A)<T>;",
        "let x: A[]<T>;",
        "let x: string<T>;",
        "let x: void.foo;",
        "type X = { v: number }.foo;",
        "type X = { v: number }<T>;",
        "function f(o: { v: number }<T>) {}",
        "let x: Array<{ v: number }.foo>;",
        "let x: [{ v: number }<T>];",
        "for (let x: [number]<T> of []) {}",
        "let y = z as { v: number } < T > 1;",
        "let y = <{ v: number }.foo>1;",
    ];
    for source in more {
        let parsed = parse_arkts(source);
        assert_eq!(parsed.green.text(), source, "{source}: lossless");
        let again = parse_arkts(source);
        assert_eq!(
            fingerprint(&parsed.green),
            fingerprint(&again.green),
            "{source}: deterministic CST"
        );
        assert_eq!(syntax_errors(&parsed), syntax_errors(&again), "{source}");
    }

    // A refused suffix never wraps the atom, even in the recovery tree.
    for source in [
        "let x: { v: number }.foo;",
        "let x: [number].foo;",
        "let x: `a${string}`.foo;",
        "let x: { v: number }<T>;",
        "type X = { v: number }.foo;",
    ] {
        assert_no_wrapper(source);
    }

    // An entity-name chain still has exactly the wrappers it should.
    let entity = parse_arkts("let x: A.B.C<T>[];");
    assert_eq!(syntax_errors(&entity), Vec::<String>::new());
    assert_eq!(count_kind(&entity.green, SyntaxKind::QualifiedType), 2);
    assert_eq!(count_kind(&entity.green, SyntaxKind::GenericType), 1);
    assert_eq!(count_kind(&entity.green, SyntaxKind::ArrayType), 1);
}

/// The CST keeps exactly one node per legal step; a refused `.`/`<` never
/// produces a `QualifiedType`, `GenericType` or phantom array wrapper.
#[test]
fn the_cst_only_wraps_the_legal_steps() {
    let cases: &[(&str, SyntaxKind, usize)] = &[
        ("let x: { v: number }.foo;", SyntaxKind::QualifiedType, 0),
        ("let x: { v: number }.foo;", SyntaxKind::GenericType, 0),
        ("let x: [number].foo;", SyntaxKind::QualifiedType, 0),
        ("let x: (A)<T>;", SyntaxKind::GenericType, 0),
        ("let x: `a${string}`<T>;", SyntaxKind::GenericType, 0),
        ("let x: string<T>;", SyntaxKind::GenericType, 0),
        ("let x: void.foo;", SyntaxKind::QualifiedType, 0),
        // The chain is left-nested: one `QualifiedType` per `.`.
        ("let x: A.B.C<T>;", SyntaxKind::QualifiedType, 2),
        ("let x: A.B.C<T>;", SyntaxKind::GenericType, 1),
        ("let x: import(\"./a\").Foo<T>;", SyntaxKind::GenericType, 1),
    ];
    for (source, kind, expected) in cases {
        assert_eq!(
            count_kind(&parse_arkts(source).green, *kind),
            *expected,
            "{source}: {kind:?}"
        );
    }

    // A refused `.` leaves the atom as the whole annotation (the second
    // `TypeAnnotation` is the literal member's own `: number`).
    let parsed = parse_arkts("let x: { v: number }.foo;");
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::TypeAnnotation),
        vec![": { v: number }".to_string(), ": number".to_string()],
    );
    let parsed = parse_arkts("let x: [number]<T>;");
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::TypeAnnotation),
        vec![": [number]".to_string()],
    );
}

// --- residual divergences ------------------------------------------------

/// Every divergence this restriction leaves behind, pinned with the
/// reference's own output so a later fix knows exactly what to aim at. None of
/// them is a silent acceptance of a `.`/`<` the reference rejects: each cell
/// either reports the reference's code at the reference's range with this
/// stage's wording, or reports the reference's first diagnostic and a
/// different recovery continuation.
#[test]
fn residual_divergences_are_pinned_with_reference_evidence() {
    // (1) Wording only: the reference's enclosing production expects another
    // separator, so it says "';' expected." (alias, class member, interface
    // member), "'>' expected." (type argument) or "'{' or ';' expected."
    // (TS 1144, return type) where this stage reports the type-level
    // "',' expected.". Code and range match in every one of these cells.
    // The two cells whose recovery carries a *second* report are asserted in
    // [`the_dot_refusal_is_reported_in_every_type_position`].
    let wording: &[(&str, &str)] = &[
        ("type X = { v: number }.foo;", "1005[22,23) ';' expected."),
        (
            "class C { p: { v: number }.foo; }",
            "1005[26,27) ';' expected.",
        ),
        (
            "interface I { p: { v: number }.foo; }",
            "1005[30,31) ';' expected.",
        ),
        ("let y = <{ v: number }.foo>1;", "1005[22,23) '>' expected."),
    ];
    for (source, reference) in wording {
        let errors = errors_of(source);
        assert_eq!(
            errors.len(),
            1,
            "{source}: {errors:?} (reference {reference})"
        );
        assert!(
            errors[0].starts_with("LexCommaExpected "),
            "{source}: {errors:?} (reference {reference})"
        );
    }

    // (2) A refused `<` in an alias or a `for` head is still silent, because
    // the enclosing production swallows same-line junk there — the alias
    // swallows *any* trailing junk: `type X = number 5;` is silent here while
    // the reference reports 1005[16,17) "';' expected.".
    assert_eq!(
        errors_of("type X = { v: number }<T>;"),
        Vec::<String>::new()
    );
    assert_eq!(
        errors_of("type X = number 5;"),
        Vec::<String>::new(),
        "reference: 1005[16,17) ';' expected. — the alias-level silence is older than this fix"
    );
    assert_eq!(
        errors_of("for (let x: [number]<T> of []) {}"),
        Vec::<String>::new(),
        "reference: 1005[20,21) ',' + 1011[28,28) + 1005[29,30) ';' expected."
    );
    // A method return type does not swallow it: the body that does not open
    // reports TS 1144 and the class ends there, so the stray `}` is TS 1128.
    assert_eq!(
        errors_of("class C { m(): this<T> {} }"),
        vec![
            "BraceOrSemicolonExpected 19..20 '{' or ';' expected.".to_string(),
            "DeclarationExpected 26..27 Declaration or statement expected.".to_string(),
        ],
        "reference: 1144[19,20) + 1128[26,27)"
    );

    // (3) A refused `<` in a type-argument list keeps this stage's own 2001
    // wording; the reference uses TS 1005 with the separator its production
    // expects. The tuple element carries the reference's code for both of its
    // reports: the element's own refusal on the `<` and the missing separator
    // the junk run produces on the `>` (the reference's second report is TS
    // 1005 too — one token further on, where it reads the `<T>` as a function
    // type's type-parameter list and expects the `(`).
    assert_eq!(
        errors_of("let x: Array<{ v: number }<T>>;"),
        vec!["UnexpectedToken 26..27 expected '>'".to_string()],
    );
    assert_eq!(
        errors_of("let x: [{ v: number }<T>];"),
        vec![comma_expected(21, 22), comma_expected(23, 24)],
        "reference: 1005[21,22) ',' + 1005[24,25) '('"
    );

    // (4) The reference's *second* diagnostic on a refused `.`-with-junk is
    // reproduced: the junk run re-enters the declarator list and the next
    // token takes the missing separator.
    assert_eq!(
        errors_of("let x: { v: number }.foo | number;"),
        vec![comma_expected(20, 21), comma_expected(25, 26)],
    );

    // (5) An `as`-expression followed by `.`/`<…>` is rejected exactly as the
    // reference rejects it: the assertion stops at its type, so the `.` is the
    // enclosing declarator list's junk (TS 1005 there) and a second `<…>` group
    // is the expression's comparison operator whose missing right operand is
    // TS 1109.
    assert_eq!(
        errors_of("let y = z as A<T>.foo;"),
        vec![comma_expected(17, 18)],
        "reference: 1005[17,18)"
    );
    assert_eq!(
        errors_of("let y = z as import(\"./a\").Foo<T>.foo;"),
        vec![comma_expected(33, 34)],
        "reference: 1005[33,34)"
    );
    assert_eq!(
        errors_of("let y = z as A<T><U>;"),
        vec![expression_expected(20, 21)],
        "reference: 1109[20,21)"
    );
    assert_eq!(
        errors_of("let y = z as import(\"./a\")<T><U>;"),
        vec![expression_expected(32, 33)],
        "reference: 1109[32,33)"
    );

    // (6) A numeric literal followed by an identifier is a lexer-level
    // reference error (TS 1351) this stage still reports as the parser's
    // TS 1005 at the same range; the `1.foo` shape is unchanged by the
    // restriction (the lexer already split it into `1.` and `foo`).
    assert_eq!(
        errors_of("let x: 1.foo;"),
        vec![comma_expected(9, 12)],
        "reference: 1351[9,12) 'An identifier or keyword cannot immediately follow a numeric literal.'"
    );

    // (7) Three *pre-existing* false positives, all independent of this
    // restriction: `parenthesized_type_is_function` reads `(A | B)` as a
    // parameter list, and the `starts_type_predicate` heuristic treats any
    // leading `asserts` as a predicate even where the reference parses an
    // ordinary type reference (`let x: asserts.foo;` is silent in the
    // reference, and `let x: asserts;` / `function f(): asserts {}` /
    // `let g = (): asserts => {};` are too).
    for source in ["let f = (): (A | B) => 1;", "let f = (): (A & B) => 1;"] {
        assert_eq!(
            errors_of(source),
            vec![
                "UnexpectedToken 15..16 expected ':' in function type parameter".to_string(),
                "LexTokenExpected 18..19 '=>' expected.".to_string(),
            ],
            "{source}: the reference is silent"
        );
    }
    // The same heuristic fires on a *legal* parenthesised return type, which
    // the reference also rejects.
    assert_eq!(
        errors_of("let f = (): (A) => 1;"),
        vec![
            "UnexpectedToken 14..15 expected ':' in function type parameter".to_string(),
            "LexTokenExpected 20..21 '=>' expected.".to_string(),
        ],
    );
    assert_eq!(
        errors_of("let x: asserts.foo;"),
        vec![
            "UnexpectedToken 7..14 type predicates are only allowed in function and method return \
             types"
                .to_string(),
            "UnexpectedToken 14..15 expected type predicate parameter".to_string(),
        ],
        "reference is silent — the `asserts` predicate heuristic, not the postfix rule"
    );
    for source in [
        "let x: asserts;",
        "function f(): asserts {}",
        "let g = (): asserts => {};",
    ] {
        assert!(
            !errors_of(source).is_empty(),
            "{source}: the `asserts` heuristic is a false positive"
        );
    }

    // (8) `satisfies` is not available in this language mode: this stage reports
    // one ArkTS-restriction diagnostic where the reference reports TS 1005s.
    // Both reject; the shapes differ. Independent of the postfix rule.
    for source in [
        "let y = z satisfies { v: number };",
        "let y = z satisfies number;",
    ] {
        assert_eq!(
            errors_of(source),
            vec![
                "UnexpectedToken 10..19 type assertion operator is not available in this language \
                 mode"
                    .to_string()
            ],
            "{source}"
        );
    }
}

// --- language modes ------------------------------------------------------

/// TypeScript mode follows the same rule; JavaScript mode keeps its own
/// type-syntax reports and still reproduces the reference's TS 1005 on the `.`.
#[test]
fn language_modes_keep_the_restriction() {
    for config in [ParseConfig::arkts(), ParseConfig::typescript()] {
        for (source, expected) in [
            ("let x: { v: number }.foo;", vec![comma_expected(20, 21)]),
            ("let x: [number].foo;", vec![comma_expected(15, 16)]),
            ("let x: A.foo<T>;", Vec::<String>::new()),
            ("let x: { v: number }[];", Vec::<String>::new()),
        ] {
            let parsed = parse_with_config(source, config);
            assert_eq!(parsed.green.text(), source, "{source}: lossless");
            assert_eq!(syntax_errors(&parsed), expected, "{source}");
        }
    }

    // JavaScript keeps the existing "type syntax is not available" reports and
    // adds the reference's 1005 on the refused `.`.
    let javascript = parse_with_config("let x: { v: number }.foo = 1;", ParseConfig::javascript());
    assert_eq!(
        javascript.green.text(),
        "let x: { v: number }.foo = 1;",
        "lossless"
    );
    assert_eq!(
        syntax_errors(&javascript),
        vec![
            "UnexpectedToken 5..6 TypeScript type syntax is not available in JavaScript"
                .to_string(),
            "UnexpectedToken 10..11 TypeScript type syntax is not available in JavaScript"
                .to_string(),
            comma_expected(20, 21),
        ],
        "reference (ScriptKind.JS): a single 1005[20,21) ','"
    );
    assert_eq!(
        syntax_errors(&parse_with_config("let x = 1;", ParseConfig::javascript())),
        Vec::<String>::new()
    );
}
