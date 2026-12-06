//! Regression tests for the postfix **recovery** cells (`R0-TYPE-POSTFIX-RECOVERY`).
//!
//! The `.`-qualifier and the `<…>`-type-argument postfix steps apply only to a completed atom that
//! is an entity name, so `let x: { v: number }.foo;` and `let x: (A)<T>;` are refusals rather than
//! silent `QualifiedType` / `GenericType` constructions. That restriction leaves four recovery cells
//! where the parser has to reproduce the reference compiler's own recovery:
//!
//! 1. **sixteen `<…>` variable declarations** (`let x: string<T>;` and the other fifteen word-shaped
//!    atoms): the reference reports two diagnostics — TS 1005 `',' expected.` on the `<` and TS 1109
//!    `Expression expected.` on the `;` the abandoned `<T>` leaves to the statement list — where
//!    consuming the `<` and parsing `T` as a second declarator would report a third;
//! 2. `let x: { v: number }.foo | number;`: a refused `.` is reported at the token (TS 1005) and the
//!    junk run that follows re-enters the declarator list, so the reference finds a **second**
//!    missing separator at the next token it cannot fold into the list;
//! 3. `let y = z as import("./a")<T><U>;` and `let y = z as import("./a").Foo<T>.foo;`: an
//!    `as`/`satisfies` assertion completes at the binary level, so the expression loop must not
//!    re-read a postfix/member chain on the asserted type; a `.` then belongs to the enclosing
//!    declarator list (TS 1005) and a following `<` is the expression's comparison operator whose
//!    missing right operand is TS 1109;
//! 4. `class C { m(): this<T> {} }`: a method body that does not open at the current token takes the
//!    reference's TS 1144 `'{' or ';' expected.` on the `<`, an empty block, and the class-body
//!    bail-out that surfaces the stray `}` as TS 1128.
//!
//! Three rules that refine the same declarator-list junk step are pinned here too:
//!
//! * the list re-tests its terminator (`;`, `}`, end of file) after the junk step that consumes a
//!   token the *type* production already reported, so `let x: { v: number }.;` reports TS 1005 alone
//!   and a declaration written after it stays a sibling statement;
//! * the same terminator test on the junk step the **declarator list reports itself**, so the `]`
//!   family (`let x: { v: number }[]];`) is that same single TS 1005;
//! * an invalid character in the junk run keeps the scanner's own TS 1127 without a second TS 1005
//!   stacked on the same token.
//!
//! Every expected number below is the reference compiler's own answer (ETS mode, UTF-16 offsets;
//! every asserted source is ASCII, so the parser's byte offsets are the same numbers). The
//! reference's wording is quoted next to each assertion.
//!
//! Cell 4's first report is the reference's **TS 1144**, which the code table publishes under its own
//! entry (`DiagnosticCode::SyntaxBraceOrSemicolonExpected`), driven by the parser's dedicated
//! `SyntaxErrorKind::BraceOrSemicolonExpected`: the body-open condition is the only one the reference
//! answers with 1144, while the shared `MissingBrace` kind keeps the Rust-specific 2004 for the
//! missing-`{`/missing-`}` conditions the reference answers with TS 1005.

use arkts_lsp::analysis::diagnostics::DiagnosticCode;
use arkts_lsp::features::diagnostic_codes::code_for_kind;
use arkts_lsp::syntax::SyntaxKind;
use arkts_lsp::syntax::error::SyntaxErrorKind;
use arkts_lsp_test_support::parsing::count_kind;
use arkts_lsp_test_support::parsing::errors_of;
use arkts_lsp_test_support::parsing::fingerprint;
use arkts_lsp_test_support::parsing::node_texts;
use arkts_lsp_test_support::parsing::parse_default as parse_arkts;
use arkts_lsp_test_support::parsing::syntax_errors;

// --- helpers -------------------------------------------------------------

/// The *published* diagnostic numbers of a source, i.e. the parser's own reports run through the
/// syntax stage's kind→code mapping (`features::diagnostic_codes`).
fn syntax_codes(source: &str) -> Vec<u32> {
    arkts_lsp::features::diagnostics::stages::syntax_diagnostics(&parse_arkts(source).errors)
        .iter()
        .map(|diagnostic| diagnostic.code.number())
        .collect()
}

/// `1005[start,end)`: the published number and range of every report, in report order.
fn published(source: &str) -> Vec<String> {
    arkts_lsp::features::diagnostics::stages::syntax_diagnostics(&parse_arkts(source).errors)
        .iter()
        .map(|diagnostic| {
            format!(
                "{}[{},{})",
                diagnostic.code.number(),
                u32::from(diagnostic.range.start()),
                u32::from(diagnostic.range.end())
            )
        })
        .collect()
}

/// `(number, start, end)` for every published report, in report order.
fn published_numbers(source: &str) -> Vec<(u32, u32, u32)> {
    arkts_lsp::features::diagnostics::stages::syntax_diagnostics(&parse_arkts(source).errors)
        .iter()
        .map(|diagnostic| {
            (
                diagnostic.code.number(),
                u32::from(diagnostic.range.start()),
                u32::from(diagnostic.range.end()),
            )
        })
        .collect()
}

