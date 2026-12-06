//! Callable / constructable type diagnostics: TS 2349 and TS 2351
//! over the **one** call-target verdict the shared inference query computes.
//!
//! The model under test is `analysis::ty::callable` — an interned type's
//! call/construct classification — recorded per call and `new` site by
//! `analysis::infer` and consumed by `analysis::ty::diagnostics`. These tests
//! assert the stage's own output (code, UTF-16 range, message) and the query's
//! recorded verdict, never a feature-local re-classification.
//!
//! # Reference evidence
//!
//! The expected codes, anchors and messages were probed against **vanilla
//! TypeScript 4.9.5** (`strict`, `target: ES2020`), the compiler version the
//! committed checker oracle was collected with. No DevEco installation is
//! available in this environment, so the probe is *not* the DevEco build the
//! `tests/reference/types/*` baseline names; the shapes asserted here are the
//! standard checker's (probe table in `analysis::ty::callable`'s module docs).
//! Everything the probe showed this stage cannot spell faithfully stays silent
//! and is asserted as such ([`undecided`]).
//!
//! Coverage:
//!
//! * success — plain functions, function types, methods, class construction
//!   and a successful overload selection stay silent;
//! * boundary — every supported not-callable / not-constructable shape, the
//!   parenthesised anchor, UTF-16 ranges and stable order;
//! * failure — a definite verdict reports exactly once, and an undecided one
//!   (recovery, `any`/`unknown`, a union, an unresolvable named reference, a
//!   function-typed `new`) reports nothing;
//! * recovery / incomplete — a parse-recovered callee, a truncated body and an
//!   SDK-less project stay silent rather than guessing;
//! * the selected overload signature drives arity (the regression this issue
//!   fixes: the first declaration used to decide it);
//! * pipeline consistency — the LSP publish path and the closed-file
//!   `hapx check` path report the same codes, ranges and messages, across
//!   `didChange` too.
//!
//! # The second batch
//!
//! The same file also owns the construct-site half of the family:
//!
//! * `new A<number>('x')` over a **non-generic** class is one TS 2558
//!   (`Expected 0 type arguments, but got 1.`) anchored on the written list, and
//!   a generic class counts by its own declaration;
//! * a **generic constructor** infers its class type parameters from the
//!   arguments and instantiates them from a written list, so
//!   `new Box<number>('x')` is the reference's 2345 while `new Box(1)` is
//!   silent;
//! * the construct substitution's two bounds (a class parameter's `extends`
//!   clause, one parameter at two argument positions) and the class-declaration
//!   shapes whose declared surface this stage cannot reach (a class in a
//!   function body, a class expression, a namespace-qualified class) are
//!   asserted **silent** and registered as batch misses, so closing one has to
//!   delete its assertion in the same commit;
//! * the **nominal callees** (`a_class_value_call_is_the_reference_2348`,
//!   `a_class_instance_call_is_2349_and_new_is_2351`,
//!   `an_interface_answers_by_its_declared_signature_members`,
//!   `merged_interface_declarations_accumulate_their_signatures`,
//!   `a_construct_only_interface_call_is_the_reference_2348`,
//!   `a_generic_class_annotation_is_an_instance`) and the
//!   **index-signature spellings** (`an_index_signature_type_literal_keeps_the_reference_message`,
//!   `a_readonly_index_signature_keeps_its_modifier`) are this file's positive
//!   half;
//! * the **multi-candidate TS 2769** family
//!   (`a_multi_candidate_overload_group_without_a_winner_is_the_reference_2769`
//!   for the call, method and construct sites;
//!   `the_lsp_and_the_closed_file_check_agree_on_the_overload_no_match` for the
//!   pipeline) is delivered for the provable shapes, and
//!   `the_unprovable_overload_groups_stay_silent` registers the boundaries;
//! * the construct count and relation agree record for record on the LSP publish
//!   path and the closed-file checker, including `resultId` and a `didChange`
//!   repair/re-introduction.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use arkts_lsp::analysis::diagnostics::Diagnostic;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::ty::type_diagnostics;
use arkts_lsp::analysis::ty::{
    CallTargetVerdict, Indeterminate, TyInterner, call_verdict, construct_verdict,
};
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::diagnostics::{
    document_diagnostics, internal_diagnostics, to_lsp_diagnostic,
};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::{ParseConfig, parse_with_config};
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::snapshot::{document_for, single_module_project};

/// Every diagnostic the type stage produces for `source` (ArkTS mode).
fn check_types(source: &str) -> Vec<Diagnostic> {
    type_diagnostics(&parse_with_config(source, ParseConfig::arkts()))
}

/// The `(code, anchor)` pairs of a source, `anchor` being the exact source text
/// the diagnostic spans. Byte offsets are the pure stage's, which is what the
/// table's expectations are written in.
fn reports(source: &str) -> Vec<(u32, String)> {
    check_types(source)
        .iter()
        .map(|diagnostic| {
            let range = diagnostic.range;
            (
                diagnostic.code.number(),
                source[range.start().into()..range.end().into()].to_string(),
            )
        })
        .collect()
}

/// The single diagnostic of a source, with the source text it spans.
fn only(source: &str) -> (u32, String, String) {
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 1, "{source}: {diagnostics:?}");
    let diagnostic = &diagnostics[0];
    let range = diagnostic.range;
    (
        diagnostic.code.number(),
        source[range.start().into()..range.end().into()].to_string(),
        diagnostic.message.clone(),
    )
}

/// Silence, asserted with the full report in the failure message.
fn silent(source: &str) {
    let diagnostics = check_types(source);
    assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
}

// ------------------------------------------------------------ the classifier

/// The classifier alone, over the interned leaves it must tell apart. This is
/// the shared abstraction's own contract: every consumer reads it, so its
/// table is pinned here rather than only through the diagnostic that renders
/// it.
#[test]
fn the_shared_verdict_classifies_the_leaf_table() {
    let types = TyInterner::new();
    let number = types.number();
    let string = types.string();
    let boolean = types.boolean();
    let object = types.object();
    let array = types.array(number);
    let tuple = types.tuple(vec![arkts_lsp::analysis::ty::TupleField {
        ty: number,
        optional: false,
    }]);
    let literal = types.number_literal(1.0);
    let object_literal = types.object_literal(vec![arkts_lsp::analysis::ty::ObjectProp {
        name: "a".into(),
        ty: number,
        optional: false,
    }]);
    let function = types.function(vec![], types.void());
    let unknown = types.unknown();
    let error = types.error();
    let null = types.null();
    let undefined = types.undefined();
    let void = types.void();
    let never = types.never();
    let union = types.union(vec![number, function]);
    let reference = types.reference("A", Vec::new());
    let parameter = types.type_parameter("T", None);

    // Definite leaves: no call signature, no construct signature.
    for ty in [
        number,
        string,
        boolean,
        object,
        array,
        tuple,
        literal,
        object_literal,
        void,
        never,
    ] {
        assert_eq!(
            call_verdict(&types, ty),
            CallTargetVerdict::NotCallable,
            "call verdict for {ty:?}"
        );
        assert_eq!(
            construct_verdict(&types, ty),
            CallTargetVerdict::NotConstructable,
            "construct verdict for {ty:?}"
        );
    }

    // A function type is callable, and only *not provably* constructable: the
    // reference reports its TS 7009 there, a code outside this batch.
    assert_eq!(call_verdict(&types, function), CallTargetVerdict::Callable);
    assert_eq!(
        construct_verdict(&types, function),
        CallTargetVerdict::Indeterminate(Indeterminate::FunctionAsConstructor)
    );

    // Every undecided shape carries its reason, on both sides.
    let undecided = [
        (unknown, Indeterminate::Recovery),
        (error, Indeterminate::Recovery),
        (null, Indeterminate::Nullish),
        (undefined, Indeterminate::Nullish),
        (union, Indeterminate::Composite),
        (reference, Indeterminate::UnresolvedName),
        (parameter, Indeterminate::UnresolvedName),
    ];
    for (ty, reason) in undecided {
        assert_eq!(
            call_verdict(&types, ty),
            CallTargetVerdict::Indeterminate(reason),
            "call verdict for {ty:?}"
        );
        assert_eq!(
            construct_verdict(&types, ty),
            CallTargetVerdict::Indeterminate(reason),
            "construct verdict for {ty:?}"
        );
    }
}

/// The stable reason words are the observable half of the fail-closed
/// contract: a trace or a test can tell "no group" from "gave up".
#[test]
fn the_verdict_reasons_are_stable_words() {
    assert_eq!(CallTargetVerdict::Callable.reason(), "callable");
    assert_eq!(CallTargetVerdict::Constructable.reason(), "constructable");
    assert_eq!(CallTargetVerdict::NotCallable.reason(), "not-callable");
    assert_eq!(
        CallTargetVerdict::NotConstructable.reason(),
        "not-constructable"
    );
    for (reason, word) in [
        (Indeterminate::Recovery, "recovery"),
        (Indeterminate::Nullish, "nullish"),
        (Indeterminate::Composite, "composite"),
        (Indeterminate::UnresolvedName, "unresolved-name"),
        (
            Indeterminate::FunctionAsConstructor,
            "function-as-constructor",
        ),
    ] {
        assert_eq!(
            CallTargetVerdict::Indeterminate(reason).reason(),
            word,
            "reason word"
        );
    }
}

// ----------------------------------------------------------------- misc: 2349

/// The success half: every callable the model knows about stays silent, and so
/// does the constructable one.
#[test]
fn callable_and_constructable_sites_stay_silent() {
    for source in [
        // a plain function declaration
        "function f(x: number): number { return x; }\nf(1);\n",
        // a function type annotation
        "const f: (x: number) => number = (x: number) => x;\nf(1);\n",
        // a function expression and an arrow called immediately
        "const f = function (x: number): number { return x; };\nf(1);\n",
        "const g = (x: number): number => x;\nconst y: number = g(1);\n",
        // an object-literal method
        "const o = { m(x: number): number { return x; } };\no.m(1);\n",
        // a class construction and a class method
        "class A { m(x: number): number { return x; } }\nconst a = new A();\na.m(1);\n",
        "class A { constructor(x: number) {} }\nnew A(1);\n",
        // an overload group whose selection decided a candidate
        "function f(x: number): string;\nfunction f(x: string): number;\nfunction f(x: number | string): string { return ''; }\nf(1);\n",
    ] {
        silent(source);
    }
}

/// A definite non-callable callee reports TS 2349 with the reference's two-line
/// message and the callee expression as its anchor.
#[test]
fn a_definitely_non_callable_callee_reports_2349() {
    // (source, expected anchor, expected apparent type in the message)
    let table = [
        ("const n = 1;\nn();\n", "n", "Number"),
        ("const s = 'x';\ns();\n", "s", "String"),
        ("const b = true;\nb();\n", "b", "Boolean"),
        ("const g = 1n;\ng();\n", "g", "BigInt"),
        ("declare const o: object;\no();\n", "o", "{}"),
        ("const o = { a: 1 };\no();\n", "o", "{ a: number; }"),
        ("const arr = [1];\narr();\n", "arr", "number[]"),
        ("declare const t: [number];\nt();\n", "t", "[number]"),
        ("declare const v: void;\nv();\n", "v", "void"),
        ("declare const nv: never;\nnv();\n", "nv", "never"),
    ];
    for (source, anchor, apparent) in table {
        let (code, got_anchor, message) = only(source);
        assert_eq!(code, 2349, "{source}");
        assert_eq!(got_anchor, anchor, "{source}: the callee is the anchor");
        assert_eq!(
            message,
            format!(
                "This expression is not callable.\n  Type '{apparent}' has no call signatures."
            ),
            "{source}: the reference's two-line message"
        );
    }
}

/// The anchor is the callee expression *with its parentheses*, which is the
/// reference's own anchor (probed: `(n)()` reports at `(n)`), and only the
/// callee reports — no argument relation rides along, because a non-callable
/// callee has no signature to relate an argument to.
#[test]
fn the_callability_report_is_one_report_on_the_callee() {
    let (code, anchor, _) = only("const n = 1;\n(n)();\n");
    assert_eq!((code, anchor.as_str()), (2349, "(n)"));

    let (code, anchor, _) = only("const n = 1;\nn('x');\n");
    assert_eq!((code, anchor.as_str()), (2349, "n"));
    assert_eq!(
        check_types("const n = 1;\nn('x');\n").len(),
        1,
        "one callability report, no argument relation"
    );
}

/// A nested call's own report survives the outer callability report: the
/// arguments are still walked, never related to a parameter.
#[test]
fn a_nested_report_survives_the_callability_report() {
    let diagnostics =
        check_types("const n = 1;\nn(h());\nfunction h(x: number): number { return x; }\n");
    assert_eq!(
        diagnostics
            .iter()
            .map(|diagnostic| (diagnostic.code.number(), diagnostic.message.clone()))
            .collect::<Vec<_>>(),
        vec![
            (
                2349,
                "This expression is not callable.\n  Type 'Number' has no call signatures."
                    .to_string()
            ),
            (2554, "Expected 1 arguments, but got 0.".to_string()),
        ],
        "the outer callability report and the nested arity report, in source order"
    );
}

/// **Contract.** An inline **call/construct/index
/// signature** type literal is a declaration this model does not lower, so the
/// callability verdict cannot claim it has no signature. The literal is
/// answered as the recovery sentinel and neither 2349 nor 2351 fires; the
/// reference accepts these sources (probed: zero semantic diagnostics).
///
/// A literal **without** a signature is still an ordinary object type and keeps
/// its 2349/2351 (`declare const o: { a: number }; o()`), which is why the
/// lowering records the signature fact instead of failing closed on every
/// object type.
#[test]
fn inline_signature_type_literals_stay_silent() {
    for source in [
        // a call signature
        "declare const f: { (): void };\nf();\n",
        // a construct signature
        "declare const C: { new (): Date };\nnew C();\n",
        // a call signature beside properties
        "declare const f: { (): void; a: number };\nf();\n",
    ] {
        silent(source);
    }
    // The twin that must keep reporting: the same shape *without* a signature.
    let (code, anchor, _) = only("declare const o: { a: number };\no();\n");
    assert_eq!((code, anchor.as_str()), (2349, "o"));
    // An **index** signature is modelled and reports its own message now
    // so it is no longer part of this silence.
}

