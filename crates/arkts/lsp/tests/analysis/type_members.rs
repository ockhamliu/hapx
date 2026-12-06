//! Unit tests for the type-body duplicate-member rules (gap plan §7 item 10,
//! "N2 跟进"): interface bodies and type literals report the reference's
//! TS 2300 / TS 2717, while an expression object literal's own member list
//! stays untouched (a method's return-type literal is a type body like any
//! other).
//!
//! Every case drives the real pipeline entry point,
//! [`arkts_lsp::analysis::type_members::duplicate_member_diagnostics`] over the
//! CST produced by [`arkts_lsp::syntax::parse`], and asserts code, message and
//! the exact byte range (plus the source slice at that range, so offset
//! arithmetic cannot drift silently). The reference behaviour behind each
//! rule is recorded in the module docs of `analysis::type_members` together
//! with the read-only DevEco probe commands and raw records.

use arkts_lsp::analysis::diagnostics::{Diagnostic, DiagnosticCode, finalize};
use arkts_lsp::analysis::type_members::{COVERAGE, duplicate_member_diagnostics};
use arkts_lsp::syntax::parse;
use arkts_lsp::text::TextRange;

/// Diagnostics exactly as the pipeline emits them (deduplicated and sorted by
/// range, code and message), so index-based assertions see a stable order.
fn run(source: &str) -> Vec<Diagnostic> {
    let parsed = parse(source);
    finalize(duplicate_member_diagnostics(source, &parsed.green))
}

/// Assert one diagnostic's code, message and exact byte range, and that the
/// source slice at that range is `expected_text`.
fn assert_diagnostic(
    source: &str,
    diagnostic: &Diagnostic,
    code: DiagnosticCode,
    message: &str,
    range: (u32, u32),
    expected_text: &str,
) {
    assert_eq!(diagnostic.code, code, "code for {message:?}");
    assert_eq!(diagnostic.message, message, "message");
    assert_eq!(
        diagnostic.range,
        TextRange::new(range.0.into(), range.1.into()),
        "range for {message:?}"
    );
    assert_eq!(
        &source[range.0 as usize..range.1 as usize],
        expected_text,
        "range must point at {expected_text:?}"
    );
}

fn duplicate_name(name: &str) -> String {
    format!("Duplicate identifier '{name}'.")
}

fn type_mismatch(name: &str, first: &str, here: &str) -> String {
    format!(
        "Subsequent property declarations must have the same type.  \
         Property '{name}' must be of type '{first}', but here has type '{here}'."
    )
}

fn summary(diagnostics: &[Diagnostic]) -> Vec<(u32, u32, u32, String)> {
    diagnostics
        .iter()
        .map(|diagnostic| {
            (
                u32::from(diagnostic.range.start()),
                u32::from(diagnostic.range.end()),
                diagnostic.code.number(),
                diagnostic.message.clone(),
            )
        })
        .collect()
}

// --- the blessed reference case ------------------------------------------

#[test]
fn blessed_interface_duplicate_reproduces_the_reference_records() {
    // Exactly the source of the committed oracle case `obj-duplicate-prop`
    // (`tests/reference/types/type_cases.json`); the expected records are its blessed
    // result in `tests/reference/types/type_baseline.json` (2300 anchored on *both*
    // member names, 2717 on the second).
    let source = "interface P { x: number; x: string; }";
    let diagnostics = run(source);
    assert_eq!(diagnostics.len(), 3, "{:?}", summary(&diagnostics));
    assert_diagnostic(
        source,
        &diagnostics[0],
        DiagnosticCode::DeclarationDuplicateTypeMember,
        &duplicate_name("x"),
        (14, 15),
        "x",
    );
    assert_diagnostic(
        source,
        &diagnostics[1],
        DiagnosticCode::DeclarationDuplicateTypeMember,
        &duplicate_name("x"),
        (25, 26),
        "x",
    );
    assert_diagnostic(
        source,
        &diagnostics[2],
        DiagnosticCode::TypeSubsequentPropertyMismatch,
        &type_mismatch("x", "number", "string"),
        (25, 26),
        "x",
    );
    // The reference code numbers travel with the variants.
    assert_eq!(diagnostics[0].code.number(), 2300);
    assert_eq!(diagnostics[2].code.number(), 2717);
}

