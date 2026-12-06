//! `T[]` type-annotation parsing and lowering.
//!
//! `{ … }[]` must stay one annotation. `parse_type_atom`'s `TokenKind::LBrace`
//! arm once returned from inside the match instead of falling through to the
//! shared postfix loop, so the `[]` of `let x: { v: number }[];` was never
//! absorbed into the annotation. The enclosing statement or parameter list then
//! read the leftover brackets as a *sibling* `ArrayBindingPattern`: the
//! analysis layer counts binding-pattern children of a callable as required
//! parameters (`analysis::body::is_binding_kind`), so
//! `function f(n: number, o: { v: number }[]): void {}` gained a phantom third
//! parameter and every legal two-argument call reported a fabricated
//! `2554 "Expected 3 arguments, but got 2."`.
//!
//! The file covers the CST shape of every atom the suffix wraps, the lowered
//! body, the checker's arity and assignability reports, UTF-16 diagnostic
//! ranges, damaged-input recovery and the recursion budget for long suffix
//! chains. Expectations were verified against the reference TypeScript's
//! syntax and checker; where the reference has a diagnostic this stage does
//! not reproduce (the indexed-access rule 2537), the test says so explicitly
//! instead of pretending the stages agree.

use std::thread;

use arkts_lsp::analysis::body::{BodyMap, Pat, TypeRef};
use arkts_lsp::analysis::diagnostics::Diagnostic;
use arkts_lsp::analysis::ty::type_diagnostics;
use arkts_lsp::syntax::error::SyntaxErrorKind;
use arkts_lsp::syntax::{
    GreenElement, GreenNode, LanguageMode, ParseConfig, ParseOutput, SyntaxKind, parse,
    parse_with_config,
};
use arkts_lsp::text::Document;
use arkts_lsp_test_support::answers::described;
use arkts_lsp_test_support::parsing::count_kind;
use arkts_lsp_test_support::parsing::node_texts;
use arkts_lsp_test_support::parsing::parse_arkts;
use lsp_types::Position;

// The stack `std::thread::spawn` gives, and the one the server's worker pool
// uses; `tests/syntax/deep_nesting.rs` owns the budget contract, this file only checks
// that the postfix path stays inside it.
const WORKER_STACK_BYTES: usize = 2 * 1024 * 1024;

/// The array-parameter declaration shared by the checker tests. It is 51 bytes
/// long including its newline, so every call appended to it starts at byte 51
/// and on line 1.
const ARRAY_PARAM_DECL: &str = "function f(n: number, o: { v: number }[]): void {}\n";

// --- helpers -------------------------------------------------------------

// divergence: same signature as arkts_lsp_test_support::parsing::fingerprint, but the body means something the shared one must not.
/// Kind-and-text dump of the whole CST: two parses of the same source must
/// produce byte-identical results, which this compares as a string.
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
        out.push('\u{3}');
    }

    let mut out = String::new();
    walk(root, &mut out);
    out
}

// divergence: same signature as arkts_lsp_test_support::parsing::syntax_errors, but the body means something the shared one must not.
fn syntax_errors(parsed: &ParseOutput) -> Vec<String> {
    parsed
        .errors
        .iter()
        .map(|error| {
            format!(
                "{}..{} {:?} {:?}",
                u32::from(error.range.start()),
                u32::from(error.range.end()),
                error.kind,
                error.message
            )
        })
        .collect()
}

fn check_types(source: &str) -> Vec<Diagnostic> {
    type_diagnostics(&parse_arkts(source))
}

fn only_diagnostic(source: &str) -> Diagnostic {
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1, "{source}: {diagnostics:?}");
    diagnostics.into_iter().next().expect("one diagnostic")
}

/// Byte offset of the innermost `number` in the generated nested-literal source
/// `let x: { p: { p: … number … } }`, one `{ p: ` per level.
fn error_start(depth: usize) -> usize {
    7 + 5 * depth
}

/// The crate's own line index turns a byte offset into the UTF-16 position an
/// LSP client sees. Non-BMP characters are 4 UTF-8 bytes but 2 UTF-16 units,
/// so a byte-offset assertion alone cannot catch a range that is UTF-8
/// correct and UTF-16 wrong.
fn utf16_position(source: &str, byte_offset: u32) -> Position {
    let document = Document::new("file:///utf16/Index.ets", 1, source.to_string());
    document
        .line_index()
        .position(source, text_size::TextSize::new(byte_offset))
}

/// Parse `source`, assert losslessness and a clean parse, then return it.
fn clean_parse(source: &str) -> ParseOutput {
    let parsed = parse_arkts(source);
    assert_eq!(parsed.green.text(), source, "{source}: lossless");
    assert_eq!(syntax_errors(&parsed), Vec::<String>::new(), "{source}");
    parsed
}

/// A source with a clean parse, no `ArrayBindingPattern`, and the given
/// `ArrayType` spans.
fn assert_clean_array_annotations(source: &str, expected_array_types: &[&str]) {
    let parsed = parse_arkts(source);
    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert_eq!(syntax_errors(&parsed), Vec::<String>::new(), "{source}");
    assert!(
        node_texts(&parsed.green, SyntaxKind::ArrayBindingPattern).is_empty(),
        "{source} must not contain an array binding pattern"
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ArrayType),
        expected_array_types,
        "{source}"
    );
}

// --- CST shape -----------------------------------------------------------

/// The reported reproduction: the annotation holds the array suffix, the
/// parameter list holds exactly two parameters, and the parse is diagnostic
/// free.
#[test]
fn type_literal_array_annotation_is_one_array_type() {
    let source = "function f(n: number, o: { v: number }[]): void {}";
    let parsed = parse_arkts(source);

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert!(
        parsed.errors.is_empty(),
        "the reference parse is silent: {:?}",
        syntax_errors(&parsed)
    );
    assert_eq!(
        count_kind(&parsed.green, SyntaxKind::ArrayBindingPattern),
        0,
        "the `[]` suffix must not become a sibling binding pattern"
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ArrayType),
        vec!["{ v: number }[]".to_string()],
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::TypeLiteral),
        vec!["{ v: number }".to_string()],
    );
    // Exactly two parameter bindings: the phantom third one is gone.
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BindingIdentifier),
        vec!["n".to_string(), "o".to_string()],
    );
    // The annotation is a single node whose child is the `ArrayType`, i.e. the
    // brackets belong to the type and not to the declaration that follows.
    let annotations = node_texts(&parsed.green, SyntaxKind::TypeAnnotation);
    assert!(
        annotations.iter().any(|text| text == ": { v: number }[]"),
        "{annotations:?}"
    );

    // Determinism and the "exactly one diagnostic-free parse" contract: a
    // second parse of the same text is byte-identical, and the default grammar
    // (`parse`) is the ArkTS one.
    let again = parse_arkts(source);
    assert_eq!(fingerprint(&parsed.green), fingerprint(&again.green));
    assert_eq!(syntax_errors(&parsed), syntax_errors(&again));
    let default = parse(source);
    assert_eq!(fingerprint(&parsed.green), fingerprint(&default.green));
    assert_eq!(syntax_errors(&default), Vec::<String>::new());
}