/// One bare-dot statement as measured: the source, its published codes and its statement split.
type BareDotRow = (&'static str, &'static [&'static str], &'static [(u32, u32)]);

/// The top-level item ranges, i.e. the statement split a client sees.
fn items(source: &str) -> Vec<(u32, u32)> {
    parse_arkts(source)
        .module
        .items
        .iter()
        .map(|item| (u32::from(item.range.start()), u32::from(item.range.end())))
        .collect()
}

/// TS 1005 "',' expected.".
fn comma(start: u32, end: u32) -> String {
    format!("LexCommaExpected {start}..{end} ',' expected.")
}

/// TS 1109 "Expression expected.".
fn expression_expected(start: u32, end: u32) -> String {
    format!("ExpressionExpected {start}..{end} Expression expected.")
}

/// TS 1128 "Declaration or statement expected.".
fn declaration_expected(start: u32, end: u32) -> String {
    format!("DeclarationExpected {start}..{end} Declaration or statement expected.")
}

/// Lossless, deterministic, bounded, and no fabricated qualifier/argument wrapper.
fn assert_recovery_is_sound(source: &str) {
    let parsed = parse_arkts(source);
    assert_eq!(parsed.green.text(), source, "{source}: lossless");
    let again = parse_arkts(source);
    assert_eq!(
        fingerprint(&parsed.green),
        fingerprint(&again.green),
        "{source}: deterministic CST"
    );
    assert_eq!(syntax_errors(&parsed), syntax_errors(&again), "{source}");
    assert!(
        count_kind(&parsed.green, SyntaxKind::Error) <= 4,
        "{source}: recovery stays bounded"
    );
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

/// Damaged declarator-junk shapes, their legal neighbours, and each damaged head followed by a
/// `let`, a `function`, a `class`, or nothing — the corpus the recovery paths are exercised over.
fn declarator_junk_corpus() -> Vec<&'static str> {
    vec![
        "let x: { v: number }.foo;",
        "let x: { v: number }. | number;",
        "let x: { v: number }.foo )",
        "let x: { v: number }.;",
        "let x: { v: number }.}",
        "let x: [number].;",
        "let x: { v: number }.; let y = 1;",
        "let x: { v: number }[]];",
        "let x: { v: number }[]]; let y = 1;",
        "let x: { v: number }[]]; function g() {}",
        "let x: { v: number }[]]; class C {}",
        "let x: { v: number }[]]",
        "let x: { v: number }[]] let y = 1;",
        "let x: { v: number }[]] function g() {}",
        "let x: { v: number }[]] class C {}",
        "let x: { v: number } ] ;",
        "let x: { v: number } ] ; let y = 1;",
        "let x: { v: number } ] ; function g() {}",
        "let x: { v: number } ] ; class C {}",
        "let x: { v: number } ] ",
        "let x: { v: number } ]  let y = 1;",
        "let x: { v: number } ]  function g() {}",
        "let x: { v: number } ]  class C {}",
        "let x: [number] ] ;",
        "let x: [number] ] ; let y = 1;",
        "let x: [number] ] ; function g() {}",
        "let x: [number] ] ; class C {}",
        "let x: {v:number}[]]];",
        "let x: {v:number}[]]]; let y = 1;",
        "let x: {v:number}[]]]; function g() {}",
        "let x: {v:number}[]]]; class C {}",
        "let x: {v:number}[]]]",
        "let x: {v:number}[]]] let y = 1;",
        "let x: {v:number}[]]] function g() {}",
        "let x: {v:number}[]]] class C {}",
        "const a ] = 1;",
        "const a ] = 1; let y = 1;",
        "const a ] = 1; function g() {}",
        "const a ] = 1; class C {}",
        "const a ] = 1",
        "const a ] = 1 let y = 1;",
        "const a ] = 1 function g() {}",
        "const a ] = 1 class C {}",
        "let x = 1 ] 2;",
        "let x = 1 ] 2; let y = 1;",
        "let x = 1 ] 2; function g() {}",
        "let x = 1 ] 2; class C {}",
        "x ] y;",
        "x ] y; let y = 1;",
        "x ] y; function g() {}",
        "x ] y; class C {}",
        "x ] y",
        "x ] y let y = 1;",
        "x ] y function g() {}",
        "x ] y class C {}",
        ".foo",
        ".foo let y = 1;",
        ".foo function g() {}",
        ".foo class C {}",
        ".foo;",
        ".foo; let y = 1;",
        ".foo; function g() {}",
        ".foo; class C {}",
        ". | number;",
        ". | number; let y = 1;",
        ". | number; function g() {}",
        ". | number; class C {}",
        ".foo )",
        ".foo ) let y = 1;",
        ".foo ) function g() {}",
        ".foo ) class C {}",
        ".;",
        ".; let y = 1;",
        ".; function g() {}",
        ".; class C {}",
        ".}",
        ".} let y = 1;",
        ".} function g() {}",
        ".} class C {}",
        "const value = #;",
        "const value = #; let y = 1;",
        "const value = #; function g() {}",
        "const value = #; class C {}",
        "let x2: (keyof { v: number });",
        "let x2: (keyof { v: number }); let y = 1;",
        "let x2: (keyof { v: number }); function g() {}",
        "let x2: (keyof { v: number }); class C {}",
        "let x2: (keyof { v: number })",
        "let x2: (keyof { v: number }) let y = 1;",
        "let x2: (keyof { v: number }) function g() {}",
        "let x2: (keyof { v: number }) class C {}",
        "let x: { v: number }[];",
        "let x: { v: number }[]; let y = 1;",
        "let x: { v: number }[]; function g() {}",
        "let x: { v: number }[]; class C {}",
        "let x: [number][] = [];",
        "let x: [number][] = []; let y = 1;",
        "let x: [number][] = []; function g() {}",
        "let x: [number][] = []; class C {}",
        "let x: { v: number }[] = [];",
        "let x: { v: number }[] = []; let y = 1;",
        "let x: { v: number }[] = []; function g() {}",
        "let x: { v: number }[] = []; class C {}",
        "x[0] = 1;",
        "x[0] = 1; let y = 1;",
        "x[0] = 1; function g() {}",
        "x[0] = 1; class C {}",
        "const a = [1, 2];",
        "const a = [1, 2]; let y = 1;",
        "const a = [1, 2]; function g() {}",
        "const a = [1, 2]; class C {}",
        "let x: { v: number }[;",
        "let x: { v: number }[; let y = 1;",
        "let x: { v: number }[; function g() {}",
        "let x: { v: number }[; class C {}",
        "let x2: (keyof T);",
        "let x2: (keyof T); let y = 1;",
        "let x2: (keyof T); function g() {}",
        "let x2: (keyof T); class C {}",
        "function f(o: { v: number }[]) {}",
        "function f(o: { v: number }[]) {} let y = 1;",
        "function f(o: { v: number }[]) {} function g() {}",
        "function f(o: { v: number }[]) {} class C {}",
        "type T = { p: number }[]];",
        "type T = { p: number }[]]; let y = 1;",
        "type T = { p: number }[]]; function g() {}",
        "type T = { p: number }[]]; class C {}",
        "let x = { v: 1 }[]];",
        "let x = { v: 1 }[]]; let y = 1;",
        "let x = { v: 1 }[]]; function g() {}",
        "let x = { v: 1 }[]]; class C {}",
        "let x: { v: number }[]]; let y = 1; let z = 2;",
    ]
}

// --- cell 1: the sixteen `<…>` variable declarations ----------------------

/// A `<` after a completed non-entity atom ends the *declarator list*: the reference reports its
/// TS 1005 once on the `<` and leaves the token for the statement list, which re-reads `<T>;` as an
/// angle-bracket type assertion whose operand is missing — TS 1109 on the `;` (the reference gives
/// `let x: string<T>;` → `1005[13,14) + 1109[16,17)`, and its AST is a `VariableStatement` spanning
/// `0..13` plus an `ExpressionStatement` `TypeAssertionExpression` from 13).
///
/// Consuming the `<`, parsing `T` as a second declarator and reporting the missing separator on the
/// `>` plus TS 1134 on the `;` would give three reports where the reference has two. The first
/// report, the only one the reference anchors on the type, always matches.
#[test]
fn the_sixteen_angle_declarations_match_the_reference_pair() {
    // (source, `<` offset, `;` offset) — reference: 1005 at the first, 1109 at the second.
    let cases: &[(&str, u32, u32)] = &[
        ("let x: any<T>;", 10, 13),
        ("let x: unknown<T>;", 14, 17),
        ("let x: never<T>;", 12, 15),
        ("let x: undefined<T>;", 16, 19),
        ("let x: string<T>;", 13, 16),
        ("let x: number<T>;", 13, 16),
        ("let x: bigint<T>;", 13, 16),
        ("let x: boolean<T>;", 14, 17),
        ("let x: symbol<T>;", 13, 16),
        ("let x: object<T>;", 13, 16),
        ("let x: void<T>;", 11, 14),
        ("let x: null<T>;", 11, 14),
        ("let x: true<T>;", 11, 14),
        ("let x: false<T>;", 12, 15),
        ("let x: this<T>;", 11, 14),
        ("let x: function<T>;", 15, 18),
    ];
    for (source, angle, semi) in cases {
        assert_eq!(
            errors_of(source),
            vec![
                comma(*angle, angle + 1),
                expression_expected(*semi, semi + 1)
            ],
            "{source}: reference 1005[{angle},{}), 1109[{semi},{})",
            angle + 1,
            semi + 1
        );
    }

    // The same pair for the non-word atoms:
    assert_eq!(
        errors_of("let x: { v: number }<T>;"),
        vec![comma(20, 21), expression_expected(23, 24)],
        "reference: 1005[20,21) + 1109[23,24)"
    );
    assert_eq!(
        errors_of("let x: [number]<T>;"),
        vec![comma(15, 16), expression_expected(18, 19)],
        "reference: 1005[15,16) + 1109[18,19)"
    );
    assert_eq!(
        errors_of("let x: (A)<T>;"),
        vec![comma(10, 11), expression_expected(13, 14)],
        "reference: 1005[10,11) + 1109[13,14)"
    );
    assert_eq!(
        errors_of("let x: A[]<T>;"),
        vec![comma(10, 11), expression_expected(13, 14)],
        "reference: 1005[10,11) + 1109[13,14)"
    );
    // With an array suffix the re-parsed statement is a valid assertion over `[]`, so the reference
    // reports the missing separator alone.
    for source in ["let x: { v: number }<T>[];", "let x: string<T>[];"] {
        let angle = u32::try_from(source.find('<').expect("source has an angle group"))
            .expect("offset fits u32");
        assert_eq!(
            errors_of(source),
            vec![comma(angle, angle + 1)],
            "{source}: reference reports the missing separator only"
        );
    }

    // Three postfix groups in a row: the first `<` is the reference's report; the run is re-parsed by
    // the statement list and its own missing operand is reported at the `;` (the reference gives
    // `let x: { v: number }<T><U><V>;` → 1005[20,21) + 1109[29,30)).
    assert_eq!(
        errors_of("let x: { v: number }<T><U><V>;"),
        vec![comma(20, 21), expression_expected(29, 30)],
        "reference: 1005[20,21) + 1109[29,30)"
    );

    for source in [
        "let x: string<T>;",
        "let x: { v: number }<T>;",
        "let x: [number]<T>;",
        "let x: { v: number }<T><U><V>;",
        "let x: { v: number }<T>[];",
    ] {
        assert_recovery_is_sound(source);
    }

    let parsed = parse_arkts("let x: string<T>;");
    assert_eq!(parsed.green.text(), "let x: string<T>;", "lossless");
    assert_eq!(
        parsed.module.items.len(),
        2,
        "the declaration ends at the type and `<T>;` is a sibling statement"
    );
    assert_eq!(
        u32::from(parsed.module.items[0].range.end()),
        13,
        "the declaration spans `let x: string` (the reference's VariableStatement)"
    );
}

// --- cell 2: the second missing separator of a refused `.` ----------------

/// A refused `.` is reported at the token (TS 1005), and the junk run that follows re-enters the
/// declarator list, so the reference finds a **second** missing separator at the next token it cannot
/// fold into the list. `let x: { v: number }.foo | number;` is `1005[20,21) + 1005[25,26)` (the
/// `.foo` run is one phantom declarator in the reference's own `VariableDeclarationList`, which
/// spans to 24).
#[test]
fn the_refused_dot_keeps_the_second_missing_separator() {
    let cases: &[(&str, u32, u32)] = &[
        ("let x: { v: number }.foo | number;", 20, 25),
        ("let x: { v: number }.foo | number", 20, 25),
        ("let x: { v: number }.foo | number | string;", 20, 25),
        ("let x: [number].foo | number;", 15, 20),
    ];
    for (source, first, second) in cases {
        assert_eq!(
            errors_of(source),
            vec![comma(*first, first + 1), comma(*second, second + 1)],
            "{source}"
        );
    }

    // A `|` immediately after the consumed junk run reports through the binding-name recovery (TS
    // 1134) — exactly the reference's second diagnostic there (the reference gives
    // `let x: { v: number }. | number;` → 1005[20,21) + 1134[22,23)).
    assert_eq!(
        syntax_errors(&parse_arkts("let x: { v: number }. | number;")),
        vec![
            comma(20, 21),
            "VariableDeclarationExpected 22..23 Variable declaration expected.".to_string(),
        ],
        "reference: 1005[20,21) + 1134[22,23)"
    );

    // A `)` is not a statement start either, so the run re-enters the list and the closer takes the
    // reference's second report; the list then ends at the separator.
    assert_eq!(
        errors_of("let x: { v: number }.foo )"),
        vec![comma(20, 21), comma(25, 26)],
        "reference: 1005[20,21) + 1005[25,26)"
    );
}

// --- the list ends at a terminator after refused junk ---------------------

/// After a *refused* `.` the junk step consumes the dot and the declarator list re-tests its
/// terminator on what follows: a `;`, a `}` or end of file ends the list **without** re-entering the
/// binding-name parse, while anything else still continues it
/// (`let x: { v: number }.foo | number;` keeps its two missing separators).
///
/// Without that test `let x: { v: number }.;` reported a spurious TS 1134 on the `;` — and, because
/// the fabricated declarator then ate the separator, the following declaration was swallowed into
/// the same item. Reference (UTF-16 offsets; every source here is ASCII, so the parser's byte offsets
/// are the same numbers):
///
/// | source                                     | reference                                        |
/// |--------------------------------------------|--------------------------------------------------|
/// | `let x: { v: number }.;`                   | `1005[20,21)` — one statement `[0,22)`            |
/// | `let x: { v: number }.; let y = 1;`        | `1005[20,21)` — statements `[0,22)` + `[23,33)`   |
/// | `let x: { v: number }.; let y = 1; let z = 2;` | `1005[20,21)` — three statements `[0,22)`/`[23,33)`/`[34,44)` |
/// | `let x: [number].;`                        | `1005[15,16)` — one statement `[0,17)`            |
/// | `let x: { v: number }.}`                   | `1005[20,21)` + `1128[21,22)` — statement `[0,21)` |
///
/// The `}` cell's stray closer stays an `Error` node in this stage's CST (the tree is lossless and
/// must carry every token); the reference's statement list simply stops before it, which is what its
/// TS 1128 records.
#[test]
fn a_list_terminator_after_refused_junk_ends_the_declarator_list() {
    /// One cell: the source, the reference's own reports (`code@start`) and its statement list.
    struct Cell {
        source: &'static str,
        reference: &'static [&'static str],
        items: &'static [(u32, u32)],
    }
    let cases = [
        Cell {
            source: "let x: { v: number }.;",
            reference: &["1005@20"],
            items: &[(0, 22)],
        },
        Cell {
            source: "let x: { v: number }.}",
            reference: &["1005@20", "1128@21"],
            items: &[(0, 21)],
        },
        Cell {
            source: "let x: { v: number }.; let y = 1;",
            reference: &["1005@20"],
            items: &[(0, 22), (23, 33)],
        },
        Cell {
            source: "let x: { v: number }.; let y = 1; let z = 2;",
            reference: &["1005@20"],
            items: &[(0, 22), (23, 33), (34, 44)],
        },
        Cell {
            source: "let x: [number].;",
            reference: &["1005@15"],
            items: &[(0, 17)],
        },
    ];
    for Cell {
        source,
        reference,
        items,
    } in cases
    {
        let expected: Vec<String> = reference
            .iter()
            .map(|entry| {
                let (code, start) = entry.split_once('@').expect("code@start");
                let start = start.parse::<u32>().expect("offset");
                match code {
                    "1005" => comma(start, start + 1),
                    "1128" => declaration_expected(start, start + 1),
                    other => panic!("unmapped reference code {other}"),
                }
            })
            .collect();
        let parsed = parse_arkts(source);
        assert_eq!(syntax_errors(&parsed), expected, "{source}");
        assert_eq!(parsed.green.text(), source, "{source}: lossless");
        let ranges: Vec<(u32, u32)> = parsed
            .module
            .items
            .iter()
            .map(|item| (u32::from(item.range.start()), u32::from(item.range.end())))
            .collect();
        assert_eq!(
            ranges, items,
            "{source}: the statement list keeps every following sibling"
        );
        let again = parse_arkts(source);
        assert_eq!(
            fingerprint(&parsed.green),
            fingerprint(&again.green),
            "{source}: deterministic CST"
        );
    }

    // The `.}` cell's stray closer is not a statement of its own (the reference's statement list
    // stops at `[0,21)` and its TS 1128 is the whole record of the `}`), but the lossless CST still
    // carries the token in an `Error` node.
    let stray = parse_arkts("let x: { v: number }.}");
    assert_eq!(
        count_kind(&stray.green, SyntaxKind::Error),
        1,
        "the stray `}}` stays in the tree"
    );
}