#[test]
fn the_same_source_without_the_trailing_semicolon_is_identical() {
    let with = run("interface I { x: number; x: string }\n");
    let without = run("interface I { x: number; x: string; }\n");
    assert_eq!(summary(&with), summary(&without));
    assert_eq!(with.len(), 3, "{:?}", summary(&with));
}

// --- member counts and type comparison ------------------------------------

#[test]
fn three_members_anchor_every_name_and_compare_against_the_first() {
    let source = "interface I { x: number; x: string; x: boolean }\n";
    let diagnostics = run(source);
    // 2300 on all three names; 2717 on each later declaration, always against
    // the *first* declaration's type (`number`), never the previous one.
    let expected = vec![
        (14, 15, 2300, duplicate_name("x")),
        (25, 26, 2300, duplicate_name("x")),
        (25, 26, 2717, type_mismatch("x", "number", "string")),
        (36, 37, 2300, duplicate_name("x")),
        (36, 37, 2717, type_mismatch("x", "number", "boolean")),
    ];
    assert_eq!(summary(&diagnostics), expected);
    assert_diagnostic(
        source,
        &diagnostics[4],
        DiagnosticCode::TypeSubsequentPropertyMismatch,
        &type_mismatch("x", "number", "boolean"),
        (36, 37),
        "x",
    );
}

#[test]
fn a_later_member_matching_the_first_type_reports_only_the_name() {
    let source = "interface I { x: number; x: string; x: number }\n";
    let diagnostics = run(source);
    assert_eq!(
        summary(&diagnostics),
        vec![
            (14, 15, 2300, duplicate_name("x")),
            (25, 26, 2300, duplicate_name("x")),
            (25, 26, 2717, type_mismatch("x", "number", "string")),
            (36, 37, 2300, duplicate_name("x")),
        ],
        "the third declaration repeats the first type, so 2717 stays silent"
    );
}

#[test]
fn equal_types_report_only_the_duplicate_name() {
    for source in [
        "interface I { x: number; x: number }\n",
        "interface I { x: Foo; x: Foo }\n",
        "interface I { x: number[]; x: number[] }\n",
        "interface I { x: any; x: any }\n",
    ] {
        let diagnostics = run(source);
        assert_eq!(diagnostics.len(), 2, "{source:?}: {diagnostics:?}");
        assert!(
            diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code == DiagnosticCode::DeclarationDuplicateTypeMember),
            "{source:?}: no 2717 for identical types"
        );
    }
}

#[test]
fn keyword_types_are_compared_and_arrays_keep_their_suffix() {
    // Distinct keywords are distinct types.
    let source = "interface I { x: any; x: number }\n";
    let diagnostics = run(source);
    assert_eq!(diagnostics.len(), 3, "{:?}", summary(&diagnostics));
    assert_eq!(
        diagnostics[2].message,
        type_mismatch("x", "any", "number"),
        "{}",
        diagnostics[2].message
    );

    let source = "interface I { x: null; x: undefined }\n";
    let diagnostics = run(source);
    assert_eq!(diagnostics.len(), 3, "{:?}", summary(&diagnostics));
    assert_eq!(
        diagnostics[2].message,
        type_mismatch("x", "null", "undefined")
    );

    // `number[]` renders as `number[]`, so the array suffixes are compared
    // verbatim; a differing element type is a differing type.
    let source = "interface I { x: number[]; x: string[] }\n";
    let diagnostics = run(source);
    assert_eq!(
        summary(&diagnostics),
        vec![
            (14, 15, 2300, duplicate_name("x")),
            (27, 28, 2300, duplicate_name("x")),
            (27, 28, 2717, type_mismatch("x", "number[]", "string[]")),
        ]
    );
}

// --- the false-positive guards --------------------------------------------

#[test]
fn a_type_alias_with_the_same_denotation_never_produces_a_type_report() {
    // Types are compared, not text. Both declarations denote
    // `number`, so the reference reports 2300 ×2 and no 2717 — a text-only
    // comparison would fabricate one here.
    let source = "type A = number;\ninterface I { x: A; x: number }\n";
    let diagnostics = run(source);
    assert_eq!(
        summary(&diagnostics),
        vec![
            (31, 32, 2300, duplicate_name("x")),
            (37, 38, 2300, duplicate_name("x")),
        ],
        "alias vs keyword must not fabricate 2717"
    );

    let source = "type A = number;\ntype B = number;\ninterface I { x: A; x: B }\n";
    let diagnostics = run(source);
    assert_eq!(diagnostics.len(), 2, "{:?}", summary(&diagnostics));
}