/// **Contract.** A `new` site relates its arguments
/// to the constructor signature the shared query selected, through the same
/// relation a call uses.
///
/// Reference anchors (probed vanilla TypeScript 4.9.5 `strict`): 2345 on the
/// argument, 2554 for too few arguments on the whole `new` expression, and 2554
/// for excess arguments on the excess span.
#[test]
fn constructor_arguments_are_checked_against_the_selected_signature() {
    // wrong argument type
    let (code, anchor, message) = only("class A { constructor(x: number) {} }\nnew A('x');\n");
    assert_eq!((code, anchor.as_str()), (2345, "'x'"), "{message}");
    assert_eq!(
        message,
        "Argument of type 'string' is not assignable to parameter of type 'number'."
    );

    // too few arguments: anchored on the whole `new` expression
    let (code, anchor, message) = only("class A { constructor(x: number) {} }\nnew A();\n");
    assert_eq!((code, anchor.as_str()), (2554, "new A()"), "{message}");
    assert_eq!(message, "Expected 1 arguments, but got 0.");

    // excess arguments against the language's implicit zero-argument
    // constructor: anchored on the excess argument
    let (code, anchor, message) = only("class A {}\nnew A(1);\n");
    assert_eq!((code, anchor.as_str()), (2554, "1"), "{message}");
    assert_eq!(message, "Expected 0 arguments, but got 1.");

    // the accepted shapes stay silent: a matching argument, an optional
    // parameter, a rest parameter, an unannotated parameter and a defaulted
    // one — the last two keep their **slot**, so the arity is not undercounted
    for source in [
        "class A { constructor(x: number) {} }\nnew A(1);\n",
        "class A { constructor(x?: number) {} }\nnew A();\n",
        "class A { constructor(...xs: number[]) {} }\nnew A(1, 2);\n",
        "class A { constructor(x) {} }\nnew A(1);\n",
        "class A { constructor(x: number, y = 1) {} }\nnew A(1, 2);\n",
        "class A { constructor(x: number, y = 1) {} }\nnew A(1);\n",
    ] {
        silent(source);
    }
    // A defaulted parameter is *optional*, not missing: one argument fits the
    // declared range, and two are still within it.
    let (code, anchor, message) = only("class A { constructor(x: number, y = 1) {} }\nnew A();\n");
    assert_eq!((code, anchor.as_str()), (2554, "new A()"), "{message}");
    assert_eq!(message, "Expected 1-2 arguments, but got 0.");
}

/// **Contract.** A parameter decorator run
/// belongs to the parameter it precedes, not to a parameter of its own.
///
/// The hand-written token walk this file used before the typed slot list counted
/// the decorator's name as a parameter, so a one-parameter decorated constructor
/// made `new A(1)` a fabricated 2554 (`Expected 2 arguments, but got 1.`). The
/// slot list reads the source's parameter, so a matching call is silent and an
/// excess argument reports the real arity.
#[test]
fn a_decorated_constructor_parameter_counts_once() {
    silent("class A { constructor(@Dec() x: number) {} }\nnew A(1);\n");
    let (code, anchor, message) =
        only("class A { constructor(@Dec() x: number) {} }\nnew A(1, 2);\n");
    assert_eq!((code, anchor.as_str()), (2554, "2"), "{message}");
    assert_eq!(message, "Expected 1 arguments, but got 2.");
}

/// **Contract.** A parameter decorator's *arguments* are
/// not the parameter's own markers.
///
/// The parser keeps a decorator's argument list as flat tokens of the member, so
/// a `...`/`=`/`?` inside it used to reach the parameter slot: with
/// `constructor(@Dec(...xs) value: number)` the sole parameter read as rest (a
/// zero-argument call became legal) and with `constructor(@Dec(a = 1) value:
/// number)` it read as defaulted (that call reported `Expected 0-1 arguments`).
/// Both shapes declare one required parameter, which is what the reference
/// relates arguments to.
#[test]
fn a_decorator_argument_is_not_a_parameter_marker() {
    for source in [
        "class A { constructor(@Dec(...xs) value: number) {} }\nnew A();\n",
        "class A { constructor(@Dec(a = 1) value: number) {} }\nnew A();\n",
        "class A { constructor(@Dec(cond ? 1 : 2) value: number) {} }\nnew A();\n",
        "class A { constructor(@Dec({ x: 1 }) value: number) {} }\nnew A();\n",
    ] {
        let (code, anchor, message) = only(source);
        assert_eq!((code, anchor.as_str()), (2554, "new A()"), "{source}");
        assert_eq!(message, "Expected 1 arguments, but got 0.", "{source}");
        silent(&source.replace("new A();", "new A(1);"));
    }
    for source in [
        "class A { constructor(@Dec(...xs) value: number) {} }\nnew A(1, 2);\n",
        "class A { constructor(@Dec(a = 1) value: number) {} }\nnew A(1, 2);\n",
    ] {
        let (code, anchor, message) = only(source);
        assert_eq!((code, anchor.as_str()), (2554, "2"), "{source}");
        assert_eq!(message, "Expected 1 arguments, but got 2.", "{source}");
    }
    // The parameter's own markers still answer: a rest parameter accepts no
    // arguments, an optional one may be omitted and a defaulted one may be
    // omitted while its position stays one.
    silent("class A { constructor(@Dec(a = 1) ...values: number[]) {} }\nnew A();\n");
    silent("class A { constructor(@Dec(a = 1) value?: number) {} }\nnew A();\n");
    silent("class A { constructor(@Dec(a = 1) value = 1) {} }\nnew A(1);\n");
}

/// **Contract.** The two recovered parameter-list
/// shapes that the typed slot list answers differently from the frozen walk also
/// keep an end-to-end diagnostic: one slot for the missing comma (the source
/// wrote one comma-less slot) and one unnamed slot for a junk token.
///
/// The view-level difference is recorded in
/// `analysis::body::declaration_head_tests::a_recovered_list_reports_the_slot_the_source_wrote`;
/// this test pins what the argument relation reports for the same source.
#[test]
fn a_recovered_parameter_list_reports_one_slot_end_to_end() {
    // Missing comma: one slot carrying the slot's first annotation, so one
    // required `number` parameter.
    let source = "class A { constructor(a: number b: string) {} }\nnew A();\n";
    let (code, anchor, message) = only(source);
    assert_eq!((code, anchor.as_str()), (2554, "new A()"), "{source}");
    assert_eq!(message, "Expected 1 arguments, but got 0.", "{source}");
    silent("class A { constructor(a: number b: string) {} }\nnew A(1);\n");
    // A junk token where a binding belongs is still the slot the source wrote:
    // one unnamed parameter, accepted with any single argument.
    let source = "class A { constructor(123) {} }\nnew A();\n";
    let (code, anchor, message) = only(source);
    assert_eq!((code, anchor.as_str()), (2554, "new A()"), "{source}");
    assert_eq!(message, "Expected 1 arguments, but got 0.", "{source}");
    silent("class A { constructor(123) {} }\nnew A(1);\n");
    // One unnamed slot is also the upper bound the relation reports: the
    // reference's arity and the argument relation read the same slot list.
    let source = "class A { constructor(123) {} }\nnew A(1, 2);\n";
    let (code, anchor, message) = only(source);
    assert_eq!((code, anchor.as_str()), (2554, "2"), "{source}");
    assert_eq!(message, "Expected 1 arguments, but got 2.", "{source}");
    // TS 4.9.5's parser exposes the same one-slot answer (the compiler identity
    // is pinned in `tests/reference/types/callable_baseline.json`); the
    // event table in `analysis::body` pins the declared slot list itself.
}

/// **Contract.** A **bodyless constructor
/// signature** is the class's public overload set; its implementation is not a
/// candidate beside it. The implementation's body is a brace **token pair** in
/// this CST (not a statement node), which is why the classification cannot use
/// the statement predicate.
///
/// Reference (probed): one signature + implementation relates the arguments to
/// the signature — `new A('x')` is 2345 at the argument, and a two-parameter
/// signature with a one-parameter implementation is 2554 for `new A(1)`.
#[test]
fn a_constructor_signature_is_the_candidate_not_its_implementation() {
    let table = [
        (
            "class A { constructor(x: number); constructor(x: number) {} }\nnew A('x');\n",
            (2345, "'x'"),
            "Argument of type 'string' is not assignable to parameter of type 'number'.",
        ),
        (
            "class A { constructor(x: number); constructor(x: number | string) {} }\nnew A('x');\n",
            (2345, "'x'"),
            "Argument of type 'string' is not assignable to parameter of type 'number'.",
        ),
        (
            "class A { constructor(x: number, y: number); constructor(x: number) {} }\nnew A(1);\n",
            (2554, "new A(1)"),
            "Expected 2 arguments, but got 1.",
        ),
    ];
    for (source, expected, message) in table {
        let (code, anchor, got) = only(source);
        assert_eq!((code, anchor.as_str()), expected, "{source}");
        assert_eq!(got, message, "{source}");
    }
}

/// **Contract.** A derived class with no
/// constructor of its own inherits its base's constructor signature, so
/// `new Derived(1)` is legal and `new Derived('x')` reports the base's
/// parameter type. A base this file cannot resolve fails **closed**: no 2554
/// and no 2345 on guesses.
#[test]
fn an_inherited_constructor_is_followed_and_unknown_bases_fail_closed() {
    for (source, expected) in [
        (
            "class Base { constructor(x: number) {} }\nclass Derived extends Base {}\nnew Derived(1);\n",
            None,
        ),
        (
            "class Base { constructor(x: number) {} }\nclass Derived extends Base {}\nnew Derived('x');\n",
            Some((2345, "'x'")),
        ),
        (
            "class Base { constructor(x: number) {} }\nclass Mid extends Base {}\nclass Leaf extends Mid {}\nnew Leaf('x');\n",
            Some((2345, "'x'")),
        ),
    ] {
        match expected {
            None => silent(source),
            Some((code, anchor)) => {
                let (got_code, got_anchor, _) = only(source);
                assert_eq!((got_code, got_anchor.as_str()), (code, anchor), "{source}");
            }
        }
    }

    // A base this file does not declare (an ambient/SDK class) is not a
    // zero-argument constructor: the relation fails closed instead of
    // reporting on a guess.
    silent("class D extends Date {}\nnew D(1, 2, 3);\n");
    // A generic heritage keeps the base's edge; its type parameters resolve to
    // unknown, so the relation stays silent rather than guessing a type.
    silent(
        "class Box<T> { constructor(v: T) {} }\nclass Special extends Box<number> {}\nnew Special(1);\n",
    );
}

/// A class's constructor **overload group** whose every candidate rejects the
/// argument is the reference's TS 2769 on the construct side (
/// criterion 2), not a relation against one declaration and not silence. (One
/// signature beside its implementation is *not* this shape: the signature is
/// the only candidate and its relation reports — see
/// `a_constructor_signature_is_the_candidate_not_its_implementation`.)
#[test]
fn an_unselectable_constructor_group_is_the_reference_2769() {
    let source = "class A { constructor(x: number); constructor(x: string); constructor(x: number | string) {} }\nnew A(true);\n";
    let (code, anchor, message) = only(source);
    assert_eq!((code, anchor.as_str()), (2769, "true"));
    assert_eq!(
        message,
        "No overload matches this call.\n  Overload 1 of 2, '(x: number): A', gave the following error.\n    Argument of type 'boolean' is not assignable to parameter of type 'number'.\n  Overload 2 of 2, '(x: string): A', gave the following error.\n    Argument of type 'boolean' is not assignable to parameter of type 'string'."
    );
}

/// **Contract.** A
/// **multi-candidate** function group whose selection refused every candidate
/// is the reference's TS 2769 (asserted in
/// [`a_multi_candidate_overload_group_without_a_winner_is_the_reference_2769`]),
/// never 2345 from the group's first declaration. A group of **one** candidate
/// keeps the historical single-signature relation (that declaration *is* the
/// group).
#[test]
fn a_one_candidate_group_keeps_its_single_signature_relation() {
    // the one-candidate group is unchanged (its declaration is the answer)
    let source = "function f(x: number): void;\nfunction f(x: number): void {}\nf('a');\n";
    let (code, anchor, _) = only(source);
    assert_eq!((code, anchor.as_str()), (2345, "'a'"));
}

/// **Contract.** The `Constructable` verdict has a real producer: a class
/// value this file declares. The query records it for the `new` site, which is
/// what makes "constructable class" more than "silence".
#[test]
fn a_class_value_records_the_constructable_verdict() {
    use arkts_lsp::analysis::body::BodyMap;
    use arkts_lsp::analysis::infer::infer_def;

    let parsed = parse_with_config(
        "class A { constructor(x: number) {} }\nnew A(1);\n",
        ParseConfig::arkts(),
    );
    let lowered = arkts_lsp::analysis::query::LoweredFile::lower(&parsed);
    let map = BodyMap::lower_from(&parsed, &lowered);
    let mut interner = TyInterner::new();
    let mut verdicts: Vec<&'static str> = Vec::new();
    for index in 0..map.def_count() {
        let result: arkts_lsp::analysis::infer::InferenceResult =
            infer_def(&map, index, &mut interner);
        for target in result.call_targets.iter().flatten() {
            verdicts.push(target.verdict.reason());
        }
    }
    assert!(
        verdicts.contains(&"constructable"),
        "the class-value `new` site records Constructable: {verdicts:?}"
    );
}

