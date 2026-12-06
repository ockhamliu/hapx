//! P4.4b type diagnostics: the reference allowlist and the rule unit tests.
//!
//! The allowlist half reads the committed checker oracle (read-only:
//! `tests/reference/types/type_cases.json` + `type_baseline.json`, DevEco 26.0.0.821 /
//! TS 4.9.5 strict) and asserts that [`type_diagnostics`] reproduces every
//! allowlisted negative case **byte for byte**: code, UTF-16 start/end and
//! message, with no extra diagnostic. Cases are only allowlisted once they
//! actually match; the category floors below stop the list from silently
//! shrinking.
//!
//! The unit half covers success, boundary, failure and recovery paths the
//! oracle cannot express (call arity inside bodies, object-literal property
//! reports, damaged input, determinism, pipeline gating). Its expectations
//! were verified against the bundled TypeScript 4.9.5 the oracle was
//! collected with; where the reference anchor differs from an earlier
//! assumption, the reference wins and the test says so.
//!
//! Two false-positive gates keep valid code quiet: every source of the frozen
//! positive JSON corpus (the shared ArkTS/ArkUI corpus, loaded by
//! `arkts_lsp_test_support::legacy_corpus`) and every *reference-verified*
//! positive case of the checker oracle must stay
//! free of type diagnostics. The second one carries an explicit
//! [`KNOWN_TYPE_FALSE_POSITIVES`] list of the residual cases, and asserts each
//! entry is still a false positive, so a fix forces the entry out.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::ty::type_diagnostics;
use arkts_lsp::features::diagnostics::internal_diagnostics;
use arkts_lsp::project::manifest::SdkVersions;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::{ParseConfig, parse_with_config};
use arkts_lsp::text::Document;
use serde_json::Value;

const BASELINE: &str = include_str!("../reference/types/type_baseline.json");
const CASES: &str = include_str!("../reference/types/type_cases.json");
/// Reference cases reproduced byte for byte by this stage.
///
/// Only `status = "collected"`, `expectation = "negative"` cases whose source
/// the Rust pipeline can reach are eligible. Every entry below was confirmed
/// to match code, UTF-16 range and message; the families that need named-type
/// resolution or control-flow analysis (`object`, `flow`, `arkui`) are
/// deliberately silent and therefore absent. The arity cases that needed
/// declared parameter optionality (`fn-too-few-args`,
/// `fn-required-arg-missing`, `prim-arg-undefined`) and the rest-element case
/// `fn-rest-arg-mismatch` are listed now that the body HIR records the
/// parameter shape — see the module docs of `analysis::ty::diagnostics` for
/// the per-family reasons and the losses that remain.
const ALLOWLIST: &[&str] = &[
    // primitive: annotated initializers at the binding name
    "prim-boolean-number-mismatch",
    "prim-number-string-mismatch",
    "prim-string-number-mismatch",
    "prim-bigint-number-mismatch",
    "prim-number-bigint-mismatch",
    "prim-null-to-nonnullable",
    "prim-undefined-to-defined",
    "prim-void-value-mismatch",
    "prim-void-to-string",
    "prim-symbol-string-mismatch",
    "prim-object-primitive-mismatch",
    "prim-object-number-mismatch",
    "prim-number-object-mismatch",
    "prim-null-to-number",
    // primitive: elements and return statements
    "prim-array-element-mismatch",
    "prim-nested-array-mismatch",
    "prim-tuple-order-mismatch",
    "prim-boolean-return-mismatch",
    // literal: literal targets keep the literal in the message
    "lit-number-wrong-value",
    "lit-number-float-wrong",
    "lit-string-wrong-value",
    "lit-string-case-sensitive",
    "lit-boolean-wrong-value",
    "lit-bigint-wrong-value",
    "lit-boolean-number-mismatch",
    "lit-number-vs-string",
    "lit-false-vs-zero",
    "lit-bigint-string",
    "lit-number-literal-true",
    "lit-string-number",
    "lit-true-string",
    "lit-fraction-mismatch",
    "lit-tuple-literal-mismatch",
    // literal: a negated literal annotation lowers to the literal type it
    // spells (found matching byte for byte by the corpus sweep; the module
    // docs of `analysis::ty::diagnostics` used to record it as excluded)
    "lit-negative-mismatch",
    // union: inline `string | number` annotations keep source member order
    "uni-array-element-mismatch",
    "uni-array-element-extra-mismatch",
    "uni-method-return-union",
    "uni-return-mismatch",
    // union: a module-level call argument (P4.4c lowers the module body)
    "uni-call-arg-mismatch",
    // function: returns, arrow bodies, and void-returning calls
    "fn-return-mismatch",
    "fn-return-undefined",
    "fn-arrow-return-mismatch",
    "fn-function-return-mismatch",
    "fn-value-from-void",
    // function: module-level call statements and their arguments (P4.4c)
    "fn-param-mismatch",
    "fn-too-many-args",
    "fn-void-arg-count",
    "fn-optional-arg-mismatch",
    "fn-overload-no-match",
    "fn-callback-return-mismatch",
    // function: arity and argument types from the declared parameter shape
    // (`?`/default optionality and a trailing `...` rest parameter)
    "fn-too-few-args",
    "fn-required-arg-missing",
    "fn-rest-arg-mismatch",
    // primitive: `undefined` against a parameter that does not accept it
    "prim-arg-undefined",
    // generic: the `Array<T>` element rule, with no generic resolution
    "gen-array-annot-mismatch",
    // generic: call-position type arguments instantiate the callee's
    // signature (P4.5a) — the explicit list and the inferred one alike. Each
    // entry below is a *different* rule: the return relation, the argument
    // relation, and the two constraint reports.
    "fn-generic-explicit-mismatch",
    "gen-explicit-conflict",
    "gen-constraint-primitive-violated",
    "gen-constraint-violated",
    "gen-number-constraint-violated",
    "gen-inference-result-mismatch",
    "gen-inference-mismatch",
];

/// Minimum allowlisted cases per covered category. Every category the
/// allowlist touches needs a floor here (`allowlist_covers_its_families`), so
/// the list cannot quietly shrink; each floor is the verified count.
const CATEGORY_FLOORS: &[(&str, usize)] = &[
    ("primitive", 19),
    ("literal", 16),
    ("union", 5),
    ("function", 15),
    ("generic", 7),
];

/// Reference families P4.4b deliberately cannot reproduce, each for a reason
/// recorded in `analysis::ty::diagnostics`: named-type structure (`object`),
/// control-flow narrowing (`flow`), and SDK component metadata (`arkui`).
const EXCLUDED_FAMILIES: &[&str] = &["object", "flow", "arkui"];

// --- reference allowlist -------------------------------------------------

#[test]
fn allowlist_matches_reference_diagnostics_byte_for_byte() {
    let baseline = parse_json(BASELINE);
    let cases = parse_json(CASES);
    let sources = case_sources(&cases);
    let results = baseline["results"].as_array().expect("baseline results");
    assert!(!ALLOWLIST.is_empty(), "an empty allowlist proves nothing");
    let mut checked = 0;

    for id in ALLOWLIST {
        let case = results
            .iter()
            .find(|result| result["id"] == *id)
            .unwrap_or_else(|| panic!("{id}: missing from the checker baseline"));
        assert_eq!(case["status"], "collected", "{id}: status");
        assert_eq!(case["expectation"], "negative", "{id}: expectation");
        let source = sources
            .get(*id)
            .unwrap_or_else(|| panic!("{id}: missing from type_cases.json"));

        let parsed = parse_with_config(source, ParseConfig::arkts());
        let diagnostics = type_diagnostics(&parsed);
        let expected = case["semanticDiagnostics"]
            .as_array()
            .expect("semanticDiagnostics");
        assert!(
            !expected.is_empty(),
            "{id}: a negative case without diagnostics"
        );

        let rendered: Vec<String> = diagnostics
            .iter()
            .map(|diag| {
                let (start, end) =
                    utf16_range(source, diag.range.start().into(), diag.range.end().into());
                format!(
                    "{} {:?}..{:?} {}",
                    diag.code.number(),
                    start,
                    end,
                    diag.message
                )
            })
            .collect();
        assert_eq!(
            diagnostics.len(),
            expected.len(),
            "{id}: expected {} diagnostic(s), got {rendered:?}",
            expected.len()
        );

        for (diagnostic, want) in diagnostics.iter().zip(expected) {
            assert_eq!(diagnostic.severity, Severity::Error, "{id}: severity");
            assert_eq!(
                diagnostic.code.number(),
                want["code"].as_u64().expect("code") as u32,
                "{id}: code"
            );
            assert_eq!(diagnostic.message, want["message"], "{id}: message");
            let (start, end) = utf16_range(
                source,
                diagnostic.range.start().into(),
                diagnostic.range.end().into(),
            );
            let want_start = (
                want["start"]["line"].as_u64().expect("line") as u32,
                want["start"]["character"].as_u64().expect("character") as u32,
            );
            let want_end = (
                want["end"]["line"].as_u64().expect("line") as u32,
                want["end"]["character"].as_u64().expect("character") as u32,
            );
            assert_eq!(start, want_start, "{id}: start (utf-16)");
            assert_eq!(end, want_end, "{id}: end (utf-16)");
        }
        checked += 1;
    }

    assert_eq!(checked, ALLOWLIST.len());
    assert!(
        ALLOWLIST.len() >= 50,
        "the allowlist must stay a real cross-section, got {}",
        ALLOWLIST.len()
    );
}

#[test]
fn allowlist_covers_its_families() {
    let baseline = parse_json(BASELINE);
    let results = baseline["results"].as_array().expect("baseline results");
    let mut per_category: HashMap<String, usize> = HashMap::new();
    let mut seen: Vec<&str> = Vec::new();

    for id in ALLOWLIST {
        assert!(!seen.contains(id), "{id}: duplicate allowlist entry");
        seen.push(id);
        let case = results
            .iter()
            .find(|result| result["id"] == *id)
            .unwrap_or_else(|| panic!("{id}: missing from the checker baseline"));
        assert_eq!(case["status"], "collected", "{id}: status");
        assert_eq!(case["expectation"], "negative", "{id}: expectation");
        let category = case["category"].as_str().expect("category").to_string();
        assert!(
            !EXCLUDED_FAMILIES.contains(&category.as_str()),
            "{id}: family '{category}' is out of scope for P4.4b"
        );
        *per_category.entry(category).or_default() += 1;
    }

    for (category, floor) in CATEGORY_FLOORS {
        let covered = per_category.get(*category).copied().unwrap_or(0);
        assert!(
            covered >= *floor,
            "category '{category}' slipped below its floor: {covered} < {floor}"
        );
    }
    // No category may appear in the allowlist without a floor of its own, so
    // a growing list cannot outrun the anti-shrink guard.
    for category in per_category.keys() {
        assert!(
            CATEGORY_FLOORS
                .iter()
                .any(|(floored, _)| floored == category),
            "category '{category}' has no floor"
        );
    }
    let covered: usize = per_category.values().sum();
    assert_eq!(covered, ALLOWLIST.len(), "every entry has a covered family");
}

#[test]
fn verify_script_and_baseline_stay_consistent_with_the_allowlist() {
    // The oracle files are read-only inputs; this test only asserts the
    // allowlist never names a case the baseline does not bless.
    let baseline = parse_json(BASELINE);
    assert_eq!(baseline["blessed"], true, "baseline is blessed");
    let cases = parse_json(CASES);
    let sources = case_sources(&cases);
    for id in ALLOWLIST {
        assert!(sources.contains_key(*id), "{id}: case source");
    }
}

// --- unit rules ----------------------------------------------------------

/// Every diagnostic the type stage produces for `source` (ArkTS mode).
fn check_types(source: &str) -> Vec<Diagnostic> {
    type_diagnostics(&parse_with_config(source, ParseConfig::arkts()))
}

// divergence: same signature as arkts_lsp_test_support::answers::codes, but the body means something the shared one must not.
fn codes(source: &str) -> Vec<u32> {
    check_types(source)
        .iter()
        .map(|d| d.code.number())
        .collect()
}

/// Byte range of the single diagnostic a source produces.
fn only_range(source: &str) -> (u32, u32) {
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1, "{source}: {diagnostics:?}");
    (
        diagnostics[0].range.start().into(),
        diagnostics[0].range.end().into(),
    )
}

/// The exact source text the single diagnostic of `source` spans.
fn only_anchor(source: &str) -> &str {
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1, "{source}: {diagnostics:?}");
    let range = diagnostics[0].range;
    &source[range.start().into()..range.end().into()]
}

/// One source-check row of the type-relation matrix.
struct SourceRelationRow {
    id: &'static str,
    rule: &'static str,
    source: &'static str,
    /// Exact `(code, anchor)` pairs, in source order; empty means silence.
    expect: &'static [(u32, &'static str)],
}

/// The source-check half of the type-relation matrix: rule combinations that
/// the pure assignability matrix cannot express (a diagnostic's code, range
/// and the absence of extra false positives). Each row is a different rule
/// combination; the pure rows live in `tests/analysis/type_relation_matrix.rs`
/// and the overload pair in `overload_selection.rs`, and the inventory counts
/// each row once.
#[test]
fn the_type_relation_source_rows() {
    let rows = [
        SourceRelationRow {
            id: "source-function-param-optionality",
            rule: "a function value with an optional parameter fits a required-parameter target",
            source: "const f: (a: number) => void = (a?: number) => {};",
            expect: &[],
        },
        SourceRelationRow {
            id: "source-function-param-required-to-optional",
            rule: "a required source parameter does not fit an optional target slot and publishes 2322 ()",
            source: "const f: (a?: number) => void = (a: number) => {};",
            expect: &[(2322, "f")],
        },
        SourceRelationRow {
            id: "source-tuple-optional-tail-missing",
            rule: "a tuple initializer may omit an optional target tail",
            source: "const t: [number, string?] = [1];",
            expect: &[],
        },
        SourceRelationRow {
            id: "source-tuple-optional-tail-element",
            rule: "the supplied optional element is still compared",
            source: "const t: [number, string?] = [1, 2];",
            expect: &[(2322, "2")],
        },
        SourceRelationRow {
            id: "source-union-target",
            rule: "a union target rejects a value no member accepts",
            source: "const u: number | string = true;",
            expect: &[(2322, "u")],
        },
        SourceRelationRow {
            id: "source-optional-target-missing",
            rule: "an optional target property may be missing",
            source: "const o: { a?: number } = {};",
            expect: &[],
        },
        SourceRelationRow {
            id: "source-optional-property-undefined",
            rule: "an optional target property is `T | undefined` in strict mode",
            source: "const x: { a?: number } = { a: undefined };",
            expect: &[],
        },
        SourceRelationRow {
            id: "source-optional-property-union-undefined",
            rule: "a source that already admits undefined fits an optional target property",
            source: "const x: { a?: number } = { a: undefined as number | undefined };",
            expect: &[],
        },
        SourceRelationRow {
            id: "source-required-property-undefined",
            rule: "the same value against a required target property keeps its 2322",
            source: "const r: { a: number } = { a: undefined };",
            expect: &[(2322, "a")],
        },
        SourceRelationRow {
            id: "source-optional-property-null",
            rule: "only undefined joins an optional property, null does not",
            source: "const x: { a?: number } = { a: null };",
            expect: &[(2322, "a")],
        },
        SourceRelationRow {
            id: "source-nested-optional-property-undefined",
            rule: "the optional-property undefined rule recurses into nested literals",
            source: "const n: { a?: { b?: number } } = { a: { b: undefined } };",
            expect: &[],
        },
        SourceRelationRow {
            id: "source-optional-property-intersection-target",
            rule: "an optional property of an intersection target reads the same way",
            source: "const i: { a?: number } & { b: number } = { a: undefined, b: 1 };",
            expect: &[],
        },
        SourceRelationRow {
            id: "source-optional-property-generic-undefined",
            rule: "an explicit undefined fits an optional property of a generic type",
            source: "function box<T>(v: T): { a?: T } { return { a: undefined }; }",
            expect: &[],
        },
        SourceRelationRow {
            id: "source-array-covariance",
            rule: "an array source widens to a union element target",
            source: "const c: (number | string)[] = [1];",
            expect: &[],
        },
        SourceRelationRow {
            id: "source-array-element",
            rule: "an array element is compared against the element target",
            source: "const d: number[] = ['a'];",
            expect: &[(2322, "'a'")],
        },
        SourceRelationRow {
            id: "source-object-target-function",
            rule: "the object type accepts a function source",
            source: "const ob: object = () => {};",
            expect: &[],
        },
        SourceRelationRow {
            id: "source-object-target-primitive",
            rule: "the object type rejects a primitive source",
            source: "const ob2: object = 1;",
            expect: &[(2322, "ob2")],
        },
        SourceRelationRow {
            id: "source-void-undefined",
            rule: "void accepts undefined as a value",
            source: "const v: void = undefined;",
            expect: &[],
        },
        SourceRelationRow {
            id: "source-never-call",
            rule: "a never-returning call fits a concrete target",
            source: "const n: number = ((): never => { throw 1; })();",
            expect: &[],
        },
        SourceRelationRow {
            id: "source-function-return-covariant",
            rule: "a function return widens to a union target",
            source: "const r: () => number | string = () => 1;",
            expect: &[],
        },
        SourceRelationRow {
            id: "source-function-return-mismatch",
            rule: "the same shape rejects a narrower target",
            source: "const q: () => string = () => 1;",
            expect: &[(2322, "1")],
        },
    ];
    assert_eq!(rows.len(), 21, "the source-relation row count is pinned");
    let mut ids = std::collections::BTreeSet::new();
    for row in rows {
        assert!(ids.insert(row.id), "{}: unique id", row.id);
        let diagnostics = check_types(row.source);
        let got: Vec<(u32, String)> = diagnostics
            .iter()
            .map(|diagnostic| {
                let range = diagnostic.range;
                (
                    diagnostic.code.number(),
                    row.source[range.start().into()..range.end().into()].to_string(),
                )
            })
            .collect();
        let expected: Vec<(u32, String)> = row
            .expect
            .iter()
            .map(|(code, anchor)| (*code, (*anchor).to_string()))
            .collect();
        assert_eq!(
            got, expected,
            "{} [{}]: exact code/range and no extra diagnostic for {:?}",
            row.id, row.rule, row.source
        );
    }
}