/// Every shape the reference parses with the suffix wrapped around the atom,
/// including the ones that shared the same early-`return` defect (tuple,
/// template literal and import types) and the mapped-type dispatch.
#[test]
fn array_and_index_suffixes_wrap_every_non_array_atom() {
    let cases: &[(&str, &[&str])] = &[
        ("let x: {}[];", &["{}[]"]),
        ("let x: { }[];", &["{ }[]"]),
        ("let x: { v: number }[];", &["{ v: number }[]"]),
        ("let x: { v: number } [];", &["{ v: number } []"]),
        ("let x: { v: number }[] | number;", &["{ v: number }[]"]),
        (
            "let x: { v: number }[][];",
            &["{ v: number }[][]", "{ v: number }[]"],
        ),
        (
            "let x: { v: nested }[][][];",
            &[
                "{ v: nested }[][][]",
                "{ v: nested }[][]",
                "{ v: nested }[]",
            ],
        ),
        ("let x: [number][];", &["[number][]"]),
        ("let x: [string, number][];", &["[string, number][]"]),
        ("let x: `a${string}`[];", &["`a${string}`[]"]),
        ("let x: import(\"./a\").Foo[];", &["import(\"./a\").Foo[]"]),
        (
            "type M = { [K in keyof T]: T[K] }[];",
            &["{ [K in keyof T]: T[K] }[]"],
        ),
    ];
    for (source, expected) in cases {
        assert_clean_array_annotations(source, expected);
    }

    // The `[K]` form is an indexed access, not an array, and its index is a
    // full type in the reference (`IndexedAccessType(TypeLiteral, NumberKeyword)`).
    let indexed = "let x: { v: number }[number];";
    let parsed = parse_arkts(indexed);
    assert_eq!(syntax_errors(&parsed), Vec::<String>::new());
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::IndexedAccessType),
        vec!["{ v: number }[number]".to_string()],
    );
    assert_eq!(
        count_kind(&parsed.green, SyntaxKind::ArrayBindingPattern),
        0
    );

    // A nested literal keeps both annotations independent.
    let nested = "let x: { v: { w: number }[] }[];";
    assert_clean_array_annotations(nested, &["{ v: { w: number }[] }[]", "{ w: number }[]"]);

    // The two positions where a wrong wrap would be least visible: the check
    // type of a conditional type and a generic argument. Both are silent in
    // the reference, and the `[]` / `[K]` discrimination must survive inside
    // them.
    let conditional = parse_arkts("type C<T> = T extends { v: number }[] ? 1 : 0;");
    assert_eq!(syntax_errors(&conditional), Vec::<String>::new());
    assert_eq!(
        node_texts(&conditional.green, SyntaxKind::ConditionalType),
        vec!["T extends { v: number }[] ? 1 : 0".to_string()],
    );
    assert_eq!(
        node_texts(&conditional.green, SyntaxKind::ArrayType),
        vec!["{ v: number }[]".to_string()],
        "the check type must keep the suffix; `? 1 : 0` must not be swallowed"
    );
    assert_eq!(
        count_kind(&conditional.green, SyntaxKind::IndexedAccessType),
        0
    );

    let conditional_index = parse_arkts("type C2<T> = T extends { v: number }[number] ? 1 : 0;");
    assert_eq!(syntax_errors(&conditional_index), Vec::<String>::new());
    assert_eq!(
        node_texts(&conditional_index.green, SyntaxKind::IndexedAccessType),
        vec!["{ v: number }[number]".to_string()],
    );
    assert_eq!(
        count_kind(&conditional_index.green, SyntaxKind::ArrayType),
        0
    );

    let generic = parse_arkts("type D = Array<{ v: number }[]>;");
    assert_eq!(syntax_errors(&generic), Vec::<String>::new());
    assert_eq!(
        node_texts(&generic.green, SyntaxKind::GenericType),
        vec!["Array<{ v: number }[]>".to_string()],
    );
    assert_eq!(
        node_texts(&generic.green, SyntaxKind::ArrayType),
        vec!["{ v: number }[]".to_string()],
    );

    let generic_index = parse_arkts("type D2 = Array<{ v: number }[number]>;");
    assert_eq!(syntax_errors(&generic_index), Vec::<String>::new());
    assert_eq!(
        node_texts(&generic_index.green, SyntaxKind::IndexedAccessType),
        vec!["{ v: number }[number]".to_string()],
    );
    assert_eq!(count_kind(&generic_index.green, SyntaxKind::ArrayType), 0);

    // The spaced spelling is shape-identical, including the indexed form.
    let spaced_index = parse_arkts("let y2: { v: number } [number];");
    assert_eq!(syntax_errors(&spaced_index), Vec::<String>::new());
    assert_eq!(
        node_texts(&spaced_index.green, SyntaxKind::IndexedAccessType),
        vec!["{ v: number } [number]".to_string()],
    );
    assert_eq!(count_kind(&spaced_index.green, SyntaxKind::ArrayType), 0);
    assert_eq!(
        count_kind(&spaced_index.green, SyntaxKind::ArrayBindingPattern),
        0
    );
}

/// The mapped-type arm must reach the same postfix loop: the reference is
/// silent for `type M = { [K in keyof T]: T[K] }[];` and wraps the `MappedType`
/// in an `ArrayType`.
#[test]
fn mapped_type_postfix_matches_the_reference() {
    let source = "type M = { [K in keyof T]: T[K] }[];";
    assert_clean_array_annotations(source, &["{ [K in keyof T]: T[K] }[]"]);
    let parsed = parse_arkts(source);
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::MappedType),
        vec!["{ [K in keyof T]: T[K] }".to_string()],
    );
    // The predicate must still pick the mapped body, not the type-literal one.
    assert_eq!(count_kind(&parsed.green, SyntaxKind::TypeLiteral), 0);

    // Without the suffix the atom is unchanged (no regression to the dispatch).
    let plain = parse_arkts("type M = { [K in keyof T]: T[K] };");
    assert_eq!(syntax_errors(&plain), Vec::<String>::new());
    assert!(node_texts(&plain.green, SyntaxKind::ArrayType).is_empty());
}