// ----------------------------------------------------------------- misc: 2351

/// A definite non-constructable callee reports TS 2351 with the reference's
/// message and the callee expression as its anchor.
#[test]
fn a_definitely_non_constructable_callee_reports_2351() {
    let table = [
        ("const n = 1;\nnew n();\n", "n", "Number"),
        ("const s = 'x';\nnew s();\n", "s", "String"),
        ("declare const b: boolean;\nnew b();\n", "b", "Boolean"),
        ("declare const g: bigint;\nnew g();\n", "g", "BigInt"),
        ("declare const o: object;\nnew o();\n", "o", "{}"),
        ("const o = { a: 1 };\nnew o();\n", "o", "{ a: number; }"),
        (
            "declare const arr: number[];\nnew arr();\n",
            "arr",
            "number[]",
        ),
        ("declare const t: [number];\nnew t();\n", "t", "[number]"),
        ("declare const v: void;\nnew v();\n", "v", "void"),
        ("declare const nv: never;\nnew nv();\n", "nv", "never"),
    ];
    for (source, anchor, apparent) in table {
        let (code, got_anchor, message) = only(source);
        assert_eq!(code, 2351, "{source}");
        assert_eq!(got_anchor, anchor, "{source}: the callee is the anchor");
        assert_eq!(
            message,
            format!(
                "This expression is not constructable.\n  Type '{apparent}' has no construct signatures."
            ),
            "{source}: the reference's two-line message"
        );
    }
}

/// `new (n)()` anchors on `(n)`, exactly like the call side.
#[test]
fn the_constructability_anchor_keeps_parentheses() {
    let (code, anchor, _) = only("const n = 1;\nnew (n)();\n");
    assert_eq!((code, anchor.as_str()), (2351, "(n)"));
}

// ------------------------------------------------------------- fail closed

/// Every shape the probe showed the reference answers with a *different* code,
/// or with a message this stage cannot spell faithfully, stays silent. Each row
/// names what the reference would do, so a future widening has the fact it
/// needs.
#[test]
fn undecided_call_targets_stay_silent() {
    let table = [
        // `new` over a function type is the reference's TS 7009 (implicit any),
        // not 2351.
        ("function f(): void {}\nnew f();\n", "7009 on new"),
        ("const f = () => 1;\nnew f();\n", "7009 on new"),
        ("const f: () => void = () => {};\nnew f();\n", "7009 on new"),
        ("const o = { m() {} };\nnew o.m();\n", "7009 on new"),
        // A callable interface is silent, and so is `new` over a call-only one
        (
            "interface F { (x: number): void }\ndeclare const g: F;\ng(1);\n",
            "silent (callable interface)",
        ),
        (
            "interface F { (x: number): void }\ndeclare const g: F;\nnew g();\n",
            "7009 on new",
        ),
        // A union's three message shapes and member order are not reproduced.
        (
            "declare const u: number | string;\nu();\n",
            "2349 with 'No constituent of type'",
        ),
        (
            "declare const u: number | (() => void);\nu();\n",
            "2349 with 'Not all constituents'",
        ),
        // Nullish calls are the reference's 2721/2722 (18047/18048) family.
        ("declare const l: null;\nl();\n", "2721"),
        ("declare const u: undefined;\nu();\n", "2722"),
        ("declare const l: null;\nnew l();\n", "18047 (strict)"),
        // Recovery / top types.
        ("declare const u: unknown;\nu();\n", "18046"),
        ("declare const a: any;\na();\nnew a();\n", "silent"),
        // Parse recovery: the callee never lowers to an expression.
        ("const n = ;\nn();\n", "recovery"),
    ];
    for (source, why) in table {
        silent(source);
        let diagnostic = check_types(source);
        assert!(
            diagnostic.is_empty(),
            "{source}: reference answer is {why}, got {diagnostic:?}"
        );
    }
}

/// The recorded verdict is what a consumer reads, so an undecided site records
/// its reason rather than nothing: `call_target` is `Some` with an
/// `Indeterminate` verdict for a named reference and for a function-typed
/// `new`.
#[test]
fn an_undecided_site_records_its_reason() {
    use arkts_lsp::analysis::body::BodyMap;
    use arkts_lsp::analysis::infer::infer_def;

    let parsed = parse_with_config(
        "class A {}\nconst a = new A();\na();\nnew a();\ndeclare const u: number | string;\nu();\n",
        ParseConfig::arkts(),
    );
    let lowered = arkts_lsp::analysis::query::LoweredFile::lower(&parsed);
    let map = BodyMap::lower_from(&parsed, &lowered);
    let mut interner = TyInterner::new();
    let mut reasons = Vec::new();
    for index in 0..map.def_count() {
        let result = infer_def(&map, index, &mut interner);
        for target in result.call_targets.iter().flatten() {
            reasons.push(target.verdict.reason());
        }
    }
    // A union still records the reason it stays undecided, while the class
    // instance beside it records the definite nominal answers.
    assert!(
        reasons.contains(&"composite"),
        "a composite call records its reason: {reasons:?}"
    );
    assert!(
        reasons.contains(&"not-callable") && reasons.contains(&"not-constructable"),
        "the instance's call and `new` record their definite answers: {reasons:?}"
    );
}

// ------------------------------------- the selected signature

/// **Contract.** The signature the shared overload selection chose decides the
/// call's arity. The first declaration is not the answer: before this change
/// `f(1, 2)` reported `Expected 1 arguments, but got 2.` from the group's first
/// signature even though the group's two-parameter candidate accepted it.
///
/// The reference is silent here (probed), and so is this stage now.
#[test]
fn the_selected_overload_signature_decides_the_arity() {
    for source in [
        // the selected candidate has the exact arity; the first declaration
        // does not
        "function f(x: number): void;\nfunction f(x: number, y: number): void;\nfunction f(x: number, y?: number): void {}\nf(1, 2);\n",
        // the selected candidate is the one-parameter declaration; the first
        // declaration has two
        "function g(x: number, y: number): void;\nfunction g(x: number): void;\nfunction g(x: number, y?: number): void {}\ng(1);\n",
    ] {
        silent(source);
    }
}

/// A refused selection keeps the historical single-signature relation rather
/// than inventing a candidate: the committed `fn-overload-no-match` shape still
/// reports its argument (reference 2345 for this source, and unchanged here).
#[test]
fn a_refused_overload_keeps_the_single_signature_report() {
    let source = "function f(x: number): void;\nfunction f(x: number): void {}\nf('a');\n";
    let (code, anchor, message) = only(source);
    assert_eq!((code, anchor.as_str()), (2345, "'a'"));
    assert_eq!(
        message,
        "Argument of type 'string' is not assignable to parameter of type 'number'."
    );
}

// -------------------------------------------------- pipeline agreement

const ROOT: &str = "/callable/project";
const ETS: &str = "/callable/project/entry/src/main/ets";
const PAGE: &str = "/callable/project/entry/src/main/ets/pages/Index.ets";

/// Keep this family's 2769 reports. Bodyless signature bindings now also feed
/// the separate unused-parameter rule.
fn only_overload_no_match(
    diagnostics: Vec<(u32, u32, u32, String)>,
) -> Vec<(u32, u32, u32, String)> {
    diagnostics
        .into_iter()
        .filter(|(code, ..)| *code == 2769)
        .collect()
}

/// A hermetic in-memory project with the page opened and published.
struct Fixture {
    host: AnalysisHost,
}

impl Fixture {
    fn new(page: &str) -> Fixture {
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(PAGE, page);
        let project = single_module_project(
            Path::new(ROOT),
            Path::new(ETS),
            &[],
            SdkVersions::default(),
            "callable-targets",
        );
        let mut host =
            AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), io.clone());
        let load = host.preload_project();
        assert!(
            load.report.failures.is_empty(),
            "the fixture preload reports no failure: {:?}",
            load.report.failures
        );
        let published = host.load_reachable(&[PathBuf::from(PAGE)]);
        assert!(
            published.failures.is_empty(),
            "the file publishes: {:?}",
            published.failures
        );
        host.open(document_for(PAGE, page));
        Fixture { host }
    }

    /// The LSP publish answer for the page. `internal_diagnostics` answers
    /// **byte** ranges (the client-facing UTF-16 conversion is
    /// `to_lsp_diagnostic`, asserted separately); `check` below answers the
    /// same bytes, which is what makes the two paths comparable.
    fn lsp(&self) -> Vec<(u32, u32, u32, String)> {
        let snapshot = self.host.snapshot();
        internal_diagnostics(&snapshot, &path_to_uri(Path::new(PAGE)))
            .into_iter()
            .map(|diagnostic| {
                (
                    diagnostic.code.number(),
                    diagnostic.range.start().into(),
                    diagnostic.range.end().into(),
                    diagnostic.message,
                )
            })
            .collect()
    }

    /// The closed-file checker's answer for the page — the same code, byte
    /// range and message records the publish path reports.
    fn check(&self) -> Vec<(u32, u32, u32, String)> {
        let snapshot = self.host.snapshot();
        let file_id = snapshot
            .file_id(&path_to_uri(Path::new(PAGE)))
            .expect("the page is in the database");
        check_diagnostics(&snapshot, file_id, CheckProfile::Full)
            .into_iter()
            .map(|diagnostic| {
                (
                    diagnostic.code.number(),
                    diagnostic.range.start().into(),
                    diagnostic.range.end().into(),
                    diagnostic.message,
                )
            })
            .collect()
    }
}

/// One full-document replacement change (LSP's `range: None` spelling).
fn replace(text: &str) -> lsp_types::TextDocumentContentChangeEvent {
    lsp_types::TextDocumentContentChangeEvent {
        range: None,
        range_length: None,
        text: text.to_string(),
    }
}

/// The LSP publish path and the closed-file checker report the same codes and
/// messages, and a `didChange` that introduces (then removes) the mistake is
/// visible on both sides. UTF-16 offsets differ from byte offsets because of
/// the non-ASCII identifier prefix, so a byte/UTF-16 mix-up would show here.
#[test]
fn the_lsp_and_the_closed_file_check_agree() {
    let broken = "const 变量 = 1;\n变量();\nnew 变量();\n";
    let fixture = Fixture::new(broken);
    let lsp = fixture.lsp();
    let check = fixture.check();
    assert_eq!(
        lsp.iter().map(|(code, ..)| *code).collect::<Vec<_>>(),
        vec![2349, 2351],
        "both reports, in source order: {lsp:?}"
    );
    // The two paths agree on the whole record — code, **range** and message —
    // not only on the code.
    assert_eq!(
        check, lsp,
        "the closed-file checker agrees record for record"
    );
    assert_eq!(
        lsp.iter()
            .map(|(_, _, _, message)| message.clone())
            .collect::<Vec<_>>(),
        vec![
            "This expression is not callable.\n  Type 'Number' has no call signatures.".to_string(),
            "This expression is not constructable.\n  Type 'Number' has no construct signatures."
                .to_string(),
        ]
    );

    // UTF-16 ranges: `internal_diagnostics` answers byte ranges, and the LSP
    // projection converts them. The identifier is non-ASCII, so its byte and
    // UTF-16 offsets differ; the converted range must name the identifier in
    // UTF-16 code units.
    let snapshot = fixture.host.snapshot();
    let document = snapshot
        .document_by_path(Path::new(PAGE))
        .expect("the page is open");
    let byte_diagnostic = internal_diagnostics(&snapshot, &path_to_uri(Path::new(PAGE)))
        .into_iter()
        .next()
        .expect("the callability report");
    let lsp_diagnostic = to_lsp_diagnostic(document, &byte_diagnostic);
    assert_eq!(lsp_diagnostic.range.start.line, 1, "the second line");
    assert_eq!(
        lsp_diagnostic.range.start.character, 0,
        "the identifier starts the line"
    );
    assert_eq!(
        lsp_diagnostic.range.end.character,
        "变量".encode_utf16().count() as u32,
        "the anchor's length in UTF-16 code units, not bytes"
    );
}

/// A `didChange` that turns the mistake into valid code removes the report, and
/// one that re-introduces it restores exactly one report — the overlay path and
/// the checker path read the same text.
#[test]
fn a_change_repairs_and_reintroduces_the_report() {
    let mut fixture = Fixture::new("const n = 1;\nn();\n");
    assert_eq!(
        fixture
            .lsp()
            .iter()
            .map(|(code, ..)| *code)
            .collect::<Vec<_>>(),
        vec![2349]
    );

    // `resultId` is the report's digest of the current text/revision: an
    // unchanged request answers `None` (the client keeps its previous result),
    // and the repaired text answers a different id.
    let uri = path_to_uri(Path::new(PAGE));
    let (first_id, _) = document_diagnostics(&fixture.host.snapshot(), &uri, None);
    let first_id = first_id.expect("a report id for the first answer");
    let (repeat_id, _) = document_diagnostics(&fixture.host.snapshot(), &uri, Some(&first_id));
    assert_eq!(repeat_id, None, "an unchanged document keeps its result id");
    assert!(!fixture.lsp().is_empty(), "the report is still there");

    fixture
        .host
        .change(
            &uri,
            2,
            &[replace("const n = 1;\nconst m: number = n + 1;\n")],
        )
        .expect("the overlay applies");
    assert!(
        fixture.lsp().is_empty(),
        "the repaired text reports nothing: {:?}",
        fixture.lsp()
    );
    assert!(
        fixture.check().is_empty(),
        "the closed-file checker agrees the repaired text is clean: {:?}",
        fixture.check()
    );

    let (repaired_id, repaired) = document_diagnostics(&fixture.host.snapshot(), &uri, None);
    let repaired_id = repaired_id.expect("a report id for the repaired text");
    assert_ne!(
        repaired_id, first_id,
        "a changed document answers a new result id"
    );
    assert!(
        repaired
            .iter()
            .all(|diagnostic| diagnostic.code != Some(lsp_types::NumberOrString::Number(2349))),
        "the repaired text carries no 2349: {repaired:#?}"
    );

    fixture
        .host
        .change(&uri, 3, &[replace("const n = 1;\nn();\n")])
        .expect("the overlay applies");
    assert_eq!(
        fixture
            .lsp()
            .iter()
            .map(|(code, ..)| *code)
            .collect::<Vec<_>>(),
        vec![2349],
        "the re-introduced mistake reports exactly once"
    );
    assert_eq!(
        fixture.check(),
        fixture.lsp(),
        "the closed-file checker follows the overlay's re-introduced report"
    );
}

