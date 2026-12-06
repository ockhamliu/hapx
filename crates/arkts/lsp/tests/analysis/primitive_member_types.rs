//! The primitive and literal member surface.
//!
//! Two halves of one surface:
//!
//! * **member types** — the reference gives a primitive receiver
//!   its **wrapper interface**'s members and a literal receiver its wrapper's,
//!   so a member's call result is a value the shared `return` relation can
//!   read;
//! * **existence** — that interface is closed in
//!   `analysis::member_lookup` name for name against the pinned
//!   `lib.esnext.d.ts`, so a name outside it (and outside `Object.prototype`)
//!   is the reference's TS 2339 (`function f(n: number) { return n.length; }`),
//!   while `function f(s: string) { return s.length; }` stays silent.
//!
//! `analysis::member_lookup`'s tables are both facts' one source:
//! `analysis::infer`'s member read and the checker's TS 2339 rule consume the
//! same verdict, so this file measures the surface row by row instead of
//! re-deriving it. The existence half also converges `flow-discriminant-leaf-
//! mismatch` ('s registered fail-closed item): its narrowed `number`
//! receiver now answers 2339, and the `flow` batch and registry pin that.
//!
//! # Reference identity
//!
//! * `positives` — the reference's answer, byte for byte, as
//!   `(code, start, end, message)`. The `p-batch-narrow-mismatch` row is the
//!   committed oracle case and is also cross-checked against the committed
//!   DevEco baseline by [`the_batch_row_reproduces_the_committed_baseline`];
//!   every other row was measured with the committed read-only oracle
//!   (`tests/reference/types/type_oracle.js`) against the pinned compiler
//!   shipped with DevEco 26.0.0.851 — `compilerSha256`
//!   `a5edb97fa194adb6a0cb4dd45ec924371c98982e051303c580dec3721169d514`,
//!   package `4.9.5-h1.AllScenario.devecostudio.r578`, `strict` +
//!   `lib.esnext.d.ts` — and is not claimed to be DevEco-`standardIndex`
//!   identical.
//! * `silent` — shapes the reference accepts (measured with the same probe).
//!   The native checker must report nothing on any of them; several are
//!   committed oracle cases of the `flow` batch, so a regression here reddens
//!   the batch test too.
//! * `fail_closed` — the reference reports and this slice deliberately stays
//!   silent. Each row records the reference's **real** code, range and message
//!   plus the precise reason, so the boundary is stated rather than implied.
//! * [`the_member_as_value_relation_positions_are_registered`] records the
//!   residual false negatives of 's review (a modelled method read as a
//!   value entering a relation), and
//!   [`the_element_access_rule_family_is_registered_separately`] keeps the
//!   reference's TS 7015 out of this rule's table.
//!
//! One row is reproducible with the committed read-only oracle (it writes
//! nothing; the manifest arrives on stdin and the answer on stdout):
//!
//! ```text
//! printf '%s' '{"schemaVersion":1,"caseKind":"type-checker","scope":"semantic",\
//! "cases":[{"id":"row","category":"primitive","expectation":"negative",\
//! "source":"function f(n: number) { return n.length; }"}]}' \
//!   | "$DEVECO/tools/node/bin/node" \
//!     crates/arkts/lsp/tests/reference/types/type_oracle.js \
//!       --typescript "$DEVECO/plugins/openharmony/ace-server/node_modules/typescript/lib/typescript.js"
//! ```
//!
//! with `$DEVECO` = `/Applications/DevEco-Studio-26.0.0.851.app/Contents` (the
//! install whose `ace-server` compiler is the pinned `a5edb97f…`).
//! * `f-number-tostring-too-many` is **partial**: the return relation's 2322 is
//!   delivered and the call relation's 2554 is not, and
//!   [`the_partially_delivered_row_is_registered`] pins both halves.

use arkts_lsp::analysis::ty::diagnostics::type_diagnostics;
use arkts_lsp::syntax::{ParseConfig, parse_with_config};

/// Every diagnostic of `source` as `(code, start, end, message)`.
fn diagnostics_of(source: &str) -> Vec<(u32, u32, u32, String)> {
    let parsed = parse_with_config(source, ParseConfig::arkts());
    type_diagnostics(&parsed)
        .into_iter()
        .map(|diagnostic| {
            (
                diagnostic.code.number(),
                u32::from(diagnostic.range.start()),
                u32::from(diagnostic.range.end()),
                diagnostic.message,
            )
        })
        .collect()
}

const STRING_TO_NUMBER: &str = "Type 'string' is not assignable to type 'number'.";
const NUMBER_TO_STRING: &str = "Type 'number' is not assignable to type 'string'.";
const NUMBER_TO_BOOLEAN: &str = "Type 'number' is not assignable to type 'boolean'.";
const BOOLEAN_TO_NUMBER: &str = "Type 'boolean' is not assignable to type 'number'.";
const NUMBER_TO_VOID: &str = "Type 'number' is not assignable to type 'void'.";
const USED_BEFORE_ASSIGNED: &str = "Variable 's' is used before being assigned.";