/// A suffix on a `return` type or inside a constructor type is reached through
/// a different atom path; both must still wrap the literal.
#[test]
fn early_return_atoms_keep_the_reference_shape() {
    let ctor = clean_parse("let x: new () => number [];");
    assert_eq!(
        node_texts(&ctor.green, SyntaxKind::ConstructorType),
        vec!["new () => number []".to_string()],
    );
    assert_eq!(
        node_texts(&ctor.green, SyntaxKind::ArrayType),
        vec!["number []".to_string()],
    );
    assert_eq!(count_kind(&ctor.green, SyntaxKind::ArrayBindingPattern), 0);

    // `new () => { v: number }[]`: the suffix belongs to the *return* type,
    // which the `LBrace` atom now also absorbs.
    let ctor_literal = clean_parse("let x: new () => { v: number }[];");
    assert_eq!(
        node_texts(&ctor_literal.green, SyntaxKind::ArrayType),
        vec!["{ v: number }[]".to_string()],
    );
    assert_eq!(
        count_kind(&ctor_literal.green, SyntaxKind::ArrayBindingPattern),
        0
    );

    // `keyof`/`typeof` parse *above* the postfix loop, so the suffix binds to
    // the operand: `keyof T[][]` is `TypeOperator > ArrayType(ArrayType(T))`
    // and `typeof y[]` is `ArrayType(TypeQuery(typeof y))`.
    let keyof = clean_parse("let x: keyof T[][];");
    assert_eq!(
        node_texts(&keyof.green, SyntaxKind::TypeOperator),
        vec!["keyof T[][]".to_string()],
    );
    assert_eq!(
        node_texts(&keyof.green, SyntaxKind::ArrayType),
        vec!["T[][]".to_string(), "T[]".to_string()],
    );

    let type_of = clean_parse("let x: typeof y[];");
    assert_eq!(
        node_texts(&type_of.green, SyntaxKind::TypeOperator),
        vec!["typeof y[]".to_string()],
    );
    assert_eq!(
        node_texts(&type_of.green, SyntaxKind::ArrayType),
        vec!["y[]".to_string()],
    );

    // `infer V[]` is a syntax error in the reference too (1005 `',' expected.`
    // on the `[`, offset 14..15).
    let infer = parse_arkts("let x: infer V[];");
    assert_eq!(
        syntax_errors(&infer),
        vec!["14..15 Some(LexCommaExpected) \"',' expected.\"".to_string()],
    );
    assert_eq!(
        node_texts(&infer.green, SyntaxKind::InferType),
        vec!["infer V".to_string()],
    );
}

// --- type stage ----------------------------------------------------------

/// The phantom parameter produced a fabricated `2554 "Expected 3 arguments,
/// but got 2."`. The reference reports the *declared* arity (2) only when the
/// call really is short, so both polarities are pinned here.
#[test]
fn array_typed_parameters_check_like_the_reference() {
    let declaration = ARRAY_PARAM_DECL;

    // True positives that the defect used to break: both are silent.
    assert_eq!(
        check_types(&format!("{declaration}f(1, [{{ v: 1 }}]);")),
        vec![]
    );
    assert_eq!(check_types(&format!("{declaration}f(1, []);")), vec![]);

    // The inverse still reports: a genuinely short call, an argument that is
    // not an array, and a wrong element type.
    assert_eq!(
        described(&check_types(&format!("{declaration}f(1);"))),
        vec!["2554 51..55 Expected 2 arguments, but got 1."],
        "the reference anchors the arity report on `f(1)` and counts 2 parameters"
    );
    assert_eq!(
        described(&check_types(&format!("{declaration}f(1, 2);"))),
        vec![
            "2345 56..57 Argument of type 'number' is not assignable to parameter of type '{ v: number; }[]'."
        ],
    );
    assert_eq!(
        described(&check_types(&format!("{declaration}f(1, [2]);"))),
        vec!["2322 57..58 Type 'number' is not assignable to type '{ v: number; }'."],
    );
    assert_eq!(
        described(&check_types(&format!("{declaration}f(1, [{{w:1}}]);"))),
        vec![
            "2322 58..61 Type '{ w: number; }' is not assignable to type '{ v: number; }'.\n  Object literal may only specify known properties, and 'w' does not exist in type '{ v: number; }'."
        ],
    );

    // Each report also carries the exact LSP line/character range, and the
    // range still slices to the expression the reference anchors on.
    let expected: &[(&str, u32, Position, Position, &str)] = &[
        (
            "f(1);",
            2554,
            Position {
                line: 1,
                character: 0,
            },
            Position {
                line: 1,
                character: 4,
            },
            "f(1)",
        ),
        (
            "f(1, 2);",
            2345,
            Position {
                line: 1,
                character: 5,
            },
            Position {
                line: 1,
                character: 6,
            },
            "2",
        ),
        (
            "f(1, [2]);",
            2322,
            Position {
                line: 1,
                character: 6,
            },
            Position {
                line: 1,
                character: 7,
            },
            "2",
        ),
        (
            "f(1, [{w:1}]);",
            2322,
            Position {
                line: 1,
                character: 7,
            },
            Position {
                line: 1,
                character: 10,
            },
            "w:1",
        ),
    ];
    for (call, code, start, end, anchor) in expected {
        let source = format!("{ARRAY_PARAM_DECL}{call}");
        let diagnostic = only_diagnostic(&source);
        assert_eq!(diagnostic.code.number(), *code, "{call}");
        assert_eq!(
            utf16_position(&source, u32::from(diagnostic.range.start())),
            *start,
            "{call}"
        );
        assert_eq!(
            utf16_position(&source, u32::from(diagnostic.range.end())),
            *end,
            "{call}"
        );
        assert_eq!(
            &source[u32::from(diagnostic.range.start()) as usize
                ..u32::from(diagnostic.range.end()) as usize],
            *anchor,
            "{call}: the range must slice to the anchored source text"
        );
    }
}