/// **Contract.** The production project path relates
/// call arguments to the selected signature it can reach: a constructor's
/// parameters and an **object-literal** method's parameters. A **class
/// instance's** method keeps the documented boundary (the checker's inference
/// entry has no nominal environment, so the member type is unknown and the
/// relation is silent) — pinned here so the boundary cannot drift silently.
#[test]
fn the_production_fixture_checks_constructor_and_method_arguments() {
    let fixture = Fixture::new(
        "class A { constructor(_: number) {} }\nnew A('x');\nclass B {}\nnew B(1);\ninterface O { m: (x: number) => number; }\nconst o: O = { m(x: number): number { return x; } };\no.m('y');\n",
    );
    let reported: Vec<(u32, String)> = fixture
        .lsp()
        .into_iter()
        .map(|(code, _, _, message)| (code, message))
        .collect();
    assert_eq!(
        reported,
        vec![
            (
                2345,
                "Argument of type 'string' is not assignable to parameter of type 'number'."
                    .to_string()
            ),
            (2554, "Expected 0 arguments, but got 1.".to_string()),
            (
                2345,
                "Argument of type 'string' is not assignable to parameter of type 'number'."
                    .to_string()
            ),
        ],
        "the constructor and object-literal method relations fire in the project path"
    );

    let boundary = Fixture::new(
        "class C { m(x: number): number { return x; } }\nconst c = new C();\nc.m('z');\n",
    );
    assert!(
        boundary.lsp().is_empty(),
        "a class instance's method stays silent (no nominal environment): {:?}",
        boundary.lsp()
    );
}

/// **Contract.** A **non-BMP** identifier is one
/// `char` but two UTF-16 code units (and four UTF-8 bytes), so it proves the
/// client-facing range conversion rather than merely byte-vs-UTF-16.
///
/// `const 𠀀 = 1; 𠀀();` parses, reports 2349 on `𠀀`, and both paths agree in
/// bytes; the LSP projection is 2 units wide.
#[test]
fn a_non_bmp_anchor_is_two_utf16_units() {
    let source = "const 𠀀 = 1;\n𠀀();\n";
    let fixture = Fixture::new(source);
    let lsp = fixture.lsp();
    let check = fixture.check();
    assert_eq!(lsp, check, "the two paths agree in bytes");
    let (code, start, end, message) = lsp[0].clone();
    assert_eq!(code, 2349, "{message}");
    assert_eq!(
        end - start,
        "𠀀".len() as u32,
        "the byte span is the identifier's four UTF-8 bytes"
    );

    let snapshot = fixture.host.snapshot();
    let document = snapshot
        .document_by_path(Path::new(PAGE))
        .expect("the page is open");
    let byte_diagnostic = internal_diagnostics(&snapshot, &path_to_uri(Path::new(PAGE)))
        .into_iter()
        .next()
        .expect("the callability report");
    let projected = to_lsp_diagnostic(document, &byte_diagnostic);
    assert_eq!(projected.range.start.character, 0);
    assert_eq!(
        projected.range.end.character, 2,
        "a surrogate pair is two UTF-16 code units"
    );
}

/// The report is deterministic and stable, and each site reports exactly once:
/// two calls and one `new` over the same non-callable binding are three sites
/// with three reports, in source order, and a repeat run is identical.
#[test]
fn reports_are_stable_and_one_per_site() {
    let source = "const n = 1;\nn();\nn();\nnew (n)();\n";
    let first = reports(source);
    let second = reports(source);
    assert_eq!(first, second, "deterministic");
    assert_eq!(
        first,
        vec![
            (2349, "n".to_string()),
            (2349, "n".to_string()),
            (2351, "(n)".to_string()),
        ],
        "one report per site, in source order"
    );
}

// -------------------------: construct-site type arguments

/// **Contract.** A `new` site's explicit
/// type-argument list is related to the **class's** declared type parameters by
/// the same rule a call's list is related to its callee's: a wrong count is the
/// reference's TS 2558 anchored on the written list, a right count is silent, and
/// the substitution it produces instantiates the constructor's parameters.
///
/// The reference evidence is vanilla TypeScript 4.9.5 (`strict`,
/// `target: ES2020`) — the compiler the committed callable batch names — probed
/// on each shape below; the code, the anchor and the message are asserted
/// byte for byte, including the reference's `1 type arguments` spelling.
#[test]
fn the_construct_type_argument_count_is_the_reference_2558() {
    // `class A {}` declares no type parameter, so one written argument is one
    // too many. The reference anchors the report on the *list*, not the callee.
    let (code, anchor, message) = only("class A {}\nnew A<number>('x');\n");
    assert_eq!((code, anchor.as_str()), (2558, "number"));
    assert_eq!(message, "Expected 0 type arguments, but got 1.");

    // A generic class counts by its own declaration: one parameter, two
    // written arguments. The reference's range spans the whole list.
    let (code, anchor, message) =
        only("class Box<T> { constructor(v: T) {} }\nnew Box<number, string>(1);\n");
    assert_eq!((code, anchor.as_str()), (2558, "number, string"));
    assert_eq!(message, "Expected 1 type arguments, but got 2.");

    // The accepted counts are silent: exactly the declared list, and a generic
    // class whose constructor is the implicit zero-argument one.
    silent("class Box<T> { constructor(v: T) {} }\nnew Box<number>(1);\n");
    silent("class Box<T> {}\nnew Box<number>();\n");
    silent("class A {}\nnew A();\n");
    // …and a `new` site with **no** list never reports a count: the reference
    // infers there.
    silent("class Box<T> { constructor(v: T) {} }\nnew Box(1);\n");

    // A wrong count suppresses the argument relation (the reference prints the
    // count alone), and a failing arity still fires on its own: `new A(1 < 2,
    // 3)` is the reference's 2554 on the excess argument.
    let (code, anchor, message) = only("class A {}\nnew A<number>('x');\n");
    assert_eq!((code, anchor.as_str()), (2558, "number"));
    assert_eq!(message, "Expected 0 type arguments, but got 1.");
    let (code, anchor, message) =
        only("class A { constructor(x: boolean) {} }\nnew A(1 < 2, 3);\n");
    assert_eq!((code, anchor.as_str()), (2554, "3"));
    assert_eq!(message, "Expected 1 arguments, but got 2.");

    // The comparison spelling is not a type-argument list: `1 < 2` keeps its
    // argument relation. The count reads the HIR's own list rather than the text
    // between the callee and the `(`; the old text scan left this shape alone
    // (its pre-` but suppressed the relation whenever a real
    // list preceded the `(`.
    silent("class A { constructor(x: boolean) {} }\nnew A(1 < 2);\n");

    // **No argument list** (`new A<T>;`): the parser wraps the callee in an
    // `ExpressionWithTypeArguments` node, and the site still relates its list.
    // The reference reports the same 2558 at the same anchor, and a generic
    // class keeps its declared arity (`new Box<number>;` is 2554 on the whole
    // `new` expression, review).
    let (code, anchor, message) = only("class A {}\nnew A<number>;\n");
    assert_eq!((code, anchor.as_str()), (2558, "number"));
    assert_eq!(message, "Expected 0 type arguments, but got 1.");
    let (code, anchor, message) =
        only("class Box<T>{constructor(v:T){}}\nlet b = new Box<number>;\n");
    assert_eq!((code, anchor.as_str()), (2554, "new Box<number>"));
    assert_eq!(message, "Expected 1 arguments, but got 0.");
    let (code, anchor, message) = only("class Box<T>{constructor(v:T){}}\nnew Box;\n");
    assert_eq!((code, anchor.as_str()), (2554, "new Box"));
    assert_eq!(message, "Expected 1 arguments, but got 0.");
    // A correct list on the same spelling is silent.
    silent("class Box<T>{constructor(v:T){}}\nlet b = new Box<number>(1);\n");
}

/// **Contract.** `class Box<T> { constructor(v: T) }
/// {}` infers `T` from the construct site's arguments, and a **written** list
/// instantiates the constructor's parameters, so
/// `new Box<number>('x')` is the reference's 2345 instead of a silence.
#[test]
fn a_generic_constructor_infers_its_class_type_parameters() {
    // Inference from the argument: `T` is `number`, then `string`.
    silent("class Box<T> { constructor(v: T) {} }\nnew Box(1);\n");
    silent("class Box<T> { constructor(v: T) {} }\nnew Box('x');\n");
    // A written list instantiates the parameter; a matching argument is legal.
    silent("class Box<T> { constructor(v: T) {} }\nnew Box<number>(1);\n");
    // …and a mismatching one is the reference's 2345 on the argument.
    let (code, anchor, message) =
        only("class Box<T> { constructor(v: T) {} }\nnew Box<number>('x');\n");
    assert_eq!((code, anchor.as_str()), (2345, "'x'"));
    assert_eq!(
        message,
        "Argument of type 'string' is not assignable to parameter of type 'number'."
    );
    // Two parameters bind positionally, and the relation reads the second one.
    silent("class Pair<A, B> { constructor(a: A, b: B) {} }\nnew Pair(1, 'x');\n");
    let (code, anchor, message) = only(
        "class Pair<A, B> { constructor(a: A, b: B) {} }\nconst p = new Pair<number, string>(1, 2);\n",
    );
    assert_eq!((code, anchor.as_str()), (2345, "2"));
    assert_eq!(
        message,
        "Argument of type 'number' is not assignable to parameter of type 'string'."
    );
    // A generic class with the implicit zero-argument constructor keeps its
    // arity relation: `new B<number>(1)` is the reference's 2554.
    let (code, anchor, message) = only("class B<T> {}\nnew B<number>(1);\n");
    assert_eq!((code, anchor.as_str()), (2554, "1"));
    assert_eq!(message, "Expected 0 arguments, but got 1.");
    // A constructor whose parameter the argument cannot bind keeps the
    // fail-closed silence: `new Box()` is the reference's 2554, which this
    // stage reports from the *declared* shape alone.
    let (code, anchor, message) = only("class Box<T> { constructor(v: T) {} }\nnew Box();\n");
    assert_eq!((code, anchor.as_str()), (2554, "new Box()"));
    assert_eq!(message, "Expected 1 arguments, but got 0.");
}

/// **Contract.** The construct-site substitution is
/// bounded, and every bound stays **silent** rather than reporting a relation it
/// cannot prove. Each shape below is the reference's own answer, recorded as a
/// **false negative** of this batch:
///
/// * a class type parameter's `extends` clause is not lowered
///   (`class_type_parameter_decls` in `analysis::body` reads names and `=`
///   markers only), so a violated constraint is the reference's 2344 and this
///   stage's silence;
/// * one declared parameter occurring at two argument positions makes the
///   inference unprovable (the shared `call_mapping` rule, which generic calls
///   follow too), so `new Pair(1, 'x')` is the reference's 2345 and this
///   stage's silence.
///
/// Both are registered in the callable batch's `MEASURED_MISSING`.
#[test]
fn the_construct_substitution_boundaries_stay_silent() {
    // Reference: 2344 `Type 'string' does not satisfy the constraint 'number'.`
    silent("class Box<T extends number> { constructor(v: T) {} }\nnew Box<string>('x');\n");
    // Reference: 2345 `Argument of type 'string' is not assignable to parameter
    // of type 'number'.`
    silent("class Pair<T> { constructor(a: T, b: T) {} }\nnew Pair(1, 'x');\n");
}

/// **Contract.** The shapes this batch does **not**
/// deliver stay silent, fail closed and *registered* — so a later batch that
/// closes one must delete the assertion here in the same commit (the same
/// "removal means the gap closed" rule the batch ledger uses).
///
/// What is pinned here:
///
/// * the three class-declaration shapes whose declared surface this stage cannot
///   reach — a class in a function body, a class expression and a
///   namespace-qualified class — on both their count and constructor relation;
/// * the positive controls: a signature-less type literal still reports 2349, and
///   an index-signature literal reports its own message (the nominal answers
///   themselves are asserted in the tests above, not here).
///
/// The multi-candidate TS 2769 family this doc used to register is delivered by
/// [`a_multi_candidate_overload_group_without_a_winner_is_the_reference_2769`];
/// the shapes of that family the renderer cannot prove stay silent in
/// [`the_unprovable_overload_groups_stay_silent`].
#[test]
fn the_registered_gaps_of_the_second_batch_stay_silent() {
    // The three class shapes whose declaration fact this stage cannot reach are
    // registered as batch misses rather than guessed: a
    // class declared **inside a function body**, a **class expression**, and a
    // **namespace-qualified** class. Each is the reference's 2558 (with a list)
    // or 2345 (with a mismatching argument).
    silent("function f() { class A {} new A<number>(); }\n");
    silent("function f() { class A { constructor(x: number) {} } new A('x'); }\n");
    silent("const C = class {};\nnew C<number>();\n");
    silent("const C = class { constructor(x: number) {} };\nnew C('x');\n");
    silent("namespace ns { export class C {} }\nnew ns.C<number>();\n");
    silent("namespace ns { export class C { constructor(x: number) {} } }\nnew ns.C('x');\n");
    // The shapes the batch *does* decide stay decided: a signature-less type
    // literal still reports 2349, and the index-signature form reports its own
    // message.
    let (code, anchor, _message) = only("declare const o: { a: number };\no();\n");
    assert_eq!((code, anchor.as_str()), (2349, "o"));
    let (code, anchor, message) = only("declare const o: { [k: string]: number };\no();\n");
    assert_eq!((code, anchor.as_str()), (2349, "o"));
    assert_eq!(
        message,
        "This expression is not callable.\n  Type '{ [k: string]: number; }' has no call signatures."
    );
}