/// An invalid character that follows the junk run carries the scanner's own TS 1127, so the
/// declarator list must not stack a TS 1005 on the same token. The reference reports the pair once
/// each — `1005[20,21)` on the refused `.` and `1127[25,26)` on the character — and keeps the whole
/// line one statement (`[0,27)` for the `£` cell, whose two UTF-8 bytes are one UTF-16 code unit,
/// hence this stage's byte range 25..27).
#[test]
fn the_invalid_character_keeps_the_scanners_single_report() {
    for (source, invalid) in [
        ("let x: { v: number }.foo \u{a3};", (25u32, 27u32)),
        ("let x: { v: number }.foo #;", (25, 26)),
    ] {
        assert_eq!(
            errors_of(source),
            vec![
                format!(
                    "LexInvalidCharacter {}..{} Invalid character.",
                    invalid.0, invalid.1
                ),
                comma(20, 21),
            ],
            "{source}: reference is 1005[20,21) + 1127[25,26) (UTF-16), one report each"
        );
        let parsed = parse_arkts(source);
        assert_eq!(parsed.green.text(), source, "{source}: lossless");
        assert_eq!(
            parsed
                .module
                .items
                .iter()
                .map(|item| (u32::from(item.range.start()), u32::from(item.range.end())))
                .collect::<Vec<_>>(),
            vec![(0, invalid.1 + 1)],
            "{source}: one statement, as in the reference"
        );
    }

    // The scanner's single report is what the containment rests on: a bare invalid character is
    // still reported once (the existing `const value = #;` cell).
    assert_eq!(
        errors_of("const value = #;"),
        vec!["LexInvalidCharacter 14..15 Invalid character.".to_string()]
    );
}