/// Non-parameter positions the reference accepts without a diagnostic.
#[test]
fn array_annotations_outside_a_parameter_list_stay_clean() {
    let cases: &[&str] = &[
        "let x: { v: number }[] = [{ v: 1 }];",
        "let y: { v: number } [] = [];",
        "const y: { v: number }[] = [];",
        "class C { f: { v: number }[] = []; }",
        "function g(): { v: number }[] { return []; }",
        "let h: (o: { v: number }[]) => void = (o) => {};",
        "let g: Array<{ v: number }[]> = [];",
        "let u: { v: number }[] | number = 1;",
        "function g2(o: { v: { w: number }[] }[]): void {}\ng2([{ v: [] }]);",
        "let x2: { list: { v: number }[] } = { list: [] };",
        "function h2(o?: { v: number }[]): void {}\nh2();",
        "function r(...o: { v: number }[][]): void {}\nr();",
        "function p(a: { x: number }[], b: { y: number }[]): void {}\np([], []);",
        "function ga<T>(xs: T[]): void {}\nga<{ v: number }>([]);",
        "let t: [{ v: number }[], number] = [[], 1];",
        // An optional tuple element and a parenthesised constructor type are
        // further surfaces where the suffix must stay part of the annotation.
        "let ot: [{ v: number }[]?] = [];",
        "let ca: (new () => number)[] = [];",
    ];
    for source in cases {
        let parsed = parse_arkts(source);
        assert_eq!(parsed.green.text(), *source, "lossless");
        assert_eq!(syntax_errors(&parsed), Vec::<String>::new(), "{source}");
        assert_eq!(
            check_types(source),
            vec![],
            "{source} must be quiet like the reference"
        );
        assert!(
            !node_texts(&parsed.green, SyntaxKind::ArrayType).is_empty(),
            "{source} must keep the array annotation"
        );
        assert_eq!(
            count_kind(&parsed.green, SyntaxKind::ArrayBindingPattern),
            0,
            "{source}"
        );
    }

    // The indexed-access form parses like the reference
    // (`IndexedAccessType(TypeLiteral, NumberKeyword)`) but its checker rule is
    // **not** implemented: the reference reports 2537
    // `Type '{ v: number; }' has no matching index signature for type 'number'.`
    // at character 21 of `let i: { v: number }[number];`, while this stage is
    // silent. That is a pre-existing checker gap, so the test pins the syntax
    // shape and records the missing diagnostic.
    let indexed = "let i: { v: number }[number];";
    assert_eq!(syntax_errors(&parse_arkts(indexed)), Vec::<String>::new());
    assert_eq!(
        node_texts(&parse_arkts(indexed).green, SyntaxKind::IndexedAccessType),
        vec!["{ v: number }[number]".to_string()],
    );
    assert_eq!(
        check_types(indexed),
        vec![],
        "2537 index-signature checking is still unimplemented (reference: char 21)"
    );
}

/// Every callable and declaration surface a `{ … }`, tuple, template-literal or
/// `import(…)` type can be followed by a suffix in: each is silent like the
/// reference, keeps the suffix out of the binder, and never fabricates an
/// arity report (2554/2555).
#[test]
fn array_suffixes_do_not_fabricate_arity_reports() {
    let cases: &[&str] = &[
        // callable surfaces
        "class C { m(o: { v: number }[]): void {} }\nnew C().m([{v:1}]);",
        "class D { constructor(o: { v: number }[]) {} }\nnew D([{v:1}]);",
        "const g = (o: { v: number }[]) => {};\ng([{v:1}]);",
        "class S { set s(o: { v: number }[]) {} }\nnew S().s = [{v:1}];",
        "function tp(this: { v: number }[], o: number): void {}",
        "function r(...o: { v: number }[][]): void {}\nr();",
        "function op(o?: { v: number }[]): void {}\nop();",
        "function ft(o: [number][]): void {}\nft([[1]]);",
        "function ftp(o: `a${string}`[]): void {}\nftp(['a']);",
        "function fm<T>(o: { [K in keyof T]: T[K] }[]): void {}\nfm<{a:number}>([{a:1}]);",
        "function nl(o: { v: { w: number }[] }[]): void {}\nnl([{v:[]}]);",
        "function ff(o: (() => number)[]): void {}\nff([() => 1]);",
        "function fp(o: ({ v: number })[]): void {}\nfp([{v:1}]);",
        "function fu(o: ({ v: number } | number)[]): void {}\nfu([1]);",
        "function fl(o: 1[]): void {}\nfl([1]);",
        // declaration surfaces
        "interface I { [k: string]: { v: number }[]; }\nconst i: I = { a: [] };",
        "function isV(o: unknown): o is { v: number }[] { return true; }",
        "function ga<T extends { v: number }[]>(o: T): void {}\nga([{v:1}]);",
        "function gb<T>(o: T): void {}\ngb<{ v: number }[]>([]);",
        "type X<T> = T extends { v: number }[] ? 1 : 0;\nconst x: X<{v:number}[]> = 1;",
        "type Y<T> = T extends (infer V)[] ? V : never;\nconst y: Y<number[]> = 1;",
        "let nf: (o: { v: number }[]) => void = (o) => {};",
        "class F { f: { v: number }[] = []; }",
        "let v: { v: number }[] = [];",
        "let xs: { v: number }[][] = [];\nfor (const o of xs) { o.length; }",
        "let t: [{ v: number }[], number] = [[], 1];",
        "type M<T> = { [K in keyof T]: T[K] }[];\nconst m: M<{a:number}> = [{a:1}];",
        "let x: `a${string}`[] = [];",
        "let rt: readonly number[] = [];",
    ];
    for source in cases {
        let parsed = clean_parse(source);
        assert_eq!(
            count_kind(&parsed.green, SyntaxKind::ArrayBindingPattern),
            0,
            "{source}: the suffix must not become a sibling binding pattern"
        );
        assert_eq!(
            check_types(source),
            vec![],
            "{source} must be quiet like the reference"
        );
    }

    // The destructuring form legitimately binds one `ArrayBindingPattern`
    // (`[a, b]`); the annotation must not add a second one or a phantom
    // parameter on top of it.
    let destructured = "const [a, b]: { v: number }[][] = [[], []];";
    let parsed = clean_parse(destructured);
    assert_eq!(
        count_kind(&parsed.green, SyntaxKind::ArrayBindingPattern),
        1,
        "only the destructuring pattern, never the annotation suffix"
    );
    assert_eq!(check_types(destructured), vec![]);
}