/// One expected diagnostic: code, start, end and message.
type Report = (u32, u32, u32, &'static str);

/// The reference's answer for the surface's delivered rows.
type Positive = (&'static str, &'static str, &'static [Report]);

#[test]
fn the_primitive_member_surface_is_measured_row_by_row() {
    let rows: &[Positive] = &[
        (
            "p-batch-narrow-mismatch",
            "function f(v: string | number): number { if (typeof v === 'number') { return v.toString(); } return 0; }",
            &[(2322, 70, 90, STRING_TO_NUMBER)],
        ),
        (
            "p-string-length-to-string",
            "function f(s: string): string { return s.length; }",
            &[(2322, 32, 48, NUMBER_TO_STRING)],
        ),
        (
            "p-string-length-to-boolean",
            "function f(s: string): boolean { return s.length; }",
            &[(2322, 33, 49, NUMBER_TO_BOOLEAN)],
        ),
        (
            "p-number-tostring-to-number",
            "function f(n: number): number { return n.toString(); }",
            &[(2322, 32, 52, STRING_TO_NUMBER)],
        ),
        (
            "p-number-tofixed-to-number",
            "function f(n: number): number { return n.toFixed(2); }",
            &[(2322, 32, 52, STRING_TO_NUMBER)],
        ),
        (
            "p-number-toprecision-to-number",
            "function f(n: number): number { return n.toPrecision(2); }",
            &[(2322, 32, 56, STRING_TO_NUMBER)],
        ),
        (
            "p-number-toexponential-to-number",
            "function f(n: number): number { return n.toExponential(2); }",
            &[(2322, 32, 58, STRING_TO_NUMBER)],
        ),
        (
            "p-number-tolocalestring-to-number",
            "function f(n: number): number { return n.toLocaleString(); }",
            &[(2322, 32, 58, STRING_TO_NUMBER)],
        ),
        (
            "p-string-charat-to-number",
            "function f(s: string): number { return s.charAt(0); }",
            &[(2322, 32, 51, STRING_TO_NUMBER)],
        ),
        (
            "p-string-touppercase-to-number",
            "function f(s: string): number { return s.toUpperCase(); }",
            &[(2322, 32, 55, STRING_TO_NUMBER)],
        ),
        (
            "p-string-trim-to-number",
            "function f(s: string): number { return s.trim(); }",
            &[(2322, 32, 48, STRING_TO_NUMBER)],
        ),
        (
            "p-string-normalize-to-number",
            "function f(s: string): number { return s.normalize(); }",
            &[(2322, 32, 53, STRING_TO_NUMBER)],
        ),
        (
            "p-string-padstart-to-number",
            "function f(s: string): number { return s.padStart(2); }",
            &[(2322, 32, 53, STRING_TO_NUMBER)],
        ),
        (
            "p-string-repeat-to-number",
            "function f(s: string): number { return s.repeat(2); }",
            &[(2322, 32, 51, STRING_TO_NUMBER)],
        ),
        (
            "p-string-replace-to-number",
            "function f(s: string): number { return s.replace('a', 'b'); }",
            &[(2322, 32, 59, STRING_TO_NUMBER)],
        ),
        (
            "p-string-replaceall-to-number",
            "function f(s: string): number { return s.replaceAll('a', 'b'); }",
            &[(2322, 32, 62, STRING_TO_NUMBER)],
        ),
        (
            "p-string-slice-to-number",
            "function f(s: string): number { return s.slice(0); }",
            &[(2322, 32, 50, STRING_TO_NUMBER)],
        ),
        (
            "p-string-concat-to-number",
            "function f(s: string): number { return s.concat('a'); }",
            &[(2322, 32, 53, STRING_TO_NUMBER)],
        ),
        (
            "p-string-substr-to-number",
            "function f(s: string): number { return s.substr(0); }",
            &[(2322, 32, 51, STRING_TO_NUMBER)],
        ),
        (
            "p-string-trimleft-to-number",
            "function f(s: string): number { return s.trimLeft(); }",
            &[(2322, 32, 52, STRING_TO_NUMBER)],
        ),
        (
            "p-string-valueof-to-number",
            "function f(s: string): number { return s.valueOf(); }",
            &[(2322, 32, 51, STRING_TO_NUMBER)],
        ),
        (
            "p-string-tostring-to-number",
            "function f(s: string): number { return s.toString(); }",
            &[(2322, 32, 52, STRING_TO_NUMBER)],
        ),
        (
            "p-string-search-to-number",
            "function f(s: string): boolean { return s.search('a'); }",
            &[(2322, 33, 54, NUMBER_TO_BOOLEAN)],
        ),
        (
            "p-string-includes-to-number",
            "function f(s: string): number { return s.includes('a'); }",
            &[(2322, 32, 55, BOOLEAN_TO_NUMBER)],
        ),
        (
            "p-string-startswith-to-number",
            "function f(s: string): number { return s.startsWith('a'); }",
            &[(2322, 32, 57, BOOLEAN_TO_NUMBER)],
        ),
        (
            "p-string-endswith-to-number",
            "function f(s: string): number { return s.endsWith('a'); }",
            &[(2322, 32, 55, BOOLEAN_TO_NUMBER)],
        ),
        (
            "p-string-charcodeat-to-string",
            "function f(s: string): string { return s.charCodeAt(0); }",
            &[(2322, 32, 55, NUMBER_TO_STRING)],
        ),
        (
            "p-string-indexof-to-string",
            "function f(s: string): string { return s.indexOf('a'); }",
            &[(2322, 32, 54, NUMBER_TO_STRING)],
        ),
        (
            "p-string-lastindexof-to-string",
            "function f(s: string): string { return s.lastIndexOf('a'); }",
            &[(2322, 32, 58, NUMBER_TO_STRING)],
        ),
        (
            "p-string-tolocalestring-to-number",
            "function f(s: string): number { return s.toLocaleString(); }",
            &[(2322, 32, 58, STRING_TO_NUMBER)],
        ),
        (
            "p-bool-tostring-to-number",
            "function f(b: boolean): number { return b.toString(); }",
            &[(2322, 33, 53, STRING_TO_NUMBER)],
        ),
        (
            "p-bigint-tostring-to-number",
            "function f(b: bigint): number { return b.toString(); }",
            &[(2322, 32, 52, STRING_TO_NUMBER)],
        ),
        (
            "p-bigint-tolocalestring-to-number",
            "function f(b: bigint): number { return b.toLocaleString(); }",
            &[(2322, 32, 58, STRING_TO_NUMBER)],
        ),
        (
            "p-symbol-tostring-to-number",
            "function f(y: symbol): number { return y.toString(); }",
            &[(2322, 32, 52, STRING_TO_NUMBER)],
        ),
        (
            "p-literal-string-charat",
            "function f(): number { return 'a'.charAt(0); }",
            &[(2322, 23, 44, STRING_TO_NUMBER)],
        ),
        (
            "p-literal-number-tostring",
            "function f(): number { return (1).toString(); }",
            &[(2322, 23, 45, STRING_TO_NUMBER)],
        ),
        (
            "p-literal-bool-tostring",
            "function f(): number { return true.toString(); }",
            &[(2322, 23, 46, STRING_TO_NUMBER)],
        ),
        (
            "p-literal-string-valueof-to-number",
            "function f(): number { return 'a'.valueOf(); }",
            &[(2322, 23, 44, STRING_TO_NUMBER)],
        ),
        (
            "p-number-tostring-radix",
            "function f(): number { return (1).toString(16); }",
            &[(2322, 23, 47, STRING_TO_NUMBER)],
        ),
        (
            "p-narrowed-boolean-valueof",
            "function f(v: string | boolean): number { if (typeof v !== 'boolean') { return 0; } return v.valueOf(); }",
            &[(2322, 84, 103, BOOLEAN_TO_NUMBER)],
        ),
        (
            "p-narrowed-string-length-to-string",
            "function f(v: string | number): string { if (typeof v === 'number') { return ''; } return v.length; }",
            &[(2322, 83, 99, NUMBER_TO_STRING)],
        ),
        (
            "p-decl-annotation-length-wrong",
            "let s: string;\nconst n: string = s.length;",
            &[
                (2322, 21, 22, NUMBER_TO_STRING),
                (2454, 33, 34, USED_BEFORE_ASSIGNED),
            ],
        ),
        (
            "p-void-return-length",
            "function f(s: string): void { return s.length; }",
            &[(2322, 30, 46, NUMBER_TO_VOID)],
        ),
        (
            // Delivered by union member projection: the member is
            // read across the receiver's union (each constituent resolves the
            // primitive surface), so the call result is `string` and the
            // `: number` return is the reference's 2322.
            // `fail_closed` row for this shape moved here when that slice
            // landed — the 2339 half of a union receiver stays refused (a
            // per-constituent record this verdict does not reproduce).
            "p-union-unnarrowed-tostring",
            "function f(v: string | number): number { return v.toString(); }",
            &[(2322, 41, 61, STRING_TO_NUMBER)],
        ),
        // ----: the existence half -------------------------------
        //
        // Every row below is the reference's TS 2339 on the receiver's own
        // spelling, measured with the committed oracle. The `n.length` /
        // `s.length` contrast is the headline: the same member name is
        // reported on `number` and accepted on `string`, because `length` is
        // declared by `String`'s pinned interface and not by `Number`'s.
        (
            "p-number-length-2339",
            "function f(n: number) { return n.length; }",
            &[(
                2339,
                33,
                39,
                "Property 'length' does not exist on type 'number'.",
            )],
        ),
        (
            "p-string-zzz-2339",
            "function f(s: string): number { return s.zzz; }",
            &[(
                2339,
                41,
                44,
                "Property 'zzz' does not exist on type 'string'.",
            )],
        ),
        (
            // The access's own type is the recovery marker, so the 2339 is the
            // only report: no 2322 is fabricated on top of it.
            "p-string-zzz-call-2339",
            "function f(s: string): number { return s.zzz(); }",
            &[(
                2339,
                41,
                44,
                "Property 'zzz' does not exist on type 'string'.",
            )],
        ),
        (
            // The pinned 4.9.5 lib does not declare `isWellFormed`, so the
            // closed surface proves it absent (it is not an unmodelled member).
            "p-string-iswellformed-2339",
            "function f(s: string): number { return s.isWellFormed(); }",
            &[(
                2339,
                41,
                53,
                "Property 'isWellFormed' does not exist on type 'string'.",
            )],
        ),
        (
            // `__proto__` is not one of the seven `Object.prototype` members
            // the pinned `Object` interface declares, so it stays reportable —
            // the same polarity the object-literal rule records.
            "p-string-proto-2339",
            "function f(s: string): number { return s.__proto__; }",
            &[(
                2339,
                41,
                50,
                "Property '__proto__' does not exist on type 'string'.",
            )],
        ),
        (
            "p-bool-zzz-2339",
            "function f(b: boolean): number { return b.zzz; }",
            &[(
                2339,
                42,
                45,
                "Property 'zzz' does not exist on type 'boolean'.",
            )],
        ),
        (
            "p-bool-length-2339",
            "function f(b: boolean): number { return b.length; }",
            &[(
                2339,
                42,
                48,
                "Property 'length' does not exist on type 'boolean'.",
            )],
        ),
        (
            "p-bigint-zzz-2339",
            "function f(b: bigint): number { return b.zzz; }",
            &[(
                2339,
                41,
                44,
                "Property 'zzz' does not exist on type 'bigint'.",
            )],
        ),
        (
            "p-symbol-zzz-2339",
            "function f(y: symbol): number { return y.zzz; }",
            &[(
                2339,
                41,
                44,
                "Property 'zzz' does not exist on type 'symbol'.",
            )],
        ),
        (
            // The `object` type's own set is empty and its apparent members
            // are exactly `Object.prototype`'s (probed), so the surface is
            // closed for it too.
            "p-object-zzz-2339",
            "function f(o: object): number { return o.zzz; }",
            &[(
                2339,
                41,
                44,
                "Property 'zzz' does not exist on type 'object'.",
            )],
        ),
        (
            "p-object-const-annotation-2339",
            "const o: object = { a: 1 };\nconst x = o.zzz;",
            &[(
                2339,
                40,
                43,
                "Property 'zzz' does not exist on type 'object'.",
            )],
        ),
        // ---- literal receivers: the wrapper's set, the literal's spelling --
        (
            // A literal receiver answers its wrapper's surface, but the 2339
            // names the receiver's own type: `1`, not `number`.
            "p-literal-number-length-2339",
            "function f(): number { return (1).length; }",
            &[(
                2339,
                34,
                40,
                "Property 'length' does not exist on type '1'.",
            )],
        ),
        (
            "p-literal-string-zzz-2339",
            "function f(): number { return 'a'.zzz; }",
            &[(
                2339,
                34,
                37,
                "Property 'zzz' does not exist on type '\"a\"'.",
            )],
        ),
        (
            "p-literal-bool-length-2339",
            "function f(): number { return true.length; }",
            &[(
                2339,
                35,
                41,
                "Property 'length' does not exist on type 'true'.",
            )],
        ),
        (
            "p-literal-bigint-length-2339",
            "function f(): number { return 1n.length; }",
            &[(
                2339,
                33,
                39,
                "Property 'length' does not exist on type '1n'.",
            )],
        ),
        (
            // A `const` binding keeps its literal type; a `let` widens, and
            // the message follows each (`1` vs `number`).
            "p-const-number-literal-length-2339",
            "const n = 1;\nconst x = n.length;",
            &[(
                2339,
                25,
                31,
                "Property 'length' does not exist on type '1'.",
            )],
        ),
        (
            "p-let-number-length-2339",
            "let n = 1;\nconst x = n.length;",
            &[(
                2339,
                23,
                29,
                "Property 'length' does not exist on type 'number'.",
            )],
        ),
        (
            "p-const-string-literal-zzz-2339",
            "const s = 'a';\nconst x = s.zzz;",
            &[(
                2339,
                27,
                30,
                "Property 'zzz' does not exist on type '\"a\"'.",
            )],
        ),
        (
            "p-literal-annotation-zzz-2339",
            "function f(s: 'a') { return s.zzz; }",
            &[(
                2339,
                30,
                33,
                "Property 'zzz' does not exist on type '\"a\"'.",
            )],
        ),
        (
            "p-narrowed-literal-zzz-2339",
            "function f(v: 'a' | 'b') { if (v === 'a') { return v.zzz; } return 0; }",
            &[(
                2339,
                53,
                56,
                "Property 'zzz' does not exist on type '\"a\"'.",
            )],
        ),
        // ---- a narrowed union is a single primitive, not a union -----------
        (
            // The 2339 half of a *union* receiver stays refused, but narrowing
            // to one primitive is a single closed surface and reports.
            "p-narrowed-number-length-2339",
            "function f(v: string | number): number { if (typeof v === 'number') { return v.length; } return 0; }",
            &[(
                2339,
                79,
                85,
                "Property 'length' does not exist on type 'number'.",
            )],
        ),
        (
            "p-narrowed-string-zzz-2339",
            "function f(v: string | number): number { if (typeof v === 'string') { return v.zzz; } return 0; }",
            &[(
                2339,
                79,
                82,
                "Property 'zzz' does not exist on type 'string'.",
            )],
        ),
        (
            "p-narrowed-else-string-zzz-2339",
            "function f(v: string | number): number { if (typeof v === 'number') { return 0; } return v.zzz; }",
            &[(
                2339,
                91,
                94,
                "Property 'zzz' does not exist on type 'string'.",
            )],
        ),
        (
            // `__proto__` is not one of the seven `Object.prototype` members
            // the pinned `Object` interface declares, on the `object` type
            // either: the reference reports the same 2339 it reports for a
            // string receiver.
            "p-object-proto-2339",
            "function f(o: object) { return o.__proto__; }",
            &[(
                2339,
                33,
                42,
                "Property '__proto__' does not exist on type 'object'.",
            )],
        ),
        (
            "p-null-narrowed-string-zzz-2339",
            "function f(v: string | null): number { if (v === null) { return 0; } return v.zzz; }",
            &[(
                2339,
                78,
                81,
                "Property 'zzz' does not exist on type 'string'.",
            )],
        ),
    ];
    assert!(
        rows.len() >= 65,
        "the whole modelled surface is replayed, not one fixture: {}",
        rows.len()
    );
    for (name, source, expected) in rows {
        let found = diagnostics_of(source);
        assert_eq!(
            found.len(),
            expected.len(),
            "{name}: diagnostic count: {found:?}"
        );
        for (diagnostic, (code, start, end, message)) in found.iter().zip(expected.iter()) {
            assert_eq!(
                (diagnostic.0, diagnostic.1, diagnostic.2),
                (*code, *start, *end),
                "{name}: code and range"
            );
            assert_eq!(diagnostic.3.as_str(), *message, "{name}: message");
        }
    }
}

#[test]
fn the_batch_row_reproduces_the_committed_baseline() {
    // The one row whose identity is the committed DevEco compiler, not the
    // 4.9.5 probe: the oracle baseline's code, range and message, byte for byte.
    const BASELINE: &str = include_str!("../reference/types/type_baseline.json");
    const CASES: &str = include_str!("../reference/types/type_cases.json");
    let cases: serde_json::Value = serde_json::from_str(CASES).expect("type_cases.json");
    let source = cases["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .find(|case| case["id"].as_str() == Some("flow-narrow-mismatch"))
        .and_then(|case| case["source"].as_str())
        .expect("flow-narrow-mismatch source");
    let baseline: serde_json::Value = serde_json::from_str(BASELINE).expect("type_baseline.json");
    let expected = baseline["results"]
        .as_array()
        .expect("results")
        .iter()
        .find(|result| result["id"].as_str() == Some("flow-narrow-mismatch"))
        .expect("flow-narrow-mismatch baseline")["semanticDiagnostics"]
        .as_array()
        .expect("semanticDiagnostics")
        .clone();
    assert_eq!(expected.len(), 1, "the baseline records one report");
    let found = diagnostics_of(source);
    assert_eq!(found.len(), 1, "one native report: {found:?}");
    let (code, start, end, message) = &found[0];
    assert_eq!(
        u64::from(*code),
        expected[0]["code"].as_u64().expect("code"),
        "code"
    );
    assert_eq!(
        (u64::from(*start), u64::from(*end)),
        (
            expected[0]["startOffset"].as_u64().expect("start"),
            expected[0]["endOffset"].as_u64().expect("end")
        ),
        "range"
    );
    assert_eq!(
        message.as_str(),
        expected[0]["message"].as_str().expect("message"),
        "message"
    );
}

#[test]
fn the_accepted_rows_stay_silent() {
    // Every row is the reference's acceptance (read-only TS 4.9.5 probe). A
    // diagnostic on any of them is a false positive, the worst direction this
    // surface can fail in.
    let rows: &[(&str, &str)] = &[
        (
            "s-string-localecompare-to-number",
            "function f(s: string): number { return s.localeCompare('a'); }",
        ),
        (
            "s-target-legal-else",
            "function f(v: string | number): string { if (typeof v === 'number') { return v.toString(); } return v; }",
        ),
        (
            "s-flow-typeof-narrow",
            "function f(v: string | number): number { if (typeof v === 'string') { return v.length; } return v; }",
        ),
        (
            "s-string-length-to-number",
            "function f(s: string): number { return s.length; }",
        ),
        (
            "s-number-tostring-to-string",
            "function f(n: number): string { return n.toString(); }",
        ),
        (
            "s-number-valueof-to-number",
            "function f(n: number): number { return n.valueOf(); }",
        ),
        (
            "s-number-tofixed-to-string",
            "function f(n: number): string { return n.toFixed(2); }",
        ),
        (
            "s-number-tofixed-zero-args",
            "function f(n: number): string { return n.toFixed(); }",
        ),
        (
            "s-string-charat-to-string",
            "function f(s: string): string { return s.charAt(0); }",
        ),
        (
            "s-string-charcodeat-to-number",
            "function f(s: string): number { return s.charCodeAt(0); }",
        ),
        (
            "s-string-indexof-to-number",
            "function f(s: string): number { return s.indexOf('a'); }",
        ),
        (
            "s-string-slice-to-string",
            "function f(s: string): string { return s.slice(0, 1); }",
        ),
        (
            "s-string-padstart-to-string",
            "function f(s: string): string { return s.padStart(2, '0'); }",
        ),
        (
            "s-string-replace-to-string",
            "function f(s: string): string { return s.replace('a', 'b'); }",
        ),
        (
            "s-string-includes-to-boolean",
            "function f(s: string): boolean { return s.includes('a'); }",
        ),
        (
            "s-bool-valueof-to-boolean",
            "function f(b: boolean): boolean { return b.valueOf(); }",
        ),
        (
            "s-bigint-valueof-to-bigint",
            "function f(b: bigint): bigint { return b.valueOf(); }",
        ),
        (
            "s-symbol-valueof-to-symbol",
            "function f(y: symbol): symbol { return y.valueOf(); }",
        ),
        (
            "s-literal-string-length-to-number",
            "function f(): number { return 'abc'.length; }",
        ),
        (
            "s-literal-string-valueof-to-string",
            "function f(): string { return 'a'.valueOf(); }",
        ),
        (
            "s-literal-number-tostring-to-string",
            "function f(): string { return (1).toString(); }",
        ),
        (
            "s-literal-bool-valueof-to-boolean",
            "function f(): boolean { return true.valueOf(); }",
        ),
        (
            "s-narrowed-string-length",
            "function f(v: string | number): number { if (typeof v !== 'string') { return 0; } return v.length; }",
        ),
        (
            "s-optional-chain-string",
            "function f(s: string | null): number { if (s === null) { return 0; } return s.length; }",
        ),
        (
            "s-element-access-length",
            "function f(s: string): number { return s['length']; }",
        ),
        (
            "s-any-tostring-to-number",
            "function f(a: any): number { return a.toString(); }",
        ),
        (
            "s-any-missing-member",
            "function f(a: any): number { return a.zzz; }",
        ),
        (
            "s-any-length",
            "function f(a: any): number { return a.length; }",
        ),
        (
            "s-string-member-as-value",
            "function f(s: string): string { const g = s.toString; return g(); }",
        ),
        (
            "s-string-member-as-value-wrong-target",
            "function f(s: string): () => string { return s.toString; }",
        ),
        (
            "s-number-tofixed-as-value",
            "function f(n: number): (a?: number) => string { return n.toFixed; }",
        ),
        (
            "s-string-split-to-stringarray",
            "function f(s: string): string[] { return s.split(','); }",
        ),
        // ----: declared-but-unmodelled members stay silent ------
        //
        // The existence half makes these *present*; their types leave the
        // modelled vocabulary, so a report here would be a false positive.
        (
            "s-string-anchor-declared",
            "function f(s: string): string { return s.anchor('a'); }",
        ),
        (
            "s-string-fontsize-declared",
            "function f(s: string): string { return s.fontsize(1); }",
        ),
        (
            "s-string-sub-declared",
            "function f(s: string): string { return s.sub(); }",
        ),
        (
            "s-string-bold-declared",
            "function f(s: string): void { s.bold(); }",
        ),
        (
            "s-string-link-declared",
            "function f(s: string): void { s.link('u'); }",
        ),
        (
            "s-string-strike-declared",
            "function f(s: string): void { s.strike(); }",
        ),
        (
            "s-string-sup-declared",
            "function f(s: string): void { s.sup(); }",
        ),
        (
            "s-literal-annotation-anchor-declared",
            "function f(s: 'a'): string { return s.anchor('b'); }",
        ),
        (
            "s-string-hasownproperty-declared",
            "function f(s: string): boolean { return s.hasOwnProperty('a'); }",
        ),
        (
            "s-object-tostring-declared",
            "function f(o: object): string { return o.toString(); }",
        ),
        (
            "s-object-hasownproperty-declared",
            "function f(o: object): boolean { return o.hasOwnProperty('a'); }",
        ),
        (
            "s-object-tolocalestring-declared",
            "function f(o: object): void { o.toLocaleString(); }",
        ),
        (
            // An alias receiver is a named reference at this stage, so the
            // verdict refuses it; the access is legal either way.
            "s-alias-string-length",
            "type S = string;\nfunction f(s: S): number { return s.length; }",
        ),
    ];
    assert!(
        rows.len() >= 42,
        "the accepted surface is replayed broadly: {}",
        rows.len()
    );
    for (name, source) in rows {
        let found = diagnostics_of(source);
        assert!(
            found.is_empty(),
            "{name}: the reference accepts this, found {found:?}"
        );
    }
}

/// The reference's answer for a refused row: code, range and message, plus
/// why this slice stays silent.
type Refused = (
    &'static str,
    &'static str,
    (u32, u32, u32),
    &'static str,
    &'static str,
);

#[test]
fn the_refused_boundary_is_measured_and_fail_closed() {
    // Every row is the reference's **real** answer — code, byte range and full
    // message, measured with the committed oracle — and this slice's silence.
    // The reason column is the boundary statement, not a restatement of the
    // row: a reader can tell a declared-but-unmodelled name from a refused
    // receiver without re-deriving the tables.
    let rows: &[Refused] = &[
        (
            "f-string-split-to-number",
            "function f(s: string): number { return s.split(','); }",
            (2322, 32, 52),
            "Type 'string[]' is not assignable to type 'number'.",
            "`split` is declared by the pinned `String` interface but its `string[]` result leaves the modelled vocabulary, so the name answers `Indeterminate` (presence without a type) and the reference's 2322 stays a registered false negative",
        ),
        (
            "f-string-at-to-number",
            "function f(s: string): number { return s.at(0); }",
            (2322, 32, 47),
            "Type 'string | undefined' is not assignable to type 'number'.\n  Type 'undefined' is not assignable to type 'number'.",
            "`at` is declared with a `string | undefined` result: present, unmodelled, so the whole two-line 2322 is a registered false negative",
        ),
        (
            "f-string-codepointat-to-number",
            "function f(s: string): number { return s.codePointAt(0); }",
            (2322, 32, 56),
            "Type 'number | undefined' is not assignable to type 'number'.\n  Type 'undefined' is not assignable to type 'number'.",
            "`codePointAt` is declared with a `number | undefined` result: present, unmodelled",
        ),
        (
            "f-symbol-description",
            "function f(y: symbol): string { return y.description; }",
            (2322, 32, 53),
            "Type 'string | undefined' is not assignable to type 'string'.\n  Type 'undefined' is not assignable to type 'string'.",
            "`Symbol#description` is declared with a `string | undefined` result: present, unmodelled",
        ),
        (
            "f-string-hasownproperty-to-number",
            "function f(s: string): number { return s.hasOwnProperty('a'); }",
            (2322, 32, 61),
            "Type 'boolean' is not assignable to type 'number'.",
            "`hasOwnProperty` is `Object.prototype`'s, not the wrapper's own modelled slice — the same interface boundary `member_lookup::OBJECT_PROTOTYPE_MEMBERS` states for object literals; the name is present, so it is never a 2339",
        ),
        (
            // 's non-blocking row: the Object-backed
            // `toLocaleString` on `symbol`, measured like its `boolean`
            // sibling. `Object.prototype`'s members are present but unmodelled,
            // so the whole two-line 2322 is a registered false negative.
            "f-symbol-tolocalestring-to-number",
            "function f(y: symbol): number { return y.toLocaleString(); }",
            (2322, 32, 58),
            "Type 'string' is not assignable to type 'number'.",
            "`Symbol#toLocaleString` is `Object.prototype`'s (the pinned `Symbol` interface declares only `description`/`toString`/`valueOf`), so the name is present but unmodelled; the reference's 2322 is a registered false negative",
        ),
        (
            "f-boolean-tolocalestring-to-number",
            "function f(b: boolean): number { return b.toLocaleString(); }",
            (2322, 33, 59),
            "Type 'string' is not assignable to type 'number'.",
            "`toLocaleString` on `boolean` is `Object.prototype`'s, not the wrapper's own interface; present, unmodelled",
        ),
        (
            "f-string-repeat-no-arg",
            "function f(s: string): string { return s.repeat(); }",
            (2554, 41, 49),
            "Expected 1 arguments, but got 0.",
            "the modelled signature accepts every argument list; the call relation's arity rule is not this verdict's, so no 2554 is fabricated",
        ),
        (
            "f-string-tostring-extra-arg",
            "function f(s: string): string { return s.toString(16); }",
            (2554, 50, 52),
            "Expected 0 arguments, but got 1.",
            "the modelled signature accepts every argument list, so the reference's 2554 on the count is not fabricated",
        ),
        (
            "f-string-charat-extra-arg",
            "function f(s: string): string { return s.charAt(0, 1); }",
            (2554, 51, 52),
            "Expected 1 arguments, but got 2.",
            "the modelled signature accepts every argument list, so the reference's 2554 on the count is not fabricated",
        ),
        (
            "f-unknown-tostring",
            "function f(u: unknown): number { return u.toString(); }",
            (18046, 40, 41),
            "'u' is of type 'unknown'.",
            "`unknown` is refused: `any` and `unknown` intern to one type here, so neither can be told from the other at this stage; the reference's 18046 is a different rule",
        ),
        (
            "f-object-tostring-to-number",
            "function f(o: object): number { return o.toString(); }",
            (2322, 32, 52),
            "Type 'string' is not assignable to type 'number'.",
            "the `object` surface is closed for existence, but its inherited `toString` has no modelled type — present, unmodelled, so the reference's 2322 is a registered false negative",
        ),
        (
            "f-never-tostring-2339",
            "function f(n: never): number { return n.toString(); }",
            (2339, 40, 48),
            "Property 'toString' does not exist on type 'never'.",
            "a `never` receiver is refused by this verdict, exactly as it was before this slice",
        ),
        (
            "f-void-length-2339",
            "function f(): void { const x = (undefined as void).length; }",
            (2339, 51, 57),
            "Property 'length' does not exist on type 'void'.",
            "a `void` receiver is refused; the reference's 2339 is a registered false negative",
        ),
        (
            "f-union-string-length-2339",
            "function f(v: string | number): number { return v.length; }",
            (2339, 50, 56),
            "Property 'length' does not exist on type 'string | number'.\n  Property 'length' does not exist on type 'number'.",
            "a union receiver is refused because the reference pairs it with a per-constituent second line; a narrowed single constituent does report (see `p-narrowed-number-length-2339`)",
        ),
        (
            "f-union-string-zzz-2339",
            "function f(v: string | number): number { return v.zzz; }",
            (2339, 50, 53),
            "Property 'zzz' does not exist on type 'string | number'.\n  Property 'zzz' does not exist on type 'string'.",
            "the union refusal again, with the other failing constituent's line",
        ),
        (
            "f-alias-string-zzz-2339",
            "type S = string;\nfunction f(s: S): number { return s.zzz; }",
            (2339, 53, 56),
            "Property 'zzz' does not exist on type 'string'.",
            "a local `type` alias is expanded by the display read (), but the parameter's annotation interns a named reference at this stage and the verdict refuses every named reference; the alias-expansion prerequisite is registered in `MEMBER_COVERAGE`",
        ),
    ];
    for (name, source, (code, start, end), message, reason) in rows {
        assert!(
            *code != 0,
            "{name}: a refused row records the reference code"
        );
        assert!(*end >= *start, "{name}: a refused row records a real range");
        assert!(
            !message.is_empty() && !reason.is_empty(),
            "{name}: a refused row records the reference's real message and the reason"
        );
        let found = diagnostics_of(source);
        assert!(
            found.is_empty(),
            "{name}: this slice stays silent, found {found:?}"
        );
    }
}

/// The reference's answer for one member-as-value row: name, source, code and
/// range, and the reference's message.
type MemberAsValue = (&'static str, &'static str, (u32, u32, u32), &'static str);

#[test]
fn the_member_as_value_relation_positions_are_registered() {
    //  review named seven unregistered false negatives: a **modelled
    // method read as a value** entering a relation position (`const h: string =
    // s.toString`, a void `return`, a call argument). The reference relates the
    // read's function type — `() => string` / `() => number`, its own spelling
    // of the declared signature — while this stage keeps the read `Found` but
    // its assignability relation refuses a function-typed source. Every row is
    // therefore a **registered** false negative in the conservative direction;
    // the rows pin the reference polarity so the gap cannot be forgotten and a
    // future relation slice must update this table in the same commit.
    let rows: &[MemberAsValue] = &[
        (
            "mv-init-string",
            "function f(s: string): void { const h: string = s.toString; }",
            (2322, 48, 58),
            "Type '() => string' is not assignable to type 'string'.",
        ),
        (
            "mv-init-number",
            "function f(s: string): void { const h: number = s.toString; }",
            (2322, 36, 37),
            "Type '() => string' is not assignable to type 'number'.",
        ),
        (
            "mv-void-return",
            "function f(s: string): void { return s.toString; }",
            (2322, 30, 48),
            "Type '() => string' is not assignable to type 'void'.",
        ),
        (
            "mv-call-arg-number",
            "function g(h: () => number): void {}\nfunction f(s: string): void { g(s.toString); }",
            (2345, 69, 79),
            "Argument of type '() => string' is not assignable to parameter of type '() => number'.\n  Type 'string' is not assignable to type 'number'.",
        ),
        (
            "mv-call-arg-valueof",
            "function g(h: () => string): void {}\nfunction f(n: number): void { g(n.valueOf); }",
            (2345, 69, 78),
            "Argument of type '() => number' is not assignable to parameter of type '() => string'.\n  Type 'number' is not assignable to type 'string'.",
        ),
    ];
    for (name, source, (code, start, end), message) in rows {
        assert!(
            *code != 0 && *end >= *start && !message.is_empty(),
            "{name}: evidence"
        );
        let found = diagnostics_of(source);
        assert!(
            found.is_empty(),
            "{name}: registered false negative in the conservative direction, found {found:?}"
        );
    }
}

#[test]
fn the_element_access_rule_family_is_registered_separately() {
    //  review caught this row's name/reason claiming element access
    // while its source was the **dot** spelling. They are two rule families:
    // `s.zzz` is this verdict's TS 2339 (delivered), `s['zzz']` is the
    // reference's TS 7015 under `strict`/`noImplicitAny` (an index-signature
    // rule this verdict does not own), and `s['length']` is accepted by both.
    let reference_7015 = (
        7015,
        41,
        46,
        "Element implicitly has an 'any' type because index expression is not of type 'number'.",
    );
    let bracketed = "function f(s: string): number { return s['zzz']; }";
    assert_eq!(
        (reference_7015.0, reference_7015.1, reference_7015.2),
        (7015, 41, 46)
    );
    assert!(
        diagnostics_of(bracketed).is_empty(),
        "the 7015 family is not this verdict's; a 2339 here would be a false positive"
    );
    assert!(
        diagnostics_of("function f(s: string): number { return s['length']; }").is_empty(),
        "a bracketed declared member is accepted"
    );
    // The dot spelling of the same name is the existence half this file pins.
    assert_eq!(
        diagnostics_of("function f(s: string): number { return s.zzz; }"),
        vec![(
            2339,
            41,
            44,
            "Property 'zzz' does not exist on type 'string'.".to_string()
        )]
    );
}

#[test]
fn the_nullish_receiver_boundary_reports_its_own_rule() {
    // `null`/`undefined` receivers are refused by the verdict, and that is the
    // reference's own polarity: it reports the **nullish** code, never a 2339
    // for the member. Asserting the exact native answer keeps a future
    // "report everything absent" widening from fabricating a 2339 here.
    for (source, expected) in [
        (
            "function f(n: null): number { return n.length; }",
            vec![(18047, 37, 38, "'n' is possibly 'null'.".to_string())],
        ),
        (
            "function f(u: undefined): number { return u.length; }",
            vec![(18048, 42, 43, "'u' is possibly 'undefined'.".to_string())],
        ),
    ] {
        assert_eq!(diagnostics_of(source), expected, "{source}");
    }
}

#[test]
fn the_optional_receiver_keeps_its_2339_open() {
    // `v?: string` is `string | undefined`: the nullish rule reports 18048 and
    // the reference **also** reports the member 2339 on the `string`
    // constituent. Native answers the first and not the second, so this row is
    // partially delivered and recorded as such rather than claimed closed.
    let source = "function f(v?: string): number { return v.zzz; }";
    assert_eq!(
        diagnostics_of(source),
        vec![(18048, 40, 41, "'v' is possibly 'undefined'.".to_string())],
        "the member 2339@42..45 stays a registered false negative"
    );
}

#[test]
fn the_number_and_string_receivers_are_a_contrast() {
    // The issue's headline, pinned as its own case: the same member name is
    // reported on `number` and accepted on `string`.
    assert_eq!(
        diagnostics_of("function f(n: number) { return n.length; }"),
        vec![(
            2339,
            33,
            39,
            "Property 'length' does not exist on type 'number'.".to_string()
        )],
        "`length` is not on `Number`'s pinned interface"
    );
    assert!(
        diagnostics_of("function f(s: string) { return s.length; }").is_empty(),
        "`length` is on `String`'s pinned interface"
    );
}

#[test]
fn the_partially_delivered_row_is_registered() {
    // The modelled signature describes the member's result, not its parameter
    // list, so the return relation's 2322 is delivered while the call
    // relation's 2554 is not.
    let found = diagnostics_of("function f(): number { return (1).toString(16, 2); }");
    assert_eq!(found.len(), 1, "only the return relation fires: {found:?}");
    assert_eq!((found[0].0, found[0].1, found[0].2), (2322, 23, 50));
    assert_eq!(
        found[0].3.as_str(),
        "Type 'string' is not assignable to type 'number'."
    );
}

/// **A source file's top-level `interface String`/`Number`/`Object` is local**
///
/// The committed DevEco LSP (`standardIndex.js`, SHA-256 `9b189bd4…e535`)
/// treats a project **source** `.ets`/`.ts` script's top-level `interface
/// String { foo }` as a local declaration: it reports TS 2339 for `s.foo` both
/// in the same file and across source files. Only `.d.ets`/`.d.ts` declaration
/// files contribute script-level globals, plus a top-level `declare global`
/// block member. The single-file TypeScript `type_oracle` accepts the source
/// script spelling because it compiles the file as a global program — that is
/// a **口径 difference**, not a pass, and the standardIndex oracle is the
/// reference for this rule.
///
/// So the type stage's file-local fact records no augmentation from a source
/// script, and every access keeps the pinned surface's 2339. The declaration
/// file forms (`interface String`/`Object`/index signature/`extends`) are
/// measured through the snapshot fact in `nonexistent_member.rs`.
#[test]
fn a_source_script_interface_is_local_and_closes_nothing() {
    for (source, (code, start, end, message)) in [
        (
            "interface String { foo(): string; }\nfunction f(s: string): number { return s.foo(); }",
            (
                2339,
                77,
                80,
                "Property 'foo' does not exist on type 'string'.",
            ),
        ),
        (
            "interface String { foo(): string; }\nfunction f(s: string): number { return s.zzz; }",
            (
                2339,
                77,
                80,
                "Property 'zzz' does not exist on type 'string'.",
            ),
        ),
        (
            "interface Number { bar(): number; }\nfunction f(n: number): number { return n.length; }",
            (
                2339,
                77,
                83,
                "Property 'length' does not exist on type 'number'.",
            ),
        ),
        (
            "interface Object { bar: number; }\nfunction f(o: object): number { return o.zzz; }",
            (
                2339,
                75,
                78,
                "Property 'zzz' does not exist on type 'object'.",
            ),
        ),
        (
            "interface Object { bar: number; }\nconst o = { a: 1 };\nconst n = o.bar;",
            (
                2339,
                66,
                69,
                "Property 'bar' does not exist on type '{ a: number; }'.",
            ),
        ),
    ] {
        assert_eq!(
            diagnostics_of(source),
            vec![(code, start, end, message.to_string())],
            "a source script's interface is local: {source:?}"
        );
    }

    // A `namespace` member is local for the same reason.
    assert_eq!(
        diagnostics_of(
            "namespace N { interface String { foo(): string; } }\nfunction f(s: string): number { return s.zzz; }"
        ),
        vec![(
            2339,
            93,
            96,
            "Property 'zzz' does not exist on type 'string'.".to_string()
        )],
        "a namespace member is not global"
    );

    // A module-local interface is local.
    assert_eq!(
        diagnostics_of(
            "export const marker = 1;\ninterface String { foo(): string; }\nfunction f(s: string): number { return s.foo(); }"
        ),
        vec![(
            2339,
            102,
            105,
            "Property 'foo' does not exist on type 'string'.".to_string()
        )],
        "a module-local interface is not global"
    );

    // A top-level `declare global` block **is** an explicit global
    // augmentation: the reference compiler accepts `s.foo`, and only the
    // unrelated name reports. (The Rust parser renders this spelling through
    // its own 1005 recovery; the full-checker path is pinned on the valid
    // declaration-file fixtures in `nonexistent_member.rs`.)
    assert!(
        diagnostics_of(
            "export {};\ndeclare global { interface String { foo(): string; } }\nfunction f(s: string): string { return s.foo(); }"
        )
        .is_empty(),
        "a declare-global member augments the built-in (reference: accepted)"
    );
    assert_eq!(
        diagnostics_of(
            "export {};\ndeclare global { interface String { foo(): string; } }\nfunction f(s: string): number { return s.zzz; }"
        ),
        vec![(
            2339,
            107,
            110,
            "Property 'zzz' does not exist on type 'string'.".to_string()
        )],
        "and only the added name"
    );
}