/// The reference's TS 2769 message is the same for a call and a method group:
/// both spell the candidate's declared return type (`void` here).
const OVERLOAD_2769_VOID: &str = "No overload matches this call.\n  Overload 1 of 2, '(x: number): void', gave the following error.\n    Argument of type 'boolean' is not assignable to parameter of type 'number'.\n  Overload 2 of 2, '(x: string): void', gave the following error.\n    Argument of type 'boolean' is not assignable to parameter of type 'string'.";

/// A construct signature's candidate return type is the **named class**, so the
/// group's message differs from the call/method one only there.
const OVERLOAD_2769_CTOR: &str = "No overload matches this call.\n  Overload 1 of 2, '(x: number): A', gave the following error.\n    Argument of type 'boolean' is not assignable to parameter of type 'number'.\n  Overload 2 of 2, '(x: string): A', gave the following error.\n    Argument of type 'boolean' is not assignable to parameter of type 'string'.";

/// **Contract.** A multi-candidate overload group
/// whose every candidate accepts the arity and rejects an argument is the
/// reference's TS 2769 (`No overload matches this call.`), not silence: one
/// line per candidate, the declared parameter names and the instantiated
/// parameter types. The three sites the criterion names — a same-scope
/// `function` group, a class **method** group and a class **constructor**
/// group — are pinned byte for byte (code, byte range, message) against vanilla
/// TypeScript 4.9.5 (`strict`, ES2020):
///
/// ```text
/// function f(x: number): void; function f(x: string): void;
/// function f(x: number | string): void {}  f(true);      // 2769 @ 100..104
/// class C { m(x: number): void; m(x: string): void;
///           m(x: number | string): void {} } c.m(true);  // 2769 @ 106..110
/// class C { constructor(x: number); constructor(x: string);
///           constructor(x: number | string) {} } new A(true); // 2769 @ 101..105
/// ```
///
/// The anchor is the argument every candidate rejects in common — the
/// reference's own span — and the message's candidate line renders the declared
/// name with the parameter type (`(x: number): void`); a construct candidate's
/// return type is the class instance (`(x: number): C`).
#[test]
fn a_multi_candidate_overload_group_without_a_winner_is_the_reference_2769() {
    let call = "function f(x: number): void;\nfunction f(x: string): void;\nfunction f(x: number | string): void {}\nf(true);\n";
    let diagnostics = check_types(call);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].code.number(), 2769);
    assert_eq!(
        (
            u32::from(diagnostics[0].range.start()),
            u32::from(diagnostics[0].range.end())
        ),
        (100, 104),
        "the anchor is the rejected argument `true`"
    );
    assert_eq!(diagnostics[0].message, OVERLOAD_2769_VOID);

    let method = "class C { m(x: number): void; m(x: string): void; m(x: number | string): void {} }\nconst c = new C();\nc.m(true);\n";
    let diagnostics = check_types(method);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].code.number(), 2769);
    assert_eq!(
        (
            u32::from(diagnostics[0].range.start()),
            u32::from(diagnostics[0].range.end())
        ),
        (106, 110),
        "the anchor is the rejected argument `true`"
    );
    assert_eq!(diagnostics[0].message, OVERLOAD_2769_VOID);

    let construct = "class A { constructor(x: number); constructor(x: string); constructor(x: number | string) {} }\nnew A(true);\n";
    let diagnostics = check_types(construct);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].code.number(), 2769);
    assert_eq!(
        (
            u32::from(diagnostics[0].range.start()),
            u32::from(diagnostics[0].range.end())
        ),
        (101, 105),
        "the anchor is the rejected argument `true`"
    );
    assert_eq!(diagnostics[0].message, OVERLOAD_2769_CTOR);
}

/// **Contract.** The TS 2769 shapes the
/// renderer cannot reproduce byte for byte stay **silent**, and each is
/// registered here (and, where the corpus carries it, as a batch false
/// negative). Removing an assertion means the gap closed:
///
/// * an **ambiguous** group (two identical candidates) is a selection the model
///   refuses; the reference accepts the first, so 2769 would be fabricated;
/// * more than three candidates (`The last overload gave the following
///   error.` is a different message);
/// * a group with an **arity-ineligible** candidate (the reference numbers only
///   the arity-viable ones, and a single one is a 2345);
/// * **optional**, **rest** and non-primitive parameters (their declared
///   surface needs a rendering this message does not own);
/// * a **generic** class's constructor group (the instance type carries type
///   arguments).
#[test]
fn the_unprovable_overload_groups_stay_silent() {
    // Ambiguous: the reference accepts the first applicable signature.
    silent(
        "function f(x: number): void;\nfunction f(x: number): void;\nfunction f(x: number): void {}\nf(1);\n",
    );
    // Four signatures: the reference's >3 branch words the message differently.
    silent(
        "function f(x: number): void;\nfunction f(x: string): void;\nfunction f(x: boolean): void;\nfunction f(x: null): void;\nfunction f(x: any): void {}\nf(1n);\n",
    );
    // One arity-ineligible candidate: the reference reports 2345 for the single
    // arity-viable one, not the numbered 2769.
    silent(
        "function f(x: number): void;\nfunction f(x: string, y: string): void;\nfunction f(x: any, y?: any): void {}\nf(true);\n",
    );
    // Optional parameters: the reference spells `y?: string | undefined`.
    silent(
        "function f(x: number, y?: string): void;\nfunction f(x: string, y?: string): void;\nfunction f(x: any, y?: any): void {}\nf(true);\n",
    );
    // A rest parameter: the reference spells `...xs: string[]`.
    silent(
        "function f(x: number, ...xs: string[]): void;\nfunction f(x: string, ...xs: number[]): void;\nfunction f(x: any, ...xs: any[]): void {}\nf(true, true);\n",
    );
    // A named-reference parameter: the candidate line would need the declared
    // surface, which this renderer does not reproduce for a reference.
    silent(
        "class A {}\nfunction f(x: A): void;\nfunction f(x: string): void;\nfunction f(x: any): void {}\nf(1);\n",
    );
    // A generic class's constructor group: its instance type is `Box<T>`.
    silent(
        "class Box<T> { constructor(x: number); constructor(x: string); constructor(x: any) {} }\nnew Box(true);\n",
    );
    // A wrong explicit type-argument count is the reference's 2558, alone.
    let diagnostics = check_types(
        "function f(x: number): void;\nfunction f(x: string): void;\nfunction f(x: any): void {}\nf<number>(true);\n",
    );
    assert_eq!(
        diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code.number())
            .collect::<Vec<_>>(),
        vec![2558],
        "{diagnostics:?}"
    );
}

/// **Contract.** The call,
/// method and construct 2769 reports reach the LSP publish edge **and** the
/// closed-file `hapx check` identically (code / byte range / message), keep
/// their source order, dedupe to one report each, and answer `resultId` by
/// content: an unchanged document reuses the id, a repaired one gets a new id,
/// and re-introducing the same text restores the same reports.
#[test]
fn the_lsp_and_the_closed_file_check_agree_on_the_overload_no_match() {
    let broken = "function f(x: number): void;\nfunction f(x: string): void;\nfunction f(_: number | string): void {}\nf(true);\nclass C { m(x: number): void; m(x: string): void; m(_: number | string): void {} }\nconst c = new C();\nc.m(true);\nclass A { constructor(x: number); constructor(x: string); constructor(_: number | string) {} }\nnew A(true);\n";
    let repaired = "function f(x: number): void;\nfunction f(x: string): void;\nfunction f(_: number | string): void {}\nf(1);\nclass C { m(x: number): void; m(x: string): void; m(_: number | string): void {} }\nconst c = new C();\nc.m('x');\nclass A { constructor(x: number); constructor(x: string); constructor(_: number | string) {} }\nnew A('x');\n";
    let mut fixture = Fixture::new(broken);
    let lsp = only_overload_no_match(fixture.lsp());
    assert_eq!(
        lsp.iter().map(|(code, ..)| *code).collect::<Vec<_>>(),
        vec![2769, 2769, 2769],
        "three sites, in source order: {lsp:?}"
    );
    assert_eq!(
        only_overload_no_match(fixture.check()),
        lsp,
        "the closed-file checker agrees"
    );
    assert_eq!(
        lsp.iter()
            .map(|(_, _, _, message)| message.as_str())
            .collect::<Vec<_>>(),
        vec![OVERLOAD_2769_VOID, OVERLOAD_2769_VOID, OVERLOAD_2769_CTOR,]
    );
    // One report per site: the anchors are the three rejected arguments.
    assert_eq!(
        lsp.iter()
            .map(|(_, start, end, _)| (*start, *end))
            .collect::<Vec<_>>(),
        vec![(100, 104), (213, 217), (321, 325)],
        "the anchors are the three `true` arguments"
    );

    let uri = path_to_uri(Path::new(PAGE));
    let (first_id, _) = document_diagnostics(&fixture.host.snapshot(), &uri, None);
    let first_id = first_id.expect("a report id for the first answer");
    let (repeat_id, _) = document_diagnostics(&fixture.host.snapshot(), &uri, Some(&first_id));
    assert_eq!(repeat_id, None, "an unchanged document keeps its result id");

    fixture
        .host
        .change(&uri, 2, &[replace(repaired)])
        .expect("the overlay applies");
    assert!(
        only_overload_no_match(fixture.lsp()).is_empty(),
        "the repaired text reports nothing: {:?}",
        fixture.lsp()
    );
    assert!(
        only_overload_no_match(fixture.check()).is_empty(),
        "the closed-file checker agrees the repaired text is clean"
    );
    let (repaired_id, _) = document_diagnostics(&fixture.host.snapshot(), &uri, None);
    assert_ne!(
        repaired_id.expect("a report id for the repaired text"),
        first_id,
        "a changed document answers a new result id"
    );

    fixture
        .host
        .change(&uri, 3, &[replace(broken)])
        .expect("the overlay applies");
    assert_eq!(
        only_overload_no_match(fixture.lsp())
            .iter()
            .map(|(code, ..)| *code)
            .collect::<Vec<_>>(),
        vec![2769, 2769, 2769],
        "the re-introduced mistakes report in source order"
    );
    assert_eq!(
        only_overload_no_match(fixture.check()),
        only_overload_no_match(fixture.lsp())
    );
}

/// **Contract.** The 2769 anchor is a
/// **client-facing UTF-16 range**: a non-BMP identifier earlier on the line is
/// one `char` but two UTF-16 code units (and four UTF-8 bytes), so the
/// published column must be 16 where the stage's byte range says 116 (column
/// 18 in bytes). Both the LSP publish path and the closed-file checker agree in
/// bytes; the projection is what the client sees.
#[test]
fn the_overload_no_match_anchor_is_utf16_on_the_publish_path() {
    let source = "function f(x: number): void;\nfunction f(x: string): void;\nfunction f(_: number | string): void {}\nconst 𠀀 = 1; f(true);\n";
    let fixture = Fixture::new(source);
    let lsp = only_overload_no_match(fixture.lsp());
    assert_eq!(
        lsp.iter().map(|(code, ..)| *code).collect::<Vec<_>>(),
        vec![2769],
        "the multi-candidate report is the only diagnostic: {lsp:?}"
    );
    assert_eq!(
        only_overload_no_match(fixture.check()),
        lsp,
        "both paths agree in bytes"
    );
    assert_eq!(lsp[0].1, 116, "the stage's range stays in bytes");

    let snapshot = fixture.host.snapshot();
    let document = snapshot
        .document_by_path(Path::new(PAGE))
        .expect("the page is open");
    let projected = to_lsp_diagnostic(
        document,
        &internal_diagnostics(&snapshot, &path_to_uri(Path::new(PAGE)))
            .into_iter()
            .find(|diagnostic| diagnostic.code.number() == 2769)
            .expect("the multi-candidate report"),
    );
    assert_eq!(projected.range.start.line, 3);
    assert_eq!(projected.range.start.character, 16);
    assert_eq!(projected.range.end.character, 20);
    assert_eq!(projected.message, OVERLOAD_2769_VOID);
}