#[test]
fn annotations_whose_rendering_differs_from_their_text_are_name_only() {
    // Each pair below denotes different types in the reference, but its
    // rendered type text is not the written annotation, so 2717 is skipped
    // and only the (exact) 2300 pair is reported.
    for source in [
        "interface I { x: Array<number>; x: string }\n",
        "interface I { x: { a: number }; x: string }\n",
        "interface I { x: number | string; x: string }\n",
        "interface I { x: (number); x: string }\n",
        "interface I { x: 'a'; x: string }\n",
        "interface I { x: number; x: Number }\n",
        "interface I { x: () => void; x: () => number }\n",
        "interface I { x: [number, string]; x: [string, number] }\n",
        "interface I { x: number []; x: string[] }\n",
    ] {
        let diagnostics = run(source);
        assert_eq!(
            diagnostics.len(),
            2,
            "{source:?} must keep its exact 2300 pair and skip 2717: {:?}",
            summary(&diagnostics)
        );
        assert!(
            diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code.number() == 2300),
            "{source:?}"
        );
    }
}

#[test]
fn optional_members_keep_the_name_report_and_skip_the_type_report() {
    // A later optional declaration renders as `string | undefined`, so the
    // reference's 2717 text cannot be reproduced from the annotation alone;
    // the exact 2300 pair is still reported. The reference additionally
    // reports 2687 on both names (not implemented).
    for source in [
        "interface I { x: number; x?: string }\n",
        "interface I { x?: number; x: string }\n",
    ] {
        let diagnostics = run(source);
        // The second `x` moves one byte right once the first declaration
        // carries the `?` marker.
        let second = if source.starts_with("interface I { x?:") {
            26
        } else {
            25
        };
        assert_eq!(
            summary(&diagnostics),
            vec![
                (14, 15, 2300, duplicate_name("x")),
                (second, second + 1, 2300, duplicate_name("x")),
            ],
            "{source:?}"
        );
    }
}

#[test]
fn reference_and_inline_object_annotations_stay_name_only() {
    let source = "interface I { x: Foo; x: string }\n";
    let diagnostics = run(source);
    assert_eq!(diagnostics.len(), 2, "{:?}", summary(&diagnostics));

    // A nested type literal inside the first member's annotation is checked
    // on its own, and the outer member pair stays name-only.
    let source = "interface I { a: { b: number; b: string } }\n";
    let diagnostics = run(source);
    assert_eq!(
        summary(&diagnostics),
        vec![
            (19, 20, 2300, duplicate_name("b")),
            (30, 31, 2300, duplicate_name("b")),
            (30, 31, 2717, type_mismatch("b", "number", "string")),
        ]
    );
}

// --- member kinds ---------------------------------------------------------

#[test]
fn method_overloads_stay_silent() {
    for source in [
        "interface I { x(): void; x(): void }\n",
        "interface I { x(): void; x(a: number): void }\n",
        "interface I { new (): Object; new (): Object }\n",
        "interface I { (): void; (): void }\n",
    ] {
        assert!(
            run(source).is_empty(),
            "{source:?} must stay silent (overloads): {:?}",
            summary(&run(source))
        );
    }
}

#[test]
fn a_property_first_group_anchors_every_member_including_callables() {
    // Probe: `x: number; x(): void` -> 2300 ×2 and no 2717; the same holds
    // when the later member is an accessor.
    for source in [
        "interface I { x: number; x(): void }\n",
        "interface I { x: number; get x(): number }\n",
    ] {
        let diagnostics = run(source);
        let second = source.rfind('x').expect("second x") as u32;
        assert_eq!(
            summary(&diagnostics),
            vec![
                (14, 15, 2300, duplicate_name("x")),
                (second, second + 1, 2300, duplicate_name("x")),
            ],
            "{source:?}"
        );
    }

    // A property plus a whole accessor pair: the reference anchors 2300 on all
    // three names (the doubled first report is deduplicated by `finalize`).
    let source = "interface I { x: number; get x(): number; set x(v: number) }\n";
    let diagnostics = run(source);
    assert_eq!(
        summary(&diagnostics),
        vec![
            (14, 15, 2300, duplicate_name("x")),
            (29, 30, 2300, duplicate_name("x")),
            (46, 47, 2300, duplicate_name("x")),
        ]
    );
}