/// The failure half of rule: only the optional target property
/// gains `undefined`, so the same value against a required property keeps its
/// exact 2322 code, anchor and message.
#[test]
fn a_required_property_keeps_its_undefined_mismatch() {
    let source = "const y: { a: number } = { a: undefined };";
    assert_eq!(codes(source), vec![2322]);
    assert_eq!(only_anchor(source), "a");
    assert_eq!(
        check_types(source)[0].message,
        "Type 'undefined' is not assignable to type 'number'."
    );
}

/// Rows whose source check is a **registered divergence** from TS 4.9 strict,
/// asserted with the observed answer so a later fix is visible. They are not
/// counted as passing rule combinations.
#[test]
fn the_type_relation_source_known_divergences() {
    // TS reports an element-count error for a tuple source longer than its
    // target; the module docs record the conservative acceptance.
    let source = "const e: [number, string] = [1, 'x', 'y'];";
    assert!(
        check_types(source).is_empty(),
        "module docs: a tuple source longer than its target is accepted"
    );
}

#[test]
fn well_typed_code_stays_silent() {
    // Success paths: primitives, unions, widening, callbacks, unannotated
    // code, `Array<T>`, tuples, optional properties, and the recovery types
    // (`any`/`unknown`) must all be quiet.
    for source in [
        "const n: number = 1;",
        "let n: number = 1; n = 2;",
        "const s: string = 'a';",
        "const b: boolean = true;",
        "const big: bigint = 1n;",
        "const u: string | number = 1;",
        "const v: string | number = 'a';",
        "const xs: number[] = [1, 2];",
        "const ys: Array<number> = [1, 2];",
        "const us: (string | number)[] = [1, 'a'];",
        "const tup: [string, number] = ['a', 1];",
        "const optional: { x?: number } = {};",
        "const full: { x: number; y: string } = { x: 1, y: 'a' };",
        "const nested: { x: { y: number } } = { x: { y: 1 } };",
        "function f(x: number): number { return x; }",
        "function g(): number { return 1; }",
        "const id = (x: number): number => x;",
        "const fn: (x: number) => number = (x) => x;",
        "function h(cb: () => void) { cb(); }",
        "const unannotated = 1;",
        "let mutable;",
        "const a: any = 1;",
        "const unk: unknown = 1;",
        "const named: SomeInterface = { x: 1 };",
        "function ret(): void {}",
        "const fromCall: number = parse('1');",
    ] {
        assert_eq!(codes(source), Vec::<u32>::new(), "source: {source}");
    }
}

#[test]
fn contextual_void_returns_are_exempt() {
    // The TS return-`void` exception: a signature that expects `void` accepts
    // any returned value, expression body and block body alike (TS 4.9.5
    // strict reports nothing for the first four sources).
    assert!(codes("const cb: () => void = () => 1;").is_empty());
    assert!(codes("const cb: () => void = () => { return 1; };").is_empty());
    assert!(codes("function h(cb: () => void) {}\nconst r = h(() => 1);").is_empty());
    assert!(codes("function h(cb: () => void) {}\nconst r = h(() => { return 1; });").is_empty());
    // An explicit annotation on a function declaration is not contextual, so
    // it is still checked.
    assert_eq!(
        codes("function g(): void { return 1; }"),
        vec![2322],
        "an explicit void annotation is checked"
    );
    // A non-void contextual return is checked at the body.
    assert_eq!(codes("const bad: () => number = () => 'x';"), vec![2322]);
}

#[test]
fn recovery_types_suppress_diagnostics() {
    // Unresolved names and unknown-typed values never diagnose: the type
    // core's `unknown` is inference's recovery sentinel, not evidence of a
    // type error.
    assert!(codes("const bad: number = missingName;").is_empty());
    assert!(codes("const u: unknown = 1; const n: number = u;").is_empty());
    assert!(codes("const a: any = 1; const n: number = a;").is_empty());
}

#[test]
fn recovery_sentinels_nested_in_a_type_suppress_diagnostics() {
    // Containment, not identity: compound construction propagates the
    // sentinel inward. `Expr::Spread` infers the sentinel, so `[...parts]` is
    // `unknown[]`, which the relation would otherwise prove is not
    // `number[]` — the positive corpus case `expr-spread-call-array`.
    assert!(
        codes(
            "function join(parts: number[], extra: number[]): number[] { \
             const merged = [...parts, ...extra]; return merged; }"
        )
        .is_empty()
    );
    assert!(codes("function f(): number[] { return [...missing]; }").is_empty());
    assert!(codes("const bad: number[] = [missing];").is_empty());
    // A recovery-typed *member* does not change the verdict of the literal:
    // the reference reports 2741 here too, with the same range and message
    // (`Error` renders as `any`, exactly what the reference prints for an
    // unresolved name).
    assert_eq!(
        codes("const bad: { x: number; y: number } = { x: missing };"),
        vec![2741]
    );
}

#[test]
fn union_sources_are_read_through_flow_narrowing() {
    // TS 4.9.5 strict accepts all three: the reference narrows the union
    // before reading it (oracle family `flow`, e.g. `flow-typeof-narrow`).
    // The shared inference query narrows them too (; the shape matrix
    // and the fail-closed ledger pins live in `tests/analysis/flow_narrowing.rs`), so
    // each read below sees the narrowed member instead of the whole union.
    assert!(
        codes(
            "function describe(v: string | number): string { \
             if (typeof v === 'string') { return v; } return 'n'; }"
        )
        .is_empty()
    );
    assert!(
        codes("function f(v: string | null): string { if (v !== null) { return v; } return ''; }")
            .is_empty()
    );
    assert!(
        codes(
            "function f(v: string | number): number { \
             if (typeof v === 'string') { return 0; } return v; }"
        )
        .is_empty()
    );
    // A source no member satisfies is still reported (oracle cases
    // `uni-return-mismatch`, `uni-array-element-mismatch`).
    assert_eq!(
        codes("function f(): string | number { return true; }"),
        vec![2322]
    );
    assert_eq!(
        codes("const bad: (string | number)[] = [true];"),
        vec![2322]
    );
}

#[test]
fn object_literals_with_open_property_sets_stay_silent() {
    // A spread or computed member lowers to a member with no static name, and
    // the literal's source rendering refuses such a member, so the missing-
    // and excess-property clauses are skipped. All four sources below are
    // accepted by the reference (`const k = 'x'` interns to the *literal* key
    // `'x'`, which satisfies `{ x: number }`). The suppression is **not**
    // reference behavior in general: probes against DevEco 26.0.0.821 /
    // TS 4.9.5 strict (2026-09-19) report `{ ...base }` with
    // `base: { y: number }` against `{ x: number }` as 2741 at the binding
    // name (`Property 'x' is missing in type '{ y: number; }' …`),
    // `{ [k]: 1 }` with a *dynamic* `k: string` as 2741 (`Property 'x' is
    // missing in type '{ [x: string]: number; }' …`), `{ [k]: 1, y: 2 }` with
    // `k: number` as 2322 at `y: 2`, and `{ ['x']: 'a' }` as 2322 at the
    // computed key. Those are recorded losses: printing them faithfully needs
    // the spread's properties merged into the rendered source type and the
    // literal computed key resolved to a name (module docs,
    // `analysis::ty::diagnostics`).
    assert!(
        codes("const base: { x: number } = { x: 1 };\nconst o: { x: number } = { ...base };")
            .is_empty()
    );
    assert!(
        codes(
            "const base: { x: number; y: number } = { x: 1, y: 2 };\n\
             const o: { x: number; y: number } = { ...base };"
        )
        .is_empty()
    );
    assert!(codes("const k = 'x';\nconst o: { x: number } = { [k]: 1 };").is_empty());
    // Recorded loss, *not* reference behaviour: with a genuinely dynamic key
    // the reference reports 2741 at the binding name (probe above) while this
    // stage stays silent, because the rendered source type would have to be
    // the index signature `{ [x: string]: number; }`.
    assert!(codes("let k: string;\nconst o: { x: number } = { [k]: 1 };").is_empty());
    assert!(
        codes("const base: { x: number } = { x: 1 };\nfunction f(o: { x: number }) {}\nf({ ...base });")
            .is_empty()
    );
    // A decidable property inside such a literal is still reported, and a
    // literal with no spread keeps the reference's clause.
    assert_eq!(
        codes("const base = { y: 2 };\nconst bad: { x: number } = { x: 'a', ...base };"),
        vec![2322]
    );
    assert_eq!(
        codes("const bad: { x: number; y: number } = { x: 1 };"),
        vec![2741]
    );
}

#[test]
fn a_spread_member_does_not_shift_later_member_ranges() {
    // `...base` is a nested node in the CST, so a token walk that did not
    // advance past a child node addressed every following token as if the
    // spread's text were absent: the property-type report for `x: 'a'` landed
    // on the last `.` of `...base`, and each further spread moved it by its
    // own source length. The reference anchors the property *name*; the
    // expected ranges below are byte-exact probe output for these sources
    // (DevEco 26.0.0.821 / TS 4.9.5 strict, 2026-09-19:
    // `{ ...base, x: 'a' }` against `{ x: number }` is 2322 at `x`).
    assert_eq!(
        only_range("const base = { y: 2 };\nconst bad: { x: number } = { ...base, x: 'a' };"),
        (61, 62)
    );
    assert_eq!(
        only_range(
            "const base = { y: 2 };\nconst bad: { xyzzy: number } = { ...base, xyzzy: 'a' };"
        ),
        (65, 70)
    );
    assert_eq!(
        only_range(
            "const base = { y: 2 };\nconst other = { z: 3 };\n\
             const bad: { x: number } = { ...base, ...other, x: 'a' };"
        ),
        (95, 96)
    );
    // A method member nests too, so the same walk shifted it.
    assert_eq!(
        only_range("const bad: { x: number } = { f() { return 1; }, x: 'a' };"),
        (48, 49)
    );
}

#[test]
fn return_statements_report_the_innermost_failure_only() {
    // A tuple/array literal return is accepted element-wise, so the whole
    // statement must not be reported again (TS 4.9.5 strict accepts both).
    assert!(codes("function f(): [string, number] { return ['a', 1]; }").is_empty());
    assert!(codes("function pair<A, B>(a: A, b: B): [A, B] { return [a, b]; }").is_empty());
    // The whole-statement report still fires when no contextual shape
    // applies (oracle allowlist `fn-return-mismatch`).
    assert_eq!(codes("function g(): number { return 'x'; }"), vec![2322]);
    // An element/property failure is reported once, at the inner expression.
    assert_eq!(
        codes("function f(): number[] { return [1, 'a']; }"),
        vec![2322]
    );
    assert_eq!(
        codes("function f(): { x: number } { return { x: 'a' }; }"),
        vec![2322]
    );
    // A missing required property keeps the reference's anchor: the whole
    // `return` statement (`Function f(): { x: number; y: number } { return { x:
    // 1 }; }` reports 2741 at 41..57 in the oracle).
    assert_eq!(
        only_range("function f(): { x: number; y: number } { return { x: 1 }; }"),
        (41, 57)
    );
}

#[test]
fn named_targets_stay_silent_even_for_null() {
    // Named-type targets are opaque to P4.4b (structural resolution is
    // P4.5/P4.7), so nothing is reported against them. The guard matters
    // most for `null`/`undefined` sources, which the relation *is* definite
    // about: without it the middle three sources would be false 2322s — TS
    // 4.9.5 strict accepts all of them.
    assert!(codes("interface P { x: number; }\nconst bad: P = 1;").is_empty());
    assert!(codes("type Maybe = string | null;\nconst ok: Maybe = null;").is_empty());
    assert!(
        codes("type MaybeNum = number | undefined;\nconst ok: MaybeNum = undefined;").is_empty()
    );
    assert!(codes("type JustNull = null;\nconst ok: JustNull = null;").is_empty());
    assert!(codes("interface P { x: number; y: number; }\nconst bad: P = { x: 1 };").is_empty());
    assert!(codes("interface P { x: number; }\nconst bad: P = { x: 1, y: 2 };").is_empty());
}

#[test]
fn annotated_initializer_reports_2322_at_the_binding_name() {
    let diagnostics = check_types("const bad: boolean = 1;");
    assert_eq!(diagnostics.len(), 1);
    let diagnostic = &diagnostics[0];
    assert_eq!(diagnostic.code, DiagnosticCode::TypeNotAssignable);
    assert_eq!(diagnostic.severity, Severity::Error);
    assert_eq!(diagnostic.code.number(), 2322);
    assert_eq!(
        diagnostic.message,
        "Type 'number' is not assignable to type 'boolean'."
    );
    // Byte 6..9 is the binding name `bad`, not the initializer.
    assert_eq!(
        (
            diagnostic.range.start().into(),
            diagnostic.range.end().into()
        ),
        (6u32, 9u32)
    );
}

#[test]
fn nested_declaration_inside_a_body_is_checked() {
    let diagnostics = check_types("function g() { const bad: boolean = 1; }");
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code.number(), 2322);
    assert_eq!(
        diagnostics[0].message,
        "Type 'number' is not assignable to type 'boolean'."
    );
}

#[test]
fn return_statement_reports_at_the_whole_statement() {
    let source = "function bad(): number { return 'x'; }";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code.number(), 2322);
    assert_eq!(
        diagnostics[0].message,
        "Type 'string' is not assignable to type 'number'."
    );
    assert_eq!(
        (
            diagnostics[0].range.start().into(),
            diagnostics[0].range.end().into()
        ),
        (25u32, 36u32),
        "the anchor spans `return 'x';`"
    );
}

#[test]
fn arrow_expression_body_reports_at_the_body() {
    let diagnostics = check_types("const bad: () => number = () => 'x';");
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code.number(), 2322);
    assert_eq!(
        diagnostics[0].message,
        "Type 'string' is not assignable to type 'number'."
    );
    assert_eq!(
        (
            diagnostics[0].range.start().into(),
            diagnostics[0].range.end().into()
        ),
        (32u32, 35u32),
        "the anchor is the expression body"
    );
}

#[test]
fn array_and_tuple_literal_elements_report_at_the_element() {
    let source = "const bad: (string | number)[] = [true];";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code.number(), 2322);
    assert_eq!(
        diagnostics[0].message,
        "Type 'boolean' is not assignable to type 'string | number'."
    );
    assert_eq!(only_range(source), (34, 38));

    // Nested arrays check the inner element against the inner element type.
    let source = "const bad: number[][] = [[1], ['a']];";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0].message,
        "Type 'string' is not assignable to type 'number'."
    );
    assert_eq!(only_range(source), (31, 34));

    // Tuple annotations check element-wise by position.
    let source = "const bad: [string, number] = [1, 'a'];";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 2);
    assert_eq!(
        diagnostics[0].message,
        "Type 'number' is not assignable to type 'string'."
    );
    assert_eq!(
        diagnostics[1].message,
        "Type 'string' is not assignable to type 'number'."
    );
    assert_eq!(
        (
            diagnostics[0].range.start().into(),
            diagnostics[0].range.end().into()
        ),
        (31u32, 32u32)
    );
    assert_eq!(
        (
            diagnostics[1].range.start().into(),
            diagnostics[1].range.end().into()
        ),
        (34u32, 37u32)
    );
}

#[test]
fn positioned_elements_suppress_the_whole_literal_fallback() {
    // A literal whose positions were all compared must not be reported again
    // as a whole: the inferred array type is not a faithful rendering of a
    // tuple literal, and the reference's `Source has N element(s)...` clause
    // is not modelled, so silence is the only faithful answer.
    assert!(codes("const tup: [string, number] = ['a', 1];").is_empty());
    assert!(codes("const bad: [string, number] = ['a', 1, 2];").is_empty());
    // Without an element context the whole literal is still compared.
    assert_eq!(codes("const bad: string = ['a'];"), vec![2322]);
}

#[test]
fn generic_array_annotations_get_an_element_context() {
    // `Array<T>` interns as a named reference, but its type argument is an
    // element context exactly like `T[]` (baseline `gen-array-annot-mismatch`).
    let source = "const bad: Array<number> = ['x'];";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code.number(), 2322);
    assert_eq!(
        diagnostics[0].message,
        "Type 'string' is not assignable to type 'number'."
    );
    assert_eq!(only_range(source), (28, 31));

    let source = "const bad: Array<string | number> = [true];";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0].message,
        "Type 'boolean' is not assignable to type 'string | number'."
    );
    assert_eq!(only_range(source), (37, 41));
}

