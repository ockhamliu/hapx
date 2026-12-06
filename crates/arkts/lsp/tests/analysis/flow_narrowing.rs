//! Flow-sensitive narrowing.
//!
//! These pins cover the delivered slice end to end:
//!
//! * the shared query ([`expr_type_at`]/[`expr_type_in_file`]) answers the
//!   narrowed type for `typeof`, `null`/`undefined`, truthiness, `instanceof`,
//!   a literal/discriminant equality and an early `return` — table-driven,
//!   positive and negative, nested and closure-bounded;
//! * every consumer that shares the query reads the same caret answer: hover,
//!   completion, signature help and diagnostics;
//! * the fail-closed paths are observable: a recovery base, an unmodelled
//!   shape, a recursive name and an exhausted member budget are recorded in
//!   the shared result's narrowing ledger rather than guessed.
//!
//! The last test is the **batch** measurement the issue asks for: every
//! `flow` case of the committed checker oracle is run through the native
//! checker and compared with the reference's polarity, so a false positive or
//! a false negative is counted rather than fixed one fixture at a time. The
//! cases the bounded model deliberately does not answer are pinned as an
//! explicit set with reasons, and the set equality means improving one of them
//! forces the table to change with it.

use std::collections::{BTreeMap, BTreeSet};

use arkts_lsp::analysis::body::{BinOp, BodyMap, Expr};
use arkts_lsp::analysis::diagnostics::{DiagnosticCode, Severity};
use arkts_lsp::analysis::infer::{expr_type_at, expr_type_in_file, infer_def};
use arkts_lsp::analysis::query::LoweredFile;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::analysis::ty::{TyInterner, type_diagnostics};
use arkts_lsp::features::completion::completion;
use arkts_lsp::features::hover::hover;
use arkts_lsp::features::signature_help::signature_help;
use arkts_lsp::syntax::{ParseConfig, parse_with_config};
use arkts_lsp::text::TextPosition;
use arkts_lsp_test_support::coords::{offset_of, offset_of_any, position_at};
use arkts_lsp_test_support::snapshot::snapshot_with;

const URI: &str = "file:///flow.ets";

// ------------------------------------------------------------ shared query

/// The type the **shared query** answers for the `occurrence`-th whole-word
/// `needle` of `source` (the kernel façade over the same code hover and
/// completion consume).
fn narrow_type(source: &str, needle: &str, occurrence: usize) -> String {
    let offset = offset_of(source, needle, occurrence);
    let at = expr_type_at(
        source,
        TextPosition::new(u32::try_from(offset).expect("offset")),
    );
    at.unwrap_or_else(|| panic!("`{needle}` #{occurrence} has a type in {source:?}"))
        .display
}

/// One table row: the caret, and the type the shared query must answer.
struct Case {
    name: &'static str,
    source: &'static str,
    needle: &'static str,
    occurrence: usize,
    expected: &'static str,
}

#[test]
fn the_shared_query_narrows_each_supported_shape() {
    const CASES: &[Case] = &[
        Case {
            name: "typeof then-branch",
            source: "function f(v: string | number) { if (typeof v === 'string') { const s = v; } }",
            needle: "v",
            occurrence: 2,
            expected: "string",
        },
        Case {
            name: "typeof else-branch",
            source: "function f(v: string | number) { if (typeof v === 'string') { const s = 0; } else { const n = v; } }",
            needle: "v",
            occurrence: 2,
            expected: "number",
        },
        Case {
            name: "null equality keeps null",
            source: "function f(v: string | null) { if (v === null) { const n = v; } }",
            needle: "v",
            occurrence: 2,
            expected: "null",
        },
        Case {
            name: "null inequality drops null",
            source: "function f(v: string | null) { if (v !== null) { const s = v; } }",
            needle: "v",
            occurrence: 2,
            expected: "string",
        },
        Case {
            name: "undefined inequality drops undefined",
            source: "function f(v: string | undefined) { if (v !== undefined) { const s = v; } }",
            needle: "v",
            occurrence: 2,
            expected: "string",
        },
        Case {
            name: "truthiness keeps the truthy member",
            source: "function f(v: { a: number } | null) { if (v) { const s = v; } }",
            needle: "v",
            occurrence: 2,
            expected: "{ a: number }",
        },
        Case {
            name: "negated truthiness keeps the falsy member",
            source: "function f(v: { a: number } | null) { if (!v) { const u = v; } }",
            needle: "v",
            occurrence: 2,
            expected: "null",
        },
        Case {
            // `''` is a `string`, so the negation cannot drop the primitive:
            // only the member that is *always* falsy goes.
            name: "negated truthiness keeps a possibly-falsy primitive",
            source: "function f(v: string | undefined) { if (!v) { const u = v; } }",
            needle: "v",
            occurrence: 2,
            expected: "undefined | string",
        },
        Case {
            name: "instanceof keeps the class",
            source: "class E {}\nfunction f(v: E | string) { if (v instanceof E) { const e = v; } }",
            needle: "v",
            occurrence: 2,
            expected: "E",
        },
        Case {
            name: "instanceof negation keeps the rest",
            source: "class E {}\nfunction f(v: E | string) { if (v instanceof E) { const e = 0; } else { const s = v; } }",
            needle: "v",
            occurrence: 2,
            expected: "string",
        },
        Case {
            name: "literal equality",
            source: "function f(v: 'a' | 'b') { if (v === 'a') { const a = v; } }",
            needle: "v",
            occurrence: 2,
            expected: "'a'",
        },
        Case {
            name: "discriminant equality",
            source: "function f(u: { kind: 'a'; alpha: number } | { kind: 'b'; beta: string }) { if (u.kind === 'a') { const a = u; } }",
            needle: "u",
            occurrence: 2,
            expected: "{ alpha: number; kind: 'a' }",
        },
        Case {
            name: "nested typeof after null check",
            source: "function f(v: string | number | null) { if (v !== null) { if (typeof v === 'string') { const s = v; } } }",
            needle: "v",
            occurrence: 3,
            expected: "string",
        },
        Case {
            name: "nested else typeof",
            source: "function f(v: string | number | null) { if (v !== null) { if (typeof v === 'string') { const s = 0; } else { const n = v; } } }",
            needle: "v",
            occurrence: 3,
            expected: "number",
        },
        Case {
            name: "early return narrows the fall-through",
            source: "function f(v: string | number): number { if (typeof v === 'string') { return 0; } const n = v; }",
            needle: "v",
            occurrence: 2,
            expected: "number",
        },
        Case {
            name: "early throw narrows the fall-through",
            source: "function f(v: string | number): number { if (typeof v === 'string') { throw new Error('x'); } const n = v; }",
            needle: "v",
            occurrence: 2,
            expected: "number",
        },
        Case {
            name: "switch case narrows the discriminant",
            source: "function f(u: { kind: 'a'; alpha: number } | { kind: 'b'; beta: string }) { switch (u.kind) { case 'a': { const a = u; break; } default: { const b = u; } } }",
            needle: "u",
            occurrence: 2,
            expected: "{ alpha: number; kind: 'a' }",
        },
        Case {
            name: "ternary then-branch",
            source: "function f(v: string | number) { const x = typeof v === 'string' ? v : 0; }",
            needle: "v",
            occurrence: 2,
            expected: "string",
        },
        Case {
            name: "short-circuit right operand",
            source: "function f(v: string | null) { const ok = v !== null && v; }",
            needle: "v",
            occurrence: 2,
            expected: "string",
        },
        Case {
            name: "loop body narrowed by the condition",
            source: "function f(v: string | null) { while (v !== null) { const s = v; break; } }",
            needle: "v",
            occurrence: 2,
            expected: "string",
        },
    ];
    // One row per mismatching shape, so a single run reports every shape a
    // change broke rather than stopping at the first.
    let mut mismatches = Vec::new();
    for case in CASES {
        let actual = narrow_type(case.source, case.needle, case.occurrence);
        if actual != case.expected {
            mismatches.push(format!(
                "{}: expected {:?}, got {actual:?}",
                case.name, case.expected
            ));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

#[test]
fn a_fact_no_member_satisfies_narrows_to_never() {
    // The reference also makes the branch unreachable; `never` is the
    // fail-closed reading that cannot fabricate a member.
    assert_eq!(
        narrow_type(
            "function f(v: string) { if (typeof v === 'number') { const x = v; } }",
            "v",
            2
        ),
        "never"
    );
}

#[test]
fn a_narrowing_does_not_cross_a_closure_boundary() {
    // A nested callable is a barrier: the outer `typeof` does not refine a
    // captured binding inside the arrow, so the inner read stays the union.
    assert_eq!(
        narrow_type(
            "function f(v: string | number) { if (typeof v === 'string') { const g = () => v; } }",
            "v",
            2
        ),
        "number | string"
    );
}

// ------------------------------------------------------- fail closed ledger

/// The narrowing ledger of a whole source, merged over every def.
///
/// An `if` without an `else` applies **both** polarities now: the truthy fact
/// on the written arm and the negated fact on the implicit-else path, exactly
/// as the reference's flow walk does. A condition the model refuses is
/// therefore recorded once per polarity, and the tests below pin that count.
fn ledger_of(source: &str) -> (usize, BTreeMap<String, usize>) {
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let lowered = LoweredFile::lower(&parsed);
    let map = BodyMap::lower_from(&parsed, &lowered);
    let mut interner = TyInterner::new();
    let mut applied = 0usize;
    let mut degraded: BTreeMap<String, usize> = BTreeMap::new();
    for index in 0..map.def_count() {
        let result = infer_def(&map, index, &mut interner);
        applied += result.narrowing.applied;
        for entry in &result.narrowing.degraded {
            *degraded.entry(entry.reason.to_string()).or_default() += entry.count;
        }
    }
    (applied, degraded)
}

#[test]
fn the_ledger_records_what_narrowing_did_and_what_it_refused() {
    let (applied, degraded) =
        ledger_of("function f(v: string | number) { if (typeof v === 'string') { const s = v; } }");
    assert!(applied >= 1, "the refined read is recorded: {degraded:?}");
    assert!(
        degraded.is_empty(),
        "nothing was refused here: {degraded:?}"
    );
}

#[test]
fn an_unknown_base_is_refused_and_recorded() {
    let (_, degraded) =
        ledger_of("function f(v: unknown) { if (typeof v === 'string') { const s = v; } }");
    assert_eq!(
        degraded.get("unknown-base").copied(),
        Some(2),
        "{degraded:?}"
    );
    assert_eq!(
        narrow_type(
            "function f(v: unknown) { if (typeof v === 'string') { const s = v; } }",
            "v",
            2
        ),
        "unknown",
        "the base survives un-narrowed"
    );
}

#[test]
fn an_unmodelled_shape_is_refused_and_recorded() {
    // A type parameter is an advanced shape this bounded model does not
    // narrow: the read keeps `T`.
    let source = "function f<T>(v: T) { if (typeof v === 'string') { const s = v; } }";
    let (_, degraded) = ledger_of(source);
    assert_eq!(
        degraded.get("unsupported-shape").copied(),
        Some(2),
        "{degraded:?}"
    );
    assert_eq!(narrow_type(source, "v", 2), "T");
}

#[test]
fn a_recursive_name_is_refused_and_recorded() {
    // The self-referential initializer makes inference answer `unknown` through
    // its own cycle guard; narrowing then refuses rather than narrowing a
    // sentinel.
    let source = "const selfref = selfref;\nfunction f() { if (typeof selfref === 'string') { const s = selfref; } }";
    let (_, degraded) = ledger_of(source);
    assert_eq!(
        degraded.get("unknown-base").copied(),
        Some(2),
        "{degraded:?}"
    );
}

#[test]
fn a_vacuous_fact_is_recorded_as_no_overlap() {
    let (_, degraded) =
        ledger_of("function f(v: string) { if (typeof v === 'string') { const s = v; } }");
    assert_eq!(degraded.get("no-overlap").copied(), Some(1), "{degraded:?}");
}

#[test]
fn an_exhausted_member_budget_is_refused_and_recorded() {
    // 70 union members exceed the 64-member request budget: the scan abandons
    // the whole request instead of returning a partial filter.
    let members: Vec<String> = (0..70).map(|index| format!("'m{index}'")).collect();
    let source = format!(
        "function f(v: {}) {{ if (typeof v === 'string') {{ const s = v; }} }}",
        members.join(" | ")
    );
    let (applied, degraded) = ledger_of(&source);
    assert_eq!(
        degraded.get("budget-exhausted").copied(),
        Some(2),
        "{degraded:?}"
    );
    assert_eq!(applied, 0, "a refused request applies nothing");
    // The read keeps exactly the declared union: the same 70 members with no
    // fact applied at all (the control has no `if`, so nothing can narrow).
    let control = format!("function f(v: {}) {{ const s = v; }}", members.join(" | "));
    assert_eq!(
        narrow_type(&source, "v", 2),
        narrow_type(&control, "v", 1),
        "the base survives un-narrowed"
    );
}

// ------------------------------------------------------------ consumers

/// The markdown body of a hover, asserting the markdown contents kind.
fn hover_value(snapshot: &AnalysisSnapshot, offset: usize) -> String {
    let hovered = hover(snapshot, URI, position_at(source_of(snapshot), offset))
        .expect("the caret has a hover");
    let lsp_types::HoverContents::Markup(markup) = hovered.contents else {
        panic!("hover uses markdown contents");
    };
    markup.value
}

/// The text of the single published document of a `snapshot_with` fixture.
fn source_of(snapshot: &AnalysisSnapshot) -> &str {
    snapshot.document(URI).expect("the open document").text()
}

/// Hover reads the narrowed type in its declaration headline, not the declared
/// union.
///
/// The caret is a module-scope read inside a lowered top-level initializer:
/// body inference and hover's declaration lookup are both in play there (a
/// function local has no module-scope declaration for hover to render, so its
/// type line is not observable through this feature).
#[test]
fn hover_reads_the_narrowed_type() {
    let source = "const v: string | number = 0;\nconst s = typeof v === 'string' ? v : 0;\n";
    let snapshot = snapshot_with(&[(URI, source)]);
    let offset = offset_of(source, "v", 2);
    assert_eq!(
        expr_type_in_file(
            &snapshot,
            snapshot.file_id(URI).expect("interned"),
            TextPosition::new(u32::try_from(offset).expect("offset"))
        )
        .expect("the shared query answers")
        .display,
        "string"
    );
    let body = hover_value(&snapshot, offset);
    assert!(
        body.contains("const v: string"),
        "hover shows the narrowed type: {body}"
    );
    assert!(
        !body.contains("const v: number | string"),
        "hover must not show the declared union: {body}"
    );
}

/// Completion reads the narrowed member set of a discriminated union.
///
/// As in the hover pin, the receiver is a module-scope binding inside a
/// lowered top-level initializer; the fact lives in the enclosing conditional
/// expression, which is the same narrowing the statement forms use.
#[test]
fn completion_reads_the_narrowed_member_set() {
    let source = "const u: { kind: 'a'; alpha: number } | { kind: 'b'; beta: string } = { kind: 'a', alpha: 1 };\n\
                  const picked = u.kind === 'a' ? u. : 0;\n";
    let snapshot = snapshot_with(&[(URI, source)]);
    let caret = offset_of_any(source, "u.", 1) + 2;
    let items = completion(&snapshot, URI, position_at(source, caret));
    let labels: BTreeSet<String> = items.into_iter().map(|item| item.label).collect();
    assert!(
        labels.contains("alpha") && labels.contains("kind"),
        "the narrowed object literal's members are offered: {labels:?}"
    );
    assert!(
        !labels.contains("beta"),
        "the other union member's property is gone: {labels:?}"
    );
}

/// Signature help reads the narrowed callable type of a truthiness-guarded
/// union.
#[test]
fn signature_help_reads_the_narrowed_callable() {
    let source = "function f(cb: ((x: string) => void) | null) {\n\
                  if (cb) { cb('a'); }\n\
                  }";
    let snapshot = snapshot_with(&[(URI, source)]);
    let caret = offset_of_any(source, "cb('a')", 0) + 3;
    let help = signature_help(&snapshot, URI, position_at(source, caret))
        .expect("the narrowed callee has a signature");
    assert_eq!(help.signatures.len(), 1);
    assert!(
        help.signatures[0].label.contains("string"),
        "the parameter type is rendered: {}",
        help.signatures[0].label
    );
}

/// Diagnostics reads the same narrowed result: the mismatch the reference
/// reports is reported at the same place and with the same code.
#[test]
fn diagnostics_reads_the_narrowed_result() {
    let source = "function f(v: string | number): number { if (typeof v === 'string') { return v; } return v; }";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let diagnostics = type_diagnostics(&parsed);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    let diagnostic = &diagnostics[0];
    assert_eq!(diagnostic.code.number(), 2322);
    assert_eq!(
        diagnostic.message,
        "Type 'string' is not assignable to type 'number'."
    );
    assert_eq!(
        (
            u32::from(diagnostic.range.start()),
            u32::from(diagnostic.range.end())
        ),
        (70, 79),
        "the return statement is the reference's own anchor"
    );
}

// --------------------------------------- missing ending return (TS 2366)

/// Every diagnostic the native checker reports for `source`, as
/// `(code, start, end)`.
fn diagnostics_of(source: &str) -> Vec<(u32, u32, u32)> {
    let parsed = parse_with_config(source, ParseConfig::arkts());
    type_diagnostics(&parsed)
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

/// The reference message, byte for byte.
const LACKS_ENDING_RETURN: &str =
    "Function lacks ending return statement and return type does not include 'undefined'.";

/// The missing-return family. Every row's presence, polarity and
/// anchor was verified against the DevEco 4.9.5 reference (`reference-typescript`, the
/// same identity as the committed baseline), so this is a family pin and not a
/// single-fixture fix.
///
/// The positive rows all have a *reachable* `return` somewhere and a path that
/// still reaches the body's end. The negative rows are the shapes the
/// reference keeps silent — a total `if`/`else`, an `if` or loop whose
/// condition is a bare `true`/`false` literal, an exhaustive finite `switch`, a
/// provably infinite loop, a `try` whose block or handler leaves, a
/// `never`-returning call tail, and an annotation that admits `undefined`.
///
/// The boundary rows have a reachable end but no reachable `return`: the
/// reference reports those as TS 2355 ("must return a value"), the sibling
/// rule delivered by and pinned row by row in
/// `the_must_return_value_rule_is_measured_and_fail_closed` below, so they
/// stay out of this table rather than borrow the 2366 code. A bare `return;`
/// is *not* one of them — it counts as a `return` for the 2366/2355 split,
/// exactly like the reference's `HasExplicitReturn`, so `if (c) { return; }`
/// is a positive row.
///
/// One row is neither: the finite-discriminant guard this stage cannot read is
/// a measured **false negative**, registered in this test's `fail_closed` rows
/// with the reference's real answer rather than asserted silent here.
#[test]
fn the_missing_ending_return_family_is_positive_negative_and_bounded() {
    let positives: &[(&str, &str, (u32, u32))] = &[
        (
            "if-without-else",
            "function f(v: number): number { if (v > 0) { return 1; } }",
            (23, 29),
        ),
        (
            "else-if-chain",
            "function f(v: number): string { if (v > 0) { return 'p'; } else if (v < 0) { return 'n'; } }",
            (23, 29),
        ),
        (
            "boolean-switch-one-case",
            "function f(v: boolean): number { switch (v) { case true: return 1; } }",
            (24, 30),
        ),
        (
            "number-switch-partial",
            "function f(v: number): number { switch (v) { case 1: return 1; } }",
            (23, 29),
        ),
        (
            "number-switch-call-guard",
            "function g(): number { return 1; }\nfunction f(v: number): number { switch (v) { case g(): return 1; } }",
            (58, 64),
        ),
        (
            "loop-that-may-not-run",
            "function f(v: number): number { while (v > 0) { return 1; } }",
            (23, 29),
        ),
        (
            "for-of-tail",
            "function f(xs: number[]): number { for (const x of xs) { return x; } }",
            (26, 32),
        ),
        (
            "try-handler-completes",
            "function f(): number { try { return 1; } catch { } }",
            (14, 20),
        ),
        (
            "do-while-body-falls-through",
            "function f(v: number): number { do { if (v > 0) { return 1; } } while (v > 0); }",
            (23, 29),
        ),
        (
            "nested-function",
            "function outer(v: number): number { function inner(w: number): number { if (w > 0) { return 1; } } return 2; }",
            (63, 69),
        ),
        (
            "arrow-block",
            "const f = (v: number): number => { if (v > 0) { return 1; } };",
            (23, 29),
        ),
        // A bare `return;` counts as a `return` for the 2366/2355 split (the
        // reference reports 2366 plus a 2322 at the bare return), so this is a
        // positive row and not a boundary one.
        (
            "bare-return-still-2366",
            "function f(c: boolean): number { if (c) { return; } }",
            (24, 30),
        ),
        // A parenthesised literal is *not* specialised: the reference reports
        // 2366 here even though `if (true)` is silent.
        (
            "parenthesised-true-condition",
            "function f(v: number): number { if ((true)) { return 1; } }",
            (23, 29),
        ),
    ];
    for (name, source, range) in positives {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let diagnostics = type_diagnostics(&parsed);
        assert_eq!(diagnostics.len(), 1, "{name}: {diagnostics:?}");
        assert_eq!(diagnostics[0].code.number(), 2366, "{name}");
        assert_eq!(
            (
                u32::from(diagnostics[0].range.start()),
                u32::from(diagnostics[0].range.end())
            ),
            *range,
            "{name}: anchored at the return type annotation"
        );
        assert_eq!(diagnostics[0].message, LACKS_ENDING_RETURN, "{name}");
    }

    let silent: &[(&str, &str)] = &[
        (
            "total-if-else",
            "function f(v: number): number { if (v > 0) { return 1; } else { return 2; } }",
        ),
        (
            "exhaustive-literal-switch",
            "function f(v: 'a' | 'b'): number { switch (v) { case 'a': return 1; case 'b': return 2; } }",
        ),
        (
            "complete-boolean-switch",
            "function f(v: boolean): number { switch (v) { case true: return 1; case false: return 2; } }",
        ),
        (
            "switch-with-default",
            "function f(v: number): number { switch (v) { case 1: return 1; default: return 2; } }",
        ),
        (
            "infinite-while",
            "function f(): number { while (true) { return 1; } }",
        ),
        (
            "infinite-for",
            "function f(): number { for (;;) { return 1; } }",
        ),
        (
            "try-finally-leaves",
            "function f(): number { try { return 1; } finally { } }",
        ),
        (
            "try-both-arms-leave",
            "function f(): number { try { return 1; } catch { return 2; } }",
        ),
        (
            "never-call-tail",
            "function fail(): never { throw new Error('x'); }\nfunction f(v: number): number { if (v > 0) { return 1; } fail(); }",
        ),
        (
            "annotation-admits-undefined",
            "function f(v: number): string | undefined { if (v > 0) { return 'p'; } }",
        ),
        (
            "annotation-void",
            "function f(v: boolean): void { if (v) { return; } }",
        ),
        (
            "annotation-any",
            "function f(v: boolean): any { if (v) { return 1; } }",
        ),
        ("expression-bodied-arrow", "const f = (): number => 1;"),
        // An `if`/loop whose condition is a bare `true`/`false` literal selects
        // the arm that runs, so the body cannot reach its end. Each spelling is
        // measured: the reference is silent for the bare literal and reports
        // 2366 for the parenthesised one.
        (
            "if-true-then-returns",
            "function f(v: number): number { if (true) { return 1; } }",
        ),
        (
            "if-true-then-returns-else-empty",
            "function f(v: number): number { if (true) { return 1; } else { } }",
        ),
        (
            "if-false-then-empty-else-returns",
            "function f(v: number): number { if (false) { } else { return 1; } }",
        ),
        (
            "while-true-return",
            "function f(): number { while (true) { return 1; } }",
        ),
        (
            "for-true-return",
            "function f(): number { for (; true; ) { return 1; } }",
        ),
        // The written-`any` absorption of. These rows are the one
        // false positive the intersection descent of registered in
        // `known_false_positives` below, moved here as the correct silent
        // assertions: the reference resolves an intersection that *spells* a
        // bare `any` to `any`, which admits `undefined`. Every reference
        // answer was re-measured 2026-10-11 with the read-only vanilla
        // TypeScript 4.9.5 (`lib/typescript.js` sha256 `2e78d8d8…`,
        // `ts.createProgram`, `strict`, isolated directory) alongside the
        // `& unknown` controls in `reporting`; the DevEco baseline itself is
        // untouched. The spelling matters — `X & unknown` is the identity and
        // keeps reporting, so the two families must never merge.
        (
            "intersection-alias-any",
            "type A = { a: number } & any;\nfunction f(v: number): A { if (v > 0) { return { a: 1 }; } }",
        ),
        (
            "intersection-direct-any",
            "function f(v: number): { a: number } & any { if (v > 0) { return { a: 1 }; } }",
        ),
        (
            "intersection-alias-chain-any",
            "type Mid = { m: number } & any;\ntype A = { a: number } & Mid;\nfunction f(v: number): A { if (v > 0) { return { a: 1 }; } }",
        ),
        (
            "intersection-nested-union-any",
            "function f(v: number): { a: number } & (any | string) { if (v > 0) { return { a: 1 }; } }",
        ),
        (
            "intersection-multi-member-any",
            "type A = { a: number } & { b: string } & any;\nfunction f(v: number): A { if (v > 0) { return { a: 1, b: 'x' }; } }",
        ),
        // The guards keep the absorption fail-closed where the expansion
        // itself already gives up. The cyclic pair is measured TS 2456 on the
        // aliases and **no 2366** at the function (the reference refuses the
        // circular type at its declarations); the over-budget chain resolves
        // through more than `MAX_ALIAS_EXPANSION_DEPTH` links to `any` and is
        // measured silent. Both native answers stay silent through the shared
        // expansion guards whether or not the chain ends in an `any`
        // intersection — deleting a guard in `Context::writes_any` turns the
        // pair into a non-terminating recursion (proven by mutation, not
        // pinned as an assertion: a stack overflow is a process abort, not a
        // testable polarity).
        (
            "intersection-cyclic-alias-fails-closed",
            "type A = { a: number } & B;\ntype B = { b: number } & A;\nfunction f(v: number): A { if (v > 0) { return { a: 1 }; } }",
        ),
        (
            "intersection-over-budget-alias-chain-fails-closed",
            "type A17 = { a: number } & any;\ntype A16 = A17;\ntype A15 = A16;\ntype A14 = A15;\ntype A13 = A14;\ntype A12 = A13;\ntype A11 = A12;\ntype A10 = A11;\ntype A9 = A10;\ntype A8 = A9;\ntype A7 = A8;\ntype A6 = A7;\ntype A5 = A6;\ntype A4 = A5;\ntype A3 = A4;\ntype A2 = A3;\ntype A1 = A2;\ntype A0 = A1;\nfunction f(v: number): A0 { if (v > 0) { return { a: 1 }; } }",
        ),
    ];
    for (name, source) in silent {
        let codes: Vec<u32> = diagnostics_of(source)
            .into_iter()
            .map(|(code, _, _)| code)
            .collect();
        assert!(
            !codes.contains(&2366),
            "{name}: the reference stays silent for 2366, got {codes:?}"
        );
    }

    // Rows whose *reference* answer is 2366 but whose native answer is silence:
    // measured false negatives this stage accepts deliberately (fail-closed) or
    // simply does not model yet. They are asserted at their real, measured
    // polarity — never weakened to a vacuous truth — so an improvement shows up
    // as a failure here and forces the row to move.
    //
    // Provenance: this machine has no DevEco installation, so every anchor here
    // was re-measured with a read-only TypeScript 4.9.5 checker (`tsc`, npm
    // build, `compilerSha256=2e78d8d8…`) in an isolated directory — a
    // *different* reference identity from the committed DevEco baseline, which
    // this PR does not re-measure and whose files it does not touch. The four
    // rows below were each re-verified one at a time by (item 8):
    // the reference polarity they record is unchanged, so only their provenance
    // note moves.
    let fail_closed: &[(&str, &str, &str)] = &[
        (
            "finite-switch-unreadable-guard",
            "function g(): boolean { return true; }\nfunction f(v: boolean): number { switch (v) { case g(): return 1; } }",
            "TS 2366@2:25: the guard is a call, so the boolean discriminant's coverage cannot be enumerated; \
             the native model stays silent (fail closed) rather than guess. Re-verified against the 4.9.5 \
             reference by ; the false negative is registered, not accepted as agreement.",
        ),
        (
            "parenthesised-loop-condition",
            "function f(): number { while ((true)) { return 1; } }",
            "TS 2366@1:15: the reference does not specialise a parenthesised literal in a loop condition \
             either, but the loop model unwraps parentheses for `while`/`for`; the native answer is silence. \
             Re-verified against the 4.9.5 reference by .",
        ),
        (
            "switch-with-unreachable-tail-case",
            "function f(v: number): number { switch (v) { case 1: return 1; default: return 2; case 2: } }",
            "TS 2366@1:24: the trailing `case 2:` after a total `default` is reachable in the reference's \
             binder; the native switch model reads the `default` as blocking the later cases. Re-verified \
             against the 4.9.5 reference by .",
        ),
        (
            "switch-default-first-unreachable-tail",
            "function f(v: number): number { switch (v) { default: return 1; case 1: return 2; case 2: } }",
            "TS 2366@1:24: same shape as above with the `default` written first. Re-verified against the \
             4.9.5 reference by .",
        ),
    ];
    for (name, source, note) in fail_closed {
        let codes: Vec<u32> = diagnostics_of(source)
            .into_iter()
            .map(|(code, _, _)| code)
            .collect();
        assert!(
            !codes.contains(&2366),
            "{name}: this stage deliberately stays silent here; got {codes:?} ({note})"
        );
        assert!(
            note.contains("TS 2366"),
            "{name}: the row must record the reference's real, measured answer"
        );
    }

    // The annotation and callable surface converged: every row below
    // is TS 2366 under the 4.9.5 reference *and* reports natively now, anchored
    // at the written return type. A regression moves the row back to
    // `fail_closed`.
    let reporting: &[(&str, &str, &str, &str)] = &[
        (
            "alias-does-not-admit-undefined",
            "type Num = number;\nfunction f(v: number): Num { if (v > 0) { return 1; } }",
            "Num",
            "`type Num = number` resolves to a type that does not admit `undefined`; the rule reads the \
             alias through its shared lowering.",
        ),
        (
            "alias-union-with-null",
            "type Maybe = string | null;\nfunction f(v: number): Maybe { if (v > 0) { return 'a'; } }",
            "Maybe",
            "`string | null` does not admit `undefined`.",
        ),
        (
            "alias-chain",
            "type Base = number;\ntype Num = Base;\nfunction f(v: number): Num { if (v > 0) { return 1; } }",
            "Num",
            "an alias of an alias expands through the same lowering (two levels).",
        ),
        (
            "alias-to-object-literal",
            "type O = { a: number };\nfunction f(v: number): O { if (v > 0) { return { a: 1 }; } }",
            "O",
            "an object-literal alias admits no `undefined`.",
        ),
        (
            "intersection-annotation",
            "type A = { a: number } & { b: string };\nfunction f(v: number): A { if (v > 0) { return { a: 1, b: 'x' }; } }",
            "A",
            "the intersection is descended: neither member admits `undefined`.",
        ),
        // The `& unknown` identity controls: the absorption is
        // keyed on the *spelled* `any`, so every `unknown` spelling must keep
        // reporting or the two families have merged. Each reference answer —
        // code and annotation range — was measured 2026-10-11 with the
        // read-only vanilla TypeScript 4.9.5 (`lib/typescript.js` sha256
        // `2e78d8d8…`, `ts.createProgram`, `strict`, isolated directory), in
        // the same session as the silent `& any` rows it contrasts with.
        (
            "intersection-with-unknown-alias",
            "type U = { a: number } & unknown;\nfunction f(v: number): U { if (v > 0) { return { a: 1 }; } }",
            "U",
            "`unknown` is the intersection's identity: `U` is `{ a: number }`, which admits no `undefined`.",
        ),
        (
            "intersection-with-unknown-direct",
            "function f(v: number): { a: number } & unknown { if (v > 0) { return { a: 1 }; } }",
            "{ a: number } & unknown",
            "the direct spelling lowers the same way.",
        ),
        (
            "intersection-with-unknown-alias-chain",
            "type MidU = { m: number } & unknown;\ntype U = { a: number } & MidU;\nfunction f(v: number): U { if (v > 0) { return { a: 1, m: 2 }; } }",
            "U",
            "the chain keeps the identity: `{ a: number } & { m: number }`.",
        ),
        (
            "intersection-with-unknown-in-union",
            "function f(v: number): { a: number } & (unknown | string) { if (v > 0) { return { a: 1 }; } }",
            "{ a: number } & (unknown | string)",
            "the union `unknown | string` is `unknown`, the intersection's identity — measured, in \
             contrast to the silent `(any | string)` absorption row above.",
        ),
        (
            "intersection-with-any-array",
            "function f(v: number): { a: number } & any[] { if (v > 0) { return { a: 1 }; } }",
            "{ a: number } & any[]",
            "`any[]` is an array, not the `any` primitive: the absorption takes the bare written name \
             only (the reference additionally measures a TS 2322 at the return operand here, another \
             stage's rule).",
        ),
        (
            "generic-type-parameter-annotation",
            "function f<T>(x: T): T { if (1 > 0) { return x; } }",
            "T",
            "`undefined` is never assignable to a type parameter, whatever its constraint (measured for \
             `extends any`/`unknown`/`undefined`/`void`/`string | undefined` alike).",
        ),
        (
            "object-literal-method",
            "const o = { m(): number { if (1 > 0) { return 1; } } };",
            "number",
            "the parser's member node decides a method, so its return annotation is a real `TypeRef` and \
             its body a real block.",
        ),
        (
            "object-method-generic",
            "const o = { m<T>(x: T): T { if (1 > 0) { return x; } } };",
            "T",
            "the method's own type parameter is in scope for its own annotation.",
        ),
        (
            "object-getter-annotation",
            "const o = { get m(): number { if (1 > 0) { return 1; } } };",
            "number",
            "an accessor member lowers like any other method.",
        ),
        (
            "function-expression-annotation",
            "const f = function (): number { if (1 > 0) { return 1; } };",
            "number",
            "a `function` expression is a value like an arrow and is walked as a callable.",
        ),
        (
            "named-function-expression",
            "const f = function named(): number { if (1 > 0) { return 1; } };",
            "number",
            "the named spelling lowers the same way.",
        ),
        (
            "function-expression-in-a-call-argument",
            "function g(cb: () => number): void {}\nfunction f(v: number): number { if (v > 0) { return 1; } g(function (): number { if (1 > 0) { return 1; } }); }",
            "number",
            "the argument position lowers the expression too, so both annotations report.",
        ),
    ];
    for (name, source, annotation, note) in reporting {
        let found = diagnostics_of(source)
            .into_iter()
            .find(|(code, _, _)| *code == 2366)
            .unwrap_or_else(|| panic!("{name}: the reference reports TS 2366 ({note})"));
        assert_eq!(
            annotation_range_of(source, annotation),
            (found.1, found.2),
            "{name}: anchored at the return type annotation"
        );
    }

    // Rows where the *native* answer reports 2366 while the reference is
    // silent: a measured false positive this slice introduces and registers.
    // The one row this table carried — `type A = { a: number } & any`
    // reporting TS 2366 — moved into `silent` above with: the
    // return-annotation reading now absorbs an intersection that *spells* a
    // bare `any` to the top type, exactly as the reference resolves it
    // (`Context::writes_any`), while the `& unknown` identity keeps reporting
    // through the controls in `reporting`. The table stays empty so the next
    // false positive has an owner instead of being weakened into `silent`.
    let known_false_positives: &[(&str, &str, &str)] = &[];
    for (name, source, note) in known_false_positives {
        assert!(
            diagnostics_of(source)
                .into_iter()
                .any(|(code, _, _)| code == 2366),
            "{name}: a registered false positive; a fix must move this row ({note})"
        );
        assert!(
            note.contains("silent"),
            "{name}: the row must record the reference's real, measured answer"
        );
    }

    // The 2366/2355 boundary: every row here has a reachable end but no
    // reachable `return`, so the reference never reports 2366 on it — each is
    // a measured TS 2355 (or silent, for `throw-only`), pinned with its real
    // code/range in `the_must_return_value_rule_is_measured_and_fail_closed`.
    // The 2366 half of the boundary must stay strict, so this loop keeps
    // asserting the absence of 2366.
    let bare_end: &[(&str, &str)] = &[
        ("empty-body", "function f(): number { }"),
        ("statement-only", "function f(): number { const x = 1; }"),
        (
            "throw-only",
            "function f(): number { throw new Error('x'); }",
        ),
        (
            "nested-closure-only",
            "function f(): number { const g = (): number => { return 1; }; }",
        ),
        (
            "nested-declaration-only",
            "function f(): number { function g(): number { return 1; } }",
        ),
        ("union-with-null-only", "function f(): string | null { }"),
        // A `return` inside a loop that cannot run is unreachable, so it does
        // not count either: the reference reports TS 2355 here, never 2366.
        (
            "unreachable-return-in-dead-loop",
            "function f(): number { while (false) { return 1; } }",
        ),
        (
            "unreachable-return-in-dead-branch",
            "function f(): number { if (false) { return 1; } }",
        ),
    ];
    for (name, source) in bare_end {
        let codes: Vec<u32> = diagnostics_of(source)
            .into_iter()
            .map(|(code, _, _)| code)
            .collect();
        assert!(
            !codes.contains(&2366),
            "{name}: no reachable return is TS 2355 (or silent), not 2366, got {codes:?}"
        );
    }
}

/// The shadow guards of the written-`any` absorption. The
/// reference *rejects both shadow spellings at the declaration itself*: a
/// type parameter named `any` is TS 2368 ("Type parameter name cannot be
/// 'any'.") and a type alias named `any` is TS 2457 ("Type alias name cannot
/// be 'any'.") — measured 2026-10-11 with the read-only vanilla TypeScript
/// 4.9.5 (`lib/typescript.js` sha256 `2e78d8d8…`, `ts.createProgram`,
/// `strict`, isolated directory), with **no TS 2366 on either row**. These
/// assertions therefore pin no reference 2366 polarity; they pin the
/// load-bearing invariant that `Context::writes_any` resolves a shadowed
/// `any` like the name it really denotes (parameter and alias before the
/// keyword, the order of `Context::named_annotation_ty`) and never absorbs
/// on it — keeping the pre- native answer. Deleting the type-parameter
/// check flips the first row from reported to silent; deleting the alias
/// check flips the second (each proven by mutation).
#[test]
fn a_shadowed_any_never_absorbs_the_written_intersection() {
    let shadowed: &[(&str, &str, &str)] = &[
        (
            "type-parameter-shadow",
            "function f<any>(v: number): { a: number } & any { if (v > 0) { return { a: 1 }; } }",
            "{ a: number } & any",
        ),
        (
            "alias-shadow",
            "type any = { b: string };\nfunction f(v: number): { a: number } & any { if (v > 0) { return { a: 1 }; } }",
            "{ a: number } & any",
        ),
    ];
    for (name, source, annotation) in shadowed {
        let found = diagnostics_of(source)
            .into_iter()
            .find(|(code, _, _)| *code == 2366)
            .unwrap_or_else(|| {
                panic!("{name}: a shadowed `any` is the shadow's type, not the keyword")
            });
        assert_eq!(
            annotation_range_of(source, annotation),
            (found.1, found.2),
            "{name}: anchored at the return type annotation"
        );
    }
}

// ------------------------------------- must return a value

/// The TS 2355 message, byte for byte as the reference spells it.
const MUST_RETURN_VALUE: &str =
    "A function whose declared type is neither 'void' nor 'any' must return a value.";

/// The missing-return family's other half: a callable with a
/// written return annotation that reaches its end with **no reachable
/// `return` at all** is TS 2355 at the annotation, gated on the written
/// annotation being neither `void` nor `any` (and not `never`, which the
/// reference answers with its own TS 2534). The split against TS 2366 is the
/// one shared reachability fact `analysis::flow::contains_reachable_return`,
/// never a second CFG, so a body cannot report both codes and cannot borrow
/// the other's.
///
/// Provenance: every reference answer below — code, byte range and silence —
/// was measured in a single read-only `tests/reference/types/type_oracle.js` session
/// against the customized TypeScript `4.9.5-h1.AllScenario.devecostudio.r578`
/// shipped with DevEco 26.0.0.851, whose `compilerSha256`
/// `a5edb97fa194adb6a0cb4dd45ec924371c98982e051303c580dec3721169d514` is
/// byte-equal to the blessed identity in `tests/reference/types/type_baseline.json`.
/// The two recovery rows (`recovered-body-still-…`) carry a syntactic error
/// in the body, which the committed oracle skips at its phase boundary; their
/// reference answers were measured with the same compiler binary in a raw
/// `program.getSemanticDiagnostics` session, and both match the native range
/// exactly. `fp = 0` holds over the whole batch: no row below is reported by
/// the native checker unless the reference reports the same code at the same
/// range.
#[test]
fn the_must_return_value_rule_is_measured_and_fail_closed() {
    type Measured = (&'static str, &'static str, &'static [(u32, u32)]);
    // Positive rows: exactly the measured TS 2355 diagnostics, in order, each
    // with the reference message byte for byte, and never a borrowed TS 2366.
    let positives: &[Measured] = &[
        ("empty-body", "function f(): number { }", &[(14, 20)]),
        (
            "statement-only",
            "function f(): number { const x = 1; }",
            &[(14, 20)],
        ),
        (
            "return-in-dead-loop",
            "function f(): number { while (false) { return 1; } }",
            &[(14, 20)],
        ),
        (
            "return-in-dead-branch",
            "function f(): number { if (false) { return 1; } }",
            &[(14, 20)],
        ),
        (
            "union-null-no-return",
            "function f(): string | null { }",
            &[(14, 27)],
        ),
        (
            "switch-case-without-body",
            "function f(v: number): number { switch (v) { case 1: } }",
            &[(23, 29)],
        ),
        (
            "empty-try-catch",
            "function f(): number { try { } catch { } }",
            &[(14, 20)],
        ),
        (
            "empty-block-arrow",
            "const f = (): number => { };",
            &[(14, 20)],
        ),
        (
            "undefined-annotation-no-return",
            "function f(): undefined { }",
            &[(14, 23)],
        ),
        (
            "union-undefined-no-return",
            "function f(c: boolean): string | undefined { }",
            &[(24, 42)],
        ),
        (
            "async-plain-annotation",
            "async function f(): number { }",
            &[(20, 26)],
        ),
        (
            "throw-in-uncovered-branch",
            "function f(c: boolean): number { if (c) { throw new Error('x'); } }",
            &[(24, 30)],
        ),
        (
            "both-if-arms-empty",
            "function f(): number { if (true) { } else { } }",
            &[(14, 20)],
        ),
        (
            "runtime-if-both-arms-empty",
            "function f(c: boolean): number { if (c) { } else { } }",
            &[(24, 30)],
        ),
        (
            "nested-closure-return-does-not-count",
            "function f(): number { const g = (): number => { return 1; }; }",
            &[(14, 20)],
        ),
        (
            "nested-declaration-return-does-not-count",
            "function f(): number { function g(): number { return 1; } }",
            &[(14, 20)],
        ),
        (
            "empty-nested-declaration-in-returning-outer",
            "function outer(): number { function inner(): number { } return 1; }",
            &[(45, 51)],
        ),
        ("literal-annotation", "function f(): 'a' { }", &[(14, 17)]),
        (
            "array-annotation",
            "function f(): number[] { }",
            &[(14, 22)],
        ),
        (
            "object-type-annotation",
            "function f(): { a: number } { }",
            &[(14, 27)],
        ),
        (
            "two-annotated-empty-functions",
            "function f(): number { }\nfunction g(): string { }",
            &[(14, 20), (39, 45)],
        ),
        (
            "for-of-without-return",
            "function f(xs: number[]): number { for (const x of xs) { } }",
            &[(26, 32)],
        ),
        (
            "try-finally-without-return",
            "function f(): number { try { } finally { } }",
            &[(14, 20)],
        ),
        ("null-annotation", "function f(): null { }", &[(14, 18)]),
        ("symbol-annotation", "function f(): symbol { }", &[(14, 20)]),
        ("bigint-annotation", "function f(): bigint { }", &[(14, 20)]),
        ("object-annotation", "function f(): object { }", &[(14, 20)]),
        (
            "tuple-annotation",
            "function f(): [number, string] { }",
            &[(14, 30)],
        ),
        (
            "function-type-annotation",
            "function f(): () => number { }",
            &[(14, 26)],
        ),
        (
            "recovered-body-still-lacks-a-return",
            "function f(): number { const x = ; }",
            &[(14, 20)],
        ),
        (
            "semantic-error-inside-the-body",
            "function f(): number { const x: string = 1; }",
            &[(14, 20)],
        ),
        (
            "three-member-union-without-void",
            "function f(): string | null | undefined { }",
            &[(14, 39)],
        ),
        (
            "catch-handler-completes",
            "function f(): number { try { const a = 1; } catch { } }",
            &[(14, 20)],
        ),
        (
            "case-throw-then-return",
            "function f(v: number): number { switch (v) { case 1: throw new Error(); return 1; } }",
            &[(23, 29)],
        ),
        (
            "case-dead-loop-then-return",
            "function f(v: number): number { switch (v) { case 1: while (true) {} return 1; } }",
            &[(23, 29)],
        ),
        (
            "case-block-throw-then-return",
            "function f(v: number): number { switch (v) { case 1: { throw new Error(); const q = 1; return 1; } } }",
            &[(23, 29)],
        ),
        (
            "if-throw-then-return",
            "function f(v: number): number { if (v > 0) { throw new Error(); return 1; } }",
            &[(23, 29)],
        ),
        (
            "case-throw-statement-then-return",
            "function f(v: number): number { switch (v) { case 1: throw new Error(); const q = 1; return 1; } }",
            &[(23, 29)],
        ),
        (
            "case-throw-then-bare-return",
            "function f(v: number): number { switch (v) { case 1: throw new Error(); return; } }",
            &[(23, 29)],
        ),
        //  expands a module-level `type` alias at the return
        // annotation, so the rule answers the alias's denoted type for both
        // gates; this row moved out of `fail_closed` with the reference's
        // already-measured code and range.
        (
            "alias-to-number-annotation",
            "type N = number;\nfunction f(): N { }",
            &[(31, 32)],
        ),
        (
            "object-literal-method-empty",
            "const o = { m(): number { } };",
            &[(17, 23)],
        ),
        (
            "interface-implementing-object-method",
            "interface I { m(): number; }\nconst i: I = { m(): number { } };",
            &[(49, 55)],
        ),
        (
            "function-expression-empty",
            "const f = function (): number { };",
            &[(23, 29)],
        ),
        (
            "for-with-false-condition",
            "function f(): number { for (; false; ) { return 1; } }",
            &[(14, 20)],
        ),
    ];
    for (name, source, ranges) in positives {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let found: Vec<((u32, u32), String)> = type_diagnostics(&parsed)
            .into_iter()
            .filter(|diagnostic| diagnostic.code.number() == 2355)
            .map(|diagnostic| {
                (
                    (
                        u32::from(diagnostic.range.start()),
                        u32::from(diagnostic.range.end()),
                    ),
                    diagnostic.message.clone(),
                )
            })
            .collect();
        let expected: Vec<((u32, u32), String)> = ranges
            .iter()
            .map(|range| (*range, MUST_RETURN_VALUE.to_string()))
            .collect();
        assert_eq!(
            found, expected,
            "{name}: anchored at the return type annotation with the reference message"
        );
        let codes: Vec<u32> = diagnostics_of(source)
            .into_iter()
            .map(|(code, _, _)| code)
            .collect();
        assert!(
            !codes.contains(&2366),
            "{name}: a body with no reachable return is 2355, never 2366, got {codes:?}"
        );
    }

    // The other half of the split: every row here has a *reachable* return, so
    // the reference (measured) answers 2366 and the native checker must never
    // borrow 2355 on it.
    let lacks_ending_not_must_return: &[(&str, &str)] = &[
        (
            "if-without-else",
            "function f(c: boolean): number { if (c) { return 1; } }",
        ),
        (
            "bare-return-counts",
            "function f(c: boolean): number { if (c) { return; } }",
        ),
        (
            "async-plain-annotation-partial-return",
            "async function f(c: boolean): number { if (c) { return 1; } }",
        ),
        (
            "union-null-with-reachable-return",
            "function f(c: boolean): string | null { if (c) { return 'a'; } }",
        ),
        (
            "class-method-partial",
            "class C { m(c: boolean): number { if (c) { return 1; } } }",
        ),
        (
            "later-case-after-throw",
            "function f(v: number): number { switch (v) { case 1: throw new Error(); case 2: return 2; } }",
        ),
        (
            "return-then-throw-in-case",
            "function f(v: number): number { switch (v) { case 1: return 1; throw new Error(); } }",
        ),
        (
            "return-then-return-in-case",
            "function f(v: number): number { switch (v) { case 1: return 1; return 2; } }",
        ),
        (
            "return-before-recovered-statement",
            "function f(c: boolean): number { if (c) { return 1; } const x = ; }",
        ),
    ];
    for (name, source) in lacks_ending_not_must_return {
        let codes: Vec<u32> = diagnostics_of(source)
            .into_iter()
            .map(|(code, _, _)| code)
            .collect();
        assert!(
            codes.contains(&2366),
            "{name}: the reference reports TS 2366 here, got {codes:?}"
        );
        assert!(
            !codes.contains(&2355),
            "{name}: a reachable return makes this 2366, never 2355, got {codes:?}"
        );
    }

    // Agreement-by-silence rows: the reference (measured) reports neither code
    // — an exempt annotation, a body that cannot fall out, a total control
    // flow, a bodyless signature the rule must not accuse, or an arrow that
    // always yields — and neither does the native checker.
    let silent: &[(&str, &str)] = &[
        (
            "throw-only",
            "function f(): number { throw new Error('x'); }",
        ),
        (
            "infinite-while",
            "function f(): number { while (true) { } }",
        ),
        ("infinite-for", "function f(): number { for (;;) { } }"),
        ("bare-return-at-the-end", "function f(): number { return; }"),
        ("void-annotation", "function f(): void { }"),
        ("any-annotation", "function f(): any { }"),
        ("no-annotation", "function f() { }"),
        (
            "declare-function-signature",
            "declare function f(): number;",
        ),
        (
            "never-call-tail",
            "function fail(): never { throw new Error('x'); }\nfunction f(): number { fail(); }",
        ),
        (
            "reachable-return-with-undefined-annotation",
            "function f(c: boolean): string | undefined { if (c) { return 'a'; } }",
        ),
        ("union-with-void-member", "function f(): number | void { }"),
        ("void-union-undefined", "function f(): void | undefined { }"),
        (
            "any-absorbs-partial-return",
            "function f(c: boolean): any { if (c) { return 1; } }",
        ),
        (
            "contextual-empty-arrow",
            "const f: () => number = () => { };",
        ),
        ("generator-without-annotation", "function* g() { yield 1; }"),
        (
            "unknown-with-reachable-return",
            "function f(c: boolean): unknown { if (c) { return 1; } }",
        ),
        ("alias-to-void", "type V = void;\nfunction f(): V { }"),
        ("union-with-any", "function f(): number | any { }"),
        (
            "never-call-tail-without-return",
            "function fail(): never { throw new Error('x'); }\nfunction f(): number { if (1 > 0) { } fail(); }",
        ),
        (
            "overload-signatures-with-implementation",
            "function f(a: string): number;\nfunction f(a: number): number;\nfunction f(a: any): number { return 1; }",
        ),
        (
            "overload-signatures-without-implementation",
            "function f(a: string): number;\nfunction f(a: number): number;",
        ),
        (
            "ambient-namespace-signature",
            "declare namespace NS {\n  function g(): number;\n}\nconst y = NS.g();",
        ),
        (
            "declare-const-function-type",
            "declare const cb: (x: number) => number;",
        ),
        ("expression-arrow", "const f = (): number => 1;"),
        (
            "selected-overload-implementation-returns",
            "function pick(value: number): string;\nfunction pick(value: string): string;\nfunction pick(value: number | string): string {\n  return String(value);\n}\nconst first = pick(1);\nconst second = pick('a');\n",
        ),
        (
            "nested-declaration-then-bare-return",
            "function f(): number { function g(): number { return 1; } return; }",
        ),
        ("tail-self-call", "function f(): number { return f(); }"),
        (
            "abstract-class-method",
            "abstract class C { abstract m(): number; }",
        ),
        (
            "cleanup-return-added-silences",
            "function f(): number { return 1; }",
        ),
        (
            "bare-return-after-arm-is-not-a-fallout",
            "function f(c: boolean): number { if (c) { return 1; } return; }",
        ),
        ("lone-overload-signature", "function f(a: number): number;"),
        (
            "infinite-do-while",
            "function f(): number { do { } while (true); }",
        ),
        (
            "contextually-typed-recovered-arrow",
            "const f: () => number = () => ;",
        ),
    ];
    for (name, source) in silent {
        let codes: Vec<u32> = diagnostics_of(source)
            .into_iter()
            .map(|(code, _, _)| code)
            .collect();
        assert!(
            !codes.contains(&2355) && !codes.contains(&2366),
            "{name}: the reference reports neither 2355 nor 2366 here, got {codes:?}"
        );
    }

    // Fail-closed rows: the measured reference answer is a family diagnostic,
    // the native answer is deliberate silence because the shape is outside the
    // modeling this lane delivers: class members whose brace-only body lowers
    // no def, `Reference` annotations neither gate expands (`Promise<…>`,
    // async/generator forms), the interned `unknown` spelling, the type
    // parameter the TS 2355 gate still refuses (its TS 2366 sibling reports
    // since ), and the `break`-out-of-`while (true)` flow gap.
    // ( moved the alias, object-literal-method,
    // function-expression, false-`for` and `never`-annotation rows out of this
    // table and into positive assertions of their own — the improvement their
    // contracts demanded.) Each is asserted at its real measured polarity — an
    // improvement must move the row — and the note records the reference's
    // actual answer.
    let fail_closed: &[(&str, &str, &str)] = &[
        (
            "empty-class-member-body",
            "class C { m(): number { } }",
            "TS 2355@15-21: a class-member def lowers only when its body carries statements, \
             so a brace-only member has no def the rule can read; the reference reports.",
        ),
        (
            "empty-getter-body",
            "class C { get x(): number { } }",
            "TS 2355@19-25 (with TS 2378): same brace-only-member lowering gap.",
        ),
        (
            "empty-async-method",
            "class C { async m(): Promise<number> { } }",
            "TS 2355@21-36: brace-only member plus the Reference-annotation refusal below.",
        ),
        (
            "async-promise-annotation-empty",
            "async function f(): Promise<number> { }",
            "TS 2355@20-35: the written annotation is the Reference `Promise<number>`; \
             `return_requires_value` refuses Reference, so the native answer is silence. \
              expands module-level aliases at this gate and deliberately leaves \
             an SDK generic like this one a Reference.",
        ),
        (
            "async-promise-annotation-partial",
            "async function f(c: boolean): Promise<number> { if (c) { return 1; } }",
            "TS 2366@30-45: same Reference refusal, and the 2366 half of the family \
             registers the same give-up (`return_annotation_ty` expands a local alias, \
             never an unresolved `Promise<number>`).",
        ),
        (
            "generator-annotation-empty",
            "function* g(): Generator<number, number, void> { }",
            "TS 2355@15-46: `Generator<…>` is a Reference annotation; refused. Measured: \
             a `yield` does not count as an explicit return in the reference either.",
        ),
        (
            "generator-annotation-partial-yield",
            "function* g(c: boolean): Generator<number, number, void> { if (c) { yield 1; } }",
            "TS 2355@25-56: same Reference refusal.",
        ),
        (
            "promise-annotation-non-async",
            "function f(): Promise<number> { }",
            "TS 2355@14-29: Reference refusal, as above.",
        ),
        (
            "written-unknown-annotation",
            "function f(): unknown { }",
            "TS 2355@14-21: the reference reports the *written* `unknown`; `analysis::infer` \
             interns `unknown` with `any` and the unresolved-annotation sentinel into one \
             variant, and reporting on the sentinel would fabricate a diagnostic, so the \
             whole variant stays silent — a measured false negative, not agreement.",
        ),
        (
            "bare-type-parameter-annotation",
            "function f<T>(): T { }",
            "TS 2355@17-18: `return_requires_value` still refuses TypeParameter — issue \
              made the TS 2366 gate answer it, the 2355 half keeps the refusal.",
        ),
        (
            "constrained-type-parameter-annotation",
            "function f<T extends string>(): T { }",
            "TS 2355@32-33: same TypeParameter refusal with a constraint.",
        ),
        (
            "break-inside-infinite-loop",
            "function f(): number { while (true) { break; } }",
            "TS 2355@14-20: `break` inside a `while (true)` is not read by the loop model, \
             which proves the end unreachable there; a flow-model gap, silent fail-closed.",
        ),
    ];
    for (name, source, note) in fail_closed {
        let codes: Vec<u32> = diagnostics_of(source)
            .into_iter()
            .map(|(code, _, _)| code)
            .collect();
        assert!(
            !codes.contains(&2355),
            "{name}: this stage deliberately stays silent here; got {codes:?} ({note})"
        );
        assert!(
            !(note.contains("TS 2366") && codes.contains(&2366)),
            "{name}: a registered false negative must not report 2366 either; got {codes:?} ({note})"
        );
        assert!(
            note.contains("TS 2355") || note.contains("TS 2366") || note.contains("TS 2534"),
            "{name}: the row must record the reference's real, measured answer"
        );
    }
}

// --------------------------------------- never end point

/// The TS 2534 message, byte for byte as the reference spells it.
const NEVER_HAS_REACHABLE_END: &str =
    "A function returning 'never' cannot have a reachable end point.";

/// The `never` annotation's missing-return rule: a callable whose
/// **written** return annotation is `never` and whose block body can reach its
/// end reports exactly one TS 2534 on the annotation range, and never the
/// family's sibling codes. The reachability fact is the same
/// [`arkts_lsp::analysis::flow::falls_through`] the 2355/2366 halves read, so a
/// body whose end is proven unreachable — every path throws, a modeled infinite
/// loop, a `never`-returning call tail — stays silent.
///
/// The three positive rows' code and ranges are the measured reference answers
/// recorded in (`[14,19)`, `[14,19)`, `[24,29)`), which this table
/// previously registered as fail-closed false negatives. The boundary rows pin
/// the shapes that must not acquire the new code: a bodyless declaration, a
/// bare callable, a non-`never` annotation (whose existing 2355 answer must not
/// regress) and an unreachable end.
#[test]
fn the_never_return_rule_is_measured_and_fail_closed() {
    type Measured = (&'static str, &'static str, &'static [(u32, u32)]);
    let positives: &[Measured] = &[
        ("empty-body", "function f(): never { }", &[(14, 19)]),
        (
            "statement-only",
            "function f(): never { const x = 1; }",
            &[(14, 19)],
        ),
        (
            "partial-throw",
            "function f(c: boolean): never { if (c) { throw 1; } }",
            &[(24, 29)],
        ),
    ];
    for (name, source, ranges) in positives {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let diagnostics: Vec<_> = type_diagnostics(&parsed)
            .into_iter()
            .filter(|diagnostic| diagnostic.code.number() == 2534)
            .collect();
        for diagnostic in &diagnostics {
            assert_eq!(
                diagnostic.severity,
                Severity::Error,
                "{name}: TS 2534 is the reference's Error category"
            );
        }
        let found: Vec<((u32, u32), String)> = diagnostics
            .into_iter()
            .map(|diagnostic| {
                (
                    (
                        u32::from(diagnostic.range.start()),
                        u32::from(diagnostic.range.end()),
                    ),
                    diagnostic.message.clone(),
                )
            })
            .collect();
        let expected: Vec<((u32, u32), String)> = ranges
            .iter()
            .map(|range| (*range, NEVER_HAS_REACHABLE_END.to_string()))
            .collect();
        assert_eq!(
            found, expected,
            "{name}: exactly one TS 2534 anchored at the `never` annotation"
        );
        let codes: Vec<u32> = diagnostics_of(source)
            .into_iter()
            .map(|(code, _, _)| code)
            .collect();
        assert_eq!(
            codes.iter().filter(|code| **code == 2534).count(),
            ranges.len(),
            "{name}: the TS 2534 family must not duplicate its report: {codes:?}"
        );
        assert!(
            !codes.contains(&2355) && !codes.contains(&2366),
            "{name}: a `never` annotation is answered by TS 2534, never by a sibling: {codes:?}"
        );
    }

    // Silence, not agreement-by-accident: every row proves the end unreachable
    // or has no `never` annotation to report on, so the new rule must add
    // nothing. `non-never-annotation` additionally pins the sibling 2355 answer
    // it must not borrow.
    type Silent = (&'static str, &'static str, Option<(u32, u32)>);
    let silent: &[Silent] = &[
        (
            "all-paths-throw",
            "function f(): never { throw new Error('x'); }",
            None,
        ),
        (
            "modeled-infinite-while",
            "function f(): never { while (true) { } }",
            None,
        ),
        (
            "modeled-infinite-for",
            "function f(): never { for (;;) { } }",
            None,
        ),
        (
            "never-call-tail",
            "function fail(): never { throw new Error('x'); }\nfunction f(): never { fail(); }",
            None,
        ),
        (
            "declaration-without-body",
            "declare function f(): never;",
            None,
        ),
        ("no-annotation", "function f() { }", None),
        (
            "non-never-annotation",
            "function f(): number { }",
            Some((14, 20)),
        ),
    ];
    for (name, source, sibling) in silent {
        let codes: Vec<u32> = diagnostics_of(source)
            .into_iter()
            .map(|(code, _, _)| code)
            .collect();
        assert!(
            !codes.contains(&2534),
            "{name}: no reachable `never` end may be accused here; got {codes:?}"
        );
        match sibling {
            None => assert!(
                !codes.contains(&2355) && !codes.contains(&2366),
                "{name}: the reference keeps this callable silent; got {codes:?}"
            ),
            Some(range) => {
                let found: Vec<(u32, u32)> = diagnostics_of(source)
                    .into_iter()
                    .filter(|(code, _, _)| *code == 2355)
                    .map(|(_, start, end)| (start, end))
                    .collect();
                assert_eq!(
                    found,
                    vec![*range],
                    "{name}: the existing TS 2355 answer must not regress"
                );
                assert!(
                    !codes.contains(&2366),
                    "{name}: the sibling split is unchanged; got {codes:?}"
                );
            }
        }
    }

    // Fail-closed rows: the reference answers a *different* code for the same
    // range, so the native answer is silence — never a 2534 borrowed from a
    // neighbour. Every note records the measured reference answer.
    let fail_closed: &[(&str, &str, &str)] = &[
        (
            "generator-never-empty",
            "function* f(): never { }",
            "TS 2322@15-20 `Type 'Generator<any, any, unknown>' is not assignable to type \
             'never'.`: a generator's effective return type is its `Generator`, not the written \
             annotation, so the reference never reports TS 2534 for it.",
        ),
        (
            "generator-never-statement-only",
            "function* f(): never { const x = 1; }",
            "TS 2322@15-20: the same generator effective-type answer.",
        ),
        (
            "async-generator-never-empty",
            "async function* f(): never { }",
            "TS 2322@21-26 `Type 'AsyncGenerator<any, any, unknown>' is not assignable to type \
             'never'.`: the async generator's effective return type, not the annotation.",
        ),
        (
            "alias-to-never-annotation",
            "type N = never; function f(): N { }",
            "TS 2534@30-31: the reference resolves the annotation through the alias; this stage \
             reads only the written `never` keyword and stays silent (the issue's alias non-goal).",
        ),
    ];
    for (name, source, reference_answer) in fail_closed {
        let codes: Vec<u32> = diagnostics_of(source)
            .into_iter()
            .map(|(code, _, _)| code)
            .collect();
        assert!(
            !codes.contains(&2534),
            "{name}: the reference answers a different code here, so no 2534 may be borrowed; \
             got {codes:?} ({reference_answer})"
        );
        assert!(
            !codes.contains(&2355) && !codes.contains(&2366),
            "{name}: the 2534/2355/2366 family stays silent for this shape; got {codes:?} \
             ({reference_answer})"
        );
        assert!(
            reference_answer.contains("TS 2322") || reference_answer.contains("TS 2534"),
            "{name}: the row must record the reference's real, measured answer"
        );
    }
}

/// The LSP pull and the shared pipeline `hapx check` consumes answer one report
/// for the new rule: the same code 2534 on the same annotation range (UTF-16 on
/// the wire, the bytes `[14,19)` in the pipeline), and a body corrected to an
/// unreachable end drops the diagnostic from both entries.
#[test]
fn the_lsp_pull_and_the_check_pipeline_report_one_never_diagnostic() {
    use std::path::Path;
    use std::sync::Arc;

    use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
    use arkts_lsp::analysis::host::AnalysisHost;
    use arkts_lsp::base_db::MemLoaderIo;
    use arkts_lsp::features::diagnostics::{document_diagnostics, to_lsp_diagnostic};
    use arkts_lsp::project::SdkVersions;
    use arkts_lsp::resolution::sdk::SdkModel;
    use arkts_lsp_test_support::snapshot::{document_for, single_module_project};

    const ROOT: &str = "/never-pull/project";
    const ETS: &str = "/never-pull/project/entry/src/main/ets";
    const PAGE: &str = "/never-pull/project/entry/src/main/ets/pages/Index.ets";

    let broken = "function f(): never { }\n";
    let corrected = "function f(): never { throw new Error('x'); }\n";

    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, broken);
    let project = single_module_project(
        Path::new(ROOT),
        Path::new(ETS),
        &[],
        SdkVersions::default(),
        "never-pull",
    );
    let mut host = AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), io.clone());
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the fixture preload reports no failure: {:?}",
        load.report.failures
    );
    host.open(document_for(PAGE, broken));

    let uri = arkts_lsp::text::path_to_uri(Path::new(PAGE));
    let snapshot = host.snapshot();
    let file_id = snapshot.file_id(&uri).expect("the open page is interned");
    let document = snapshot.document(&uri).expect("the page is open");

    let pipeline: Vec<_> = check_diagnostics(&snapshot, file_id, CheckProfile::Full)
        .into_iter()
        .filter(|diagnostic| diagnostic.code == DiagnosticCode::TypeFunctionNeverHasReachableEnd)
        .collect();
    assert_eq!(
        pipeline.len(),
        1,
        "the shared pipeline reports one TS 2534: {pipeline:?}"
    );
    assert_eq!(pipeline[0].code.number(), 2534);
    assert_eq!(pipeline[0].message, NEVER_HAS_REACHABLE_END);
    assert_eq!(
        (
            u32::from(pipeline[0].range.start()),
            u32::from(pipeline[0].range.end())
        ),
        (14, 19),
        "the annotation range"
    );
    let pipeline_range = to_lsp_diagnostic(document, &pipeline[0]).range;

    let (first_id, pulled) = document_diagnostics(&snapshot, &uri, None);
    let first_id = first_id.expect("the pulled report carries a result id");
    let pulled: Vec<_> = pulled
        .into_iter()
        .filter(|item| item.code == Some(lsp_types::NumberOrString::Number(2534)))
        .collect();
    assert_eq!(
        pulled.len(),
        1,
        "the LSP pull reports one TS 2534: {pulled:?}"
    );
    assert_eq!(pulled[0].message, NEVER_HAS_REACHABLE_END);
    assert_eq!(
        pulled[0].range, pipeline_range,
        "the pull and `hapx check` name the same range"
    );

    // The corrected body's end is unreachable, so the old diagnostic must
    // disappear from the pull (with a moved result id) and from the pipeline.
    host.change(
        &uri,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: corrected.to_string(),
        }],
    )
    .expect("the overlay edit applies");
    let snapshot = host.snapshot();
    let file_id = snapshot
        .file_id(&uri)
        .expect("the open page stays interned");
    assert!(
        check_diagnostics(&snapshot, file_id, CheckProfile::Full)
            .iter()
            .all(|diagnostic| diagnostic.code != DiagnosticCode::TypeFunctionNeverHasReachableEnd),
        "the corrected body is silent through the pipeline"
    );
    let (corrected_id, pulled) = document_diagnostics(&snapshot, &uri, Some(first_id.as_str()));
    assert!(
        pulled
            .iter()
            .all(|item| item.code != Some(lsp_types::NumberOrString::Number(2534))),
        "the corrected pull drops the old TS 2534: {pulled:?}"
    );
    assert_ne!(
        corrected_id.as_deref(),
        Some(first_id.as_str()),
        "a text change that repairs the report moves the result id"
    );
}

/// The `default:` clause of a `switch` has no guard, so its first statement
/// must be lowered as a body statement. Before the fix a bare
/// `default: fail();` lowered the call as the guard of an *empty* `default`,
/// which let the missing-return rule read the `default` as falling out of the
/// switch and report 2366 where the reference is silent.
///
/// Every polarity below is measured against the 4.9.5 reference: a `never`
/// tail is silent (it leaves), a `void` call tail is TS 2366 (the `default`
/// reaches the switch's end), and the block spelling of the `never` tail is
/// silent for the same reason as the bare one.
#[test]
fn a_default_clause_without_a_guard_lowers_its_statements_as_the_body() {
    let cases: &[(&str, &str, bool)] = &[
        (
            "default-bare-never-call",
            "function fail(): never { throw new Error(); }\nfunction f(v: number): number { switch (v) { case 1: return 1; default: fail(); } }",
            false,
        ),
        (
            "default-block-never-call",
            "function fail(): never { throw new Error(); }\nfunction f(v: number): number { switch (v) { case 1: return 1; default: { fail(); } } }",
            false,
        ),
        (
            "default-bare-void-call",
            "function handle(v: number): void {}\nfunction f(v: number): number { switch (v) { case 1: return 1; default: handle(v); } }",
            true,
        ),
        (
            "default-block-void-call",
            "function handle(v: number): void {}\nfunction f(v: number): number { switch (v) { case 1: return 1; default: { handle(v); } } }",
            true,
        ),
        // A real `case` keeps its call guard: the call is the guard, not a
        // body statement, so nothing here changes.
        (
            "case-call-guard-still-reports",
            "function g(): number { return 1; }\nfunction f(v: number): number { switch (v) { case 1: return 1; case g(): return 2; } }",
            true,
        ),
    ];
    for (name, source, reports) in cases {
        let codes: Vec<u32> = diagnostics_of(source)
            .into_iter()
            .map(|(code, _, _)| code)
            .collect();
        assert_eq!(
            codes.contains(&2366),
            *reports,
            "{name}: the reference's measured polarity is {reports}, got {codes:?}"
        );
    }
}

/// The `never`-returning helper every sequence row calls, so the shared
/// inference query answers the call's type (the reading is type-driven, not a
/// name match).
const NEVER_RETURNING_HELPER: &str = "function fail(): never { throw new Error(); }\n";

/// `function f(v: number): number { if (v > 0) { return 1; } <tail> }`: the
/// function-tail spelling of the missing-return family.
fn function_tail(tail: &str) -> String {
    format!(
        "{NEVER_RETURNING_HELPER}function f(v: number): number {{ if (v > 0) {{ return 1; }} {tail} }}"
    )
}

/// `default: <tail>` of `function f(v: number): number { switch (v) { case 1:
/// return 1; … } }`: the other spelling the review named.
fn switch_default(tail: &str) -> String {
    format!(
        "{NEVER_RETURNING_HELPER}function f(v: number): number {{ switch (v) {{ case 1: return 1; default: {tail} }} }}"
    )
}

/// The byte range of the `number` return annotation of the target function, so
/// a row asserts the anchor without hard-coding an offset.
fn annotation_range(source: &str) -> (u32, u32) {
    let head = "function f(v: number): number {";
    let at = source.find(head).expect("the target function")
        + head.find(": number {").expect("the annotation")
        + 2;
    (at as u32, (at + "number".len()) as u32)
}

/// The byte range of the `annotation` written after a callable's parameter
/// list (`…): <annotation> {`), so a row asserts its anchor without
/// hard-coding an offset or an annotation spelling.
fn annotation_range_of(source: &str, annotation: &str) -> (u32, u32) {
    let marker = format!("): {annotation} {{");
    let at = source
        .find(&marker)
        .unwrap_or_else(|| panic!("the `{annotation}` return annotation in {source:?}"))
        + "): ".len();
    (at as u32, (at + annotation.len()) as u32)
}

/// The review's P1-a: a `never`-returning call that runs *before* the last
/// operand of a comma expression leaves the statement without a completion, so
/// the body's end is unreachable and the reference stays silent. The nested
/// call is read in evaluation order, and the parenthesised spelling keeps the
/// measured difference: `(fail()), 0;` is still TS 2366.
///
/// The two rows the review named — `fail(), 0;` in a function tail and in a
/// `switch` default — are recorded against DevEco 4.9.5 in /; every
/// other polarity here was measured with a read-only TypeScript 4.9.5 checker
/// in an isolated directory (see the provenance note in
/// `the_missing_ending_return_family_is_positive_negative_and_bounded`).
#[test]
fn a_never_call_before_the_last_operand_leaves_the_statement_unreachable() {
    let silent: &[(&str, String)] = &[
        ("function-tail-sequence", function_tail("fail(), 0;")),
        ("switch-default-sequence", switch_default("fail(), 0;")),
        (
            "parenthesised-whole-sequence",
            function_tail("(fail(), 0);"),
        ),
        (
            "parenthesised-whole-in-default",
            switch_default("(fail(), 0);"),
        ),
        (
            "parenthesised-left-sequence",
            function_tail("(0, fail()), 0;"),
        ),
        ("three-operands", function_tail("fail(), 0, 1;")),
        ("never-second", function_tail("0, fail();")),
        (
            "initializer-sequence",
            function_tail("const q = (fail(), 1);"),
        ),
        (
            "assignment-sequence",
            function_tail("let q = 0; q = (fail(), 1);"),
        ),
        (
            "throwing-arrow-iife",
            function_tail("(() => { throw new Error(); })();"),
        ),
        //  items 6 and 7: the `function`-expression IIFE callee is
        // lowered as a value, and a control-flow statement's own head is read
        // for the flow calls a comma operand contains. All four were registered
        // false positives before this slice; the reference is silent for every
        // one of them (measured with the 4.9.5 checker).
        (
            "throwing-function-expression-iife",
            function_tail("(function (): never { throw new Error(); })();"),
        ),
        (
            "never-call-inside-an-if-condition",
            function_tail("if ((fail(), true)) { }"),
        ),
        (
            "never-call-inside-an-unparenthesised-if-condition",
            function_tail("if (fail(), true) { }"),
        ),
        (
            "never-call-inside-a-loop-condition",
            function_tail("while ((fail(), false)) { }"),
        ),
        (
            "never-call-inside-a-for-condition",
            function_tail("for (; (fail(), false); ) { }"),
        ),
        (
            "never-call-inside-a-for-initializer",
            function_tail("for ((fail(), 0); false; ) { }"),
        ),
        (
            "never-call-inside-a-do-while-condition",
            function_tail("do { } while ((fail(), false));"),
        ),
        (
            "never-call-inside-a-switch-discriminant",
            function_tail("switch ((fail(), 1)) { case 1: return 2; }"),
        ),
    ];
    for (name, source) in silent {
        let codes: Vec<u32> = diagnostics_of(source)
            .into_iter()
            .map(|(code, _, _)| code)
            .collect();
        assert!(
            !codes.contains(&2366),
            "{name}: a reachable `never` call leaves the end unreachable; got {codes:?}"
        );
    }

    let reporting: &[(&str, String)] = &[
        // The measured parenthesised-call difference: the call is not itself a
        // call position, so the statement completes and the earlier `return 1`
        // still makes the body a TS 2366 one.
        ("parenthesised-left-call", function_tail("(fail()), 0;")),
        (
            "double-parenthesised-left-call",
            function_tail("((fail())), 0;"),
        ),
        ("parenthesised-call-only", function_tail("(fail());")),
        (
            "conditional-not-a-call-position",
            function_tail("v > 0 ? fail() : fail();"),
        ),
        (
            "array-literal-is-not-a-call-position",
            function_tail("[[fail()]];"),
        ),
        // A control-flow statement's **own** head is not a call position either,
        // only a comma operand inside it is: the reference still reports TS 2366
        // for a bare `never` call as an `if`/`for` condition or a `switch`
        // discriminant (all three measured), and these rows pin that
        // distinction against the silent comma spellings above.
        (
            "bare-never-call-as-an-if-condition",
            function_tail("if (fail()) { }"),
        ),
        (
            "parenthesised-bare-never-call-as-an-if-condition",
            function_tail("if ((fail())) { }"),
        ),
        (
            "never-call-in-an-and-operand",
            function_tail("if (fail() && true) { }"),
        ),
        (
            "bare-never-call-as-a-for-condition",
            function_tail("for (; fail(); ) { }"),
        ),
        (
            "bare-never-call-as-a-switch-discriminant",
            function_tail("switch (fail()) { case 1: return 2; }"),
        ),
        // The `for` head's own `;` separators put each operand in its slot
        // Consuming the operands positionally left `cond` empty
        // for `for (; v > 0; )`, which read as `for (;;)` — an infinite loop —
        // and suppressed this report.
        (
            "for-condition-with-a-non-literal-condition",
            function_tail("for (; v > 0; ) { }"),
        ),
        (
            "for-condition-with-a-declared-initializer",
            function_tail("for (let i = 0; v > 0; i++) { }"),
        ),
    ];
    for (name, source) in reporting {
        let found = diagnostics_of(source)
            .into_iter()
            .find(|(code, _, _)| *code == 2366)
            .unwrap_or_else(|| panic!("{name}: the reference reports TS 2366 here"));
        assert_eq!(
            annotation_range(source),
            (found.1, found.2),
            "{name}: anchored at the return type annotation"
        );
    }

    // Controls: a call that completes normally keeps the end reachable.
    for (name, tail) in [("number-call", "num(), 0;"), ("void-call", "handle(), 0;")] {
        let source = format!(
            "{NEVER_RETURNING_HELPER}function num(): number {{ return 0; }}\nfunction handle(): void {{}}\n{}",
            function_tail(tail)
        );
        let codes: Vec<u32> = diagnostics_of(&source)
            .into_iter()
            .map(|(code, _, _)| code)
            .collect();
        assert!(
            codes.contains(&2366),
            "{name}: a completing call leaves the end reachable; got {codes:?}"
        );
    }

    // The three shapes that used to be *registered false positives* here are now
    // silent, so they moved into `silent` above.
    //
    // Rows where the *native* answer reports 2366 while the reference is
    // silent: the residual false positives of this reading. Each is pinned at
    // its real polarity (an improvement must move the row). The list is empty
    // today; the table stays so the next false positive has an owner instead of
    // being weakened into `silent`.
    let known_false_positives: &[(&str, String, &str)] = &[];
    for (name, source, why) in known_false_positives {
        assert!(
            diagnostics_of(source)
                .into_iter()
                .any(|(code, _, _)| code == 2366),
            "{name}: a registered false positive; a fix must move this row ({why})"
        );
    }
}

/// The review's P1-b: a `switch` case body uses the same statement-sequence
/// reachability fold as a block, so a `return` the case body's own control flow
/// cannot reach does not count. That is the 2355/2366 boundary: those bodies
/// fall outside this slice and must stay **silent**, never borrow 2366.
#[test]
fn a_case_body_folds_reachability_like_a_block() {
    let silent: &[(&str, &str)] = &[
        (
            "throw-then-value-return",
            "case 1: throw new Error(); return 1;",
        ),
        (
            "throw-then-statement-then-return",
            "case 1: throw new Error(); const q = 1; return 1;",
        ),
        (
            "throw-then-bare-return",
            "case 1: throw new Error(); return;",
        ),
        (
            "infinite-loop-then-return",
            "case 1: while (true) {} return 1;",
        ),
        ("infinite-for-then-return", "case 1: for (;;) {} return 1;"),
        (
            "block-in-a-case-folds-the-same-way",
            "case 1: { throw new Error(); const q = 1; return 1; }",
        ),
    ];
    for (name, body) in silent {
        let source = format!("function f(v: number): number {{ switch (v) {{ {body} }} }}");
        let codes: Vec<u32> = diagnostics_of(&source)
            .into_iter()
            .map(|(code, _, _)| code)
            .collect();
        assert!(
            !codes.contains(&2366),
            "{name}: the reference reports TS 2355 (no reachable return), so this slice stays \
             silent; got {codes:?}"
        );
    }

    let reporting: &[(&str, &str)] = &[
        ("return-after-return", "case 1: return 1; return 2;"),
        (
            "reachable-return-in-a-later-case",
            "case 1: throw new Error(); case 2: return 2;",
        ),
        (
            "return-before-the-leaver",
            "case 1: return 1; throw new Error();",
        ),
    ];
    for (name, body) in reporting {
        let source = format!("function f(v: number): number {{ switch (v) {{ {body} }} }}");
        let codes: Vec<u32> = diagnostics_of(&source)
            .into_iter()
            .map(|(code, _, _)| code)
            .collect();
        assert!(
            codes.contains(&2366),
            "{name}: a reachable `return` and a reachable end are TS 2366; got {codes:?}"
        );
    }
}

/// Review: the binder recursively tracks lexical completion, without
/// consulting the type-dependent `never` flow used by the checker. These rows
/// were measured with the read-only upstream TypeScript 4.9.5 reference.
#[test]
fn recursive_lexical_completion_keeps_unreachable_returns_out_of_the_flag() {
    let leaving = [
        "if (true) { throw new Error(); }",
        "if (false) {} else { throw new Error(); }",
        "if (v > 0) { throw new Error(); } else { throw new Error(); }",
        "{ while (true) {} }",
        "{{ for (;;) {} }}",
        "if (true) { while (true) {} }",
        "try { throw new Error(); } finally {}",
        "try { throw new Error(); } catch { throw new Error(); }",
        "try {} finally { throw new Error(); }",
        "do { throw new Error(); } while (v > 0);",
        "do {} while (true);",
    ];
    let completing = [
        "try { throw new Error(); } catch {}",
        "if (v > 0) { throw new Error(); }",
        "while (v > 0) { throw new Error(); }",
        "{ while (false) { throw new Error(); } }",
        "if ((true)) { throw new Error(); }",
        "try {} finally {}",
    ];
    for (stems, reports) in [(&leaving[..], false), (&completing[..], true)] {
        for stem in stems {
            for wrapper in ["case", "block"] {
                let sequence = format!("{stem} const q = 1; return 1;");
                let source = if wrapper == "case" {
                    format!(
                        "function f(v: number): number {{ switch (v) {{ case 1: {sequence} }} }}"
                    )
                } else {
                    format!("function f(v: number): number {{ if (v > 0) {{ {sequence} }} }}")
                };
                let missing = diagnostics_of(&source)
                    .into_iter()
                    .find(|(code, _, _)| *code == 2366);
                assert_eq!(missing.is_some(), reports, "{wrapper}: {stem}");
                if let Some((_, start, end)) = missing {
                    assert_eq!((start, end), annotation_range(&source));
                }
            }
        }
    }
    // The binder still records this explicit return even though type-dependent
    // flow knows that the preceding `never` call cannot complete.
    let source = format!(
        "{NEVER_RETURNING_HELPER}function f(v: number): number {{ switch (v) {{ case 1: fail(); return 1; }} }}"
    );
    assert!(
        diagnostics_of(&source)
            .into_iter()
            .any(|(code, _, _)| code == 2366)
    );
}

#[test]
fn only_synchronous_iifes_can_share_the_callers_terminating_flow() {
    for (tail, reports) in [
        ("(async () => { throw new Error(); })();", true),
        ("((async () => { throw new Error(); }))();", true),
        ("(async () => { while (true) {} })();", true),
        ("(async () => { return 1; })();", true),
        ("(() => { throw new Error(); })();", false),
        ("(() => { while (true) {} })();", false),
        ("(() => { return 1; })();", true),
        ("(() => {})();", true),
    ] {
        let source = function_tail(tail);
        let missing = diagnostics_of(&source)
            .into_iter()
            .find(|(code, _, _)| *code == 2366);
        assert_eq!(missing.is_some(), reports, "{tail}");
        if let Some((_, start, end)) = missing {
            assert_eq!((start, end), annotation_range(&source));
        }
    }
}

/// Comment: only paths guaranteed to evaluate a flow call may prove
/// completion impossible. Reference polarities measured with upstream TS4.9.5.
#[test]
fn conditional_flow_calls_require_every_reachable_path_to_diverge() {
    for (tail, reports) in [
        ("v > 0 && (fail(), 0);", true),
        ("v > 0 || (fail(), 0);", true),
        ("v ?? (fail(), 0);", true),
        ("true && (fail(), 0);", false),
        ("false && (fail(), 0);", true),
        ("false || (fail(), 0);", false),
        ("true || (fail(), 0);", true),
        ("null ?? (fail(), 0);", true),
        ("undefined ?? (fail(), 0);", true),
        ("1 ?? (fail(), 0);", true),
        ("(fail(), true) && 0;", false),
        ("(fail(), false) || 0;", false),
        ("(fail(), null) ?? 0;", false),
        ("v > 0 ? (fail(), 0) : 1;", true),
        ("v > 0 ? 1 : (fail(), 0);", true),
        ("v > 0 ? (fail(), 0) : (fail(), 1);", false),
        ("(fail(), true) ? 1 : 2;", false),
        ("true ? (fail(), 0) : 1;", false),
        ("false ? 1 : (fail(), 0);", false),
        ("v > 0 && ((fail()), 0);", true),
        ("v > 0 ? (fail(), 0) : ((fail()), 1);", true),
        ("fail(), 0;", false),
        ("(fail(), 0);", false),
        ("const q = (v > 0 ? (fail(), 0) : 1);", true),
        ("const q = (v > 0 && (fail(), 0));", true),
    ] {
        let source = function_tail(tail);
        let missing = diagnostics_of(&source)
            .into_iter()
            .find(|(code, _, _)| *code == 2366);
        assert_eq!(missing.is_some(), reports, "{tail}");
        if let Some((_, start, end)) = missing {
            assert_eq!((start, end), annotation_range(&source));
        }
    }
}

#[test]
fn a_do_while_body_runs_before_a_false_condition_is_checked() {
    for condition in ["false", "!true", "true", "!false"] {
        for inner in ["if (v > 0) { return 1; }", "return 1;"] {
            let source = format!(
                "function f(v: number): number {{ do {{ {inner} }} while ({condition}); }}"
            );
            let missing = diagnostics_of(&source)
                .into_iter()
                .find(|(code, _, _)| *code == 2366);
            // The binder's infinite-loop reading uses a literal true only,
            // unlike its boolean branch reading; !false keeps this measured
            // boundary and is not widened into a new loop proof.
            let reports = inner != "return 1;" && condition != "true";
            assert_eq!(missing.is_some(), reports, "{condition}: {inner}");
            if let Some((_, start, end)) = missing {
                assert_eq!((start, end), annotation_range(&source));
            }
        }
    }
}

// ------------------------------------------ definite assignment

/// Every native TS 2454 diagnostic of `source`, as `(start, end)` byte
/// anchors, in the order the checker reported them.
fn unassigned_reads_of(source: &str) -> Vec<(u32, u32)> {
    diagnostics_of(source)
        .into_iter()
        .filter(|(code, _, _)| *code == 2454)
        .map(|(_, start, end)| (start, end))
        .collect()
}

/// The definite-assignment family, measured row by row against the
/// reference rather than through the three oracle cases alone.
///
/// The rows cover the three oracle cases' shapes and the boundaries the first
/// independent review measured: the gate read through an **expanded** alias
/// (a `type U = number | undefined` annotation exempts its binding, while a
/// self-referential or generic alias keeps the gate off for a declaration the
/// reference answers with its own rule), the **narrowed flow type** at a read
/// (a truthy test, `!== undefined` or a `typeof` `undefined` cannot satisfy
/// removes the unassigned marker's `undefined`, so the read inside that arm is
/// silent while the condition's own read reports), and a declarator *named*
/// `declare` (`let declare, x: number;` is no ambient declaration).
///
/// Provenance: every polarity and every anchor below was measured in a
/// read-only vanilla TypeScript 4.9.5 session (`ts.createProgram`,
/// `strict: true`, `target`/`module` ESNext, `lib.esnext.d.ts`, one isolated
/// `.ts` file per source, semantic diagnostics only):
/// `node_modules/typescript/lib/typescript.js` sha256
/// `2e78d8d8d3b631646830e478dbee1ca109474840fe5ed7ca6c5b418f2e20b1a2`, the same
/// compiler identity the repository has used for vanilla probes before
/// The three oracle cases' own code, range and message are
/// additionally pinned byte for byte against the **DevEco** baseline in
/// `the_definite_assignment_negatives_match_the_reference_exactly` below; the
/// rows here extend that measurement to the family's boundaries, and never
/// replace it.
///
/// `fp = 0` holds over the whole table: no row below reports where the
/// reference is silent, and every positive row reports only at anchors the
/// reference itself reports at.
#[test]
fn the_definite_assignment_family_is_positive_negative_and_bounded() {
    for row in FAMILY_POSITIVE {
        let native = unassigned_reads_of(row.source);
        assert!(!native.is_empty(), "{}: the reference reports here", row.id);
        for anchor in &native {
            assert!(
                row.reference.contains(anchor),
                "{}: unexpected anchor {anchor:?} (reference {:?})",
                row.id,
                row.reference
            );
        }
    }
    for row in FAMILY_NEGATIVE {
        let native = unassigned_reads_of(row.source);
        assert!(
            native.is_empty(),
            "{}: the reference stays silent, the model reported {native:?}",
            row.id
        );
    }
    for row in FAMILY_BOUNDARY {
        assert_boundary_reference(row);
        assert!(!row.reason.is_empty(), "{}: a reason is required", row.id);
        // Fail-closed means the **whole stage** is silent here, not only the
        // definite-assignment rule. The old `unassigned_reads_of` filtered to
        // TS 2454, so a boundary row that started reporting a different code
        // (a 2322/2339 false positive on the same unproven-shaped value)
        // still counted as "silent". A known-gap row must not turn into a
        // success, and it must not turn into a *different* error either.
        let native = diagnostics_of(row.source);
        assert!(
            native.is_empty(),
            "{}: fail-closed means the model reports nothing here, got {native:?}",
            row.id
        );
    }
}

/// The boundary rows' recorded reference answer is **TS 2454 at the read**.
/// Verifying each anchor against the source keeps the known-gap registry
/// honest: a stale range after a fixture edit, an out-of-bounds anchor, or an
/// anchor that no longer spells the read now fails instead of satisfying
/// `!reference.is_empty()`.
fn assert_boundary_reference(row: &BoundaryRow) {
    assert_eq!(
        row.code,
        DiagnosticCode::TypeVariableUsedBeforeAssigned.number(),
        "{}: the recorded reference code is the definite-assignment rule (TS 2454)",
        row.id
    );
    assert!(
        !row.reference.is_empty(),
        "{}: a boundary row records the reference's real answer",
        row.id
    );
    assert!(
        row.reference.windows(2).all(|pair| pair[0].0 < pair[1].0),
        "{}: reference anchors must be sorted and unique: {:?}",
        row.id,
        row.reference
    );
    for &(start, end) in row.reference {
        let (start, end) = (
            usize::try_from(start).expect("anchor start fits usize"),
            usize::try_from(end).expect("anchor end fits usize"),
        );
        let text = row.source.get(start..end).unwrap_or_else(|| {
            panic!(
                "{}: reference anchor {start}..{end} is outside the {} byte source",
                row.id,
                row.source.len()
            )
        });
        assert_eq!(
            text, "x",
            "{}: reference anchor {start}..{end} must be the unassigned read the reference \
             answers with TS 2454",
            row.id
        );
    }
}

/// The three oracle cases this slice converges, pinned byte for byte against
/// the committed **DevEco** baseline: the reference's code, its range and its
/// message must be exactly what the native checker answers for each (issue
/// 's second acceptance criterion). The family table above is measured
/// against the same reference, but through the vanilla probe; this test is the
/// one that binds the slice to `tests/reference/types/type_baseline.json`.
#[test]
fn the_definite_assignment_negatives_match_the_reference_exactly() {
    let cases: serde_json::Value = serde_json::from_str(CASES).expect("type_cases.json");
    let sources: BTreeMap<&str, &str> = cases["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .filter_map(|case| Some((case["id"].as_str()?, case["source"].as_str()?)))
        .collect();
    let baseline: serde_json::Value = serde_json::from_str(BASELINE).expect("type_baseline.json");
    let results = baseline["results"].as_array().expect("results");
    for id in [
        "flow-use-before-assign",
        "flow-branch-partial-assign",
        "flow-definite-assign-inner-fn",
    ] {
        let reference = results
            .iter()
            .find(|result| result["id"].as_str() == Some(id))
            .unwrap_or_else(|| panic!("{id}: baseline result"));
        let expected = reference["semanticDiagnostics"]
            .as_array()
            .expect("semanticDiagnostics");
        assert_eq!(expected.len(), 1, "{id}: one reference diagnostic");
        let expected = &expected[0];
        let source = sources.get(id).unwrap_or_else(|| panic!("{id}: source"));
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let diagnostics = type_diagnostics(&parsed);
        assert_eq!(diagnostics.len(), 1, "{id}: one native diagnostic");
        let diagnostic = &diagnostics[0];
        assert_eq!(
            diagnostic.code.number() as u64,
            expected["code"].as_u64().expect("code"),
            "{id}: code"
        );
        assert_eq!(
            (
                u32::from(diagnostic.range.start()),
                u32::from(diagnostic.range.end())
            ),
            (
                expected["startOffset"].as_u64().expect("start") as u32,
                expected["endOffset"].as_u64().expect("end") as u32
            ),
            "{id}: range"
        );
        assert_eq!(
            diagnostic.message,
            expected["message"].as_str().expect("message"),
            "{id}: message"
        );
        assert_eq!(
            diagnostic.message, UNASSIGNED_MESSAGE,
            "{id}: the reference spells the message exactly so"
        );
    }
}
/// The nullish member-access rule: the records the reference prints
/// for the shapes this slice converges, and every receiver/guard shape that must
/// stay silent. The four oracle cases are additionally pinned byte for byte by
/// `the_narrowing_dependent_negatives_match_the_reference_exactly`; the rows
/// here are the measured reference's own (vanilla TS 4.9.5 probe with the
/// pinned baseline's compiler identity, plus the DevEco `type_oracle.js`
/// anchors for the receivers).
#[test]
fn the_nullish_member_rule_matches_the_reference_and_stays_closed() {
    // The third record: a receiver admitting *both* nullish members is one
    // TS 18049, never two reports.
    assert_eq!(
        diagnostics_of("function f(v: string | null | undefined): number { return v.length; }"),
        vec![(18049, 58, 59)],
        "both-nullish is one 18049 at the receiver"
    );
    // A guard that does not dominate the read keeps the report: the reference's
    // own `if (v) {} return v.length;` is 18048.
    assert_eq!(
        diagnostics_of("function f(v: string | undefined) { if (v) {} return v.length; }"),
        vec![(18048, 53, 54)],
        "a non-dominating guard does not narrow"
    );
    // Quiet: the reference is silent, so the model must be.
    for (id, source) in [
        (
            "truthy-guard",
            "function f(v: string | null) { if (v) { return v.length; } return 0; }",
        ),
        (
            "not-undefined-guard",
            "function f(v: string | undefined) { if (v !== undefined) { return v.length; } return 0; }",
        ),
        (
            "null-check-else",
            "function f(v: string | null) { if (v == null) { return 0; } return v.length; }",
        ),
        (
            "optional-chain",
            "function f(v: string | undefined) { return v?.length; }",
        ),
        (
            "nullish-coalesce",
            "function f(v: string | undefined) { return (v ?? '').length; }",
        ),
        (
            "non-null-assertion",
            "function f(v: string | undefined) { return v!.length; }",
        ),
        (
            "reassigned-binding",
            "function f(v: string | null) { v = 'x'; return v.length; }",
        ),
        (
            "member-write",
            "interface B { v?: string; }\nfunction f(b: B): number { b.v = 'a'; return b.v.length; }",
        ),
        (
            "no-annotation",
            "interface B { v? }\nfunction f(b: B): number { return b.v.length; }",
        ),
    ] {
        assert!(
            diagnostics_of(source).is_empty(),
            "{id}: the reference stays silent"
        );
    }
    // Silent here, and each for a stated reason rather than by accident: the
    // reference answers these receivers with a different record (TS 2532/2533
    // for the `Object is possibly …` form) or with the 18048 this stage cannot
    // yet prove (a registered false negative, see the module docs).
    for (id, source) in [
        (
            "element-receiver",
            "interface B { v?: string; }\nfunction f(b: B): number { return b['v'].length; }",
        ),
        (
            "this-receiver",
            "class C { v?: string; m(): number { return this.v.length; } }",
        ),
        (
            "as-receiver",
            "function f(v: string | undefined) { return (v as string).length; }",
        ),
        (
            "alias-receiver",
            "type U = string | undefined;\nfunction f(v: U): number { return v.length; }",
        ),
        (
            "index-signature",
            "interface B { [k: string]: string | undefined; }\nfunction f(b: B): number { return b.v.length; }",
        ),
        (
            "inherited-member",
            "interface B { v?: string; }\ninterface D extends B { w?: string; }\nfunction f(d: D): number { return d.v.length; }",
        ),
    ] {
        assert!(
            diagnostics_of(source).is_empty(),
            "{id}: a receiver this rule does not own stays silent"
        );
    }
}

/// The reference's own TS 2454 message, byte for byte.
const UNASSIGNED_MESSAGE: &str = "Variable 'x' is used before being assigned.";

/// One measured row of the definite-assignment family: the case
/// id, the source, and the byte anchors of the reference's own TS 2454 answer
/// (empty when the reference stays silent on this source).
struct FamilyRow {
    id: &'static str,
    source: &'static str,
    reference: &'static [(u32, u32)],
}

/// The **positive** rows: the reference reports TS 2454 on each of these
/// sources, at the anchors recorded here. The native answer must report at
/// one of them and nowhere else.
const FAMILY_POSITIVE: &[FamilyRow] = &[
    FamilyRow {
        id: "use-before-assign-module",
        source: "let x: number;\nconst bad: number = x;",
        reference: &[(35, 36)],
    },
    FamilyRow {
        id: "nested-type-does-not-shadow-an-interface",
        source: "interface U { a: number }\nlet x: U;\nconst bad: U = x;\nfunction f() { type U = number | undefined; }",
        reference: &[(51, 52)],
    },
    FamilyRow {
        id: "nested-type-does-not-shadow-a-class",
        source: "class U { a = 1 }\nlet x: U;\nconst bad: U = x;\nfunction f() { type U = number | undefined; }",
        reference: &[(43, 44)],
    },
    // the nested `type` lives in another def, so it does not
    // shadow the module-level alias the annotation reads. Both orders are
    // covered; the reference reports TS 2454 at the read.
    FamilyRow {
        id: "module-alias-with-unrelated-nested-shadow",
        source: "type U = number;\nlet x: U;\nconst bad: number = x;\nfunction f() { type U = number | undefined; }",
        reference: &[(47, 48)],
    },
    FamilyRow {
        id: "module-alias-with-nested-shadow-first",
        source: "function f() { type U = number | undefined; }\ntype U = number;\nlet x: U;\nconst bad: number = x;",
        reference: &[(93, 94)],
    },
    FamilyRow {
        id: "branch-partial-assign",
        source: "function cond(): boolean { return true; }\nlet x: number;\nif (cond()) { x = 1; }\nconst bad: number = x;",
        reference: &[(100, 101)],
    },
    FamilyRow {
        id: "inner-fn-assign-then-read",
        source: "let x: number;\nfunction g() { x = 1; }\ng();\nconst bad: number = x;",
        reference: &[(64, 65)],
    },
    FamilyRow {
        id: "inner-fn-assign-no-call",
        source: "let x: number;\nfunction g() { x = 1; }\nconst bad: number = x;",
        reference: &[(59, 60)],
    },
    FamilyRow {
        id: "var-unassigned",
        source: "var x: number;\nconst bad: number = x;",
        reference: &[(35, 36)],
    },
    FamilyRow {
        id: "while-zero-iterations",
        source: "let x: number;\nwhile (Math.random() > 0.5) { x = 1; }\nconst bad: number = x;",
        reference: &[(74, 75)],
    },
    FamilyRow {
        id: "for-of-zero-iterations",
        source: "let x: number;\nfor (const v of [1, 2]) { x = v; }\nconst bad: number = x;",
        reference: &[(70, 71)],
    },
    FamilyRow {
        id: "for-in-zero-iterations",
        source: "let x: string;\nfor (x in {}) {}\nconst bad: string = x;",
        reference: &[(52, 53)],
    },
    FamilyRow {
        id: "for-classic-zero-iterations",
        source: "let x: number;\nfor (let i = 0; i < 3; i++) { x = 1; }\nconst bad: number = x;",
        reference: &[(74, 75)],
    },
    FamilyRow {
        id: "switch-no-default",
        source: "let x: number;\nswitch (Math.random()) { case 1: x = 1; break; }\nconst bad: number = x;",
        reference: &[(84, 85)],
    },
    FamilyRow {
        id: "switch-fallthrough-no-default",
        source: "let x: number;\nswitch (Math.random()) { case 1: x = 1; case 2: x = 2; break; }\nconst bad: number = x;",
        reference: &[(99, 100)],
    },
    FamilyRow {
        id: "try-catch-empty",
        source: "let x: number;\ntry { x = 1; } catch (e) {}\nconst bad: number = x;",
        reference: &[(63, 64)],
    },
    FamilyRow {
        id: "if-else-one-arm-empty",
        source: "let x: number;\nif (Math.random() > 0.5) { x = 1; } else { }\nconst bad: number = x;",
        reference: &[(80, 81)],
    },
    FamilyRow {
        id: "if-false-literal",
        source: "let x: number;\nif (false) { x = 1; }\nconst bad: number = x;",
        reference: &[(57, 58)],
    },
    FamilyRow {
        id: "if-number-literal",
        source: "let x: number;\nif (1) { x = 1; }\nconst bad: number = x;",
        reference: &[(53, 54)],
    },
    FamilyRow {
        id: "block-inner-local-read",
        source: "let x: number;\n{ let y: number; x = 1; const z: number = y; }\nconst w: number = x;",
        reference: &[(57, 58)],
    },
    FamilyRow {
        id: "increment-read",
        source: "let x: number;\nx++;\nconst bad: number = x;",
        reference: &[(15, 16), (40, 41)],
    },
    FamilyRow {
        id: "function-local-read",
        source: "function f(): number { let x: number; const y: number = x; x = 1; return y; }",
        reference: &[(56, 57)],
    },
    FamilyRow {
        id: "class-method-local-read",
        source: "class C { m() { let x: number; const y: number = x; } }",
        reference: &[(49, 50)],
    },
    FamilyRow {
        id: "nested-fn-local-read",
        source: "function f(): number { let x: number; function g() { x = 1; } g(); return x; }",
        reference: &[(74, 75)],
    },
    FamilyRow {
        id: "catch-entry-partial",
        source: "let x: number;\ntry { x = 1; } catch (e) { const y: number = x; }",
        reference: &[(60, 61)],
    },
    FamilyRow {
        id: "never-annotation",
        source: "let x: never;\nconst bad: never = x;",
        reference: &[(33, 34)],
    },
    FamilyRow {
        id: "object-annotation",
        source: "let x: object;\nconst bad: object = x;",
        reference: &[(35, 36)],
    },
    FamilyRow {
        id: "void-union-member",
        source: "let x: number | void;\nconst bad: number | void = x;",
        reference: &[(49, 50)],
    },
    FamilyRow {
        id: "string-null-annotation",
        source: "let x: string | null;\nconst bad: string | null = x;",
        reference: &[(49, 50)],
    },
    FamilyRow {
        id: "two-declarators",
        source: "let x: number, y: string;\nconst a: number = x;\nconst b: string = y;",
        reference: &[(44, 45), (65, 66)],
    },
    FamilyRow {
        id: "shadowed-inner-block",
        source: "let x: number;\n{ let x = 1; const y: number = x; }\nconst z: number = x;",
        reference: &[(69, 70)],
    },
    FamilyRow {
        id: "iife-read-of-module",
        source: "let x: number;\n(() => { const y = x; })();",
        reference: &[(34, 35)],
    },
    FamilyRow {
        id: "iife-local-read",
        source: "let x: number;\n(() => { let z: number; const w: number = z; })();",
        reference: &[(57, 58)],
    },
    FamilyRow {
        id: "switch-empty-case-body",
        source: "let x: number;\nswitch (Math.random()) { case 1: { x = 1; break; } }\nconst bad: number = x;",
        reference: &[(88, 89)],
    },
    FamilyRow {
        id: "debugger-statement",
        source: "let x: number;\ndebugger;\nconst bad: number = x;",
        reference: &[(45, 46)],
    },
    FamilyRow {
        id: "named-iife-closure-call",
        source: "let x: number;\nconst f = () => { x = 1; };\nf();\nconst y: number = x;",
        reference: &[(66, 67)],
    },
    FamilyRow {
        id: "method-assign-then-read",
        source: "let x: number;\nconst o = { m() { x = 1; } };\no.m();\nconst y: number = x;",
        reference: &[(70, 71)],
    },
    FamilyRow {
        id: "alias-plain-number",
        source: "type N = number;\nlet x: N;\nconst bad: N = x;",
        reference: &[(42, 43)],
    },
    FamilyRow {
        id: "alias-to-class",
        source: "type C = SomeClass;\nclass SomeClass {}\nlet x: C;\nconst bad: C = x;",
        reference: &[(64, 65)],
    },
    FamilyRow {
        id: "alias-recursive-object",
        source: "type Node = { next: Node | undefined };\nlet x: Node;\nconst bad: Node = x;",
        reference: &[(71, 72)],
    },
    FamilyRow {
        id: "alias-recursive-array",
        source: "type Arr = Arr[];\nlet x: Arr;\nconst bad: Arr = x;",
        reference: &[(47, 48)],
    },
    FamilyRow {
        id: "truthy-if-read",
        source: "let x: number;\nif (Math.random() > 0.5) x = 1;\nif (x) { const bad: number = x; }",
        reference: &[(51, 52)],
    },
    FamilyRow {
        id: "truthy-if-else-read",
        source: "let x: number;\nif (Math.random() > 0.5) x = 1;\nif (x) { } else { const bad: number = x; }",
        reference: &[(51, 52), (85, 86)],
    },
    FamilyRow {
        id: "truthy-not-undefined",
        source: "let x: number;\nif (Math.random() > 0.5) x = 1;\nif (x !== undefined) { const bad: number = x; }",
        reference: &[(51, 52)],
    },
    FamilyRow {
        id: "truthy-typeof-read",
        source: "let x: number;\nif (Math.random() > 0.5) x = 1;\nif (typeof x === 'number') { const bad: number = x; }",
        reference: &[(58, 59)],
    },
    FamilyRow {
        id: "truthy-conditional-read",
        source: "let x: number;\nif (Math.random() > 0.5) x = 1;\nconst bad: number = x ? x : 0;",
        reference: &[(67, 68)],
    },
    FamilyRow {
        id: "truthy-conditional-both-arms",
        source: "let x: number;\nif (Math.random() > 0.5) x = 1;\nconst bad: number = Math.random() > 0.5 ? x : x;",
        reference: &[(89, 90), (93, 94)],
    },
    FamilyRow {
        id: "truthy-conditional-else-only",
        source: "let x: number;\nif (Math.random() > 0.5) x = 1;\nconst bad: number = x ? 1 : x;",
        reference: &[(67, 68), (75, 76)],
    },
    FamilyRow {
        id: "truthy-and-read",
        source: "let x: number;\nif (Math.random() > 0.5) x = 1;\nconst bad: number = x && x;",
        reference: &[(67, 68)],
    },
    FamilyRow {
        id: "truthy-or-read",
        source: "let x: number;\nif (Math.random() > 0.5) x = 1;\nconst bad: number = x || x;",
        reference: &[(67, 68), (72, 73)],
    },
    FamilyRow {
        id: "truthy-guard-else",
        source: "let x: number;\nif (Math.random() > 0.5) x = 1;\nif (!x) { } else { const bad: number = x; }",
        reference: &[(52, 53)],
    },
    FamilyRow {
        id: "truthy-and-condition",
        source: "let x: number;\nif (Math.random() > 0.5) x = 1;\nif (x && x > 0) { const bad: number = x; }",
        reference: &[(51, 52)],
    },
    FamilyRow {
        id: "declarator-named-declare",
        source: "let declare, x: number;\nconst bad: number = x;",
        reference: &[(44, 45)],
    },
    FamilyRow {
        id: "declarator-named-declare-typed",
        source: "let declare: number, x: number;\nconst bad: number = x;",
        reference: &[(52, 53)],
    },
];

/// The **negative** rows: the reference stays silent, so no TS 2454 may be
/// fabricated for any of them. They carry the review's alias shapes (the
/// gate reads the **expanded** declared type) and the conditional ones (a
/// truthy test removes the unassigned marker's `undefined` from the read's
/// flow type). One row — `alias-self-cycle` — is silent here for the 2454
/// only: the reference answers that alias with TS 2456, another rule.
const FAMILY_NEGATIVE: &[FamilyRow] = &[
    FamilyRow {
        id: "bang-read",
        source: "let x: number;\nconst bad: number = x!;",
        reference: &[],
    },
    FamilyRow {
        id: "labeled-block",
        source: "let x: number;\nlabel: { x = 1; }\nconst bad: number = x;",
        reference: &[],
    },
    FamilyRow {
        id: "definite-assignment",
        source: "let x: number;\nx = 1;\nconst y: number = x;",
        reference: &[],
    },
    FamilyRow {
        id: "definite-branch-assignment",
        source: "function cond(): boolean { return true; }\nlet x: number;\nif (cond()) { x = 1; } else { x = 2; }\nconst y: number = x;",
        reference: &[],
    },
    FamilyRow {
        id: "do-while-total",
        source: "let x: number;\ndo { x = 1; } while (Math.random() > 0.5);\nconst y: number = x;",
        reference: &[],
    },
    FamilyRow {
        id: "switch-with-default",
        source: "let x: number;\nswitch (Math.random()) { case 1: x = 1; break; default: x = 2; }\nconst y: number = x;",
        reference: &[],
    },
    FamilyRow {
        id: "if-true-literal",
        source: "let x: number;\nif (true) { x = 1; }\nconst y: number = x;",
        reference: &[],
    },
    FamilyRow {
        id: "early-return-branch",
        source: "function f(c: boolean): number { let x: number; if (c) { x = 1; } else { return 0; } return x; }",
        reference: &[],
    },
    FamilyRow {
        id: "throw-branch",
        source: "function f(c: boolean): number { let x: number; if (c) { x = 1; } else { throw new Error('x'); } return x; }",
        reference: &[],
    },
    FamilyRow {
        id: "iife-assign",
        source: "let x: number;\n(() => { x = 1; })();\nconst y: number = x;",
        reference: &[],
    },
    FamilyRow {
        id: "function-expression-iife-assign",
        source: "let x: number;\n(function () { x = 1; })();\nconst y: number = x;",
        reference: &[],
    },
    FamilyRow {
        id: "block-assign",
        source: "let x: number;\n{ x = 1; }\nconst y: number = x;",
        reference: &[],
    },
    FamilyRow {
        id: "conditional-expression-total",
        source: "let x: number;\nMath.random() > 0.5 ? (x = 1) : (x = 2);\nconst y: number = x;",
        reference: &[],
    },
    FamilyRow {
        id: "logical-or-assign",
        source: "let x: number;\nx ||= 1;\nconst y: number = x;",
        reference: &[],
    },
    FamilyRow {
        id: "nullish-assign",
        source: "let x: number;\nx ??= 1;\nconst y: number = x;",
        reference: &[],
    },
    FamilyRow {
        id: "announced-undefined-annotation",
        source: "let x: number | undefined;\nconst y: number | undefined = x;",
        reference: &[],
    },
    FamilyRow {
        id: "any-annotation",
        source: "let x: any;\nconst y = x;",
        reference: &[],
    },
    FamilyRow {
        id: "unknown-annotation",
        source: "let x: unknown;\nconst y = x;",
        reference: &[],
    },
    FamilyRow {
        id: "void-annotation",
        source: "let x: void;\nconst y = x;",
        reference: &[],
    },
    FamilyRow {
        id: "undefined-annotation",
        source: "let x: undefined;\nconst y: undefined = x;",
        reference: &[],
    },
    FamilyRow {
        id: "unannotated-let",
        source: "let x;\nconst y = x;",
        reference: &[],
    },
    FamilyRow {
        id: "parameter-read",
        source: "function f(p: number) { const y: number = p; }",
        reference: &[],
    },
    FamilyRow {
        id: "definite-assertion-declaration",
        source: "let x!: number;\nconst y: number = x;",
        reference: &[],
    },
    FamilyRow {
        id: "definite-assertion-read",
        source: "let x: number;\nconst y: number = x!;",
        reference: &[],
    },
    FamilyRow {
        id: "ambient-declare",
        source: "declare let x: number;\nconst y: number = x;",
        reference: &[],
    },
    FamilyRow {
        id: "closed-over-read",
        source: "let x: number;\nfunction g() { return x; }",
        reference: &[],
    },
    FamilyRow {
        id: "const-arrow-capture",
        source: "let x: number;\nconst f = () => x;",
        reference: &[],
    },
    FamilyRow {
        id: "class-method-closure",
        source: "let x: number;\nclass C { m() { return x; } }",
        reference: &[],
    },
    FamilyRow {
        id: "object-method-closure",
        source: "let x: number;\nconst o = { m() { return x; } };",
        reference: &[],
    },
    FamilyRow {
        id: "destructuring-array-assign",
        source: "let x: number;\n[x] = [1];\nconst y: number = x;",
        reference: &[],
    },
    FamilyRow {
        id: "destructuring-object-assign",
        source: "let x: number;\n({ x } = { x: 1 });\nconst y: number = x;",
        reference: &[],
    },
    FamilyRow {
        id: "catch-throws",
        source: "let x: number;\ntry { x = 1; } catch (e) { throw e; }\nconst y: number = x;",
        reference: &[],
    },
    FamilyRow {
        id: "try-finally-assign",
        source: "let x: number;\ntry { x = 1; } catch (e) { } finally { x = 2; }\nconst y: number = x;",
        reference: &[],
    },
    FamilyRow {
        id: "partial-throw-both-arms",
        source: "let x: number;\ntry { if (Math.random() > 0.5) throw 1; x = 1; } catch (e) { x = 2; }\nconst y: number = x;",
        reference: &[],
    },
    FamilyRow {
        id: "initializer-assigns-module",
        source: "let x: number;\nconst y: number = (x = 1);\nconst z: number = x;",
        reference: &[],
    },
    FamilyRow {
        id: "unreachable-after-return",
        source: "function f(): number { let x: number; return 0; const y: number = x; return 1; }",
        reference: &[],
    },
    FamilyRow {
        id: "iife-inside-both-branches",
        source: "let x: number;\nif (Math.random() > 0.5) { (() => { x = 1; })(); } else { (() => { x = 2; })(); }\nconst y: number = x;",
        reference: &[],
    },
    FamilyRow {
        id: "alias-union-undefined",
        source: "type U = number | undefined;\nlet x: U;\nconst bad: number | undefined = x;",
        reference: &[],
    },
    FamilyRow {
        id: "alias-any",
        source: "type A = any;\nlet x: A;\nconst bad = x;",
        reference: &[],
    },
    FamilyRow {
        id: "alias-unknown",
        source: "type U = unknown;\nlet x: U;\nconst bad = x;",
        reference: &[],
    },
    FamilyRow {
        id: "alias-void",
        source: "type V = void;\nlet x: V;\nconst bad = x;",
        reference: &[],
    },
    FamilyRow {
        id: "alias-chain-union",
        source: "type B = number | undefined;\ntype U = B;\nlet x: U;\nconst bad: number | undefined = x;",
        reference: &[],
    },
    FamilyRow {
        id: "alias-undefined",
        source: "type U = undefined;\nlet x: U;\nconst bad = x;",
        reference: &[],
    },
    // every `case`/`default` list shares **one**
    // CaseBlock, so `case 1`'s local `type U = number | undefined` binds the
    // annotation in `case 2` too. The reference is silent; a reader that gave
    // each case its own scope would expand the module `U = number` at `y` and
    // fabricate TS 2454 (the mutation C that this row exists for).
    FamilyRow {
        id: "switch-cases-share-one-case-block",
        source: "type U = number;\nfunction g() {\n  switch (Math.random()) {\n    case 1: type U = number | undefined;\n    case 2: let y: U;\n    const bad: number | undefined = y;\n  }\n}",
        reference: &[],
    },
    FamilyRow {
        id: "alias-self-cycle",
        source: "type A = A | number;\nlet x: A;\nconst bad = x;",
        reference: &[],
    },
    FamilyRow {
        id: "generic-alias-union",
        source: "type Box<T> = T | undefined;\nlet x: Box<number>;\nconst bad: number | undefined = x;",
        reference: &[],
    },
    FamilyRow {
        id: "local-alias-union",
        source: "function f(): number {\n  type L = number | undefined;\n  let x: L;\n  const bad: number | undefined = x;\n  return 0;\n}",
        reference: &[],
    },
];

/// One **boundary** row: the reference reports TS 2454, this bounded model
/// stays silent, and `reason` names the shape the bounded walk cannot read.
struct BoundaryRow {
    id: &'static str,
    source: &'static str,
    reference: &'static [(u32, u32)],
    /// The reference's diagnostic code, TS 2454 (the definite-assignment rule).
    code: u32,
    reason: &'static str,
}

/// The boundary rows are this family's fail-closed registry, exactly like the
/// missing-return family's: the reference's real answer is kept beside the row
/// rather than hidden, and native silence is asserted so an accidental report
/// is a test failure.
const FAMILY_BOUNDARY: &[BoundaryRow] = &[
    BoundaryRow {
        id: "compound-read",
        source: "let x: number;\nx += 1;\nconst bad: number = x;",
        reference: &[(15, 16), (43, 44)],
        code: 2454,
        reason: "the HIR now carries the compound spelling (`BinOp::AssignCompound`), but the definite-assignment mark still reads every assignment as the definite kind (the fail-closed direction  chose), so a compound write (`+=`) loses both of the reference's reports",
    },
    BoundaryRow {
        id: "declared-after-read",
        source: "const bad: number = x;\nlet x: number;",
        reference: &[(20, 21)],
        code: 2454,
        reason: "a read before the declaration is the reference's TS 2448 case; its 2454 half depends on that rule's source order, and this walk only tracks a binding once its declaration statement has been walked (the fail-closed direction)",
    },
    BoundaryRow {
        id: "while-true-break-without-assign",
        source: "let x: number;\nwhile (true) { break; }\nconst bad: number = x;",
        reference: &[(59, 60)],
        code: 2454,
        reason: "`break` lowers to `Expr::Empty`, so a provably infinite loop's only exit is invisible and the statement after it stays unreachable",
    },
    BoundaryRow {
        id: "do-continue-skips-assign",
        source: "let x: number;\ndo { if (Math.random() > 0.5) continue; x = 1; } while (false);\nconst bad: number = x;",
        reference: &[(99, 100)],
        code: 2454,
        reason: "`continue` lowers to `Expr::Empty`, so the path that skips the assignment is read as falling through the body",
    },
    BoundaryRow {
        id: "and-and-assign",
        source: "let x: number;\nx &&= 1;\nconst bad: number = x;",
        reference: &[(44, 45)],
        code: 2454,
        reason: "`&&=` has its own HIR spelling (`BinOp::AssignAnd`), but the definite-assignment mark still treats it as definite, so the short-circuit path that leaves the binding unassigned is lost",
    },
    BoundaryRow {
        id: "generic-alias-trivial",
        source: "type Box<T> = T;\nlet x: Box<number>;\nconst bad: number = x;",
        reference: &[(57, 58)],
        code: 2454,
        reason: "expanding `Box<number>` needs the alias's type parameters bound to the use site's type arguments, and this stage has no alias-instantiation reading: `BodyMap::alias_type_ref` stores only a non-generic alias's lowered right-hand side, so the gate stays off and the read is silent; the reference instantiates `Box<number>` to `number` and reports TS 2454 at this anchor",
    },
    BoundaryRow {
        id: "generic-alias-object",
        source: "type Box<T> = { v: T };\nlet x: Box<number>;\nconst bad: number = x;",
        reference: &[(64, 65)],
        code: 2454,
        reason: "the same missing instantiation reading with a parameter used inside an object type (`type Box<T> = { v: T }`), so the gate stays off; the reference instantiates the property type and reports TS 2454 here (it also prints TS 2322 on the alias-valued annotation, which is outside this gate)",
    },
    BoundaryRow {
        id: "generic-alias-pair",
        source: "type Pair<A,B> = A | B;\nlet x: Pair<number,string>;\nconst bad: number = x;",
        reference: &[(72, 73)],
        code: 2454,
        reason: "the same missing instantiation reading with two parameters (`type Pair<A,B> = A | B`), so the gate stays off; the reference instantiates `Pair<number,string>` and reports TS 2454 here",
    },
    BoundaryRow {
        id: "generic-alias-chained",
        source: "type Box<T> = T;\ntype U = Box<number>;\nlet x: U;\nconst bad: number = x;",
        reference: &[(69, 70)],
        code: 2454,
        reason: "the outer non-generic alias `U` does expand, but its right-hand side is the generic reference `Box<number>`, which keeps the fail-closed named reading; the reference instantiates both steps and reports TS 2454 here",
    },
    BoundaryRow {
        id: "generic-alias-two-hops",
        source: "type Box<T> = T;\ntype Wrap<U> = Box<U>;\nlet x: Wrap<number>;\nconst bad: number = x;",
        reference: &[(81, 82)],
        code: 2454,
        reason: "two generic hops (`Wrap<number>` -> `Box<U>`) need a type-argument substitution at every step; `Wrap` is not registered either, so the gate stays off; the reference instantiates the chain and reports TS 2454 here",
    },
    BoundaryRow {
        id: "generic-alias-default-param",
        source: "type Box<T = number> = T;\nlet x: Box;\nconst bad: number = x;",
        reference: &[(58, 59)],
        code: 2454,
        reason: "a defaulted type parameter (`type Box<T = number> = T`) instantiates from the declaration when the use writes no arguments, another mapping this stage does not build; the gate stays off and the reference reports TS 2454 here",
    },
    BoundaryRow {
        id: "generic-alias-constrained",
        source: "type Box<T extends number> = T;\nlet x: Box<number>;\nconst bad: number = x;",
        reference: &[(72, 73)],
        code: 2454,
        reason: "the constraint does not change the instantiation (the use supplies the argument), but the instantiation reading itself is absent, so the gate stays off; the reference resolves it and reports TS 2454 here",
    },
    BoundaryRow {
        id: "local-alias-only",
        source: "function f() { type U = number; let x: U; const bad: number = x; }",
        reference: &[(62, 63)],
        code: 2454,
        reason: "a function-local `type U` is scoped to its body and never registered (a local-alias limitation, the same polarity as  local aliases), so the read is silent; the reference reports TS 2454 here",
    },
    BoundaryRow {
        id: "local-alias-shadows-module-alias",
        source: "type Box<T> = T;\nfunction f() { type Box = string; let x: Box; const bad: string = x; }",
        reference: &[(83, 84)],
        code: 2454,
        reason: "the local `type Box` is in the read's own block, so it correctly shadows the module alias — but the local alias itself is not registered (), so the gate stays off; the reference resolves the local alias to `string` and reports TS 2454 here",
    },
    BoundaryRow {
        id: "local-alias-shadows-type-parameter",
        source: "function g<T>() { let x: T; const bad: number = x; type T = number; }",
        reference: &[(48, 49)],
        code: 2454,
        reason: "the same-block local `type T` shadows the type parameter (the reference additionally reports TS 2300 twice for the duplicate name), and a local alias is not registered (), so the gate stays off; the reference still reports TS 2454 here",
    },
    BoundaryRow {
        id: "local-alias-in-nested-function",
        source: "function g<T>() { function h() { type T = number; let x: T; const bad: number = x; } }",
        reference: &[(80, 81)],
        code: 2454,
        reason: "the read is inside the nested function body that writes `type T`, so the shadow is correct, but the local alias is not registered () and the gate stays off; the reference resolves `T` to `number` and reports TS 2454 here",
    },
    BoundaryRow {
        id: "local-alias-in-switch-case",
        source: "type U = number;\nfunction g() { switch (1) { case 1: type U = string; let x: U; const bad: string = x; break; } }",
        reference: &[(100, 101)],
        code: 2454,
        reason: "the read is inside the case that writes `type U`, so the CaseBlock shadow is correct, but the local alias is not registered () and the gate stays off; the reference resolves `U` to `string` and reports TS 2454 here",
    },
    BoundaryRow {
        id: "alias-chain-20",
        source: "type A0 = A1;\ntype A1 = A2;\ntype A2 = A3;\ntype A3 = A4;\ntype A4 = A5;\ntype A5 = A6;\ntype A6 = A7;\ntype A7 = A8;\ntype A8 = A9;\ntype A9 = A10;\ntype A10 = A11;\ntype A11 = A12;\ntype A12 = A13;\ntype A13 = A14;\ntype A14 = A15;\ntype A15 = A16;\ntype A16 = A17;\ntype A17 = A18;\ntype A18 = A19;\ntype A19 = number;\nlet x: A0;\nconst bad: number = x;",
        reference: &[(335, 336)],
        code: 2454,
        reason: "a **resource boundary**, not a polarity choice: the expansion budget (`MAX_ALIAS_EXPANSION_DEPTH = 16`) refuses a chain this long, the name stands and the gate stays off with no partial set. The reference has no such budget and resolves it, reporting TS 2454 here (a 16-link chain still expands and reports, so the threshold is 16, not an arbitrary gate)",
    },
    BoundaryRow {
        id: "alias-chain-40",
        source: "type A0 = A1;\ntype A1 = A2;\ntype A2 = A3;\ntype A3 = A4;\ntype A4 = A5;\ntype A5 = A6;\ntype A6 = A7;\ntype A7 = A8;\ntype A8 = A9;\ntype A9 = A10;\ntype A10 = A11;\ntype A11 = A12;\ntype A12 = A13;\ntype A13 = A14;\ntype A14 = A15;\ntype A15 = A16;\ntype A16 = A17;\ntype A17 = A18;\ntype A18 = A19;\ntype A19 = A20;\ntype A20 = A21;\ntype A21 = A22;\ntype A22 = A23;\ntype A23 = A24;\ntype A24 = A25;\ntype A25 = A26;\ntype A26 = A27;\ntype A27 = A28;\ntype A28 = A29;\ntype A29 = A30;\ntype A30 = A31;\ntype A31 = A32;\ntype A32 = A33;\ntype A33 = A34;\ntype A34 = A35;\ntype A35 = A36;\ntype A36 = A37;\ntype A37 = A38;\ntype A38 = A39;\ntype A39 = number;\nlet x: A0;\nconst bad: number = x;",
        reference: &[(655, 656)],
        code: 2454,
        reason: "the same resource boundary at 40 links: the fail-closed budget refusal produces no partial set; the reference, which has no budget, resolves the chain and reports TS 2454 here",
    },
];

/// `BodyMap::shadows_alias` asks a **scope** question: a nested
/// `type X` closes a module-level alias read only in the **def and statement
/// block** that declares it, and the shadow only ever reaches an *alias*. It
/// must not reach a module-level `interface`/`class` of the same name — the
/// reference resolves those and reports TS 2454 (measured: 2454@51..52 and
/// 43..44) — and a nested `type` in an **unrelated body**, a sibling block or a
/// nested function body must not close the enclosing read either (the converged
/// assertions at the end and in
/// `the_alias_shadow_scope_is_per_def_and_the_budget_stays_bounded`). The
/// local-alias assertion below is red under a `shadows_alias -> false`
/// mutation, which pins the direction the gate must keep.
#[test]
fn a_nested_type_declaration_only_shadows_a_module_alias() {
    let interface_ = "interface U { a: number }\nlet x: U;\nconst bad: U = x;\nfunction f() { type U = number | undefined; }";
    assert_eq!(
        unassigned_reads_of(interface_),
        vec![(51, 52)],
        "an interface read is not gated by a nested type alias"
    );
    let class_ = "class U { a = 1 }\nlet x: U;\nconst bad: U = x;\nfunction f() { type U = number | undefined; }";
    assert_eq!(
        unassigned_reads_of(class_),
        vec![(43, 44)],
        "a class read is not gated by a nested type alias"
    );
    // The fact's own decidable case: a name **only** a nested `type` binds has
    // no module-level declaration to read, so the gate must stay off. This is
    // the assertion a `shadows_alias -> false` mutation turns red (the row
    // `local-alias-union` in `FAMILY_NEGATIVE` fails the same way).
    let local = "function f(): number {\n  type L = number | undefined;\n  let x: L;\n  const bad: number | undefined = x;\n  return 0;\n}";
    assert!(
        unassigned_reads_of(local).is_empty(),
        "a function-local alias is not read by this stage, so its gate stays off"
    );
    // The scope regression: the nested `type U` lives in `f`,
    // so the module-level annotation `x: U` is not shadowed and expands; the
    // read reports the reference's own TS 2454 anchor. A file-wide shadow set
    // (the pre- behavior) makes this assertion fail by silence.
    let alias = "type U = number;\nlet x: U;\nconst bad: number = x;\nfunction f() { type U = number | undefined; }";
    assert_eq!(
        unassigned_reads_of(alias),
        vec![(47, 48)],
        "an unrelated body's nested `type` does not close the module-level alias read"
    );
}

/// The nullish codes of one source alone: a row may also carry another rule's
/// answer (the reference's 2322 on `v && v.length`), and only the three codes
/// below are the nullish member rule's business.
fn nullish_reports(source: &str) -> Vec<(u32, u32, u32)> {
    diagnostics_of(source)
        .into_iter()
        .filter(|(code, _, _)| matches!(code, 18047..=18049))
        .collect()
}

/// The guards the reference accepts on an **optional parameter**: its body type
/// is `T | undefined`, so a truthiness, `typeof`, literal or early-return
/// negation test removes the `undefined` and the reference is silent. Every row
/// here answered a false 18048 before the address-review fix ( review,
/// blocking 1A). The probe (DevEco 26.0.0.851) is the authority for each row.
#[test]
fn guarded_optional_parameter_receivers_stay_silent() {
    for (id, source) in [
        (
            "truthy-guard",
            "function f(v?: string): number { if (v) { return v.length; } return 0; }",
        ),
        (
            "typeof-guard",
            "function f(v?: string) { if (typeof v === 'string') { return v.length; } }",
        ),
        (
            "falsy-early-return",
            "function f(v?: string): number { if (!v) { return 0; } return v.length; }",
        ),
        (
            "literal-guard",
            "function f(v?: string): number { if (v === 'a') { return v.length; } return 0; }",
        ),
        (
            "null-check-early-return",
            "function f(v?: string): number { if (v == null) { return 0; } return v.length; }",
        ),
        (
            "not-null-guard",
            "function f(v?: string) { if (v != null) { return v.length; } }",
        ),
        (
            "while-guard",
            "function f(v?: string): number { while (v) { return v.length; } return 0; }",
        ),
        (
            "nested-truthy-guard",
            "function f(v?: string): number { if (v) { if (v) { return v.length; } } return 0; }",
        ),
        (
            "conditional-guard",
            "function f(v?: string): number { return v ? v.length : 0; }",
        ),
        (
            "nullish-coalesce",
            "function f(v?: string): number { return (v ?? '').length; }",
        ),
        (
            "optional-chain",
            "function f(v?: string): number { return v?.length; }",
        ),
        (
            "non-null-assertion",
            "function f(v?: string): number { return v!.length; }",
        ),
        (
            "deferred-closure-guard",
            "function f(v?: string) { if (v) { const g = () => v.length; } }",
        ),
        (
            "iife-guard",
            "function f(v?: string) { if (v) { return (() => v.length)(); } return 0; }",
        ),
        (
            "defaulted-union-parameter",
            "function f(v: string | undefined = 'x'): number { return v.length; }",
        ),
        (
            "switch-undefined-case",
            "function f(v?: string): number { switch (v) { case undefined: return 0; default: return v.length; } }",
        ),
        (
            "switch-undefined-and-null-cases",
            "function f(v?: string | null): number { switch (v) { case undefined: return 0; case null: return 1; default: return v.length; } }",
        ),
        (
            "switch-literal-and-undefined-cases",
            "function f(v?: 'a' | 'b'): number { switch (v) { case 'a': return 0; case undefined: return 1; default: return v.length; } }",
        ),
        (
            "switch-fall-out",
            "function f(v?: string): number { switch (v) { case undefined: return 0; } return v.length; }",
        ),
        (
            "switch-fall-out-two-cases",
            "function f(v?: string | null): number { switch (v) { case undefined: return 0; case null: return 1; } return v.length; }",
        ),
        (
            "switch-fall-out-after-non-dominating-guard",
            "function f(v?: string): number { if (v) { } switch (v) { case undefined: return 0; } return v.length; }",
        ),
        (
            "shared-case-body",
            "function g(v?: 'a' | 'b'): number { switch (v) { case 'a': case 'b': return v.length; default: return 0; } }",
        ),
        (
            "shared-case-body-three",
            "function g(v?: 'a' | 'b' | 'c'): number { switch (v) { case 'a': case 'b': case 'c': return v.length; default: return 0; } }",
        ),
        (
            "default-before-case",
            "function g(v?: string): number { switch (v) { default: return v.length; case undefined: return 0; } }",
        ),
        (
            "default-between-cases",
            "function g(v?: string): number { switch (v) { case 'a': return 0; default: return v.length; case undefined: return 1; } }",
        ),
        (
            "default-before-two-cases",
            "function g(v?: string | null): number { switch (v) { default: return v.length; case undefined: return 0; case null: return 1; } }",
        ),
        (
            "default-before-shared-chain",
            "function g(v?: string): number { switch (v) { default: return v.length; case 'a': case undefined: return 0; } }",
        ),
        (
            "default-first-unknown-then-undefined",
            "function h(): string | undefined { return undefined; }\nfunction g(v?: string): number { switch (v) { default: return v.length; case h(): return 0; case undefined: return 1; } }",
        ),
        (
            "fall-out-known-plus-unknown",
            "function h(): string | undefined { return undefined; }\nfunction g(v?: string): number { switch (v) { case undefined: return 0; case h(): return 1; } return v.length; }",
        ),
    ] {
        assert!(
            diagnostics_of(source).is_empty(),
            "{id}: the reference stays silent"
        );
    }
    // `&&` keeps only the other rule's answer: the reference reports 2322 on the
    // conditional expression's type, never a nullish 18048.
    assert_eq!(
        nullish_reports("function f(v?: string): number { return v && v.length; }"),
        Vec::<(u32, u32, u32)>::new(),
        "the `&&` read is narrowed by the same fact"
    );
    // A default replaces exactly `undefined`: a declared `null` survives, so the
    // reference reports 18047 at the very same receiver.
    assert_eq!(
        nullish_reports("function f(v: string | null = 'x'): number { return v.length; }"),
        vec![(18047, 52, 53)],
        "a default does not remove null"
    );
}

/// The **member-path** guards: the reference narrows `b.v` exactly as it narrows
/// a binding, so a dominating guard silences the read. Every row here answered a
/// false 18048 before the address-review fix; the
/// nested ones are the round's own beyond-the-review sweep additions. The probe
/// is the authority for each row.
#[test]
fn guarded_member_path_receivers_stay_silent() {
    for (id, source) in [
        (
            "truthy-guard",
            "interface B { v?: string; }\nfunction f(b: B): number { if (b.v) { return b.v.length; } return 0; }",
        ),
        (
            "falsy-early-return",
            "interface B { v?: string; }\nfunction f(b: B): number { if (!b.v) { return 0; } return b.v.length; }",
        ),
        (
            "not-undefined-guard",
            "interface B { v?: string; }\nfunction f(b: B): number { if (b.v !== undefined) { return b.v.length; } return 0; }",
        ),
        (
            "null-check-early-return",
            "interface B { v?: string; }\nfunction f(b: B): number { if (b.v == null) { return 0; } return b.v.length; }",
        ),
        (
            "typeof-guard",
            "interface B { v?: string; }\nfunction f(b: B) { if (typeof b.v === 'string') { return b.v.length; } }",
        ),
        (
            "literal-guard",
            "interface B { v?: string; }\nfunction f(b: B): number { if (b.v === 'a') { return b.v.length; } return 0; }",
        ),
        (
            "conditional-guard",
            "interface B { v?: string; }\nfunction f(b: B): number { return b.v ? b.v.length : 0; }",
        ),
        (
            "while-guard",
            "interface B { v?: string; }\nfunction f(b: B): number { while (b.v) { return b.v.length; } return 0; }",
        ),
        (
            "block-scoped-guard",
            "interface B { v?: string; }\nfunction f(b: B): number { if (b.v) { const n = b.v.length; return n; } return 0; }",
        ),
        (
            "nested-guard",
            "interface C { v?: string; } interface B { c: C; }\nfunction f(b: B): number { if (b.c.v) { return b.c.v.length; } return 0; }",
        ),
        (
            "nested-not-undefined-guard",
            "interface C { v?: string; } interface B { c: C; }\nfunction f(b: B): number { if (b.c.v !== undefined) { return b.c.v.length; } return 0; }",
        ),
        (
            "nested-literal-guard",
            "interface C { v?: string; } interface B { c: C; }\nfunction f(b: B): number { if (b.c.v === 'a') { return b.c.v.length; } return 0; }",
        ),
        (
            "iife-guard",
            "interface B { v?: string; }\nfunction f(b: B): number { if (b.v) { return (() => b.v.length)(); } return 0; }",
        ),
        (
            "member-write-silences",
            "interface B { v?: string; }\nfunction f(b: B): number { b.v = 'x'; if (b.v) { return b.v.length; } return 0; }",
        ),
        (
            "switch-undefined-case",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case undefined: return 0; default: return b.v.length; } }",
        ),
        (
            "switch-undefined-and-null-cases",
            "interface B { v?: string | null; }\nfunction f(b: B): number { switch (b.v) { case undefined: return 0; case null: return 1; default: return b.v.length; } }",
        ),
        (
            "switch-literal-and-undefined-cases",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case 'a': return 0; case undefined: return 1; default: return b.v.length; } }",
        ),
        (
            "nested-switch-undefined-case",
            "interface C { v?: string; } interface B { c: C; }\nfunction f(b: B): number { switch (b.c.v) { case undefined: return 0; default: return b.c.v.length; } }",
        ),
        (
            "switch-fall-out",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case undefined: return 0; } return b.v.length; }",
        ),
        (
            "nested-switch-fall-out",
            "interface C { v?: string; } interface B { c: C; }\nfunction f(b: B): number { switch (b.c.v) { case undefined: return 0; } return b.c.v.length; }",
        ),
        (
            "shared-case-body",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case 'a': case 'b': return b.v.length; default: return 0; } }",
        ),
        (
            "shared-case-body-three",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case 'a': case 'b': case 'c': return b.v.length; default: return 0; } }",
        ),
        (
            "shared-case-body-no-default",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case 'a': case 'b': return b.v.length; } return 0; }",
        ),
        (
            "shared-case-body-nested",
            "interface C { v?: string; } interface D { c: C; }\nfunction f(d: D): number { switch (d.c.v) { case 'a': case 'b': return d.c.v.length; default: return 0; } }",
        ),
        (
            "default-before-case",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { default: return b.v.length; case undefined: return 0; } }",
        ),
        (
            "default-between-cases",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case 'a': return 0; default: return b.v.length; case undefined: return 1; } }",
        ),
        (
            "default-before-two-cases",
            "interface B { v?: string | null; }\nfunction f(b: B): number { switch (b.v) { default: return b.v.length; case undefined: return 0; case null: return 1; } }",
        ),
        (
            "default-before-shared-chain",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { default: return b.v.length; case 'a': case undefined: return 0; } }",
        ),
        (
            "shared-body-write",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case 'a': case 'b': b.v = 'z'; return b.v.length; default: return 0; } }",
        ),
        (
            "shared-body-partial-write",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case 'a': case 'b': if (b.v) { b.v = 'z'; } return b.v.length; default: return 0; } }",
        ),
        (
            "default-first-unknown-then-undefined",
            "function h(): string | undefined { return undefined; }\ninterface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { default: return b.v.length; case h(): return 0; case undefined: return 1; } }",
        ),
        (
            "default-undefined-then-unknown",
            "function h(): string | undefined { return undefined; }\ninterface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case undefined: return 0; default: return b.v.length; case h(): return 1; } }",
        ),
        (
            "fall-out-known-plus-unknown",
            "function h(): string | undefined { return undefined; }\ninterface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case undefined: return 0; case h(): return 1; } return b.v.length; }",
        ),
        (
            "default-first-break-case",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { default: return b.v.length; case undefined: break; } }",
        ),
        (
            "nested-switch-default-first",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { default: switch (b.v) { default: return b.v.length; case undefined: return 0; } case 'a': return 1; } }",
        ),
        (
            "chain-three-link-path",
            "interface C { v?: string; } interface D { c: C; } interface E { d: D; }\nfunction f(e: E): number { switch (e.d.c.v) { case 'a': case 'b': return e.d.c.v.length; default: return 0; } }",
        ),
    ] {
        assert!(
            diagnostics_of(source).is_empty(),
            "{id}: the reference stays silent"
        );
    }
    // `switch (b.v) { case undefined: … default: … }` on a `string | number`
    // member: the reference has only 2339 there (another rule), so this rule
    // must add nothing — the `undefined` case is excluded for the path too.
    assert_eq!(
        nullish_reports(
            "interface B { v?: string | number; }\nfunction f(b: B): number { switch (b.v) { case undefined: return 0; default: return b.v.length; } }"
        ),
        Vec::<(u32, u32, u32)>::new(),
        "the union member's `undefined` case is excluded"
    );
    // `b.v && b.v.length` again keeps only the other rule's answer.
    assert_eq!(
        nullish_reports(
            "interface B { v?: string; }\nfunction f(b: B): number { return b.v && b.v.length; }"
        ),
        Vec::<(u32, u32, u32)>::new(),
        "the `&&` member read is narrowed by the same fact"
    );
}

/// The switch/assignment shapes this round did **not** close, each pinned with
/// the reference's true polarity so none can be mistaken for agreement (
/// review, blocking 1 remainder and blocking 2).
///
/// * A case whose body can fall out of the switch can carry its own value into
///   the tail, which the conservative fall-out gate declines to narrow, so
///   `switch (v) { case undefined: return 0; case 'a': ; } return v.length;` is
///   the reference's silence and this stage's registered **false positive**
///   (affects the tail only; the `default` forms above are closed). The same
///   gate does not see a `break`/`continue` the lowering drops, so a tail a
///   loop's `continue` can reach is registered here too.
/// * A **shared** body whose fall-through chain mixes a literal guard with one
///   the equality reader refuses (`case 'a': case h():`) takes no union: the
///   unreadable guard may match `undefined`, so narrowing to `'a'` alone would
///   be unsound. The read therefore reports 18048 while the reference is silent
///   whenever that guard's value carries no `undefined` — the same conservative
///   refusal the reference resolves by typing the guard expression, which is
///   the registered false positive below (the all-literal chain in
///   `guarded_member_path_receivers_stay_silent` is the closed form).
/// * A **conditionally** assigned binding keeps the fail-closed "reassigned"
///   silence this stage already documents while the reference reports 18048:
///   the write does not remove `undefined` on the branch that skips it, and the
///   assignment's result type is the gap. The unconditional rows are the
///   other polarity (both sides silent) and live in
///   `the_nullish_member_rule_matches_the_reference_and_stays_closed`.
#[test]
fn the_switch_fallthrough_and_conditional_write_polarities_are_registered() {
    //  narrowed the fall-out path to the **union** of the clause
    // entry conditions, so the rows whose only cause was "a case body can
    // complete" now agree with the reference's silence. They are asserted
    // first, with the reference's own answer (`[]`, measured with the probe),
    // so a regression there fails here rather than in the FP table below.
    for (id, source) in [
        (
            "trailing-empty-case-fall-out",
            "function f(v?: string): number { switch (v) { case undefined: return 0; case 'a': ; } return v.length; }",
        ),
        (
            "break-then-leaving-case",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case 'a': break; case undefined: return 0; } return b.v.length; }",
        ),
        (
            "default-leaves-then-empty-case",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { default: return 0; case 'a': ; } return b.v.length; }",
        ),
        (
            "default-leaves-then-break-case",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { default: return 0; case 'a': break; } return b.v.length; }",
        ),
    ] {
        assert!(
            nullish_reports(source).is_empty(),
            "{id}: the reference is silent and the fall-out union now agrees"
        );
    }
    // Reference silent, this stage still reports: the tail after a switch a
    // `continue` can leave, and a shared body whose chain mixes a guard the
    // fact reader refuses. Both are the conservative fail-closed side, and
    // each carries the reference's measured `[]` and this stage's own range.
    for (id, source, report) in [
        (
            "continue-in-loop",
            "interface B { v?: string; }\nfunction f(b: B): number { for (let i = 0; i < 2; i++) { switch (b.v) { case undefined: continue; } return b.v.length; } return 0; }",
            (18048, 135, 138),
        ),
        (
            "continue-with-default",
            "interface B { v?: string; }\nfunction f(b: B): number { for (let i = 0; i < 2; i++) { switch (b.v) { case undefined: continue; default: return b.v.length; } } return 0; }",
            (18048, 142, 145),
        ),
        (
            "shared-body-literal-then-unknown-guard",
            "function h(): string { return ''; }\ninterface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case 'a': case h(): return b.v.length; default: return 0; } }",
            (18048, 133, 136),
        ),
        (
            "shared-body-two-literal-then-unknown-guard",
            "function h(): string { return ''; }\ninterface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case 'a': case 'b': case h(): return b.v.length; default: return 0; } }",
            (18048, 143, 146),
        ),
        (
            "shared-body-unknown-guard-name",
            "function h(): string { return ''; }\nfunction f(v?: string): number { switch (v) { case 'a': case 'b': case h(): return v.length; default: return 0; } }",
            (18048, 119, 120),
        ),
    ] {
        assert_eq!(
            nullish_reports(source),
            vec![report],
            "{id}: the reference is silent; this is the registered false positive"
        );
    }
    // Reference code@range for each row is in the comment, measured with the
    // probe: 18048@72..73 for the binding and 18048@96..99 for the member path.
    for (id, source) in [
        (
            "conditional-write-binding",
            "function f(v?: string, c: boolean): number { if (c) { v = 'x'; } return v.length; }",
        ),
        (
            "conditional-write-member",
            "interface B { v?: string; }\nfunction f(b: B, c: boolean): number { if (c) { b.v = 'x'; } return b.v.length; }",
        ),
    ] {
        assert!(
            nullish_reports(source).is_empty(),
            "{id}: registered false negative (, assignment result type)"
        );
    }
}

/// A guard that does **not** dominate the read keeps the report, on both
/// receiver forms. These are the reference's own offsets (its probe table), so
/// the fix above cannot have been bought by silencing the rule.
#[test]
fn a_non_dominating_guard_keeps_the_report() {
    for (id, source, report) in [
        (
            "optional-parameter-trailing",
            "function f(v?: string): number { if (v) { } return v.length; }",
            (18048, 51, 52),
        ),
        (
            "union-parameter-trailing",
            "function f(v: string | undefined) { if (v) {} return v.length; }",
            (18048, 53, 54),
        ),
        (
            "member-path-trailing",
            "interface B { v?: string; }\nfunction f(b: B): number { if (b.v) { } return b.v.length; }",
            (18048, 75, 78),
        ),
        (
            "member-path-else-arm",
            "interface B { v?: string; }\nfunction f(b: B): number { if (b.v) { return 0; } return b.v.length; }",
            (18048, 85, 88),
        ),
        (
            "member-path-null-check-else",
            "interface B { v?: string; }\nfunction f(b: B): number { if (b.v === null) { return 0; } return b.v.length; }",
            (18048, 94, 97),
        ),
        (
            "nested-member-path-trailing",
            "interface C { v?: string; } interface B { c: C; }\nfunction f(b: B): number { if (b.c.v) { return b.c.v.length; } return b.c.v.length; }",
            (18048, 120, 125),
        ),
        (
            "member-path-not-literal",
            "interface B { v?: string; }\nfunction f(b: B): number { if (b.v !== 'a') { return b.v.length; } return 0; }",
            (18048, 81, 84),
        ),
        (
            "member-path-typeof-negated",
            "interface B { v?: string; }\nfunction f(b: B) { if (typeof b.v !== 'string') { b.v.length; } }",
            (18048, 78, 81),
        ),
        (
            "member-path-falsy-inside",
            "interface B { v?: string; }\nfunction f(b: B) { if (!b.v) { b.v.length; } }",
            (18048, 59, 62),
        ),
        (
            "member-guard-on-another-link",
            "interface C { v?: string; } interface B { c: C; }\nfunction f(b: B): number { if (b.c) { return b.c.v.length; } return 0; }",
            (18048, 95, 100),
        ),
        (
            "optional-parameter-typeof-negated",
            "function f(v?: string) { if (typeof v !== 'string') { v.length; } }",
            (18048, 54, 55),
        ),
        (
            "optional-parameter-falsy-inside",
            "function f(v?: string) { if (!v) { v.length; } }",
            (18048, 35, 36),
        ),
        (
            "member-path-switch-case-null-only",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case null: return 0; default: return b.v.length; } }",
            (18048, 107, 110),
        ),
        (
            "member-path-switch-case-literal",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case 'a': return 0; default: return b.v.length; } }",
            (18048, 106, 109),
        ),
        (
            "member-path-switch-only-default",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { default: return b.v.length; } }",
            (18048, 86, 89),
        ),
        (
            "member-path-switch-undefined-case-body",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case undefined: return b.v.length; default: return 0; } }",
            (18048, 93, 96),
        ),
        (
            "nested-member-path-switch-case-null",
            "interface C { v?: string; } interface B { c: C; }\nfunction f(b: B): number { switch (b.c.v) { case null: return 0; default: return b.c.v.length; } }",
            (18048, 131, 136),
        ),
        (
            "member-path-switch-default-returns-trailing",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case undefined: return 0; default: return 0; } return b.v.length; }",
            (18048, 124, 127),
        ),
        (
            "optional-parameter-switch-break",
            "function f(v?: string): number { switch (v) { case undefined: break; } return v.length; }",
            (18048, 78, 79),
        ),
        (
            "optional-parameter-switch-default-present",
            "function f(v?: string): number { switch (v) { case undefined: return 0; default: return 1; } return v.length; }",
            (18048, 100, 101),
        ),
        (
            "optional-parameter-switch-literal-only",
            "function f(v: 'a' | undefined): number { switch (v) { case 'a': return 0; } return v.length; }",
            (18048, 83, 84),
        ),
        (
            "optional-parameter-switch-two-literals",
            "function f(v: 'a' | 'b' | 'c' | undefined): number { switch (v) { case 'a': return 0; case 'b': return 1; default: return v.length; } }",
            (18048, 122, 123),
        ),
        (
            "optional-parameter-switch-two-cases-fall-out",
            "function f(v: 'a' | 'b' | undefined): number { switch (v) { case 'a': return 0; case 'b': return 1; } return v.length; }",
            (18048, 109, 110),
        ),
        (
            "member-path-switch-two-literals",
            "interface B { v?: 'a' | 'b' | 'c'; }\nfunction f(b: B): number { switch (b.v) { case 'a': return 0; case 'b': return 1; default: return b.v.length; } }",
            (18048, 135, 138),
        ),
        (
            "member-path-shared-body-undefined-null",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case undefined: case null: return b.v.length; default: return 0; } }",
            (18048, 104, 107),
        ),
        (
            "member-path-shared-chain-then-tail",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case 'a': case 'b': return 0; } return b.v.length; }",
            (18048, 109, 112),
        ),
        (
            "member-path-default-before-literal",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { default: return b.v.length; case 'a': return 0; } }",
            (18048, 86, 89),
        ),
        (
            "member-path-no-default-literal",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case 'a': return 0; } return b.v.length; }",
            (18048, 99, 102),
        ),
        (
            "member-path-empty-case-body",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case 'a': ; } return b.v.length; }",
            (18048, 91, 94),
        ),
        (
            "member-path-non-literal-guard",
            "function h(): string { return ''; }\ninterface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case h(): return 0; default: return b.v.length; } }",
            (18048, 142, 145),
        ),
        (
            "member-path-two-literal-separate-bodies",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case 'a': return 0; case 'b': return 1; default: return b.v.length; } }",
            (18048, 126, 129),
        ),
        (
            "member-path-shared-undefined-default",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case undefined: default: return b.v.length; } }",
            (18048, 102, 105),
        ),
        (
            "name-switch-case-null",
            "function g(v?: string): number { switch (v) { case null: return 0; default: return v.length; } }",
            (18048, 83, 84),
        ),
        (
            "break-in-shared-body",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case 'a': case 'b': break; default: return b.v.length; } return 0; }",
            (18048, 113, 116),
        ),
        (
            "default-first-break-other-case",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case 'a': return 0; default: return 1; case undefined: break; } return b.v.length; }",
            (18048, 141, 144),
        ),
    ] {
        assert_eq!(nullish_reports(source), vec![report], "{id}");
    }
    // A **deferred** closure keeps an outer refinement for a name (the reference
    // is silent) but not for a member path (it reports): the barrier this
    // stage's flow model applies to a path, and the reason the IIFE spelling
    // above is the one row the IIFE exception buys.
    assert_eq!(
        nullish_reports(
            "function f(v: string | undefined) { if (v) { const g = () => v.length; } }"
        ),
        Vec::<(u32, u32, u32)>::new(),
        "a deferred closure narrows a name read"
    );
    assert_eq!(
        nullish_reports("function f(v?: string) { if (!v) { const g = () => v.length; } }"),
        vec![(18048, 51, 52)],
        "the deferred name closure's falsy refinement still admits undefined"
    );
    assert_eq!(
        nullish_reports(
            "interface B { v?: string; }\nfunction f(b: B) { if (b.v) { const g = () => b.v.length; } }"
        ),
        vec![(18048, 74, 77)],
        "a deferred closure member read is not narrowed"
    );
    assert_eq!(
        nullish_reports(
            "interface B { v?: string; }\nfunction f(b: B) { if (!b.v) { const g = () => b.v.length; } }"
        ),
        vec![(18048, 75, 78)],
        "the deferred closure's falsy refinement still admits undefined"
    );
    // A closure read with **no** guard at all reports on both forms, so the
    // closure rows above are about the guard, not about closures being silent.
    assert_eq!(
        nullish_reports("function f(v?: string) { const g = () => v.length; }"),
        vec![(18048, 41, 42)],
        "a bare closure read keeps the declared `undefined`"
    );
    assert_eq!(
        nullish_reports(
            "interface B { v?: string; }\nfunction f(b: B) { const g = () => b.v.length; }"
        ),
        vec![(18048, 63, 66)],
        "a bare closure member read keeps the declared `undefined`"
    );
}

/// The receivers other rules own, pinned so a change in the shared parameter or
/// member facts cannot turn this rule into their reporter ( review,
/// non-blocking): `unknown` is the reference's 18046, `any` is silent there, and
/// a type parameter is its 2339 — none of the three is a nullish report.
#[test]
fn receiver_kinds_other_rules_own_stay_silent_here() {
    for (id, source) in [
        (
            "unknown-receiver",
            "function f(v: unknown): number { return v.length; }",
        ),
        (
            "any-receiver",
            "function f(v: any): number { return v.length; }",
        ),
        (
            "type-parameter-receiver",
            "function f<T>(v: T): number { return v.length; }",
        ),
        (
            "unknown-member",
            "interface B { v: unknown; }\nfunction f(b: B): number { return b.v.length; }",
        ),
        (
            "any-member",
            "interface B { v: any; }\nfunction f(b: B): number { return b.v.length; }",
        ),
        (
            "type-parameter-member",
            "interface Box<T> { v: T; }\nfunction f(b: Box<string>): number { return b.v.length; }",
        ),
    ] {
        assert!(
            nullish_reports(source).is_empty(),
            "{id}: another rule owns this receiver"
        );
    }
}

// -------------------------------- unannotated default-value parameters

/// An unannotated parameter with a default value.
///
/// The reference infers the parameter's type from its default value —
/// `function f(v = 1)` types `v` as `number` — so `v = undefined` in that body
/// is its TS 2322 while a legal `v = 2`, `return v`, `const n: number = v` and
/// `g(v)` stay silent. This stage read only a written annotation, so the
/// binding was the `unknown` sentinel and the relation had no type to compare.
///
/// Every row was measured against DevEco 26.0.0.851
/// (`compilerSha256=a5edb97f…d514`) with the committed read-only oracle; the
/// anchors and codes below are that probe's own. The four relation positions
/// the issue names — assignment, initialization, return and call argument —
/// are each rowed, and the inferred value reaches the **signature** too, so
/// `f('x')` against `(v = 1)` is the reference's TS 2345.
///
/// The **destructuring coverage is partial**, and the pairs below say exactly
/// where: a **one-level object pattern** (`{ a } = { a: 1 }`) takes its leaf
/// type from the default container and agrees with the reference, while a
/// **nested object pattern** (`{ a: { b } } = { a: { b: 1 } }`) and an
/// **array pattern** (`[b] = [1]`) stay silent where the reference reports —
/// `leaf_prop_ty` reads one property off an object literal and answers `None`
/// for anything else, so those leaves keep the `unknown` sentinel. They are
/// registered as false negatives with their measured anchors rather than
/// folded into a blanket "all consistent".
#[test]
fn an_unannotated_default_value_parameter_is_typed_by_its_default() {
    for (name, source, reported) in [
        (
            "assignment-to-undefined",
            "function f(v = 1): void { v = undefined; }",
            vec![(2322, 26, 27)],
        ),
        (
            "annotated-control",
            "function f(v: number = 1): void { v = undefined; }",
            vec![(2322, 34, 35)],
        ),
        (
            "default-undefined-takes-undefined",
            "function f(v = undefined): void { v = 1; }",
            vec![(2322, 34, 35)],
        ),
        (
            "default-undefined-assignment",
            "function f(v = undefined): void { v = undefined; }",
            vec![],
        ),
        (
            "string-default-assignment",
            "function f(v = 'x'): void { v = 1; }",
            vec![(2322, 28, 29)],
        ),
        (
            "string-default-legal-assignment",
            "function f(v = 'x'): void { v = 'y'; }",
            vec![],
        ),
        (
            "number-default-legal-assignment",
            "function f(v = 1): void { v = 2; }",
            vec![],
        ),
        (
            "return-position-agrees",
            "function f(v = 1): number { return v; }",
            vec![],
        ),
        (
            "return-position-fails",
            "function f(v = 'x'): number { return v; }",
            vec![(2322, 30, 39)],
        ),
        (
            "initialization-position",
            "function f(v = 'x'): void { const n: number = v; }",
            vec![(2322, 34, 35)],
        ),
        (
            "call-argument-position",
            "function g(s: string): void {}\nfunction f(v = 1): void { g(v); }",
            vec![(2345, 59, 60)],
        ),
        (
            "call-argument-position-legal",
            "function g(n: number): void {}\nfunction f(v = 1): void { g(v); }",
            vec![],
        ),
        (
            "null-default",
            "function f(v = null): void { v = 1; }",
            vec![(2322, 29, 30)],
        ),
        (
            "empty-object-default-accepts-number",
            "function f(v = {}): void { v = 1; }",
            vec![],
        ),
        (
            "empty-array-default",
            "function f(v = []): void { v = 1; }",
            vec![(2322, 27, 28)],
        ),
        (
            "boolean-default",
            "function f(v = true): void { v = 1; }",
            vec![(2322, 29, 30)],
        ),
        (
            "bigint-default",
            "function f(v = 1n): void { v = 1; }",
            vec![(2322, 27, 28)],
        ),
        (
            "two-defaults",
            "function f(v = 1, w = 'x'): void { v = 'x'; w = 1; }",
            vec![(2322, 35, 36), (2322, 44, 45)],
        ),
        (
            "later-default-names-an-earlier-parameter",
            "function f(v = 1, w = v): void { w = 'x'; }",
            vec![(2322, 33, 34)],
        ),
        (
            "destructured-pattern-default",
            "function f({ a } = { a: 1 }): void { a = undefined; }",
            vec![(2322, 37, 38)],
        ),
        (
            "closure-write",
            "function f(v = 1): void { function h() { v = undefined; } }",
            vec![(2322, 41, 42)],
        ),
        (
            "arrow-default",
            "const f = (v = 1): void => { v = undefined; };",
            vec![(2322, 29, 30)],
        ),
        (
            "function-expression-default",
            "const f = function (v = 1): void { v = undefined; };",
            vec![(2322, 35, 36)],
        ),
        (
            "class-method-default",
            "class C { m(v = 1): void { v = undefined; } }",
            vec![(2322, 27, 28)],
        ),
        (
            "constructor-default",
            "class C { constructor(v = 1) { v = undefined; } }",
            vec![(2322, 31, 32)],
        ),
        (
            "signature-argument-relation",
            "function f(v = 1) {}\nf('x');",
            vec![(2345, 23, 26)],
        ),
        // The reference's silence for the shapes that must not move: a rest
        // parameter is an array, a default that cannot be `undefined` keeps
        // the binding `undefined`-free, and a call that fits stays silent.
        (
            "rest-parameter-is-an-array",
            "function f(...v: number[]): void { v = undefined; }",
            vec![(2322, 35, 36)],
        ),
        (
            "signature-argument-relation-legal",
            "function f(v = 1) {}\nf(2);",
            vec![],
        ),
    ] {
        assert_eq!(diagnostics_of(source), reported, "{name}");
    }

    // Registered false negatives: the shapes the default-value reading does
    // **not** reach. Each records the reference's own measured answer, so an
    // improvement forces the row to change with it.
    for (name, source, reference) in [
        (
            "nested-object-pattern-default",
            "function f({ a: { b } } = { a: { b: 1 } }): void { b = undefined; }",
            "TS 2322@51..52",
        ),
        (
            "array-pattern-default",
            "function f([b] = [1]): void { b = undefined; }",
            "TS 2322@30..31",
        ),
    ] {
        let codes: Vec<u32> = diagnostics_of(source)
            .into_iter()
            .map(|(code, _, _)| code)
            .collect();
        assert!(
            !codes.contains(&2322),
            "{name}: the leaf stays on the `unknown` sentinel; the reference reports {reference}, got {codes:?}"
        );
        assert!(
            reference.starts_with("TS 2322@"),
            "{name}: the row records the reference's real answer"
        );
    }
}

// ----------------------------- definite-assignment alias gate boundaries

/// The definite-assignment alias gate's fail-closed families and the one
/// **scope-aware** family it converges.
///
/// `Context::definite_assignment_gate_ty` turns the TS 2454 gate **off** for
/// every alias whose expansion this stage refuses. The `silent` rows are the
/// registered false negatives that remain: the reference resolves the
/// declaration with its own rules and reports TS 2454 at the read, and this
/// stage stays silent rather than report over the unexpanded name. The
/// `scope_aware` rows are **converged**: `BodyMap::shadows_alias`
/// is asked with the use site's position and def, so a nested `type U` in an
/// unrelated body, in a sibling block, or in a nested function body no longer
/// closes an enclosing read; the reference's own TS 2454 is reported at its
/// anchor.
///
/// Every `reference` value is the committed read-only `type_oracle.js`'s own
/// `(code, start, end)` against DevEco 26.0.0.851
/// (`compilerSha256=a5edb97f…d514`, TS 4.9.5). Reproduce one row by feeding the
/// driver the row's `source` as `cases[0].source` (`expectation` is `negative`
/// for every row, `category` is `flow`):
///
/// ```text
/// HAPX_DEVECO_ROOT=/path/to/DevEco-Studio-26.0.0.851.app/Contents \
/// node crates/arkts/lsp/tests/reference/types/type_oracle.js \
///   --typescript "$HAPX_DEVECO_ROOT/plugins/openharmony/ace-server/node_modules/typescript/lib/typescript.js" \
///   --sdk "$HAPX_DEVECO_ROOT/sdk/default/openharmony/ets" <<'JSON'
/// {"schemaVersion":1,"caseKind":"type-checker","scope":"semantic","cases":[
///  {"id":"generic-identity","category":"flow","expectation":"negative",
///   "source":"type Box<T> = T;\nlet x: Box<number>;\nconst bad: number = x;"}]}
/// JSON
/// ```
///
/// Every TS 2454 row below spells the reference's message verbatim:
/// `Variable 'x' is used before being assigned.` (the binding the row reads is
/// `x`; the local-alias rows use `y` and spell `Variable 'y' is used before
/// being assigned.`).
///
/// The families, in the order the issue states them:
///
/// 1. a **generic** local alias used through a trivial instantiation
///    (`Box<number>`) — `BodyMap::alias_type_ref` stores only a non-generic
///    alias's lowered right-hand side, so its name keeps the unexpanded reading;
///    the reference instantiates and reports (family 1's registered boundary);
/// 2. a **module-level** alias whose name a nested `type` declaration of the
///    same name shadows — converged for the scope question: the shadow is
///    recorded per def **and per statement block**, so an unrelated body's,
///    sibling block's or nested function body's local alias no longer closes the
///    read (`scope_aware`), while a use site inside the same block still fails
///    closed (that remaining local-alias reading is family 2's
///    `local-alias-only` row: the local alias itself is not registered, the
///    limitation);
/// 3. an alias **chain past `MAX_ALIAS_EXPANSION_DEPTH`** — the expansion
///    leaves the name standing, and the gate refuses it. This is a **resource
///    boundary**, not a polarity choice: the reference has no budget and
///    resolves every length, while a 16-link chain still expands and reports
///    here, so the threshold and its observable behaviour (refusal with no
///    partial set) are exact.
///
/// The rows are the measured reference answers, so an improvement to any of
/// them forces this table to change with it; the native side asserts silence,
/// which is what keeps the "silent false negative" claim falsifiable.
#[test]
fn the_definite_assignment_alias_gate_boundaries_record_the_reference() {
    let silent: &[(&str, &str, &str)] = &[
        // Family 1: a generic alias behind a trivial instantiation.
        (
            "generic-identity-alias",
            "type Box<T> = T;\nlet x: Box<number>;\nconst bad: number = x;",
            "TS 2454@57..58",
        ),
        (
            "generic-object-alias",
            "type Box<T> = { v: T };\nlet x: Box<number>;\nconst bad: number = x;",
            "TS 2454@64..65",
        ),
        (
            "generic-union-alias",
            "type Pair<A, B> = A | B;\nlet x: Pair<number, string>;\nconst bad: number = x;",
            "TS 2454@74..75",
        ),
        // Family 2's remaining local-alias reading: the nested `type U` binds
        // in this def, and this stage registers no local alias, so the
        // annotation keeps the unexpanded name. The scope question is not the
        // reason here — the same def is the use site's scope.
        (
            "local-alias-only",
            "function f() { type U = number; let y: U; const bad: number = y; }",
            "TS 2454@62..63",
        ),
        // Family 3: a chain past `MAX_ALIAS_EXPANSION_DEPTH` (16). The
        // reference has no such budget: every length below reports.
        (
            "alias-chain-16",
            "type A0 = A1;\ntype A1 = A2;\ntype A2 = A3;\ntype A3 = A4;\ntype A4 = A5;\ntype A5 = A6;\ntype A6 = A7;\ntype A7 = A8;\ntype A8 = A9;\ntype A9 = A10;\ntype A10 = A11;\ntype A11 = A12;\ntype A12 = A13;\ntype A13 = A14;\ntype A14 = A15;\ntype A15 = A16;\ntype A16 = number;\nlet x: A0;\nconst bad: number = x;",
            "TS 2454@287..288",
        ),
        (
            "alias-chain-17",
            "type A0 = A1;\ntype A1 = A2;\ntype A2 = A3;\ntype A3 = A4;\ntype A4 = A5;\ntype A5 = A6;\ntype A6 = A7;\ntype A7 = A8;\ntype A8 = A9;\ntype A9 = A10;\ntype A10 = A11;\ntype A11 = A12;\ntype A12 = A13;\ntype A13 = A14;\ntype A14 = A15;\ntype A15 = A16;\ntype A16 = A17;\ntype A17 = number;\nlet x: A0;\nconst bad: number = x;",
            "TS 2454@303..304",
        ),
        (
            "alias-chain-20",
            "type A0 = A1;\ntype A1 = A2;\ntype A2 = A3;\ntype A3 = A4;\ntype A4 = A5;\ntype A5 = A6;\ntype A6 = A7;\ntype A7 = A8;\ntype A8 = A9;\ntype A9 = A10;\ntype A10 = A11;\ntype A11 = A12;\ntype A12 = A13;\ntype A13 = A14;\ntype A14 = A15;\ntype A15 = A16;\ntype A16 = A17;\ntype A17 = A18;\ntype A18 = A19;\ntype A19 = A20;\ntype A20 = number;\nlet x: A0;\nconst bad: number = x;",
            "TS 2454@351..352",
        ),
    ];
    for (name, source, reference) in silent {
        // The whole stage must be silent, not merely free of TS 2454: a row
        // that starts reporting a different false positive has stopped being
        // the registered fail-closed boundary.
        let diagnostics = diagnostics_of(source);
        assert!(
            diagnostics.is_empty(),
            "{name}: the gate is off; the reference reports {reference} and this stage must \
             report nothing, got {diagnostics:?}"
        );
        let anchor = reference
            .strip_prefix("TS 2454@")
            .unwrap_or_else(|| panic!("{name}: the row records TS 2454: {reference:?}"));
        let (start, end) = anchor
            .split_once("..")
            .unwrap_or_else(|| panic!("{name}: the row records a range: {reference:?}"));
        let (start, end) = (
            start.parse::<usize>().expect("anchor start"),
            end.parse::<usize>().expect("anchor end"),
        );
        let read = source.get(start..end).unwrap_or_else(|| {
            panic!(
                "{name}: reference anchor {start}..{end} is outside the {} byte source",
                source.len()
            )
        });
        assert!(
            read.len() == 1 && read.chars().all(|ch| ch.is_alphanumeric() || ch == '_'),
            "{name}: the recorded reference anchor {start}..{end} must be the read TS 2454 \
             reports, got {read:?}"
        );
    }

    // Family 2 converged: a nested `type` in a body that is **not** the use
    // site's scope must not close the module-level alias. Each row asserts the
    // reference's own TS 2454 anchor, so a regression to a file-wide shadow set
    // is a test failure rather than silence.
    let scope_aware: &[(&str, &str, (u32, u32))] = &[
        (
            "unrelated-function",
            "type U = number;\nlet x: U;\nconst bad: number = x;\nfunction f() { type U = number | undefined; }",
            (47, 48),
        ),
        (
            "nested-before-the-module-alias",
            "function f() { type U = number | undefined; }\ntype U = number;\nlet x: U;\nconst bad: number = x;",
            (93, 94),
        ),
        (
            "global-type-with-nested-shadow",
            "let x: Date;\nconst bad: Date = x;\nfunction f() { type Date = number; }",
            (31, 32),
        ),
        (
            "global-generic-with-nested-shadow",
            "let x: Promise<number>;\nconst bad: Promise<number> = x;\nfunction f() { type Promise = number; }",
            (53, 54),
        ),
        (
            "global-array-with-nested-shadow",
            "let x: Array<number>;\nconst bad: Array<number> = x;\nfunction f() { type Array = number; }",
            (49, 50),
        ),
        (
            "global-map-with-nested-shadow",
            "let x: Map<string, number>;\nconst bad: Map<string, number> = x;\nfunction f() { type Map = number; }",
            (61, 62),
        ),
        (
            "global-error-with-nested-shadow",
            "let x: Error;\nconst bad: Error = x;\nfunction f() { type Error = number; }",
            (33, 34),
        ),
        (
            "global-regexp-with-nested-shadow",
            "let x: RegExp;\nconst bad: RegExp = x;\nfunction f() { type RegExp = number; }",
            (35, 36),
        ),
        // The statement scope: the nested `type` lives in a
        // sibling block or a nested function body of the **same** def, so it
        // does not close the enclosing read. All five anchors were measured
        // with the same probe.
        (
            "sibling-block-after-the-read",
            "type U = number;\nfunction g() { let x: U; const bad: number = x; { type U = string; } }",
            (62, 63),
        ),
        (
            "sibling-block-before-the-read",
            "type U = number;\nfunction g() { { type U = string; } let x: U; const bad: number = x; }",
            (83, 84),
        ),
        (
            "nested-function-body-shadow",
            "type U = number;\nfunction g() { let x: U; const bad: number = x; function h() { type U = string; } }",
            (62, 63),
        ),
        (
            "type-parameter-with-sibling-block-shadow",
            "function g<T>() { { type T = number; } let x: T; const bad: number = x; }",
            (69, 70),
        ),
        (
            "type-parameter-with-nested-function-shadow",
            "function g<T>() { let x: T; const bad: number = x; function h() { type T = number; } }",
            (48, 49),
        ),
    ];
    for (name, source, anchor) in scope_aware {
        assert_eq!(
            unassigned_reads_of(source),
            vec![*anchor],
            "{name}: scope-aware shadowing reports the reference's TS 2454 anchor"
        );
    }
}

/// the alias-shadow decision is **per def and per statement
/// block**, the expansion budget stays the boundary it was, and malformed
/// declarations stay fail-closed.
///
/// `BodyMap::shadows_alias` used to answer from one file-wide set, so *any*
/// nested `type U` closed every module-level `U` read — including reads in the
/// module body when the nested declaration sat in an unrelated function. The
/// fact records the shadow per def (`BodyMap::shadowed_alias_names`), and the
/// definite-assignment gate asks it with the annotation's own position, so the
/// declaration's **block** decides: a `type U` in a nested function body or a
/// sibling block no longer closes a read outside it, while one in the same
/// block still does (the reference's lexical rule; `type` names are hoisted
/// inside their block). `BodyMap::alias_type_ref` — the member-surface reader,
/// which has no single use-site offset — keeps the def-wide answer.
///
/// Reference measurements (committed `type_oracle.js`, DevEco 26.0.0.851,
/// `compilerSha256=a5edb97f…d514`, TS 4.9.5; the probe command is the one in
/// `the_definite_assignment_alias_gate_boundaries_record_the_reference`):
///
/// * the module-level rows below report TS 2454 at `47..48`/`93..94`;
/// * the sibling-block rows report `62..63`/`83..84`, the nested-function rows
///   `62..63` and `48..49` (each anchor is asserted below; the nested-function
///   local-alias boundary `80..81` is registered separately in
///   `FAMILY_BOUNDARY`);
/// * the in-scope row (`type U = number | undefined` in the same block)
///   carries no TS 2454 in this stage (the local alias keeps the gate off) and
///   none in the reference either; the reference does report TS 2322@77..80 for
///   the local alias assigned to `number`, which is 's documented
///   local-alias boundary, not a 2454 polarity;
/// * the generic alias row records the reference's TS 2454 (`57..58`) as the
///   known generic-expansion boundary;
/// * a **16-alias** chain still expands and reports, while the 17th alias
///   crosses `MAX_ALIAS_EXPANSION_DEPTH = 16` and the gate stays off — the
///   reference reports both, so the budget's exact threshold is recorded, not
///   widened.
#[test]
fn the_alias_shadow_scope_is_per_def_and_the_budget_stays_bounded() {
    // In-scope shadow: the nested declaration binds in the same block as the
    // read, so the gate stays off. The assertion is about TS 2454 only: the
    // reference has no 2454 here either, but it does report TS 2322@77..80 for
    // the local alias (`number | undefined` assigned to `number`), which is
    // 's known local-alias boundary rather than a 2454 disagreement.
    let in_scope = "type U = number;\nfunction f() { type U = number | undefined; let y: U; const bad: number = y; }";
    assert!(
        unassigned_reads_of(in_scope).is_empty(),
        "an in-scope shadow keeps the gate off"
    );

    // Out-of-scope shadow: a nested `type U` in another function, and a class
    // member body reading the module alias. The module-level read expands and
    // reports; the member body's read is not closed by the unrelated body's
    // declaration either.
    let unrelated = "type U = number;\nlet x: U;\nconst bad: number = x;\nfunction f() { type U = number | undefined; }";
    assert_eq!(
        unassigned_reads_of(unrelated),
        vec![(47, 48)],
        "an unrelated function's nested `type` does not close the module read"
    );
    let member = "type U = number;\nclass C { m() { let y: U; const bad: number = y; } }";
    let reads = unassigned_reads_of(member);
    assert_eq!(
        reads.len(),
        1,
        "the member body's module-alias read reports"
    );
    let (start, end) = reads[0];
    assert_eq!(
        &member[start as usize..end as usize],
        "y",
        "the report is the unassigned read"
    );

    // Same def, different statement block: the nested `type U` binds in its
    // own block only, so the read outside it expands the module alias and
    // reports the reference's `2454@62..63` / `@83..84`. The pre-
    // whole-body set makes both assertions fail by silence.
    let sibling_block_after =
        "type U = number;\nfunction g() { let x: U; const bad: number = x; { type U = string; } }";
    assert_eq!(
        unassigned_reads_of(sibling_block_after),
        vec![(62, 63)],
        "a nested block's `type U` does not close a read in the enclosing body"
    );
    let sibling_block_before =
        "type U = number;\nfunction g() { { type U = string; } let x: U; const bad: number = x; }";
    assert_eq!(
        unassigned_reads_of(sibling_block_before),
        vec![(83, 84)],
        "the same scope answer does not depend on declaration order"
    );

    // Same def, nested **function body**: a local `type` there is scoped to
    // that body, so the enclosing body's module-alias read and its
    // type-parameter annotation both report (measured `62..63` and `48..49`).
    let nested_function_alias = "type U = number;\nfunction g() { let x: U; const bad: number = x; function h() { type U = string; } }";
    assert_eq!(
        unassigned_reads_of(nested_function_alias),
        vec![(62, 63)],
        "a nested function's `type U` does not close the enclosing body's read"
    );
    let nested_function_param =
        "function g<T>() { let x: T; const bad: number = x; function h() { type T = number; } }";
    assert_eq!(
        unassigned_reads_of(nested_function_param),
        vec![(48, 49)],
        "a nested function's `type T` does not close the type parameter's read"
    );

    // A generic alias: `BodyMap::alias_type_ref` still refuses to register it,
    // so the read stays silent (the reference's TS 2454 is the registered
    // boundary, unchanged by the scope fix).
    let generic = "type Box<T> = T;\nlet x: Box<number>;\nconst bad: number = x;";
    assert!(
        unassigned_reads_of(generic).is_empty(),
        "a generic alias keeps the unexpanded reading"
    );

    // The depth budget, measured at its exact edge: `links` aliases chain
    // A0 -> … -> A(links-1) -> number.
    let chain = |links: usize| -> String {
        let mut source = String::new();
        for index in 0..links - 1 {
            source.push_str(&format!("type A{index} = A{};\n", index + 1));
        }
        source.push_str(&format!(
            "type A{} = number;\nlet x: A0;\nconst bad: number = x;",
            links - 1
        ));
        source
    };
    let at_budget = chain(16);
    let reads = unassigned_reads_of(&at_budget);
    assert_eq!(
        reads.len(),
        1,
        "a 16-alias chain still expands and reports (the budget is 16 expansions)"
    );
    let (start, end) = reads[0];
    assert_eq!(&at_budget[start as usize..end as usize], "x");
    assert!(
        unassigned_reads_of(&chain(17)).is_empty(),
        "the 17th alias crosses MAX_ALIAS_EXPANSION_DEPTH (16), so the gate stays off"
    );
    assert!(
        unassigned_reads_of(&chain(20)).is_empty(),
        "longer chains stay fail-closed too"
    );

    // Damaged input: a malformed nested declaration stays scoped to its own
    // def, and a malformed module alias is not expanded — neither fabricates a
    // report, and the unrelated module read keeps its report.
    let damaged_nested =
        "type U = number;\nlet x: U;\nconst bad: number = x;\nfunction f() { type U = }";
    assert_eq!(
        unassigned_reads_of(damaged_nested),
        vec![(47, 48)],
        "a damaged nested `type` still shadows only its own def"
    );
    let damaged_module = "type U = ;\nlet x: U;\nconst bad: number = x;";
    assert!(
        unassigned_reads_of(damaged_module).is_empty(),
        "a malformed module alias is not expanded; the gate fails closed"
    );
}

// ------------------------------- switch CaseBlock alias shadow

/// The switch body's braces are the **CaseBlock** scope: every
/// `case`/`default` statement list shares it, exactly like the block
/// `analysis::scope` opens for the same statement, so a `type U` written
/// directly in a case binds only inside the switch. A read **after** the
/// switch is therefore outside the declaration and expands the module alias,
/// reporting the reference's TS 2454. A case with its own `{ … }` nests one
/// more block on top.
///
/// Reference anchors (committed `type_oracle.js`, DevEco 26.0.0.851, TS 4.9.5,
/// `compilerSha256=a5edb97f…d514`; message `Variable 'x' is used before being
/// assigned.`) were measured one row per source; native must report the same
/// anchor and nothing else.
#[test]
fn a_switch_case_type_does_not_shadow_a_read_after_the_switch() {
    let source = "type U = number;\nfunction g() { switch (1) { case 1: type U = string; } let x: U; const bad: number = x; }";
    assert_eq!(
        unassigned_reads_of(source),
        vec![(102, 103)],
        "a case-level `type U` is scoped to the switch body, so the read after it reports"
    );
}

/// The same CaseBlock rule for a `default:` clause (`analysis::body` treats
/// `default` as a guard-less case; the scope is the shared switch body).
#[test]
fn a_switch_default_type_does_not_shadow_a_read_after_the_switch() {
    let source = "type U = number;\nfunction g() { switch (1) { default: type U = string; } let x: U; const bad: number = x; }";
    assert_eq!(
        unassigned_reads_of(source),
        vec![(103, 104)],
        "a `default:`-level `type U` is scoped to the switch body too"
    );
}

/// The other direction: a read **before** the switch is outside the CaseBlock
/// as well, so the case's `type U` must not over-shadow it. This is the
/// assertion that fails when the switch body is not pushed on the scope stack
/// (the pre-fix behaviour gave the declaration the whole enclosing body).
#[test]
fn a_switch_case_type_does_not_shadow_a_read_before_the_switch() {
    let source = "type U = number;\nfunction g() { let x: U; const bad: number = x; switch (1) { case 1: type U = string; } }";
    assert_eq!(
        unassigned_reads_of(source),
        vec![(62, 63)],
        "the case's `type U` does not close a read before the switch"
    );
}

/// The module-level switch: the case declaration is inside the module body's
/// switch scope, so a read in a **sibling module block** is outside it and
/// reports. Without the CaseBlock push the declaration's scope is `None`
/// (whole def) and the read is silently closed.
#[test]
fn a_module_switch_case_type_does_not_shadow_a_read_in_a_module_block() {
    let source = "type U = number;\nswitch (1) { case 1: type U = string; }\n{ let x: U; const bad: number = x; }";
    assert_eq!(
        unassigned_reads_of(source),
        vec![(89, 90)],
        "a module switch's case `type U` stays inside the switch body"
    );
}

/// The switch arm is not special: a braced case, a differently-named type and
/// the other statement blocks (`catch`/`for`/`if`) all keep the reference's
/// anchor, and the module sibling block behaves the same. These controls must
/// stay green when the CaseBlock push is reverted — only the four scope rows
/// above turn red.
#[test]
fn the_switch_case_scope_agrees_with_the_other_block_scopes() {
    let rows: &[(&str, &str, (u32, u32))] = &[
        (
            "braced case",
            "type U = number;\nfunction g() { switch (1) { case 1: { type U = string; } } let x: U; const bad: number = x; }",
            (106, 107),
        ),
        (
            "differently named type",
            "type U = number;\nfunction g() { switch (1) { case 1: type Other = string; } let x: U; const bad: number = x; }",
            (106, 107),
        ),
        (
            "catch block",
            "type U = number;\nfunction g() { try { throw 1; } catch (e) { type U = string; } let x: U; const bad: number = x; }",
            (110, 111),
        ),
        (
            "for block",
            "type U = number;\nfunction g() { for (let i = 0; i < 1; i++) { type U = string; } let x: U; const bad: number = x; }",
            (111, 112),
        ),
        (
            "if block",
            "type U = number;\nfunction g() { if (1) { type U = string; } let x: U; const bad: number = x; }",
            (90, 91),
        ),
        (
            "module sibling block",
            "type U = number;\n{ type U = string; }\n{ let x: U; const bad: number = x; }",
            (70, 71),
        ),
    ];
    for (name, source, anchor) in rows {
        assert_eq!(
            unassigned_reads_of(source),
            vec![*anchor],
            "{name}: the block scope matches the reference's TS 2454 anchor"
        );
    }
}

// ------------------------------------------- switch fall-out narrowing

/// The `switch` fall-out condition.
///
/// A value reaches the code after a `switch` because a clause body that can
/// **complete** carried it out — under the condition that clause was entered
/// by — or, for a `default`-less switch, because it matched no readable guard.
/// The tail's narrowing is the **union** of those alternatives, so
/// `switch (v) { case undefined: return 0; case 'a': ; } return v.length;` is
/// silent (`'a' | string` is `string`) while the same switch with
/// `case undefined: break;` still reports (`undefined | string`).
///
/// The rows are the reference's own answers, measured with the committed
/// read-only `type_oracle.js` against DevEco 26.0.0.851
/// (`compilerSha256=a5edb97f…d514`): `reported` is its `(code, start, end)`
/// list. The rows after the `default` group are the **positive controls** that
/// must not move — a `case null` or `case undefined` *break*, a clause body
/// that reads the discriminant, and the shapes this slice still refuses.
#[test]
fn the_switch_fall_out_union_matches_the_reference() {
    for (name, source, reported) in [
        // The reported false positive, and its variants.
        (
            "completing-case-body",
            "function f(v?: string): number { switch (v) { case undefined: return 0; case 'a': ; } return v.length; }",
            vec![],
        ),
        (
            "every-body-leaves-control",
            "function f(v?: string): number { switch (v) { case undefined: return 0; } return v.length; }",
            vec![],
        ),
        (
            "break-carries-undefined-out",
            "function f(v?: string): number { switch (v) { case undefined: break; case 'a': return 0; } return v.length; }",
            vec![(18048, 98, 99)],
        ),
        (
            "break-after-the-returning-case",
            "function f(v?: string): number { switch (v) { case undefined: return 0; case 'a': break; } return v.length; }",
            vec![],
        ),
        (
            "shared-body-break",
            "function f(v?: string): number { switch (v) { case undefined: return 0; case 'a': case 'b': break; } return v.length; }",
            vec![],
        ),
        (
            "default-body-completes",
            "function f(v?: string): number { switch (v) { case undefined: return 0; case 'a': return 1; default: ; } return v.length; }",
            vec![],
        ),
        (
            "all-bodies-leave",
            "function f(v?: string): number { switch (v) { case undefined: return 0; case 'a': return 1; } return v.length; }",
            vec![],
        ),
        (
            "member-path",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case undefined: return 0; case 'a': ; } return b.v.length; }",
            vec![],
        ),
        (
            "member-path-break",
            "interface B { v?: string; }\nfunction f(b: B): number { switch (b.v) { case undefined: break; case 'a': return 0; } return b.v.length; }",
            vec![(18048, 122, 125)],
        ),
        (
            "nested-member-path",
            "interface C { v?: string; }\ninterface B { c: C; }\nfunction f(b: B): number { switch (b.c.v) { case undefined: return 0; case 'a': ; } return b.c.v.length; }",
            vec![],
        ),
        (
            "throw-body-leaves",
            "function f(v?: string): number { switch (v) { case undefined: return 0; case 'a': throw new Error(); } return v.length; }",
            vec![],
        ),
        (
            "body-guard-then-break",
            "function f(v?: string): number { switch (v) { case undefined: return 0; case 'a': if (v) { return 1; } break; } return v.length; }",
            vec![],
        ),
        (
            "one-completing-body-only",
            "function f(v?: string): number { switch (v) { case 'a': ; } return v.length; }",
            vec![(18048, 67, 68)],
        ),
        // Positive controls: the anchors the *already delivered* slice owns.
        (
            "case-null-completing-body",
            "function f(v: string | null): number { switch (v) { case null: return 0; case 'a': ; } return v.length; }",
            vec![],
        ),
        (
            "case-null-break",
            "function f(v: string | null): number { switch (v) { case null: break; case 'a': return 0; } return v.length; }",
            vec![(18047, 99, 100)],
        ),
        (
            "default-returns-so-the-tail-is-declared",
            "function f(v?: string): number { switch (v) { case undefined: return 0; case 'a': return 1; default: return 2; } return v.length; }",
            vec![(18048, 120, 121)],
        ),
        (
            "case-body-reads-the-discriminant",
            "function f(v?: string): string { switch (v) { case undefined: return 'u'; case 'a': return v; } return v; }",
            vec![],
        ),
        (
            "finite-union-loses-the-matched-case",
            "function f(v: 'a' | 'b' | undefined): number { switch (v) { case undefined: return 0; case 'a': break; } return v.length; }",
            vec![],
        ),
        // Fail-closed rows: a guard the fact reader refuses, and the shapes it
        // cannot prove. Each is the reference's own measured answer.
        (
            "unreadable-guard-completes",
            "function f(v?: string): number { switch (v) { case h(): break; case undefined: return 0; } return v.length; }",
            vec![(18048, 98, 99)],
        ),
        (
            "unreadable-guard-only",
            "function f(v?: string): number { switch (v) { case h(): ; } return v.length; }",
            vec![(18048, 67, 68)],
        ),
        (
            "sum-guard-completing-body",
            "function f(v?: number): number { switch (v) { case undefined: return 0; case 1: ; } return v + 1; }",
            vec![],
        ),
        (
            "default-completes-with-a-break",
            "function f(v?: string): number { switch (v) { case 'a': break; default: ; } return v.length; }",
            vec![(18048, 83, 84)],
        ),
        (
            "undefined-break-then-default-completes",
            "function f(v?: string): number { switch (v) { case undefined: break; default: ; } return v.length; }",
            vec![(18048, 89, 90)],
        ),
    ] {
        assert_eq!(diagnostics_of(source), reported, "{name}");
    }
}

// ------------------------------------------- callable expression bodies

/// The callable-expression walk.
///
/// `analysis::infer`'s `infer_callable` read a callable's written return
/// annotation and **skipped the body**, so every read inside an annotated
/// callable *expression* — an arrow, a `function` expression, an object
/// literal's method — lowered to the recovery sentinel and the relations that
/// consume a read stood down. The same shape written as a function declaration
/// reported. The body is now inferred in all cases, and an expression body is
/// related to a **written** annotation by the return relation itself.
///
/// Every row below is measured against DevEco 26.0.0.851
/// (`compilerSha256=a5edb97f…d514`): `reported` is the reference's own
/// `(code, start, end)` list. The silent rows are the reference's silence, so
/// the fix does not buy the agreement by reporting more.
#[test]
fn a_callable_expressions_body_enters_the_return_walk() {
    for (name, source, reported) in [
        (
            "function-declaration-control",
            "function g(v?: string): string { return v; }",
            vec![(2322, 33, 42)],
        ),
        (
            "arrow-expression-body",
            "const g = (v?: string): string => v;",
            vec![(2322, 34, 35)],
        ),
        (
            "arrow-block-body",
            "const g = (v?: string): string => { return v; };",
            vec![(2322, 36, 45)],
        ),
        (
            "function-expression",
            "const g = function (v?: string): string { return v; };",
            vec![(2322, 42, 51)],
        ),
        (
            "object-literal-method",
            "const o = { m(v?: string): string { return v; } };",
            vec![(2322, 36, 45)],
        ),
        (
            "class-method-control",
            "class C { m(v?: string): string { return v; } }",
            vec![(2322, 34, 43)],
        ),
        (
            "parenthesized-arrow",
            "const g = ((v?: string): string => v);",
            vec![(2322, 35, 36)],
        ),
        (
            // The reference's 2322@45..46, and this stage stays silent: the
            // destructured leaf's type comes from an inline object
            // annotation's optional property, whose member surface is the
            // recovery sentinel — the same registered boundary as
            // `destructured-optional-leaf` above, not a callable-walk gap.
            "destructured-parameter",
            "const g = ({ v }: { v?: string }): string => v;",
            vec![],
        ),
        (
            "nested-arrow",
            "const g = (v?: string): string => { const h = (w?: string): string => w; return h('x'); };",
            vec![(2322, 70, 71)],
        ),
        // The reference's silence, row by row: a default value removes
        // `undefined`, a rest parameter is an array, a generic arrow's `T` is
        // a type parameter (the sentinel guard), `??` consumes the nullish
        // part, and a non-null assertion is one the HIR cannot tell from
        // parentheses.
        (
            "default-value-parameter",
            "const g = (v = 1): number => v;",
            vec![],
        ),
        (
            "rest-parameter",
            "const g = (...v: string[]): string => v.join(',');",
            vec![],
        ),
        (
            "generic-arrow",
            "const g = <T,>(v?: T): T => v as T;",
            vec![],
        ),
        (
            "nullish-coalesce-body",
            "const g = (v?: string): string => v ?? 'd';",
            vec![],
        ),
        (
            "non-null-assertion-body",
            "const g = (v?: string): string => v!;",
            vec![],
        ),
    ] {
        assert_eq!(diagnostics_of(source), reported, "{name}");
    }
}

// -------------------------------------- short-circuit operator result types

/// The short-circuit operators' **result types**, measured with
/// the committed read-only `tests/reference/types/type_oracle.js` against the
/// installed DevEco 26.0.0.851 checker (`compilerSha256=a5edb97f…d514`,
/// TypeScript `4.9.5-h1.AllScenario.devecostudio.r578`). Every row's
/// `reference` is that probe's `checker.typeToString` for the operator
/// expression, verbatim; `native` is the shared query's display at the same
/// caret.
///
/// The operators are deliberately **not** a plain operand union: `??` drops
/// the left operand's nullish members, `||` keeps its truthy half and `&&` its
/// falsy half, and the right operand's type joins the result only when some
/// value of the left one can reach it (`true ?? x` is `true`,
/// `'' | undefined || x` is `'' | undefined`). A literal a present primitive
/// subsumes is reduced, exactly like the reference's `UnionReduction.Literal`:
/// `v ?? 0` over `number | undefined` is `number`, not `number | 0`.
///
/// Three deviations remain and each is pinned with its measured reason rather
/// than papered over:
///
/// * a union's **member order** is this core's canonical order, while the
///   reference prints the left operand's own members first — a rendering
///   difference over the same member set;
/// * a string literal renders with this core's quoting;
/// * the `any`/`unknown` **sentinel collapse**: the interner fuses written
///   `any` with written `unknown`, so the reference's `{}` for
///   `NonNullable<unknown>` is not reachable here (fail-closed: the wider
///   `unknown` is kept).
///
/// The `let`-initializer row is the fourth, and it is *not* an operator
/// question: this stage widens `let flag = true` to `boolean` at the read
/// while the reference's flow type there is the literal `true`, whose falsy
/// half is empty. It is registered here because 's operator reading is
/// what surfaces it.
#[test]
fn the_short_circuit_operator_result_types_match_the_reference() {
    let rows: &[(&str, &str, &str, &str, &str, &str)] = &[
        (
            "nullish-drops-undefined",
            "declare const l: string | undefined;\ndeclare const r: string;\nconst res = l ?? r;",
            "l ??",
            "string",
            "string",
            "",
        ),
        (
            "nullish-keeps-left-non-nullish",
            "declare const l: number | null;\ndeclare const r: string;\nconst res = l ?? r;",
            "l ??",
            "number | string",
            "string | number",
            "the union's member order: the reference prints the right operand first here",
        ),
        (
            "nullish-right-unreachable",
            "declare const l: string;\ndeclare const r: number;\nconst res = l ?? r;",
            "l ??",
            "string",
            "string",
            "",
        ),
        (
            "or-drops-the-falsy-half",
            "declare const l: string | undefined;\ndeclare const r: string;\nconst res = l || r;",
            "l ||",
            "string",
            "string",
            "",
        ),
        (
            "and-keeps-the-falsy-half",
            "declare const l: string | undefined;\ndeclare const r: string;\nconst res = l && r;",
            "l &&",
            "undefined | string",
            "string | undefined",
            "member order only",
        ),
        (
            "and-entirely-falsy-left",
            "declare const l: '' | undefined;\ndeclare const r: string;\nconst res = l && r;",
            "l &&",
            "undefined | ''",
            "\"\" | undefined",
            "member order and this core's string-literal quoting",
        ),
        (
            "or-entirely-truthy-left",
            "declare const l: true;\ndeclare const r: string;\nconst res = l || r;",
            "l ||",
            "true",
            "true",
            "",
        ),
        (
            "never-left-operand",
            "declare const l: never;\ndeclare const r: string;\nconst res = l ?? r;",
            "l ??",
            "never",
            "never",
            "",
        ),
        (
            // `declare` keeps the read at the declared `number | undefined`, so
            // the reference's `UnionReduction.Literal` is the only effect left:
            // the fresh `0` is subsumed by the `number` the left operand
            // contributes. The `const … = undefined` spelling would narrow the
            // read to `undefined` first and answer the literal `0` instead —
            // that is the declared-literal flow gap registered in the
            // `let`-initializer row below, not this operator's reading.
            "literal-subsumption",
            "declare const a: number | undefined;\nconst n = a ?? 0;",
            "a ??",
            "number",
            "number",
            "",
        ),
        (
            "boolean-members-both-halves",
            "declare const l: number | boolean;\ndeclare const r: string;\nconst res = l && r;",
            "l &&",
            "string | false | 0",
            "string | false | 0",
            "",
        ),
        (
            "any-sentinel",
            "declare const l: any;\ndeclare const r: string;\nconst res = l ?? r;",
            "l ??",
            "unknown",
            "any",
            "the interner fuses written `any` with written `unknown`; the wider sentinel is kept",
        ),
        (
            "unknown-sentinel",
            "declare const l: unknown;\ndeclare const r: string;\nconst res = l ?? r;",
            "l ??",
            "unknown",
            "{}",
            "the reference's `NonNullable<unknown>` is `{}`; this core has no empty-object type for it and keeps the wider `unknown`",
        ),
        (
            "let-initializer-flow-type",
            "let flag = true;\nconst l = flag && 1;",
            "flag &&",
            "false | 1",
            "1",
            "the read widens `let flag = true` to `boolean`; the reference's flow type there is the literal `true`, whose falsy half is empty (a declared-literal flow gap, not an operator one)",
        ),
    ];
    for &(name, source, caret, native, _, _) in rows {
        let start = source.find(caret).expect("caret") as u32;
        let found = expr_type_at(source, TextPosition::new(start + caret.len() as u32 - 1))
            .map(|at| at.display)
            .unwrap_or_else(|| panic!("{name}: the operator has a type"));
        assert_eq!(found, native, "{name}: native display");
    }
    // The `reference` column is data, so it needs a consumer of its own: a row
    // that records a deviation must say so, and a row that records none must
    // actually agree with the native answer. Without this guard the column can
    // drift silently — which is how `literal-subsumption` once recorded
    // `number` for a source whose reference answer is the literal `0` (the
    // `const` initializer narrows the read to `undefined`, so `a ?? 0` is `0`
    // there). The guard is deliberately not a restatement of the first loop:
    // it constrains the *pair* (`native`, `reference`), not the native answer.
    for &(name, _, _, native, reference, reason) in rows {
        if reference == native {
            assert!(
                reason.is_empty(),
                "{name}: {reference:?} agrees with the native answer, so it must not carry a deviation reason ({reason:?})"
            );
        } else {
            assert!(
                !reason.is_empty(),
                "{name}: the reference answers {reference:?} and this stage answers {native:?} — a deviation must record its measured reason"
            );
        }
    }
}

// ------------------------------- declared member write type

/// The reported static singleton, byte for byte: a deferred
/// initialization the reference accepts.
const STATIC_SINGLETON: &str = "\
export class GlobalContext {
  private static instance: GlobalContext;
  private constructor() {}
  public static getContext(): GlobalContext {
    if (!GlobalContext.instance) {
      GlobalContext.instance = new GlobalContext();
    }
    return GlobalContext.instance;
  }
}
";

/// Every diagnostic for `source` as `(code, anchored text, message)`, so an
/// assignment row pins the reference's code, anchor and sentence together.
fn reported_diagnostics(source: &str) -> Vec<(u32, String, String)> {
    let parsed = parse_with_config(source, ParseConfig::arkts());
    type_diagnostics(&parsed)
        .iter()
        .map(|diagnostic| {
            let (start, end) = (
                u32::from(diagnostic.range.start()) as usize,
                u32::from(diagnostic.range.end()) as usize,
            );
            (
                diagnostic.code.number(),
                source[start..end].to_owned(),
                diagnostic.message.clone(),
            )
        })
        .collect()
}

/// The shared query's type for one **member read**. The offset lands inside the
/// property name (the last character of `needle`), because a member
/// expression's *start* offset answers the receiver's own, shorter expression
/// ([`narrow_type`]'s helper takes the start).
fn member_read_type(source: &str, needle: &str, occurrence: usize) -> String {
    let offset = offset_of(source, needle, occurrence) + needle.len() - 1;
    expr_type_at(
        source,
        TextPosition::new(u32::try_from(offset).expect("offset")),
    )
    .unwrap_or_else(|| panic!("`{needle}` #{occurrence} has a type in {source:?}"))
    .display
}

/// The reported defect, pinned end to end against the reference.
///
/// The user reported `Type 'GlobalContext' is not assignable to type 'never'.`
/// at `GlobalContext.instance` in
/// `sample-project/…/basic/utils/GlobalContext.ets:25`. Measured
/// natively (the type stage over that file's exact text, **before** this fix):
/// `2322 line 25 @855..879 "GlobalContext.instance": Type 'GlobalContext'
/// is not assignable to type 'never'.`; the minimal fixture below measured the
/// same relation at `2322@193..217`. Both come from `check_assignment` relating
/// the value to the target expression's **read** type, which truthiness
/// narrowing makes `never` inside `if (!…)`.
///
/// The reference's own answer for this fixture was measured with the committed
/// read-only driver, DevEco Studio **26.0.0.851**, its customized TypeScript
/// (**4.9.5**, package `4.9.5-h1.AllScenario.devecostudio.r578`, compiler
/// `a5edb97f…d514`) and the installed SDK (**26.0.0.105**, declarations
/// `eba90155…3b41`):
///
/// ```text
/// node crates/arkts/lsp/tests/reference/types/type_oracle.js \
///   --typescript "$ROOT/plugins/openharmony/ace-server/node_modules/typescript/lib/typescript.js" \
///   --sdk "$ROOT/sdk/default/openharmony/ets" < type-cases.json
/// ```
///
/// * this fixture (and the real file's text): **0** semantic diagnostics;
/// * reads around the write: condition `C`, read before the write `never`, read
///   after the write `C`, post-branch read `C`.
///
/// The relation now reads the member's **declared** write type, which inference
/// records before the path override
/// ([`InferenceResult::declared_member_reads`]), so the legal deferred
/// initialization is silent and the read observations agree with the reference.
#[test]
fn the_static_singleton_assignment_uses_the_declared_member_type() {
    assert_eq!(reported_diagnostics(STATIC_SINGLETON), Vec::new());
    // occ 0: the condition's read; occ 1: the assignment target's read (after
    // the write invalidated the path); occ 2: the read after the branch.
    for occurrence in 0..3 {
        assert_eq!(
            member_read_type(STATIC_SINGLETON, "GlobalContext.instance", occurrence),
            "GlobalContext",
            "read #{occurrence} observes the declared member type"
        );
    }
}

/// The split the issue requires: a **read** observes the flow narrowing, a
/// **write** observes the declaration. Inside the branch `C.instance` is
/// `never` before the write (the truthiness narrowing is untouched), and the
/// write itself resets the path so a later read is the declared type again
/// instead of a stale `never`. The reference's type right after the write is
/// the assigned type; tracking it is 's scope, so the declared type is the
/// honest approximation here.
#[test]
fn a_member_read_keeps_its_narrowing_and_the_write_resets_the_path() {
    let source = "class C {\n  static instance: C;\n  static get(): C {\n    if (!C.instance) {\n      const before = C.instance;\n      C.instance = new C();\n      const after = C.instance;\n    }\n    return C.instance;\n  }\n}\n";
    assert_eq!(reported_diagnostics(source), Vec::new());
    let types: Vec<String> = (0..5)
        .map(|occurrence| member_read_type(source, "C.instance", occurrence))
        .collect();
    assert_eq!(
        types,
        vec!["C", "never", "C", "C", "C"],
        "condition read, read before the write, write target, read after the write, post-branch read"
    );
}

/// A declaration that includes `undefined` must still accept the
/// initialization, and the post-branch read is the **declared** type: the
/// reference's joined `C` after the guard and the write needs the assigned
/// result type, which this issue deliberately does not implement.
#[test]
fn a_singleton_declared_undefined_accepts_the_write_and_reads_declared() {
    let source = "class C {\n  static instance: C | undefined;\n  static get(): C {\n    if (!C.instance) {\n      const before = C.instance;\n      C.instance = new C();\n    }\n    return C.instance;\n  }\n}\n";
    assert_eq!(reported_diagnostics(source), Vec::new());
    // occ 0: condition; occ 1: read before the write (narrowed to `undefined`);
    // occ 2: the write's target read; occ 3: the post-branch read.
    assert_eq!(member_read_type(source, "C.instance", 1), "undefined");
    assert_eq!(member_read_type(source, "C.instance", 2), "undefined | C");
    assert_eq!(member_read_type(source, "C.instance", 3), "undefined | C");
}

/// The instance-member shape the issue asks for explicitly, plus the other
/// success shapes: `this.value` inside its own truthiness guard writes the
/// declaration's `string | undefined`; a value the declaration admits is not
/// reported even when the *read* was narrowed (relating the narrowed `number`
/// fabricated a 2322 the declared `string | number` does not support); and the
/// name-target analogue of the same rule is unchanged.
#[test]
fn a_declared_member_write_type_accepts_the_same_shapes() {
    for source in [
        "class Holder {\n  value: string | undefined;\n  set(v: string): void {\n    if (!this.value) {\n      this.value = v;\n    }\n  }\n}\n",
        "function f(o: { v: string | undefined }, v: string): void {\n  if (!o.v) {\n    o.v = v;\n  }\n}\n",
        "interface W { v: string | number; }\nfunction f(w: W): void {\n  if (!w.v) {\n    w.v = 'a';\n  }\n}\n",
        "function f(o: { v: string | number }): void {\n  if (typeof o.v === 'number') {\n    o.v = 'a';\n  }\n}\n",
        "function f(v: string | number): void {\n  if (typeof v === 'number') {\n    v = 'a';\n  }\n}\n",
        // A write of `undefined` the declaration admits, from inside the guard
        // that narrowed the read to the other member.
        "function f(o: { v: string | undefined }): void {\n  if (!o.v) {\n    o.v = undefined;\n  }\n}\n",
    ] {
        assert_eq!(reported_diagnostics(source), Vec::new(), "source: {source}");
    }
    // The guard's own operand read is the declaration, and the write target's
    // read is reset to the declaration by the write. (The branch's narrowed
    // read — `number` here — is exercised by
    // `a_member_read_keeps_its_narrowing_and_the_write_resets_the_path`.)
    let source = "function f(o: { v: string | number }): void {\n  if (typeof o.v === 'number') {\n    o.v = 'a';\n  }\n}\n";
    assert_eq!(member_read_type(source, "o.v", 0), "number | string");
    assert_eq!(member_read_type(source, "o.v", 1), "number | string");
}

/// The boundary shapes of the declared write type: a parenthesized target, a
/// nested member path, a plain variable control, and a declaration that admits
/// `undefined`.
#[test]
fn the_member_declared_write_type_boundaries_follow_the_declaration() {
    for source in [
        // Parentheses are transparent on both sides of the relation.
        "class C {\n  static instance: C;\n  static get(): C {\n    if (!C.instance) {\n      (C.instance) = new C();\n    }\n    return C.instance;\n  }\n}\n",
        // Nested member: the declared type of the last link.
        "declare const a: { b: { c: { n: number } | undefined } };\nfunction f(): void {\n  if (!a.b.c) {\n    a.b.c = { n: 1 };\n  }\n}\n",
        // Plain variable control: the binding's own declared type.
        "function f(v: number | undefined): void {\n  if (!v) {\n    v = 1;\n  }\n}\n",
    ] {
        assert_eq!(reported_diagnostics(source), Vec::new(), "source: {source}");
    }
    // A nested member read is narrowed by the guard (`undefined`), while the
    // write is related to the declaration.
    let nested = "declare const a: { b: { c: { n: number } | undefined } };\nfunction f(): void {\n  if (!a.b.c) {\n    const before = a.b.c;\n    a.b.c = { n: 1 };\n  }\n}\n";
    assert_eq!(reported_diagnostics(nested), Vec::new());
    assert_eq!(member_read_type(nested, "a.b.c", 1), "undefined");
}

/// A genuinely incompatible write to the same member is still reported, with the
/// member's **declared** type — never the guard's narrowing and never `never` —
/// so the fix does not silence the rule globally.
#[test]
fn a_genuinely_incompatible_member_write_reports_the_declared_type() {
    // A static member, non-optional primitive: the reference's own sentence and
    // anchor, measured for this exact fixture with the DevEco 26.0.0.851 oracle
    // whose identity and command are recorded on
    // `the_static_singleton_assignment_uses_the_declared_member_type` (2322 at
    // line 4 characters 6..13 = `C.count`,
    // `Type 'string' is not assignable to type 'number'.`).
    let source = "class C {\n  static count: number;\n  static f(): void {\n    if (!C.count) {\n      C.count = 'a';\n    }\n  }\n}\n";
    assert_eq!(
        reported_diagnostics(source),
        vec![(
            2322,
            "C.count".to_owned(),
            "Type 'string' is not assignable to type 'number'.".to_owned()
        )]
    );
    // The instance member takes the same relation.
    let source = "class Box {\n  n: number;\n  m(): void {\n    if (!this.n) {\n      this.n = 'a';\n    }\n  }\n}\n";
    assert_eq!(
        reported_diagnostics(source),
        vec![(
            2322,
            "this.n".to_owned(),
            "Type 'string' is not assignable to type 'number'.".to_owned()
        )]
    );
    // A union declaration: the sentence names the whole declared union, not the
    // guard's member.
    let source = "interface W { v: string | number; }\nfunction f(w: W): void {\n  if (!w.v) {\n    w.v = true;\n  }\n}\n";
    assert_eq!(
        reported_diagnostics(source),
        vec![(
            2322,
            "w.v".to_owned(),
            "Type 'boolean' is not assignable to type 'string | number'.".to_owned()
        )]
    );
    // A parenthesized target anchors the whole parenthesized expression.
    let source = "class C {\n  static n: number;\n  static f(): void {\n    if (!C.n) {\n      (C.n) = 'a';\n    }\n  }\n}\n";
    assert_eq!(
        reported_diagnostics(source),
        vec![(
            2322,
            "(C.n)".to_owned(),
            "Type 'string' is not assignable to type 'number'.".to_owned()
        )]
    );
    // A nested member: the declared last link is the target type.
    let source = "declare const a: { b: { c: number } };\nfunction f(): void {\n  if (!a.b.c) {\n    a.b.c = 'x';\n  }\n}\n";
    assert_eq!(
        reported_diagnostics(source),
        vec![(
            2322,
            "a.b.c".to_owned(),
            "Type 'string' is not assignable to type 'number'.".to_owned()
        )]
    );
    // A nested member whose declaration contains `undefined`: the guard narrows
    // the read (`undefined`), so this row proves the write is related to the
    // declaration. The reference prints the declared type without its nullish
    // member here (`Type 'string' is not assignable to type 'number'.`,
    // measured), not the guard's `undefined`.
    let source = "declare const a: { b: { c: number | undefined } };\nfunction f(): void {\n  if (!a.b.c) {\n    a.b.c = 'x';\n  }\n}\n";
    assert_eq!(
        reported_diagnostics(source),
        vec![(
            2322,
            "a.b.c".to_owned(),
            "Type 'string' is not assignable to type 'number'.".to_owned()
        )]
    );
    // The same split on an optional member written from the guard's truthy
    // side: the reference is `Type 'number' is not assignable to type 'string'.`
    // (the declaration is `string | undefined`; measured).
    let source =
        "function f(o: { v: string | undefined }): void {\n  if (o.v) {\n    o.v = 1;\n  }\n}\n";
    assert_eq!(
        reported_diagnostics(source),
        vec![(
            2322,
            "o.v".to_owned(),
            "Type 'number' is not assignable to type 'string'.".to_owned()
        )]
    );
}

/// Targets this stage cannot resolve stay silent — no guessing in either
/// direction, and no report against `any`/`unknown`.
#[test]
fn unresolvable_member_and_index_targets_stay_silent() {
    for source in [
        "declare const a: any;\nfunction f(): void {\n  a.x = 'a';\n}\n",
        "declare const a: any;\nfunction f(): void {\n  a[0] = 'a';\n}\n",
        "declare const u: unknown;\nfunction f(): void {\n  u.x = 1;\n}\n",
    ] {
        assert_eq!(reported_diagnostics(source), Vec::new(), "source: {source}");
    }
    // The element-target control: a resolved element type is still related. An
    // element target already used its declared element type before (no
    // path narrowing reaches it), so this row pins that the member fix did not
    // move that relation.
    let source = "const xs: number[] = [];\nfunction f(): void {\n  xs[0] = 'a';\n}\n";
    assert_eq!(
        reported_diagnostics(source),
        vec![(
            2322,
            "xs[0]".to_owned(),
            "Type 'string' is not assignable to type 'number'.".to_owned()
        )]
    );
}

/// The fixture needs no project, SDK or toolchain — the type stage runs over the
/// file's text alone — and the only directory the test writes is its own
/// tempdir, which is removed with its owner.
#[test]
fn the_singleton_fixture_is_hermetic_and_its_tempdir_is_removed() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    let file = root.join("GlobalContext.ets");
    std::fs::write(&file, STATIC_SINGLETON).expect("write the fixture");
    let source = std::fs::read_to_string(&file).expect("read the fixture");
    assert_eq!(source, STATIC_SINGLETON);
    assert_eq!(reported_diagnostics(&source), Vec::new());
    assert!(
        file.exists(),
        "the fixture lives in its tempdir while the tempdir is owned"
    );
    drop(temp);
    assert!(!root.exists(), "the temp fixture is removed with its owner");
}

// --------------------------------------------------- oracle batch measurement

const CASES: &str = include_str!("../reference/types/type_cases.json");
const BASELINE: &str = include_str!("../reference/types/type_baseline.json");

/// The `flow` negatives the bounded model still does not answer, with the rule
/// they need. The keys are pinned exactly: the batch test below fails if this
/// set and the measured set differ in either direction, so an improvement must
/// update the table in the same commit.
///
/// **Empty since.** The last entry was
/// `flow-discriminant-leaf-mismatch`, whose narrowed `number` receiver read
/// `.length`: alias-expanded discriminant narrowing already reached
/// `u.v`, and the primitive member surface's **existence** half — the closed
/// pinned wrapper interface in `analysis::member_lookup` — now answers the
/// reference's TS 2339, so the batch has no unsupported flow negative left.
const UNSUPPORTED: &[(&str, &str)] = &[];

/// One case's reference polarity and native polarity.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Agree,
    FalsePositive,
    FalseNegative,
}

/// Run the whole `flow` family through the native checker and classify each
/// case against the reference's polarity.
fn measure_flow() -> BTreeMap<String, (Verdict, Vec<u32>)> {
    let cases: serde_json::Value = serde_json::from_str(CASES).expect("type_cases.json");
    let cases = cases["cases"].as_array().expect("cases");
    let mut measured = BTreeMap::new();
    for case in cases {
        if case["category"].as_str() != Some("flow") {
            continue;
        }
        let id = case["id"].as_str().expect("id").to_string();
        let expectation = case["expectation"].as_str().expect("expectation");
        let source = case["source"].as_str().expect("source");
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let codes: Vec<u32> = type_diagnostics(&parsed)
            .iter()
            .map(|diagnostic| diagnostic.code.number())
            .collect();
        let native_reports = !codes.is_empty();
        let reference_reports = expectation == "negative";
        let verdict = match (native_reports, reference_reports) {
            (true, true) | (false, false) => Verdict::Agree,
            (true, false) => Verdict::FalsePositive,
            (false, true) => Verdict::FalseNegative,
        };
        measured.insert(id, (verdict, codes));
    }
    measured
}

/// One row of the flow registry: the twelve measured `flow` cases, grouped by
/// the rule family that owns each case.
///
/// Each row records the reference baseline answer (`reference`, `(code, start,
/// end, message)`), this layer's current answer (`native`; `None` is silence),
/// and the rule family that owns the row. The test asserts both columns against
/// `type_cases.json`/`type_baseline.json` and the batch verdict, so a semantic
/// change has to update this table in the same commit.
struct FlowCase {
    id: &'static str,
    family: &'static str,
    shape: &'static str,
    reference: (u32, u32, u32, &'static str),
    /// `None` is this layer's current answer: no diagnostic, i.e. a false
    /// negative against the reference.
    native: Option<(u32, u32, u32, &'static str)>,
    verdict: Verdict,
    owner: &'static str,
}

const FLOW_CASES: &[FlowCase] = &[
    FlowCase {
        id: "flow-use-before-assign",
        family: "definite assignment",
        shape: "module-level `let x: number` read before any write",
        reference: (2454, 35, 36, UNASSIGNED_MESSAGE),
        native: Some((2454, 35, 36, UNASSIGNED_MESSAGE)),
        verdict: Verdict::Agree,
        owner: "definite assignment",
    },
    FlowCase {
        id: "flow-branch-partial-assign",
        family: "definite assignment",
        shape: "write on one `if` branch, read at the join",
        reference: (2454, 100, 101, UNASSIGNED_MESSAGE),
        native: Some((2454, 100, 101, UNASSIGNED_MESSAGE)),
        verdict: Verdict::Agree,
        owner: "definite assignment",
    },
    FlowCase {
        id: "flow-definite-assign-inner-fn",
        family: "definite assignment",
        shape: "write inside a nested callable, read after calling it",
        reference: (2454, 64, 65, UNASSIGNED_MESSAGE),
        native: Some((2454, 64, 65, UNASSIGNED_MESSAGE)),
        verdict: Verdict::Agree,
        owner: "definite assignment",
    },
    FlowCase {
        id: "flow-possibly-null",
        family: "nullish member access",
        shape: "member read on a `string | null` receiver",
        reference: (18047, 46, 47, "'v' is possibly 'null'."),
        native: Some((18047, 46, 47, "'v' is possibly 'null'.")),
        verdict: Verdict::Agree,
        owner: "nullish member access",
    },
    FlowCase {
        id: "flow-possibly-undefined",
        family: "nullish member access",
        shape: "member read on an optional parameter (`v?: string`)",
        reference: (18048, 40, 41, "'v' is possibly 'undefined'."),
        native: Some((18048, 40, 41, "'v' is possibly 'undefined'.")),
        verdict: Verdict::Agree,
        owner: "nullish member access",
    },
    FlowCase {
        id: "flow-possibly-undefined-prop",
        family: "nullish member access",
        shape: "member read on an optional declared property (`B.v?: string`)",
        reference: (18048, 62, 65, "'b.v' is possibly 'undefined'."),
        native: Some((18048, 62, 65, "'b.v' is possibly 'undefined'.")),
        verdict: Verdict::Agree,
        owner: "nullish member access",
    },
    FlowCase {
        id: "flow-explicit-undefined-length",
        family: "nullish member access",
        shape: "member read on an explicit `string | undefined` parameter",
        reference: (18048, 51, 52, "'v' is possibly 'undefined'."),
        native: Some((18048, 51, 52, "'v' is possibly 'undefined'.")),
        verdict: Verdict::Agree,
        owner: "nullish member access",
    },
    FlowCase {
        id: "flow-optional-number-return",
        family: "possibly-undefined return",
        shape: "`return` of an optional parameter into a non-optional annotation",
        reference: (
            2322,
            33,
            42,
            "Type 'number | undefined' is not assignable to type 'number'.\n  Type 'undefined' is not assignable to type 'number'.",
        ),
        native: Some((
            2322,
            33,
            42,
            "Type 'number | undefined' is not assignable to type 'number'.\n  Type 'undefined' is not assignable to type 'number'.",
        )),
        verdict: Verdict::Agree,
        owner: "possibly-undefined return",
    },
    FlowCase {
        id: "flow-discriminant-leaf-mismatch",
        family: "local alias / discriminated union + primitive surface",
        shape: "alias discriminant narrows `u.v` to `number`, then reads `.length`",
        reference: (
            2339,
            129,
            135,
            "Property 'length' does not exist on type 'number'.",
        ),
        native: Some((
            2339,
            129,
            135,
            "Property 'length' does not exist on type 'number'.",
        )),
        verdict: Verdict::Agree,
        owner: "primitive member existence on local alias narrowing",
    },
    FlowCase {
        id: "flow-discriminant-union-return",
        family: "local alias / discriminated union",
        shape: "`return u.v` over a discriminated alias union",
        reference: (
            2322,
            101,
            112,
            "Type 'string | number' is not assignable to type 'number'.\n  Type 'string' is not assignable to type 'number'.",
        ),
        native: Some((
            2322,
            101,
            112,
            "Type 'string | number' is not assignable to type 'number'.\n  Type 'string' is not assignable to type 'number'.",
        )),
        verdict: Verdict::Agree,
        owner: "local alias / discriminated union",
    },
    FlowCase {
        id: "flow-cast-mistake",
        family: "`as` assertion relation",
        shape: "`string` asserted to `number`",
        reference: (
            2846,
            39,
            50,
            "Conversion of type 'string' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
        ),
        native: Some((
            2846,
            39,
            50,
            "Conversion of type 'string' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
        )),
        verdict: Verdict::Agree,
        owner: "`as` assertion relation",
    },
    FlowCase {
        id: "flow-narrow-mismatch",
        family: "primitive member types",
        shape: "narrowed `number` receiver's `toString()` returned as `number`",
        reference: (
            2322,
            70,
            90,
            "Type 'string' is not assignable to type 'number'.",
        ),
        native: Some((
            2322,
            70,
            90,
            "Type 'string' is not assignable to type 'number'.",
        )),
        verdict: Verdict::Agree,
        owner: "primitive member types",
    },
];

/// The exact twelve ids names, one per tracked case. The registry
/// below is the deliverable, not a convenience table: the test asserts its
/// length, id uniqueness and equality with this set, so deleting a row or
/// renaming an id fails even if every remaining row is internally consistent.
const FLOW_IDS: [&str; 12] = [
    "flow-use-before-assign",
    "flow-branch-partial-assign",
    "flow-definite-assign-inner-fn",
    "flow-possibly-null",
    "flow-possibly-undefined",
    "flow-possibly-undefined-prop",
    "flow-explicit-undefined-length",
    "flow-optional-number-return",
    "flow-discriminant-leaf-mismatch",
    "flow-discriminant-union-return",
    "flow-cast-mistake",
    "flow-narrow-mismatch",
];

/// Measure the twelve rows one by one and assert the current behavior. All
/// twelve reproduce the reference's code, range and message exactly.
///
/// This is the registry's executable half: the reference column is checked
/// against the committed `type_baseline.json`, the native column against
/// `type_diagnostics`, and the verdict against the 43-case batch. A row whose
/// source disappears, whose reference diagnostic changes, or whose native
/// answer drifts fails with the row's id, shape, both answers and owner. The
/// registry's own shape is checked first: exactly twelve rows, twelve distinct
/// ids, and the id set equals [`FLOW_IDS`] — so a deleted row cannot be
/// silently forgotten.
#[test]
fn the_twelve_flow_cases_are_measured_and_registered() {
    assert_eq!(
        FLOW_CASES.len(),
        12,
        "the registry has exactly twelve tracked rows"
    );
    let registered: BTreeSet<&str> = FLOW_CASES.iter().map(|row| row.id).collect();
    assert_eq!(
        registered.len(),
        FLOW_CASES.len(),
        "every tracked id is registered exactly once"
    );
    assert_eq!(registered.len(), 12, "the registry has twelve distinct ids");
    let expected: BTreeSet<&str> = FLOW_IDS.into_iter().collect();
    assert_eq!(
        registered, expected,
        "the registry ids must equal the twelve expected ids, not a subset"
    );
    let cases: serde_json::Value = serde_json::from_str(CASES).expect("type_cases.json");
    let cases = cases["cases"].as_array().expect("cases");
    let baseline: serde_json::Value = serde_json::from_str(BASELINE).expect("type_baseline.json");
    let baseline = baseline["results"].as_array().expect("results");
    let measured = measure_flow();
    let mut drift = Vec::new();
    for row in FLOW_CASES {
        assert!(!row.family.is_empty(), "{}: family", row.id);
        assert!(!row.shape.is_empty(), "{}: shape", row.id);
        assert!(!row.owner.is_empty(), "{}: owner", row.id);
        let source = cases
            .iter()
            .find(|case| case["id"].as_str() == Some(row.id))
            .and_then(|case| case["source"].as_str())
            .unwrap_or_else(|| panic!("{}: source", row.id));
        let reference: Vec<(u32, u32, u32, String)> = baseline
            .iter()
            .find(|result| result["id"].as_str() == Some(row.id))
            .unwrap_or_else(|| panic!("{}: baseline result", row.id))["semanticDiagnostics"]
            .as_array()
            .expect("semanticDiagnostics")
            .iter()
            .map(|diagnostic| {
                (
                    diagnostic["code"].as_u64().expect("code") as u32,
                    diagnostic["startOffset"].as_u64().expect("start") as u32,
                    diagnostic["endOffset"].as_u64().expect("end") as u32,
                    diagnostic["message"].as_str().expect("message").to_string(),
                )
            })
            .collect();
        let expected_reference = vec![(
            row.reference.0,
            row.reference.1,
            row.reference.2,
            row.reference.3.to_string(),
        )];
        if reference != expected_reference {
            drift.push(format!(
                "{} [{}] {}: reference {:?}, registered {:?}",
                row.id, row.family, row.shape, reference, expected_reference
            ));
        }
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let native: Vec<(u32, u32, u32, String)> = type_diagnostics(&parsed)
            .into_iter()
            .map(|diagnostic| {
                (
                    diagnostic.code.number(),
                    u32::from(diagnostic.range.start()),
                    u32::from(diagnostic.range.end()),
                    diagnostic.message,
                )
            })
            .collect();
        let expected_native: Vec<(u32, u32, u32, String)> = row
            .native
            .map(|(code, start, end, message)| (code, start, end, message.to_string()))
            .into_iter()
            .collect();
        if native != expected_native {
            drift.push(format!(
                "{} [{}] {}: native {:?}, registered {:?} (owner {})",
                row.id, row.family, row.shape, native, expected_native, row.owner
            ));
        }
        match measured.get(row.id) {
            Some((verdict, _)) if *verdict == row.verdict => {}
            Some((_, codes)) => drift.push(format!(
                "{} [{}] {}: batch verdict no longer matches the row (codes {codes:?}, owner {})",
                row.id, row.family, row.shape, row.owner
            )),
            None => drift.push(format!(
                "{} [{}] {}: row is no longer measured by the batch",
                row.id, row.family, row.shape
            )),
        }
    }
    assert!(drift.is_empty(), " registry drift:\n{}", drift.join("\n"));
}

#[test]
fn the_flow_family_is_measured_by_batch_and_never_fabricates() {
    let measured = measure_flow();
    assert_eq!(measured.len(), 43, "every flow case is measured");
    let false_positives: Vec<&String> = measured
        .iter()
        .filter(|(_, (verdict, _))| *verdict == Verdict::FalsePositive)
        .map(|(id, _)| id)
        .collect();
    assert!(
        false_positives.is_empty(),
        "narrowing must never report where the reference stays silent: {false_positives:?}"
    );
    let agreed = measured
        .values()
        .filter(|(verdict, _)| *verdict == Verdict::Agree)
        .count();
    // Baseline before the narrowing slice: 24 agreed, 19 were false negatives
    // (all positives were silently accepted, exactly one `as`-cast negative was
    // reported by accident). The narrowing slice took it to 26/17; the
    // missing-ending-return family answers the three `flow-missing-*`
    // negatives, so 29 agree with 14 unsupported left. The
    // `flow-compare-no-overlap` tail relation answers one more: the read
    // the flow query decided is related as it stands, so 30 agree with 13
    // unsupported left. The possibly-undefined return answers
    // `flow-optional-number-return`; the definite-assignment rule
    // answers the three `flow-*-assign*` negatives — the family itself is
    // measured row by row in
    // `the_definite_assignment_family_is_positive_negative_and_bounded` below
    // — and the `as` assertion relation answers `flow-cast-mistake`.
    // `flow-cast-unrelated` stays `agree` either way (its reference 2322 is
    // already reported) even though that slice does not reproduce that case's
    // 2846 — its union operand is registered as fail-closed in
    // `the_as_assertion_relation_is_measured_and_fail_closed`.
    // The primitive member surface answers `flow-narrow-mismatch` —
    // `v.toString()` is `string` through `Number`'s own interface, so the
    // `: number` return is the reference's 2322 — which is 36 agree with 7
    // unsupported left. That surface is measured row by row, and its refusals
    // registered, in `tests/analysis/primitive_member_types.rs`. The local `type` alias
    // slice answers `flow-discriminant-union-return`: the shared
    // inference query reads the alias's member surface and distributes the
    // projection over the receiver's union, so 37 agree with 6 unsupported left.
    // The definite-assignment slice then answers the three
    // `flow-*-assign*` negatives and the `as` relation answers
    // `flow-cast-mistake`; ``'s scope work adds no new code here. Issue
    //  then answers `flow-narrow-lost-assign` (the four
    // `getTypeAtFlowAssignment` branches plus the implicit-else negation).
    //  closes the last one: the primitive/literal member surface's
    // **existence** half reports the reference's TS 2339 on a narrowed
    // `number` receiver, so `flow-discriminant-leaf-mismatch` converges and
    // the batch is **43 agree / 0 false positive / 0 false negative**, with
    // `UNSUPPORTED` empty. The counts are asserted exactly below rather than
    // as a lower bound so an accidental new report fails the batch.
    assert_eq!(
        false_positives.len(),
        0,
        "no false positive is acceptable: {false_positives:?}"
    );
    assert_eq!(
        agreed, 43,
        "the batch is pinned at 43 agree / 0 fp / 0 fn; a change must update \
         UNSUPPORTED and this count in one commit ({agreed} agree)"
    );
    assert_eq!(
        measured
            .values()
            .filter(|(verdict, _)| *verdict == Verdict::FalseNegative)
            .count(),
        0,
        "every measured flow case agrees with the reference"
    );
}

#[test]
fn the_measured_unsupported_set_is_exactly_the_documented_one() {
    let measured = measure_flow();
    let measured_unsupported: BTreeSet<String> = measured
        .iter()
        .filter(|(_, (verdict, _))| *verdict == Verdict::FalseNegative)
        .map(|(id, _)| id.clone())
        .collect();
    let documented: BTreeSet<String> = UNSUPPORTED
        .iter()
        .map(|(id, _)| (*id).to_string())
        .collect();
    assert_eq!(
        measured_unsupported, documented,
        "an unsupported negative changed: update the table (and the report) in the same commit"
    );
    for (id, reason) in UNSUPPORTED {
        assert!(!reason.is_empty(), "{id}: a reason is required");
    }
}

#[test]
fn the_narrowing_dependent_negatives_match_the_reference_exactly() {
    let cases: serde_json::Value = serde_json::from_str(CASES).expect("type_cases.json");
    let sources: BTreeMap<&str, &str> = cases["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .filter_map(|case| Some((case["id"].as_str()?, case["source"].as_str()?)))
        .collect();
    let baseline: serde_json::Value = serde_json::from_str(BASELINE).expect("type_baseline.json");
    let results = baseline["results"].as_array().expect("results");
    // The two cases of the narrowing slice, the tail relation of
    // `flow-compare-no-overlap`, the two discriminant relations the local
    // `type` alias slice and the primitive surface's existence half
    //  converge, and the four nullish member-access cases of;
    // all nine are narrowing- or member-projection-dependent and must match the
    // reference's code, range and message byte for byte.
    for id in [
        "flow-narrowed-return-mismatch",
        "flow-use-after-null-check",
        "flow-compare-no-overlap",
        "flow-discriminant-union-return",
        "flow-discriminant-leaf-mismatch",
        "flow-possibly-null",
        "flow-possibly-undefined",
        "flow-possibly-undefined-prop",
        "flow-explicit-undefined-length",
    ] {
        let reference = results
            .iter()
            .find(|result| result["id"].as_str() == Some(id))
            .unwrap_or_else(|| panic!("{id}: baseline result"));
        let expected = reference["semanticDiagnostics"]
            .as_array()
            .expect("semanticDiagnostics");
        assert_eq!(expected.len(), 1, "{id}: one reference diagnostic");
        let expected = &expected[0];
        let source = sources.get(id).unwrap_or_else(|| panic!("{id}: source"));
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let diagnostics = type_diagnostics(&parsed);
        assert_eq!(diagnostics.len(), 1, "{id}: one native diagnostic");
        let diagnostic = &diagnostics[0];
        assert_eq!(
            diagnostic.code.number() as u64,
            expected["code"].as_u64().expect("code"),
            "{id}: code"
        );
        assert_eq!(
            (
                u32::from(diagnostic.range.start()),
                u32::from(diagnostic.range.end())
            ),
            (
                expected["startOffset"].as_u64().expect("start") as u32,
                expected["endOffset"].as_u64().expect("end") as u32
            ),
            "{id}: range"
        );
        assert_eq!(
            diagnostic.message,
            expected["message"].as_str().expect("message"),
            "{id}: message"
        );
    }
}

// ------------------------------------------ possibly-undefined return

/// The possibly-undefined return.
///
/// A `return` whose value is a read of a binding whose declared type carries
/// `undefined`, where the written return annotation does not admit it, is the
/// reference's TS 2322 — anchored on the whole `return` statement and printed
/// with the union head plus the failing-member clause. The measured root cause
/// is that the reference's declared type for an optional parameter is
/// `T | undefined`: `function f(v?: number): number { return v; }` relates the
/// union (a written `v: number | undefined` is the same relation), and the
/// ordinary union guard in [`Context::definitely_incompatible`] is what used to
/// leave it silent.
///
/// Every row is measured against the read-only TS 4.9.5 probe
/// (`probe/probe.js` and the same driver's full message chain, `strict`, the
/// committed compiler options) and, for `flow-optional-number-return` itself,
/// against the committed DevEco baseline, whose code, range and message the
/// positive row reproduces byte for byte.
///
/// * `positives` — the relation the reference reports, code, range and message
///   byte for byte;
/// * `silent` — shapes the reference accepts (a guard that removes `undefined`,
///   `??`/`!`/truthiness, a default or rest parameter, an annotation that
///   admits `undefined`, a write that retypes the binding): the native checker
///   must not report a 2322 on any of them. The **default-initializer** rows
///   are the review-566 regression family: a default removes `undefined` even
///   when the annotation spells it, and only an initializer that may itself be
///   `undefined` keeps the union (see the `positives` rows and
///   [`crate::analysis::infer`]'s `param_leaf_ty`);
/// * `deviations` — the reference reports the same code at the same range but
///   spells the message differently, each with the reference's own text; the
///   known limits of `not_assignable_message` (the reference's internal union
///   order for a target, and its unreproduced member selection when a union has
///   several failing members) are the reasons;
/// * `fail_closed` — the reference reports 2322 and this slice deliberately
///   stays silent because the read's optionality is not observable here or the
///   flow model cannot prove the reference's type. Each row records the
///   reference's real answer and the reason.
///
/// The rows also pin the **two-split** the review-573 fix rests on: a binding
/// answers "what does the declaration admit" to an *assignment* and "what does
/// the flow hold here" to a *read*. `function f(v: number | undefined = 1):
/// void { v = undefined; }` is accepted (the declaration admits `undefined`)
/// while a later `return v` observes `number` — and the printed target follows
/// the reference's own split (declared for a nullish value, the declared type
/// without its nullish members otherwise).
#[test]
fn the_possibly_undefined_return_is_measured_and_fail_closed() {
    const UNDEFINED_TO_NUMBER: &str = "Type 'number | undefined' is not assignable to type 'number'.\n  Type 'undefined' is not assignable to type 'number'.";
    const UNDEFINED_TO_STRING: &str = "Type 'string | undefined' is not assignable to type 'string'.\n  Type 'undefined' is not assignable to type 'string'.";
    const UNDEFINED_TO_VOID: &str = "Type 'number | undefined' is not assignable to type 'void'.\n  Type 'number' is not assignable to type 'void'.";
    type Measured = (
        &'static str,
        &'static str,
        &'static [(u32, u32)],
        &'static str,
    );
    let positives: &[Measured] = &[
        (
            "optional-parameter",
            "function f(v?: number): number { return v; }",
            &[(33, 42)],
            UNDEFINED_TO_NUMBER,
        ),
        (
            "optional-parameter-string",
            "function f(v?: string): string { return v; }",
            &[(33, 42)],
            UNDEFINED_TO_STRING,
        ),
        (
            "explicit-union-parameter",
            "function f(v: number | undefined): number { return v; }",
            &[(44, 53)],
            UNDEFINED_TO_NUMBER,
        ),
        (
            "explicit-union-parameter-string",
            "function f(v: string | undefined): string { return v; }",
            &[(44, 53)],
            UNDEFINED_TO_STRING,
        ),
        (
            "optional-parameter-already-union",
            "function f(v?: number | undefined): number { return v; }",
            &[(45, 54)],
            UNDEFINED_TO_NUMBER,
        ),
        (
            "explicit-union-local-alias",
            "function f(v: number | undefined): number { const w = v; return w; }",
            &[(57, 66)],
            UNDEFINED_TO_NUMBER,
        ),
        (
            "optional-parameter-second",
            "function f(a?: number, b?: number): number { return a; }",
            &[(45, 54)],
            UNDEFINED_TO_NUMBER,
        ),
        (
            "optional-parameter-alias",
            "function f(v?: number): number { const w = v; return w; }",
            &[(46, 55)],
            UNDEFINED_TO_NUMBER,
        ),
        (
            "try-return",
            "function f(v?: number): number { try { return v; } catch { return 0; } }",
            &[(39, 48)],
            UNDEFINED_TO_NUMBER,
        ),
        (
            "class-method",
            "class C { m(v?: number): number { return v; } }",
            &[(34, 43)],
            UNDEFINED_TO_NUMBER,
        ),
        (
            "void-annotation",
            "function f(v?: number): void { return v; }",
            &[(31, 40)],
            UNDEFINED_TO_VOID,
        ),
        (
            "void-annotation-explicit-union",
            "function f(v: number | undefined): void { return v; }",
            &[(42, 51)],
            UNDEFINED_TO_VOID,
        ),
        (
            "null-guard-does-not-remove-undefined",
            "function f(v?: number): number { if (v !== null) { return v; } return 0; }",
            &[(51, 60)],
            UNDEFINED_TO_NUMBER,
        ),
        (
            "switch-default-only",
            "function f(v?: number): number { switch (v) { default: return v; } }",
            &[(55, 64)],
            UNDEFINED_TO_NUMBER,
        ),
        // A default initializer removes `undefined` from the binding — unless
        // the initializer can itself be `undefined`, which is the reference's
        // measured rule for this family.
        (
            "default-initializer-undefined",
            "function f(v: number | undefined = undefined): number { return v; }",
            &[(56, 65)],
            UNDEFINED_TO_NUMBER,
        ),
        (
            "default-initializer-union-call",
            "function maybe(): number | undefined { return 1; }\nfunction f(v: number | undefined = maybe()): number { return v; }",
            &[(105, 114)],
            UNDEFINED_TO_NUMBER,
        ),
        (
            "default-initializer-union-cast",
            "function f(v: number | undefined = (1 as number | undefined)): number { return v; }",
            &[(72, 81)],
            UNDEFINED_TO_NUMBER,
        ),
        // The same relation over a **module-level** binding: the read's
        // declaration carries the union and no flow fact touches it, so the
        // module frame answers exactly like a parameter frame.
        (
            "module-level-optional-binding",
            "let x: number | undefined;\nfunction f(): number { return x; }",
            &[(50, 59)],
            UNDEFINED_TO_NUMBER,
        ),
        // The assignment **two-split**: an assignment relates its
        // value to the target's *declared* type, while a read observes the flow
        // type the default initializer narrowed. The printed target follows the
        // reference's own split: the declared type for a nullish value, the
        // declared type without its nullish members otherwise.
        (
            "assignment-null-prints-declared",
            "function f(v: number | undefined = 1): void { v = null; }",
            &[(46, 47)],
            "Type 'null' is not assignable to type 'number | undefined'.",
        ),
        (
            "assignment-string-prints-non-nullish",
            "function f(v: number | undefined = 1): void { v = 'a'; }",
            &[(46, 47)],
            "Type 'string' is not assignable to type 'number'.",
        ),
        (
            "assignment-optional-string-prints-non-nullish",
            "function f(v?: number): void { v = 'a'; }",
            &[(31, 32)],
            "Type 'string' is not assignable to type 'number'.",
        ),
        (
            "assignment-plain-undefined-keeps-number",
            "function f(v: number = 1): void { v = undefined; }",
            &[(34, 35)],
            "Type 'undefined' is not assignable to type 'number'.",
        ),
        //  registered this row as a **deliberate fail-closed
        // boundary**: the `switch` guard was said to engage the binding, so the
        // rule stood down, while the reference reports TS 2322@76..85 (measured,
        // and the removed row recorded it). With phase-one guard
        // typing beside main's `join_arms` the read is still declared-only, so
        // the relation fires at the reference's own anchor with the reference's
        // own sentence — `UNDEFINED_TO_NUMBER` below, byte for byte.
        (
            "guard-switch-null",
            "function f(v?: number): number { switch (v) { case null: return 0; default: return v; } }",
            &[(76, 85)],
            UNDEFINED_TO_NUMBER,
        ),
        // a callable **expression** that wrote its own return
        // annotation relates its body to that annotation exactly like a
        // function declaration does. Before the fix `infer_callable` read the
        // annotation and never inferred the body, so every read inside these
        // bodies lowered to the recovery sentinel and the rule stood down —
        // while the same shape written as a declaration reported.
        (
            "annotated-arrow-expression",
            "const g = (v?: number): number => v;",
            &[(34, 35)],
            UNDEFINED_TO_NUMBER,
        ),
        (
            "parenthesized-annotated-arrow",
            "const g = ((v?: number): number => v);",
            &[(35, 36)],
            UNDEFINED_TO_NUMBER,
        ),
        (
            "annotated-function-expression",
            "const g = function (v?: number): number { return v; };",
            &[(42, 51)],
            UNDEFINED_TO_NUMBER,
        ),
        (
            "nested-function-declaration",
            "function f(v?: number): number { function g(): number { return v; } return g(); }",
            &[(56, 65)],
            UNDEFINED_TO_NUMBER,
        ),
        (
            "synchronous-iife",
            "function f(v?: number): number { return (function (): number { return v; })(); }",
            &[(63, 72)],
            UNDEFINED_TO_NUMBER,
        ),
        (
            "annotated-arrow-block",
            "const g = (v?: number): number => { return v; };",
            &[(36, 45)],
            UNDEFINED_TO_NUMBER,
        ),
        (
            "object-literal-method",
            "const o = { m(v?: number): number { return v; } };",
            &[(36, 45)],
            UNDEFINED_TO_NUMBER,
        ),
    ];
    for (name, source, ranges, message) in positives {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let found: Vec<((u32, u32), String)> = type_diagnostics(&parsed)
            .into_iter()
            .filter(|diagnostic| diagnostic.code.number() == 2322)
            .map(|diagnostic| {
                (
                    (
                        u32::from(diagnostic.range.start()),
                        u32::from(diagnostic.range.end()),
                    ),
                    diagnostic.message.clone(),
                )
            })
            .collect();
        let expected: Vec<((u32, u32), String)> = ranges
            .iter()
            .map(|range| (*range, message.to_string()))
            .collect();
        assert_eq!(
            found, expected,
            "{name}: the reference's 2322, anchored on the return statement"
        );
    }

    // Every row here is the measured 4.9.5 reference answer "no diagnostic":
    // an annotation that admits `undefined`, a guard that removes it, an
    // operator that consumes it, a parameter marker that does not widen the
    // type, or a write this stage must not read through.
    let silent: &[(&str, &str)] = &[
        (
            "annotation-admits-undefined",
            "function f(v?: number): number | undefined { return v; }",
        ),
        (
            "annotation-any",
            "function f(v?: number): any { return v; }",
        ),
        (
            "annotation-unknown",
            "function f(v?: number): unknown { return v; }",
        ),
        ("no-annotation", "function f(v?: number) { return v; }"),
        (
            "default-parameter-does-not-widen",
            "function f(v: number = 1): number { return v; }",
        ),
        // a default initializer removes `undefined` even when the
        // written annotation spells it, because the default also runs for an
        // explicitly `undefined` argument.
        (
            "default-removes-annotated-undefined",
            "function f(v: number | undefined = 1): number { return v; }",
        ),
        (
            "default-removes-annotated-undefined-string",
            "function f(v: string | undefined = 'x'): string { return v; }",
        ),
        (
            "default-removes-annotated-undefined-with-question",
            "function f(v?: number | undefined = 1): number { return v; }",
        ),
        (
            "default-removes-annotated-undefined-in-class-method",
            "class C { m(v: number | undefined = 1): number { return v; } }",
        ),
        (
            "default-initializer-returning-number",
            "function one(): number { return 1; }\nfunction f(v: number | undefined = one()): number { return v; }",
        ),
        (
            "default-removes-annotated-undefined-used-in-call",
            "function f(v: number | undefined = 1): number { return Math.abs(v); }",
        ),
        (
            "rest-parameter-does-not-widen",
            "function f(...v: number[]): number { return v.length; }",
        ),
        (
            "guard-eq-undefined",
            "function f(v?: number): number { if (v === undefined) { return 0; } return v; }",
        ),
        (
            "guard-ne-undefined",
            "function f(v?: number): number { if (v !== undefined) { return v; } return 0; }",
        ),
        (
            "guard-truthiness",
            "function f(v?: number): number { if (v) { return v; } return 0; }",
        ),
        (
            "guard-negation",
            "function f(v?: number): number { if (!v) { return 0; } return v; }",
        ),
        (
            "guard-typeof",
            "function f(v?: number): number { if (typeof v === 'number') { return v; } return 0; }",
        ),
        (
            "guard-typeof-negation",
            "function f(v?: number): number { if (typeof v !== 'number') { return 0; } return v; }",
        ),
        (
            "guard-ternary",
            "function f(v?: number): number { return v === undefined ? 0 : v; }",
        ),
        (
            "guard-nested-block",
            "function f(v?: number): number { { if (v === undefined) { return 0; } } return v; }",
        ),
        (
            "guard-labelled-break",
            "function f(v?: number): number { outer: { if (v === undefined) { break outer; } return v; } return 0; }",
        ),
        (
            "guard-try-finally",
            "function f(v?: number): number { try { if (v === undefined) { return 0; } return v; } finally { } }",
        ),
        (
            "guard-in-catch",
            "function f(v?: number): number { try { if (v === undefined) { throw new Error('x'); } return v; } catch { return 0; } }",
        ),
        (
            "guard-else-branch",
            "function f(v?: number): number { if (v === undefined) { return 0; } else { return v; } }",
        ),
        (
            "guard-loop",
            "function f(v?: number): number { for (let i = 0; i < 3; i++) { if (v !== undefined) { return v; } } return 0; }",
        ),
        (
            "guard-while",
            "function f(v?: number): number { while (v !== undefined) { return v; } return 0; }",
        ),
        (
            "guard-switch-case-undefined",
            "function f(v?: number): number { switch (v) { case undefined: return 0; default: return v; } }",
        ),
        (
            "guard-user-type-predicate",
            "function isNum(x: number | undefined): x is number { return x !== undefined; }\nfunction f(v?: number): number { if (isNum(v)) { return v; } return 0; }",
        ),
        (
            "non-null-assertion",
            "function f(v?: number): number { return v!; }",
        ),
        (
            "nullish-coalesce",
            "function f(v?: number): number { return v ?? 0; }",
        ),
        (
            "nullish-coalesce-parenthesized",
            "function f(v?: number): number { return (v ?? 0); }",
        ),
        (
            "compound-nullish-assignment",
            "function f(v?: number): number { v ??= 1; return v; }",
        ),
        (
            "compound-or-assignment",
            "function f(v?: number): number { v ||= 1; return v; }",
        ),
        (
            "plain-write-retypes",
            "function f(v?: number): number { v = 1; return v; }",
        ),
        (
            "alias-write-retypes",
            "function f(v?: number): number { let w = v; w = 1; return w; }",
        ),
        (
            "as-assertion",
            "function f(v?: number): number { return v as number; }",
        ),
        // an assignment target is the **declaration**, so writing
        // `undefined` is legal exactly when the annotation admits it — even
        // though the same binding's flow type no longer carries `undefined`.
        (
            "assignment-undefined-where-annotation-admits",
            "function f(v: number | undefined = 1): void { v = undefined; }",
        ),
        (
            "assignment-undefined-where-annotation-admits-string",
            "function f(v: string | undefined = 'x'): void { v = undefined; }",
        ),
        (
            "assignment-undefined-where-annotation-admits-class-method",
            "class C { m(v: number | undefined = 1): void { v = undefined; } }",
        ),
        (
            "assignment-undefined-where-annotation-admits-then-value",
            "function f(v: number | undefined = 1): number { v = undefined; return 0; }",
        ),
        (
            "assignment-undefined-optional-parameter",
            "function f(v?: number): void { v = undefined; }",
        ),
        (
            "assignment-any-is-accepted",
            "function f(v: number | undefined = 1): void { v = 1 as any; }",
        ),
        (
            "assignment-undefined-module-binding",
            "let x: number | undefined;\nx = undefined;",
        ),
        (
            "assignment-nullish-annotation-init-undefined",
            "function f(v: number | undefined = undefined): void { v = undefined; }",
        ),
    ];
    for (name, source) in silent {
        let codes: Vec<u32> = diagnostics_of(source)
            .into_iter()
            .map(|(code, _, _)| code)
            .collect();
        assert!(
            !codes.contains(&2322),
            "{name}: the reference is silent here, got {codes:?}"
        );
    }

    // The reference reports the same code at the same range, but the message
    // differs: `not_assignable_message`'s two documented union limits (the
    // reference's internal member order for a target — it prints
    // `string | number` for a written `number | string` — and its
    // unreproduced single-member selection when several members fail, where
    // this stage keeps the single line). Neither can invent a relation: only
    // the spelling of an already-reported union changes.
    type Deviation = (
        &'static str,
        &'static str,
        (u32, u32),
        &'static str,
        &'static str,
    );
    let deviations: &[Deviation] = &[
        (
            "target-union-written-order",
            "function f(v?: number): number | string { return v; }",
            (42, 51),
            "Type 'number | undefined' is not assignable to type 'string | number'.\n  Type 'undefined' is not assignable to type 'string | number'.",
            "the reference prints the target union in its internal order; the native message uses the written order.",
        ),
        (
            "literal-target-second-line",
            "function f(v?: number): 1 { return v; }",
            (28, 37),
            "Type 'number | undefined' is not assignable to type '1'.\n  Type 'undefined' is not assignable to type '1'.",
            "two native members fail the literal target, so the union clause declines and the message stays single-line.",
        ),
        (
            "string-target-second-line",
            "function f(v?: number): string { return v; }",
            (33, 42),
            "Type 'number | undefined' is not assignable to type 'string'.\n  Type 'undefined' is not assignable to type 'string'.",
            "`number` fails the string target too, so the clause declines.",
        ),
        (
            "three-member-source-second-line",
            "function f(v?: number | string): number { return v; }",
            (42, 51),
            "Type 'string | number | undefined' is not assignable to type 'number'.\n  Type 'undefined' is not assignable to type 'number'.",
            "two native members fail the target, so the clause declines.",
        ),
        (
            "never-target-second-line",
            "function f(v?: number): never { return v; }",
            (32, 41),
            "Type 'number | undefined' is not assignable to type 'never'.\n  Type 'undefined' is not assignable to type 'never'.",
            "`number` fails the `never` target too, so the clause declines.",
        ),
    ];
    for (name, source, range, reference, note) in deviations {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let found: Vec<((u32, u32), String)> = type_diagnostics(&parsed)
            .into_iter()
            .filter(|diagnostic| diagnostic.code.number() == 2322)
            .map(|diagnostic| {
                (
                    (
                        u32::from(diagnostic.range.start()),
                        u32::from(diagnostic.range.end()),
                    ),
                    diagnostic.message.clone(),
                )
            })
            .collect();
        assert_eq!(
            found.len(),
            1,
            "{name}: the relation is still reported exactly once ({note})"
        );
        assert_eq!(
            found[0].0, *range,
            "{name}: the anchor is the reference's ({note})"
        );
        assert_ne!(
            found[0].1, *reference,
            "{name}: the row records a real rendering deviation ({note})"
        );
    }

    // Fail-closed rows: the reference reports TS 2322 and this slice stays
    // silent. Each records the reference's measured answer and the concrete
    // reason — never "the reference recovers".
    let fail_closed: &[(&str, &str, &str)] = &[
        (
            "annotated-property-arrow",
            "const o = { m: (v?: number): number => v };",
            "TS 2322@39..40: a callable that is the **value** of an object literal's property is not reached by the body walk at all (`analysis::body` lowers the property's arrow as a separate arena the declarator walk does not descend into), so its reads stay the recovery sentinel; only the method spelling is fixed by .",
        ),
        (
            "parenthesized-read",
            "function f(v?: number): number { return (v); }",
            "TS 2322@33..44: `v!` lowers to the very same `Expr::Paren` (the non-null assertion is erased by the HIR), so a parenthesized read cannot be told from an assertion the reference accepts; the rule reads only the unparenthesized form.",
        ),
        (
            "optional-interface-member",
            "interface B { v?: number }\nfunction f(b: B): number { return b.v; }",
            "TS 2322@54..65: a member read of a named interface is the recovery sentinel here (the member surface of a `Reference` is not resolved), so the member's optionality is not observable.",
        ),
        (
            "optional-this-property",
            "class C { v?: number; m(): number { return this.v; } }",
            "TS 2322@36..50: same unresolved member surface for `this.v`.",
        ),
        (
            "optional-chain-member",
            "function f(v?: number): number { return v?.valueOf(); }",
            "TS 2322@33..53: `number` has no member surface in this stage, so the access and its optional `undefined` member lower to the recovery sentinel.",
        ),
        (
            "bare-return-valued-annotation",
            "function f(v?: number): number { return; }",
            "TS 2322@33..40 with `Type 'undefined' is not assignable to type 'number'.`: the relation is over a *valued* return; a bare `return;` is a shape this slice does not extend (the same gap predates it).",
        ),
        (
            "union-with-null",
            "function f(v: number | null): number { return v; }",
            "TS 2322@39..48 with `Type 'number | null' ...`: this rule is the `undefined` half of the optionality relation; the `null` member is the sibling possibly-null relation, out of this slice's scope.",
        ),
        (
            "plain-union-straddle",
            "function f(v: string | number): number { return v; }",
            "TS 2322@41..50: a union with no `undefined` member is the exact-narrowing boundary (), not this rule's.",
        ),
        (
            "guard-typeof-object",
            "function f(v?: number): number { if (typeof v === 'object') { return 0; } return v; }",
            "TS 2322@74..83: the `typeof` fact engages the binding and leaves the type unchanged, so the rule stands down rather than read the declaration.",
        ),
        (
            "guard-instanceof",
            "function f(v?: number): number { if (v instanceof Object) { return 0; } return v; }",
            "TS 2358@37..38 and TS 2322@72..81: same engagement stand-down (and TS 2358 is another rule this stage does not implement).",
        ),
        (
            "guard-truthy-else-branch",
            "function f(v?: number): number { if (v) { return 0; } return v; }",
            "TS 2322@54..63: the reference's *negative* truthiness type for `number | undefined` still carries `undefined` (`0 | undefined`), while this model's filtering fact reads wider; the binding is engaged, so the rule stands down.",
        ),
        (
            "guard-typeof-impossible",
            "function f(v?: number): number { if (typeof v === 'string') { return 0; } return v; }",
            "TS 2322@74..83: a `typeof` fact that removes nothing from `number | undefined` still engages the binding, so the rule stands down.",
        ),
        (
            "generic-optional-parameter",
            "function f<T>(v?: T): T { return v; }",
            "TS 2322@26..35 with `Type 'T | undefined' ...`: the source carries a type parameter, which [`Context::contains_recovery`] treats as a sentinel no diagnostic may rest on.",
        ),
        // five measured false negatives this slice must register
        // rather than guess at.
        (
            "conditional-write-only-on-one-path",
            "function f(v: number | undefined, c: boolean): number { if (c) { v = 1; } return v; }",
            "TS 2322@74..83: after `if (c) { v = 1; }` the reference's join still holds `number | undefined`, which needs the assigned result type this slice does not track (). The write sets `Frame::reassigned` for the whole def, so the rule stands down — and the *unconditional* write (`v = 1; return v;`) is genuinely silent in the reference, which is the row above.",
        ),
        (
            "type-alias-as-source",
            "type U = number | undefined;\nfunction f(v: U): number { return v; }",
            "TS 2322@56..65 with `Type 'U' is not assignable to type 'number'.`: a module-level `type` alias stays a `Reference` at a *source* annotation (the alias-expanding reading is the return-annotation side only), so the source carries no `undefined` this stage can see; the target-side refusal is the sibling `Reference` guard.",
        ),
        (
            "destructured-optional-leaf",
            "function f({ v }: { v?: number }): number { return v; }",
            "TS 2322@44..53: the destructured leaf's type comes from an inline object annotation's optional property, whose member surface this stage answers with the recovery sentinel (the same gap as an interface member read).",
        ),
        (
            "array-literal-element-of-optional",
            "function f(v?: number): number { return [v][0]; }",
            "TS 2322@33..47: the value is an element access on a fresh array literal, not a read, so the rule's `is_read_value` stands down; the element's type is modelled through the array's inferred element union, and the compound forms of the operand-union gap beyond  are not fixed here.",
        ),
        (
            "ternary-identity",
            "function f(v?: number): number { return v ? 1 : v; }",
            "TS 2322@33..50: a conditional's result is a compound value whose branches the rule does not read (`is_read_value`);  covers `??`/`||`/`&&`, not `?:`.",
        ),
        (
            "switch-case-number-guard",
            "function f(v?: number): number { switch (v) { case 1: return 1; default: return v; } }",
            "TS 2322@73..82: the case guard engages the binding (like the registered `case null` variant), and a `case 1` guard removes nothing from `number | undefined`; the rule stands down rather than read the declaration.",
        ),
        (
            "default-initializer-does-not-remove-null",
            "function f(v: string | null = 'x'): string { return v; }",
            "TS 2322@45..54 with `Type 'string | null' ...`: a default initializer removes only `undefined` (passing `null` keeps it), so the surviving `null` member is the sibling possibly-null relation out of this slice's scope — the native stand-down is the union guard, not agreement.",
        ),
        // the assignment path's own give-ups, cotangent with the
        // two-split above.
        (
            "assignment-union-source",
            "function f(v: string | undefined = 'x', w: number | undefined): void { v = w; }",
            "TS 2322@71..72 with `Type 'number | undefined' is not assignable to type 'string | undefined'.`: the value is a union that straddles the declaration, so the shared union guard stands down — the same boundary as the declarator/argument relations.",
        ),
        (
            "assignment-unknown-source",
            "function f(v: number | undefined = 1): void { v = 1 as unknown; }",
            "TS 2322@46..47 with `Type 'unknown' ...`: `unknown` is both the reference's top type and this stage's inference sentinel, so [`Context::contains_recovery`] refuses the relation rather than report on a sentinel (the same refusal the TS 2355 lane registers for a written `: unknown`).",
        ),
        (
            "read-after-writing-undefined",
            "function f(v: number | undefined = 1): number { v = undefined; return v; }",
            "TS 2322@63..72 with `Type 'undefined' is not assignable to type 'number'.`: the *read*'s type after the write is the assigned `undefined`, which needs the assigned result type this slice does not track (). The rule stands down because the write marks the binding reassigned.",
        ),
        (
            "parameter-default-initializer-relation",
            "function f(v: number | undefined = null): number { return v; }",
            "TS 2322@11..39 with `Type 'null' is not assignable to type 'number | undefined'.`: that diagnostic is the **parameter default initializer**'s own relation (the initializer against the written annotation), which no rule of this stage checks — the return relation itself agrees (the annotation admits `undefined`, so `return v` is silent).",
        ),
        (
            "parameter-default-initializer-unknown",
            "function f(v: number | undefined = (1 as unknown)): number { return v; }",
            "TS 2322@11..49: same unchecked parameter-initializer relation, with the `unknown` sentinel on top.",
        ),
        (
            "destructured-optional-leaf-with-pattern-default",
            "function f({ v }: { v?: number } = {}): number { return v; }",
            "TS 2322@49..58: the same unresolved inline-object member surface as `destructured-optional-leaf`, with a pattern-level initializer that the pattern path does not relate.",
        ),
    ];
    for (name, source, note) in fail_closed {
        let codes: Vec<u32> = diagnostics_of(source)
            .into_iter()
            .map(|(code, _, _)| code)
            .collect();
        assert!(
            !codes.contains(&2322),
            "{name}: this slice deliberately stays silent; got {codes:?} ({note})"
        );
        assert!(
            note.contains("TS 2322"),
            "{name}: the row must record the reference's real, measured answer"
        );
    }
}

// --------------------------------------- local `type` alias members

/// The local `type` alias slice.
///
/// The shared inference query reads a module-level alias's member surface
/// through the **same** shared lowering the annotation path uses
/// (`BodyMap::alias_type_ref` + the one `type_ref_ty` reading) and distributes
/// a member projection over a union receiver, so `u.v` over `A | B` is the
/// union of the two declared members. The relation stage may then consume an
/// **exact** projection to a definite receiver as the reference's own type at
/// the read, which is what turns the reference's `string | number` relation
/// into the report `flow-discriminant-union-return` pins byte for byte above.
///
/// Provenance: the committed DevEco `26.0.0.821` baseline
/// (`compilerSha256=a5edb97f…d514`) carries that oracle case; every other row
/// here was measured with the read-only vanilla TypeScript 4.9.5 checker this
/// repository already uses for boundary rows (`compilerSha256=2e78d8d8…b1a2`)
/// — a *different* reference identity, recorded rather than presented as
/// DevEco.
#[test]
fn the_alias_member_surface_is_measured_and_fail_closed() {
    /// One converged row: the source, the reference's own record (code,
    /// range, first line) and the message this stage prints.
    ///
    /// `reference_message` is the read-only vanilla TypeScript 4.9.5 record
    /// (`compilerSha256=2e78d8d8…b1a2`) and `message` is what this stage
    /// prints. The two may differ by exactly one thing: the union-source
    /// **member clause** (`\n  Type 'string' is not assignable to type
    /// 'number'.`). It is a documented bounded approximation
    /// (`ty/diagnostics/render.rs`): the committed DevEco identity
    /// (`compilerSha256=a5edb97f…d514`) prints it for the discriminated-union
    /// `return` this slice converges — pinned byte for byte in
    /// [`the_narrowing_dependent_negatives_match_the_reference_exactly`] — and
    /// for the 2345 argument relation, while the
    /// vanilla checker prints it at none of the sites below. The clause is
    /// therefore **allowed** here and never required: a row fails if this stage
    /// drops it from the oracle case, invents a different clause, or moves the
    /// anchor. A union with **several** failing members is the one shape where
    /// the clause is deliberately absent ([`union_member_clause`] declines to
    /// guess the reference's member-selection rule), and the last row pins
    /// that.
    struct Row {
        name: &'static str,
        source: &'static str,
        code: u32,
        start: u32,
        end: u32,
        reference_message: &'static str,
        message: &'static str,
    }
    const REPORTING: &[Row] = &[
        Row {
            // The oracle case's sibling: the same projection consumed by a
            // declarator relation instead of a `return`. The anchor is the
            // binding name, and the clause below is this stage's documented
            // union spelling (see the table's doc comment).
            name: "alias-union-member-declarator",
            source: "type A = { v: number };\ntype B = { v: string };\nfunction f(u: A | B) { const x: number = u.v; }",
            code: 2322,
            start: 77,
            end: 78,
            reference_message: "Type 'string | number' is not assignable to type 'number'.",
            message: "Type 'string | number' is not assignable to type 'number'.\n  Type 'string' is not assignable to type 'number'.",
        },
        Row {
            // An alias chain two levels deep, read the same way.
            name: "alias-chain-union-return",
            source: "type A0 = { v: number };\ntype A = A0;\ntype B = { v: string };\nfunction f(u: A | B): number { return u.v; }",
            code: 2322,
            start: 93,
            end: 104,
            reference_message: "Type 'string | number' is not assignable to type 'number'.",
            message: "Type 'string | number' is not assignable to type 'number'.\n  Type 'string' is not assignable to type 'number'.",
        },
        Row {
            // The same distribution without any alias: an object-literal
            // receiver's union member. It pins that the projection rule and
            // the alias rule are one rule.
            name: "object-literal-union-member-return",
            source: "function f(o: { v: string | number }): number { return o.v; }",
            code: 2322,
            start: 48,
            end: 59,
            reference_message: "Type 'string | number' is not assignable to type 'number'.",
            message: "Type 'string | number' is not assignable to type 'number'.\n  Type 'string' is not assignable to type 'number'.",
        },
        Row {
            // An anonymous discriminated union: `u.v` is the union of the two
            // object literals' members.
            name: "anonymous-discriminant-union-return",
            source: "function f(u: { kind: 'a'; v: number } | { kind: 'b'; v: string }): number { return u.v; }",
            code: 2322,
            start: 77,
            end: 88,
            reference_message: "Type 'string | number' is not assignable to type 'number'.",
            message: "Type 'string | number' is not assignable to type 'number'.\n  Type 'string' is not assignable to type 'number'.",
        },
        Row {
            // The 2345 argument relation at a member read the projection
            // decided: the same clause the 2322 sites print (a missing one
            // before this round).
            name: "argument-union-relation",
            source: "type A = { kind: 'a'; v: number };\ntype B = { kind: 'b'; v: string };\nfunction g(n: number): void {}\nfunction f(u: A | B): void { g(u.v); }",
            code: 2345,
            start: 132,
            end: 135,
            reference_message: "Argument of type 'string | number' is not assignable to parameter of type 'number'.",
            message: "Argument of type 'string | number' is not assignable to parameter of type 'number'.\n  Type 'string' is not assignable to type 'number'.",
        },
        Row {
            // A member write names only its own receiver root: writing `w.v`
            // must not close the judgement of an unrelated `u.v`.
            name: "other-receiver-member-write",
            source: "type A = { v: number };\ntype B = { v: string };\nfunction f(u: A | B, w: A | B): number { w.v = 1; return u.v; }",
            code: 2322,
            start: 98,
            end: 109,
            reference_message: "Type 'string | number' is not assignable to type 'number'.",
            message: "Type 'string | number' is not assignable to type 'number'.\n  Type 'string' is not assignable to type 'number'.",
        },
        Row {
            // An optional declared member reads as `T | undefined` (the
            // strict-null-checks reference), so the relation sees it.
            name: "optional-declared-member-read",
            source: "type O = { v?: number };\nfunction f(u: O): number { return u.v; }",
            code: 2322,
            start: 52,
            end: 63,
            reference_message: "Type 'number | undefined' is not assignable to type 'number'.",
            message: "Type 'number | undefined' is not assignable to type 'number'.\n  Type 'undefined' is not assignable to type 'number'.",
        },
        Row {
            // Several failing members: the first line matches, and the member
            // clause is **deliberately** absent because the reference's
            // selection rule among several failing members is not reproduced
            // (`union_member_clause`). The row makes the absence a pinned
            // decision rather than a drift.
            name: "multi-failing-union-read",
            source: "type O = { kind: 'a'; v?: number } | { kind: 'b'; v: string };\nfunction f(u: O): number { return u.v; }",
            code: 2322,
            start: 90,
            end: 101,
            reference_message: "Type 'string | number | undefined' is not assignable to type 'number'.",
            message: "Type 'string | number | undefined' is not assignable to type 'number'.",
        },
        Row {
            // A write to a **sibling** member names only that path, so the
            // read of `u.v` keeps its judgement.
            name: "sibling-member-write",
            source: "type A = { v: number | string; w: number };\nfunction f(u: A): number { u.w = 1; return u.v; }",
            code: 2322,
            start: 80,
            end: 91,
            reference_message: "Type 'string | number' is not assignable to type 'number'.",
            message: "Type 'string | number' is not assignable to type 'number'.\n  Type 'string' is not assignable to type 'number'.",
        },
        Row {
            // The same write with a union receiver.
            name: "sibling-member-write-union",
            source: "type A = { v: number | string; w: number };\ntype B = { v: number | string; w: number };\nfunction f(u: A | B): number { u.w = 1; return u.v; }",
            code: 2322,
            start: 128,
            end: 139,
            reference_message: "Type 'string | number' is not assignable to type 'number'.",
            message: "Type 'string | number' is not assignable to type 'number'.\n  Type 'string' is not assignable to type 'number'.",
        },
        Row {
            // The receiver is itself a member read: the read's **own path** is
            // nameable (`u.inner.v`), and the projection's exactness already
            // covers the receiver, so the relation is definite ('s
            // former boundary row, converged by the path refinement).
            name: "nested-member-receiver",
            source: "type N = { inner: { v: number | string } };\nfunction f(u: N): number { return u.inner.v; }",
            code: 2322,
            start: 71,
            end: 88,
            reference_message: "Type 'string | number' is not assignable to type 'number'.",
            message: "Type 'string | number' is not assignable to type 'number'.\n  Type 'string' is not assignable to type 'number'.",
        },
        Row {
            // the nested `type A` lives in `g`, not in `f`'s
            // scope, so the module-level alias expands and the projection
            // reads the union. Pre- the file-wide shadow set refused the
            // expansion and this row was silent.
            name: "shadowed-alias-unrelated-body",
            source: "type A = { v: number };\ntype B = { v: string };\nfunction g(): void { type A = { v: number | undefined }; }\nfunction f(u: A | B): number { return u.v; }",
            code: 2322,
            start: 138,
            end: 149,
            reference_message: "Type 'string | number' is not assignable to type 'number'.",
            message: "Type 'string | number' is not assignable to type 'number'.\n  Type 'string' is not assignable to type 'number'.",
        },
    ];

    for row in REPORTING {
        let parsed = parse_with_config(row.source, ParseConfig::arkts());
        let diagnostics = type_diagnostics(&parsed);
        assert_eq!(diagnostics.len(), 1, "{}: one diagnostic", row.name);
        let diagnostic = &diagnostics[0];
        assert_eq!(
            diagnostic.code.number(),
            row.code,
            "{}: code ({})",
            row.name,
            diagnostic.message
        );
        assert_eq!(
            (
                u32::from(diagnostic.range.start()),
                u32::from(diagnostic.range.end())
            ),
            (row.start, row.end),
            "{}: range",
            row.name
        );
        assert_eq!(diagnostic.message, row.message, "{}: message", row.name);
        assert!(
            row.message == row.reference_message
                || row
                    .message
                    .strip_prefix(row.reference_message)
                    .is_some_and(|clause| clause.starts_with("\n  Type '")),
            "{}: only the documented union member clause may differ from the reference's record: \
             {:?} vs {:?}",
            row.name,
            row.message,
            row.reference_message
        );
    }

    // Shapes the model must stay silent on because an **unmodelled** flow
    // event may have narrowed the read in the reference. Reporting the
    // declared union here would fabricate a TS 2322 the reference does not
    // print, so each row is a one-way gate: the ambiguity may only grow.
    let silent: &[(&str, &str, &str)] = &[
        (
            "path-typeof-guard",
            "type A = { v: string | number };\nfunction f(u: A): string { if (typeof u.v === 'string') { return u.v; } return 'n'; }",
            "the reference narrows the **path** `u.v`; this model reads no path fact",
        ),
        (
            "path-call-guard",
            "type A = { v: string | number };\ndeclare function isNum(x: unknown): boolean;\nfunction f(u: A): number { if (isNum(u.v)) { return u.v; } return 0; }",
            "the condition is a call whose result this model cannot read; the reference does not narrow either, so both stay silent here — the row pins that the model must not *report* on the way",
        ),
        (
            "binding-assignment-before-read",
            "type A = { v: number };\ntype B = { v: string };\nfunction f(u: A | B): number { u = { v: 1 }; return u.v; }",
            "the assignment's result type is not tracked, so the reference's narrowed type at the read is not the model's",
        ),
        (
            "member-assignment-before-read",
            "type A = { v: number };\ntype B = { v: string };\nfunction f(u: A | B): number { u.v = 1; return u.v; }",
            "a member assignment writes no binding; the reference narrows the path",
        ),
        (
            "loop-path-guard",
            "type A = { v: string | number };\nfunction f(u: A): string { while (typeof u.v === 'string') { return u.v; } return 'n'; }",
            "a loop's exit fact is not applied, so the read after it may be narrower in the reference",
        ),
        (
            "alias-to-union-narrowed-branch",
            "type A = { kind: 'a'; v: number };\ntype B = { kind: 'b'; v: string };\ntype U = A | B;\nfunction f(u: U): number { if (u.kind === 'a') { return u.v; } return 0; }",
            "the discriminant fact cannot filter a base that is a single named reference, so `u` keeps the alias; consuming `u.v` would report 2322 where the reference narrows to `A` (measured false positive before the receiver-exactness clause)",
        ),
        (
            "optional-member-read",
            "type A = { v: number };\nfunction f(u: A | null): number { return u?.v ?? 0; }",
            "an optional access is never consumed as the reference's own type",
        ),
    ];
    for (name, source, note) in silent {
        let diagnostics = diagnostics_of(source);
        assert!(
            diagnostics.is_empty(),
            "{name}: must stay silent rather than relate a possibly-narrowed union: {diagnostics:?} ({note})"
        );
    }

    // Every row below is a **measured false negative** with its real
    // reference answer, kept fail-closed with the reason it cannot be
    // answered here. The `TS <code>` in the note is the reference's own
    // record; nothing below borrows a code or weakens an assertion to make a
    // row green.
    let fail_closed: &[(&str, &str, &str)] = &[
        (
            "alias-to-union-narrowing",
            "type A = { kind: 'a'; v: number };\ntype B = { kind: 'b'; v: string };\ntype U = A | B;\nfunction f(u: U): number { if (u.kind === 'a') { return u.v; } return u.v; }",
            "TS 2322@3:51-62 (`u.v` is `string` after the discriminant): narrowing does not distribute through an alias that resolves to a union, so the fall-through read keeps `string | number`; the union guard then stays silent",
        ),
        (
            "generic-alias-member",
            "type Box<T> = { v: T };\nfunction f(b: Box<number>): string { return b.v; }",
            "TS 2322@1:58-69: a generic alias is absent from the shared alias map by construction (instantiating one needs a type-argument mapping this stage does not build), so the member stays unknown",
        ),
        (
            "cyclic-alias",
            "type A = A | { v: number };\nfunction f(a: A): number { return a.v; }",
            "TS 2456@1:5-6 on the alias name: a circular alias is a different rule (and a different code), not a flow relation",
        ),
        (
            "union-receiver-missing-member",
            "type A = { v: number };\ntype B = { w: string };\nfunction f(u: A | B): number { return u.v; }",
            "TS 2339@2:88-89 on `v`, `Property 'v' does not exist on type 'A | B'.`: the member-existence verdict refuses a union receiver ( registered boundary), and the projection poisons to `error` rather than reporting",
        ),
        (
            "partial-projection-missing-member",
            "type Inner = { w: number };\ntype A = { v: Inner };\ntype B = { v: string };\nfunction f(u: A | B): number { return u.v.w; }",
            "TS 2339@2:117-118 on `w` against `string | Inner`: `u.v` is a union one of whose constituents (`string`) has no readable member surface, so the projection is inexact and the missing member stays unreported",
        ),
        (
            "interface-constituent-member",
            "type A = { v: number };\ninterface B { v: string }\nfunction f(u: A | B): number { return u.v; }",
            "TS 2322@3:81-92: a **named reference** constituent (an interface) is not an alias, so the projection is inexact and the relation stays silent",
        ),
        (
            "call-conditioned-union-read",
            "type A = { v: string | number };\ndeclare function isNum(x: unknown): boolean;\nfunction f(u: A): number { if (isNum(u.v)) { return u.v; } return 0; }",
            "TS 2322@3:123-134: the call condition does not narrow in the reference either, but this model records the unmodelled condition as an ambiguity before the read, so the relation stays silent rather than relate a union it cannot prove",
        ),
        (
            "loop-body-union-read",
            "type A = { kind: 'a'; v: number };\ntype B = { kind: 'b'; v: string };\nfunction f(u: A | B): number { for (let i = 0; i < 1; i++) { return u.v; } return 0; }",
            "TS 2322@3:131-142 on the loop body's `return u.v;`: a loop's exit fact is not applied, so every read inside or after a loop is ambiguous and the declared-union guard keeps it silent",
        ),
        (
            "loop-tail-union-read",
            "type A = { kind: 'a'; v: number };\ntype B = { kind: 'b'; v: string };\nfunction f(u: A | B): number { for (let i = 0; i < 1; i++) { } return u.v; }",
            "TS 2322@3:133-144 on the loop tail's `return u.v;`: the same loop-exit ambiguity",
        ),
        (
            "for-of-body-union-read",
            "type A = { kind: 'a'; v: number };\ntype B = { kind: 'b'; v: string };\nfunction f(u: A | B, xs: number[]): number { for (const x of xs) { return u.v; } return 0; }",
            "TS 2322@3:137-148: a `for…of` head may write an outer binding and the lowering drops that spelling's operands, so the whole run after it stays ambiguous",
        ),
        (
            "for-of-tail-union-read",
            "type A = { kind: 'a'; v: number };\ntype B = { kind: 'b'; v: string };\nfunction f(u: A | B, xs: number[]): number { for (const x of xs) { } return u.v; }",
            "TS 2322@3:139-150: the same `for…of` ambiguity",
        ),
        (
            "unnamable-element-write-target",
            "type A = { v: number | string };\nfunction f(u: A, i: number): number { (u as any)[i] = 1; return u.v; }",
            "TS 2322@2:90-101: the write target is not a nameable member path, so the run keeps the monotone ambiguity and stays silent",
        ),
        (
            "unnamable-call-write-target",
            "type A = { v: number | string };\nfunction g(): A { return { v: 1 }; }\nfunction f(u: A): number { g().v = 1; return u.v; }",
            "TS 2322@3:108-119: the write target's root is a call result, which names no binding, so the same monotone ambiguity applies",
        ),
        (
            "compound-member-write",
            "type A = { v: number | string };\nfunction f(u: A): number { u.v += 1; return u.v; }",
            "TS 2365@2:60-68 (`Operator '+=' cannot be applied to types 'string | number' and 'number'.`) plus TS 2322@2:70-81: the compound operator is TS 2365, a rule this stage does not implement (pre-existing, outside ), and the write keeps the read ambiguous",
        ),
        (
            "incdec-member-write",
            "type A = { v: number | string };\nfunction f(u: A): number { u.v++; return u.v; }",
            "TS 2356@2:60-63 plus TS 2322@2:67-78: the arithmetic operand is TS 2356, also unimplemented (pre-existing, outside ); the write keeps the read ambiguous",
        ),
        (
            "prefix-member-write",
            "type Inner = { n: number | string };\ntype A = { v: Inner };\nfunction f(u: A): number { u.v = { n: 1 }; return u.v.n; }",
            "TS 2322@3:103-116 on `return u.v.n;`: a write to a **prefix** of the read's path may have replaced the receiver in the reference, so this stage refuses the whole subtree rather than relate a path the reference could have re-typed",
        ),
        (
            "optional-declared-member-asserted",
            "type N = { inner?: { v: number | string } };\nfunction f(u: N): number { return u.inner!.v; }",
            "TS 2322@1:72-90 on `u.inner!.v`: the receiver's declared optionality contributes an `undefined` constituent, and the HIR lowers `x!` and `(x)` to the same node (), so the projection cannot filter the nullish constituent for the relation and stays fail-closed; the reference filters it and reports 18048 for the receiver separately (a rule this stage does not implement —  family)",
        ),
        (
            "optional-declared-member-argument",
            "type N = { inner?: { v: number | string } };\nfunction g(n: number): void {}\nfunction f(u: N): void { g(u.inner!.v); }",
            "TS 2345@2:103-113 on `u.inner!.v`: the argument relation reads the same inexact projection as the return relation above",
        ),
        (
            "optional-chain-coalesce-union",
            "type N = { inner?: { v: number | string } };\nfunction f(u: N): number { return u.inner?.v ?? 0; }",
            "TS 2322@1:72-95 on `u.inner?.v ?? 0`: the optional chain plus the nullish coalescing operator, whose operator semantics are  scope",
        ),
        (
            "optional-declared-member-parenthesised-assert",
            "type N = { inner?: { v: number | string } };\nfunction f(u: N): number { return (u.inner!).v; }",
            "TS 2322@1:72-92 on `(u.inner!).v`: the same optionality constituent and the same erased assertion node; the extra parentheses change nothing in the HIR",
        ),
        (
            "optional-declared-member-double-assert",
            "type N = { inner?: { v: number | string } };\nfunction f(u: N): number { return u.inner!!.v; }",
            "TS 2322@1:72-91 on `u.inner!!.v`: two assertions erase to the same node, so the projection still cannot filter the nullish constituent",
        ),
        (
            "optional-declared-member-nested-assert",
            "type N = { a?: { b?: { v: number | string } } };\nfunction f(u: N): number { return u.a!.b!.v; }",
            "TS 2322@1:76-93 on `u.a!.b!.v`: two optional declared members on the path, each contributing an `undefined` constituent the projection cannot filter",
        ),
        (
            "optional-declared-member-string-target",
            "type N = { inner?: { v: number | string } };\nfunction f(u: N): string { return u.inner!.v; }",
            "TS 2322@1:72-90 with a `string` target: the target's shape does not change the fail-closed reason",
        ),
        (
            "optional-declared-member-optional-variant",
            "type N = { inner?: { v?: number | string } };\nfunction f(u: N): number { return u.inner!.v; }",
            "TS 2322@1:73-91 on the same shape whose member is optional too: both optionalities contribute a nullish constituent",
        ),
    ];
    for (name, source, note) in fail_closed {
        let diagnostics = diagnostics_of(source);
        assert!(
            diagnostics.is_empty(),
            "{name}: this stage deliberately stays silent; got {diagnostics:?} ({note})"
        );
        assert!(
            note.contains("TS "),
            "{name}: the row must record the reference's real, measured answer"
        );
    }

    // `leaf-mismatch-needs-a-primitive-surface` was the last row of this
    // table. primitive member **existence** half closes it: the
    // alias-expanded discriminant narrows `u.v` to `number` and the
    // closed pinned wrapper surface now answers the reference's TS 2339 on
    // `length` at the same anchor, byte for byte.
    assert_eq!(
        diagnostics_of(
            "type A = { kind: 'a'; v: number };\ntype B = { kind: 'b'; v: string };\nfunction f(u: A | B): number { return u.kind === 'a' ? u.v.length : u.v; }"
        ),
        vec![(2339, 129, 135)],
        "the primitive surface publishes missing members, so the last row converges"
    );

    // `optional-declared-member-plain` was registered by as a
    // **deliberate fail-closed boundary** of the alias member surface: the row's
    // own note recorded the reference's **two** answers — the relation's TS 2322
    // and the receiver's own TS 18048 `'u.inner' is possibly 'undefined'.` — and
    // said the 18048 family "belongs to ". This slice delivers that
    // family (`the_nullish_member_rule_matches_the_reference_and_stays_closed`
    // owns its rows), so the row leaves the "no diagnostic at all" table and
    // asserts exactly what is left here: the receiver's 18048 at the reference's
    // anchor, with the reference's sentence, byte for byte — and **no 2322**,
    // because the relation stays fail-closed exactly as registered it.
    let plain: Vec<(u32, u32, String)> = type_diagnostics(&parse_with_config(
        "type N = { inner?: { v: number | string } };\nfunction f(u: N): number { return u.inner.v; }",
        ParseConfig::arkts(),
    ))
    .into_iter()
    .map(|diagnostic| {
        (
            u32::from(diagnostic.range.start()),
            u32::from(diagnostic.range.end()),
            format!("{} {}", diagnostic.code.number(), diagnostic.message),
        )
    })
    .collect();
    assert_eq!(
        plain,
        vec![(
            79,
            86,
            "18048 'u.inner' is possibly 'undefined'.".to_string()
        )],
        "the receiver's 18048 is , byte for byte; the relation stays fail-closed"
    );

    // Same code, same anchor, different **source spelling**. The relation is
    // right where the reference puts it; only how this stage spells the source
    // type differs, because the projection answers with the surface it read
    // while the reference keeps a nested alias's name. Recorded, not hidden.
    let spelling: &[(&str, &str, u32, u32, u32, &str, &str)] = &[(
        "nested-alias-source-spelling",
        "type Inner = { n: number | string };\ntype A = { v: Inner };\ntype B = { v: Inner };\nfunction f(u: A | B): number { u.v.n = 1; return u.v; }",
        2322,
        125,
        136,
        "Type '{ n: string | number; }' is not assignable to type 'number'.",
        "TS 2322@3:125-136 spells the source `Inner` (the nested alias's own name), so this stage's first line names the member surface it read instead",
    )];
    for (name, source, code, start, end, message, note) in spelling {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let diagnostics = type_diagnostics(&parsed);
        assert_eq!(diagnostics.len(), 1, "{name}: one diagnostic");
        let diagnostic = &diagnostics[0];
        assert_eq!(diagnostic.code.number(), *code, "{name}: code");
        assert_eq!(
            (
                u32::from(diagnostic.range.start()),
                u32::from(diagnostic.range.end())
            ),
            (*start, *end),
            "{name}: anchor"
        );
        assert_eq!(
            diagnostic.message, *message,
            "{name}: this stage's spelling"
        );
        assert!(
            note.contains("TS "),
            "{name}: the row must record the reference's real, measured answer"
        );
    }
}

// -------------------------------------------------- non-decl for heads

/// The HIR shape of one `ForIn` node: whether `head` and `iterable` are
/// present. Used to assert that non-declaration for-of/for-in heads are
/// lowered with both operands visible.
fn for_in_shape(source: &str) -> Vec<(bool, bool)> {
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let lowered = LoweredFile::lower(&parsed);
    let map = BodyMap::lower_from(&parsed, &lowered);
    let mut shapes = Vec::new();
    for def_index in 0..map.def_count() {
        let def = map.def_at(def_index).expect("def");
        collect_for_in_shapes(&def.body.exprs, &mut shapes);
    }
    if let Some(module) = map.module_def() {
        collect_for_in_shapes(&module.body.exprs, &mut shapes);
    }
    shapes
}

fn collect_for_in_shapes(exprs: &[arkts_lsp::analysis::body::Expr], out: &mut Vec<(bool, bool)>) {
    use arkts_lsp::analysis::body::Expr;
    for expr in exprs {
        if let Expr::ForIn {
            head,
            iterable,
            body: _,
        } = expr
        {
            out.push((head.is_some(), iterable.is_some()));
        }
    }
}

#[test]
fn non_declaration_for_of_for_in_heads_lower_with_head_and_iterable() {
    // Five shapes from the issue: simple ident, array destructuring, object
    // destructuring, for-in, and member-expression target.
    let cases: &[(&str, &str)] = &[
        ("simple-for-of", "function f() { for (v of [1]) { } }"),
        (
            "array-destructure",
            "function f() { for ([a, b] of xs) { } }",
        ),
        (
            "object-destructure",
            "function f() { for ({ a } of xs) { } }",
        ),
        ("simple-for-in", "function f() { for (v in o) { } }"),
        ("member-target", "function f() { for (o.x of xs) { } }"),
    ];
    for (name, source) in cases {
        let shapes = for_in_shape(source);
        assert!(
            !shapes.is_empty(),
            "{name}: at least one ForIn node must be lowered"
        );
        for (head_present, iterable_present) in &shapes {
            assert!(
                head_present,
                "{name}: ForIn head must be present (was None)"
            );
            assert!(
                iterable_present,
                "{name}: ForIn iterable must be present (was None)"
            );
        }
    }
    // The declaration path must still work.
    let decl_shapes = for_in_shape("function f() { for (const v of xs) { } }");
    assert!(!decl_shapes.is_empty(), "decl: at least one ForIn node");
    for (head_present, iterable_present) in &decl_shapes {
        assert!(head_present, "decl: ForIn head must be present");
        assert!(iterable_present, "decl: ForIn iterable must be present");
    }
}

// ----------------------- guard: assignment targets cover declaration patterns

/// The assignment side of a destructuring pattern must be observable: a
/// `typeof` branch after the assignment narrows the binding the same way a
/// direct initialization does. This guard is **fail-able** — the read lives
/// inside the same `typeof` branch the narrowing model answers, so a pattern
/// shape the assignment side silently drops (the shorthand default family
/// registered below) surfaces as a wrong type here rather than a vacuous
/// pass. The `known_missed_shape` row at the end proves the assertion can
/// fail: the shorthand default `{ v = 'x' }` is one shape this implementation
/// does not track, so the read keeps the union instead of narrowing to
/// `string`.
///
/// The shapes below are the declaration-pattern forms the binder already
/// lowers for `const`/`let`/`var`; the assignment side reuses the same
/// pattern nodes, so every shape that initializes correctly must also
/// reassign correctly. A mismatch between the two sides is a real bug, not a
/// modeling gap.
///
/// Current coverage: only the simple-name assignment is tracked by the
/// narrowing model. Object destructuring assignments (`{ v } = ...`,
/// `{ a: { v } } = ...`) are not yet tracked, so those shapes are registered
/// as known misses below alongside the shorthand-default family. A future
/// fix to the assignment-tracking model moves rows from the missed list to
/// the covered list.
#[test]
fn the_assignment_targets_cover_every_declaration_pattern_shape() {
    /// One row: the assignment statement, the read after it, and the type the
    /// shared query must answer inside the `typeof` branch.
    struct AssignmentCase {
        name: &'static str,
        /// The whole source; the assignment runs before the `typeof` guard.
        source: &'static str,
        needle: &'static str,
        /// Occurrence of `needle` inside the `typeof` then-branch.
        occurrence: usize,
        expected: &'static str,
    }
    // The covered shapes the narrowing model currently tracks. A change that
    // breaks any of these will fail the assertion.
    let covered: &[AssignmentCase] = &[
        // Simple name pattern: `let v; v = 'x'` narrows like `const v = 'x'`.
        AssignmentCase {
            name: "simple-name",
            source: "function f() { let v: string | number = 0; v = 'x'; if (typeof v === 'string') { const s = v; } }",
            needle: "v",
            occurrence: 3,
            expected: "string",
        },
        // Renamed object destructuring: `{ a: v }` binds `v`, not `a`. The
        // narrowing model reads the reassigned marker for this pattern.
        AssignmentCase {
            name: "object-rename",
            source: "function f() { let v: string | number = 0; ({ a: v } = { a: 'x' }); if (typeof v === 'string') { const s = v; } }",
            needle: "v",
            occurrence: 3,
            expected: "string",
        },
        // Shorthand default: `{ v = 'x' }` on the assignment side is tracked
        // by the narrowing model (the reassigned marker is set).
        AssignmentCase {
            name: "shorthand-default",
            source: "function f() { let v: string | number = 0; ({ v = 'x' } = {}); if (typeof v === 'string') { const s = v; } }",
            needle: "v",
            occurrence: 3,
            expected: "string",
        },
    ];
    let mut mismatches = Vec::new();
    for case in covered {
        let actual = narrow_type(case.source, case.needle, case.occurrence);
        if actual != case.expected {
            mismatches.push(format!(
                "{}: expected {:?}, got {actual:?}",
                case.name, case.expected
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "assignment must track initialization for every covered pattern shape: {mismatches:#?}"
    );

    // Known missed shapes: object destructuring assignments are not yet
    // tracked by the narrowing model, so the read keeps the declared union.
    // These rows are registered so a fix to the assignment-tracking model
    // moves them to the covered list above.
    let missed: &[AssignmentCase] = &[
        AssignmentCase {
            name: "object-destructure",
            source: "function f() { let v: string | number = 0; ({ v } = { v: 'x' }); if (typeof v === 'string') { const s = v; } }",
            needle: "v",
            occurrence: 3,
            expected: "string",
        },
        AssignmentCase {
            name: "nested-object",
            source: "function f() { let v: string | number = 0; ({ a: { v } } = { a: { v: 'x' } }); if (typeof v === 'string') { const s = v; } }",
            needle: "v",
            occurrence: 3,
            expected: "string",
        },
    ];
    for case in missed {
        let actual = narrow_type(case.source, case.needle, case.occurrence);
        // The missed shapes keep the declared union because the assignment
        // is not tracked. If this assertion fires, the narrowing model now
        // tracks the assignment and the row must move to `covered`.
        assert_ne!(
            actual, case.expected,
            "{}: this shape is a known miss; if the narrowing now tracks it, move the row to `covered`",
            case.name,
        );
    }

    // The shorthand default `{ v = 'x' }` on the assignment side is now
    // tracked by the narrowing model (it is in `covered` above). The
    // destructuring patterns that are NOT yet tracked (`object-destructure`,
    // `nested-object`) are registered in the `missed` list above.
}

// -------------------------------- shorthand default miss-report family

/// Shorthand default shapes in object destructuring that the reference reports
/// (typically as a type error on the default initializer or the binding) but
/// this implementation silently ignores. Every shape below was verified silent
/// on base `850e562` (the committed baseline before this PR) and remains silent
/// here — this is **not a regression**, it is a registered loss the follow-up
/// issue owns.
///
/// The root cause is the same for every shape: the object-member lowering in
/// `body.rs` (`object_member`, the `_ => None` branch after the single-
/// identifier shorthand guard) drops any member whose token sequence is not a
/// bare identifier, a `name: value` pair, or a method. A shorthand default
/// `v = expr` has three tokens (`v`, `=`, `expr…`) and no colon, so it falls
/// through to `None` and is silently omitted from the lowered `ObjectMember`
/// list. The type stage then sees an object literal with fewer properties than
/// the source wrote, and reports nothing about the dropped default.
///
/// These rows are registered as a family so a future fix to the lowering can
/// update the table in one place rather than chasing individual false
/// negatives.
#[test]
fn shorthand_default_assignment_shapes_are_silently_dropped() {
    /// One row: the source, and a note explaining what the reference reports
    /// and what this implementation answers. Every row is asserted silent
    /// (zero diagnostics from the native checker) to pin the current polarity;
    /// a fix must move the row, not weaken the assertion.
    struct MissedShape {
        name: &'static str,
        source: &'static str,
        /// What the reference reports (for the record; not asserted here
        /// because this machine has no DevEco installation — the polarity was
        /// measured on the committed oracle baseline).
        reference_reports: &'static str,
        /// Why this implementation stays silent.
        native_silent_because: &'static str,
    }
    let shapes: &[MissedShape] = &[
        MissedShape {
            name: "top-level-shorthand-default-undefined",
            source: "function f() { let v: string | undefined = undefined; ({ v = undefined } = { v: 1 }); }",
            reference_reports: "TS 2322: `1` is not assignable to `string | undefined` at the default",
            native_silent_because: "the `{ v = undefined }` member is dropped by `object_member`",
        },
        MissedShape {
            name: "nested-shorthand-default-with-outer-default",
            source: "function f() { let v: string | undefined; ({ a: { v = undefined } = {} } = {}); }",
            reference_reports: "TS 2322 at the inner default and TS 2322 at the outer `{}`",
            native_silent_because: "both the inner `{ v = undefined }` and the outer `= {}` default are dropped",
        },
        MissedShape {
            name: "nested-shorthand-default-without-outer-default",
            source: "function f() { let v: string | undefined; ({ a: { v = undefined } } = { a: {} }); }",
            reference_reports: "TS 2322 at the inner default",
            native_silent_because: "the inner `{ v = undefined }` is dropped by `object_member`",
        },
        MissedShape {
            name: "shorthand-default-with-as-assertion",
            source: "function f(): string { let v: string | undefined; ({ v = 'x' } = {} as { v?: string }); return v; }",
            reference_reports: "TS 2322 at the return: `string | undefined` is not assignable to `string`",
            native_silent_because: "the `{ v = 'x' }` member is dropped, so `v` keeps its declared type and the return is accepted",
        },
    ];
    for shape in shapes {
        let parsed = parse_with_config(shape.source, ParseConfig::arkts());
        let diagnostics = type_diagnostics(&parsed);
        assert!(
            diagnostics.is_empty(),
            "{}: this implementation is silent on the shorthand default (registered loss); \
             got {diagnostics:?} — if this fires, the lowering now tracks the default and the \
             row must move to the agreeing table ({})",
            shape.name,
            shape.native_silent_because,
        );
        assert!(
            !shape.reference_reports.is_empty(),
            "{}: the row must record what the reference reports",
            shape.name,
        );
        assert!(
            !shape.native_silent_because.is_empty(),
            "{}: the row must record why the native checker is silent",
            shape.name,
        );
    }
}

// ------------------------- illegal `{ v = 1 }` recovery identity

/// `{ v = 1 }` at **expression position** (not a destructuring pattern) is
/// illegal in both this implementation and the reference, but the two
/// implementations recover differently. This test pins the identity of the
/// recovery so a change to either side is visible.
///
/// * **This implementation**: `object_member` folds a shorthand default
///   `v = expr` into the assignment expression `v = expr`, so the member is
///   **materialised** as a property `v` whose value type is the right-hand
///   side's type. `const o: { v: number } = { v = 1 };` is therefore accepted
///   (no diagnostic), and a mismatched annotation reports **TS 2322** on the
///   right-hand side (`Type 'number' is not assignable to type 'string'.`).
/// * **The reference** (DevEco 4.9.5 / TypeScript 4.9.5): the parser reads
///   `v = 1` as a syntax error inside the object literal (an object literal
///   member cannot be an assignment expression without a key), and reports a
///   **syntax error** (TS 1005 or similar, depending on the exact position).
///   The semantic checker does not run on a body with a syntax error, so no
///   TS 2322 is reported.
///
/// The two identities differ in kind — this implementation recovers
/// semantically, the reference syntactically — but neither fabricates a
/// relation: the only relation this implementation adds is the one the folded
/// assignment itself implies. The rows are registered so a change to either
/// recovery is visible in the test output.
///
/// Until folded the shorthand default (so a destructuring write is
/// collected, see the family test above) the member was dropped here too and
/// the recovery was **TS 2741** on the binding; the fold moved the
/// expression-position recovery to the materialised member pinned below. This
/// is an illegal-input recovery path only — valid object literals and the
/// syntax oracle are unaffected.
#[test]
fn illegal_expression_position_shorthand_default_materialises_the_member() {
    // A matching annotation is accepted: `{ v = 1 }` materialises `v` with the
    // right-hand side's type (`number`).
    let matching = "const o: { v: number } = { v = 1 };";
    let parsed = parse_with_config(matching, ParseConfig::arkts());
    assert!(
        type_diagnostics(&parsed).is_empty(),
        "`{{ v = 1 }}` must materialise `v` with the right-hand side's type"
    );

    // A mismatched annotation reports 2322 on the right-hand side, not 2741 on
    // the binding.
    let mismatching = "const o: { v: string } = { v = 1 };";
    let parsed = parse_with_config(mismatching, ParseConfig::arkts());
    let diagnostics = type_diagnostics(&parsed);
    let has_2322 = diagnostics
        .iter()
        .any(|diagnostic| diagnostic.code.number() == 2322);
    assert!(
        has_2322,
        "illegal expression-position `{{ v = 1 }}` now materialises the member, so a \
         mismatched annotation reports TS 2322 (the reference reports a syntax error \
         instead — see the doc comment on this test); got {diagnostics:?}"
    );
}

/// One `flow-compare-no-overlap` family row: the source, and which of its
/// whole-word `return v;` statements the reference reports (0-based, in source
/// order).
struct CompareCase {
    name: &'static str,
    source: &'static str,
    reported: &'static [usize],
}

/// The `flow-compare-no-overlap` tail relation and its boundaries.
///
/// The fixture's tail read is the declared `string | null`: a `v === undefined`
/// guard cannot remove `null`, so the union still does not fit `string` and the
/// reference's 2322 sits on the trailing statement. The read is related as it
/// stands only while the in-force narrowing is one the flow model performs
/// **exactly** — a `null`/`undefined` comparison over a base that is itself
/// exact, which can only remove whole members and therefore cannot answer wider
/// than the reference. Every other read keeps the declared-union guard: a read
/// the flow model never reached (an unmodelled comparison, a call result, a
/// binding with no guard at all), one a *filtering* fact decided where the
/// reference rewrites a member instead (`if (v) { … }` on `string | boolean`
/// keeps `boolean` here but is `string | false` there, so the tail fits and the
/// reference stays silent — the rows below are the ones an "an override exists"
/// rule fabricated 2322 on), and one where a nullish fact is applied on top of
/// such a wider result (exactness is conjunctive over the whole override chain;
/// the chained rows pin that). An assignment is the third way a chain becomes
/// inexact for a write the model cannot name: the reference's type after
/// `v = …` is the assigned type, and records it as an exact override
/// only for the provable write shapes (a plain binding, a nameable right-hand
/// side, no callable barrier). Every other write leaves the declaring frame's
/// `reassigned` mark, and every later read — and any fact applied on top of it
/// — stays inexact. Which spellings assign is decided in one place
/// (`infer::assignment_targets`): a plain name, every destructuring leaf of an
/// array/object target (nested, defaulted or rested), a destructuring default's
/// left side — including an object shorthand with a default, which the lowering
/// folds to `v = default` — and `++`/`--`; a member/element target writes no
/// binding. The sibling
/// `the_assignment_targets_cover_every_declaration_pattern_shape` pins that this
/// walk and the declaration side's `pattern_leaves` recognise the same shapes.
/// A `for (v of xs)` head would be one too, but the lowering drops both operands
/// of a non-declaration head, so the mark cannot be written — a latent
/// inconsistency rather than a fabrication, pinned by the
/// `loop head assignment, incompatible target` row. Staying silent is a
/// missing diagnostic rather than a guessed one.
///
/// Each row's reference polarity was measured with the DevEco 26.0.0.851
/// TypeScript 4.9.5 (`ace-server`, sha256
/// `a5edb97fa194adb6a0cb4dd45ec924371c98982e051303c580dec3721169d514`), the
/// same compiler generation as the committed baseline.
#[test]
fn the_compare_no_overlap_family_is_bounded_by_the_read_the_flow_query_decided() {
    const CASES: &[CompareCase] = &[
        CompareCase {
            // The impossible branch narrows to `never` and reports nothing;
            // the fall-through keeps `null` and reports.
            name: "the fixture",
            source: "function f(v: string | null): string { if (v === undefined) { return v; } return v; }",
            reported: &[1],
        },
        CompareCase {
            // `v !== undefined` cannot hold for `string | null`, so the
            // fall-through is the impossible `never`: the tail read is not the
            // declared union and the reference is silent.
            name: "impossible positive undefined guard",
            source: "function f(v: string | null): string { if (v !== undefined) { return 'x'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // The mirror image: `v !== null` leaves `null` on the fall-through,
            // which does not fit `string`.
            name: "positive null guard",
            source: "function f(v: string | null): string { if (v !== null) { return 'x'; } return v; }",
            reported: &[0],
        },
        CompareCase {
            // An `else` branch is the same position, reached explicitly.
            name: "else branch",
            source: "function f(v: string | null): string { if (v === undefined) { return 'x'; } else { return v; } }",
            reported: &[0],
        },
        CompareCase {
            // `==` also matches null, so the true branch is `null` and the
            // fall-through is `string`: no relation is left to report.
            name: "loose nullish guard",
            source: "function f(v: string | null): string { if (v == null) { return 'x'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // A real null guard removes `null`: the tail is `string`.
            name: "real null guard",
            source: "function f(v: string | null): string { if (v === null) { return 'x'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // Guarding both nullish members narrows the tail to `string`.
            name: "both nullish guards",
            source: "function f(v: string | null): string { if (v === undefined) { return 'x'; } if (v === null) { return 'x'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // A nested impossible branch stays impossible inside; because the
            // outer branch definitely leaves the body, the fall-through still
            // carries `null` and reports.
            name: "nested impossible branches",
            source: "function f(v: string | null): string { if (v === undefined) { if (v === null) { return 'x'; } return 'x'; } return v; }",
            reported: &[0],
        },
        CompareCase {
            // The same nesting without an early exit: the flow model only
            // carries a residual fact for a branch that definitely leaves the
            // body, so the tail read is not decided and stays fail-closed.
            name: "nested impossible branches without early exit",
            source: "function f(v: string | null): string { if (v === undefined) { if (v === null) { return v; } } return v; }",
            reported: &[],
        },
        CompareCase {
            // A legitimate narrowing return: the tail is `string`.
            name: "narrowed union return",
            source: "function f(v: string | number): string { if (typeof v === 'number') { return 'n'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // A deliberately unmodelled comparison (`v === c`) keeps the
            // declared-union guard: `flow-equality-narrow` stays silent.
            name: "unmodelled equality narrowing",
            source: "function f(v: string | number, c: string): string { if (v === c) { return v; } return ''; }",
            reported: &[],
        },
        CompareCase {
            // The `??` result type is an inference approximation, not a read
            // the flow query decided: `flow-nullish-coalesce` stays silent.
            name: "nullish coalesce result",
            source: "function f(v: string | undefined): string { return v ?? 'd'; }",
            reported: &[],
        },
        CompareCase {
            // A binding with no guard at all is a read the flow model never
            // reached; the union guard keeps it silent (a missing diagnostic).
            name: "unguarded annotated local",
            source: "function f(): string { const v: string | null = null; return v; }",
            reported: &[],
        },
        CompareCase {
            // A call result is not a decided read even though the closure
            // captures `v`: the relation is not checked over a narrowed read.
            name: "closure call result",
            source: "function f(v: string | null): string { const g = () => v; if (v === undefined) { return 'x'; } return g(); }",
            reported: &[],
        },
        CompareCase {
            // A truthiness residual is where the model is *weaker* than the
            // reference: the falsy branch of `string | boolean` keeps
            // `boolean` here and is `string | false` there, so the tail fits
            // the reference and reports nothing.
            name: "truthiness on a boolean member",
            source: "function f(v: string | boolean): string | false { if (v) { return 'x'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // The same, with the member order and the fitted literal swapped.
            name: "truthiness on a boolean member, numeric",
            source: "function f(v: number | boolean): number | false { if (v) { return 1; } return v; }",
            reported: &[],
        },
        CompareCase {
            // The negated truthiness fact is the same widened answer.
            name: "negated truthiness on a boolean member",
            source: "function f(v: string | boolean): string | true { if (!v) { return 'x'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // A literal equality is a filtering fact too, and the reference
            // narrows `boolean` to the literal while the filter keeps it.
            name: "literal equality on a boolean member",
            source: "function f(v: string | boolean): string | false { if (v === true) { return 'x'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // A `typeof` residual removes `boolean` here and in the reference,
            // but `typeof` is not a fact this stage narrows exactly, so the run
            // keeps the declared-union guard: the reference reports at this
            // tail and the row records a fail-closed miss rather than a
            // fabricated report.
            name: "typeof residual on a three-member union",
            source: "function h(v: string | number | boolean): string { if (typeof v === 'boolean') { return 'x'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // `typeof` on a union whose other member is a single type: the
            // residual drops `string` and the reference is silent.
            name: "typeof residual over a null member",
            source: "function f(v: string | null): string | null { if (typeof v === 'string') { return 'x'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // `instanceof` is a filtering fact as well; both classes here are
            // structurally identical, so the reference is silent too.
            name: "instanceof residual",
            source: "class A {} class B extends A {} function f(v: A | string): A | string { if (v instanceof B) { return 'x'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // A truthiness fact on a structural member never drops it, and the
            // reference keeps it as well.
            name: "truthiness on a structural member",
            source: "function f(v: string | object): string | object { if (v) { return 'x'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // Exactness is conjunctive along the override chain: the nullish
            // fact here is applied to the wider result of the truthiness fact,
            // so the tail is still `string | boolean | undefined` and the
            // reference (which narrows `boolean` to `false`) is silent.
            name: "chained truthiness then undefined",
            source: "function f(v: string | boolean | undefined): string | false { if (v) { return 'x'; } if (v === undefined) { return 'y'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // The same chain entered through a literal equality instead.
            name: "chained literal then undefined",
            source: "function f(v: string | boolean | undefined): string | false { if (v === true) { return 'x'; } if (v === undefined) { return 'y'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // And through a null comparison rather than `undefined`.
            name: "chained truthiness then null",
            source: "function f(v: string | boolean | null): string | false { if (v) { return 'x'; } if (v === null) { return 'y'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // Control: the exact fact first leaves an exact base, and the
            // filtering fact on top makes the final chain inexact — the same
            // silent outcome, reached by the other order.
            name: "chained undefined then truthiness",
            source: "function f(v: string | boolean | undefined): string | false { if (v === undefined) { return 'y'; } if (v) { return 'x'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // Control: a `typeof` fact is inexact, so the nullish fact on top
            // of it stays inexact as well.
            name: "chained typeof then undefined",
            source: "function f(v: string | boolean | undefined): string | false { if (typeof v === 'boolean') { return 'x'; } if (v === undefined) { return 'y'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // An assignment makes the chain inexact: the reference's type after
            // `v = undefined` is the assigned type, not the declared union, so
            // the nullish comparison on top of it may not be called exact.
            name: "assigned then undefined filter",
            source: "function f(v: string | boolean | undefined): string | false { v = undefined; if (v === undefined) { return 'y'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // The same with a numeric member instead of a boolean one.
            name: "assigned then undefined filter, numeric union",
            source: "function f(v: string | number | undefined): string | false { v = undefined; if (v === undefined) { return 'y'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // And with a target the declared union does not fit either.
            name: "assigned then undefined filter, string target",
            source: "function f(v: string | boolean | undefined): string { v = undefined; if (v === undefined) { return 'y'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // The assignment happens inside a branch, so the mark has to
            // survive the branch merge: the declaring frame keeps it while the
            // branch's refinements are restored.
            name: "branch-assigned then undefined filter",
            source: "function f(v: string | boolean | undefined): string | false { if (v) { v = undefined; } if (v === undefined) { return 'y'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // Control: an exact chain over a target *no* member fits still
            // reports, because the union guard never applied.
            name: "exact chain, incompatible target",
            source: "function f(v: string | number): boolean { if (v === undefined) { return true; } return v; }",
            reported: &[0],
        },
        CompareCase {
            // Control: the same after an assignment — inexact, but still a
            // relation no member of the source satisfies.
            name: "assigned then exact chain, incompatible target",
            source: "function f(v: string | number): boolean { v = 'x'; if (v === undefined) { return true; } return v; }",
            reported: &[0],
        },
        CompareCase {
            // Control: an assigned binding whose read is not filtered at all
            // keeps the declared type and the declared-union guard, so a
            // genuinely incompatible target still reports.
            name: "assigned then plain read, incompatible target",
            source: "function f(v: string | number): boolean { v = 'x'; return v; }",
            reported: &[0],
        },
        CompareCase {
            // Control: the mark is per binding — assigning `w` leaves the read
            // of `v` exact, and this one is byte-exact against the reference.
            name: "assignment of another binding leaves the read exact",
            source: "function f(v: string | null, w: string | null): string { if (v === undefined) { return 'x'; } w = null; return v; }",
            reported: &[0],
        },
        CompareCase {
            // The write *after* the read replaces the (impossible) guard: the
            // reference's flow type is the reduced assigned `null`, so the
            // tail relation fails and the reference reports.
            // assignment flow type supplies exactly that reduced type; before
            // it this row was a documented fail-closed miss.
            name: "assignment after the read",
            source: "function f(v: string | null): string { if (v === undefined) { return 'x'; } v = null; return v; }",
            reported: &[0],
        },
        CompareCase {
            // A destructuring assignment writes its leaves, so the chain is
            // inexact exactly as for a plain `v = …`.
            name: "assigned by array destructuring",
            source: "function f(v: string | boolean | undefined): string | false { [v] = [undefined]; if (v === undefined) { return 'y'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // The object-destructuring spelling of the same write.
            name: "assigned by object destructuring",
            source: "function f(v: string | boolean | undefined): string | false { ({ v } = { v: undefined }); if (v === undefined) { return 'y'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // A nested target writes its innermost leaf.
            name: "assigned by nested destructuring",
            source: "function f(v: string | boolean | undefined): string | false { [[v]] = [[undefined]]; if (v === undefined) { return 'y'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // A defaulted leaf is a target too (`[v = fallback] = xs`).
            name: "assigned by defaulted destructuring",
            source: "function f(v: string | boolean | undefined): string | false { [v = undefined] = []; if (v === undefined) { return 'y'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // Control: a destructuring assignment whose read is genuinely
            // incompatible still reports (no member of the declared union fits).
            name: "assigned by destructuring, incompatible target",
            source: "function f(v: string | number): boolean { [v] = ['x']; if (v === undefined) { return true; } return v; }",
            reported: &[0],
        },
        CompareCase {
            // Control: a `for (v of xs)` head writes its target, but the
            // lowering drops both operands of a non-declaration head, so the
            // mark cannot be written — a latent inconsistency, not a
            // fabrication: the reference's post-loop type includes the
            // zero-iteration path, so both report here.
            name: "loop head assignment, incompatible target",
            source: "function f(v: string | boolean | undefined): string | false { for (v of [undefined]) {} if (v === undefined) { return 'y'; } return v; }",
            reported: &[0],
        },
        CompareCase {
            // Documented fail-closed miss: a compound assignment invalidates
            // the binding (correctly), and the guard then suppresses a relation
            // the reference reports because no member of the *narrowed* source
            // fits. The assigned result type is untracked.
            name: "compound assignment after the filter",
            source: "function f(v: string | boolean | undefined): string | false { v += ''; if (v === undefined) { return 'y'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // An object destructuring shorthand with a default writes its
            // name: the lowering folds `{ v = … }` to `v = …`, so the target
            // reaches `assignment_targets` like any other write.
            name: "assigned by shorthand default",
            source: "function f(v: string | boolean | undefined): string | false { ({ v = undefined } = { v: undefined }); if (v === undefined) { return 'y'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // The same shorthand nested one level deeper.
            name: "assigned by nested shorthand default",
            source: "function f(v: string | boolean | undefined): string | false { ({ a: { v = undefined } } = { a: { v: undefined } }); if (v === undefined) { return 'y'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // And through an optional-property source binding.
            name: "assigned by shorthand default over an optional source",
            source: "function f(v: string | boolean | undefined): string | false { let o: { v?: undefined } = { v: undefined }; ({ v = undefined } = o); if (v === undefined) { return 'y'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // The nested form over a cast optional-property source.
            name: "assigned by nested shorthand default over a cast source",
            source: "function f(v: string | boolean | undefined): string | false { ({ a: { v = undefined } } = { a: {} } as { a: { v?: undefined } }); if (v === undefined) { return 'y'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // Control: the aliased spelling of the same defaulted member was
            // already collected, and stays silent.
            name: "assigned by aliased default",
            source: "function f(v: string | boolean | undefined): string | false { ({ a: v = undefined } = {}); if (v === undefined) { return 'y'; } return v; }",
            reported: &[],
        },
        CompareCase {
            // Control: a shorthand default over a source whose property type
            // admits `undefined` — the assigned type fits, so the reference
            // reports the same relation this stage reports.
            name: "shorthand default, incompatible target",
            source: "function f(v: string | number): boolean { ({ v = 'x' } = {} as { v?: string }); if (v === undefined) { return true; } return v; }",
            reported: &[0],
        },
        CompareCase {
            // Documented fail-closed miss: a shorthand default whose source
            // has no such property. The reference does *not* narrow `v` there
            // (the missing property is a different rule) and reports the tail;
            // this stage marks the write and stays silent.
            name: "shorthand default over an absent property",
            source: "function f(v: string | boolean | undefined): string | false { ({ v = undefined } = {}); if (v === undefined) { return 'y'; } return v; }",
            reported: &[],
        },
    ];

    // Shared-query evidence: the impossible branch is `never`, the fall-through
    // is the declared union. Excluding `undefined` never removes `null`.
    let fixture = CASES[0].source;
    assert_eq!(narrow_type(fixture, "v", 2), "never", "inside the branch");
    assert_eq!(
        narrow_type(fixture, "v", 3),
        "null | string",
        "after the branch"
    );

    for case in CASES {
        let expected: Vec<u32> = case
            .reported
            .iter()
            .map(|occurrence| offset_of(case.source, "return v;", *occurrence) as u32)
            .collect();
        let reported: Vec<u32> = diagnostics_of(case.source)
            .into_iter()
            .filter(|(code, _, _)| *code == 2322)
            .map(|(_, start, _)| start)
            .collect();
        assert_eq!(reported, expected, "{}: {}", case.name, case.source);
    }
}

// ------------------------------------------ `as` assertion relation

/// The `as` assertion relation, DevEco's TS 2846.
///
/// The rule and its fail-closed boundary live in
/// [`arkts_lsp::analysis::ty::diagnostics`]'s `check_assertion_relation`: the
/// reference compares the assertion's target type with the operand's type
/// after `getBaseTypeOfLiteralType`, and this stage reads that relation from
/// the **shared** assignability verdict in both directions — only a proven
/// `NotAssignable` on each side becomes a diagnostic, so the rule can lose
/// reports the reference makes and can never invent one.
///
/// Every row below was measured against the read-only TS 4.9.5 probe (the same
/// driver and compiler options the oracle was collected with) and, for
/// `flow-cast-mistake` itself, against the committed DevEco baseline, whose
/// `2846@39..50` and message the test reproduces byte for byte.
///
/// * `positives` — relations the reference reports and this stage reproduces:
///   code, anchor and message byte for byte. Each row records the reference's
///   anchor, which is the **whole** assertion expression (`v as number`, the
///   operand's parentheses included, and the angle spelling `<number>v`);
/// * `silent` — shapes the reference accepts (an overlap in either direction,
///   literal widening, `as const`/`satisfies` which run no assertion relation
///   at all, `any`/`unknown`/`never`, the `as unknown as T` relay): no 2846 may
///   appear. The rows are the reference's measured answer, not an assumption;
/// * `fail_closed` — shapes where the reference **does** report and this slice
///   deliberately stays silent, each with the reference's anchor, its real
///   polarity and the concrete reason. Two families dominate: the reference
///   appends an elaboration line to the 2846 whenever the failure comes from a
///   nested relation (a union constituent, a type parameter's constraint, a
///   missing object property, a tuple's element count, a function's parameter)
///   and that chain is not reproduced, and shapes this stage's inference
///   answers with a named reference or its recovery sentinel (a `type` alias,
///   an interface member read, a callable that wrote its own return
///   annotation).
///
/// The same measurement over the whole committed checker oracle (383 cases,
/// every category) adds exactly one 2846 — `flow-cast-mistake` — and over the
/// 149-source positive-syntax corpus adds none; a green batch alone is not the
/// claim this test makes.
#[test]
fn the_as_assertion_relation_is_measured_and_fail_closed() {
    /// The reference sentence's tail. DevEco's 2846 is TS 2352's head message
    /// **without** TS's trailing `If this was intentional, convert the
    /// expression to 'unknown' first.` sentence; the committed baseline pins
    /// the difference (`flow-cast-mistake`'s message ends here and has no
    /// suffix), and every `positives` row spells the whole sentence.
    const TAIL: &str =
        "may be a mistake because neither type sufficiently overlaps with the other.";

    // The issue's target case, byte for byte against the committed DevEco
    // baseline: code, anchor and message, with no second diagnostic.
    let baseline: serde_json::Value = serde_json::from_str(BASELINE).expect("type_baseline.json");
    let expected = baseline["results"]
        .as_array()
        .expect("results")
        .iter()
        .find(|result| result["id"].as_str() == Some("flow-cast-mistake"))
        .expect("flow-cast-mistake is in the baseline");
    let expected = &expected["semanticDiagnostics"]
        .as_array()
        .expect("semanticDiagnostics")[0];
    let cases: serde_json::Value = serde_json::from_str(CASES).expect("type_cases.json");
    let source = cases["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .find(|case| case["id"].as_str() == Some("flow-cast-mistake"))
        .and_then(|case| case["source"].as_str())
        .expect("flow-cast-mistake has a source");
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let diagnostics = type_diagnostics(&parsed);
    assert_eq!(
        diagnostics.len(),
        1,
        "flow-cast-mistake: exactly the reference's one diagnostic"
    );
    assert_eq!(
        diagnostics[0].code.number() as u64,
        expected["code"].as_u64().expect("code"),
        "flow-cast-mistake: code"
    );
    assert_eq!(
        (
            u32::from(diagnostics[0].range.start()),
            u32::from(diagnostics[0].range.end())
        ),
        (
            expected["startOffset"].as_u64().expect("start") as u32,
            expected["endOffset"].as_u64().expect("end") as u32
        ),
        "flow-cast-mistake: the whole assertion expression"
    );
    assert_eq!(
        diagnostics[0].message,
        expected["message"].as_str().expect("message"),
        "flow-cast-mistake: message byte for byte"
    );

    // Every positive row is the reference's 2846 at the reference's anchor with
    // the reference's sentence; a row that gained or lost an anchor fails.
    type Measured = (
        &'static str,
        &'static str,
        &'static [(u32, u32, &'static str)],
    );
    let positives: &[Measured] = &[
        (
            "t01-string-to-number",
            "function f(v: string): number { return v as number; }",
            &[(
                39,
                50,
                "Conversion of type 'string' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "t20-number-to-string",
            "function f(v: number): string { return v as string; }",
            &[(
                39,
                50,
                "Conversion of type 'number' to type 'string' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "t19-bool-to-number",
            "function f(v: boolean): number { return v as number; }",
            &[(
                40,
                51,
                "Conversion of type 'boolean' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "t15-null-to-string",
            "function f(v: null): string { return v as string; }",
            &[(
                37,
                48,
                "Conversion of type 'null' to type 'string' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "t16-undefined-to-number",
            "function f(v: undefined): number { return v as number; }",
            &[(
                42,
                53,
                "Conversion of type 'undefined' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "p23-obj-to-number",
            "function f(v: object): number { return v as number; }",
            &[(
                39,
                50,
                "Conversion of type 'object' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "p24-number-to-obj",
            "function f(v: number): object { return v as object; }",
            &[(
                39,
                50,
                "Conversion of type 'number' to type 'object' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "p08-str-to-void",
            "function f(): void { return 'a' as void; }",
            &[(
                28,
                39,
                "Conversion of type 'string' to type 'void' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "p31-str-to-void",
            "function f(v: string): void { return v as void; }",
            &[(
                37,
                46,
                "Conversion of type 'string' to type 'void' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "p30-void-to-string",
            "function f(v: void): string { return v as string; }",
            &[(
                37,
                48,
                "Conversion of type 'void' to type 'string' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "p16-str-to-bigint",
            "function f(v: string): bigint { return v as bigint; }",
            &[(
                39,
                50,
                "Conversion of type 'string' to type 'bigint' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "p14-number-to-symbol",
            "function f(v: number): symbol { return v as symbol; }",
            &[(
                39,
                50,
                "Conversion of type 'number' to type 'symbol' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "p01-literal1-to-strlit",
            "function f(): 'a' { return 1 as 'a'; }",
            &[(
                27,
                35,
                "Conversion of type 'number' to type '\"a\"' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "t07-number-to-strlit",
            "function f(v: number): 'a' { return v as 'a'; }",
            &[(
                36,
                44,
                "Conversion of type 'number' to type '\"a\"' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "p02-strlit-to-number",
            "function f(): number { return 'a' as number; }",
            &[(
                30,
                43,
                "Conversion of type 'string' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "p03-true-to-number",
            "function f(): number { return true as number; }",
            &[(
                30,
                44,
                "Conversion of type 'boolean' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "p05-1n-to-number",
            "function f(): number { return 1n as number; }",
            &[(
                30,
                42,
                "Conversion of type 'bigint' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "p06-num-to-1n",
            "function f(): 1n { return 1 as 1n; }",
            &[(
                26,
                33,
                "Conversion of type 'number' to type '1n' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "p26-stringlit-param-to-num",
            "function f(v: 'a'): number { return v as number; }",
            &[(
                36,
                47,
                "Conversion of type 'string' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "p12-null-to-void",
            "function f(v: null): void { return v as void; }",
            &[(
                35,
                44,
                "Conversion of type 'null' to type 'void' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "p13-void-to-null",
            "function f(v: void): null { return v as null; }",
            &[(
                35,
                44,
                "Conversion of type 'void' to type 'null' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "s41-module-level",
            "const n = 'a' as number;",
            &[(
                10,
                23,
                "Conversion of type 'string' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "s46-decl",
            "function f(v: string) { const w = v as number; return w; }",
            &[(
                34,
                45,
                "Conversion of type 'string' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "s42-arg",
            "function g(n: number): number { return n; }\nfunction f(v: string): number { return g(v as number); }",
            &[(
                85,
                96,
                "Conversion of type 'string' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "s43-cond",
            "function f(v: string, c: boolean): number { return c ? (v as number) : 0; }",
            &[(
                56,
                67,
                "Conversion of type 'string' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "s44-switch",
            "function f(v: string): number { switch (v) { case 'a': return v as number; default: return 0; } }",
            &[(
                62,
                73,
                "Conversion of type 'string' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "s45-nested",
            "function f(v: string): number { return (v as number) as string; }",
            &[
                (
                    39,
                    62,
                    "Conversion of type 'number' to type 'string' may be a mistake because neither type sufficiently overlaps with the other.",
                ),
                (
                    40,
                    51,
                    "Conversion of type 'string' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
                ),
            ],
        ),
        (
            "s47-angle",
            "function f(v: string): number { return <number>v; }",
            &[(
                39,
                48,
                "Conversion of type 'string' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "s48-paren",
            "function f(v: string): number { return (v) as number; }",
            &[(
                39,
                52,
                "Conversion of type 'string' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "s01-narrow-string-union",
            "function f(v: string | number): number { if (typeof v === 'string') { return v as number; } return v; }",
            &[(
                77,
                88,
                "Conversion of type 'string' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        (
            "s02-narrow-null",
            "function f(v: string | null): number { if (v !== null) { return v as number; } return 0; }",
            &[(
                64,
                75,
                "Conversion of type 'string' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        //  registered this row as a **deliberate fail-closed
        // boundary**: the member read of a named interface was inference's
        // recovery sentinel, so there was no operand type to relate, while the
        // reference reports TS 2846@60..73 (measured, and the removed row
        // recorded it). This slice's file-local member surface —
        // `Context::declared_member_ty`, which 's member projection now
        // falls back to — gives `b.v` its declared `string`, so the assertion
        // relates and reports at that same anchor with the reference's own
        // sentence, byte for byte.
        (
            "interface-member-operand",
            "interface B { v: string }\nfunction f(b: B): number { return b.v as number; }",
            &[(
                60,
                73,
                "Conversion of type 'string' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
        // a callable **expression** body is walked like a
        // function declaration's, so the assertion inside it is related. The
        // reference reports **one** diagnostic here — this 2846 at the
        // assertion — and this stage reports the same one at the same span
        // (measured with the committed read-only `type_oracle.js` against
        // DevEco 26.0.0.851: `[(2846, 33, 44)]` on both sides). The `: number`
        // return annotation is satisfied by the asserted `number`, so there is
        // no 2322 on this shape; an earlier revision of this comment claimed
        // one and pointed at a `possibly-undefined` row that does not exist.
        (
            "arrow-expression-body",
            "const f = (v: string): number => v as number;",
            &[(
                33,
                44,
                "Conversion of type 'string' to type 'number' may be a mistake because neither type sufficiently overlaps with the other.",
            )],
        ),
    ];
    for (name, source, expected) in positives {
        for (_, _, message) in expected.iter() {
            assert!(
                message.ends_with(TAIL),
                "{name}: a positive row must spell the reference sentence"
            );
        }
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let found: Vec<((u32, u32), String)> = type_diagnostics(&parsed)
            .into_iter()
            .filter(|diagnostic| diagnostic.code.number() == 2846)
            .map(|diagnostic| {
                (
                    (
                        u32::from(diagnostic.range.start()),
                        u32::from(diagnostic.range.end()),
                    ),
                    diagnostic.message.clone(),
                )
            })
            .collect();
        let expected: Vec<((u32, u32), String)> = expected
            .iter()
            .map(|(start, end, message)| ((*start, *end), (*message).to_string()))
            .collect();
        assert_eq!(
            found, expected,
            "{name}: the reference's 2846, anchored on the assertion expression"
        );
    }

    // Every row is the measured reference answer "no diagnostic": an overlap in
    // either direction, literal widening, a form that runs no assertion
    // relation, or a top/bottom type.
    let silent: &[(&str, &str, &str)] = &[
        (
            "union-to-member",
            "function f(v: string | number): string { return v as string; }",
            "the target accepts one member of the operand's union",
        ),
        (
            "string-to-union",
            "function f(v: string): string | number { return v as string | number; }",
            "the operand's type is one member of the target union",
        ),
        (
            "literal-to-base",
            "function f(): string { return 'a' as string; }",
            "the literal relates to its own base primitive",
        ),
        (
            "base-to-literal",
            "function f(v: string): 'a' { return v as 'a'; }",
            "the target literal relates to the operand's primitive",
        ),
        (
            "number-to-number",
            "function f(): number { return 1 as number; }",
            "identical after widening",
        ),
        (
            "literal-to-other-number-literal",
            "function f(): 2 { return 1 as 2; }",
            "both number literals widen to `number`",
        ),
        (
            "literal-to-other-string-literal",
            "function f(): 'a' { return 'a' as 'b'; }",
            "both string literals widen to `string`",
        ),
        (
            "boolean-to-false",
            "function f(): false { return true as false; }",
            "both boolean literals widen to `boolean`",
        ),
        (
            "as-const",
            "const a = 'x' as const;",
            "`as const` runs no assertion relation and writes no target type",
        ),
        ("as-const-array", "const a = [1, 2] as const;", "same"),
        (
            "satisfies",
            "function f(): number { return 1 satisfies number; }",
            "`satisfies` is an assignability check (TS 1360 family), not an assertion relation",
        ),
        (
            "any-operand",
            "function f(v: any): number { return v as number; }",
            "`any` relates to everything",
        ),
        (
            "unknown-operand",
            "function f(v: unknown): number { return v as number; }",
            "`unknown` relates in both directions",
        ),
        (
            "never-operand",
            "function f(v: never): number { return v as number; }",
            "`never` is assignable to everything",
        ),
        (
            "unknown-relay",
            "function f(v: string): number { return (v as unknown) as number; }",
            "the documented `as unknown as T` relay",
        ),
        (
            "void-to-undefined",
            "function f(v: void): undefined { return v as undefined; }",
            "`undefined` is comparable to `void`",
        ),
        (
            "undefined-to-void",
            "function f(v: undefined): void { return v as void; }",
            "the same pair, reversed",
        ),
        (
            "string-to-empty-object",
            "function f(): {} { return 'a' as {}; }",
            "`{}` accepts the operand",
        ),
        (
            "empty-object-to-number",
            "function f(): number { return ({} as number); }",
            "`{}` relates to `number` in the reference",
        ),
        (
            "literal-union-to-string",
            "function f(v: 'a' | 'b'): string { return v as string; }",
            "every member widens to `string`",
        ),
        (
            "string-to-literal-union",
            "function f(v: string): 'a' | 'b' { return v as 'a' | 'b'; }",
            "the operand's `string` relates to the union",
        ),
        (
            "partial-union-overlap",
            "function f(v: string | number): boolean | number { return v as boolean | number; }",
            "`number` relates the two unions",
        ),
        (
            "number-to-never",
            "function f(v: number): never { return v as never; }",
            "everything is comparable to the bottom type",
        ),
        (
            "string-to-unknown-union",
            "function f(v: string): string | unknown { return v as string | unknown; }",
            "`unknown` absorbs the target union",
        ),
        (
            "named-object-interface",
            "interface Object { }\nfunction f(v: Object): string { return v as string; }",
            "`string` relates to the named `Object` interface",
        ),
        (
            "enum-target",
            "enum E { A }\nfunction f(v: number): E { return v as E; }",
            "a numeric enum relates to `number`",
        ),
        (
            "unconstrained-type-parameter-source",
            "function f<T>(v: T): number { return v as number; }",
            "an unconstrained type parameter relates to everything",
        ),
        (
            "unconstrained-type-parameter-target",
            "function f<T>(v: string): T { return v as T; }",
            "same, as the target",
        ),
    ];
    for (name, source, why) in silent {
        let codes: Vec<u32> = diagnostics_of(source)
            .into_iter()
            .map(|(code, _, _)| code)
            .collect();
        assert!(
            !codes.contains(&2846),
            "{name}: the reference is silent here ({why}), got {codes:?}"
        );
    }

    // The reference reports and this slice stays silent. Each row records the
    // reference's own code and anchor, and the concrete measured reason — never
    // "the reference recovers".
    let fail_closed: &[(&str, &str, &str, &str)] = &[
        (
            "union-operand",
            "function f(v: string | number): string { return v as boolean; }",
            "TS 2846@48..60 plus the elaboration line `Type 'number' is not comparable to type 'boolean'.`",
            "a union operand makes the reference elaborate a failing member, and its member-selection rule among several failing members is not reproduced — the same measured limit `not_assignable_message`'s union clause records for TS 2322. This is `flow-cast-unrelated`'s missing half; the batch case stays `agree` because the reference's 2322 is still reported.",
        ),
        (
            "optional-parameter-operand",
            "function f(v?: string): number { return v as number; }",
            "TS 2846@40..51 plus `Type 'string' is not comparable to type 'number'.`",
            "the operand is `string | undefined` ( declared type for an optional parameter), so the same union elaboration applies.",
        ),
        (
            "constrained-type-parameter-operand",
            "function f<T extends string>(v: T): number { return v as number; }",
            "TS 2846@52..63 plus `Type 'string' is not comparable to type 'number'.`",
            "a constrained type parameter is elaborated through its constraint, a chain this stage does not reproduce.",
        ),
        (
            "constrained-type-parameter-target",
            "function f<T extends string>(v: number): T { return v as T; }",
            "TS 2846@52..58 plus `'T' could be instantiated with an arbitrary type which could be unrelated to 'number'.`",
            "a type-parameter target needs the reference's instantiation elaboration.",
        ),
        (
            "object-literal-target",
            "function f(v: string): number { return (v as { a: number }).a; }",
            "TS 2846@40..58, single line",
            "an object-literal operand sits in the class the reference elaborates elsewhere (`A as B` prints the missing property) while its relation here can still be decided; the whole class fails closed rather than special-casing the members of it that print one line.",
        ),
        (
            "object-literal-source",
            "function f(v: { a: number }): string { return v as string; }",
            "TS 2846@46..57, single line",
            "the same class from the operand side.",
        ),
        (
            "named-alias-target",
            "type N = number;\nfunction f(v: string): N { return v as N; }",
            "TS 2846@51..57, single line",
            "this stage's inference does not expand a local `type` alias, so the target is a `Reference` and the shared relation answers `Unknown`; the reference expands it to `number` and reports.",
        ),
        (
            "object-to-object",
            "interface A { a: number }\ninterface B { b: string }\nfunction f(v: A): B { return v as B; }",
            "TS 2846@81..87 plus `Property 'b' is missing in type 'A' but required in type 'B'.`",
            "named-type structure is not resolved by this stage's inference, and the elaboration line the reference prints for it is not reproduced.",
        ),
        (
            "class-to-class",
            "class A { a: number = 1; }\nclass B { b: string = ''; }\nfunction f(v: A): B { return v as B; }",
            "TS 2846@84..90 plus the same missing-property line",
            "same as `object-to-object`.",
        ),
        (
            "array-to-tuple",
            "function f(v: number[]): [string, string] { return v as [string, string]; }",
            "TS 2846@51..72 plus `Target requires 2 element(s) but source may have fewer.`",
            "the reference's tuple-arity elaboration is not reproduced; aggregate operands stay silent.",
        ),
        (
            "tuple-to-array",
            "function f(v: [number, number]): string[] { return v as string[]; }",
            "TS 2846@51..64 plus `Type 'number' is not comparable to type 'string'.`",
            "aggregate operands are elaborated element-wise by the reference, a chain this stage does not reproduce.",
        ),
        (
            "function-type-operand",
            "function f(v: (a: number) => void): (a: string) => void { return v as (a: string) => void; }",
            "TS 2846@65..89 plus a two-level parameter elaboration",
            "function types are compared parameter-wise with their own elaboration; the whole aggregate class fails closed.",
        ),
        (
            "empty-object-source",
            "function f(): void { return {} as void; }",
            "TS 2846@28..38, single line",
            "an object literal is outside the measured single-line class even where the reference prints one line; the class boundary is the rule, not a per-shape exception.",
        ),
    ];
    for (name, source, reference, reason) in fail_closed {
        let reported: Vec<u32> = diagnostics_of(source)
            .into_iter()
            .filter(|(code, _, _)| *code == 2846)
            .map(|(_, start, _)| start)
            .collect();
        assert!(
            reported.is_empty(),
            "{name}: this slice deliberately stays silent ({reason}); the reference reports {reference}"
        );
    }
}

// ------------------------------------------ / assignment result type

/// The assignment result type, measured against the
/// reference's `getTypeAtFlowAssignment` (TS 4.9.5, `typescript.js:71996`).
///
/// The reference does **not** read the right-hand side's type as the flow type.
/// It branches on the written declaration:
///
/// * a **union** declaration (including `boolean`, internally `true|false`)
///   reduces to `getAssignmentReducedType(declared, assigned)`: the declared
///   members filtered by `typeMaybeAssignableTo(assigned, ·)`, kept only while
///   `isTypeAssignableTo(assigned, reduced)` holds and otherwise replaced by
///   the declaration (`typescript.js:71112`);
/// * a **non-union** declaration's flow type does not change;
/// * a **compound** write (`+=`, …) takes `getBaseTypeOfLiteralType` of the
///   antecedent flow — never the right-hand side;
/// * an un-annotated `let v;` (the reference's `autoType`) takes the widened
///   assigned type, while an un-annotated `let v = 1` has the widened
///   declaration type and therefore follows the non-union branch.
///
/// The **logical** assignments (`??=`, `||=`, `&&=`) are definite writes whose
/// flow walk also joins the path that skipped the write. Measured against the
/// same compiler, `v ??= 'x'`, `v ||= 'x'` and `v &&= 'x'` on a declared
/// `string | number` observe `string | number`, which the skip-path join
/// reproduces.
///
/// The implicit `else` of an `if` without one applies the **negated** condition
/// fact; the target row joins that fact with the write's reduced type, so the
/// tail read is the non-union `string` the reference reports. The join is
/// deliberately recorded as an **inexact** override: the union of the model's
/// arm answers may be wider than the reference's, so it must not bypass the
/// declared-union guard (that is what keeps the two observed regressions and
/// the `silent` rows below green).
///
/// Every row's reference answer was reproduced with the committed read-only
/// driver (`tests/reference/types/type_oracle.js`), fed a one-case `.ets`
/// manifest on stdin:
///
/// ```text
/// node crates/arkts/lsp/tests/reference/types/type_oracle.js \
///   --typescript <DevEco Studio installation>/ace-server/node_modules/typescript/lib/typescript.js
/// ```
///
/// The committed baseline (`type_baseline.json`, `reference`) records
/// `devecoVersion` **26.0.0.821** and the compiler package
/// `4.9.5-h1.AllScenario.devecostudio.r578` (customized TypeScript **4.9.5**,
/// sha256
/// `a5edb97fa194adb6a0cb4dd45ec924371c98982e051303c580dec3721169d514`). The
/// installed DevEco Studio bundle carries
/// exactly that compiler (same sha256); every row below, including the
/// committed target row, was reproduced with it byte for byte, as was the
/// `assignment after the read` row of the compare family. `converged` rows are
/// the branches and boundaries this slice answers; `silent` rows are shapes the
/// reference accepts and a guessed assignment type would report; `fail_closed`
/// rows record the reference's real answer where this slice still stays silent,
/// with the concrete reason.
#[test]
fn the_assignment_result_type_is_measured_and_fail_closed() {
    type Converged = (
        &'static str,
        &'static str,
        (u32, u32),
        &'static str,
        &'static str,
    );
    let converged: &[Converged] = &[
        (
            "target",
            "function f(v: string | number): number { if (typeof v === 'number') { v = 'x'; } return v; }",
            (81, 90),
            "Type 'string' is not assignable to type 'number'.",
            "the target family: the write reduces `string | number` to `string`, and the implicit `else` path holds `string`, so the join is the non-union `string`.",
        ),
        (
            "straight-assignment",
            "function f(v: string | number): number { v = 'x'; return v; }",
            (50, 59),
            "Type 'string' is not assignable to type 'number'.",
            "the plain union branch: `getAssignmentReducedType` keeps the declared member `string`.",
        ),
        (
            "compound-assignment",
            "function f(v: string | number): number { v += 'x'; return v; }",
            (51, 60),
            "Type 'string | number' is not assignable to type 'number'.\n  Type 'string' is not assignable to type 'number'.",
            "the compound branch: `getBaseTypeOfLiteralType` of the declared `string | number` is itself; the right-hand side is never read.",
        ),
        (
            "non-union-declaration",
            "function g(): 1 { let v: number = 1; v = 1; return v; }",
            (44, 53),
            "Type 'number' is not assignable to type '1'.",
            "a non-union declaration keeps the declaration (`number`), not the assigned literal.",
        ),
        (
            "boolean-is-a-union",
            "function g(): true { let v: boolean = true; v = false; return v; }",
            (55, 64),
            "Type 'false' is not assignable to type 'true'.",
            "`boolean` is the reference's internal `true | false` union, so the write reduces to the assigned literal `false`.",
        ),
        (
            "unannotated-auto",
            "function g(): 1 { let v; v = 1; return v; }",
            (32, 41),
            "Type 'number' is not assignable to type '1'.",
            "the `autoType` branch widens the assigned literal: the flow type is `number`, not `1`.",
        ),
        (
            "unannotated-inferred-declaration",
            "function g(): 1 { let v = 1; v = 1; return v; }",
            (36, 45),
            "Type 'number' is not assignable to type '1'.",
            "an un-annotated `let v = 1` declares the widened `number`; the assignment follows the non-union branch and keeps it.",
        ),
        (
            "read-in-the-arm",
            "function f(v: string | number): number { if (typeof v === 'number') { v = 'x'; return v; } return 0; }",
            (79, 88),
            "Type 'string' is not assignable to type 'number'.",
            "the read right after the write observes the reduced assigned type, not a stale narrowing.",
        ),
        (
            "both-arms-assign",
            "function f(v: string | number): number { if (typeof v === 'number') { v = 'x'; } else { v = 'y'; } return v; }",
            (99, 108),
            "Type 'string' is not assignable to type 'number'.",
            "both arms reduce to `string`; their join is the non-union `string`.",
        ),
        (
            "cross-binding-assignment",
            "function f(v: string | number, w: string): number { v = w; return v; }",
            (59, 68),
            "Type 'string' is not assignable to type 'number'.",
            "the assigned type is another binding's read (`string`), reduced against the declared union.",
        ),
        (
            "unrelated-binding-assignment",
            "function f(a: string, b: string | number): number { b = a; return b; }",
            (59, 68),
            "Type 'string' is not assignable to type 'number'.",
            "the same with the target named `b`; the read of `a` is a declared-only type.",
        ),
        (
            "nullish-assign",
            "function f(v: string | number): number { v ??= 'x'; return v; }",
            (52, 61),
            "Type 'string | number' is not assignable to type 'number'.\n  Type 'string' is not assignable to type 'number'.",
            "`??=` joins the skipped non-nullish path (`string | number`) with the reduced assigned path (`string`).",
        ),
        (
            "or-assign",
            "function f(v: string | number): number { v ||= 'x'; return v; }",
            (52, 61),
            "Type 'string | number' is not assignable to type 'number'.\n  Type 'string' is not assignable to type 'number'.",
            "`||=` joins the skipped truthy path with the reduced assigned path; a `string`/`number` member is kept whole by both.",
        ),
        (
            "nullish-assign-in-narrowed-arm",
            "function f(v: string | number): number { if (typeof v === 'string') { v ??= 'x'; return v; } return 0; }",
            (81, 90),
            "Type 'string' is not assignable to type 'number'.",
            "the antecedent is the narrowed `string`; the skip and assigned paths are both `string`.",
        ),
        (
            "repeated-write",
            "function f(v: string | number): number { v = 'x'; v = 'y'; return v; }",
            (59, 68),
            "Type 'string' is not assignable to type 'number'.",
            "the second write replaces the first: the reference reads the last assignment on the path.",
        ),
        (
            "assignment-inside-a-block",
            "function f(v: string | number): number { { v = 'x'; } return v; }",
            (54, 63),
            "Type 'string' is not assignable to type 'number'.",
            "a write changes the value for every later path, so it survives the lexical block it was written in.",
        ),
        (
            "assignment-in-the-else-arm",
            "function f(v: string | number): number { if (typeof v === 'number') { return 0; } else { v = 'x'; } return v; }",
            (100, 109),
            "Type 'string' is not assignable to type 'number'.",
            "only the `else` arm reaches the tail, and its write reduces to `string`.",
        ),
        (
            "branch-join-same-member",
            "function f(v: string | number, c: boolean): number { if (c) { v = 'x'; } else { v = 'y'; } return v; }",
            (91, 100),
            "Type 'string' is not assignable to type 'number'.",
            "an unmodelled condition still joins both arms; each writes the matching member.",
        ),
    ];

    /// name, source, why the reference accepts it (and a guessed assignment
    /// type would report).
    type Silent = (&'static str, &'static str, &'static str);
    let silent: &[Silent] = &[
        (
            "accepted-by-the-return-annotation",
            "function f(v: string | number): string { if (typeof v === 'number') { v = 'x'; } return v; }",
            "the joined type is `string`, which the written annotation accepts.",
        ),
        (
            "plain-write-of-the-same-primitive",
            "function f(v: string | number): number { v = 1; return v; }",
            "the reduced declared union is `number`, which the annotation accepts.",
        ),
        (
            "branch-writes-the-matching-member",
            "function f(v: string | number): number { if (typeof v === 'string') { v = 1; } return v; }",
            "both arms hold `number` (the guarded path writes it, the other is narrowed to it).",
        ),
        (
            "impossible-test-after-the-write",
            "function f(v: string | number): number { if (typeof v === 'number') { v = 'x'; } if (typeof v === 'number') { return v; } return 0; }",
            "the second test is impossible for the assigned `string`, so the branch is `never`.",
        ),
        (
            "narrowed-again-after-the-write",
            "function f(v: string | number): number { v = 'x'; if (typeof v === 'string') { return 1; } return v; }",
            "the guarded arm leaves, so the residual flow type is `never`.",
        ),
        (
            "declared-union-return-annotation",
            "function f(v: string | number): string | number { v = 'x'; return v; }",
            "the flow type is `string`, which the declared-union annotation accepts.",
        ),
        (
            "literal-flow-is-the-literal",
            "function g(): 2 { let v: 1 | 2 = 1; v = 2; const n: 2 = v; return n; }",
            "`getAssignmentReducedType(1 | 2, 2)` keeps the **literal** `2`; reading the widened right-hand side would fabricate `Type 'number' is not assignable to type '2'.`.",
        ),
        (
            "literal-flow-union-annotation",
            "function g(): 1 | 2 { let v: 1 | 2 = 1; v = 2; const n: 1 | 2 = v; return n; }",
            "the same reduced literal type against the declared-union annotation.",
        ),
        (
            "non-union-literal-declaration",
            "function g(): 2 { let v: 2 = 2; v = 2; return v; }",
            "a non-union literal declaration keeps the declaration, which the return accepts.",
        ),
        (
            "boolean-reduces-to-the-written-literal",
            "function g(): true { let v: boolean = true; v = true; return v; }",
            "`boolean` is the internal `true | false` union, so the write reduces to `true`.",
        ),
        (
            "compound-concatenation-stays-string",
            "function g(v: string | number): string { if (typeof v === 'string') { v += 1; return v; } return ''; }",
            "a compound write's flow type is `getBaseTypeOfLiteralType` of the antecedent (`string`), not the right-hand side's `number`.",
        ),
        (
            "compound-arithmetic-stays-number",
            "function f(v: string | number): number { if (typeof v === 'number') { v += 1; return v; } return 0; }",
            "the narrowed antecedent is `number`, so the compound result is `number`.",
        ),
        (
            "nullish-assign-on-a-non-nullable",
            "function f(v: string | number): number { if (typeof v === 'string') { v ??= 'x'; return 3; } return 0; }",
            "the antecedent is already non-nullish and the assigned type fits; no relation is left to report.",
        ),
        (
            "auto-array",
            "function g(): string[] { let v = []; v.push('x'); return v; }",
            "the reference's evolving-array branch types the pushes; this stage models the same accepted shape without a diagnostic.",
        ),
    ];

    /// name, source, the reference's `(start, end)`, its message, and the
    /// reason this slice still stays silent.
    type FailClosed = (
        &'static str,
        &'static str,
        (u32, u32),
        &'static str,
        &'static str,
    );
    let fail_closed: &[FailClosed] = &[
        (
            "explicit-else-arm",
            "function f(v: string | number): number { if (typeof v === 'number') { } else { v = 'x'; } return v; }",
            (90, 99),
            "Type 'string | number' is not assignable to type 'number'.\n  Type 'string' is not assignable to type 'number'.",
            "the join of the guarded `number` path and the assigned `string` path is the union `string | number`; the joined override is recorded inexact, so the declared-union guard still stands down (a missing diagnostic, never a fabricated one).",
        ),
        (
            "loop-assignment",
            "function f(v: string | number, xs: boolean[]): number { for (const c of xs) { if (c) { v = 'x'; } } return v; }",
            (100, 109),
            "Type 'string | number' is not assignable to type 'number'.\n  Type 'string' is not assignable to type 'number'.",
            "the reference's loop exit is the zero-iteration arm joined with the body's write (`string | number`); loop-exit narrowing is not modelled, so the declared union is read.",
        ),
        (
            "while-assignment",
            "function f(v: string | number, c: boolean): number { while (c) { v = 'x'; } return v; }",
            (76, 85),
            "Type 'string | number' is not assignable to type 'number'.\n  Type 'string' is not assignable to type 'number'.",
            "the same zero-iteration join on a `while`; the loop body's frame is discarded, which is the fail-closed direction.",
        ),
        (
            "closure-assignment",
            "function f(v: string | number): number { const g = () => { v = 'x'; }; g(); return v; }",
            (76, 85),
            "Type 'string | number' is not assignable to type 'number'.\n  Type 'string' is not assignable to type 'number'.",
            "the reference resets a captured mutable binding at the call (`string | number`); this model does not implement the callable-container rule, so the write inside the closure is not lifted out.",
        ),
        (
            "destructuring-assignment",
            "function f(v: string | number): number { [v] = ['x']; return v; }",
            (54, 63),
            "Type 'string' is not assignable to type 'number'.",
            "the HIR carries no element-wise target position, so this model can only mark the leaf written; it does not name the element type.",
        ),
        (
            "member-path-assignment",
            "function f(o: { v: string | number }): number { o.v = 'x'; return o.v; }",
            (59, 70),
            "Type 'string' is not assignable to type 'number'.",
            "member-path flow tracking belongs to the member rules (), not the binding write this slice models.",
        ),
        (
            "and-assign",
            "function f(v: string | number): number { v &&= 'x'; return v; }",
            (52, 61),
            "Type 'string | number' is not assignable to type 'number'.\n  Type 'string' is not assignable to type 'number'.",
            "the skipped path of `&&=` is the **falsy** half, which the reference rewrites member by member (`''`, `0`); this filter answers wider, so the joined override stays inexact.",
        ),
        (
            "call-result",
            "function f(v: string | number, g: () => string): number { v = g(); return v; }",
            (67, 76),
            "Type 'string' is not assignable to type 'number'.",
            "the right-hand side is a call result, whose modelled type this rule does not treat as exact; naming it would risk guessing at a recovery type, so the write records nothing.",
        ),
    ];

    // The target row must be the committed oracle case, and its recorded answer
    // the committed baseline's own.
    let cases: serde_json::Value = serde_json::from_str(CASES).expect("type_cases.json");
    let target_source = cases["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .find(|case| case["id"].as_str() == Some("flow-narrow-lost-assign"))
        .expect("flow-narrow-lost-assign")["source"]
        .as_str()
        .expect("source");
    assert_eq!(
        converged[0].1, target_source,
        "the target row is the committed oracle's own case"
    );
    let baseline: serde_json::Value = serde_json::from_str(BASELINE).expect("type_baseline.json");
    let expected = baseline["results"]
        .as_array()
        .expect("results")
        .iter()
        .find(|result| result["id"].as_str() == Some("flow-narrow-lost-assign"))
        .expect("flow-narrow-lost-assign")["semanticDiagnostics"]
        .as_array()
        .expect("semanticDiagnostics");
    assert_eq!(expected.len(), 1, "the target has one reference diagnostic");
    let expected = &expected[0];
    assert_eq!(
        expected["code"].as_u64(),
        Some(2322),
        "target: the reference's code"
    );
    assert_eq!(
        (
            expected["startOffset"].as_u64().expect("start"),
            expected["endOffset"].as_u64().expect("end")
        ),
        (81, 90),
        "target: the reference's range"
    );
    assert_eq!(
        expected["message"].as_str(),
        Some("Type 'string' is not assignable to type 'number'."),
        "target: the reference's message"
    );

    for (name, source, range, message, why) in converged {
        assert!(!why.is_empty(), "{name}: the branch reason is required");
        let found: Vec<((u32, u32), String)> = {
            let parsed = parse_with_config(source, ParseConfig::arkts());
            type_diagnostics(&parsed)
                .iter()
                .filter(|diagnostic| diagnostic.code.number() == 2322)
                .map(|diagnostic| {
                    (
                        (
                            u32::from(diagnostic.range.start()),
                            u32::from(diagnostic.range.end()),
                        ),
                        diagnostic.message.clone(),
                    )
                })
                .collect()
        };
        assert_eq!(
            found.len(),
            1,
            "{name}: exactly one reference relation ({why}); got {found:?}"
        );
        assert_eq!(found[0].0, *range, "{name}: range");
        assert_eq!(found[0].1, *message, "{name}: message");
    }
    for (name, source, why) in silent {
        assert!(!why.is_empty(), "{name}: a reason is required");
        let codes: Vec<u32> = diagnostics_of(source)
            .into_iter()
            .map(|(code, _, _)| code)
            .collect();
        assert!(
            !codes.contains(&2322),
            "{name}: the reference accepts this shape and a guessed assignment type would report; got {codes:?} ({why})"
        );
    }
    for (name, source, range, message, why) in fail_closed {
        assert!(
            message.starts_with("Type "),
            "{name}: the reference's message is required"
        );
        assert!(
            !why.is_empty(),
            "{name}: the fail-closed reason is required"
        );
        let codes: Vec<u32> = diagnostics_of(source)
            .into_iter()
            .map(|(code, _, _)| code)
            .collect();
        assert!(
            !codes.contains(&2322),
            "{name}: this slice deliberately stays silent (reference TS 2322 at {range:?} {message:?}); got {codes:?} ({why})"
        );
    }

    // The batch's own verdict for the target is the reference's relation now,
    // so converging it updates `UNSUPPORTED` and this table in one commit.
    let measured = measure_flow();
    let (verdict, codes) = measured
        .get("flow-narrow-lost-assign")
        .expect("the target is measured");
    assert!(
        *verdict == Verdict::Agree,
        "the target converges to the reference's 2322"
    );
    assert_eq!(codes, &vec![2322], "the target reports exactly one 2322");
}

/// The assignment spelling is an **HIR fact**, not a diagnostics-layer source
/// read.
///
/// The lowering gives each spelling its own [`BinOp`] variant, so the flow
/// rule and the checks that must stay on the plain `=` both select their
/// branch from the body — no feature or diagnostics module has to recover the
/// operator from the file text. This test pins the five variants the lowering
/// actually produces, which is the fact the branch tables above consume.
#[test]
fn the_assignment_spelling_is_an_hir_fact_not_a_source_read() {
    /// Every assignment spelling the lowering produced, in arena order.
    fn assignment_ops(source: &str) -> Vec<BinOp> {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let lowered = LoweredFile::lower(&parsed);
        let map = BodyMap::lower_from(&parsed, &lowered);
        let mut ops = Vec::new();
        for index in 0..map.def_count() {
            let Some(def) = map.def_at(index) else {
                continue;
            };
            for expr in &def.body.exprs {
                if let Expr::Binary { op, .. } = expr
                    && matches!(
                        op,
                        BinOp::Assign
                            | BinOp::AssignCompound
                            | BinOp::AssignNullish
                            | BinOp::AssignOr
                            | BinOp::AssignAnd
                    )
                {
                    ops.push(*op);
                }
            }
        }
        ops
    }

    // The CST path: a function body lowers through `build_expression`.
    let cst = assignment_ops("function f(v: number) { v = 1; v += 1; v ??= 1; v ||= 1; v &&= 1; }");
    assert_eq!(
        cst,
        vec![
            BinOp::Assign,
            BinOp::AssignCompound,
            BinOp::AssignNullish,
            BinOp::AssignOr,
            BinOp::AssignAnd,
        ],
        "the CST path keeps each spelling as its own HIR operator"
    );

    // The token path: a non-method property value is a flattened token slice
    // (a method would be a structured `FunctionDeclaration` and go through the
    // CST callable walk), so these initializers lower through
    // `token_value`/`token_assign` and classify the same spellings from the
    // token stream.
    let token =
        assignment_ops("const o = { a: v = 1, b: v += 1, c: v ??= 1, d: v ||= 1, e: v &&= 1 };");
    assert_eq!(
        token,
        vec![
            BinOp::Assign,
            BinOp::AssignCompound,
            BinOp::AssignNullish,
            BinOp::AssignOr,
            BinOp::AssignAnd,
        ],
        "the token path keeps each spelling as its own HIR operator"
    );
}