#[test]
fn callable_first_groups_are_deliberately_left_open() {
    // Probe-confirmed reference output for these shapes (documented as
    // uncovered): `x(): void; x: number` -> 2717 only, rendering the method
    // as `() => void`; `get x(): number; get x(): string` -> 2300 ×2. This
    // module stays silent rather than fabricating a report; the coverage list
    // records it.
    for source in [
        "interface I { x(): void; x: number }\n",
        "interface I { get x(): number; get x(): string }\n",
    ] {
        assert!(run(source).is_empty(), "{source:?}");
    }

    // The accessor pair is one property and is silent in the reference too.
    assert!(run("interface I { get x(): number; set x(v: number) }\n").is_empty());
}

#[test]
fn index_signatures_are_not_property_members() {
    for source in [
        "interface I { [k: string]: number; [k: string]: string }\n",
        "type T = { [k: string]: number; [k: string]: string };\n",
    ] {
        assert!(
            run(source).is_empty(),
            "{source:?} reports 2374 in the reference, not 2300/2717"
        );
    }
}

// --- type literals and containers -----------------------------------------

#[test]
fn type_literal_bodies_report_the_same_rules() {
    let source = "type T = { a: number; a: string };\n";
    let diagnostics = run(source);
    assert_eq!(
        summary(&diagnostics),
        vec![
            (11, 12, 2300, duplicate_name("a")),
            (22, 23, 2300, duplicate_name("a")),
            (22, 23, 2717, type_mismatch("a", "number", "string")),
        ]
    );
}

#[test]
fn type_literals_are_visited_in_every_annotation_position() {
    // Inline parameter annotation, class field annotation, generic type
    // argument, and a type literal nested in another type literal.
    for (source, expected) in [
        (
            "function f(x: { a: number; a: string }): void {}\n",
            vec![(16, 17), (27, 28)],
        ),
        (
            "class C { f: { a: number; a: string }; }\n",
            vec![(15, 16), (26, 27)],
        ),
        (
            "interface I { a: Box<{ p: number; p: string }> }\n",
            vec![(23, 24), (34, 35)],
        ),
        (
            "type T = { a: { b: number; b: string } };\n",
            vec![(16, 17), (27, 28)],
        ),
    ] {
        let diagnostics = run(source);
        assert_eq!(
            diagnostics.len(),
            3,
            "{source:?}: {:?}",
            summary(&diagnostics)
        );
        assert_eq!(
            (
                u32::from(diagnostics[0].range.start()),
                u32::from(diagnostics[1].range.start())
            ),
            (expected[0].0, expected[1].0),
            "{source:?}"
        );
        assert_eq!(diagnostics[2].code.number(), 2717, "{source:?}");
    }
}

#[test]
fn containers_and_members_nest() {
    // A namespace body, a generic interface, a function body, and members
    // spelled with a `readonly` modifier.
    let source = "namespace N { interface I { x: number; x: string } }\n";
    let diagnostics = run(source);
    assert_eq!(diagnostics.len(), 3, "{:?}", summary(&diagnostics));
    assert_eq!(
        (
            u32::from(diagnostics[0].range.start()),
            u32::from(diagnostics[1].range.start())
        ),
        (28, 39)
    );

    let source = "interface I<T> { x: T; x: string }\n";
    let diagnostics = run(source);
    assert_eq!(
        summary(&diagnostics),
        vec![
            (17, 18, 2300, duplicate_name("x")),
            (23, 24, 2300, duplicate_name("x")),
        ],
        "`T` is not a keyword type, so 2717 is skipped"
    );

    let source = "function f() { interface I { x: number; x: string } }\n";
    assert_eq!(run(source).len(), 3, "{:?}", summary(&run(source)));

    let source = "interface I { readonly x: number; readonly x: string }\n";
    let diagnostics = run(source);
    assert_eq!(
        summary(&diagnostics),
        vec![
            (23, 24, 2300, duplicate_name("x")),
            (43, 44, 2300, duplicate_name("x")),
            (43, 44, 2717, type_mismatch("x", "number", "string")),
        ]
    );

    // `declare`/`export` on the declaration itself do not change the rule.
    for source in [
        "declare interface I { x: number; x: string }\n",
        "export interface I { x: number; x: string }\n",
    ] {
        assert_eq!(run(source).len(), 3, "{source:?}");
    }
}