/// The junk-re-entry path itself must not change: only a list terminator (`;`, `}`, end of file)
/// ends the list, so a run that continues re-enters the binding-name parse exactly as before — and
/// the item keeps its following siblings, including the trailing separator.
#[test]
fn the_junk_re_entry_still_continues_the_declarator_list() {
    assert_eq!(
        errors_of("let x: { v: number }.foo;"),
        vec![comma(20, 21)],
        "reference: 1005[20,21) alone — `.foo` is one phantom declarator"
    );
    assert_eq!(
        items("let x: { v: number }.foo;"),
        vec![(0, 25)],
        "reference statement: [0,25)"
    );
    assert_eq!(
        errors_of("let x: { v: number }. | number;"),
        vec![
            comma(20, 21),
            "VariableDeclarationExpected 22..23 Variable declaration expected.".to_string()
        ],
        "reference: 1005[20,21) + 1134[22,23) — `|` is not a list terminator"
    );
    assert_eq!(
        errors_of("let x: { v: number }.foo )"),
        vec![comma(20, 21), comma(25, 26)],
        "reference: 1005[20,21) + 1005[25,26) — `)` continues the list"
    );
    assert_eq!(
        items("let x: { v: number }.foo )"),
        vec![(0, 26)],
        "reference statement: [0,26)"
    );
}

// --- the *unreported* junk step of the declarator list --------------------

/// The terminator test applies to the junk the **declarator list reports itself**, not only to a
/// token the *type* production already reported: after reporting the missing separator and consuming
/// the offending token, the list must re-test its terminator on what it moved to. Without that half
/// the `]` family carried a spurious TS 1134 anchored on the `;` — and, because the fabricated
/// declarator then ate the separator, the declaration that followed was swallowed into the same
/// item.
///
/// Reference (UTF-16 offsets; every source here is ASCII, so the parser's byte offsets are the same
/// numbers; statements are the reference's own statement list):
///
/// | source                                           | reference                                    |
/// |--------------------------------------------------|----------------------------------------------|
/// | `let x: { v: number }[]];`                       | `1005[22,23)` — one statement `[0,24)`        |
/// | `let x: { v: number }[]]; let y = 1;`            | `1005[22,23)` — `[0,24)` + `[25,35)`          |
/// | `let x: { v: number }[]]; let y = 1; let z = 2;` | `1005[22,23)` — `[0,24)`/`[25,35)`/`[36,46)`  |
/// | `let x: { v: number } ] ;`                       | `1005[21,22)` — one statement `[0,24)`        |
/// | `let x: [number] ] ;`                            | `1005[16,17)` — one statement `[0,19)`        |
/// | `let x: {v:number}[]]];`                         | `1005[19,20)` + `1134[20,21)` — `[0,22)`      |
/// | `let x2: (keyof { v: number });`                 | silent — one statement `[0,30)`               |
///
/// The `(keyof { v: number })` cell cannot become reference-clean here: its first report comes from
/// the unrelated `parenthesized_type_is_function` heuristic (the reference has no such report) and
/// its second is the separator TS 1005 on the `)`, which is not a list terminator. This section
/// therefore pins the list the recovery leaves — the phantom TS 1134 on the `;` is gone, the two
/// pre-existing reports stay.
#[test]
fn the_unreported_junk_step_also_ends_the_declarator_list() {
    // The refused `]` reports the separator itself; the `;` that follows is the list terminator.
    let one = parse_arkts("let x: { v: number }[]];");
    assert_eq!(
        syntax_errors(&one),
        vec![comma(22, 23)],
        "reference: 1005[22,23) alone — the `;` ends the declarator list"
    );
    assert_eq!(one.green.text(), "let x: { v: number }[]];", "lossless");
    assert_eq!(
        items("let x: { v: number }[]];"),
        vec![(0, 24)],
        "reference statement: [0,24)"
    );

    // The sibling declaration must survive as its own item (the swallow this half of the rule caused).
    for (source, expected) in [
        (
            "let x: { v: number }[]]; let y = 1;",
            vec![(0u32, 24u32), (25, 35)],
        ),
        (
            "let x: { v: number }[]]; let y = 1; let z = 2;",
            vec![(0, 24), (25, 35), (36, 46)],
        ),
    ] {
        let parsed = parse_arkts(source);
        assert_eq!(syntax_errors(&parsed), vec![comma(22, 23)], "{source}");
        assert_eq!(parsed.green.text(), source, "{source}: lossless");
        assert_eq!(
            items(source),
            expected,
            "{source}: every following declaration stays a sibling statement"
        );
        assert_recovery_is_sound(source);
    }

    // Every follower kind enumerated by the corpus: a `let`, a `function` and a `class` each stay a
    // sibling statement, at the reference's own ranges.
    for (source, codes, expected) in [
        (
            "let x: { v: number }[]]; function g() {}",
            vec!["1005[22,23)"],
            vec![(0u32, 24u32), (25, 40)],
        ),
        (
            "let x: { v: number }[]]; class C {}",
            vec!["1005[22,23)"],
            vec![(0, 24), (25, 35)],
        ),
        (
            "let x: { v: number } ] ; function g() {}",
            vec!["1005[21,22)"],
            vec![(0, 24), (25, 40)],
        ),
        (
            "let x: [number] ] ; class C {}",
            vec!["1005[16,17)"],
            vec![(0, 19), (20, 30)],
        ),
    ] {
        assert_eq!(published(source), codes, "{source}");
        assert_eq!(
            items(source),
            expected,
            "{source}: the follower stays a sibling statement"
        );
        assert_recovery_is_sound(source);
    }

    // The spaced spelling: the `]` is junk, the `;` terminates, the item keeps the trailing `;`.
    let spaced = parse_arkts("let x: { v: number } ] ;");
    assert_eq!(
        syntax_errors(&spaced),
        vec![comma(21, 22)],
        "reference: 1005[21,22) alone"
    );
    assert_eq!(spaced.green.text(), "let x: { v: number } ] ;", "lossless");
    assert_eq!(
        items("let x: { v: number } ] ;"),
        vec![(0, 24)],
        "reference statement: [0,24)"
    );

    // The tuple atom is the same family.
    assert_eq!(
        published("let x: [number] ] ;"),
        vec!["1005[16,17)".to_string()],
        "reference: 1005[16,17) alone"
    );
    assert_eq!(items("let x: [number] ] ;"), vec![(0, 19)]);

    // Three closers in the compact spelling: the reference reports the missing separator on the
    // first `]` and then the fabricated declarator's TS 1134 on the `;`.
    let compact = parse_arkts("let x: {v:number}[]]];");
    assert_eq!(
        syntax_errors(&compact),
        vec![
            comma(19, 20),
            "VariableDeclarationExpected 20..21 Variable declaration expected.".to_string()
        ],
        "reference: 1005[19,20) + 1134[20,21)"
    );
    assert_eq!(items("let x: {v:number}[]]];"), vec![(0, 22)]);

    // The non-terminated spelling: without the `;` the reference itself keeps the following
    // `let y = 1;` on the damaged statement (`[0,34)`), so successor preservation is only claimed
    // for the terminated heads above.
    assert_eq!(
        published("let x: { v: number }[]] let y = 1;"),
        vec!["1005[22,23)".to_string(), "1005[28,29)".to_string()],
        "reference: 1005[22,23) + 1005[28,29)"
    );
    assert_eq!(items("let x: { v: number }[]] let y = 1;"), vec![(0, 34)]);
    assert_recovery_is_sound("let x: { v: number }[]] let y = 1;");

    // The cell whose remaining reports are a *different* pre-existing defect: the phantom TS 1134
    // on the `;` must be gone, the heuristic's `UnexpectedToken 15..16` and the `)` separator stay.
    let heuristic = parse_arkts("let x2: (keyof { v: number });");
    let heuristic_errors = syntax_errors(&heuristic);
    assert_eq!(
        heuristic_errors,
        vec![
            "UnexpectedToken 15..16 expected ':' in function type parameter".to_string(),
            comma(28, 29),
        ],
        "the parenthesised-type heuristic's report plus the `)` separator; the reference is silent"
    );
    assert!(
        !heuristic_errors
            .iter()
            .any(|error| error.contains("VariableDeclarationExpected")),
        "no TS 1134 on the `;`: {heuristic_errors:?}"
    );
    assert_eq!(
        heuristic.green.text(),
        "let x2: (keyof { v: number });",
        "lossless"
    );
    assert_eq!(
        items("let x2: (keyof { v: number });"),
        vec![(0, 30)],
        "reference statement: [0,30)"
    );
}