/// Suffix absorption in default parameters, nested literals and the
/// indexed-access spelling a `let`/assignment/return/argument context can hit.
#[test]
fn suffix_absorption_in_default_parameters_and_indexed_access() {
    let cases: &[&str] = &[
        "function f(n: number, o: { v: { w: number } }[]): void {}\nf(1, [{ v: { w: 1 } }]);",
        "function f(n: number, o: { v: { w: number }[] }[]): void {}\nf(1, [{ v: [] }]);",
        "function f(n: number, o: { v: number }[][]): void {}\nf(1, [[], []]);",
        "function f(n: number, o: { v: number }[][][]): void {}\nf(1, [[[]]]);",
        "function f(n: number, o: { v: number } []): void {}\nf(1, []);",
        "function f(n: number, o: { v: number }[] = []): void {}\nf(1);",
        "function f(o: { v: number }[] = []): void {}\nf();",
    ];
    for source in cases {
        let parsed = clean_parse(source);
        assert_eq!(
            count_kind(&parsed.green, SyntaxKind::ArrayBindingPattern),
            0,
            "{source}"
        );
        assert_eq!(check_types(source), vec![], "{source}");
    }

    // The suffix wraps the import type (`ArrayType(ImportType)`), and no
    // leftover bracket reaches the binder.
    let imported = clean_parse("let x: import(\"./a\").Foo[] = [];");
    assert_eq!(
        node_texts(&imported.green, SyntaxKind::ArrayType),
        vec!["import(\"./a\").Foo[]".to_string()],
    );
    assert_eq!(
        node_texts(&imported.green, SyntaxKind::ImportType),
        vec!["import(\"./a\").Foo".to_string()],
    );

    // The indexed-access spelling in a parameter stays an `IndexedAccessType`
    // and never an array.
    let indexed = "function f(n: number, o: { v: number }[number]): void {}\nf(1, 2);";
    let parsed = clean_parse(indexed);
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::IndexedAccessType),
        vec!["{ v: number }[number]".to_string()],
    );
    assert_eq!(count_kind(&parsed.green, SyntaxKind::ArrayType), 0);
    assert_eq!(
        count_kind(&parsed.green, SyntaxKind::ArrayBindingPattern),
        0
    );
}

/// The same defect is visible one stage earlier: the CST must hold one
/// `ArrayType` (not a sibling `ArrayBindingPattern`), and the lowered body must
/// hold exactly two parameters whose second annotation is an array of the
/// object literal.
#[test]
fn array_parameter_annotations_lower_to_array_of_object() {
    let source = format!("{ARRAY_PARAM_DECL}f(1, []);");
    let parsed = clean_parse(&source);

    assert_eq!(
        count_kind(&parsed.green, SyntaxKind::ArrayBindingPattern),
        0
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::BindingIdentifier),
        vec!["n".to_string(), "o".to_string()],
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ArrayType),
        vec!["{ v: number }[]".to_string()],
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::TypeAnnotation),
        vec![
            ": number".to_string(),
            ": { v: number }[]".to_string(),
            ": number".to_string(),
            ": void".to_string(),
        ],
    );

    let map = BodyMap::lower(&parsed);
    assert_eq!(
        map.defs().len(),
        1,
        "only `function f` owns a top-level body"
    );
    let def = &map.defs()[0];
    assert_eq!(
        def.body.params.len(),
        2,
        "the phantom third parameter is gone"
    );
    let pat_names: Vec<String> = def
        .body
        .params
        .iter()
        .map(|param| {
            let range = def.source_map.pat_range(param.pat).expect("pat range");
            source[u32::from(range.start()) as usize..u32::from(range.end()) as usize].to_string()
        })
        .collect();
    assert_eq!(pat_names, vec!["n".to_string(), "o".to_string()]);

    // The second parameter's annotation lowered to `{ v: number }[]`, i.e. the
    // binder saw an array of the object literal and not a bare binding pattern.
    let Pat::Bind { ty: Some(ty), .. } = &def.body.patterns[1] else {
        panic!(
            "the second parameter must be a plain binding: {:?}",
            def.body.patterns[1]
        );
    };
    let TypeRef::Array(inner) = &def.body.type_refs[ty.index()] else {
        panic!(
            "the annotation must lower to Array: {:?}",
            def.body.type_refs
        );
    };
    let TypeRef::Object { props, .. } = &def.body.type_refs[inner.index()] else {
        panic!(
            "the array element must lower to Object: {:?}",
            def.body.type_refs
        );
    };
    assert_eq!(props.len(), 1);
    assert_eq!(props[0].0.as_deref(), Some("v"));
    assert!(matches!(
        &def.body.type_refs[props[0].1.index()],
        TypeRef::Name(name) if name.as_ref() == "number"
    ));
    let annotation_range = def
        .source_map
        .type_ref_range(*ty)
        .expect("annotation range");
    assert_eq!(
        &source[u32::from(annotation_range.start()) as usize
            ..u32::from(annotation_range.end()) as usize],
        "{ v: number }[]",
    );
}

// --- language modes ------------------------------------------------------

/// The same source under the three grammar inputs. ArkTS and TypeScript are
/// silent; JavaScript keeps the existing
/// "TypeScript type syntax is not available in JavaScript" report — the fix
/// must not make the array suffix a way to smuggle type syntax into JS.
#[test]
fn language_modes_keep_the_javascript_type_syntax_report() {
    let source = "function f(o: { v: number }[]): void {}";

    for config in [ParseConfig::arkts(), ParseConfig::typescript()] {
        let parsed = parse_with_config(source, config);
        assert_eq!(parsed.green.text(), source, "lossless");
        assert_eq!(syntax_errors(&parsed), Vec::<String>::new());
        assert_eq!(
            node_texts(&parsed.green, SyntaxKind::ArrayType),
            vec!["{ v: number }[]".to_string()],
        );
    }

    let javascript = parse_with_config(source, ParseConfig::javascript());
    assert_eq!(javascript.green.text(), source, "lossless");
    // One report per type annotation: the parameter colon, the member colon
    // and the return-type colon.
    assert_eq!(
        syntax_errors(&javascript),
        vec![
            "12..13 Some(UnexpectedToken) \"TypeScript type syntax is not available in JavaScript\"",
            "17..18 Some(UnexpectedToken) \"TypeScript type syntax is not available in JavaScript\"",
            "30..31 Some(UnexpectedToken) \"TypeScript type syntax is not available in JavaScript\"",
        ],
        "JavaScript must keep reporting type syntax"
    );
    // The suffix is still absorbed, so the report is the only difference.
    assert_eq!(
        node_texts(&javascript.green, SyntaxKind::ArrayType),
        vec!["{ v: number }[]".to_string()],
    );

    // The default grammar is ArkTS, which is the mode `parse` uses.
    assert_eq!(ParseConfig::default().language_mode, LanguageMode::ArkTs);
}

// --- UTF-16 ranges -------------------------------------------------------