#[test]
fn a_member_named_readonly_is_a_name_not_a_modifier() {
    // the parser keeps `readonly` a member *name* before `:`, `?`
    // and `(`, so the duplicate rules must see it. Reference records (DevEco
    // 26.0.0.821, `tests/reference/types/type_oracle.js`,
    // `interface I { readonly: number; readonly: string }`): 2300 at both
    // names and 2717 on the later one.
    let source = "interface I { readonly: number; readonly: string }\n";
    assert_eq!(
        summary(&run(source)),
        vec![
            (14, 22, 2300, duplicate_name("readonly")),
            (32, 40, 2300, duplicate_name("readonly")),
            (32, 40, 2717, type_mismatch("readonly", "number", "string")),
        ]
    );

    // A lone member named `readonly` is one member, not a modifier with no
    // name: no duplicate, whatever the head shape.
    for source in [
        "interface I { readonly: number }\n",
        "interface I { readonly?: number }\n",
        "interface I { readonly(): void }\n",
        "type T = { readonly: number; other?: string };\n",
    ] {
        assert!(
            run(source).is_empty(),
            "{source:?}: {:?}",
            summary(&run(source))
        );
    }
}

#[test]
fn a_peeled_member_modifier_keeps_the_member_in_the_duplicate_rules() {
    // the reader used to read the peeled modifier word as the
    // member's name, fail the head check and drop the whole member, so these
    // groups went silent. Reference records (committed
    // `tests/reference/types/type_oracle.js` over the customized TypeScript 4.9.5,
    // `compilerSha256` a5edb97f…): `in`/`export` report TS 1070 on the
    // modifier plus 2300 on both member names; `async` reports TS 1070 only,
    // because both members are methods of one overload group.
    let source = "interface I { in k: number; k: number; }\n";
    assert_eq!(
        summary(&run(source)),
        vec![
            (17, 18, 2300, duplicate_name("k")),
            (28, 29, 2300, duplicate_name("k")),
        ]
    );

    let source = "interface I { export m: number; m: number; }\n";
    assert_eq!(
        summary(&run(source)),
        vec![
            (21, 22, 2300, duplicate_name("m")),
            (32, 33, 2300, duplicate_name("m")),
        ]
    );

    // `accessor` is the one word the reference does *not* peel in a type body
    // (it reads an unannotated member named `accessor` and reports TS 1005 on
    // the member behind it), but the two `j` properties are still one
    // duplicate group and the reader reaches it at the reference's own ranges.
    // The record comes from a one-off probe over the same compiler because the
    // committed type oracle skips a case whose parse phase is not clean.
    let source = "interface I { accessor j: number; j: number; }\n";
    assert_eq!(
        summary(&run(source)),
        vec![
            (23, 24, 2300, duplicate_name("j")),
            (34, 35, 2300, duplicate_name("j")),
        ]
    );

    // The method pair is an overload group: the reference reports no 2300
    // there, and neither does the property-first rule.
    assert!(run("interface I { async i(): void; i(): void; }\n").is_empty());

    // A type literal reaches the same two names (the reference's 1070 sits on
    // the modifier there too).
    let source = "type T = { in k: number; k: number; };\n";
    assert_eq!(
        summary(&run(source)),
        vec![
            (14, 15, 2300, duplicate_name("k")),
            (25, 26, 2300, duplicate_name("k")),
        ]
    );
}

#[test]
fn a_member_named_after_a_modifier_word_still_duplicates() {
    // Boundary: the same words are the member's own *name* before
    // `:` and `(`, so the reference's ordinary property rule applies. Records
    // from the committed type oracle: `async: number; async: string` reports
    // 2300 ×2 plus 2717 on the later name, `in`/`export` likewise, and the
    // `accessor()` overload pair stays silent.
    let source = "interface I { async: number; async: string }\n";
    assert_eq!(
        summary(&run(source)),
        vec![
            (14, 19, 2300, duplicate_name("async")),
            (29, 34, 2300, duplicate_name("async")),
            (29, 34, 2717, type_mismatch("async", "number", "string")),
        ]
    );

    let source = "interface I { in: number; in: string }\n";
    assert_eq!(
        summary(&run(source)),
        vec![
            (14, 16, 2300, duplicate_name("in")),
            (26, 28, 2300, duplicate_name("in")),
            (26, 28, 2717, type_mismatch("in", "number", "string")),
        ]
    );

    let source = "interface I { export: number; export: string }\n";
    assert_eq!(
        summary(&run(source)),
        vec![
            (14, 20, 2300, duplicate_name("export")),
            (30, 36, 2300, duplicate_name("export")),
            (30, 36, 2717, type_mismatch("export", "number", "string")),
        ]
    );

    assert!(run("interface I { accessor(): void; accessor(): void }\n").is_empty());
}