/// **Contract.** The `new` site's count and its
/// argument relation reach the **project** path — the LSP publish edge and the
/// closed-file `hapx check` — not only the pure type stage, and both agree
/// record for record (code, byte range, message), across a `didChange` too.
#[test]
fn the_lsp_and_the_closed_file_check_agree_on_construct_type_arguments() {
    let broken = "class Box<T> { constructor(_: T) {} }\nnew Box<number>('x');\nnew Box<number, string>(1);\n";
    let mut fixture = Fixture::new(broken);
    let lsp = fixture.lsp();
    let check = fixture.check();
    assert_eq!(
        lsp.iter().map(|(code, ..)| *code).collect::<Vec<_>>(),
        vec![2345, 2558],
        "the construct argument relation and the type-argument count: {lsp:?}"
    );
    assert_eq!(
        check, lsp,
        "the closed-file checker agrees record for record"
    );
    assert_eq!(
        lsp.iter()
            .map(|(_, _, _, message)| message.clone())
            .collect::<Vec<_>>(),
        vec![
            "Argument of type 'string' is not assignable to parameter of type 'number'."
                .to_string(),
            "Expected 1 type arguments, but got 2.".to_string(),
        ]
    );

    // `resultId` is the report's digest of the current text: unchanged answers
    // `None`, a changed document answers a new id.
    let uri = path_to_uri(Path::new(PAGE));
    let (first_id, _) = document_diagnostics(&fixture.host.snapshot(), &uri, None);
    let first_id = first_id.expect("a report id for the first answer");
    let (repeat_id, _) = document_diagnostics(&fixture.host.snapshot(), &uri, Some(&first_id));
    assert_eq!(repeat_id, None, "an unchanged document keeps its result id");

    // A `didChange` that repairs both mistakes clears the publish answer and
    // the checker's.
    fixture
        .host
        .change(
            &uri,
            2,
            &[replace(
                "class Box<T> { constructor(_: T) {} }\nnew Box<number>(1);\n",
            )],
        )
        .expect("the overlay applies");
    assert!(
        fixture.lsp().is_empty(),
        "the repaired text reports nothing: {:?}",
        fixture.lsp()
    );
    assert!(
        fixture.check().is_empty(),
        "the closed-file checker agrees the repaired text is clean: {:?}",
        fixture.check()
    );
    let (repaired_id, _) = document_diagnostics(&fixture.host.snapshot(), &uri, None);
    assert_ne!(
        repaired_id.expect("a report id for the repaired text"),
        first_id,
        "a changed document answers a new result id"
    );

    // Re-introducing the count restores exactly one report on both paths.
    fixture
        .host
        .change(&uri, 3, &[replace(broken)])
        .expect("the overlay applies");
    assert_eq!(
        fixture
            .lsp()
            .iter()
            .map(|(code, ..)| *code)
            .collect::<Vec<_>>(),
        vec![2345, 2558],
        "the re-introduced mistakes report in source order"
    );
    assert_eq!(
        fixture.check(),
        fixture.lsp(),
        "the closed-file checker follows the overlay"
    );
}

/// **Contract.** The construct site's ranges
/// are **client-facing UTF-16 ranges**, not the stage's byte ranges: a non-BMP
/// identifier earlier on the line is one `char` but two UTF-16 code units (and
/// four UTF-8 bytes), so a byte/UTF-16 mix-up moves the anchor by two columns.
/// Both construct diagnostics are covered — the 2558 anchored on the written
/// list and the 2345 anchored on the mismatching argument.
///
/// The CLI/check path keeps bytes (that is its own contract), the LSP publish
/// path converts, and both name the same source text.
#[test]
fn the_construct_site_ranges_are_utf16_on_the_publish_path() {
    // 2558: the list starts after `const 𠀀 = 1; new A<` — 6 ASCII + one
    // non-BMP char (2 UTF-16 units) + 12 ASCII = column 20, and `number` is 6
    // units wide. In bytes the same anchor starts at 22 (the identifier is four
    // bytes), so the two answers cannot be confused.
    let source = "const 𠀀 = 1; new A<number>();\nclass A {}\n";
    let fixture = Fixture::new(source);
    let lsp = fixture.lsp();
    assert_eq!(
        lsp.iter().map(|(code, ..)| *code).collect::<Vec<_>>(),
        vec![2558],
        "the count report is the only diagnostic: {lsp:?}"
    );
    assert_eq!(fixture.check(), lsp, "both paths agree in bytes");

    let snapshot = fixture.host.snapshot();
    let document = snapshot
        .document_by_path(Path::new(PAGE))
        .expect("the page is open");
    let projected = to_lsp_diagnostic(
        document,
        &internal_diagnostics(&snapshot, &path_to_uri(Path::new(PAGE)))
            .into_iter()
            .next()
            .expect("the count report"),
    );
    assert_eq!(projected.range.start.line, 0);
    assert_eq!(projected.range.start.character, 20);
    assert_eq!(projected.range.end.character, 26);
    assert_eq!(projected.message, "Expected 0 type arguments, but got 1.");

    // 2345: the argument `'x'` starts at column 30 (14 UTF-16 units of prefix
    // through `new Box<number>(`), where the byte offset is 70 (the first line
    // is 38 bytes and the non-BMP char adds two more bytes); `'x'` is three
    // units wide.
    let source = "class Box<T> { constructor(_: T) {} }\nconst 𠀀 = 1; new Box<number>('x');\n";
    let fixture = Fixture::new(source);
    let lsp = fixture.lsp();
    assert_eq!(
        lsp.iter().map(|(code, ..)| *code).collect::<Vec<_>>(),
        vec![2345],
        "the argument relation is the only diagnostic: {lsp:?}"
    );
    assert_eq!(fixture.check(), lsp, "both paths agree in bytes");
    assert_eq!(
        lsp[0].1, 70,
        "the stage's own range stays in bytes (byte 70 is UTF-16 column 30)"
    );

    let snapshot = fixture.host.snapshot();
    let document = snapshot
        .document_by_path(Path::new(PAGE))
        .expect("the page is open");
    let projected = to_lsp_diagnostic(
        document,
        &internal_diagnostics(&snapshot, &path_to_uri(Path::new(PAGE)))
            .into_iter()
            .next()
            .expect("the argument relation"),
    );
    assert_eq!(projected.range.start.line, 1);
    assert_eq!(projected.range.start.character, 30);
    assert_eq!(projected.range.end.character, 33);
    assert_eq!(
        projected.message,
        "Argument of type 'string' is not assignable to parameter of type 'number'."
    );
}

// ------------------------: nominal callees and index signatures

/// **Contract.** A **class value** called is the
/// reference's TS 2348 — the "did you mean `new`?" spelling — not the 2349
/// family, and both spellings of the value (the class name itself and a binding
/// that only names it) report it at the callee.
///
/// Unlike 2349/2351, the 2348 report spans the **whole call** (`A()`, `A(1, 2)`,
/// `(A)()`), which is the reference's own anchor. The nominal fact comes from the
/// declaration the callee names, because the interned type of a class value is
/// the same reference an instance has.
#[test]
fn a_class_value_call_is_the_reference_2348() {
    let (code, anchor, message) = only("class A {}\nA();\n");
    assert_eq!((code, anchor.as_str()), (2348, "A()"));
    assert_eq!(
        message,
        "Value of type 'typeof A' is not callable. Did you mean to include 'new'?"
    );

    // Through a binding: the value is still the class, and the message still
    // names the constructor object.
    let (code, anchor, message) = only("class A {}\nconst b = A;\nb();\n");
    assert_eq!((code, anchor.as_str()), (2348, "b()"));
    assert_eq!(
        message,
        "Value of type 'typeof A' is not callable. Did you mean to include 'new'?"
    );

    // The 2348 anchor is the **whole call**, not the callee: with arguments and
    // with a parenthesised callee the reference spans `A(1, 2)` and `(A)()`.
    let (code, anchor, _) = only("class A {}\nA(1, 2);\n");
    assert_eq!((code, anchor.as_str()), (2348, "A(1, 2)"));
    let (code, anchor, _) = only("class A {}\n(A)();\n");
    assert_eq!((code, anchor.as_str()), (2348, "(A)()"));

    // The same value is constructable: `new b()` (and `new A()`) stay silent.
    silent("class A {}\nconst b = A;\nnew b();\n");
    silent("class A {}\nnew A();\n");
    // A class value with constructor arguments keeps its argument relation.
    silent("class A { constructor(x: number) {} }\nnew A(1);\n");
}

/// **Contract.** An ArkUI **`struct` value** written as its own
/// declaration name is component construction, not a class-value call. The
/// `@Component`/`@Entry` component forms and the `@Builder`/`build` bodies are
/// silent; the exception is limited to the direct name, so an alias still
/// reports the class-value 2348 (below).
#[test]
fn an_arkui_struct_component_call_is_not_the_class_value_2348() {
    // The two component declarations this project uses, called from the
    // ordinary `build`/`@Builder` bodies that the real compiler accepts.
    silent("@Component\nstruct Page { build() {} }\n@Builder\nfunction page() { Page(); }\n");
    silent("@Entry\n@Component\nstruct Page { build() {} }\nPage();\n");
    silent(
        "@Component\nstruct Card { build() {} }\n@Entry\n@Component\nstruct Page {\n  build() { Card(); }\n}\n",
    );
    // A second component in the same file, called from a builder — the shape
    // the sample-project replay reports (`Index()` inside `@Builder`).
    silent(
        "@Component\nstruct Index { build() {} }\n@Component\nstruct Detail { build() {} }\n@Builder\nfunction pages() { Index(); Detail(); }\n",
    );
}

/// **Contract.** Recognising the ArkUI component call must
/// not relax the class-value rule: an **aliased** struct keeps the reference's
/// 2348, an **annotated** struct binding is the instance side (2349), and a
/// namespace-qualified component stays the existing undecided/silent shape.
#[test]
fn arkui_struct_aliases_and_annotations_keep_their_existing_verdicts() {
    let (code, anchor, message) =
        only("@Component\nstruct Page { build() {} }\nconst p = Page;\np();\n");
    assert_eq!((code, anchor.as_str()), (2348, "p()"));
    assert_eq!(
        message,
        "Value of type 'typeof Page' is not callable. Did you mean to include 'new'?"
    );

    let (code, anchor, message) =
        only("@Component\nstruct Page { build() {} }\ndeclare const p: Page;\np();\n");
    assert_eq!((code, anchor.as_str()), (2349, "p"));
    assert_eq!(
        message,
        "This expression is not callable.\n  Type 'Page' has no call signatures."
    );

    // A parenthesised name is not the ArkUI component form, so it keeps the
    // class-value spelling rather than becoming the exception.
    let (code, anchor, message) = only("@Component\nstruct Page { build() {} }\n(Page)();\n");
    assert_eq!((code, anchor.as_str()), (2348, "(Page)()"));
    assert_eq!(
        message,
        "Value of type 'typeof Page' is not callable. Did you mean to include 'new'?"
    );

    // A namespace-qualified reference is not the syntactic component form this
    // rule reads; it stays silent exactly as before the fix.
    silent("namespace N { @Component export struct Page { build() {} } }\nN.Page();\n");
}

/// **Contract.** The exception is structural, not a
/// suppression: a real class called next to a legal struct call still reports
/// its 2348, and the struct call does not become a diagnostic either.
#[test]
fn a_class_value_call_beside_a_struct_call_still_reports_2348() {
    let diagnostics =
        check_types("@Component\nstruct Card { build() {} }\nclass A {}\nCard();\nA();\n");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    let diagnostic = &diagnostics[0];
    assert_eq!(diagnostic.code.number(), 2348);
    assert_eq!(
        diagnostic.message,
        "Value of type 'typeof A' is not callable. Did you mean to include 'new'?"
    );
}

/// **Contract.** A **class instance** called is TS
/// 2349 and `new` over one is TS 2351, both anchored on the callee; an instance
/// is recognised from the `new` that produced it or from a class annotation,
/// which denotes the instance side.
#[test]
fn a_class_instance_call_is_2349_and_new_is_2351() {
    let (code, anchor, message) = only("class A {}\nconst a = new A();\na();\n");
    assert_eq!((code, anchor.as_str()), (2349, "a"));
    assert_eq!(
        message,
        "This expression is not callable.\n  Type 'A' has no call signatures."
    );

    let (code, anchor, message) = only("class A {}\nconst a = new A();\nnew a();\n");
    assert_eq!((code, anchor.as_str()), (2351, "a"));
    assert_eq!(
        message,
        "This expression is not constructable.\n  Type 'A' has no construct signatures."
    );

    // A **class annotation** denotes the instance, so an uninitialised binding
    // is an instance too, and so is a parenthesised `new` expression.
    let (code, anchor, message) = only("class A {}\ndeclare const a: A;\na();\n");
    assert_eq!((code, anchor.as_str()), (2349, "a"));
    assert_eq!(
        message,
        "This expression is not callable.\n  Type 'A' has no call signatures."
    );
    let (code, anchor, message) = only("class A {}\nnew (new A());\n");
    assert_eq!((code, anchor.as_str()), (2351, "(new A())"));
    assert_eq!(
        message,
        "This expression is not constructable.\n  Type 'A' has no construct signatures."
    );

    // An optional call reads the same instance.
    let (code, anchor, _) = only("class A {}\nconst a = new A();\na?.();\n");
    assert_eq!((code, anchor.as_str()), (2349, "a"));
}

/// **Contract.** An **interface** answers by the
/// signature members it declares: a call signature makes the value callable
/// (silent), a construct signature makes it constructable (silent), and an
/// interface with neither is the 2349/2351 family.
#[test]
fn an_interface_answers_by_its_declared_signature_members() {
    // A callable interface: the reference is silent on a call.
    silent("interface F { (x: number): void }\ndeclare const f: F;\nf(1);\n");
    // A constructable interface: `new` is silent.
    silent("interface C { new (): Date }\ndeclare const c: C;\nnew c();\n");
    // Neither signature: the 2349/2351 family, with the interface's own name.
    let (code, anchor, message) = only("interface I { a: number }\ndeclare const i: I;\ni();\n");
    assert_eq!((code, anchor.as_str()), (2349, "i"));
    assert_eq!(
        message,
        "This expression is not callable.\n  Type 'I' has no call signatures."
    );
    let (code, anchor, message) =
        only("interface I { a: number }\ndeclare const i: I;\nnew i();\n");
    assert_eq!((code, anchor.as_str()), (2351, "i"));
    assert_eq!(
        message,
        "This expression is not constructable.\n  Type 'I' has no construct signatures."
    );
    // A call-only interface is the reference's TS 7009 family on the construct
    // side, which this batch does not report: silence, registered as a miss.
    silent("interface F { (x: number): void }\ndeclare const f: F;\nnew f();\n");
}