// --- cell 3: an `as` assertion stops at its type --------------------------

/// The reference reads `as`/`satisfies` at its binary level (`parseBinaryExpressionRest`): after the
/// asserted *type* the expression loop continues with binary operators only, never with a
/// postfix/member chain. A `.` therefore belongs to the enclosing production — the declarator list
/// reports TS 1005 there — and a following `<` is the expression's comparison operator, whose missing
/// right operand is TS 1109.
#[test]
fn an_as_assertion_stops_at_its_type() {
    // The two import spellings at the reference's own code and range.
    assert_eq!(
        errors_of("let y = z as import(\"./a\")<T><U>;"),
        vec![expression_expected(32, 33)],
        "reference: 1109[32,33)"
    );
    assert_eq!(
        errors_of("let y = z as import(\"./a\").Foo<T>.foo;"),
        vec![comma(33, 34)],
        "reference: 1005[33,34)"
    );

    // The identifier spellings of the same two shapes match now as well.
    assert_eq!(
        errors_of("let y = z as A<T>.foo;"),
        vec![comma(17, 18)],
        "reference: 1005[17,18)"
    );
    assert_eq!(
        errors_of("let y = z as A<T><U>;"),
        vec![expression_expected(20, 21)],
        "reference: 1109[20,21)"
    );

    // The asserted type itself keeps its own grammar: a `.` inside the *type* is legal, `A<T>` keeps
    // its arguments, and everything that hangs off the assertion as an expression still parses.
    for source in [
        "let y = z as A.foo;",
        "let y = z as A<T>;",
        "let y = z as A.B;",
        "let y = z as A[\"x\"];",
        "let y = (z as A).foo;",
        "let y = (z as A)<T>;",
        "let y = z as unknown as string;",
        "let y = z as A ?? 1;",
        "let y = z as A + 1;",
        "let y = z as A ? 1 : 2;",
        "let y = f(z as A);",
        "let y = (z as A).b = 1;",
    ] {
        assert_eq!(errors_of(source), Vec::<String>::new(), "{source}");
    }

    // `<` after a non-entity asserted type is still the expression's comparison (the documented `as`
    // exception), and the type-argument reading of an entity name is untouched.
    for source in [
        "let y = z as { v: number } < T > 1;",
        "let y = z as [number] < T > 1;",
        "let y = z as (A) < T > 1;",
        "let y = z as 1 < T > 1;",
    ] {
        assert_eq!(errors_of(source), Vec::<String>::new(), "{source}");
    }
    assert_eq!(
        errors_of("let y = z as A < T > 1;"),
        vec![comma(21, 22)],
        "reference: 1005[21,22) — `A<T>` is the asserted type and `1` is the junk the declarator \
         list reports"
    );
    assert_eq!(
        node_texts(
            &parse_arkts("let y = z as A < T > 1;").green,
            SyntaxKind::GenericType
        ),
        vec!["A < T >".to_string()],
    );
}

// --- cell 4: a method body that does not open -----------------------------

/// `class C { m(): this<T> {} }`: the return type ends at `this`, and the member body does not open
/// where the reference requires it. The reference reports **TS 1144** "'{' or ';' expected." on the
/// `<`, gives the method an *empty* block, ends the class after `this`, re-reads `<T> {}` as a type
/// assertion expression statement and reports the stray `}` as **TS 1128** (the reference gives
/// `1144[19,20) + 1128[26,27)`).
///
/// This stage reproduces that recovery exactly — the report on the `<`, the empty block, the
/// class-body bail-out and the 1128 on the `}` — and the first report carries its own kind
/// (`BraceOrSemicolonExpected`), which the code table publishes as **TS 1144** instead of the
/// missing-brace code the shared `MissingBrace` kind keeps for the reference's TS 1005 conditions.
#[test]
fn a_method_body_that_does_not_open_reports_the_reference_recovery() {
    let parsed = parse_arkts("class C { m(): this<T> {} }");
    assert_eq!(
        parsed.green.text(),
        "class C { m(): this<T> {} }",
        "lossless"
    );
    assert_eq!(
        syntax_errors(&parsed),
        vec![
            "BraceOrSemicolonExpected 19..20 '{' or ';' expected.".to_string(),
            declaration_expected(26, 27),
        ],
        "reference: 1144[19,20) \"'{{' or ';' expected.\" + 1128[26,27)"
    );
    // The published *number* at this cell is the reference's 1144 — not the missing-brace code the
    // other `MissingBrace` sites keep (see the code-identity test at the end of this file).
    assert_eq!(
        syntax_codes("class C { m(): this<T> {} }"),
        vec![1144, 1128],
        "reference: 1144[19,20) + 1128[26,27)"
    );
    assert_eq!(
        parsed.module.items.len(),
        2,
        "the class ends at `this` and the `<T> {{}}` run is re-read as a sibling statement"
    );

    // The same recovery for the other non-entity atoms, at their own offsets.
    assert_eq!(
        syntax_errors(&parse_arkts("class C { m(): string<T> {} }")),
        vec![
            "BraceOrSemicolonExpected 21..22 '{' or ';' expected.".to_string(),
            declaration_expected(28, 29),
        ],
        "reference: 1144[21,22) + 1128[28,29)"
    );
    assert_eq!(
        syntax_errors(&parse_arkts("class C { m(): { v: number }<T> {} }")),
        vec![
            "BraceOrSemicolonExpected 28..29 '{' or ';' expected.".to_string(),
            declaration_expected(35, 36),
        ],
        "reference: 1144[28,29) + 1128[35,36)"
    );
    // A body that *does* open where the reference expects it stays silent, and so do the body-less
    // signature shapes: a `;`, a newline (ASI), an overload list, a getter, a constructor, and the
    // interface / `declare` / `abstract` spellings.
    for source in [
        "class C { m(): this {} }",
        "class C { m(): number }",
        "class C { m(): number; }",
        "class C { m(): number\n n(): void {} }",
        "function f<T>(): void {}",
        "function f(): number {}",
        "interface I { m(): number; }",
        "declare function f(): number;",
        "abstract class C { abstract m(): number; }",
        "class C { m(): number; m(): number { return 1; } }",
        "function f(): number;\nfunction f(): number { return 1; }",
        "class C { get x(): number { return 1; } }",
        "class C { constructor() {} }",
        "function f(): number\nlet y = 1;",
        "class C {\n  m(): number\n  n(): void {}\n}",
    ] {
        assert_eq!(errors_of(source), Vec::<String>::new(), "{source}");
    }

    // The return-type `.` refusal keeps the reference's second report (`';' expected.`) and the class
    // bail-out; its first report is this stage's type-level 1005 where the reference says 1144 — a
    // documented divergence pinned in `type_postfix_entity.rs`.
    assert_eq!(
        syntax_errors(&parse_arkts("class C { m(): this.foo {} }")),
        vec![
            comma(19, 20),
            "LexTokenExpected 24..25 ';' expected.".to_string(),
            declaration_expected(27, 28),
        ],
        "reference: 1144[19,20) + 1005[24,25) ';' + 1128[27,28)"
    );
}