// --- names ----------------------------------------------------------------

#[test]
fn string_literal_names_use_the_value_for_2300_and_the_written_form_for_2717() {
    // `type T = { 1: number; '1': string }` reports
    // `Duplicate identifier '1'.` but `Property ''1''`.
    let source = "type T = { 1: number; '1': string };\n";
    let diagnostics = run(source);
    assert_eq!(
        summary(&diagnostics),
        vec![
            (11, 12, 2300, duplicate_name("1")),
            (22, 25, 2300, duplicate_name("1")),
            (22, 25, 2717, type_mismatch("'1'", "number", "string")),
        ],
        "the quoted name is the same property, spelled as written in 2717"
    );

    // A quoted first declaration groups with an identifier later one.
    let source = "type T = { 'q': number; q: string };\n";
    let diagnostics = run(source);
    assert_eq!(
        summary(&diagnostics),
        vec![
            (11, 14, 2300, duplicate_name("q")),
            (24, 25, 2300, duplicate_name("q")),
            (24, 25, 2717, type_mismatch("q", "number", "string")),
        ]
    );
}

#[test]
fn quoted_interface_members_follow_the_same_rules_as_type_literals() {
    // The parser attributes literal member names in interface bodies now
    // (`ItemKind::Field` named `'q'` / `1`; see `tests/analysis/member_names.rs`), so
    // this pass sees them. Reference probe (DevEco 26.0.0.821, customized
    // TypeScript 4.9.5, `tests/reference/types/type_oracle.js`, ETS + ESNext):
    //
    //   interface I { 'q': number; 'q': number; }
    //     -> 2300 [14,17] + 2300 [27,30], both `Duplicate identifier 'q'.`
    //   interface I { 1: number; 1: string }
    //     -> 2300 [14,15] + 2300 [25,26] + 2717 [25,26]
    //        `Property '1' must be of type 'number', but here has type 'string'.`
    //   interface I { 'q': number; b: string }
    //     -> no diagnostics (different names)
    //   interface I { 'q': number; q: string }
    //     -> 2300 x2 + 2717: the quoted and unquoted spellings are one property
    //   interface I { 'q'(): void; 'q'(): void }
    //     -> no diagnostics (method signatures merge like overloads)
    let source = "interface I { 'q': number; 'q': number; }\n";
    assert_eq!(
        summary(&run(source)),
        vec![
            (14, 17, 2300, duplicate_name("q")),
            (27, 30, 2300, duplicate_name("q")),
        ],
        "the quoted name is a property signature named `'q'`"
    );

    let source = "interface I { 1: number; 1: string }\n";
    assert_eq!(
        summary(&run(source)),
        vec![
            (14, 15, 2300, duplicate_name("1")),
            (25, 26, 2300, duplicate_name("1")),
            (25, 26, 2717, type_mismatch("1", "number", "string")),
        ]
    );

    let source = "interface I { 'q': number; q: string }\n";
    assert_eq!(
        summary(&run(source)),
        vec![
            (14, 17, 2300, duplicate_name("q")),
            (27, 28, 2300, duplicate_name("q")),
            (27, 28, 2717, type_mismatch("q", "number", "string")),
        ],
        "quoted and unquoted spellings name one property"
    );

    for source in [
        "interface I { 'q': number; b: string }\n",
        "interface I { 'q'(): void; 'q'(): void }\n",
    ] {
        assert!(
            run(source).is_empty(),
            "{source:?} must stay silent: {:?}",
            summary(&run(source))
        );
    }
}

// --- expression positions are out of scope --------------------------------