/// **Contract.** An **index-signature type literal**
/// reports the 2349/2351 family with the signature spelled in the message,
/// byte for byte: the signature prints before the properties, its parameter
/// name is kept, and a literal that also writes a call signature keeps the
/// fail-closed silence (a call signature is not modelled).
#[test]
fn an_index_signature_type_literal_keeps_the_reference_message() {
    let (code, anchor, message) = only("declare const o: { [k: string]: number };\no();\n");
    assert_eq!((code, anchor.as_str()), (2349, "o"));
    assert_eq!(
        message,
        "This expression is not callable.\n  Type '{ [k: string]: number; }' has no call signatures."
    );
    let (code, anchor, message) = only("declare const o: { [k: string]: number };\nnew o();\n");
    assert_eq!((code, anchor.as_str()), (2351, "o"));
    assert_eq!(
        message,
        "This expression is not constructable.\n  Type '{ [k: string]: number; }' has no construct signatures."
    );
    // A non-string key and a signature beside a property keep their spellings,
    // and the reference prints the signatures first.
    let (_, _, message) = only("declare const o: { [k: number]: string };\no();\n");
    assert_eq!(
        message,
        "This expression is not callable.\n  Type '{ [k: number]: string; }' has no call signatures."
    );
    let (_, _, message) = only("declare const o: { a: number; [k: string]: number };\no();\n");
    assert_eq!(
        message,
        "This expression is not callable.\n  Type '{ [k: string]: number; a: number; }' has no call signatures."
    );
    // A call signature the lowering does not model keeps the whole literal
    // fail-closed, index signature or not.
    silent("declare const o: { [k: string]: number; (): void };\no();\n");
    // A relation that meets an index signature is not modelled either: the
    // object literal is not accepted by, and does not accept, a property list.
    silent("declare const o: { [k: string]: number };\nconst n: { a: number } = o;\n");
}

/// **Contract.** Declarations of the same interface
/// **merge**, so their signature members accumulate: a call signature in one
/// declaration makes the merged interface callable regardless of which
/// declaration came first, and the same holds for a construct signature.
#[test]
fn merged_interface_declarations_accumulate_their_signatures() {
    let callable = "interface F { (x: number): void }\ninterface F { a: number }\ndeclare const f: F;\nf(1);\n";
    silent(callable);
    // The other declaration order must not change the answer.
    silent(
        "interface F { a: number }\ninterface F { (x: number): void }\ndeclare const f: F;\nf(1);\n",
    );
    let constructable =
        "interface C { new (): Date }\ninterface C { a: number }\ndeclare const c: C;\nnew c();\n";
    silent(constructable);
    silent(
        "interface C { a: number }\ninterface C { new (): Date }\ndeclare const c: C;\nnew c();\n",
    );
    // A merge with neither signature is still the 2349 family.
    let (code, anchor, _) =
        only("interface I { a: number }\ninterface I { b: string }\ndeclare const i: I;\ni();\n");
    assert_eq!((code, anchor.as_str()), (2349, "i"));
}

/// **Contract.** A **construct-only** interface is
/// callable nowhere: the reference answers a call with TS 2348 spelled on the
/// value's *type* (`Value of type 'C' …`, no `typeof`, because the value is not
/// a constructor object), and `new` stays silent.
#[test]
fn a_construct_only_interface_call_is_the_reference_2348() {
    let (code, anchor, message) = only("interface C { new (): Date }\ndeclare const c: C;\nc();\n");
    assert_eq!((code, anchor.as_str()), (2348, "c()"));
    assert_eq!(
        message,
        "Value of type 'C' is not callable. Did you mean to include 'new'?"
    );
    // The same report spans the whole call when it has arguments.
    let (code, anchor, message) =
        only("interface C { new (x: number): Date }\ndeclare const c: C;\nc(1);\n");
    assert_eq!((code, anchor.as_str()), (2348, "c(1)"));
    assert_eq!(
        message,
        "Value of type 'C' is not callable. Did you mean to include 'new'?"
    );
    silent("interface C { new (): Date }\ndeclare const c: C;\nnew c();\n");
}

/// **Contract.** A `readonly` index signature keeps
/// its modifier in the message, and `readonly` is read as a modifier only when a
/// name follows it (a property *named* `readonly` stays a property).
#[test]
fn a_readonly_index_signature_keeps_its_modifier() {
    let (code, anchor, message) =
        only("declare const o: { readonly [k: string]: number };\no();\n");
    assert_eq!((code, anchor.as_str()), (2349, "o"));
    assert_eq!(
        message,
        "This expression is not callable.\n  Type '{ readonly [k: string]: number; }' has no call signatures."
    );
    let (code, _, message) = only("declare const o: { readonly [k: string]: number };\nnew o();\n");
    assert_eq!(code, 2351);
    assert_eq!(
        message,
        "This expression is not constructable.\n  Type '{ readonly [k: string]: number; }' has no construct signatures."
    );
    // `readonly` without a following name is the property's *name*.
    let (code, anchor, _) = only("declare const o: { readonly: number };\no();\n");
    assert_eq!((code, anchor.as_str()), (2349, "o"));
    // A `readonly` **property** and a **method** member cannot be spelled
    // faithfully by this stage (`{ readonly a: number; }`, `m(): void`), so the
    // literal fails closed rather than printing a different type.
    silent("declare const o: { readonly a: number };\no();\n");
    silent("declare const o: { m(): void };\no();\n");
    silent("declare const o: { m(): void; [k: string]: unknown };\no();\n");
}

/// **Contract.** A **generic class annotation**
/// (`A<number>`) denotes the instance side of `A`, exactly like the bare name,
/// and the message keeps the instantiation.
#[test]
fn a_generic_class_annotation_is_an_instance() {
    let (code, anchor, message) = only("class A<T> {}\ndeclare const a: A<number>;\na();\n");
    assert_eq!((code, anchor.as_str()), (2349, "a"));
    assert_eq!(
        message,
        "This expression is not callable.\n  Type 'A<number>' has no call signatures."
    );
}

/// **Contract.** The nominal shapes this
/// batch does **not** reach stay silent and are registered as batch misses
/// (`MEASURED_MISSING`), so closing one has to delete its assertion here in the
/// same commit:
///
/// * a **parameter** annotated with a class (`function g(x: A) { x(); }`) — the
///   reference's 2349;
/// * a **class value with constructor arguments** (`new b('x')`) — the
///   reference's 2345, because the constructor group is gathered only for a
///   bare class name;
/// * a **type alias** to an object type used as a callee — the reference's 2349,
///   because the call position does not expand the alias;
/// * a **`typeof A`** annotation — the reference's 2348, because the lowering
///   does not model type queries;
/// * a **method**, **accessor** or **readonly property** member of a type
///   literal — the reference's 2349 with a spelling this stage cannot reproduce,
///   so the literal fails closed;
/// * a **recovered** interface body (an ArkTS syntax error such as a generic
///   call signature) — no nominal answer is recorded at all.
#[test]
fn the_registered_nominal_gaps_stay_silent() {
    silent("class A {}\nfunction g(x: A) { x(); }\n");
    silent("class A { constructor(x: number) {} }\nconst b = A;\nnew b('x');\n");
    silent("type C = { a: number };\ndeclare const c: C;\nc();\n");
    // A **`typeof A`** annotation is a constructor object the lowering does not
    // model; the reference's 2348 stays a registered miss.
    silent("class A {}\ndeclare const b: typeof A;\nb();\n");
    // A recovered (parse-error) interface body must not produce a nominal
    // answer: `interface F { <T>(x: T): void }` is a syntax error in ArkTS mode,
    // and the reference stays silent there.
    silent("interface F { <T>(x: T): void }\ndeclare const f: F;\nf(1);\n");
}

/// **Contract.** The nominal answers reach the
/// **project** path — the LSP publish edge and the closed-file `hapx check` —
/// not only the pure type stage, and both agree record for record (code, byte
/// range, message), across a `didChange` and its `resultId`.
#[test]
fn the_lsp_and_the_closed_file_check_agree_on_nominal_callees() {
    let broken = "class A {}\nconst b = A;\nb();\nconst a = new A();\na();\nnew a();\ndeclare const o: { [k: string]: number };\no();\n";
    let mut fixture = Fixture::new(broken);
    let lsp = fixture.lsp();
    assert_eq!(
        lsp.iter().map(|(code, ..)| *code).collect::<Vec<_>>(),
        vec![2348, 2349, 2351, 2349],
        "class value, instance call, instance `new`, index-signature callee: {lsp:?}"
    );
    assert_eq!(
        fixture.check(),
        lsp,
        "the closed-file checker agrees record for record"
    );
    assert_eq!(
        lsp.iter()
            .map(|(_, _, _, message)| message.clone())
            .collect::<Vec<_>>(),
        vec![
            "Value of type 'typeof A' is not callable. Did you mean to include 'new'?".to_string(),
            "This expression is not callable.\n  Type 'A' has no call signatures.".to_string(),
            "This expression is not constructable.\n  Type 'A' has no construct signatures."
                .to_string(),
            "This expression is not callable.\n  Type '{ [k: string]: number; }' has no call signatures."
                .to_string(),
        ]
    );

    let uri = path_to_uri(Path::new(PAGE));
    let (first_id, _) = document_diagnostics(&fixture.host.snapshot(), &uri, None);
    let first_id = first_id.expect("a report id for the first answer");
    let (repeat_id, _) = document_diagnostics(&fixture.host.snapshot(), &uri, Some(&first_id));
    assert_eq!(repeat_id, None, "an unchanged document keeps its result id");

    // A `didChange` that repairs every misuse clears both answers.
    fixture
        .host
        .change(
            &uri,
            2,
            &[replace(
                "class A {}\nconst b = A;\nnew b();\nconst a = new A();\nconst n: number = 1;\n",
            )],
        )
        .expect("the overlay applies");
    assert!(
        fixture.lsp().is_empty(),
        "the repaired text reports nothing: {:?}",
        fixture.lsp()
    );
    assert!(
        fixture.check().is_empty(),
        "the closed-file checker agrees the repaired text is clean: {:?}",
        fixture.check()
    );
    let (repaired_id, _) = document_diagnostics(&fixture.host.snapshot(), &uri, None);
    assert_ne!(
        repaired_id.expect("a report id for the repaired text"),
        first_id,
        "a changed document answers a new result id"
    );

    // Re-introducing the text restores all four reports on both paths.
    fixture
        .host
        .change(&uri, 3, &[replace(broken)])
        .expect("the overlay applies");
    assert_eq!(
        fixture
            .lsp()
            .iter()
            .map(|(code, ..)| *code)
            .collect::<Vec<_>>(),
        vec![2348, 2349, 2351, 2349],
        "the re-introduced misuses report in source order"
    );
    assert_eq!(
        fixture.check(),
        fixture.lsp(),
        "the closed-file checker follows the overlay"
    );
}

/// **Contract.** The 2348 anchor is the whole
/// call expression and reaches the client as a **UTF-16 range**: a non-BMP
/// identifier earlier on the same line is one `char` but two UTF-16 code units
/// (and four UTF-8 bytes), so a byte/UTF-16 mix-up moves the anchor by two
/// columns.
#[test]
fn the_nominal_anchor_is_utf16_on_the_publish_path() {
    let source = "class A {} const 𠀀 = 1; A();\n";
    let fixture = Fixture::new(source);
    let lsp = fixture.lsp();
    assert_eq!(
        lsp.iter().map(|(code, ..)| *code).collect::<Vec<_>>(),
        vec![2348],
        "the class-value call is the only diagnostic: {lsp:?}"
    );
    assert_eq!(fixture.check(), lsp, "both paths agree in bytes");

    // `class A {} const ` is 17 ASCII characters, the non-BMP identifier is one
    // character (two UTF-16 units), and ` = 1; ` is 6 more: `A()` starts at
    // UTF-16 column 25 and is three units wide. In bytes the same anchor starts
    // at 27.
    let snapshot = fixture.host.snapshot();
    let document = snapshot
        .document_by_path(Path::new(PAGE))
        .expect("the page is open");
    let diagnostic = internal_diagnostics(&snapshot, &path_to_uri(Path::new(PAGE)))
        .into_iter()
        .next()
        .expect("the class-value report");
    let projected = to_lsp_diagnostic(document, &diagnostic);
    assert_eq!(projected.range.start.line, 0);
    assert_eq!(projected.range.start.character, 25);
    assert_eq!(projected.range.end.character, 28);
    assert_eq!(
        projected.message,
        "Value of type 'typeof A' is not callable. Did you mean to include 'new'?"
    );
}

// ------------------------------------------------- the batch measurement

/// The committed measurement corpus and the reference baseline it is measured
/// against.
///
/// The baseline is collected from **vanilla TypeScript 4.9.5**
/// (`callable_oracle.js`, identity recorded in the JSON), *not* from the
/// DevEco-customized compiler the blessed type oracle names. It exists so
/// 2349/2351 and the existing call-diagnostic family are measured by batch —
/// agree / false positive / false negative — instead of only by hand-picked
/// cases, and so a reviewer can regenerate it with one documented command.
const CALLABLE_CASES: &str = include_str!("../reference/types/callable_cases.json");
const CALLABLE_BASELINE: &str = include_str!("../reference/types/callable_baseline.json");