#[test]
fn object_literal_against_an_inline_type_reports_missing_and_excess() {
    // Missing required property → 2741 at the binding name.
    let source = "const bad: { x: number; y: number } = { x: 1 };";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code, DiagnosticCode::TypeMissingProperty);
    assert_eq!(diagnostics[0].code.number(), 2741);
    assert_eq!(
        diagnostics[0].message,
        "Property 'y' is missing in type '{ x: number; }' but required in type '{ x: number; y: number; }'."
    );
    assert_eq!(only_range(source), (6, 9));

    // Excess property → 2322 at the offending member, with the reference's
    // suffix. The blessed baseline anchors `obj-excess-property` at `y: 2`
    // and TS 4.9.5 agrees, so the member — not the whole literal — is the
    // anchor.
    let source = "const bad: { x: number } = { x: 1, y: 2 };";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code.number(), 2322);
    assert_eq!(
        diagnostics[0].message,
        "Type '{ x: number; y: number; }' is not assignable to type '{ x: number; }'.\n  Object literal may only specify known properties, and 'y' does not exist in type '{ x: number; }'."
    );
    assert_eq!(only_range(source), (35, 39), "the anchor is `y: 2`");

    // Property type mismatch → 2322 at the property *name* (baseline
    // `obj-wrong-prop-type` anchors at `x`, not at the value).
    let source = "const bad: { x: number } = { x: 'a' };";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0].message,
        "Type 'string' is not assignable to type 'number'."
    );
    assert_eq!(only_range(source), (29, 30), "the anchor is the name `x`");

    // A nested literal repeats the relation against the nested type.
    let source = "const bad: { x: { y: number } } = { x: { y: 1, z: 2 } };";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0].message,
        "Type '{ y: number; z: number; }' is not assignable to type '{ y: number; }'.\n  Object literal may only specify known properties, and 'z' does not exist in type '{ y: number; }'."
    );
    assert_eq!(only_range(source), (47, 51));
}

/// `readonly` leads a member as a modifier in *every* type literal, including
/// the inline annotations that a `type` alias never reaches. A
/// literal that matches the declared member is silent, and the two readings
/// stay distinct: a real mismatch between `{ id: number }` and
/// `{ readonly: number }` is still reported.
#[test]
fn readonly_leading_members_in_inline_type_literals_are_modifiers() {
    // 1. The reported defect: legal, assignment-free code that used to lower
    //    the annotation to `{ readonly: number }` and fabricate a 2322.
    for source in [
        "const c: { readonly id: number } = { id: 1 };",
        "function take(input: { readonly id: number }) {}\ntake({ id: 1 });",
        "function give(): { readonly id: number } { return { id: 1 }; }",
        "const nested: { outer: { readonly id: number } } = { outer: { id: 1 } };",
    ] {
        assert!(check_types(source).is_empty(), "{source}");
    }

    // 2. A member genuinely *named* `readonly` keeps its name, so the literal
    //    that matches it stays silent in the same contexts.
    for source in [
        "const c: { readonly: number } = { readonly: 1 };",
        "const c: { readonly?: number } = {};",
        "const c: { readonly(): void } = { readonly() {} };",
    ] {
        assert!(check_types(source).is_empty(), "{source}");
    }

    // 3. The two readings are not conflated: `readonly` as the member name is
    //    still a mismatch against a type whose member is `id`, and vice versa.
    let diagnostics = check_types("const c: { readonly: number } = { id: 1 };");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].code.number(), 2322);
    assert!(
        diagnostics[0]
            .message
            .ends_with("'id' does not exist in type '{ readonly: number; }'."),
        "{}",
        diagnostics[0].message
    );
    let diagnostics = check_types("const c: { id: number } = { readonly: 1 };");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].code.number(), 2322);
    assert!(
        diagnostics[0]
            .message
            .ends_with("'readonly' does not exist in type '{ id: number; }'."),
        "{}",
        diagnostics[0].message
    );

    // 4. A modifier never weakens the member's own type: the declared `number`
    //    is still enforced.
    let diagnostics = check_types("const c: { readonly id: number } = { id: 'x' };");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].code.number(), 2322);
    assert_eq!(
        diagnostics[0].message,
        "Type 'string' is not assignable to type 'number'."
    );
}

#[test]
fn object_literal_reports_follow_reference_precedence() {
    // 1. A failing property type is the only report for that literal.
    assert_eq!(
        only_range("const bad: { x: number } = { x: 'a', y: 2 };"),
        (29, 30)
    );
    assert_eq!(
        only_range("const bad: { x: number; z: number } = { x: 'a' };"),
        (40, 41)
    );

    // 2. Otherwise the excess report comes first and is emitted once, naming
    //    the first excess property in source order; the missing-property
    //    report is suppressed.
    let source = "const bad: { x: number; y: number } = { z: 1 };";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code.number(), 2322);
    assert!(
        diagnostics[0]
            .message
            .ends_with("'z' does not exist in type '{ x: number; y: number; }'."),
        "{}",
        diagnostics[0].message
    );
    assert_eq!(only_range(source), (40, 44));

    let source = "const bad: { x: number } = { z: 1, y: 2 };";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert!(
        diagnostics[0].message.contains("and 'z' does not exist"),
        "source order decides: {}",
        diagnostics[0].message
    );
}

#[test]
fn missing_properties_use_the_reference_code_and_format() {
    // One property → 2741. An optional property renders `| undefined`.
    let source = "const bad: { x: number; y?: number } = {};";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code.number(), 2741);
    assert_eq!(
        diagnostics[0].message,
        "Property 'x' is missing in type '{}' but required in type '{ x: number; y?: number | undefined; }'."
    );
    assert_eq!(only_range(source), (6, 9));

    // Two to five → 2739, in the target's declaration order.
    let source = "const bad: { z: number; a: number } = {};";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code.number(), 2739);
    assert_eq!(
        diagnostics[0].message,
        "Type '{}' is missing the following properties from type '{ z: number; a: number; }': z, a"
    );

    // Six or more → 2740, abbreviated past four names.
    let source = "const bad: { a: number; b: number; c: number; d: number; e: number; f: number; g: number } = {};";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code.number(), 2740);
    assert_eq!(
        diagnostics[0].message,
        "Type '{}' is missing the following properties from type '{ a: number; b: number; c: number; d: number; e: number; f: number; g: number; }': a, b, c, d, and 3 more."
    );
    assert_eq!(only_range(source), (6, 9));
}

#[test]
fn call_arguments_report_2345_at_the_argument() {
    // Calls are checked where the body is lowered: initializers and nested
    // expressions (module-level expression statements are not lowered yet).
    let source = "function f(x: number) {}\nconst r = f('x');";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0].code,
        DiagnosticCode::TypeArgumentNotAssignable
    );
    assert_eq!(diagnostics[0].code.number(), 2345);
    assert_eq!(
        diagnostics[0].message,
        "Argument of type 'string' is not assignable to parameter of type 'number'."
    );
    assert_eq!(only_range(source), (37, 40), "the anchor is `'x'`");

    // Union parameter types render in source order from the annotation.
    let diagnostics = check_types("function f(v: string | number) {}\nconst r = f(true);");
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code.number(), 2345);
    assert_eq!(
        diagnostics[0].message,
        "Argument of type 'boolean' is not assignable to parameter of type 'string | number'."
    );
}

#[test]
fn call_arity_reports_2554_for_excess_and_missing_arguments() {
    // Too many: one report per excess argument, anchored on it.
    let source = "function f(x: number) {}\nconst r = f(1, 2);";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code, DiagnosticCode::TypeArgumentCount);
    assert_eq!(diagnostics[0].code.number(), 2554);
    assert_eq!(diagnostics[0].message, "Expected 1 arguments, but got 2.");
    assert_eq!(only_range(source), (40, 41), "the anchor is the excess `2`");

    // Too few: the anchor is the whole call. The callee here is reached
    // through a member expression, so this entry also pins the one anchor
    // divergence the stage keeps: the reference narrows a property callee to
    // `m()` while this stage anchors the whole call (the body HIR carries no
    // range for a member's name). A declared function reports the same
    // message at the same whole-call anchor — see
    // `module_level_statements_are_checked_like_a_function_body` and the
    // `fn-too-few-args` allowlist entry.
    let source = "const o = { m: (a: number) => 0 };\nconst r = o.m();";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code.number(), 2554);
    assert_eq!(diagnostics[0].message, "Expected 1 arguments, but got 0.");
    assert_eq!(
        only_range(source),
        (45, 50),
        "the whole call expression (the reference narrows a property callee to `m()`)"
    );
}

#[test]
fn module_level_statements_are_checked_like_a_function_body() {
    // A bare call statement at file scope used to lower nothing at all. The
    // module body is a def of its own now, so the reference's module-level
    // reports appear, anchored where the reference anchors them (oracle cases
    // `fn-param-mismatch`, `fn-too-many-args`, `fn-void-arg-count`).
    let source = "function f(x: number) {}\nf('x');";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].code.number(), 2345);
    assert_eq!(
        diagnostics[0].message,
        "Argument of type 'string' is not assignable to parameter of type 'number'."
    );
    assert_eq!(only_range(source), (27, 30), "the argument `'x'`");

    // One report per excess argument, anchored on the excess argument.
    let source = "function f(x: number) {}\nf(1, 2);";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].code.number(), 2554);
    assert_eq!(diagnostics[0].message, "Expected 1 arguments, but got 2.");
    assert_eq!(only_range(source), (30, 31), "the excess `2`");

    // A top-level annotated declarator is reported *once*: its own def owns
    // it and the module body must not lower it a second time.
    let diagnostics = check_types("let bad: number = 'a';");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].code.number(), 2322);
    assert_eq!(only_range("let bad: number = 'a';"), (4, 7), "the name");

    // Too-few arity on a file-level callee is proved by the declared
    // parameter shape, exactly like the reference: one argument is required,
    // so the whole call is the anchor (`fn-too-few-args` in the oracle
    // allowlist pins the same source against the baseline).
    let source = "function f(x: number) {}\nf();";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].code.number(), 2554);
    assert_eq!(diagnostics[0].message, "Expected 1 arguments, but got 0.");
    assert_eq!(only_range(source), (25, 28), "the whole call `f()`");

    // An `undefined` argument against a *required* parameter is the
    // reference's 2345 (`prim-arg-undefined`); the same argument against an
    // optional or `| undefined` parameter stays silent.
    let source = "function f(x: number) {}\nf(undefined);";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].code.number(), 2345);
    assert_eq!(
        diagnostics[0].message,
        "Argument of type 'undefined' is not assignable to parameter of type 'number'."
    );
    assert_eq!(only_range(source), (27, 36), "the argument `undefined`");
    assert!(codes("function f(x?: number) {}\nf(undefined);").is_empty());
    assert!(codes("function f(x: number | undefined) {}\nf(undefined);").is_empty());
}

#[test]
fn nested_call_statements_lower_in_every_statement_position() {
    // A nested statement that starts with a call parses as one
    // `CallExpression` *layer* node whose single expression child is the call
    // (`syntax::parser::statement`). The layer must lower to that call in
    // every position that holds statements, and the anchor is the argument —
    // each source reports exactly once, which the reference confirms
    // (type_oracle probes, DevEco 26.0.0.821 / TS 4.9.5, 2026-09-19).
    for (source, anchor) in [
        ("function f(x: number) {}\nif (true) { f('y'); }", "'y'"),
        ("function f(x: number) {}\nif (true) f('y');", "'y'"),
        ("function f(x: number) {}\nwhile (false) f('y');", "'y'"),
        ("function f(x: number) {}\ndo f('y'); while (false);", "'y'"),
        ("function f(x: number) {}\nfor (;;) f('y');", "'y'"),
        (
            "function f(x: number) {}\nfor (let i = 0; i < 3; i++) f('y');",
            "'y'",
        ),
        (
            "function f(x: number) {}\nconst xs: number[] = [];\nfor (const x of xs) f('y');",
            "'y'",
        ),
        (
            "function f(x: number) {}\nswitch (1) { case 1: f('y'); break; }",
            "'y'",
        ),
        ("function f(x: number) {}\nouter: f('y');", "'y'"),
        ("function f(x: number) {}\ntry { f('y'); } catch {}", "'y'"),
        // A function's own statements are the node's depth-0 children, not a
        // block, and a statement may end without a semicolon.
        ("function f(x: number) {}\nfunction w() { f('y'); }", "'y'"),
        ("function f(x: number) {}\nfunction w() { f('y') }", "'y'"),
        ("function f(x: number) {}\nf('y')", "'y'"),
    ] {
        assert_eq!(codes(source), vec![2345], "{source}");
        assert_eq!(only_anchor(source), anchor, "{source}");
    }

    // Bodies that follow a head: a `for` body comes after its declared
    // initializer, and a `for`/`for`-`of` body is the *last* statement child,
    // never the initializer declaration.
    for source in [
        "function f(x: number) {}\nfor (let i = 0; i < 1; i++) { f('y'); }",
        "function f(x: number) {}\nfor (const x of [1]) { f('y'); }",
        "function f(x: number) {}\nwhile (false) { f('y'); }",
        "function f(x: number) {}\nwith ({}) { f('y'); }",
    ] {
        assert_eq!(codes(source), vec![2345], "{source}");
        assert_eq!(only_anchor(source), "'y'", "{source}");
    }

    // A call that merely *heads* a statement is an operand: it is lowered
    // once, as the condition, not again as a body.
    let source = "function f(x: number): boolean { return true; }\nif (f('y')) { const z = 1; }";
    assert_eq!(codes(source), vec![2345], "{source}");
    assert_eq!(only_anchor(source), "'y'", "{source}");
    // Same for a `switch` case guard and the head of a loop.
    let source = "function g(x: number): number { return 1; }\nfunction f(x: number) {}\nswitch (1) { case g('a'): f('y'); }";
    assert_eq!(codes(source), vec![2345, 2345], "{source}");
    let source = "function g(x: number): boolean { return true; }\nfunction f(x: number) {}\nwhile (g('a')) { f('y'); }";
    assert_eq!(codes(source), vec![2345, 2345], "{source}");

    // A statement before the first `case` is not a body: the reference
    // reports nothing for it either.
    assert!(codes("function f(x: number) {}\nswitch (1) { f('y'); }").is_empty());
}

#[test]
fn for_head_operands_lower_in_source_order() {
    // A `for` head's operands are its *direct* expression children: a call in
    // the initializer, the condition and the update is a direct child each,
    // while a declared initializer nests its expressions inside the
    // declarator and is therefore not one of them. Every position must lower,
    // in source order, because any of them may hold a call the reference
    // checks — `for (f('a'); f('b'); f('c')) f('d');` is four TS 2345
    // diagnostics in source order (type_oracle probe, DevEco 26.0.0.821 /
    // TS 4.9.5: four diagnostics at 1:7, 1:15, 1:23 and 1:31, one per
    // argument). Before this test the update operand was dropped.
    for source in [
        "function f(x: number) {}\nfor (f('a'); f('b'); f('c')) f('d');",
        "function f(x: number) {}\nfunction w() { for (f('a'); f('b'); f('c')) f('d'); }",
    ] {
        let diagnostics = check_types(source);
        assert_eq!(
            codes(source),
            vec![2345, 2345, 2345, 2345],
            "{source}: {diagnostics:?}"
        );
        let anchors: Vec<&str> = diagnostics
            .iter()
            .map(|diagnostic| {
                &source[diagnostic.range.start().into()..diagnostic.range.end().into()]
            })
            .collect();
        assert_eq!(anchors, vec!["'a'", "'b'", "'c'", "'d'"], "{source}");
    }

    // A declared initializer consumes no operand: the condition and the
    // update are the first two, and a call inside the declarator is checked
    // by its own def as well.
    for (source, anchors) in [
        (
            "function f(x: number) {}\nfor (let i = 0; f('b'); f('c')) f('d');",
            vec!["'b'", "'c'", "'d'"],
        ),
        (
            "function f(x: number) {}\nfor (let i = f('a'); f('b'); f('c')) f('d');",
            vec!["'a'", "'b'", "'c'", "'d'"],
        ),
    ] {
        let diagnostics = check_types(source);
        let got: Vec<&str> = diagnostics
            .iter()
            .map(|diagnostic| {
                &source[diagnostic.range.start().into()..diagnostic.range.end().into()]
            })
            .collect();
        assert_eq!(got, anchors, "{source}: {diagnostics:?}");
    }

    // `for`-`of`/`for`-`in` keep their head/iterable split: with a
    // declaration the iterable is the first operand, without one the binding
    // is.
    for source in [
        "function f(x: number) {}\nfor (const x of [1]) f('a');",
        "function f(x: number) {}\nfor (const k in { a: 1 }) f('a');",
    ] {
        assert_eq!(codes(source), vec![2345], "{source}");
        assert_eq!(only_anchor(source), "'a'", "{source}");
    }
}

/// What the reference does with one source of
/// `module_level_calls_the_stage_cannot_type_stay_silent`, so the pinned
/// silence can be read honestly: only a [`Reference::Reports`] entry is a
/// missing diagnostic.
#[derive(Debug)]
enum Reference {
    /// The reference reports nothing either and the source is valid code:
    /// silence is parity, not a loss.
    Silent,
    /// The reference reports only because the standalone oracle compiles the
    /// source without its project (`./m` does not exist; the oracle program
    /// links no DOM lib, so `console`/`setTimeout` are unresolvable). In a
    /// real project these sources are valid and the reference is silent. The
    /// imported-binding entry is *also* a recorded loss in a resolved project
    /// (N6), which the standalone probe cannot demonstrate directly.
    StandaloneOnly,
    /// The reference reports on this source in a project and this stage does
    /// not: a recorded missing diagnostic.
    Reports,
}