// --- no regressions in the legal postfixes --------------------------------

/// The legal postfixes the entity restriction restored must stay silent, and every refused `.foo`
/// cell must keep the reference's single TS 1005 at the `.` — that restriction is the property this
/// recovery work sits on top of. The list also carries the ASI and body-less neighbours the recovery
/// must not perturb.
#[test]
fn the_legal_postfixes_do_not_regress() {
    let silent = [
        // the `[]` / `[K]` suffix stays shared by every atom
        "let x: { v: number }[];",
        "let x: { v: number }[number];",
        "let x: { [K in keyof T]: T[K] }[];",
        "let x: [number][];",
        "let x: `a${string}`[];",
        "let x: (number)[];",
        "let x: \"a\"[];",
        "let x: this[];",
        "let x: void[];",
        "let x: null[];",
        "let x: true[];",
        "let x: false[];",
        "let x: string[];",
        "let x: string[K];",
        "let x: A[K][];",
        "let x: A[K][L];",
        "let x: {v:number}[] = [];",
        "let x: { v: number }[] = [];",
        "let x: [{v:number}] = [];",
        "let x: { a: number; b: string };",
        "let x: { [K in keyof T]: T[K] };",
        "function f(n: number, o: { v: number }[]): void {}",
        // optional tuple elements
        "let ot: [T?] = [];",
        "let ot: [number?] = [];",
        "let ot: [{ v: number }?] = [];",
        "let ot: [{ v: number }[]?] = [];",
        "let ot: [number?, string?] = [];",
        // entity-name chains keep both steps (`(A)<T>` is *not* one of them: the parenthesised atom
        // refuses the `<`, and the reference's pair for it is asserted in the cell-1 test above)
        "let x: A.foo;",
        "let x: A<T>;",
        "let x: A.foo<T>;",
        "let x: A.B.C<T>[];",
        "let x: import(\"./a\").Foo<T>;",
        "let x: import(\"./a\")<T>;",
        "let x: import(\"./a\").Foo<T>[];",
        "let x: import(\"./a\")[];",
        // keyword types keep the reference's `.` fallback
        "let x: string.foo;",
        "let x: string.foo<T>;",
        "let x: intrinsic.foo;",
        "let x: intrinsic<T>;",
        "let x: Function.foo;",
        "let x: Function<T>;",
        "let x: function;",
        "let x: function[];",
        // operators keep their early return
        "let x: keyof T.foo;",
        "let x: typeof v.foo;",
        "let x: new () => number[];",
        // assertion and type-argument expressions outside the type grammar
        "let y = (a as B).c;",
        "let y = f<T>();",
        "let y = <T>expr;",
        "let f = <T,>(x) => x;",
        "let f = <T>(x: T) => x;",
        // automatic semicolon insertion and body-less signatures
        "let x = 1\nlet y = 2",
        "const a = b\n(function(){})()",
        "let a = 1, b = 2;",
        "let o = { a: 1, b: 2 };",
        "let o = { m(): number { return 1; } };",
        "type F = () => number;",
        "type F = () => { v: number };",
        "let f = (): number => 1;",
        "let f = (): { v: number } => ({ v: 1 });",
        "function f<T>(x: T): T { return x; }",
    ];
    for source in silent {
        let parsed = parse_arkts(source);
        assert_eq!(syntax_errors(&parsed), Vec::<String>::new(), "{source}");
        assert_eq!(parsed.green.text(), source, "{source}: lossless");
    }

    // Every legal `.foo` base, each with the reference's single refused-`.` report at the `.` (all
    // probed; `(number)`, `{ v: number }`, mapped, `[number]`, `[a: number]`, the template literal,
    // `A[]`, union, intersection, `"a"`, `this`, `void`, `null`, `true`, `false`, and the
    // parameterised `A<T>` / `A[K]`).
    let refused: &[(&str, u32)] = &[
        ("let x: (number).foo;", 15),
        ("let x: { v: number }.foo;", 20),
        ("let x: [{v:number}.foo];", 18),
        ("let x: [{ v: number }.foo];", 21),
        ("let x: { [K in keyof T]: T[K] }.foo;", 31),
        ("let x: [number].foo;", 15),
        ("let x: [a: number].foo;", 18),
        ("let x: `a${string}`.foo;", 19),
        ("let x: A[].foo;", 10),
        ("let x: (A | B).foo;", 14),
        ("let x: (A & B).foo;", 14),
        ("let x: \"a\".foo;", 10),
        ("let x: this.foo;", 11),
        ("let x: void.foo;", 11),
        ("let x: null.foo;", 11),
        ("let x: true.foo;", 11),
        ("let x: false.foo;", 12),
        ("let x: A<T>.foo;", 11),
        ("let x: A[K].foo;", 11),
    ];
    for (source, dot) in refused {
        assert_eq!(
            errors_of(source),
            vec![comma(*dot, dot + 1)],
            "{source}: reference 1005[{dot},{}), and nothing else",
            dot + 1
        );
    }

    for source in [
        "let x: { v: number }.foo;",
        "let x: { v: number }<T>;",
        "let x: [number].foo;",
        "let x: `a${string}`.foo;",
        "let x: (A)<T>;",
        "class C { m(): this<T> {} }",
        "let x: { v: number }.foo | number;",
        "let x: { v: number }. | number;",
    ] {
        assert_recovery_is_sound(source);
    }

    // The `as` cells keep the asserted type's own `A<T>` wrapper, so only losslessness and
    // determinism are asserted here (the diagnostics are in the cell-3 test).
    for source in [
        "let y = z as A<T>.foo;",
        "let y = z as import(\"./a\")<T><U>;",
        "let y = z as import(\"./a\").Foo<T>.foo;",
    ] {
        let parsed = parse_arkts(source);
        assert_eq!(parsed.green.text(), source, "{source}: lossless");
        let again = parse_arkts(source);
        assert_eq!(
            fingerprint(&parsed.green),
            fingerprint(&again.green),
            "{source}: deterministic CST"
        );
    }

    // Without a newline the missing separator is on the `let` itself and the reference reports the
    // same pair (`let a = 1 let b = 2;` → 1005[10,13) + 1005[14,15)).
    assert_eq!(
        errors_of("let a = 1 let b = 2;"),
        vec![comma(10, 13), comma(14, 15)],
        "reference: 1005[10,13) + 1005[14,15)"
    );

    // The ASI boundary of a declaration whose type ran away: the reference reports the separator
    // pair and keeps `let y = 1;` a statement (1005[13,14) + 1005[21,22) ';' expected.).
    assert_eq!(
        errors_of("let x: string<T>\nlet y = 1;"),
        vec![
            comma(13, 14),
            "LexTokenExpected 21..22 ';' expected.".to_string()
        ],
        "reference: 1005[13,14) ',' + 1005[21,22) ';' expected."
    );

    // ArkTS rejects `satisfies` by design (the reference's ETS grammar accepts it): the reference
    // answer is silent, and this stage's 2001 is the language-mode rule, not a recovery defect.
    for source in ["let y = z satisfies A;", "let y = { a: 1 } satisfies A;"] {
        assert_eq!(
            syntax_codes(source),
            vec![2001],
            "{source}: ArkTS mode rejects the operator (reference ETS: silent)"
        );
    }

    // The type-argument cell reports the reference's first two reports. The reference also has a
    // third, `1109[31,32)`, which this stage does not reproduce — pinned here so the divergence is
    // visible rather than mistaken for full agreement (`let x: Array<{ v: number }.foo>;` →
    // 1005[26,27) `'>' expected.` + 1005[30,31) `',' expected.` + 1109[31,32)).
    assert_eq!(
        errors_of("let x: Array<{ v: number }.foo>;"),
        vec![comma(26, 27), comma(30, 31)],
        "reference: 1005[26,27) + 1005[30,31) + 1109[31,32)"
    );
}