#[test]
fn expression_object_literal_values_receive_no_type_body_diagnostic() {
    // The expression family (1117 / 1118 / 1119 / 2300) is not implemented
    // here, and no expression object literal's *value* list may receive a
    // 2300/2717 from this module.
    for source in [
        "const o = { a: 1, a: 'x' };\n",
        "const o = { a() {}, a() {} };\n",
        "const o = { a: 1, a() {} };\n",
        "const o = { get a() { return 1; }, get a() { return 2; } };\n",
        "const o: { a: number } = { a: 1, a: 2 };\n",
        "function f() { const o = { a: { b: 1, b: 2 } }; return o; }\n",
    ] {
        assert!(
            run(source).is_empty(),
            "{source:?} must stay silent: {:?}",
            summary(&run(source))
        );
    }

    // An object-literal method is a `FunctionDeclaration` now, so
    // its **return type** is a real type literal in the CST and reaches the
    // same rules a class method's does. Pinned here, with the class shape as
    // the reference: only the offsets differ.
    let object_method = "const o = { m(): { a: number; a: string } { return { a: 1 }; } };\n";
    assert_eq!(
        summary(&run(object_method)),
        vec![
            (19, 20, 2300, duplicate_name("a")),
            (30, 31, 2300, duplicate_name("a")),
            (30, 31, 2717, type_mismatch("a", "number", "string")),
        ],
        "an object-literal method's return type is a type body like a class method's"
    );
}

#[test]
fn class_and_struct_member_conflicts_stay_with_the_binder() {
    // The class/struct member rule (TS 2300 on the *later* member, code 3005)
    // is frozen and owned by `scope::bind_module`; this pass must not add a
    // second report for the same body.
    for source in [
        "class C { x: number = 1; x: string = 'a' }\n",
        "struct S { x: number = 1; x: string = 'a' }\n",
        "class C { x(): void {} x: number = 1; }\n",
    ] {
        assert!(
            run(source).is_empty(),
            "{source:?} belongs to the binder: {:?}",
            summary(&run(source))
        );
    }
}

// --- silence and recovery -------------------------------------------------

#[test]
fn empty_and_single_member_bodies_are_silent() {
    for source in [
        "",
        "interface I {}\n",
        "interface I { x: number }\n",
        "type T = {};\n",
        "interface I { x: number; y: number }\n",
        "interface B { x: number }\ninterface I extends B { x: string }\n",
    ] {
        assert!(run(source).is_empty(), "{source:?}");
    }
}

#[test]
fn declaration_merging_across_bodies_is_not_reported() {
    // Probe: two `interface I` bodies report only 2717 (no 2300) because the
    // members merge through the symbol table; merging is uncovered here, so
    // the shape stays silent rather than reporting a body-local duplicate.
    let source = "interface I { x: number }\ninterface I { x: string }\n";
    assert!(run(source).is_empty(), "{:?}", summary(&run(source)));
}

#[test]
fn truncated_and_damaged_text_is_total_and_keeps_ranges_inside_the_source() {
    let cases = [
        "",
        "interface",
        "interface I {",
        "interface I { x",
        "interface I { x:",
        "interface I { x: number;",
        "interface I { x: number; x",
        "interface I { x: number; x:",
        "interface I { x: number; x: ",
        "interface I { x: number; x: string",
        "interface I { x: number; x: string;",
        "type T = {",
        "type T = { a: number; a:",
        "type T = { a: number; a: string",
        "{ a: number; a: string }",
        "interface I { {{{ x: number; x: string }",
        "interface I { x: number; x: string } }}",
        "interface I { : number; : string }",
        "type T = { (): void; (): void };",
        "type T = { [K in 'a']: number };",
    ];
    for source in cases {
        let diagnostics = run(source);
        for diagnostic in &diagnostics {
            assert!(
                u32::from(diagnostic.range.start()) <= u32::from(diagnostic.range.end()),
                "{source:?}: inverted range"
            );
            assert!(
                usize::from(diagnostic.range.end()) <= source.len(),
                "{source:?}: range past the end"
            );
            assert!(
                source.is_char_boundary(usize::from(diagnostic.range.start()))
                    && source.is_char_boundary(usize::from(diagnostic.range.end())),
                "{source:?}: range splits a UTF-8 scalar"
            );
        }
        assert_eq!(
            summary(&run(source)),
            summary(&diagnostics),
            "{source:?}: repeated runs must be deterministic"
        );
    }
}