#[test]
fn module_level_calls_the_stage_cannot_type_stay_silent() {
    // Every source below is one whose module-level call this stage
    // deliberately cannot type, and each entry says what the *reference* does
    // with the same source (probed with type_oracle.js, DevEco 26.0.0.821 /
    // TS 4.9.5, 2026-09-19). The distinction is the point: the stage must stay
    // silent on all three classes — a report on any of them is a false
    // positive on code the reference accepts — but only `Reports` is a
    // documented missing diagnostic. Each entry names the stage-side reason,
    // so a later batch that reaches one of them has to delete exactly that
    // entry.
    let mut silent = 0usize;
    let mut standalone = 0usize;
    let mut reported = 0usize;
    for (source, reason, reference) in [
        (
            "import { f } from './m';\nf('y');",
            "an imported binding stays untyped (cross-file typing is N6) — a \
             missing diagnostic once `./m` resolves, which is why the oracle \
             only reports 2792 (module not found)",
            Reference::StandaloneOnly,
        ),
        (
            "function f(x: number) {}\nconsole.log('x');\nsetTimeout(() => {}, 0);",
            "an unknown global resolves to the error sentinel (the oracle's \
             2584/2304 are its missing DOM lib, not the reference rejecting \
             this source)",
            Reference::StandaloneOnly,
        ),
        (
            "class A { m() { return 1; } }\nconst a: A = new A();\na.m(1);",
            "a class-instance member call has no signature (P4.5/P4.7)",
            Reference::Reports,
        ),
        (
            "function f(x: number) {}\n@Component\nstruct P { build() { f('y'); } @Builder b() { f('z'); } }",
            "a struct member body (`build`, a `@Builder` method) is not a def",
            Reference::Reports,
        ),
        (
            "function f(x: number) {}\n@Entry\n@Component\nstruct P { build() { f('y'); } }",
            "a decorated declaration's member bodies own no def",
            Reference::Reports,
        ),
        (
            "function f(x: number) {}\nexport = f('a');",
            "an `ExportAssignment` is not a statement kind, so nothing lowers \
             it (the reference also reports 1203 here)",
            Reference::Reports,
        ),
        (
            "declare function f(x: number): void;",
            "a `declare`-only file has no body to lower (the reference is \
             silent here too — the entry pins that no declaration-only file \
             grows a module body)",
            Reference::Silent,
        ),
        (
            "function f(x: number) {}\nnamespace N { f('y'); }",
            "a `namespace` body owns no def (recorded loss: the reference reports here)",
            Reference::Reports,
        ),
        (
            "function f(x: number) {}\ndeclare module 'm' { f('y'); }",
            "a `declare module` body owns no def (recorded loss: the reference \
             reports 1036 as well)",
            Reference::Reports,
        ),
        (
            "function f(...xs: number[]) {}\nf(1, 2, 3);",
            "a trailing rest parameter absorbs any number of arguments, and \
             the reference accepts this call",
            Reference::Silent,
        ),
    ] {
        assert!(
            check_types(source).is_empty(),
            "{reason} [reference: {reference:?}]: {source}"
        );
        match reference {
            Reference::Silent => silent += 1,
            Reference::StandaloneOnly => standalone += 1,
            Reference::Reports => reported += 1,
        }
    }
    // The classification is part of the pin: a source whose reference
    // behaviour is re-probed differently must be re-classified here, not just
    // re-worded. The two arity entries this test used to carry (a missing
    // required argument, an `undefined` argument) now report exactly like the
    // reference and moved to
    // `module_level_statements_are_checked_like_a_function_body`.
    assert_eq!(
        (silent, standalone, reported),
        (2, 2, 6),
        "module-level silence classes (reference-silent / standalone-only / reported)"
    );
}

/// The recorded loss `function f(x: number) {}\nclass B { n() { f('x'); } }`
/// used to be — "a class *member* body is not a def (P4.5/P4.7)" — is closed by
/// which lowered a class member body into the shared body table so
/// `this` could carry the class reference. Its entry is therefore **deleted**
/// from `module_level_calls_the_stage_cannot_type_stay_silent` (that test's own
/// contract: "a later batch that reaches one of them has to delete exactly that
/// entry"), and the reference's behaviour it had claimed is pinned here
/// instead.
///
/// A `struct` member body is still not a def, and its entry above stays: the
/// body lowering covers class declarations only.
#[test]
fn a_class_member_body_is_checked_like_a_function_body() {
    // The reference reports 2345 inside a method body (type_oracle probe,
    // DevEco 26.0.0.821 / TS 4.9.5 strict): a method body is a body.
    let source = "function f(x: number) {}\nclass B { n() { f('x'); } }";
    assert_eq!(codes(source), vec![2345], "{source}");
    assert_eq!(only_anchor(source), "'x'", "{source}");
    assert_eq!(
        check_types(source)[0].message,
        "Argument of type 'string' is not assignable to parameter of type 'number'."
    );
    // The same call with a matching argument is silent, so the body is checked
    // rather than merely scanned.
    assert!(codes("function f(x: number) {}\nclass B { n() { f(1); } }").is_empty());
    // A method body is a def of its own: the class's other members and the
    // module body keep their own answers.
    let source = "function f(x: number) {}\nclass B { n() { f('x'); } m() { return 1; } }";
    assert_eq!(codes(source), vec![2345], "{source}");
    assert_eq!(only_anchor(source), "'x'", "{source}");
}

#[test]
fn optional_and_rest_parameters_are_checked_from_the_declared_shape() {
    // The declared parameter shape reaches the type core now, so every
    // assertion below is the reference's own behaviour (type_oracle probes,
    // DevEco 26.0.0.821 / TS 4.9.5 strict, 2026-09-20), not a skip.
    //
    // `?` and a default initializer both make the parameter omittable.
    assert!(codes("function f(x?: number) {}\nconst r = f();").is_empty());
    assert!(codes("function f(x: number = 0) {}\nconst r = f();").is_empty());
    assert!(codes("function f(a: number, b: number = 0) {}\nconst r = f(1);").is_empty());
    // `undefined` is what an omitted argument is: legal for an optional or
    // `| undefined` parameter, the reference's 2345 for a required one.
    assert!(codes("function f(x?: number) {}\nconst r = f(undefined);").is_empty());
    assert!(codes("function f(x: number = 0) {}\nconst r = f(undefined);").is_empty());
    assert!(codes("function f(x: number | undefined) {}\nconst r = f(undefined);").is_empty());
    assert_eq!(
        codes("function f(x: number) {}\nconst r = f(undefined);"),
        vec![2345]
    );

    // A trailing rest parameter absorbs every argument from its position, and
    // each of them is related to the *element* type — the message the
    // reference prints (`parameter of type 'number'`, not `'number[]'`), and
    // the `fn-rest-arg-mismatch` oracle case.
    assert!(codes("function f(...xs: number[]) {}\nconst r = f();").is_empty());
    assert!(codes("function f(...xs: number[]) {}\nconst r = f(1, 2, 3);").is_empty());
    let source = "function f(...xs: number[]) {}\nf(1, 'a');";
    assert_eq!(codes(source), vec![2345]);
    assert_eq!(only_anchor(source), "'a'");
    assert_eq!(
        check_types(source)[0].message,
        "Argument of type 'string' is not assignable to parameter of type 'number'."
    );

    // Too few for the fixed prefix of a rest signature is the reference's
    // "at least" wording (2555), which exists precisely because a rest
    // parameter leaves the upper bound open.
    let source = "function f(a: number, ...xs: number[]) {}\nf();";
    assert_eq!(codes(source), vec![2555]);
    assert_eq!(only_range(source), (42, 45), "the whole call `f()`");
    assert_eq!(
        check_types(source)[0].message,
        "Expected at least 1 arguments, but got 0."
    );

    // A plain array parameter is no longer mistaken for a rest parameter: its
    // arity is exact and its argument is related to the array type.
    let source = "function f(xs: number[]) {}\nf(1, 2);";
    assert_eq!(codes(source), vec![2554]);
    assert_eq!(only_range(source), (33, 34), "the excess `2`");
    assert_eq!(
        check_types(source)[0].message,
        "Expected 1 arguments, but got 2."
    );
    let source = "function f(xs: number[]) {}\nf('a');";
    assert_eq!(codes(source), vec![2345]);
    assert_eq!(
        check_types(source)[0].message,
        "Argument of type 'string' is not assignable to parameter of type 'number[]'."
    );

    // A count that fails short-circuits the argument relations (the reference
    // reports the count alone: `f(() => 'x', 1)` is one 2554, and
    // `f('x', 'y')` against two `number` parameters reports `'x'` only).
    let source = "function f(a: () => number) {}\nf(() => 'x', 1);";
    assert_eq!(codes(source), vec![2554]);
    assert_eq!(only_anchor(source), "1", "the excess argument");
    let source = "function f(a: number, b: number) {}\nf('x', 'y');";
    assert_eq!(codes(source), vec![2345]);
    assert_eq!(only_anchor(source), "'x'", "the first failing argument");
    let source = "function f(a: number) {}\nf(1, 2, 3);";
    assert_eq!(codes(source), vec![2554]);
    assert_eq!(
        only_anchor(source),
        "2, 3",
        "the excess arguments as one span"
    );
}

#[test]
fn a_nested_calls_report_does_not_suppress_the_outer_relation() {
    // A nested call's own diagnostic is not the enclosing argument's
    // relation, so it must not stop the argument list: the reference relates
    // the call's declared type to the parameter, and `h()` returns `number`,
    // so the relation succeeds and the *later* argument's mismatch is still
    // reported (type_oracle probes, DevEco 26.0.0.821 / TS 4.9.5 strict).
    let source = "function h(a: number): number { return a; }\nfunction f(b: number, c: number) {}\nf(h(), 'x');";
    assert_eq!(codes(source), vec![2554, 2345]);
    let diagnostics = check_types(source);
    assert_eq!(diagnostics[0].message, "Expected 1 arguments, but got 0.");
    assert_eq!(
        diagnostics[1].message,
        "Argument of type 'string' is not assignable to parameter of type 'number'."
    );
    assert_eq!(
        &source[diagnostics[1].range.start().into()..diagnostics[1].range.end().into()],
        "'x'"
    );

    // With a `void` return the argument's own relation fails too: the
    // reference reports the 2345 on `h()` *and* the nested 2554, and the
    // failing relation suppresses the later argument. The stage is
    // traversal-ordered (its contract) while the reference sorts by code at
    // an equal start, so this pin uses the finalized pipeline order.
    let source = "function h(_a: number) {}\nfunction f(_b: number, _c: number) {}\nf(h(), 'x');";
    let anchors: Vec<(u32, &str)> = pipeline_diagnostics("arkts", source)
        .iter()
        .map(|diagnostic| {
            (
                diagnostic.code.number(),
                &source[diagnostic.range.start().into()..diagnostic.range.end().into()],
            )
        })
        .collect();
    assert_eq!(anchors, vec![(2345, "h()"), (2554, "h()")]);

    // A contextual relation failure stays terminal: an array element error is
    // the literal's relation failing, so the reference reports it alone.
    let source = "function f(a: number[], b: number) {}\nf([1, 'x'], 'b');";
    assert_eq!(codes(source), vec![2322]);
    assert_eq!(only_anchor(source), "'x'");
}

#[test]
fn local_callables_get_the_same_arity_and_argument_rules() {
    // The checker decides by the parameter shape, not by where the callee was
    // declared: an arrow, a function expression, or a nested function
    // declaration inside a body follows the same rules as a file-level
    // function (type_oracle probes, DevEco 26.0.0.821 / TS 4.9.5 strict).
    for source in [
        "function outer(): number { const f = (a: number, b: number = 0): number => a + b; return f(1); }",
        "function outer(): number { const f = (a: number, b?: number): number => a + b; return f(1); }",
        "function outer(): number { const g = function (a: number, b: number = 0): number { return a + b; }; return g(1); }",
        "function outer(): number { function g(a: number, b?: number): number { return a + b; } return g(1); }",
        "function outer() { const f = (x?: number): void => {}; f(); }",
        "function outer() { const f = (x?: number): void => {}; f(undefined); }",
        "function outer() { const f = (...xs: number[]) => xs; return f(1, 2, 3); }",
    ] {
        assert!(codes(source).is_empty(), "{source}");
    }

    // The same locals report exactly like file-level callees.
    let source = "function outer() { const f = (a: number, b: number) => a + b; return f(1); }";
    assert_eq!(codes(source), vec![2554]);
    assert_eq!(
        check_types(source)[0].message,
        "Expected 2 arguments, but got 1."
    );
    assert_eq!(only_anchor(source), "f(1)");
    let source = "function outer() { const f = (x: number) => x; return f(undefined); }";
    assert_eq!(codes(source), vec![2345]);
    assert_eq!(only_anchor(source), "undefined");
    let source = "function outer() { const f = (...xs: number[]) => xs; return f(1, 'a'); }";
    assert_eq!(codes(source), vec![2345]);
    assert_eq!(only_anchor(source), "'a'");
    assert_eq!(
        check_types(source)[0].message,
        "Argument of type 'string' is not assignable to parameter of type 'number'."
    );
}

#[test]
fn rest_markers_in_function_type_annotations_are_modelled() {
    // A `...` marker inside a *function type* annotation reaches the type
    // core, so a value of that annotated type follows the reference's arity
    // and element-type rules (type_oracle probes, DevEco 26.0.0.821 /
    // TS 4.9.5 strict). Before that marker was lowered, every call through
    // such an annotation treated the rest parameter as one required array
    // parameter — a fabricated 2554 on valid code
    // (`{ cb(); }` against `(...xs: number[]) => void`) and a wrong message
    // on the mismatch that does exist.
    assert!(codes("function log(cb: (...xs: number[]) => void) { cb(); }").is_empty());
    assert!(codes("function log(cb: (...xs: number[]) => void) { cb(1, 2); }").is_empty());
    assert!(
        codes("const f: (...xs: number[]) => void = (...xs: number[]) => {};\nf();").is_empty()
    );

    // The element type is what an argument is related to, and the message
    // prints it (`parameter of type 'number'`, not `'number[]'`).
    let source = "function log(cb: (...xs: number[]) => void) { cb('a'); }";
    assert_eq!(codes(source), vec![2345]);
    assert_eq!(only_anchor(source), "'a'");
    assert_eq!(
        check_types(source)[0].message,
        "Argument of type 'string' is not assignable to parameter of type 'number'."
    );

    // A fixed head before the rest marker keeps the reference's "at least"
    // wording, at the reference's whole-call anchor.
    let source = "function log(cb: (a: number, ...xs: number[]) => void) { cb(); }";
    assert_eq!(codes(source), vec![2555]);
    assert_eq!(
        check_types(source)[0].message,
        "Expected at least 1 arguments, but got 0."
    );

    // Declaration-side sources that the reference accepts stay silent.
    for source in [
        "const bad: (a: number) => void = (a: number, ...xs: number[]) => {};",
        "type F = (a: number, ...xs: number[]) => void;\nconst f: F = (a: number): void => {};",
    ] {
        assert!(codes(source).is_empty(), "{source}");
    }
}

#[test]
fn type_literal_method_arity_is_not_off_by_one() {
    // `annotation_params` used to collect every `TypeAnnotation` child of a
    // method signature, including the return type, so a method was one
    // parameter too large and `o.m(1)` on `{ m(a: number): void }` was a
    // fabricated 2554 (the reference is silent; a type_oracle probe, DevEco
    // 26.0.0.821 / TS 4.9.5 strict). Only the annotations between the
    // parameter list's parens are parameters now.
    for source in [
        "const o: { m(a: number): void } = { m(a: number) {} };\no.m(1);",
        "const o: { m(): void } = { m() {} };\no.m();",
        "const o: { m(a: number, ...xs: string[]): void } = { m(a: number) {} };\no.m(1);",
        "const o: { m(a: number, ...xs: string[]): void } = { m(a: number) {} };\no.m(1, 'x');",
    ] {
        assert!(codes(source).is_empty(), "{source}");
    }

    // The arity that does fail reports the reference's count and message; the
    // anchor keeps the documented member-callee divergence (the reference
    // narrows `o.m()` to `m()`, which the body HIR has no range for).
    let source = "const o: { m(a: number): void } = { m(a: number) {} };\no.m();";
    assert_eq!(codes(source), vec![2554]);
    assert_eq!(only_anchor(source), "o.m()");
    assert_eq!(
        check_types(source)[0].message,
        "Expected 1 arguments, but got 0."
    );
    let source = "const o: { m(a: number): void } = { m(a: number) {} };\no.m(1, 2);";
    assert_eq!(codes(source), vec![2554]);
    assert_eq!(only_anchor(source), "2");
    assert_eq!(
        check_types(source)[0].message,
        "Expected 1 arguments, but got 2."
    );

    // A rest parameter in a method signature keeps the reference's "at least"
    // wording and its element type.
    let source = "const o: { m(a: number, ...xs: string[]): void } = { m(a: number) {} };\no.m();";
    assert_eq!(codes(source), vec![2555]);
    assert_eq!(
        check_types(source)[0].message,
        "Expected at least 1 arguments, but got 0."
    );
}