// --- damaged input, losslessness, determinism -----------------------------

/// The damaged declarator-junk corpus keeps every byte, keeps reporting, stays bounded, and parses
/// identically twice; the corpus-shape guard below pins that it really covers the damaged, legal and
/// recovery-boundary shapes it claims to.
#[test]
fn the_declarator_junk_corpus_is_lossless_deterministic_and_bounded() {
    let corpus = declarator_junk_corpus();
    assert!(corpus.len() >= 60, "the corpus has {} cells", corpus.len());
    for source in &corpus {
        assert!(
            source.is_ascii(),
            "the corpus is ASCII, so byte and UTF-16 offsets coincide: {source}"
        );
        assert_recovery_is_sound(source);
    }

    // Shape coverage: damaged heads with each follower kind, the legal neighbours, and the
    // statement-level controls.
    assert!(corpus.iter().any(|source| source.contains("[]];")));
    assert!(corpus.iter().any(|source| source.contains("function g()")));
    assert!(corpus.iter().any(|source| source.contains("class C")));
    assert!(corpus.contains(&".foo;"));
    assert!(corpus.contains(&"const value = #;"));
    assert!(corpus.contains(&"x ] y;"));
    for legal in [
        "let x: { v: number }[];",
        "let x: [number][] = [];",
        "let x: { v: number }[] = [];",
        "x[0] = 1;",
        "const a = [1, 2];",
    ] {
        assert!(
            corpus.contains(&legal),
            "the legal neighbour {legal} is in the corpus"
        );
        assert_eq!(
            published(legal),
            Vec::<String>::new(),
            "{legal}: a legal shape stays silent"
        );
    }

    // The invalid character is reported at the reference's own range: `£` is two UTF-8 bytes but
    // one UTF-16 code unit, and the reference's 1127[25,26) is the UTF-16 range of bytes 25..27.
    let parsed = parse_arkts("let x: { v: number }.foo £;");
    let invalid = parsed
        .errors
        .iter()
        .find(|error| error.kind == Some(SyntaxErrorKind::LexInvalidCharacter))
        .expect("the scanner reports the invalid character");
    assert_eq!(
        (
            u32::from(invalid.range.start()),
            u32::from(invalid.range.end())
        ),
        (25, 27),
        "bytes 25..27 = the reference's UTF-16 1127[25,26)"
    );

    // An abandoned annotation keeps its single report.
    assert_eq!(
        errors_of("let x: 1.foo;"),
        vec![comma(9, 12)],
        "the abandoned annotation is one report over the run"
    );
}

/// The statement-level controls (a shape the junk step does not govern) still match the reference,
/// codes and statement split.
#[test]
fn the_statement_level_recovery_controls_match_the_reference() {
    assert_eq!(
        published("const value = #;"),
        vec!["1127[14,15)".to_string()]
    );
    assert_eq!(items("const value = #;"), vec![(0, 16)]);
    assert_eq!(published("x ] y;"), vec!["1005[2,3)".to_string()]);
    assert_eq!(items("x ] y;"), vec![(0, 1), (4, 6)]);
    assert_recovery_is_sound("const value = #;");
    assert_recovery_is_sound("x ] y;");
}

/// A statement that *starts* with `.` is a different production and keeps its known divergence: the
/// reference reports TS 1128 `Declaration or statement expected.` on the dot (plus the shapes' own
/// reports), while this stage's statement list consumes it with the codes below. Pinning the
/// divergence with the reference value beside it keeps it visible instead of being mistaken for
/// coverage; the declarator-context controls live in the sections above.
#[test]
fn a_bare_dot_statement_keeps_its_documented_divergence() {
    let cases: &[BareDotRow] = &[
        (".foo;", &[], &[(0, 5)]),
        (". | number;", &["2001[2,3)"], &[(0, 1), (2, 11)]),
        (".foo )", &["1005[5,6)"], &[(0, 4)]),
        (".;", &["2001[1,2)"], &[(0, 2)]),
        (".}", &["2001[1,2)"], &[(0, 1)]),
    ];
    for (source, codes, split) in cases {
        assert_eq!(
            published(source),
            codes
                .iter()
                .map(|code| (*code).to_string())
                .collect::<Vec<_>>(),
            "{source}: the bare-dot statement's measured codes \
             (reference: TS 1128 on the dot plus the shape's own reports)"
        );
        assert_eq!(
            items(source),
            *split,
            "{source}: the measured statement split"
        );
        assert_recovery_is_sound(source);
    }
}

// --- the `MissingBrace` boundary ------------------------------------------

/// The recovery sites that share `MissingBrace` must keep the Rust-specific 2004: the reference
/// answers each of these missing-`{`/missing-`}` conditions with TS 1005, and none of them may
/// publish the body-open site's 1144. The block below also asserts the behavioural half: no probe
/// of those shapes ever publishes 1144.
#[test]
fn the_missing_brace_sites_keep_the_rust_specific_code() {
    for (source, range, message) in [
        (
            "type X = { a: number",
            (9u32, 20u32),
            "expected '}' after type literal",
        ),
        (
            "type X = { [K in T]: X",
            (9, 22),
            "expected '}' after mapped type",
        ),
        (
            "() => { let x = 1;",
            (6, 18),
            "expected '}' after arrow function body",
        ),
        (
            "let f = function () { let x = 1;",
            (20, 32),
            "expected '}' after function body",
        ),
        (
            "function f() {\n let x = 1;\nexport const y = 2;\n}",
            (13, 27),
            "expected '}' before end of file",
        ),
        (
            "type X = { a: number\nclass D {}",
            (9, 21),
            "expected '}' before following declaration",
        ),
        ("class A b", (9, 9), "expected '{'"),
        ("struct A b", (10, 10), "expected '{'"),
        (
            "struct A {\n build() {\n let x=1;\nexport const y = 2;\n }\n}",
            (20, 32),
            "expected '}' before end of file",
        ),
    ] {
        let expected = format!("MissingBrace {}..{} {message}", range.0, range.1);
        let parsed = parse_arkts(source);
        let missing: Vec<String> = syntax_errors(&parsed)
            .into_iter()
            .filter(|error| error.starts_with("MissingBrace"))
            .collect();
        assert_eq!(missing, vec![expected], "{source}");
        assert!(
            published_numbers(source).contains(&(2004, range.0, range.1)),
            "{source}: MissingBrace keeps 2004, got {:?}",
            published(source)
        );
        assert!(
            published_numbers(source)
                .iter()
                .all(|(code, _, _)| *code != 1144),
            "{source}: a missing-brace site must not publish 1144"
        );
    }

    // Block/component bodies that end at a module-only declaration and the pattern recoveries are
    // other kinds entirely — the audit is that **no** non-body-open cell publishes 1144.
    for source in [
        "{\n let x = 1;\nexport const y = 2;\n}",
        "struct A {\n build() {\n let x=1;\nexport const y = 2;\n }\n}",
        "class A {\n let x = 1;\nexport const y = 2;\n}",
        "let o = { a: 1;",
        "@Component\nstruct A {\n  build() {\n    let x = 1;\n",
        "module A {",
        "let { a = 1; = o;",
        "let [a = 1; = o;",
        "class A b",
        "struct A b",
    ] {
        assert!(
            published_numbers(source)
                .iter()
                .all(|(code, _, _)| *code != 1144),
            "{source}: only the body-open site may publish 1144, got {:?}",
            published(source)
        );
    }
}

// --- the divergences this recovery family still carries -------------------