/// The measured totals the committed corpus and stage produce. Changing any of
/// them is a deliberate act: `false_positive` must stay **0** (a new report on
/// code the reference accepts is the regression this measurement exists for),
/// and a shrinking `agree` means a reference diagnostic stopped being
/// reproduced.
///
///  construct-site slice moved the batch from the totals
/// (36 agree / 0 fp / 5 fn over 55 cases) to 43 / 0 / 6, a review rework took it
/// to 46 / 0 / 12 over 78 cases, the **nominal/index-signature slice** took it
/// to 66 / 0 / 24 over 119 cases, and the **multi-candidate TS 2769** slice
/// takes it to **69 / 0 / 26 over 124 cases**:
///
/// * the call, class-method and construct overload groups agree byte for byte —
///   `overload-no-match-2769`, `method-overload-2769` and
///   `ctor-overload-2769` are no longer misses;
/// * five cases were appended for the 2769 family's boundaries: the method group
///   is the third agree, and the other four are **registered** misses —
///   optional parameters spell `y?: string | undefined`, rest parameters spell
///   `...xs: string[]`, more than three candidates use the reference's
///   last-overload wording, and a group with an arity-ineligible candidate
///   collapses to a single 2345;
/// * the remaining appended cases are silent in the reference (a correct count,
///   an inferred constructor, a callable/constructable interface, a literal with
///   a call signature), so the zero-false-positive half asserts them rather than
///   `agree`.
///
/// Twenty-six **registered** misses remain, each with its reason beside its entry in
/// [`MEASURED_MISSING`]: the class `extends` constraint (2344), the
/// repeated-parameter substitution (2345), the qualified heritage base (2345),
/// the three class-declaration shapes this stage cannot reach (a class in a
/// function body, a class expression, a namespace-qualified class — 2558 and
/// 2345 each), a parameter's class annotation (2349), a class value's
/// constructor arguments (2345), a type alias used as a callee (2349), `new`
/// over a call-only interface (2554 + 7009), a `typeof A` annotation (2348), the
/// type-literal spellings this stage cannot reproduce — a method or accessor
/// member (2349, alone and beside an index signature) and a `readonly` property
/// with an identifier, string, numeric or computed name (2349), including the
/// readonly-property-beside-readonly-index spelling — and the 2769 boundaries
/// above.
///
/// [`Expr::New`]: arkts_lsp::analysis::body::Expr::New
const MEASURED_AGREE: usize = 69;
const MEASURED_FALSE_POSITIVES: usize = 0;
const MEASURED_FALSE_NEGATIVES: usize = 26;
/// Each entry is `<case id>:<reference code>` for a reference diagnostic this
/// stage does not reproduce, with the reason recorded here. Any addition is a
/// new documented gap; any removal means the gap closed.
const MEASURED_MISSING: &[&str] = &[
    // A class type parameter's `extends` clause is not lowered
    // (`class_type_parameter_decls` reads names and `=` markers only), so a
    // violated constraint is the reference's 2344 and this stage's silence
    // (; also pinned by
    // `the_construct_substitution_boundaries_stay_silent`).
    "ctor-generic-constraint-violated:2344",
    // One declared type parameter at two argument positions makes the
    // substitution unprovable (the shared `call_mapping` rule generic calls
    // follow too), so the reference's 2345 on the second argument is a
    // registered miss.
    "ctor-generic-repeated-parameter:2345",
    // A qualified heritage base (`extends ns.Base`) is not resolved: following
    // the head identifier would report against a same-named local class, so the
    // relation fails closed. The reference's 2345 on
    // the mismatching argument is the recorded miss.
    "ctor-qualified-base-mismatch:2345",
    // `new` over a **call-only interface** is the reference's 7009 family (an
    // implicit-`any` report this batch does not own) plus the arity it still
    // prints; the shared verdict stays indeterminate, so neither is reported
    "name-call-interface-new:2554",
    "name-call-interface-new:7009",
    // A **class value used as a constructor** does reach the target through the
    // nominal fact, but its constructor *arguments* need the constructor group,
    // which is gathered only for a bare class name: `new b('x')` is the
    // reference's 2345 and a recorded miss.
    "name-class-value-ctor-arg:2345",
    // A **method** or **accessor** member of a type literal is printed by the
    // reference with its parameter list (`m(): void`), while this stage renders
    // a function-typed property (`m: () => unknown`) — a spelling it cannot
    // reproduce, so the literal fails closed instead of printing a different
    // type. Both the bare and the index-signature form are
    // recorded.
    "name-method-index-literal-call:2349",
    "name-method-literal-call:2349",
    // A **parameter** annotated with a class is a local binding this stage does
    // not resolve through the declaration table, so `x()` in
    // `function g(x: A)` is the reference's 2349 and a recorded miss.
    "name-parameter-instance-call:2349",
    // A **readonly property** keeps its modifier in the reference's message
    // (`{ readonly a: number; }`) and this stage does not carry it on a property,
    // so the literal fails closed. The same holds for the string-, numeric- and
    // computed-name spellings and for a readonly property beside a readonly
    // index signature.
    "name-readonly-computed-property-call:2349",
    "name-readonly-index-and-string-property:2349",
    "name-readonly-number-property-call:2349",
    "name-readonly-property-call:2349",
    "name-readonly-string-property-call:2349",
    // A **type alias** to an object type is not expanded at a call position, so
    // its callee stays a named reference the verdict cannot decide: the
    // reference's 2349 is a recorded miss.
    "name-type-alias-call:2349",
    // A **`typeof A`** annotation denotes the constructor object; the lowering
    // does not model type queries, so the reference's 2348 is a recorded miss
    "name-typeof-annotation-call:2348",
    // A **class expression** (`const C = class {}`) is a declarator initializer,
    // not an `ItemKind::Class` item, so the same two facts are unreachable.
    "new-class-expression-arg:2345",
    "new-class-expression-typeargs:2558",
    // A **namespace-qualified** callee (`new ns.C<…>`) is a `Member` expression;
    // `class_item_of` follows plain names only, and resolving the qualifier
    // would need the namespace table this stage does not read. Both the count
    // and the constructor relation are recorded misses.
    "new-namespace-class-arg:2345",
    "new-namespace-class-typeargs:2558",
    // A class declared **inside a function body** owns no class item this
    // stage's `class_item_of` follows (the name is a local binding), and the
    // body's own `class` statement is not visited by the top-level member
    // lowering, so neither its declared type-parameter list nor its constructor
    // surface is reachable: the reference's 2558 and 2345 are recorded misses
    "new-nested-class-arg:2345",
    "new-nested-class-typeargs:2558",
    // A group with one **arity-ineligible** candidate makes the reference number
    // only the arity-viable one, which is a single TS 2345; the renderer's
    // numbering (all candidates arity-viable) does not reproduce that, so the
    // selection's success is silent.
    "overload-arity-ineligible-2769:2345",
    // More than three candidates switch the reference to
    // `The last overload gave the following error.` — a different message this
    // renderer does not spell.
    "overload-four-signatures-2769:2769",
    // An optional parameter's declared surface includes `| undefined`
    // (`y?: string | undefined`), which the candidate line must reproduce; the
    // renderer fails closed on optional parameters.
    "overload-optional-params-2769:2769",
    // A rest parameter's declared surface is `...xs: string[]`; the renderer
    // fails closed on rest parameters.
    "overload-rest-params-2769:2769",
];

#[derive(serde::Deserialize)]
struct CallableCases {
    cases: Vec<CallableCase>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct CallableCase {
    id: String,
    source: String,
}

#[derive(serde::Deserialize)]
struct CallableBaseline {
    kind: String,
    reference: CallableReference,
    results: Vec<CallableResult>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct CallableReference {
    compiler_version: String,
    compiler_sha256: String,
    npm_package: String,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct CallableResult {
    id: String,
    semantic_diagnostics: Vec<CallableDiagnostic>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct CallableDiagnostic {
    code: u32,
    start: u32,
    end: u32,
    message: String,
}

/// The UTF-16 offset of a byte offset in `source` (the stage answers bytes).
fn utf16_offset(source: &str, byte: u32) -> u32 {
    source[..byte as usize].encode_utf16().count() as u32
}

/// **Contract.** The stage is measured against the
/// committed vanilla-TypeScript baseline by batch: every reference diagnostic
/// either agrees exactly (code, UTF-16 range, message) or is a recorded
/// false negative, and no diagnostic the stage prints is absent from the
/// reference (false positive).
///
/// The baseline's identity is pinned, so swapping the compiler (or a re-bless
/// that changed it) fails here rather than silently re-baselining the batch.
#[test]
fn the_callable_batch_is_measured_against_the_vanilla_reference() {
    let cases: CallableCases =
        serde_json::from_str(CALLABLE_CASES).expect("the case corpus parses");
    let baseline: CallableBaseline =
        serde_json::from_str(CALLABLE_BASELINE).expect("the reference baseline parses");
    assert_eq!(
        baseline.kind, "vanilla-typescript",
        "the measurement baseline names its compiler identity"
    );
    assert_eq!(baseline.reference.compiler_version, "4.9.5");
    assert_eq!(baseline.reference.npm_package, "typescript@4.9.5");
    assert_eq!(
        baseline.reference.compiler_sha256,
        "2e78d8d8d3b631646830e478dbee1ca109474840fe5ed7ca6c5b418f2e20b1a2",
        "the baseline was collected from exactly this compiler build"
    );
    assert_eq!(
        cases.cases.len(),
        baseline.results.len(),
        "every case has one reference result"
    );

    let mut agree = 0usize;
    let mut false_positives: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for (case, result) in cases.cases.iter().zip(&baseline.results) {
        assert_eq!(case.id, result.id, "the case and result order agree");
        let expected: Vec<(u32, u32, u32, &str)> = result
            .semantic_diagnostics
            .iter()
            .map(|diagnostic| {
                (
                    diagnostic.code,
                    diagnostic.start,
                    diagnostic.end,
                    diagnostic.message.as_str(),
                )
            })
            .collect();
        let got: Vec<(u32, u32, u32, String)> = check_types(&case.source)
            .into_iter()
            .map(|diagnostic| {
                (
                    diagnostic.code.number(),
                    utf16_offset(&case.source, diagnostic.range.start().into()),
                    utf16_offset(&case.source, diagnostic.range.end().into()),
                    diagnostic.message,
                )
            })
            .collect();
        for want in &expected {
            if got.iter().any(|have| {
                have.0 == want.0 && have.1 == want.1 && have.2 == want.2 && have.3 == want.3
            }) {
                agree += 1;
            } else {
                missing.push(format!("{}:{}", case.id, want.0));
            }
        }
        for have in &got {
            if !expected.iter().any(|want| {
                want.0 == have.0 && want.1 == have.1 && want.2 == have.2 && want.3 == have.3
            }) {
                false_positives.push(format!("{}:{} @{}..{}", case.id, have.0, have.1, have.2));
            }
        }
    }
    missing.sort();
    assert_eq!(
        false_positives,
        Vec::<String>::new(),
        "a report the reference does not make is a false positive"
    );
    assert_eq!(agree, MEASURED_AGREE, "agree count");
    assert_eq!(
        missing.len(),
        MEASURED_FALSE_NEGATIVES,
        "false negatives: {missing:?}"
    );
    assert_eq!(missing, MEASURED_MISSING, "the documented missing set");
    assert_eq!(MEASURED_FALSE_POSITIVES, false_positives.len());
}

/// **Contract ( reviews 1212 §1 and 1214 §1–2).** The heritage edge
/// is followed only when it names a **plain, same-file** base:
///
/// * a **qualified** base (`extends ns.Base`) is not the same-named local
///   `ns` class, so the relation fails closed instead of reporting against the
///   wrong constructor;
/// * a type parameter's own `extends Other` is not the heritage clause;
/// * a class that writes its own constructor keeps it (the base's is not
///   inherited over it);
/// * a heritage cycle, or a chain past the depth bound, fails closed.
#[test]
fn the_heritage_edge_is_followed_only_when_it_is_a_plain_local_base() {
    // A class and a namespace share the name `ns`; `D` extends `ns.Base`.
    // Following the local `ns` class would report against its `string`
    // constructor, which the reference does not do.
    silent(
        "class ns { constructor(x: string) {} }\nnamespace ns { export class Base { constructor(x: number) {} } }\nclass D extends ns.Base {}\nnew D(1);\n",
    );
    // The reference's 2345 for the mismatching argument is a documented miss:
    // the whole shape fails closed rather than being resolved against the
    // wrong declaration.
    silent(
        "class ns { constructor(x: string) {} }\nnamespace ns { export class Base { constructor(x: number) {} } }\nclass D extends ns.Base {}\nnew D('x');\n",
    );

    // The type parameter's `extends Other` is inside `<…>`; the heritage is
    // `Base`, so one `number` argument is legal.
    silent(
        "class Other { constructor(x: string) {} }\nclass Base { constructor(x: number) {} }\nclass Box<T extends Other> extends Base {}\nnew Box(1);\n",
    );

    // An own constructor is never replaced by the base's.
    let (code, anchor, message) = only(
        "class Base { constructor(x: number) {} }\nclass Derived extends Base { constructor(x: string) { super(1); } }\nnew Derived(1);\n",
    );
    assert_eq!((code, anchor.as_str()), (2345, "1"));
    assert_eq!(
        message,
        "Argument of type 'number' is not assignable to parameter of type 'string'."
    );

    // A heritage cycle (the reference reports its 2506 family, which this batch
    // does not implement) and a chain past the bound both fail closed.
    silent("class A extends A {}\nnew A(1);\n");
    silent("class A extends B {}\nclass B extends A {}\nnew A(1);\n");
    let mut deep = String::new();
    for index in 0..9 {
        deep.push_str(&format!("class A{index} extends A{} {{}}\n", index + 1));
    }
    deep.push_str("class A9 { constructor(x: number) {} }\nnew A0(1);\n");
    silent(&deep);
}

/// A **reserved word** cannot be a parameter binding, so a recovered
/// `constructor(in: number)` declares an unnamed parameter exactly as current
/// main does. TS 2769 renders the declared names in its candidate lines, and
/// the renderer withholds the message when a candidate cannot be named — so
/// this group stays silent instead of inventing `(in: number): A`.
#[test]
fn a_reserved_word_parameter_keeps_the_2769_group_unnamed_and_withheld() {
    let source = "class A { constructor(in: number); constructor(in: string); constructor(in: any) {} }\nnew A(true);\n";
    let diagnostics = check_types(source);
    assert_eq!(diagnostics.len(), 0, "{diagnostics:?}");
}