#[test]
fn function_signature_messages_spell_parameter_descriptions() {
    // the reference spells each function type's declared
    // parameter names (`(a: number) => void`), which the type core erases.
    // The relation carries the declaration's names into the message; the
    // published text is the reference's first line (its `Types of
    // parameters ...` elaboration is not reproduced, see the module docs).
    assert_eq!(
        described("const f: (a?: number) => void = (a: number) => {};"),
        vec![
            "2322 0:6..0:7 Type '(a: number) => void' is not assignable to type '(a?: number | undefined) => void'."
                .to_string()
        ]
    );
    // The other direction is legal and stays silent.
    assert!(codes("const f: (a: number) => void = (a?: number) => {};").is_empty());
    // Each side keeps its own declared name.
    assert_eq!(
        described("const f: (a?: number) => void = (b: number) => {};"),
        vec![
            "2322 0:6..0:7 Type '(b: number) => void' is not assignable to type '(a?: number | undefined) => void'."
                .to_string()
        ]
    );
    // Several parameters keep their own names and optional markers.
    assert_eq!(
        described("const f: (a: number, b?: string) => void = (a: number, b: string) => {};"),
        vec![
            "2322 0:6..0:7 Type '(a: number, b: string) => void' is not assignable to type '(a: number, b?: string | undefined) => void'."
                .to_string()
        ]
    );
    // A parameter-type mismatch uses the same path — the silent
    // `fn-arrow-param-annot-mismatch` boundary left behind.
    assert_eq!(
        described("const f: (x: number) => number = (x: string) => 0;"),
        vec![
            "2322 0:6..0:7 Type '(x: string) => number' is not assignable to type '(x: number) => number'."
                .to_string()
        ]
    );
    // A function declaration read has no annotation this stage reads and no
    // same-body initializer origin, so the positional description is spelled
    // instead of guessing.
    assert_eq!(
        described("function g(a: number) {}\nconst f: (a?: number) => void = g;"),
        vec![
            "2322 1:6..1:7 Type '(第 1 个参数: number) => void' is not assignable to type '(a?: number | undefined) => void'."
                .to_string()
        ]
    );
    // Unicode names survive, and a CRLF file keeps the same UTF-16 range.
    assert_eq!(
        described("const f: (参数?: number) => void = (参数: number) => {};"),
        vec![
            "2322 0:6..0:7 Type '(参数: number) => void' is not assignable to type '(参数?: number | undefined) => void'."
                .to_string()
        ]
    );
    assert_eq!(
        described("const f: (a?: number) => void = (a: number) => {};\r\n"),
        vec![
            "2322 0:6..0:7 Type '(a: number) => void' is not assignable to type '(a?: number | undefined) => void'."
                .to_string()
        ]
    );
    // A signature without parameters has a faithful canonical rendering, so
    // a target that names one is still reported (`Type 'number' is not
    // assignable to type '() => number'.`, TS 4.9.5 at 6..9).
    assert_eq!(codes("const bad: () => number = 1;"), vec![2322]);
    assert_eq!(
        check_types("const bad: () => number = 1;")[0].message,
        "Type 'number' is not assignable to type '() => number'."
    );
    // The target alone can be a parameterized signature: `1` against
    // `(a: number) => void` reports `number` against the spelled target.
    assert_eq!(
        described("const bad: (a: number) => void = 1;"),
        vec![
            "2322 0:6..0:9 Type 'number' is not assignable to type '(a: number) => void'."
                .to_string()
        ]
    );
    // A `...` target slot does not hide a rest element mismatch: the
    // reference reports when an extra required source parameter does not fit
    // the element type.
    assert_eq!(
        described("const f: (...xs: string[]) => void = (a: number) => {};"),
        vec![
            "2322 0:6..0:7 Type '(a: number) => void' is not assignable to type '(...xs: string[]) => void'."
                .to_string()
        ]
    );
    assert_eq!(
        described("const f: (a: number, ...xs: number[]) => void = (a: number, b: string) => {};"),
        vec![
            "2322 0:6..0:7 Type '(a: number, b: string) => void' is not assignable to type '(a: number, ...xs: number[]) => void'."
                .to_string()
        ]
    );
    assert_eq!(
        described("const f: (a?: number, ...xs: string[]) => void = (a: number) => {};"),
        vec![
            "2322 0:6..0:7 Type '(a: number) => void' is not assignable to type '(a?: number | undefined, ...xs: string[]) => void'."
                .to_string()
        ]
    );
}

#[test]
fn function_signature_names_follow_the_binding_declaration() {
    // A read of an annotated binding is the annotation's type, not the
    // initializer's, so the annotation owns the spelling even when the
    // initializer wrote different names.
    assert_eq!(
        described(
            "function outer() {\n  let g: (a: number) => void = (first: number) => {};\n  const f: (a?: number) => void = g;\n}"
        ),
        vec![
            "2322 2:8..2:9 Type '(a: number) => void' is not assignable to type '(a?: number | undefined) => void'."
                .to_string()
        ]
    );
    // Without an annotation the same-body initializer is the only proof.
    assert_eq!(
        described(
            "function outer() {\n  const g = (first: number) => {};\n  const f: (a?: number) => void = g;\n}"
        ),
        vec![
            "2322 2:8..2:9 Type '(first: number) => void' is not assignable to type '(a?: number | undefined) => void'."
                .to_string()
        ]
    );
    // A reassigned annotated binding still observes its declared type.
    assert_eq!(
        described(
            "function outer() {\n  let g: (a: number) => void = (first: number) => {};\n  g = (second: number) => {};\n  const f: (a?: number) => void = g;\n}"
        ),
        vec![
            "2322 3:8..3:9 Type '(a: number) => void' is not assignable to type '(a?: number | undefined) => void'."
                .to_string()
        ]
    );
    // A parameter's annotation is a declaration too.
    assert_eq!(
        described(
            "function h(cb: (x: number) => void) {\n  const f: (a?: number) => void = cb;\n}"
        ),
        vec![
            "2322 1:8..1:9 Type '(x: number) => void' is not assignable to type '(a?: number | undefined) => void'."
                .to_string()
        ]
    );
}

#[test]
fn function_signature_messages_that_cannot_be_proven_stay_silent() {
    for source in [
        // Default parameters and a rest source against an optional target
        // are accepted (or a pre-existing missing diagnostic), not errors.
        "const f: (a?: number) => void = (a = 1) => {};",
        "const f: (a: number) => void = (a = 1) => {};",
        "const f: (a?: number) => void = (...xs: number[]) => {};",
        // 's required-parameter rule treats a `...` target slot as
        // omittable, which is stricter than TS 4.9 when the rest element
        // accepts every extra required source parameter; those shapes keep
        // the relation but withhold the report rather than fabricate one.
        "const f: (...xs: number[]) => void = (a: number) => {};",
        "const f: (a: number, ...xs: string[]) => void = (a: number, b: string) => {};",
        // An unresolved type parameter has no faithful rendering.
        "function wrap<T>(v: T) { const f: (a?: T) => void = (a: T) => {}; }",
        // A method signature spells `m(): void`, not a function-typed
        // property, so the object type stays unrenderable.
        "const o: { m(a?: number): void } = { m(a: number) {} };",
        // A nested function type would need the same description recursively.
        "const f: (a: (x: number) => void) => void = (a: (x: string) => void) => {};",
        // The argument (2345) relation keeps its pre- boundary.
        "function f(cb: (v: number) => void) {}\nconst r = f((v: string) => {});",
        "function f(cb: (a: number) => void) {}\nf((a: number, b: number) => {});",
    ] {
        assert!(codes(source).is_empty(), "{source}");
    }
}

// --- explicit and inferred type arguments (P4.5a) ------------------------

// divergence: same signature as arkts_lsp_test_support::answers::described, but the body means something the shared one must not.
/// The `code line:char..line:char message` of every diagnostic `source`
/// produces, so a test can pin code, UTF-16 anchor and message at once.
fn described(source: &str) -> Vec<String> {
    check_types(source)
        .iter()
        .map(|diagnostic| {
            let (start, end) = utf16_range(
                source,
                diagnostic.range.start().into(),
                diagnostic.range.end().into(),
            );
            format!(
                "{} {}:{}..{}:{} {}",
                diagnostic.code.number(),
                start.0,
                start.1,
                end.0,
                end.1,
                diagnostic.message
            )
        })
        .collect()
}

/// Every expectation below was probed against DevEco 26.0.0.821 / TS 4.9.5
/// strict through `tests/reference/types/type_oracle.js` before it was written down.
#[test]
fn explicit_type_arguments_instantiate_the_callee_signature() {
    // The return type is the instantiated one, so the declarator relation
    // sees `number` where the source wrote `T` (`fn-generic-explicit-mismatch`
    // in the checker oracle).
    assert_eq!(
        described("function id<T>(x: T): T { return x; }\nconst bad: string = id<number>(1);"),
        vec!["2322 1:6..1:9 Type 'number' is not assignable to type 'string'.".to_string()]
    );
    assert!(
        codes("function id<T>(x: T): T { return x; }\nconst n: number = id<number>(1);").is_empty()
    );
    // The *argument* relation reads the instantiated parameter, and the
    // message spells it (`parameter of type 'number'`, never `'T'`).
    assert_eq!(
        described("function id<T>(x: T): T { return x; }\nid<number>('a');"),
        vec![
            "2345 1:11..1:14 Argument of type 'string' is not assignable to parameter of type 'number'."
                .to_string()
        ]
    );
    // Several parameters bind positionally, and each keeps its own position.
    assert_eq!(
        described(
            "function pair<A, B>(a: A, b: B): A { return a; }\n\
             const bad: string = pair<number, string>(1, 'x');"
        ),
        vec!["2322 1:6..1:9 Type 'number' is not assignable to type 'string'.".to_string()]
    );
    assert_eq!(
        described(
            "function pair<A, B>(a: A, b: B): B { return b; }\n\
             pair<number, string>(1, 2);"
        ),
        vec![
            "2345 1:24..1:25 Argument of type 'number' is not assignable to parameter of type 'string'."
                .to_string()
        ]
    );
    // A parenthesized callee is the same callee.
    assert_eq!(
        codes("function id<T>(x: T): T { return x; }\nconst bad: string = (id)<number>(1);"),
        vec![2322]
    );
    // The callee's own body keeps its declared (uninstantiated) signature:
    // `return x` relates `T` to `T`, so the declarations themselves stay
    // silent.
    assert!(codes("function id<T>(x: T): T { return x; }").is_empty());
}

#[test]
fn type_arguments_reach_local_callables_function_values_and_members() {
    // A local generic arrow.
    assert_eq!(
        described("const id = <T>(x: T): T => x;\nconst bad: string = id<number>(1);"),
        vec!["2322 1:6..1:9 Type 'number' is not assignable to type 'string'.".to_string()]
    );
    // A callable declared in a nested scope.
    assert_eq!(
        described(
            "function outer(): void {\n  const id = <T>(x: T): T => x;\n  \
             const bad: string = id<number>(1);\n}"
        ),
        vec!["2322 2:8..2:11 Type 'number' is not assignable to type 'string'.".to_string()]
    );
    // A function-typed *value*: the binding carries the generic signature, and
    // the type arguments instantiate it through the alias.
    assert_eq!(
        described(
            "function id<T>(x: T): T { return x; }\nconst g = id;\n\
             const bad: string = g<number>(1);"
        ),
        vec!["2322 2:6..2:9 Type 'number' is not assignable to type 'string'.".to_string()]
    );
    // A member call whose receiver is an object literal holding the callable.
    assert_eq!(
        described(
            "function id<T>(x: T): T { return x; }\nconst o = { m: id };\n\
             const bad: string = o.m<number>(1);"
        ),
        vec!["2322 2:6..2:9 Type 'number' is not assignable to type 'string'.".to_string()]
    );
}

#[test]
fn compound_type_arguments_are_instantiated() {
    // `T[]`, a tuple, an object literal, and a parameter-less function type
    // all render faithfully, so the report is the reference's.
    for (source, want) in [
        (
            "function id<T>(x: T): T { return x; }\nconst bad: string = id<number[]>([1]);",
            "2322 1:6..1:9 Type 'number[]' is not assignable to type 'string'.",
        ),
        (
            "function id<T>(x: T): T { return x; }\nconst bad: string = id<[number, string]>([1, 'a']);",
            "2322 1:6..1:9 Type '[number, string]' is not assignable to type 'string'.",
        ),
        (
            "function id<T>(x: T): T { return x; }\nconst bad: string = id<{ a: number }>({ a: 1 });",
            "2322 1:6..1:9 Type '{ a: number; }' is not assignable to type 'string'.",
        ),
        (
            "function id<T>(x: T): T { return x; }\nconst bad: string = id<() => number>(() => 1);",
            "2322 1:6..1:9 Type '() => number' is not assignable to type 'string'.",
        ),
    ] {
        assert_eq!(described(source), vec![want.to_string()], "{source}");
    }
    // A union type argument is a target like any other; the source's member
    // order is what the reference prints (probed for both spellings — TS
    // canonicalizes to `string | number`, so only this one is byte-exact).
    assert_eq!(
        described("function take<T>(x: T): void {}\ntake<string | number>(true);"),
        vec![
            "2345 1:22..1:26 Argument of type 'boolean' is not assignable to parameter of type 'string | number'."
                .to_string()
        ]
    );
    assert!(codes("function take<T>(x: T): void {}\ntake<number>(1);").is_empty());
}

#[test]
fn type_argument_counts_and_constraints_follow_the_declaration() {
    // Too many / too few / none declared: one 2558 anchored on the
    // type-argument *list* (first argument start to last argument end).
    assert_eq!(
        described("function id<T>(x: T): T { return x; }\nid<number, string>(1);"),
        vec!["2558 1:3..1:17 Expected 1 type arguments, but got 2.".to_string()]
    );
    assert_eq!(
        described("function pair<A, B>(a: A, b: B): A { return a; }\npair<number>(1, 2);"),
        vec!["2558 1:5..1:11 Expected 2 type arguments, but got 1.".to_string()]
    );
    assert_eq!(
        described("function plain(x: number): number { return x; }\nplain<number>(1);"),
        vec!["2558 1:6..1:12 Expected 0 type arguments, but got 1.".to_string()]
    );
    // A wrong count suppresses the call's arity and its argument relations
    // (`id<number, string>('a')` is its 2558 alone), while the call's own
    // type still resolves for the enclosing relation.
    assert_eq!(
        described("function id<T>(x: T): T { return x; }\nid<number, string>();"),
        vec!["2558 1:3..1:17 Expected 1 type arguments, but got 2.".to_string()]
    );
    // Both reports survive, though this stage emits them in traversal order
    // and the reference baseline is start-offset sorted (the pipeline's
    // `finalize` restores that order), so the pair is asserted as a set.
    let mut both =
        codes("function id<T>(x: T): T { return x; }\nconst bad: string = id<number, string>(1);");
    both.sort_unstable();
    assert_eq!(both, vec![2322, 2558]);
    // A violated `extends` clause is 2344 on the offending *type argument*,
    // and only the first violation is reported.
    assert_eq!(
        described("function f<T extends number>(x: T): T { return x; }\nf<string>(1);"),
        vec!["2344 1:2..1:8 Type 'string' does not satisfy the constraint 'number'.".to_string()]
    );
    assert_eq!(
        described(
            "function f<A extends number, B extends string>(a: A, b: B): A { return a; }\n\
             f<string, number>('a', 1);"
        ),
        vec!["2344 1:2..1:8 Type 'string' does not satisfy the constraint 'number'.".to_string()]
    );
    assert_eq!(
        described(
            "function f<A extends number, B extends string>(a: A, b: B): A { return a; }\n\
             f<number, number>(1, 1);"
        ),
        vec!["2344 1:10..1:16 Type 'number' does not satisfy the constraint 'string'.".to_string()]
    );
    // Like a wrong count, a violated constraint suppresses the argument
    // relations; unlike one, it only surfaces once the arity fits.
    assert_eq!(
        described("function f<T extends number>(x: T): T { return x; }\nf<string>('a');"),
        vec!["2344 1:2..1:8 Type 'string' does not satisfy the constraint 'number'.".to_string()]
    );
    assert_eq!(
        described("function f<T extends number>(x: T): T { return x; }\nf<string>();"),
        vec!["2554 1:0..1:11 Expected 1 arguments, but got 0.".to_string()]
    );
    // A satisfied constraint changes nothing.
    assert!(
        codes(
            "function f<T extends number>(x: T): T { return x; }\nconst n: number = f<number>(1);"
        )
        .is_empty()
    );
}