/// The word operators `in`/`instanceof` and the arrow `=>` are read as statement starts, so the junk
/// run is handed to the statement list and one trailing report appears that the reference does not
/// have. Pinned so a future fix is visible.
#[test]
fn the_word_operators_in_a_junk_run_keep_their_extra_report() {
    assert_eq!(
        errors_of("let x: { v: number }.foo in 1;"),
        vec![
            comma(20, 21),
            comma(25, 27),
            "LexTokenExpected 28..29 ';' expected.".to_string()
        ],
        "reference: 1005[20,21) + 1005[25,27) ';' expected."
    );
    assert_eq!(
        errors_of("let x: { v: number }.foo instanceof 1;"),
        vec![
            comma(20, 21),
            comma(25, 35),
            "LexTokenExpected 36..37 ';' expected.".to_string()
        ],
        "reference: 1005[20,21) + 1005[25,35) ',' expected."
    );
    assert_eq!(
        errors_of("let x: { v: number }.foo => 1;"),
        vec![
            comma(20, 21),
            comma(25, 27),
            "VariableDeclarationExpected 28..29 Variable declaration expected.".to_string()
        ],
        "reference: 1005[20,21) + 1005[25,27) ';' expected."
    );
}

/// The body-open recovery's follow-up differs from the reference when the token that should have
/// opened the body is an argument list or a `satisfies` type: the run is re-parsed as a type-argument
/// group instead of the reference's call/arrow reading.
#[test]
fn the_body_open_run_keeps_its_documented_follow_up_divergence() {
    assert_eq!(
        published_numbers("class C { m(): this<T>() {} }"),
        vec![(1144, 19, 20), (1109, 23, 24), (1128, 28, 29)],
        "reference: 1144[19,20) + 1005[25,26) '=>' expected. + 1128[28,29)"
    );
    // ArkTS rejects `satisfies` first, so this cell is only reachable in that mode; the reference
    // (ETS) reports 1109[24,25) where this stage reports 1005[24,25).
    assert_eq!(
        published_numbers("let y = z satisfies A<T>.foo;"),
        vec![(2001, 10, 19), (1005, 24, 25)],
        "reference: 1005[10,19) + 1005[20,21) + 1005[21,22) + 1109[24,25)"
    );
}

/// The residual recovery cells, re-measured so the numbers cannot drift: the tuple-element recovery's
/// second report is one token away from the reference's, the return-type `.` refusal keeps the
/// type-level 1005 where the reference says 1144, and an optional member's body-open cell reports
/// the separator pair around the empty body.
#[test]
fn the_documented_residuals_keep_their_measured_reports() {
    assert_eq!(
        errors_of("let x: [{ v: number }<T>];"),
        vec![comma(21, 22), comma(23, 24)],
        "reference: 1005[21,22) + 1005[24,25) '(' expected."
    );
    assert_eq!(
        errors_of("function f(): { v: number }.foo {}"),
        vec![
            comma(27, 28),
            "LexTokenExpected 32..33 ';' expected.".to_string()
        ],
        "reference: 1144[27,28) + 1005[32,33)"
    );
    // Retired residual: `class OM { m?(): void {} }` used to parse as an
    // optional *property* whose `(…)` was re-read at statement level (1005 plus
    // two 1128). The optional callable member production now reads it as a
    // method with a question token, which is what the reference does: a DevEco
    // 26.0.0.821 probe through `tests/reference/syntax/typescript_syntax_oracle.js`
    // reports **zero** parse diagnostics for this source and for
    // `class OM { m?(x: number): void; m?(x: number): void {} }`. The cell is
    // therefore no longer a divergence and is asserted as clean.
    for source in [
        "class OM { m?(): void {} }",
        "class OM { m?(x: number): void; m?(x: number): void {} }",
    ] {
        assert_eq!(
            syntax_codes(source),
            Vec::<u32>::new(),
            "{source}: reference reports no parse diagnostics, got {:?}",
            errors_of(source)
        );
    }
}

// --- code identity --------------------------------------------------------

/// The published numbers this file claims, checked against the code table and the kind→code mapping
/// so a future table edit cannot silently change what these tests mean.
#[test]
fn the_claimed_diagnostic_numbers_are_the_references() {
    assert_eq!(DiagnosticCode::LexCommaExpected.number(), 1005);
    assert_eq!(DiagnosticCode::SyntaxExpressionExpected.number(), 1109);
    assert_eq!(DiagnosticCode::SyntaxDeclarationExpected.number(), 1128);
    assert_eq!(
        DiagnosticCode::SyntaxVariableDeclarationExpected.number(),
        1134
    );
    assert_eq!(
        DiagnosticCode::SyntaxBraceOrSemicolonExpected.number(),
        1144
    );
    // The line above is the only 1144: the missing-`{`/missing-`}` conditions (unclosed type
    // literal, mapped type, arrow body, class body, …), which the reference answers with TS 1005,
    // keep the Rust-specific missing-brace code and the shared `MissingBrace` kind.
    assert_eq!(DiagnosticCode::SyntaxMissingBrace.number(), 2004);
    assert_eq!(DiagnosticCode::SyntaxNestingTooDeep.number(), 2008);

    // Kind → code is the table's job, and the shared kind keeps its Rust-specific number.
    assert_eq!(
        code_for_kind(Some(SyntaxErrorKind::BraceOrSemicolonExpected)).number(),
        1144
    );
    assert_eq!(
        code_for_kind(Some(SyntaxErrorKind::MissingBrace)).number(),
        2004
    );
}

// --- recovery stays bounded ----------------------------------------------

/// The new recovery paths add no recursion of their own: the refused `<` group is handed to the
/// statement list, whose angle-bracket assertion chain is the *existing* nested construct (and is
/// bounded by the existing budget). A long run therefore stays lossless and deterministic, and the
/// budget still reports `Nesting is too deep.` exactly once instead of growing the stack with the
/// input.
#[test]
fn the_recovery_paths_stay_bounded_and_deterministic() {
    // Inside the budget: the reference's own pair — TS 1005 on the `<` and TS 1109 at the `;`.
    for count in [1usize, 8, 64, 100, 125] {
        let source = format!("let x: {{ v: number }}{};", "<T>".repeat(count));
        let parsed = parse_arkts(&source);
        assert_eq!(parsed.green.text(), source, "count {count}: lossless");
        let again = parse_arkts(&source);
        assert_eq!(
            fingerprint(&parsed.green),
            fingerprint(&again.green),
            "count {count}: deterministic CST"
        );
        let offset = u32::try_from(20 + 3 * count).expect("offset fits u32");
        assert_eq!(
            syntax_errors(&parsed),
            vec![comma(20, 21), expression_expected(offset, offset + 1)],
            "count {count}: reference 1005[20,21) + 1109[3n+20,3n+21)"
        );
        assert_eq!(
            count_kind(&parsed.green, SyntaxKind::GenericType),
            0,
            "count {count}: no fabricated arguments"
        );
    }

    // One past the budget, and far past it: lossless, deterministic, bounded reports, and the
    // budget's own single `Nesting is too deep.` for the assertion chain the statement list re-reads.
    for count in [126usize, 1024, 4096] {
        let source = format!("let x: {{ v: number }}{};", "<T>".repeat(count));
        let parsed = parse_arkts(&source);
        assert_eq!(parsed.green.text(), source, "count {count}: lossless");
        let again = parse_arkts(&source);
        assert_eq!(
            fingerprint(&parsed.green),
            fingerprint(&again.green),
            "count {count}: deterministic CST"
        );
        assert_eq!(
            parsed
                .errors
                .iter()
                .filter(|error| error.kind == Some(SyntaxErrorKind::NestingTooDeep))
                .count(),
            1,
            "count {count}: {:?}",
            syntax_errors(&parsed)
        );
        assert!(
            parsed.errors.len() <= 4,
            "count {count}: bounded reports, got {:?}",
            syntax_errors(&parsed)
        );
    }

    // The reference overflows its own stack on deeply nested parentheses; this stage reports the
    // budget once and stays lossless.
    let deep = format!("let y = {}1{};", "(".repeat(2000), ")".repeat(2000));
    assert_recovery_is_sound(&deep);
    assert_eq!(
        syntax_codes(&deep),
        vec![2008],
        "the reference overflows; this stage answers 2008 once"
    );
}