/// Non-BMP characters are 4 UTF-8 bytes but 2 UTF-16 units, so a range behind
/// one proves the conversion. The reference reports 2322 at character 42 for
/// the emoji binding, 2322 at character 27 for the script binding and 2345 at
/// character 58 for the emoji call — all three match the positions asserted
/// here.
#[test]
fn diagnostic_ranges_behind_non_bmp_characters_are_utf16() {
    let cases: &[(&str, u32, u32, u32, &str, Position, Position)] = &[
        (
            "const s = \"\u{1F600}\"; let x: { v: number }[] = [1];",
            2322,
            44,
            45,
            "1",
            Position {
                line: 0,
                character: 42,
            },
            Position {
                line: 0,
                character: 43,
            },
        ),
        (
            "let \u{1D4B3}: { v: number }[] = [1];",
            2322,
            29,
            30,
            "1",
            Position {
                line: 0,
                character: 27,
            },
            Position {
                line: 0,
                character: 28,
            },
        ),
        (
            "const s = \"\u{1F600}\"; function q(o: { v: number }[]): void {} q(1);",
            2345,
            60,
            61,
            "1",
            Position {
                line: 0,
                character: 58,
            },
            Position {
                line: 0,
                character: 59,
            },
        ),
    ];
    for (source, code, start, end, anchor, start_position, end_position) in cases {
        let diagnostics = check_types(source);
        assert_eq!(diagnostics.len(), 1, "{source}: {diagnostics:?}");
        let diagnostic = &diagnostics[0];
        assert_eq!(diagnostic.code.number(), *code, "{source}");
        assert_eq!(
            (
                u32::from(diagnostic.range.start()),
                u32::from(diagnostic.range.end())
            ),
            (*start, *end),
            "{source}: byte range"
        );
        assert_eq!(utf16_position(source, *start), *start_position, "{source}");
        assert_eq!(utf16_position(source, *end), *end_position, "{source}");
        // The anchor still slices to the offending expression, so the byte
        // range is not merely shifted consistently.
        assert_eq!(
            &source[*start as usize..*end as usize],
            *anchor,
            "{source}: the diagnostic must anchor on the argument"
        );
    }

    // An arity report behind a non-BMP prefix: the byte range is 69..73 while
    // the LSP range is `line 1 character 16..20`.
    let source = format!("{ARRAY_PARAM_DECL}const s = \"\u{1F600}\"; f(1);");
    let diagnostic = only_diagnostic(&source);
    assert_eq!(diagnostic.code.number(), 2554);
    assert_eq!(u32::from(diagnostic.range.start()), 69);
    assert_eq!(
        utf16_position(&source, 69),
        Position {
            line: 1,
            character: 16,
        }
    );
    assert_eq!(
        utf16_position(&source, 73),
        Position {
            line: 1,
            character: 20,
        }
    );

    // A non-BMP prefix before a *clean* annotation must not shift anything
    // either: the recorded module item range starts on `function`.
    let source = "const s = \"\u{1F600}\"; function q(o: { v: number }[]): void {}";
    let parsed = parse_arkts(source);
    assert_eq!(syntax_errors(&parsed), Vec::<String>::new());
    let function = parsed
        .module
        .items
        .iter()
        .find(|item| item.name.as_deref() == Some("q"))
        .expect("the function item is recorded");
    let start = u32::from(function.range.start());
    assert_eq!(&source[start as usize..start as usize + 8], "function");
    assert_eq!(
        utf16_position(source, start),
        Position {
            line: 0,
            character: 16,
        },
        "`const s = \"\u{1F600}\"; ` is 16 UTF-16 units over 18 bytes"
    );
}

// --- recovery ------------------------------------------------------------

/// Damaged input must not panic, must stay lossless, and must be deterministic.
/// The reference reports the same `']' expected.` position (TS 1005) for the
/// two unclosed-suffix cases, and an abandoned suffix keeps its `Error` node
/// so the reconstruction stays lossless.
#[test]
fn damaged_array_suffixes_recover_losslessly_and_deterministically() {
    // (source, exact syntax errors)
    let cases: &[(&str, &[&str])] = &[
        (
            "let x: { v: number }[;",
            &["21..22 Some(UnexpectedToken) \"expected ']'\""],
        ),
        (
            "let x: { v: number }[",
            &["21..21 Some(UnexpectedToken) \"expected ']'\""],
        ),
        ("let x: { v: number }[]", &[]),
        ("let x: { v: number }[[ ]];", &[]),
    ];
    for (source, expected) in cases {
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
        assert_eq!(
            check_types(source),
            vec![],
            "{source}: a damaged type must not add a type diagnostic"
        );
    }

    // The type-literal recovery paths keep working: an abandoned literal, a
    // junk member and a missing `}` still report and still reconstruct.
    // (`let x: { [] }[];` is parse-clean in the reference — its CST holds an
    // index-signature member — and only the reference checker reports `1096`
    // "An index signature must have exactly one parameter." at 9..11; this
    // stage abandons the member key to the enclosing statement instead.)
    let damaged: &[(&str, bool)] = &[
        ("function f(o: { v: number }[]: void {}", true),
        ("type T = { [K ]; };", false),
        ("type T = { x {} };", true),
        ("type T = { x: number;", true),
        ("let x: { [] }[];", true),
    ];
    for (source, errors_expected) in damaged {
        let parsed = parse_arkts(source);
        assert_eq!(parsed.green.text(), *source, "{source}: lossless");
        assert_eq!(
            !parsed.errors.is_empty(),
            *errors_expected,
            "{source}: {:?}",
            syntax_errors(&parsed)
        );
        assert_eq!(
            fingerprint(&parsed.green),
            fingerprint(&parse_arkts(source).green),
            "{source}: deterministic CST"
        );
    }

    // The two shapes whose report is closer to the reference: one diagnostic
    // instead of three, anchored on the bracket the reference also anchors on.
    let semi = parse_arkts("let x: { v: number }[;");
    assert_eq!(semi.errors.len(), 1, "{:?}", syntax_errors(&semi));
    let open = parse_arkts("let x: { v: number }[");
    assert_eq!(open.errors.len(), 1, "{:?}", syntax_errors(&open));

    // An abandoned suffix keeps its `Error` node so the source reconstructs.
    for source in ["let x: { v: number }[;", "let x: { v: number }["] {
        assert!(
            count_kind(&parse_arkts(source).green, SyntaxKind::Error) > 0,
            "{source}: the abandoned suffix must keep its Error node"
        );
    }
}