/// A same-scope overloaded `function` keeps the type-argument reports of the
/// single-signature path.
///
/// Overload *selection* (, ) answers the call's type; the explicit
/// type-argument bookkeeping is a separate input, and the 2558 / 2344 reports
/// are read off it alone. A call that resolves to an overload group therefore
/// still has to carry the declared type parameters and the written argument
/// list, exactly as the pre- ordering recorded them — selecting a candidate
/// must not swallow the reports.
///
/// Each source below is the bodyless-signature group plus its implementation,
/// so `module_overload_group` forms a two-candidate group and the checker
/// resolves the callee to the implementation signature
/// (`function_overload_group` follows the same name).
#[test]
fn overloaded_callee_keeps_type_argument_reports() {
    // 2558: the group's first bodyless signature declares one type parameter,
    // the call writes two.
    assert_eq!(
        described(
            "function id<T>(x: T): T;\n\
             function id<T, U>(x: T, y: U): T;\n\
             function id(x: any, y?: any): any { return x; }\n\
             id<number, string>(1);"
        ),
        vec!["2558 3:3..3:17 Expected 1 type arguments, but got 2.".to_string()]
    );
    // 2558 in the other direction, and against a group that declares none at
    // all, so the boundary is the group and not only the over-supply.
    assert_eq!(
        described(
            "function pair<A, B>(a: A, b: B): A;\n\
             function pair(a: any, b?: any): any { return a; }\n\
             pair<number>(1, 2);"
        ),
        vec!["2558 2:5..2:11 Expected 2 type arguments, but got 1.".to_string()]
    );
    // 2344: the declared `extends` clause of the group's resolved signature
    // still binds the written type argument, so a violation is reported on it.
    assert_eq!(
        described(
            "function f<T extends number>(x: T): T;\n\
             function f<T, U>(x: T, y: U): T;\n\
             function f(x: any, y?: any): any { return x; }\n\
             f<string>(1);"
        ),
        vec!["2344 3:2..3:8 Type 'string' does not satisfy the constraint 'number'.".to_string()]
    );
    // A satisfied list stays silent on both axes: the group must not invent a
    // count or a constraint report the single-signature path would not make.
    assert!(
        codes(
            "function id<T>(x: T): T;\n\
             function id<T, U>(x: T, y: U): T;\n\
             function id(x: any, y?: any): any { return x; }\n\
             const n: number = id<number>(1);"
        )
        .is_empty()
    );
    assert!(
        codes(
            "function f<T extends number>(x: T): T;\n\
             function f<T, U>(x: T, y: U): T;\n\
             function f(x: any, y?: any): any { return x; }\n\
             const n: number = f<number>(1);"
        )
        .is_empty()
    );
    // A call with no written list never reports: the reference infers there,
    // so there is no list to relate against the declaration.
    assert!(
        codes(
            "function id<T>(x: T): T;\n\
             function id<T, U>(x: T, y: U): T;\n\
             function id(x: any, y?: any): any { return x; }\n\
             id(1);"
        )
        .is_empty()
    );
}

/// The silence this test pins is also the pre-P4.5a behavior, so it passes on
/// the pre-fix revision as well: what it proves is the *guard*, not the fix —
/// a count report must stay tied to a declaration this stage actually read.
#[test]
fn type_argument_reports_need_a_reachable_declaration() {
    // Every source below is one the reference *does* report on, and this
    // stage stays silent rather than inventing a count: the callee's
    // declaration is not modelled (`analysis::ty::diagnostics` module docs
    // record each as a loss).
    for source in [
        // A class method has no signature this stage reaches.
        "class C { pick<T>(xs: T[], i: number): T { return xs[i]; } }\n\
         const c = new C();\nc.pick<number, string>([1], 0);",
        // A value whose type comes from a function-type annotation: the
        // annotation's own type-parameter list is not lowered, so the count
        // is unknown (`const f: (x: number) => number = …; f<number>(1);` is
        // the reference's 2558).
        "const f: (x: number) => number = (x) => x;\nf<number>(1);",
        // A callee that is a parameter of the enclosing function.
        "function h(cb: (x: number) => number): void { cb<number>(1); }",
    ] {
        assert!(codes(source).is_empty(), "{source}");
    }
    // An **object-literal method** used to be in the silent list above: the
    // member was lowered from tokens, so it declared no type-parameter list and
    // the count was unknown. It is a structured member node now, so the
    // declaration is reachable and the reference's own 2558 is reported.
    assert_eq!(
        codes("const o = { m<T>(x: T): T { return x; } };\no.m<number, string>(1);"),
        vec![2558],
        "the reference reports the method's declared count"
    );
    // A **generic class** used as a `new` callee was in the silent list above
    // for the same reason on the other side: the HIR carried no
    // construct-site type-argument list, so `new Box<number, string>()` had
    // nothing to relate. [`Expr::New`] carries its own list now,
    // and the class's declared parameters are lowered beside its constructor
    // signatures, so the reference's 2558 is reported here too.
    //
    // [`Expr::New`]: arkts_lsp::analysis::body::Expr::New
    assert_eq!(
        codes("class Box<T> { v?: T; }\nnew Box<number, string>();"),
        vec![2558],
        "the reference reports the class's declared count"
    );
}

#[test]
fn inferred_type_arguments_instantiate_the_callee_signature() {
    // The stretch of P4.5a: with no explicit list the type parameters come
    // from the arguments, so the call's type is the instantiated one.
    assert_eq!(
        described("function id<T>(x: T): T { return x; }\nconst bad: string = id(1);"),
        vec!["2322 1:6..1:9 Type 'number' is not assignable to type 'string'.".to_string()]
    );
    assert!(codes("function id<T>(x: T): T { return x; }\nconst n: number = id(1);").is_empty());
    // Inference through `T[]`.
    assert_eq!(
        described(
            "function first<T>(xs: T[]): T { return xs[0]; }\nconst bad: string = first([1, 2]);"
        ),
        vec!["2322 1:6..1:9 Type 'number' is not assignable to type 'string'.".to_string()]
    );
    // A fresh literal is inferred as its literal type, and the message rule
    // widens it towards the target exactly like the reference.
    assert_eq!(
        described("function id<T>(x: T): T { return x; }\nconst bad: 1 = id(2);"),
        vec!["2322 1:6..1:9 Type '2' is not assignable to type '1'.".to_string()]
    );
    // A type argument that violates its constraint falls back to the
    // constraint, which is the parameter the reference reports against
    // (`gen-constraint-primitive-violated`, `gen-constraint-violated`).
    assert_eq!(
        described("function f<T extends string>(x: T): T { return x; }\nf(1);"),
        vec![
            "2345 1:2..1:3 Argument of type 'number' is not assignable to parameter of type 'string'."
                .to_string()
        ]
    );
    assert_eq!(
        described(
            "function len<T extends { length: number }>(x: T): number { return x.length; }\nlen(3);"
        ),
        vec![
            "2345 1:4..1:5 Argument of type 'number' is not assignable to parameter of type '{ length: number; }'."
                .to_string()
        ]
    );
    // Only the parameters whose type was instantiated lose their annotation:
    // an untouched parameter keeps the source's own spelling.
    assert_eq!(
        described("function f<T>(x: T, y: 'a' | 'b'): void {}\nf(1, 'c');"),
        vec![
            "2345 1:5..1:8 Argument of type '\"c\"' is not assignable to parameter of type '\"a\" | \"b\"'."
                .to_string()
        ]
    );
    assert_eq!(
        described("function f<T>(x: T, y: string): void {}\nf(1, 2);"),
        vec![
            "2345 1:5..1:6 Argument of type 'number' is not assignable to parameter of type 'string'."
                .to_string()
        ]
    );
}

#[test]
fn type_arguments_instantiate_optional_default_and_rest_parameters() {
    // An explicit list instantiates the whole declared shape: an optional
    // trailing parameter, a defaulted middle parameter, and a rest
    // parameter's element type.
    assert_eq!(
        described("function f<T>(x: T, y?: T): T { return x; }\nf<number>(1, 'a');"),
        vec![
            "2345 1:13..1:16 Argument of type 'string' is not assignable to parameter of type 'number'."
                .to_string()
        ]
    );
    assert_eq!(
        codes("function f<T>(x: T, y?: T): T { return x; }\nconst bad: string = f<number>(1);"),
        vec![2322]
    );
    assert_eq!(
        codes(
            "function g<T>(x: T, n: number = 0): T { return x; }\n\
             const bad: string = g<number>(1);"
        ),
        vec![2322]
    );
    assert_eq!(
        described(
            "function r<T>(...xs: T[]): T | undefined { return undefined; }\nr<string>(1);"
        ),
        vec![
            "2345 1:10..1:11 Argument of type 'number' is not assignable to parameter of type 'string'."
                .to_string()
        ]
    );
    // The rest element type a *type argument* names is the element itself,
    // so `T[]` instantiated with `string[]` still relates a `string`.
    assert_eq!(
        codes("function r<T>(...xs: T[]): void {}\nr<string[]>(['a']);"),
        Vec::<u32>::new()
    );
    // Arity rules are unchanged by instantiation.
    assert!(codes("function r<T>(...xs: T[]): void {}\nr<number>();").is_empty());
    assert_eq!(
        described("function h<T>(x: T): T { return x; }\nh<number>();"),
        vec!["2554 1:0..1:11 Expected 1 arguments, but got 0.".to_string()]
    );
    assert_eq!(
        described("function id<T>(x: T): T { return x; }\nid<number>(1, 2);"),
        vec!["2554 1:14..1:15 Expected 1 arguments, but got 2.".to_string()]
    );
}

/// Inference is deliberately narrow, so a call it cannot resolve stays
/// silent — these sources are the reference's 2345/2322 and are recorded as
/// losses, not as behavior this stage claims.
///
/// This test passes on the pre-P4.5a revision as well: it pins the *absence*
/// of a guess, which no earlier behavior contradicts.
#[test]
fn inference_gives_up_rather_than_guessing() {
    // Conflicting candidates for one parameter (the reference picks the
    // first; reproducing that tie-break is not sound here).
    assert!(codes("function f<T>(x: T, y: T): void {}\nf(1, 'a');").is_empty());
    // Conflicting candidates across rest arguments.
    assert!(codes("function r<T>(...xs: T[]): void {}\nr(1, 'a');").is_empty());
    // A type parameter that appears in no parameter position at all.
    assert!(
        codes("function f<T>(x: number): T { return x as T; }\nconst bad: string = f(1);")
            .is_empty()
    );
    // Inference from an object literal's property is not modelled.
    assert!(
        codes("function f<T>(o: { v: T }): T { return o.v; }\nconst bad: string = f({ v: 1 });")
            .is_empty()
    );
    // A spread argument hides the type it expands to.
    assert!(
        codes("function id<T>(x: T): T { return x; }\nconst bad: string = id(...pair);").is_empty()
    );
}

/// A declared parameter that occurs in a *nested* position as well as a direct
/// one makes the whole inference give up: the reference reads a candidate from
/// the nested site too, so binding the direct candidate alone relates an
/// argument the reference never related.
///
/// Every source below is reference-valid *and* reference-silent — probed
/// against DevEco 26.0.0.821 / TS 4.9.5 strict through
/// `tests/reference/types/type_oracle.js`. Before the give-up rule, the first four
/// reported a fabricated `2322`/`2345` on them: the candidate was the
/// argument's *literal* type (`1`), while the object literal it was also
/// compared against had been widened to `number`, so the stage related
/// `number` to `1` — a call the reference accepts.
#[test]
fn inference_gives_up_when_a_parameter_also_occurs_nested() {
    for source in [
        // The object literal's property is a second inference site for `T`.
        "function f<T>(o: { v: T }, n: T): void {}\nf({ v: 1 }, 1);",
        "function f<T>(n: T, o: { v: T }): void {}\nf(1, { v: 1 });",
        "function f<T>(n: T, o: { v: T }): void {}\nf(1, { v: 2 });",
        "function f<T>(o: { v: T }, n: T): void {}\nf({ v: 1 }, 2);",
        "function f<T>(n: T, o: { v: T }): void {}\nf('a', { v: 'a' });",
        // A nested object literal, an array of object literals, and a callback
        // are the same shape one level down. (`{ v: T }[]` is deliberately
        // absent: the parser reads its trailing `[]` as a separate array
        // binding pattern, so that annotation never reaches this rule — see
        // the arity defect recorded in the module docs.)
        "function f<T>(n: T, o: { a: { b: T } }): void {}\nf(1, { a: { b: 1 } });",
        "function f<T>(n: T, o: Array<{ v: T }>): void {}\nf(1, [{ v: 1 }]);",
        "function f<T>(n: T, cb: (x: T) => void): void {}\nf(1, (x: number) => {});",
        // A tuple element and a union member are inference sites too.
        "function f<T>(n: T, t: [T]): void {}\nf(1, [1]);",
        "function f<T>(n: T, u: T | null): void {}\nf(1, 1);",
    ] {
        assert!(codes(source).is_empty(), "{source}");
    }
    // The give-up is narrow: a signature whose occurrences are *all* direct
    // still infers, and the call it instantiates still relates.
    assert_eq!(
        codes("function f<T>(n: T, m: T): void {}\nf(1, 1);"),
        Vec::<u32>::new()
    );
    assert_eq!(
        codes("function first<T>(xs: T[]): T { return xs[0]; }\nconst bad: string = first([1]);"),
        vec![2322]
    );
    // A call whose own return type carries the relation keeps reporting it even
    // though the mapping gave up: `void` is not the un-substituted `T`, so the
    // declarator relation is still provable (the reference's single 2322).
    assert_eq!(
        described("function f<T>(n: T, o: { v: T }): void {}\nconst bad: string = f(1, { v: 1 });"),
        vec!["2322 1:6..1:9 Type 'void' is not assignable to type 'string'.".to_string()]
    );
}

/// A `= Default` clause on a declared type parameter widens the accepted
/// type-argument *count*: the reference's minimum is the number of leading
/// parameters without one, so `<T, U = string>` accepts one argument and words
/// its report `Expected 1-2 type arguments`.
///
/// Every expectation below was probed against DevEco 26.0.0.821 / TS 4.9.5
/// strict. `f<number>(1)` against `<T, U = string>` is the load-bearing one:
/// before the default was modelled it was a fabricated
/// `Expected 2 type arguments, but got 1.` on a call the reference accepts.
#[test]
fn default_type_parameters_bound_the_type_argument_count() {
    assert_eq!(
        described("function f<T = number>(x: T): T { return x; }\nf<string, number>(1);"),
        vec!["2558 1:2..1:16 Expected 0-1 type arguments, but got 2.".to_string()]
    );
    assert_eq!(
        described(
            "function f<T, U = string>(x: T): T { return x; }\nf<number, string, boolean>(1);"
        ),
        vec!["2558 1:2..1:25 Expected 1-2 type arguments, but got 3.".to_string()]
    );
    assert_eq!(
        described(
            "function f<T = number, U = string>(x: T): T { return x; }\n\
             f<number, string, boolean>(1);"
        ),
        vec!["2558 1:2..1:25 Expected 0-2 type arguments, but got 3.".to_string()]
    );
    // An arrow's list is bare tokens; the `=` is read there too.
    assert_eq!(
        described("const g = <T = number>(x: T): T => x;\ng<string, number>(1);"),
        vec!["2558 1:2..1:16 Expected 0-1 type arguments, but got 2.".to_string()]
    );
    assert_eq!(
        described(
            "const g = <T extends number, U = string>(x: T): T => x;\n\
             g<string, number, boolean>(1);"
        ),
        vec!["2558 1:2..1:25 Expected 1-2 type arguments, but got 3.".to_string()]
    );
    // A defaulted tail makes a *partial* list legal, and the written prefix
    // still instantiates and still relates.
    assert!(
        codes("function f<T, U = string>(x: T): T { return x; }\nf<number>(1);").is_empty(),
        "the reference accepts a partial list over a defaulted tail"
    );
    assert!(
        codes("function f<T = number, U = string>(x: T): T { return x; }\nf<number>(1);")
            .is_empty()
    );
    assert_eq!(
        described("function f<T = number>(x: T): T { return x; }\nf<string>(1);"),
        vec![
            "2345 1:10..1:11 Argument of type 'number' is not assignable to parameter of type 'string'."
                .to_string()
        ]
    );
    // No written list at all never reports a count: the reference infers and
    // applies the default (`f()` against `<T, U = string>` is silent there).
    for source in [
        "function f<T, U = string>(x: T): T { return x; }\nf();",
        "function f<T = number>(x: T): T { return x; }\nf();",
        "const g = <T = number>(x: T): T => x;\ng();",
    ] {
        assert_eq!(codes(source), vec![2554], "{source}");
    }
    // A constrained prefix is checked as far as the written list goes.
    assert_eq!(
        described("function f<T extends number, U = string>(x: T): T { return x; }\nf<string>(1);"),
        vec!["2344 1:2..1:8 Type 'string' does not satisfy the constraint 'number'.".to_string()]
    );
    assert_eq!(
        described(
            "function f<T, U extends number = number>(x: T, y: U): void {}\n\
             f<string, string>(1, 2);"
        ),
        vec!["2344 1:10..1:16 Type 'string' does not satisfy the constraint 'number'.".to_string()]
    );
    assert!(
        codes("function f<T extends number, U = string>(x: T): T { return x; }\nf<number>(1);")
            .is_empty()
    );
}

/// A callee name bound in the def's *own* frames never borrows a same-named
/// module declaration's type-parameter list.
///
/// Both sources below are the reference's 2558 (`Expected 0 type arguments`)
/// and this stage's silence: the parameter — and an annotated declarator with
/// no initializer — has no lowered type-parameter list, so the count is
/// unknown and the report is a documented loss. Before the local-binding guard
/// the count came from the *module* function's list, which is a different
/// declaration; the message then claimed a count the callee does not declare.
#[test]
fn a_local_callee_never_borrows_the_module_declarations_type_parameters() {
    assert!(
        codes(
            "function f<T>(x: T): T { return x; }\n\
             function h(f: (x: number) => number): void { f<number>(1); }"
        )
        .is_empty(),
        "a parameter is assigned on entry, and its annotation carries no lowered \
         type-parameter list"
    );
    // The declarator spelling answers the reference's definite-assignment half
    //  and
    // stays silent on the count, which is the documented loss this test is
    // about: the reference reports the 2558 *and* the 2454 here.
    assert_eq!(
        codes(
            "function f<T>(x: T): T { return x; }\n\
             function h(): void {\n  let f: (x: number) => number;\n  f<number, string>(1);\n}"
        ),
        vec![2454],
        "the local callee's unassigned read, and no borrowed count"
    );
    // The module-level call keeps its count: the guard is about *where* the
    // binding lives, not a blanket silence.
    assert_eq!(
        described("function f<T>(x: T): T { return x; }\nf<number, string>(1);"),
        vec!["2558 1:2..1:16 Expected 1 type arguments, but got 2.".to_string()]
    );
    // A local alias of the module function still reaches the module
    // declaration through the recorded origin.
    assert_eq!(
        described(
            "function f<T>(x: T): T { return x; }\n\
             function h(): void {\n  const g = f;\n  g<number, string>(1);\n}"
        ),
        vec!["2558 3:4..3:18 Expected 1 type arguments, but got 2.".to_string()]
    );
}