#[test]
fn nested_type_literals_and_outer_members_are_each_reported_once() {
    // The interface body and the type literal nested in its first member's
    // annotation are separate bodies: `b` is reported inside the literal and
    // `a` once per interface member, with no double report for either.
    let source = "interface I { a: { b: number; b: string }; a: string }\n";
    let diagnostics = run(source);
    assert_eq!(
        summary(&diagnostics),
        vec![
            (14, 15, 2300, duplicate_name("a")),
            (19, 20, 2300, duplicate_name("b")),
            (30, 31, 2300, duplicate_name("b")),
            (30, 31, 2717, type_mismatch("b", "number", "string")),
            (43, 44, 2300, duplicate_name("a")),
        ],
        "the outer `a` pair keeps its exact 2300 pair; its first type is a \
         non-keyword object literal, so no 2717 is fabricated"
    );
}

#[test]
fn wide_and_deep_bodies_stay_bounded_and_deterministic() {
    // A very wide interface body: 5k uniquely named members plus one repeated
    // pair. The pass must stay linear and total, and the duplicate pair is
    // still anchored exactly.
    let mut members: String = String::new();
    for i in 0..5_000 {
        members.push_str(&format!("  p{i:04}: number;\n"));
    }
    members.push_str("  dup: number;\n  dup: string;\n");
    let source = format!("interface Wide {{\n{members}}}\n");
    let diagnostics = run(&source);
    let dup = source.find("  dup: number;").expect("duplicate member") as u32 + 2;
    let second = source.rfind("  dup: string;").expect("later member") as u32 + 2;
    assert_eq!(
        summary(&diagnostics),
        vec![
            (dup, dup + 3, 2300, duplicate_name("dup")),
            (second, second + 3, 2300, duplicate_name("dup")),
            (
                second,
                second + 3,
                2717,
                type_mismatch("dup", "number", "string")
            ),
        ]
    );
    assert_eq!(summary(&run(&source)), summary(&diagnostics));

    // Deeply nested type literals: the traversal uses an explicit stack, so
    // it cannot overflow on a pathological (but parseable) annotation.
    let mut nested = String::from("number");
    for _ in 0..300 {
        nested = format!("{{ a: {nested} }}");
    }
    let source = format!("type Deep = {nested};\n");
    assert!(run(&source).is_empty(), "no duplicate exists in the chain");
}

/// a **type body's** `const` is a member's own name, not a
/// declaration, so the reference models three members — an unannotated `const`
/// and two `c` properties — and its checker reports 2300 on both `c`s. Reading
/// `const` as a declaration swallowed `const c: number;` whole, so the first
/// `c` and both duplicate records disappeared.
///
/// Read-only probe, DevEco 26.0.0.851 (`compilerSha256`
/// a5edb97fa194adb6a0cb4dd45ec924371c98982e051303c580dec3721169d514),
/// customized TypeScript 4.9.5 ETS, `interface I { const c: number; c: number; }`:
///
/// ```text
/// parse    1005 [20,21)  "';' expected."
/// members  const [14,19) (unannotated), c [20,30), c [31,41)
/// checker  7008 [14,19)  Member 'const' implicitly has an 'any' type.
///          2300 [20,21)  Duplicate identifier 'c'.
///          2300 [31,32)  Duplicate identifier 'c'.
/// ```
///
/// The parse/tree record comes from the committed syntax oracle
/// (`tests/reference/syntax/typescript_syntax_oracle.js`); the checker record
/// from a one-off script mirroring `type_oracle.js` without its parse-phase
/// gate, which reports this case as `skipped`.
#[test]
fn a_type_body_const_is_a_member_name_and_keeps_the_duplicate_group() {
    let source = "interface I { const c: number; c: number; }\n";
    assert_eq!(
        summary(&run(source)),
        vec![
            (20, 21, 2300, duplicate_name("c")),
            (31, 32, 2300, duplicate_name("c")),
        ]
    );
    // A single `const c: number` is still two members: the unannotated
    // `const` (which the CST-side reader does not model) and `c`. No duplicate
    // exists, and the member behind `const` must not go silent.
    let source = "interface I { const c: number; }\n";
    assert!(run(source).is_empty(), "{:?}", summary(&run(source)));
}

#[test]
fn coverage_list_is_well_formed() {
    assert!(!COVERAGE.is_empty());
    for entry in COVERAGE {
        assert!(
            entry.starts_with("covered: ") || entry.starts_with("uncovered: "),
            "entry must be classified: {entry:?}"
        );
    }
    assert!(
        COVERAGE.iter().any(|entry| entry.contains("1117")),
        "the expression family must be recorded as uncovered"
    );
}