/// A wider damaged-input corpus: lossless reconstruction, exact recovery
/// reports, deterministic trees, and no fabricated parameter for a damaged
/// argument list.
#[test]
fn damaged_array_suffix_corpus_reports_exactly() {
    // (source, exact syntax errors)
    let cases: &[(&str, &[&str])] = &[
        (
            "let x: { v: number }[;",
            &["21..22 Some(UnexpectedToken) \"expected ']'\""],
        ),
        (
            "let x: { v: number }[",
            &["21..21 Some(UnexpectedToken) \"expected ']'\""],
        ),
        ("let x: { v: number }[];", &[]),
        ("let x: { v: number }[[ ]];", &[]),
        // The `]` is the junk the declarator list reports itself, and the `;`
        // after it is the list terminator, so this is the reference's single
        // report (1005 `[22,23)`).
        (
            "let x: { v: number }[]];",
            &["22..23 Some(LexCommaExpected) \"',' expected.\""],
        ),
        ("let x: { v: number };", &[]),
        ("type T = { p: number }[]", &[]),
        (
            "type T = { p: number }[;",
            &["23..24 Some(UnexpectedToken) \"expected ']'\""],
        ),
        (
            "type T = { [K in keyof T]: T[K] }[;",
            &["34..35 Some(UnexpectedToken) \"expected ']'\""],
        ),
        (
            "let x: [number][;",
            &["16..17 Some(UnexpectedToken) \"expected ']'\""],
        ),
        ("let x: [number][];", &[]),
        (
            "let x: `a${string}`[;",
            &["20..21 Some(UnexpectedToken) \"expected ']'\""],
        ),
        ("let x: `a${string}`[];", &[]),
        (
            "let x: import(\"./a\").Foo[;",
            &["25..26 Some(UnexpectedToken) \"expected ']'\""],
        ),
        (
            "let x: { v: { w: number }[] }[;",
            &["30..31 Some(UnexpectedToken) \"expected ']'\""],
        ),
        (
            "let x: { v: number }[] = ;",
            &["25..26 Some(ExpressionExpected) \"Expression expected.\""],
        ),
        (
            // `void` in the parameter-name recovery position is a
            // reserved word and now carries the reference's TS 1359 instead of
            // being swallowed as an unnamed recovery parameter; the two
            // `1005`s are the pre-existing continue-the-list reports (the
            // reference has the `[29,30)` one plus its own `')' expected.` at
            // `[38,38)`, measured with the committed ETS-restricted driver).
            "function f(o: { v: number }[]: void {}",
            &[
                "29..30 Some(LexCommaExpected) \"',' expected.\"",
                "31..35 Some(IdentifierExpected) \"Identifier expected. 'void' is a reserved word that cannot be used here.\"",
                "36..37 Some(LexCommaExpected) \"',' expected.\"",
                "38..38 Some(LexTokenExpected) \"')' expected.\"",
            ],
        ),
        (
            "function f(o: { v: number }[): void {}",
            &["28..29 Some(UnexpectedToken) \"expected ']'\""],
        ),
        (
            "{ [K in keyof T]: T[K] }[]",
            &[
                "14..15 Some(LexCommaExpected) \"',' expected.\"",
                "16..17 Some(LexTokenExpected) \"';' expected.\"",
            ],
        ),
        (
            "function f(o: { v: number }[]): void {}\nf(1, [);",
            &["46..47 Some(ExpressionOrCommaExpected) \"Expression or comma expected.\""],
        ),
        (
            "let x: { v: number }[K",
            &["22..22 Some(UnexpectedToken) \"expected ']'\""],
        ),
    ];
    for (source, expected) in cases {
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

    // The checker must never see a *phantom* parameter in a damaged suffix
    // either. `f(1, [)` really is two arguments against a one-parameter
    // declaration, so the one arity report it earns counts the declared
    // parameter (1), not a fabricated one.
    let damaged_call = "function f(o: { v: number }[]): void {}\nf(1, [);";
    assert_eq!(
        described(&check_types(damaged_call)),
        vec!["2554 45..46 Expected 1 arguments, but got 2."],
        "the damaged `[` is an argument, not a phantom parameter"
    );

    // `[]` after an unclosed literal is still an `ArrayType`.
    let dangling = parse_arkts("let x: { v: number }[[ ]];");
    assert_eq!(
        count_kind(&dangling.green, SyntaxKind::ArrayBindingPattern),
        0
    );

    // The three recovery anchors.
    let abandoned = parse_arkts("type T = { [K keyof U] }; const after = 1;");
    assert_eq!(
        syntax_errors(&abandoned),
        vec![
            "14..19 Some(LexTokenExpected) \"']' expected.\"".to_string(),
            "20..21 Some(LexTokenExpected) \"';' expected.\"".to_string(),
            "21..22 Some(LexTokenExpected) \"';' expected.\"".to_string(),
            "23..24 Some(DeclarationExpected) \"Declaration or statement expected.\"".to_string(),
        ],
    );
    assert_eq!(
        abandoned.green.text(),
        "type T = { [K keyof U] }; const after = 1;"
    );

    let junk = parse_arkts("type T = { x {} };");
    assert_eq!(
        syntax_errors(&junk),
        vec![
            "11..12 Some(PropertyOrSignatureExpected) \"Property or signature expected.\""
                .to_string(),
            "13..14 Some(LexCommaExpected) \"';' expected.\"".to_string(),
            "16..17 Some(DeclarationExpected) \"Declaration or statement expected.\"".to_string(),
        ],
    );

    let unclosed = parse_arkts("type T = { x: number;");
    assert_eq!(
        syntax_errors(&unclosed),
        vec!["9..21 Some(MissingBrace) \"expected '}' after type literal\"".to_string()],
    );
}

// --- recursion budget ----------------------------------------------------

/// `{ v: number }` followed by 200 `[]` suffixes builds 200 nested
/// `ArrayType`s through the postfix *loop*, so it charges the recursion budget
/// once — not 200 times — and must report no `NestingTooDeep`, no stack
/// overflow and no text loss, on the 2 MiB worker stack as well as the test
/// stack.
#[test]
fn two_hundred_array_suffixes_stay_iterative_and_within_budget() {
    let source = format!("let x: {{ v: number }}{};", "[]".repeat(200));
    let parse_on_worker_stack = {
        let source = source.clone();
        thread::Builder::new()
            .stack_size(WORKER_STACK_BYTES)
            .spawn(move || parse_arkts(&source))
            .expect("spawn parser thread")
            .join()
            .expect("the parser must return, not abort")
    };
    let parsed = parse_arkts(&source);
    assert_eq!(parsed.errors.len(), parse_on_worker_stack.errors.len());
    assert_eq!(syntax_errors(&parsed), Vec::<String>::new());
    assert_eq!(parsed.green.text(), source, "lossless");
    assert_eq!(count_kind(&parsed.green, SyntaxKind::ArrayType), 200);
    assert_eq!(
        count_kind(&parsed.green, SyntaxKind::ArrayBindingPattern),
        0
    );
    assert_eq!(
        fingerprint(&parsed.green),
        fingerprint(&parse_on_worker_stack.green),
        "the worker-stack parse must be identical"
    );

    // The same inside a parameter list, where the phantom-parameter defect
    // used to appear, plus a call that the checker must accept.
    let call = "function f(o: { v: number }[][][]) : void {}\nf([[]]);";
    let parsed = parse_arkts(call);
    assert_eq!(syntax_errors(&parsed), Vec::<String>::new());
    assert_eq!(count_kind(&parsed.green, SyntaxKind::ArrayType), 3);
    assert_eq!(
        described(&check_types(call)),
        Vec::<String>::new(),
        "three array suffixes are still one parameter"
    );

    // A single budget unit is charged, matching the treatment of other atoms:
    // the same source with a `string` base parses identically deep.
    let baseline = parse_arkts(&format!("let x: string{};", "[]".repeat(200)));
    assert_eq!(syntax_errors(&baseline), Vec::<String>::new());
    assert_eq!(count_kind(&baseline.green, SyntaxKind::ArrayType), 200);
}

/// Chained suffixes are consumed by the postfix *loop*, so hundreds of them
/// must neither overflow the stack nor charge the recursion budget, while
/// nested type literals (which do recurse through `parse_type_bp`) must hit the
/// budget exactly once at the boundary and not cascade.
#[test]
fn deep_suffix_chains_are_iterative_and_charge_the_nesting_budget_once() {
    // 400 `[]` suffixes: one atom, one budget unit, 400 nested ArrayTypes.
    let arrays = format!("let x: {{ v: number }}{};", "[]".repeat(400));
    let parsed = clean_parse(&arrays);
    assert_eq!(count_kind(&parsed.green, SyntaxKind::ArrayType), 400);
    assert_eq!(
        count_kind(&parsed.green, SyntaxKind::ArrayBindingPattern),
        0
    );
    assert_eq!(
        fingerprint(&parsed.green),
        fingerprint(&parse_arkts(&arrays).green),
        "the 400-suffix parse must be deterministic"
    );

    // 400 `[K]` suffixes: same contract through the indexed-access arm.
    let indexed = format!("let x: T{};", "[K]".repeat(400));
    let parsed_indexed = clean_parse(&indexed);
    assert_eq!(
        count_kind(&parsed_indexed.green, SyntaxKind::IndexedAccessType),
        400
    );

    // Interleaved `[K][]` halves.
    let mixed = format!("let x: {{ v: number }}{};", "[K][]".repeat(200));
    let parsed_mixed = clean_parse(&mixed);
    assert_eq!(
        count_kind(&parsed_mixed.green, SyntaxKind::IndexedAccessType),
        200
    );
    assert_eq!(count_kind(&parsed_mixed.green, SyntaxKind::ArrayType), 200);

    // The same 400-suffix input on the server's worker stack.
    let worker = {
        let source = arrays.clone();
        thread::Builder::new()
            .stack_size(WORKER_STACK_BYTES)
            .spawn(move || parse_arkts(&source))
            .expect("spawn parser thread")
            .join()
            .expect("the parser must return, not abort")
    };
    assert_eq!(
        fingerprint(&worker.green),
        fingerprint(&parsed.green),
        "the worker-stack parse must be identical"
    );

    // Nested type literals: find the clean boundary and assert the budget
    // fires exactly once one level past it (never more, never zero).
    let literal = |depth: usize| {
        format!(
            "let x: {}number{};",
            "{ p: ".repeat(depth),
            " }".repeat(depth)
        )
    };
    let clean_at = |depth: usize| parse_arkts(&literal(depth)).errors.is_empty();
    let mut low = 1usize;
    let mut high = 256usize;
    assert!(
        !clean_at(high),
        "256 nested literals must exceed the budget"
    );
    while high - low > 1 {
        let middle = (low + high) / 2;
        if clean_at(middle) {
            low = middle;
        } else {
            high = middle;
        }
    }
    assert!(
        (32..=200).contains(&low),
        "the literal boundary must stay in a plausible band, got {low}"
    );
    let over = literal(low + 1);
    let parsed_over = parse_arkts(&over);
    let errors = syntax_errors(&parsed_over);
    assert_eq!(errors.len(), 1, "the budget must fire once, got {errors:?}");
    assert_eq!(
        errors[0],
        format!(
            "{}..{} Some(NestingTooDeep) \"Nesting is too deep.\"",
            error_start(low + 1),
            error_start(low + 1) + 6
        ),
        "the depth report anchors on the innermost type atom"
    );
    assert_eq!(
        &over[error_start(low + 1)..error_start(low + 1) + 6],
        "number",
    );
    assert!(matches!(
        parsed_over.errors[0].kind,
        Some(SyntaxErrorKind::NestingTooDeep)
    ));
    assert_eq!(parsed_over.green.text(), over, "lossless past the budget");

    // A suffix chain hangs off the deepest literal that still parses: the
    // suffix itself must not spend the last budget unit.
    let deep_with_suffix = format!(
        "let x: {}{};",
        "{ p: ".repeat(low),
        format!("number{}{}", " }".repeat(low - 1), " }").replace("}", "}[]")
    );
    let parsed = parse_arkts(&deep_with_suffix);
    assert_eq!(
        parsed.errors.len(),
        syntax_errors(&parsed).len(),
        "no duplicate reporting"
    );
    assert_eq!(parsed.green.text(), deep_with_suffix, "lossless");
}

// --- residual divergences ------------------------------------------------

/// Two shape divergences pinned against the reference: this stage's postfix
/// loop has no line-break guard, so a `[]` on the next line is absorbed
/// instead of starting a new expression statement, and an abandoned `{ [] }`
/// member key reports a syntax error where the reference parses an
/// `IndexSignature` and reports semantic 1096.
#[test]
fn postfix_shape_divergences_are_pinned() {
    for source in ["let x: [number]\n[];", "let x: { v: number }\n[];"] {
        let parsed = clean_parse(source);
        assert_eq!(
            count_kind(&parsed.green, SyntaxKind::ArrayType),
            1,
            "{source}: the suffix is absorbed across the newline"
        );
    }

    assert_eq!(
        syntax_errors(&parse_arkts("let x: { [] }[];")),
        vec!["10..11 Some(UnexpectedToken) \"expected type literal member key\"".to_string()],
        "the reference parses an `IndexSignature` member here and reports 1096 at [9,11]"
    );
}