#[test]
fn pipeline_gates_the_type_stage_by_language_mode() {
    // The stage runs for ArkTS and TypeScript and is off for JavaScript
    // (`features::diagnostics`); it consumes the pipeline's own parse output,
    // so a JavaScript document never reaches it.
    let source = "const bad: boolean = 1;";
    for language in ["arkts", "typescript"] {
        let codes = pipeline_codes(language, source);
        assert!(
            codes.contains(&DiagnosticCode::TypeNotAssignable),
            "{language}: {codes:?}"
        );
    }
    let javascript = pipeline_codes("javascript", source);
    assert!(
        !javascript.iter().any(is_type_code),
        "javascript must not reach the type stage: {javascript:?}"
    );

    // `.ets` and `.ts` reach the same stage through the same parse output, so
    // a module-level statement reports identically in both — only the gated
    // JavaScript mode differs. (The module body is a body in either mode;
    // ArkTS *restrictions* are a later stage and not a type code.)
    let module_level = "function f(x: number) {}\nf('x');";
    let ets = pipeline_diagnostics_at("arkts", "file:///workspace/project/Index.ets", module_level);
    let ts = pipeline_diagnostics_at(
        "typescript",
        "file:///workspace/project/Index.ts",
        module_level,
    );
    let described = |diagnostics: &[Diagnostic]| -> Vec<String> {
        diagnostics
            .iter()
            .filter(|diagnostic| is_type_code(&diagnostic.code))
            .map(|diagnostic| {
                format!(
                    "{} {}..{} {}",
                    diagnostic.code.number(),
                    u32::from(diagnostic.range.start()),
                    u32::from(diagnostic.range.end()),
                    diagnostic.message
                )
            })
            .collect()
    };
    assert_eq!(
        described(&ets),
        described(&ts),
        "`.ets` and `.ts` must agree on the module-level report"
    );
    assert_eq!(
        described(&ets),
        vec![
            "2345 27..30 Argument of type 'string' is not assignable to parameter of type 'number'."
                .to_string()
        ]
    );
}

/// The positive ArkTS/ArkUI corpus (the frozen JSON cases consumed by
/// `typed_ast_contract`; the reference oracle reads the frozen request
/// manifest) is valid code by construction, so any diagnostic on it is a false
/// positive unless an exact row below names the case. `typed_ast_contract` only
/// proves the *parse* phase stays silent, so this is the missing gate for design
/// §13 stage 5: the full pipeline runs **per case** and its expected code
/// multiset is pinned per case — the empty set, plus the synthetic harness's
/// documented `4001` environment code on import-shaped cases, the unused-import
/// 6133s those cases earn, and the unused-parameter 6133s whose corpus sources
/// declare a callback parameter nothing reads. The gate does not filter to the
/// type-class codes (2322/2344/…): a stray TS 2304/2339/7006 on valid code is
/// exactly the "extra report" this gate exists to reject, and the old
/// `is_type_code` filter could not see it. It is deliberately not `#[ignore]`d —
/// the corpus is committed, so no DevEco installation is needed.
///
/// `type-only-import-export` expected `[4001]` only. Its two TS 6133s were this
/// layer's false positive, fixed by; on a tree **without** the
/// two codes are still reported and this case is red — that is why the PR that
/// deletes the old exception row depends on merging first.
#[test]
fn positive_arkts_corpus_has_no_type_diagnostics() {
    let manifest = positive_corpus();
    assert!(
        manifest.cases.len() >= 110,
        "positive corpus unexpectedly shrank: {}",
        manifest.cases.len()
    );
    // Every case's expected code set is pinned **per case**, not filtered to
    // the type-class subset. The seven import-shaped cases earn the synthetic
    // harness's `4001` (no module graph) and, for six of them, a **real**
    // unused-import `6133` (the binding is never read). `type-only-import-export`
    // expected `[4001]` only: its two 6133s were the false positive, fixed
    // by (the local re-export reads the type-only binding). On a tree
    // without this case is red by design, which is why depends on
    // Three migrated cases (`drag-drop`, `expr-arrow-block-body`,
    // `expr-tagged-template-short`) are frozen corpus sources whose callbacks
    // genuinely declare an unread parameter, so the parameter 6133 is a true
    // positive. Their sources are pinned byte-for-byte to the frozen corpus by
    // `migrated_cases_preserve_the_frozen_reference_corpus`; pin the codes
    // here instead of editing the sources.
    validate_pinned_cases(
        "environment-code",
        POSITIVE_CASE_ENVIRONMENT_CODES,
        &manifest.cases,
    );
    let mut offenders = Vec::new();
    for case in &manifest.cases {
        let diagnostics = pipeline_diagnostics("arkts", &case.source);
        // The type-class set is the primary contract: `[]` for every case.
        let type_reports: Vec<String> = diagnostics
            .iter()
            .filter(|diagnostic| is_type_code(&diagnostic.code))
            .map(|diagnostic| render_diagnostic(&case.source, diagnostic))
            .collect();
        // The *whole* code set is pinned against the environment table, so a
        // new code on any case (the old filter's blind spot) is an offender.
        let mut actual: Vec<u32> = diagnostics.iter().map(|d| d.code.number()).collect();
        actual.sort_unstable();
        let mut expected: Vec<u32> = POSITIVE_CASE_ENVIRONMENT_CODES
            .iter()
            .find(|(id, _)| *id == case.id)
            .map(|(_, codes)| codes.to_vec())
            .unwrap_or_default();
        expected.sort_unstable();
        if !type_reports.is_empty() || actual != expected {
            let reported: Vec<String> = diagnostics
                .iter()
                .map(|diagnostic| render_diagnostic(&case.source, diagnostic))
                .collect();
            offenders.push(format!(
                "{}: expected codes {expected:?} and no type report, got {reported:?}",
                case.id
            ));
        }
    }
    assert!(
        offenders.is_empty(),
        "the type stage reports on {} valid ArkTS/ArkUI corpus case(s):\n{}",
        offenders.len(),
        offenders.join("\n")
    );
}

/// Assert one per-case code table names distinct, existing, non-empty rows.
fn validate_pinned_cases(table: &str, rows: &[(&str, &[u32])], cases: &[PositiveCorpusCase]) {
    let mut pinned: Vec<&str> = rows.iter().map(|(id, _)| *id).collect();
    pinned.sort_unstable();
    pinned.dedup();
    assert_eq!(
        pinned.len(),
        rows.len(),
        "the {table} table names a case twice"
    );
    for (id, codes) in rows {
        assert!(
            cases.iter().any(|case| case.id == *id),
            "{id}: the {table} table names a case outside the corpus"
        );
        assert!(
            !codes.is_empty(),
            "{id}: an empty {table} set is the default, not an entry"
        );
    }
}

/// The per-case codes the synthetic positive corpus earns. They are **not**
/// type diagnostics: `4001` is the module graph's "no such module" (the
/// fixture project has no modules), `6133` is an unused import, the three
/// `6133` rows before the ArkUI pair are the unused-parameter 6133s from the
/// frozen corpus sources, and `7017` is the ArkUI `init-list-component` lint on
/// the two layout demos whose `List` component initializes only its data.
/// Pinning the exact multiset per case keeps the gate exact: a new code on any
/// case is an offender, and a fix that removes one of these forces its row out
/// instead of letting the entry rot.
///
/// `type-only-import-export` carries only `4001` here. Its two TS 6133s were a
/// false positive on the local re-export, fixed by: on a tree
/// without they still appear and this case reddens, which is why the PR
/// that removes the old exception row depends on merging first.
const POSITIVE_CASE_ENVIRONMENT_CODES: &[(&str, &[u32])] = &[
    ("side-effect-import", &[4001]),
    ("default-import", &[4001, 6133]),
    ("namespace-import", &[4001, 6133]),
    ("named-imports", &[4001, 6133, 6133, 6133]),
    ("mixed-import", &[4001, 6133, 6133, 6133]),
    ("re-export", &[4001, 4001]),
    ("type-only-import-export", &[4001]),
    ("drag-drop", &[6133]),
    ("expr-arrow-block-body", &[6133]),
    ("expr-tagged-template-short", &[6133]),
    // The frozen ArkUI layout demos write `List() { … }` without width/height,
    // which the reference `etsLint` `init-list-component` rule reports at the
    // same anchor; the 7017 is a true positive on these committed sources.
    ("scroll-list", &[7017]),
    ("lazy-foreach", &[7017]),
];

/// One diagnostic as `code utf16-start..utf16-end message`.
fn render_diagnostic(source: &str, diagnostic: &Diagnostic) -> String {
    let (start, end) = utf16_range(
        source,
        diagnostic.range.start().into(),
        diagnostic.range.end().into(),
    );
    format!(
        "{} {}:{}..{}:{} {}",
        diagnostic.code.number(),
        start.0,
        start.1,
        end.0,
        end.1,
        diagnostic.message
    )
}

/// The subset of the migrated positive corpus this gate needs: the unknown
/// fields (`category`, `minItems`, …) belong to the syntax corpus.
struct PositiveCorpus {
    cases: Vec<PositiveCorpusCase>,
}

struct PositiveCorpusCase {
    id: String,
    source: String,
}

fn positive_corpus() -> PositiveCorpus {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reference/syntax");
    let cases = arkts_lsp_test_support::legacy_corpus::load(
        &root,
        arkts_lsp_test_support::legacy_corpus::POSITIVE_MANIFEST,
    )
    .expect("migrated positive corpus")
    .into_iter()
    .map(|case| PositiveCorpusCase {
        id: case.id,
        source: case.source,
    })
    .collect();
    PositiveCorpus { cases }
}

/// Reference-verified positive checker cases that P4.4b still reports on, each
/// with the reduction gap that owns it. The remaining entry is a *false
/// positive* against the blessed reference output and is not a
/// diagnostics-stage bug: the type it depends on is wrong before the relation
/// runs, so the fix belongs to inference (P4.3).
///
/// The gate below asserts each entry is *still* a false positive, so fixing
/// one fails the test until the entry is deleted — the list cannot rot into a
/// silent exclusion. `gen-explicit-args` (`id<number>(1)`) retired this way
/// once call-position type arguments parsed, and P4.5a gave that parsing its
/// type-level half: the call now *types* as the instantiated return type, so
/// its negative counterparts (`const n: string = id<number>(1);`) are in the
/// allowlist rather than missed.
const KNOWN_TYPE_FALSE_POSITIVES: &[(&str, &str)] = &[(
    "lit-const-object-as-const",
    "`as const` does not suppress literal widening (P4.3 inference), so \
         `obj.kind` is `string` instead of `\"a\"`.",
)];

/// A false positive must never appear on *reference-verified valid* code, and
/// the checker oracle ships one: every case the blessed baseline collected
/// with `expectation: "positive"` carries zero reference semantic diagnostics.
/// This gate runs the type stage over each of them (no DevEco installation
/// needed — the baseline is committed and the ignored `oracle_types` test
/// re-verifies it against the installed checker) and allows only the
/// [`KNOWN_TYPE_FALSE_POSITIVES`] entries above.
#[test]
fn reference_positive_checker_cases_have_no_type_diagnostics() {
    let baseline = parse_json(BASELINE);
    assert_eq!(baseline["blessed"], true, "baseline is blessed");
    let cases = parse_json(CASES);
    let sources = case_sources(&cases);
    let results = baseline["results"].as_array().expect("baseline results");

    let mut reported: Vec<(&str, Vec<String>)> = Vec::new();
    let mut counted = 0;
    // A positive case whose reference output is *not* empty is a recorded
    // expectation mismatch (§9.14 / `knownDivergences`); it is not
    // reference-verified valid code, so it cannot gate this stage — but it
    // must be owned by the baseline's audit list, never skipped silently.
    let mismatches: Vec<&str> = baseline["expectationMismatches"]
        .as_array()
        .expect("expectationMismatches")
        .iter()
        .map(|entry| entry["id"].as_str().expect("mismatch id"))
        .collect();
    for result in results {
        if result["expectation"] != "positive" || result["status"] != "collected" {
            continue;
        }
        let id = result["id"].as_str().expect("result id");
        if !result["semanticDiagnostics"]
            .as_array()
            .is_some_and(Vec::is_empty)
        {
            assert!(
                mismatches.contains(&id),
                "positive case {id} carries reference diagnostics but is not audited"
            );
            continue;
        }
        let source = sources
            .get(id)
            .unwrap_or_else(|| panic!("{id}: missing from type_cases.json"));
        counted += 1;
        let diagnostics: Vec<String> =
            type_diagnostics(&parse_with_config(source, ParseConfig::arkts()))
                .iter()
                .map(|diagnostic| format!("{} {}", diagnostic.code.number(), diagnostic.message))
                .collect();
        if !diagnostics.is_empty() {
            reported.push((id, diagnostics));
        }
    }
    assert!(
        counted >= 180,
        "the reference-verified positive corpus shrank: {counted}"
    );
    // The residual emission count is pinned. The two loops below already force
    // `reported` and [`KNOWN_TYPE_FALSE_POSITIVES`] to be the same set, so
    // this only makes the number explicit: the stage emits on exactly one
    // reference-valid case, and a fix that removes it must drop its entry.
    // (`gen-explicit-args` was the second until call-position type arguments
    // parsed and negated number literals kept their literal type.)
    assert_eq!(
        KNOWN_TYPE_FALSE_POSITIVES.len(),
        1,
        "the stage's residual false positives on reference-valid code"
    );

    for (id, diagnostics) in &reported {
        assert!(
            KNOWN_TYPE_FALSE_POSITIVES
                .iter()
                .any(|(known, _)| known == id),
            "{id}: the type stage fabricated a diagnostic on reference-verified \
             valid code: {diagnostics:?}"
        );
    }
    for (id, reason) in KNOWN_TYPE_FALSE_POSITIVES {
        assert!(
            reported.iter().any(|(reported, _)| reported == id),
            "{id} is no longer a false positive ({reason}); drop the entry"
        );
    }
}

#[test]
fn damaged_and_boundary_inputs_never_panic() {
    for source in [
        "",
        "const",
        "const bad: = 1;",
        "function f( { return 1; }",
        "const xs: number[] = [1, 2",
        "const o: { x: number } = { x:",
        "const bad: boolean = ",
        "((((((((((1))))))))))",
        "const bad: number = 1 + ;",
        "function f() { return",
        "const a: string = 'unterminated",
        "const bad: { x: { y: { z: number } } } = { x: { y: {} } };",
        "const bad: number = -",
        "const bad: { } = {",
        "\u{1f600} const bad: boolean = 1;",
        "const bad: boolean = 1; // \u{4e2d}\u{6587}",
    ] {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        // Must complete, and must be repeatable.
        let first = type_diagnostics(&parsed);
        let second = type_diagnostics(&parsed);
        assert_eq!(first, second, "source: {source}");
    }

    // Every diagnostic a damaged file does produce stays inside the source.
    for source in [
        "const bad: boolean = 1;",
        "function f(): number { return 'x'; }",
    ] {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        for diagnostic in type_diagnostics(&parsed) {
            assert!(usize::from(diagnostic.range.end()) <= source.len());
            assert!(diagnostic.range.start() <= diagnostic.range.end());
        }
    }
}

#[test]
fn nested_and_wide_inputs_stay_bounded() {
    // 200-deep annotation nesting must not overflow the walk or the
    // renderers (both are depth-capped).
    let mut annotation = String::from("number");
    let mut value = String::from("1");
    for _ in 0..200 {
        annotation = format!("{{ v: {annotation} }}");
        value = format!("{{ v: {value} }}");
    }
    let source = format!("const bad: {annotation} = {value};");
    let parsed = parse_with_config(&source, ParseConfig::arkts());
    assert!(type_diagnostics(&parsed).is_empty());

    // A wide array literal with one bad element reports once.
    let mut elements = vec!["1"; 512].join(", ");
    elements.push_str(", 'a'");
    let source = format!("const xs: number[] = [{elements}];");
    assert_eq!(codes(&source), vec![2322]);

    // A wide object literal with one bad property reports once.
    let mut properties: Vec<String> = (0..512).map(|index| format!("p{index}: {index}")).collect();
    properties.push("q: 'a'".to_string());
    let annotation: Vec<String> = (0..512)
        .map(|index| format!("p{index}: number;"))
        .chain(std::iter::once("q: number;".to_string()))
        .collect();
    let source = format!(
        "const bad: {{ {} }} = {{ {} }};",
        annotation.join(" "),
        properties.join(", ")
    );
    assert_eq!(codes(&source), vec![2322]);
}

#[test]
fn repeated_queries_are_byte_identical() {
    let source =
        "const bad: boolean = 1;\nfunction f(x: number) { return 'a'; }\nconst r = f('x');";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let first = type_diagnostics(&parsed);
    let second = type_diagnostics(&parsed);
    assert_eq!(first, second);
    assert_eq!(
        format!("{first:?}"),
        format!("{second:?}"),
        "byte-identical diagnostics"
    );
    assert!(!first.is_empty());
}

#[test]
fn diagnostics_are_ordered_and_finalizable() {
    // The stage emits in traversal order; the shared finalizer sorts by
    // range, which is what the protocol layer consumes.
    let source = "function f(x: number) {}\nconst a: boolean = 1;\nconst r = f('x');";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 2);
    assert_eq!(diagnostics[0].code.number(), 2322);
    assert_eq!(diagnostics[1].code.number(), 2345);
    let finalized = arkts_lsp::analysis::diagnostics::finalize(diagnostics.clone());
    assert_eq!(finalized, diagnostics, "already sorted by start offset");
}

// --- assignment family ---------------------------------------

/// The assignment rules' reference output, collected from the installed
/// DevEco checker (DevEco 26.0.0.821 / TS 4.9.5 strict, 2026-09-29) with the
/// committed read-only driver:
///
/// ```text
/// node crates/arkts/lsp/tests/reference/types/type_oracle.js \
///   --typescript "$HAPX_DEVECO_ROOT/plugins/openharmony/ace-server/node_modules/typescript/lib/typescript.js" \
///   --sdk "$HAPX_DEVECO_ROOT/sdk/default/openharmony/ets" < assignment.json
/// ```
///
/// `2322` anchors the whole target expression (name, property access, element
/// access, parentheses included) and `2364` anchors an unwritable target the
/// same way; every message below is the reference's verbatim text.
#[test]
fn an_assignment_mismatch_reports_2322_at_the_target_expression() {
    // A binding: the reference's `let x: number;\nx = 'a';` is 2322 at `x`.
    let source = "let x: number;\nx = 'a';";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].code, DiagnosticCode::TypeNotAssignable);
    assert_eq!(diagnostics[0].code.number(), 2322);
    assert_eq!(diagnostics[0].severity, Severity::Error);
    assert_eq!(
        diagnostics[0].message,
        "Type 'string' is not assignable to type 'number'."
    );
    assert_eq!(only_anchor(source), "x");

    // A property access over an inline object type, and an element access over
    // an array: one rule, one anchor shape each. A nested property and
    // parentheses keep the reference's anchors.
    for (source, anchor) in [
        ("const o: { x: number } = { x: 1 };\no.x = 'a';", "o.x"),
        ("const xs: number[] = [];\nxs[0] = 'a';", "xs[0]"),
        (
            "const o = { inner: { x: 1 } };\no.inner.x = 'a';",
            "o.inner.x",
        ),
        ("let x: number = 1;\n(x) = 'a';", "(x)"),
        ("function f(x: number) { x = 'a'; }", "x"),
        ("let x: number = 1;\nfunction g() { x = 'a'; }", "x"),
    ] {
        assert_eq!(only_anchor(source), anchor, "source: {source}");
    }
}

#[test]
fn well_typed_assignments_stay_silent() {
    // Every shape the rule reaches, with a value the target accepts.
    for source in [
        "let x: number = 1;\nx = 2;",
        "let x: number;\nx = 1;",
        "const o: { x: number } = { x: 1 };\no.x = 2;",
        "const xs: number[] = [];\nxs[0] = 1;",
        "let x: number = 1;\n(x) = 2;",
        "let v: string | number = 1;\nv = 'x';",
        "let s: string = '';\ns = 'a';",
        "function f(x: number) { x = 1; }",
        // A value that matches the target through a named alias stays silent
        // for the stronger reason that the alias is opaque (see below).
        "type Id = string | number;\nlet x: Id = 1;\nx = 'a';",
    ] {
        assert_eq!(codes(source), Vec::<u32>::new(), "source: {source}");
    }
}

/// The boundaries the assignment rule reaches, each expectation taken from the
/// reference's own output for the same source: `null`/`undefined` against a
/// non-optional target, a union target no member satisfies, an optional
/// property (whose declared type still excludes the value), and two
/// mismatches in one file.
#[test]
fn assignment_boundaries_follow_the_reference() {
    let source = "let x: number = 1;\nx = undefined;";
    assert_eq!(only_anchor(source), "x");
    assert_eq!(
        check_types(source)[0].message,
        "Type 'undefined' is not assignable to type 'number'."
    );

    let source = "let x: string = 'a';\nx = null;";
    assert_eq!(only_anchor(source), "x");
    assert_eq!(
        check_types(source)[0].message,
        "Type 'null' is not assignable to type 'string'."
    );

    let source = "let x: string | number;\nx = true;";
    assert_eq!(only_anchor(source), "x");
    assert_eq!(
        check_types(source)[0].code,
        DiagnosticCode::TypeNotAssignable
    );

    assert_eq!(
        only_anchor("const o: { x?: number } = {};\no.x = 'a';"),
        "o.x"
    );

    let source = "let x: number = 1;\nlet y: string = 'a';\nx = 'b';\ny = 2;";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
    assert_eq!(only_anchor_of(source, &diagnostics[0]), "x");
    assert_eq!(only_anchor_of(source, &diagnostics[1]), "y");
}

/// The assignment shapes the reference reports and this batch deliberately
/// does not, each recorded in the module docs of `analysis::ty::diagnostics`.
/// Every source below is a *missing* diagnostic, not reference silence.
#[test]
fn unimplemented_assignment_shapes_fail_closed() {
    for source in [
        // Compound operators relate the *operation's result type* to the
        // target, which the HIR cannot reconstruct: `let s: string; s += 1;`
        // is legal string concatenation, so relating the right operand alone
        // would fabricate a diagnostic.
        "let x: number = 1;\nx += 'a';",
        "let x: number = 1;\nx ||= 'a';",
        "let x: number = 1;\nx ??= 'a';",
        // Destructuring targets need element-wise target positions.
        "let a: number = 0;\nlet b: number = 0;\n[a, b] = [1, 'x'];",
        // Optional accesses are the reference's own 2779 rule.
        "declare const o: { x: number };\no?.x = 'a';",
        // A named target is opaque to this stage (P4.5).
        "type Id = string | number;\nlet x: Id = 1;\nx = true;",
    ] {
        assert_eq!(codes(source), Vec::<u32>::new(), "source: {source}");
    }
}

/// A member assignment target the **shared member surface** now types: `this.n`
/// resolves through the class's own declared member, so the relation
/// reports the reference's 2322 instead of staying silent. The reference answers
/// this source with exactly one 2322 at `this.n` (probe against DevEco
/// 26.0.0.851: `class C { n: number = 0; m() { this.n = 'a'; } }` →
/// `Type 'string' is not assignable to type 'number'.` at `this.n`), and the
/// shape was fail-closed before only because the member scope owned no body def
/// — not because the reference was silent.
#[test]
fn a_member_assignment_reports_2322_at_the_target() {
    let source = "class C { n: number = 0; m() { this.n = 'a'; } }";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].code.number(), 2322);
    assert_eq!(
        diagnostics[0].message,
        "Type 'string' is not assignable to type 'number'."
    );
    assert_eq!(only_anchor(source), "this.n");
    // The same member read through a receiver is already reported (the control
    // for the anchor), and the well-typed write stays silent.
    assert_eq!(
        only_anchor("class C { n: number = 0; }\nfunction f(c: C) { c.n = 'a'; }"),
        "c.n"
    );
    assert_eq!(
        codes("class C { n: number = 0; m() { this.n = 1; } }"),
        Vec::<u32>::new()
    );
}

/// TS 2364: a target that can never name a location to write. The anchors are
/// the reference's (`1 = 2` is 2364 at `1`; `(f()) = 1` at `(f())`).
#[test]
fn an_invalid_assignment_target_reports_2364_at_the_target() {
    let source = "function f(): number { return 1; }\nf() = 1;";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(
        diagnostics[0].code,
        DiagnosticCode::TypeInvalidAssignmentTarget
    );
    assert_eq!(diagnostics[0].code.number(), 2364);
    assert_eq!(diagnostics[0].severity, Severity::Error);
    assert_eq!(
        diagnostics[0].message,
        "The left-hand side of an assignment expression must be a variable or a property access."
    );
    assert_eq!(only_anchor(source), "f()");

    for (source, anchor) in [
        ("1 = 2;", "1"),
        ("class C {}\nnew C() = 1;", "new C()"),
        ("`x` = 1;", "`x`"),
        ("(() => 1) = 2;", "(() => 1)"),
        (
            "let a: number = 1;\nlet b: number = 2;\n(a ? a : b) = 3;",
            "(a ? a : b)",
        ),
        ("function f(): number { return 1; }\n(f()) = 1;", "(f())"),
    ] {
        assert_eq!(only_anchor(source), anchor, "source: {source}");
        assert_eq!(check_types(source)[0].code.number(), 2364);
    }
}

/// The 2364 rule must not touch a target the reference accepts, and the
/// shapes it cannot prove (destructuring, optional access) stay silent rather
/// than reporting.
#[test]
fn valid_and_unproven_assignment_targets_do_not_report_2364() {
    for source in [
        "let x: number = 1;\nx = 2;",
        "const o = { x: 1 };\no.x = 2;",
        "const xs = [1];\nxs[0] = 2;",
        "let x: number = 1;\n(x) = 2;",
        // A member scope owns no def, so the `this.n` target is never reached.
        "class C { n: number = 0; m() { this.n = 1; } }",
        // Destructuring assignment is a valid target the HIR does not prove.
        "let a: number = 0;\nlet b: number = 0;\n[a, b] = [1, 2];",
        "let a: number = 0;\n({ a } = { a: 1 });",
        // Optional access is the reference's 2779, not 2364.
        "declare const o: { x: number };\no?.x = 1;",
    ] {
        assert_eq!(codes(source), Vec::<u32>::new(), "source: {source}");
    }
}

/// The operator is read back from the source across trivia: a comment between
/// the two operands is skipped, so a plain `=` is still plain, while a
/// commented compound operator stays in the fail-closed branch.
#[test]
fn the_assignment_operator_is_read_across_trivia() {
    assert_eq!(only_anchor("let x: number = 1;\nx /* c */ = 'a';"), "x");
    assert_eq!(only_anchor("let y: number = 1;\ny = /* c */ 'a';"), "y");
    assert_eq!(
        codes("let z: number = 1;\nz /* c */ += 'a';"),
        Vec::<u32>::new(),
        "a commented compound operator is still compound"
    );
}

/// The assignment family is a type-stage rule: the stage's own entry and the
/// full pipeline agree on it (the pipeline also runs the syntax, binder,
/// resolution and restriction stages, which produce nothing here).
#[test]
fn assignment_diagnostics_stay_identical_through_the_pipeline() {
    let source = "let x: number;\nx = 'a';";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let stage = type_diagnostics(&parsed);
    let pipeline: Vec<Diagnostic> = pipeline_diagnostics("arkts", source)
        .into_iter()
        .filter(|diagnostic| is_type_code(&diagnostic.code))
        .collect();
    assert_eq!(stage, pipeline);
    assert_eq!(stage.len(), 1);
}

/// A failing assignment nested in a value context is reported **twice**, like
/// the reference: once at the target and once for the enclosing relation,
/// because the assignment expression's type is its value's type and therefore
/// satisfies neither the declaration nor the return type.
#[test]
fn a_nested_failing_assignment_reports_at_the_target_and_the_context() {
    // Finalized, because the stage's own order is traversal order (the
    // initializer is walked before the declarator's fallback relation).
    let source = "let x: number = 1;\nconst y: number = (x = 'a');";
    let diagnostics = arkts_lsp::analysis::diagnostics::finalize(check_types(source));
    assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
    assert_eq!(only_anchor_of(source, &diagnostics[0]), "y");
    assert_eq!(only_anchor_of(source, &diagnostics[1]), "x");

    let source = "let x: number = 1;\nfunction f(): number { return (x = 'a'); }";
    let diagnostics = arkts_lsp::analysis::diagnostics::finalize(check_types(source));
    assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
    assert_eq!(only_anchor_of(source, &diagnostics[0]), "return (x = 'a');");
    assert_eq!(only_anchor_of(source, &diagnostics[1]), "x");
}

/// The byte range of one diagnostic's anchor.
fn only_anchor_of<'a>(source: &'a str, diagnostic: &Diagnostic) -> &'a str {
    &source[diagnostic.range.start().into()..diagnostic.range.end().into()]
}

// --- helpers -------------------------------------------------------------

fn parse_json(text: &str) -> Value {
    serde_json::from_str(text).expect("valid oracle JSON")
}

fn case_sources(cases: &Value) -> HashMap<String, String> {
    cases["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .map(|case| {
            (
                case["id"].as_str().expect("id").to_string(),
                case["source"].as_str().expect("source").to_string(),
            )
        })
        .collect()
}

/// UTF-16 line/character of a byte range, computed independently of the
/// crate's own conversion so the allowlist check is not self-referential.
fn utf16_range(source: &str, start: usize, end: usize) -> ((u32, u32), (u32, u32)) {
    (utf16_position(source, start), utf16_position(source, end))
}

fn utf16_position(source: &str, byte_offset: usize) -> (u32, u32) {
    let mut line = 0u32;
    let mut character = 0u32;
    for (index, ch) in source.char_indices() {
        if index >= byte_offset {
            break;
        }
        if ch == '\n' {
            line += 1;
            character = 0;
        } else {
            character += ch.len_utf16() as u32;
        }
    }
    (line, character)
}

/// The diagnostic codes the type stage owns (module docs of
/// `analysis::ty::diagnostics`).
///
/// The positive-corpus gate filters through this predicate, so every code the
/// stage can emit must be listed: a missing one would let a fabricated
/// diagnostic on valid code pass the gate unnoticed (`2555` was exactly that
/// hole when it was added). `the_positive_corpus_gate_covers_every_type_code`
/// pins the list against the next addition.
fn is_type_code(code: &DiagnosticCode) -> bool {
    matches!(
        code,
        DiagnosticCode::TypeNotAssignable
            | DiagnosticCode::TypeArgumentNotAssignable
            | DiagnosticCode::TypeArgumentCount
            | DiagnosticCode::TypeArgumentCountAtLeast
            | DiagnosticCode::TypeTypeArgumentCount
            | DiagnosticCode::TypeArgumentConstraint
            | DiagnosticCode::TypeMissingProperty
            | DiagnosticCode::TypeMissingProperties
            | DiagnosticCode::TypeMissingManyProperties
            | DiagnosticCode::TypeInvalidAssignmentTarget
            | DiagnosticCode::TypeNotCallable
            | DiagnosticCode::TypeNotConstructable
    )
}

/// The anti-rot pin for [`is_type_code`]: the code list is a filter, so a new
/// type-stage code that is not added here silently narrows the gate.
#[test]
fn the_positive_corpus_gate_covers_every_type_code() {
    for code in [
        DiagnosticCode::TypeNotAssignable,
        DiagnosticCode::TypeArgumentNotAssignable,
        DiagnosticCode::TypeArgumentCount,
        DiagnosticCode::TypeArgumentCountAtLeast,
        DiagnosticCode::TypeTypeArgumentCount,
        DiagnosticCode::TypeArgumentConstraint,
        DiagnosticCode::TypeMissingProperty,
        DiagnosticCode::TypeMissingProperties,
        DiagnosticCode::TypeMissingManyProperties,
        DiagnosticCode::TypeInvalidAssignmentTarget,
        // the call-target verdict's two reports are type-stage
        // codes, so the positive corpus gate must cover them too.
        DiagnosticCode::TypeNotCallable,
        DiagnosticCode::TypeNotConstructable,
    ] {
        assert!(is_type_code(&code), "{code:?} is not gated as a type code");
    }
}

/// Codes from the full pipeline for one in-memory document.
fn pipeline_codes(language: &str, source: &str) -> Vec<DiagnosticCode> {
    pipeline_diagnostics(language, source)
        .into_iter()
        .map(|diagnostic| diagnostic.code)
        .collect()
}

/// Full-pipeline diagnostics for one in-memory document (same host shape as
/// the crate's other pipeline tests).
fn pipeline_diagnostics(language: &str, source: &str) -> Vec<Diagnostic> {
    pipeline_diagnostics_at(
        language,
        "file:///workspace/project/pages/Index.ets",
        source,
    )
}

/// Full-pipeline diagnostics for one in-memory document at an explicit URI, so
/// a caller can compare two extensions through the same stage.
fn pipeline_diagnostics_at(language: &str, uri: &str, source: &str) -> Vec<Diagnostic> {
    let mut host = AnalysisHost::new(
        Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/workspace/project"),
            workspace_uri: "file:///workspace/project".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "p4.4b-gating".to_string(),
        }),
        Arc::new(SdkModel::empty()),
    );
    host.open(Document::from_lsp(uri, language, 1, source));
    internal_diagnostics(&host.snapshot(), uri)
}

/// Whitespace or a comment between a class name and its `<…>` list must not
/// hide the declared type parameters: the construct site's 2558 count reads
/// the list lowered from the class header.
#[test]
fn spaced_class_type_parameters_keep_the_declared_count() {
    for source in [
        "class A <T> { y?: T; }\nnew A<number, string>();",
        "class A/*c*/<T> { y?: T; }\nnew A<number, string>();",
    ] {
        assert_eq!(codes(source), vec![2558], "{source}");
    }
}
