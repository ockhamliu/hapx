//! Pure unit tests for the P4.4a assignability core (gap plan §6 P4.4,
//! §7 item 9, §9.14).
//!
//! Four groups, following the repository's test convention:
//!
//! - **success**: relations that must be `Assignable`;
//! - **boundary**: canonicalization, `void`/nullish, arity, and the cases
//!   that must stay `Unknown` instead of guessing;
//! - **failure**: negative pairs mirrored from the reference checker oracle
//!   (`tests/reference/types/type_baseline.json`, TS 2322/2345/2741), each pair
//!   labelled with the oracle case id it was derived from;
//! - **recovery**: depth/width budgets, three-valued propagation, and
//!   byte-identical repeated queries.
//!
//! The tests never touch the filesystem, the environment, or the LSP layer:
//! every input is built through [`TyInterner`] and every assertion pins a
//! concrete [`Verdict`] or [`ObjectCheck`] payload.

use arkts_lsp::analysis::ty::assignability as assignability_module;
use arkts_lsp::analysis::ty::{
    FnParam, ObjectCheck, ObjectProp, TupleField, TyId, TyInterner, Verdict, check_object_literal,
    is_assignable, is_assignable_to_optional_property,
};

fn param(ty: TyId, optional: bool) -> FnParam {
    FnParam {
        ty,
        optional,
        rest: false,
    }
}

fn field(ty: TyId, optional: bool) -> TupleField {
    TupleField { ty, optional }
}

fn prop(name: &str, ty: TyId, optional: bool) -> ObjectProp {
    ObjectProp {
        name: name.into(),
        ty,
        optional,
    }
}

/// `source` → `target`, the order used by every rule in the module docs.
fn assign(types: &TyInterner, source: TyId, target: TyId) -> Verdict {
    is_assignable(types, source, target)
}

// --- success -------------------------------------------------------------

#[test]
fn primitives_assign_only_to_themselves() {
    let t = TyInterner::new();
    for ty in [
        t.boolean(),
        t.number(),
        t.string(),
        t.bigint(),
        t.symbol(),
        t.object(),
    ] {
        assert_eq!(assign(&t, ty, ty), Verdict::Assignable);
    }

    let primitives = [t.boolean(), t.number(), t.string(), t.bigint(), t.symbol()];
    for (index, source) in primitives.iter().enumerate() {
        for target in primitives.iter().skip(index + 1) {
            assert_eq!(
                assign(&t, *source, *target),
                Verdict::NotAssignable,
                "cross-primitive pairs never relate"
            );
            assert_eq!(assign(&t, *target, *source), Verdict::NotAssignable);
        }
    }
}

#[test]
fn literals_widen_to_their_base_primitive() {
    let t = TyInterner::new();
    assert_eq!(
        assign(&t, t.number_literal(1.0), t.number()),
        Verdict::Assignable
    );
    assert_eq!(
        assign(&t, t.bool_literal(true), t.boolean()),
        Verdict::Assignable
    );
    assert_eq!(
        assign(&t, t.string_literal("go"), t.string()),
        Verdict::Assignable
    );
    assert_eq!(
        assign(&t, t.bigint_literal("10"), t.bigint()),
        Verdict::Assignable
    );

    // The reverse direction is never related: a primitive is not a literal.
    assert_eq!(
        assign(&t, t.number(), t.number_literal(1.0)),
        Verdict::NotAssignable
    );
    assert_eq!(
        assign(&t, t.boolean(), t.bool_literal(true)),
        Verdict::NotAssignable
    );
}

#[test]
fn identical_literals_are_assignable() {
    let t = TyInterner::new();
    assert_eq!(
        assign(&t, t.number_literal(1.0), t.number_literal(1.0)),
        Verdict::Assignable
    );
    assert_eq!(
        assign(&t, t.number_literal(-0.0), t.number_literal(0.0)),
        Verdict::Assignable
    );
    assert_eq!(
        assign(&t, t.string_literal("go"), t.string_literal("go")),
        Verdict::Assignable
    );
    assert_eq!(
        assign(&t, t.bool_literal(false), t.bool_literal(false)),
        Verdict::Assignable
    );
    assert_eq!(
        assign(&t, t.bigint_literal("010"), t.bigint_literal("10")),
        Verdict::Assignable
    );
}

#[test]
fn union_and_intersection_membership_succeeds() {
    let t = TyInterner::new();
    let n = t.number();
    let s = t.string();
    let union = t.union(vec![n, s]);

    assert_eq!(assign(&t, n, union), Verdict::Assignable);
    assert_eq!(assign(&t, s, union), Verdict::Assignable);
    assert_eq!(
        assign(&t, t.string_literal("x"), union),
        Verdict::Assignable
    );

    // Union source: every member must be assignable.
    let literals = t.union(vec![t.number_literal(1.0), t.number_literal(2.0)]);
    assert_eq!(assign(&t, literals, n), Verdict::Assignable);
    assert_eq!(assign(&t, literals, union), Verdict::Assignable);

    // Intersection source: one assignable member is enough.
    let intersection = t.intersection(vec![
        t.object_literal(vec![prop("a", n, false)]),
        t.object_literal(vec![prop("b", s, false)]),
    ]);
    assert_eq!(assign(&t, intersection, t.object()), Verdict::Assignable);

    // Intersection target: every member must be assignable.
    let target = t.intersection(vec![
        t.object_literal(vec![prop("a", n, false)]),
        t.object_literal(vec![prop("b", s, false)]),
    ]);
    let source = t.object_literal(vec![prop("a", n, false), prop("b", s, false)]);
    assert_eq!(assign(&t, source, target), Verdict::Assignable);
}

#[test]
fn tuple_optional_tail_and_element_recursion() {
    let t = TyInterner::new();
    let n = t.number();
    let s = t.string();
    let optional_tail = t.tuple(vec![field(n, false), field(s, true)]);
    let head_only = t.tuple(vec![field(n, false)]);

    // A missing optional tail is allowed.
    assert_eq!(assign(&t, head_only, optional_tail), Verdict::Assignable);
    // Optional source elements are skipped against an array element.
    assert_eq!(
        assign(&t, t.tuple(vec![field(s, true)]), t.array(n)),
        Verdict::Assignable
    );
    // Tuple → array checks every non-optional element.
    assert_eq!(
        assign(&t, optional_tail, t.array(t.union(vec![n, s]))),
        Verdict::Assignable
    );
    // Element widening is recursive.
    assert_eq!(
        assign(
            &t,
            t.tuple(vec![field(t.number_literal(1.0), false)]),
            t.tuple(vec![field(n, false)])
        ),
        Verdict::Assignable
    );
}

#[test]
fn function_signatures_are_bivariant_in_parameters() {
    let t = TyInterner::new();
    let n = t.number();
    let one = t.number_literal(1.0);
    let void = t.void();

    // Return type covariance: a literal-returning function fits a wide return.
    assert_eq!(
        assign(&t, t.function(Vec::new(), one), t.function(Vec::new(), n)),
        Verdict::Assignable
    );
    // Parameter bivariance: a wider parameter (contravariant direction) and a
    // narrower parameter (covariant direction) both relate.
    assert_eq!(
        assign(
            &t,
            t.function(vec![param(n, false)], void),
            t.function(vec![param(one, false)], void)
        ),
        Verdict::Assignable
    );
    assert_eq!(
        assign(
            &t,
            t.function(vec![param(one, false)], void),
            t.function(vec![param(n, false)], void)
        ),
        Verdict::Assignable
    );
    // Fewer source parameters are fine, and equal counts with an optional
    // source parameter still relate.
    assert_eq!(
        assign(
            &t,
            t.function(Vec::new(), void),
            t.function(vec![param(n, false)], void)
        ),
        Verdict::Assignable
    );
    assert_eq!(
        assign(
            &t,
            t.function(vec![param(n, true)], void),
            t.function(vec![param(n, false)], void)
        ),
        Verdict::Assignable
    );
    assert_eq!(
        assign(
            &t,
            t.function(vec![param(n, false), param(t.string(), true)], void),
            t.function(vec![param(n, false), param(t.string(), false)], void)
        ),
        Verdict::Assignable
    );
}

#[test]
fn object_literals_match_structurally() {
    let t = TyInterner::new();
    let n = t.number();
    let s = t.string();

    // Property order is not part of identity.
    let source = t.object_literal(vec![prop("x", n, false), prop("y", s, false)]);
    let target = t.object_literal(vec![prop("y", s, false), prop("x", n, false)]);
    assert_eq!(source, target);
    assert_eq!(assign(&t, source, target), Verdict::Assignable);

    // Property types are covariant.
    let wide = t.object_literal(vec![
        prop("x", t.union(vec![n, s]), false),
        prop("y", s, false),
    ]);
    assert_eq!(assign(&t, source, wide), Verdict::Assignable);
    assert_eq!(assign(&t, wide, source), Verdict::NotAssignable);

    // Nested object literals recurse.
    let nested = t.object_literal(vec![prop("inner", source, false)]);
    let nested_ok = t.object_literal(vec![prop("inner", target, false)]);
    assert_eq!(assign(&t, nested, nested_ok), Verdict::Assignable);

    // A target optional property may be missing entirely.
    let with_optional = t.object_literal(vec![prop("x", n, false), prop("y", s, true)]);
    let only_x = t.object_literal(vec![prop("x", n, false)]);
    assert_eq!(assign(&t, only_x, with_optional), Verdict::Assignable);

    // Excess properties do not change the verdict; they are reported by
    // `check_object_literal` only.
    let extra = t.object_literal(vec![prop("x", n, false), prop("z", n, false)]);
    let x_only = t.object_literal(vec![prop("x", n, false)]);
    assert_eq!(assign(&t, extra, x_only), Verdict::Assignable);
    let check = check_object_literal(&t, extra, x_only);
    assert_eq!(check.verdict, Verdict::Assignable);
    assert!(check.missing.is_empty());
    assert_eq!(check.excess, ["z"]);
}

#[test]
fn unknown_target_accepts_every_source() {
    let t = TyInterner::new();
    let unknown = t.unknown();
    for source in [
        t.error(),
        t.never(),
        t.void(),
        t.null(),
        t.undefined(),
        t.number(),
        t.string_literal("x"),
        t.array(t.number()),
        t.function(Vec::new(), t.void()),
        t.object_literal(vec![prop("x", t.number(), false)]),
        t.reference("P", Vec::new()),
        t.type_parameter("T", None),
        t.type_parameter("U", Some(t.number())),
    ] {
        assert_eq!(
            assign(&t, source, unknown),
            Verdict::Assignable,
            "everything is assignable to unknown"
        );
    }
}

#[test]
fn never_source_is_assignable_to_every_target() {
    let t = TyInterner::new();
    let never = t.never();
    for target in [
        t.unknown(),
        t.void(),
        t.null(),
        t.undefined(),
        t.number(),
        t.boolean(),
        t.object(),
        t.array(t.number()),
        t.tuple(vec![field(t.number(), false)]),
        t.function(vec![param(t.number(), false)], t.void()),
        t.object_literal(vec![prop("x", t.number(), false)]),
        t.reference("P", Vec::new()),
        t.type_parameter("T", None),
    ] {
        assert_eq!(
            assign(&t, never, target),
            Verdict::Assignable,
            "never is assignable to every target"
        );
    }
}

#[test]
fn error_suppresses_assignability_in_both_directions() {
    let t = TyInterner::new();
    let error = t.error();
    assert_eq!(assign(&t, error, t.number()), Verdict::Assignable);
    assert_eq!(assign(&t, t.number(), error), Verdict::Assignable);
    assert_eq!(assign(&t, error, t.never()), Verdict::Assignable);
    assert_eq!(assign(&t, t.never(), error), Verdict::Assignable);

    // A canonical union that contains an error collapses to `error`, so the
    // whole relation is suppressed instead of cascading.
    let poisoned = t.union(vec![t.number(), error]);
    assert_eq!(poisoned, error);
    assert_eq!(assign(&t, poisoned, t.string()), Verdict::Assignable);
    assert_eq!(assign(&t, t.string(), poisoned), Verdict::Assignable);
}

#[test]
fn object_target_accepts_object_shaped_sources() {
    let t = TyInterner::new();
    let n = t.number();
    let object = t.object();
    for source in [
        t.object(),
        t.object_literal(vec![prop("x", n, false)]),
        t.array(n),
        t.tuple(vec![field(n, false)]),
        t.function(vec![param(n, false)], t.void()),
        t.reference("P", Vec::new()),
        t.reference("Array", vec![n]),
    ] {
        assert_eq!(
            assign(&t, source, object),
            Verdict::Assignable,
            "object accepts every non-primitive source"
        );
    }

    // The documented `void` exception, then the primitives and literal forms
    // that `object` rejects.
    assert_eq!(assign(&t, t.void(), object), Verdict::Assignable);
    for source in [
        t.boolean(),
        t.number(),
        t.string(),
        t.string_literal("x"),
        t.bigint(),
        t.bigint_literal("1"),
        t.symbol(),
        t.bool_literal(true),
        t.number_literal(1.0),
    ] {
        assert_eq!(
            assign(&t, source, object),
            Verdict::NotAssignable,
            "object rejects primitives and literals"
        );
    }
}

// --- boundary ------------------------------------------------------------

#[test]
fn canonical_empty_union_and_intersection_are_never() {
    let t = TyInterner::new();
    let empty_union = t.union(Vec::new());
    let empty_intersection = t.intersection(Vec::new());
    assert_eq!(empty_union, t.never());
    assert_eq!(empty_intersection, t.never());
    assert_eq!(t.union(vec![t.never(), t.never()]), t.never());
    assert_eq!(t.intersection(vec![t.unknown(), t.number()]), t.number());

    assert_eq!(assign(&t, empty_union, t.number()), Verdict::Assignable);
    assert_eq!(assign(&t, t.number(), empty_union), Verdict::NotAssignable);
    assert_eq!(
        assign(&t, t.never(), empty_intersection),
        Verdict::Assignable
    );
    assert_eq!(
        assign(&t, t.number(), empty_intersection),
        Verdict::NotAssignable
    );
}

#[test]
fn void_and_nullish_boundaries() {
    let t = TyInterner::new();
    let void = t.void();
    let null = t.null();
    let undefined = t.undefined();

    // Source `void`.
    assert_eq!(assign(&t, void, void), Verdict::Assignable);
    assert_eq!(assign(&t, void, t.object()), Verdict::Assignable);
    assert_eq!(assign(&t, void, t.unknown()), Verdict::Assignable);
    assert_eq!(assign(&t, void, undefined), Verdict::NotAssignable);
    assert_eq!(assign(&t, void, null), Verdict::NotAssignable);
    assert_eq!(assign(&t, void, t.number()), Verdict::NotAssignable);

    // Target `void`.
    assert_eq!(assign(&t, undefined, void), Verdict::Assignable);
    assert_eq!(assign(&t, null, void), Verdict::NotAssignable);
    assert_eq!(assign(&t, t.number(), void), Verdict::NotAssignable);
    assert_eq!(
        assign(&t, t.string_literal("x"), void),
        Verdict::NotAssignable
    );

    // strictNullChecks: `null` only relates to `null`, `undefined` to
    // `undefined`/`void`.
    assert_eq!(assign(&t, null, null), Verdict::Assignable);
    assert_eq!(assign(&t, null, undefined), Verdict::NotAssignable);
    assert_eq!(assign(&t, undefined, undefined), Verdict::Assignable);
    assert_eq!(assign(&t, undefined, null), Verdict::NotAssignable);
    assert_eq!(assign(&t, null, t.object()), Verdict::NotAssignable);
    assert_eq!(assign(&t, undefined, t.object()), Verdict::NotAssignable);
    assert_eq!(
        assign(&t, null, t.union(vec![t.string(), null])),
        Verdict::Assignable
    );
    assert_eq!(
        assign(&t, undefined, t.union(vec![t.string(), null])),
        Verdict::NotAssignable
    );
}

#[test]
fn optional_properties_are_allowed_to_be_missing_but_not_downgraded() {
    let t = TyInterner::new();
    let n = t.number();

    let optional_source = t.object_literal(vec![prop("x", n, true)]);
    let required_target = t.object_literal(vec![prop("x", n, false)]);
    assert_eq!(
        assign(&t, optional_source, required_target),
        Verdict::NotAssignable
    );
    let check = check_object_literal(&t, optional_source, required_target);
    assert_eq!(check.verdict, Verdict::NotAssignable);
    // The property exists in the source, so it is not "missing".
    assert!(check.missing.is_empty());
    assert!(check.excess.is_empty());

    // Optional → optional is the same type, and optional source satisfies an
    // optional target property.
    assert_eq!(
        assign(&t, optional_source, optional_source),
        Verdict::Assignable
    );
    let optional_target = t.object_literal(vec![prop("x", n, true), prop("y", n, true)]);
    assert_eq!(
        assign(&t, optional_source, optional_target),
        Verdict::Assignable
    );
}

#[test]
fn function_arity_boundaries() {
    let t = TyInterner::new();
    let n = t.number();
    let s = t.string();
    let void = t.void();
    let zero = t.function(Vec::new(), void);
    let one = t.function(vec![param(n, false)], void);
    let one_optional = t.function(vec![param(n, true)], void);
    let two = t.function(vec![param(n, false), param(s, false)], void);
    let two_trailing_optional = t.function(vec![param(n, false), param(s, true)], void);

    assert_eq!(assign(&t, zero, one), Verdict::Assignable);
    assert_eq!(assign(&t, one, two), Verdict::Assignable);
    assert_eq!(assign(&t, one_optional, one), Verdict::Assignable);
    assert_eq!(assign(&t, two, two), Verdict::Assignable);
    // `(a: number, b: string) => void` requires two arguments, but a caller
    // going through `(a: number, b?: string) => void` may omit `b`: the
    // reference rejects it (its minimum-argument-count rule; under
    // `strictFunctionTypes` the contravariant parameter relation rejects it as
    // well), and the relation now agrees.
    assert_eq!(
        assign(&t, two, two_trailing_optional),
        Verdict::NotAssignable
    );

    // A source that *requires* more arguments than the target requires does
    // not fit, in every shape. An omittable trailing parameter does not make
    // a source require it: the reference accepts
    // `const f = (a: number, b?: string) => {}; const g: (a: number) => void
    // = f;` (type_oracle probe, DevEco 26.0.0.821 / TS 4.9.5 strict), while
    // the same source against a required second parameter is its 2322.
    assert_eq!(assign(&t, two, one), Verdict::NotAssignable);
    assert_eq!(assign(&t, two_trailing_optional, one), Verdict::Assignable);
    assert_eq!(
        assign(&t, two, one_optional),
        Verdict::NotAssignable,
        "source required count exceeds the target's required count"
    );
    assert_eq!(assign(&t, one, zero), Verdict::NotAssignable);
    assert_eq!(assign(&t, one_optional, zero), Verdict::Assignable);
}

#[test]
fn trailing_rest_parameters_absorb_the_targets_arity() {
    let t = TyInterner::new();
    let n = t.number();
    let s = t.string();
    let void = t.void();
    let array = t.array(n);
    let rest = |ty| FnParam {
        ty,
        optional: false,
        rest: true,
    };
    let one = t.function(vec![param(n, false)], void);
    // `(a: number, ...xs: number[]) => void` accepts a one-parameter target:
    // the rest parameter absorbs arguments the target never passes, and being
    // a rest parameter it is not *required* either (probe: the reference
    // accepts `const bad: (a: number) => void = (a: number, ...xs: number[])
    // => {};`).
    let head_and_rest = t.function(vec![param(n, false), rest(array)], void);
    assert_eq!(assign(&t, head_and_rest, one), Verdict::Assignable);
    // A rest parameter alone is a zero-parameter-compatible source.
    let rest_only = t.function(vec![rest(array)], void);
    assert_eq!(assign(&t, rest_only, one), Verdict::Assignable);
    // Restness is still part of the type: `(...xs: number[])` and
    // `(xs: number[])` are different signatures.
    let plain_array = t.function(vec![param(array, false)], void);
    assert_ne!(rest_only, plain_array);
    // A required head still binds the target's arity.
    let two_required = t.function(vec![param(n, false), param(s, false)], void);
    let two_then_rest = t.function(vec![param(n, false), param(s, false), rest(array)], void);
    assert_eq!(assign(&t, two_then_rest, two_required), Verdict::Assignable);
    assert_eq!(assign(&t, two_then_rest, one), Verdict::NotAssignable);
}

#[test]
fn function_parameter_optionality_is_compared_against_the_target() {
    let t = TyInterner::new();
    let n = t.number();
    let s = t.string();
    let void = t.void();

    // The divergence of: a required source parameter in a slot the
    // target marks optional (or omits, or absorbs with a rest parameter) is
    // not assignable, because a caller going through the target may omit it.
    let required_one = t.function(vec![param(n, false)], void);
    let optional_one = t.function(vec![param(n, true)], void);
    let rest_only = t.function(
        vec![FnParam {
            ty: t.array(n),
            optional: false,
            rest: true,
        }],
        void,
    );
    assert_eq!(
        assign(&t, required_one, optional_one),
        Verdict::NotAssignable
    );
    assert_eq!(assign(&t, required_one, rest_only), Verdict::NotAssignable);
    assert_eq!(
        assign(&t, required_one, t.function(Vec::new(), void)),
        Verdict::NotAssignable
    );

    // The reverse direction keeps the reference's acceptance: an optional (or
    // defaulted, which the model records as optional) source parameter
    // satisfies a required target slot because `number` fits
    // `number | undefined`.
    assert_eq!(assign(&t, optional_one, required_one), Verdict::Assignable);
    assert_eq!(assign(&t, rest_only, optional_one), Verdict::Assignable);
    assert_eq!(assign(&t, rest_only, required_one), Verdict::Assignable);

    // Multi-parameter shapes decide per required count, not per declared
    // count: a source whose *tail* is required does not fit a target with an
    // optional tail, while an optional source tail fits a required one.
    let required_tail = t.function(vec![param(n, false), param(s, false)], void);
    let optional_tail = t.function(vec![param(n, false), param(s, true)], void);
    assert_eq!(
        assign(&t, required_tail, optional_tail),
        Verdict::NotAssignable
    );
    assert_eq!(
        assign(&t, optional_tail, required_tail),
        Verdict::Assignable
    );
    // Type parameters do not change the rule: the count is structural.
    let generic_required = t.function(vec![param(t.type_parameter("T", None), false)], void);
    let generic_optional = t.function(vec![param(t.type_parameter("T", None), true)], void);
    assert_eq!(
        assign(&t, generic_required, generic_optional),
        Verdict::NotAssignable
    );
    assert_eq!(
        assign(&t, generic_optional, generic_required),
        Verdict::Assignable
    );
}

#[test]
fn optional_target_properties_admit_undefined() {
    let t = TyInterner::new();
    let n = t.number();
    let s = t.string();
    let undefined = t.undefined();

    // `a?: number` is `number | undefined` under strictNullChecks (issue
    // an explicit undefined and a source type that already admits it
    // are assignable, a missing property is still fine, and the same value
    // against a required property keeps failing. The relation is
    // strictNullChecks-only by module contract and the pipeline has no
    // non-strict mode; with strictNullChecks off `undefined` fits every type,
    // so this arm's acceptance is a subset of that mode's.
    let optional_number = t.object_literal(vec![prop("a", n, true)]);
    assert_eq!(
        assign(
            &t,
            t.object_literal(vec![prop("a", undefined, false)]),
            optional_number
        ),
        Verdict::Assignable
    );
    assert_eq!(
        assign(
            &t,
            t.object_literal(vec![prop("a", t.union(vec![n, undefined]), false)]),
            optional_number
        ),
        Verdict::Assignable
    );
    assert_eq!(
        assign(&t, t.object_literal(Vec::new()), optional_number),
        Verdict::Assignable
    );
    assert_eq!(
        assign(
            &t,
            t.object_literal(vec![prop("a", undefined, false)]),
            t.object_literal(vec![prop("a", n, false)])
        ),
        Verdict::NotAssignable
    );
    // Only `undefined` is added: `null` and a wrong primitive still fail.
    assert_eq!(
        assign(
            &t,
            t.object_literal(vec![prop("a", t.null(), false)]),
            optional_number
        ),
        Verdict::NotAssignable
    );
    assert_eq!(
        assign(
            &t,
            t.object_literal(vec![prop("a", s, false)]),
            optional_number
        ),
        Verdict::NotAssignable
    );

    // The rule recurses: a required nested property may be the optional one.
    let nested_source = t.object_literal(vec![prop(
        "a",
        t.object_literal(vec![prop("b", undefined, false)]),
        false,
    )]);
    let nested_target = t.object_literal(vec![prop(
        "a",
        t.object_literal(vec![prop("b", n, true)]),
        true,
    )]);
    assert_eq!(
        assign(&t, nested_source, nested_target),
        Verdict::Assignable
    );

    // Union and intersection targets read the optional member the same way.
    let union_target = t.union(vec![t.object_literal(vec![prop("a", n, true)]), t.string()]);
    assert_eq!(
        assign(
            &t,
            t.object_literal(vec![prop("a", undefined, false)]),
            union_target
        ),
        Verdict::Assignable
    );
    let intersection_target = t.intersection(vec![
        t.object_literal(vec![prop("a", n, true)]),
        t.object_literal(vec![prop("b", n, false)]),
    ]);
    assert_eq!(
        assign(
            &t,
            t.object_literal(vec![prop("a", undefined, false), prop("b", n, false),]),
            intersection_target
        ),
        Verdict::Assignable
    );

    // A target type parameter does not have to be resolved to decide the
    // `undefined` half: `T | undefined` admits `undefined` for every `T`, so
    // the optional slot is assignable even when the declared type itself is
    // undecidable. A concrete wrong type is still rejected.
    let generic = t.type_parameter("T", None);
    assert_eq!(
        assign(
            &t,
            t.object_literal(vec![prop("a", undefined, false)]),
            t.object_literal(vec![prop("a", generic, true)])
        ),
        Verdict::Assignable
    );
    assert_eq!(
        assign(
            &t,
            t.object_literal(vec![prop("a", s, false)]),
            t.object_literal(vec![prop("a", generic, true)])
        ),
        Verdict::Unknown
    );
    let constrained = t.type_parameter("T", Some(n));
    assert_eq!(
        assign(
            &t,
            t.object_literal(vec![prop("a", undefined, false)]),
            t.object_literal(vec![prop("a", constrained, true)])
        ),
        Verdict::Assignable
    );

    // A source property that is itself optional keeps the required-target
    // rejection, and an error sentinel is still assignable in both directions.
    assert_eq!(
        assign(
            &t,
            t.object_literal(vec![prop("a", n, true)]),
            t.object_literal(vec![prop("a", n, false)])
        ),
        Verdict::NotAssignable
    );
    assert_eq!(
        assign(
            &t,
            t.object_literal(vec![prop("a", t.error(), false)]),
            t.object_literal(vec![prop("a", n, true)])
        ),
        Verdict::Assignable
    );
}

#[test]
fn an_optional_property_relation_is_available_on_its_own() {
    let t = TyInterner::new();
    let n = t.number();
    let undefined = t.undefined();

    // The relation the object-literal rule and the diagnostics property check
    // share: an optional target property reads as `T | undefined`.
    assert_eq!(
        is_assignable_to_optional_property(&t, undefined, n),
        Verdict::Assignable
    );
    assert_eq!(
        is_assignable_to_optional_property(&t, t.string(), n),
        Verdict::NotAssignable
    );
    assert_eq!(
        is_assignable_to_optional_property(&t, t.union(vec![n, undefined]), n),
        Verdict::Assignable
    );
    assert_eq!(
        is_assignable_to_optional_property(&t, n, n),
        Verdict::Assignable
    );
}

#[test]
fn reference_generic_arity_mismatch_is_unknown() {
    let t = TyInterner::new();
    let n = t.number();
    let s = t.string();

    let one_arg = t.reference("Array", vec![n]);
    let two_args = t.reference("Array", vec![n, s]);
    assert_eq!(assign(&t, one_arg, two_args), Verdict::Unknown);
    assert_eq!(assign(&t, two_args, one_arg), Verdict::Unknown);

    // Same path and arity: arguments are covariant.
    let wide = t.reference("Array", vec![t.union(vec![n, s])]);
    assert_eq!(assign(&t, one_arg, wide), Verdict::Assignable);
    assert_eq!(assign(&t, wide, one_arg), Verdict::NotAssignable);
    assert_eq!(
        assign(&t, one_arg, t.reference("Array", vec![s])),
        Verdict::NotAssignable
    );

    // Different paths stay unknown: inheritance belongs to P4.5/P4.7.
    assert_eq!(
        assign(&t, one_arg, t.reference("Map", vec![n])),
        Verdict::Unknown
    );
}

#[test]
fn object_literal_and_named_reference_stay_unknown() {
    let t = TyInterner::new();
    let literal = t.object_literal(vec![prop("x", t.number(), false)]);
    let named = t.reference("P", Vec::new());

    assert_eq!(assign(&t, literal, named), Verdict::Unknown);
    assert_eq!(assign(&t, named, literal), Verdict::Unknown);

    let forward = check_object_literal(&t, literal, named);
    assert_eq!(
        forward,
        ObjectCheck {
            verdict: Verdict::Unknown,
            missing: Vec::new(),
            excess: Vec::new(),
        }
    );
    let backward = check_object_literal(&t, named, literal);
    assert_eq!(backward.verdict, Verdict::Unknown);
    assert!(backward.missing.is_empty());
    assert!(backward.excess.is_empty());
}

#[test]
fn unlisted_shape_combinations_are_unknown() {
    let t = TyInterner::new();
    let n = t.number();
    let void = t.void();
    let fn_ty = t.function(vec![param(n, false)], void);
    let array = t.array(n);
    let literal = t.object_literal(vec![prop("x", n, false)]);
    let named = t.reference("P", Vec::new());

    for (source, target) in [
        (array, fn_ty),
        (fn_ty, array),
        (array, named),
        (fn_ty, named),
        (named, array),
        (named, fn_ty),
        (named, n),
        (literal, array),
        (array, literal),
        (fn_ty, literal),
    ] {
        assert_eq!(
            assign(&t, source, target),
            Verdict::Unknown,
            "unlisted shape pairs stay unknown"
        );
    }

    // Type parameters: unknown unless the source has a usable constraint.
    let unconstrained = t.type_parameter("T", None);
    let constrained = t.type_parameter("U", Some(n));
    assert_eq!(assign(&t, unconstrained, n), Verdict::Unknown);
    assert_eq!(assign(&t, n, unconstrained), Verdict::Unknown);
    assert_eq!(assign(&t, constrained, n), Verdict::Assignable);
    assert_eq!(assign(&t, constrained, t.string()), Verdict::NotAssignable);
    assert_eq!(
        assign(&t, constrained, t.type_parameter("U", None)),
        Verdict::Unknown
    );
    assert_eq!(assign(&t, constrained, constrained), Verdict::Assignable);
}

// --- failure: mirrors of the reference-checker oracle --------------------

#[test]
fn oracle_primitive_mismatches_are_not_assignable() {
    let t = TyInterner::new();
    let n = t.number();
    let s = t.string();

    // `const bad: boolean = 1;` (prim-boolean-number-mismatch)
    assert_eq!(assign(&t, n, t.boolean()), Verdict::NotAssignable);
    // `const bad: number = 'x';` (prim-number-string-mismatch)
    assert_eq!(assign(&t, s, n), Verdict::NotAssignable);
    // `const bad: string = 3;` (prim-string-number-mismatch)
    assert_eq!(assign(&t, n, s), Verdict::NotAssignable);
    // `const bad: bigint = 1;` (prim-bigint-number-mismatch)
    assert_eq!(assign(&t, n, t.bigint()), Verdict::NotAssignable);
    // `const bad: number = 1n;` (prim-number-bigint-mismatch)
    assert_eq!(assign(&t, t.bigint(), n), Verdict::NotAssignable);
    // `const bad: string = null;` (prim-null-to-nonnullable)
    assert_eq!(assign(&t, t.null(), s), Verdict::NotAssignable);
    // `const bad: string = undefined;` (prim-undefined-to-defined)
    assert_eq!(assign(&t, t.undefined(), s), Verdict::NotAssignable);
    // `const bad: number = v();` where `v(): void` (prim-void-value-mismatch)
    assert_eq!(assign(&t, t.void(), n), Verdict::NotAssignable);
    // `const bad: symbol = 'sym';` (prim-symbol-string-mismatch)
    assert_eq!(assign(&t, s, t.symbol()), Verdict::NotAssignable);
    // `const bad: object = 'x';` (prim-object-primitive-mismatch)
    assert_eq!(assign(&t, s, t.object()), Verdict::NotAssignable);
    // `const bad: object = 1;` (prim-object-number-mismatch)
    assert_eq!(assign(&t, n, t.object()), Verdict::NotAssignable);
    // `const bad: number = {};` (prim-number-object-mismatch)
    assert_eq!(
        assign(&t, t.object_literal(Vec::new()), n),
        Verdict::NotAssignable
    );
    // A concrete object shape never fits a primitive, and vice versa.
    assert_eq!(assign(&t, t.object(), n), Verdict::NotAssignable);
    assert_eq!(assign(&t, t.array(n), s), Verdict::NotAssignable);
    assert_eq!(
        assign(&t, t.function(Vec::new(), t.void()), n),
        Verdict::NotAssignable
    );
    // A named reference could be an alias for a primitive, so it stays
    // undecided instead of guessing.
    assert_eq!(
        assign(&t, t.reference("Alias", Vec::new()), n),
        Verdict::Unknown
    );
    assert_eq!(
        assign(&t, n, t.reference("Alias", Vec::new())),
        Verdict::Unknown
    );
    // `const bad: number = null;` (prim-null-to-number)
    assert_eq!(assign(&t, t.null(), n), Verdict::NotAssignable);
    // `function bad(): boolean { return 0; }` (prim-boolean-return-mismatch)
    assert_eq!(
        assign(
            &t,
            t.function(Vec::new(), n),
            t.function(Vec::new(), t.boolean())
        ),
        Verdict::NotAssignable
    );
}

#[test]
fn oracle_literal_mismatches_are_not_assignable() {
    let t = TyInterner::new();

    // `const bad: 1 = 2;` (lit-number-wrong-value)
    assert_eq!(
        assign(&t, t.number_literal(2.0), t.number_literal(1.0)),
        Verdict::NotAssignable
    );
    // `const bad: 0.1 = 0.2;` (lit-number-float-wrong)
    assert_eq!(
        assign(&t, t.number_literal(0.2), t.number_literal(0.1)),
        Verdict::NotAssignable
    );
    // `const bad: 'go' = 'stop';` (lit-string-wrong-value)
    assert_eq!(
        assign(&t, t.string_literal("stop"), t.string_literal("go")),
        Verdict::NotAssignable
    );
    // `const bad: 'Go' = 'go';` (lit-string-case-sensitive)
    assert_eq!(
        assign(&t, t.string_literal("go"), t.string_literal("Go")),
        Verdict::NotAssignable
    );
    // `const bad: true = false;` (lit-boolean-wrong-value)
    assert_eq!(
        assign(&t, t.bool_literal(false), t.bool_literal(true)),
        Verdict::NotAssignable
    );
    // `const bad: 10n = 20n;` (lit-bigint-wrong-value)
    assert_eq!(
        assign(&t, t.bigint_literal("20"), t.bigint_literal("10")),
        Verdict::NotAssignable
    );
    // `const bad: true = 1;` (lit-boolean-number-mismatch)
    assert_eq!(
        assign(&t, t.number_literal(1.0), t.bool_literal(true)),
        Verdict::NotAssignable
    );
    // `const bad: false = 0;` (lit-false-vs-zero)
    assert_eq!(
        assign(&t, t.number_literal(0.0), t.bool_literal(false)),
        Verdict::NotAssignable
    );
    // `const bad: 1 = '1';` (lit-number-vs-string)
    assert_eq!(
        assign(&t, t.string_literal("1"), t.number_literal(1.0)),
        Verdict::NotAssignable
    );
    // `const bad: 10n = '10';` (lit-bigint-string)
    assert_eq!(
        assign(&t, t.string_literal("10"), t.bigint_literal("10")),
        Verdict::NotAssignable
    );
    // `const bad: ['a', 'b'] = ['a', 'c'];` (lit-tuple-literal-mismatch)
    assert_eq!(
        assign(
            &t,
            t.tuple(vec![
                field(t.string_literal("a"), false),
                field(t.string_literal("c"), false)
            ]),
            t.tuple(vec![
                field(t.string_literal("a"), false),
                field(t.string_literal("b"), false)
            ])
        ),
        Verdict::NotAssignable
    );
}

#[test]
fn oracle_union_mismatches_are_not_assignable() {
    let t = TyInterner::new();
    let n = t.number();
    let s = t.string();
    let id_union = t.union(vec![s, n]);

    // `const bad: Id = true;` (uni-assign-mismatch)
    assert_eq!(assign(&t, t.boolean(), id_union), Verdict::NotAssignable);
    // `const bad: Id = null;` (uni-null-not-member)
    assert_eq!(assign(&t, t.null(), id_union), Verdict::NotAssignable);
    // `const bad: Id = undefined;` (uni-undefined-not-member)
    assert_eq!(assign(&t, t.undefined(), id_union), Verdict::NotAssignable);
    // `const bad: T = 1;` with `T = 'a' | 'b'` (uni-literal-vs-number)
    assert_eq!(
        assign(
            &t,
            t.number_literal(1.0),
            t.union(vec![t.string_literal("a"), t.string_literal("b")])
        ),
        Verdict::NotAssignable
    );
    // `const bad: T = 1;` with `T = true | false | string`
    // (uni-boolean-literal-not-member)
    assert_eq!(
        assign(
            &t,
            t.number_literal(1.0),
            t.union(vec![t.bool_literal(true), t.bool_literal(false), s])
        ),
        Verdict::NotAssignable
    );
    // `const bad: Shape = {};` (uni-object-empty-not-member)
    assert_eq!(
        assign(
            &t,
            t.object_literal(Vec::new()),
            t.union(vec![
                t.object_literal(vec![prop("a", n, false)]),
                t.object_literal(vec![prop("b", n, false)]),
            ])
        ),
        Verdict::NotAssignable
    );
    // `const bad: Shape = { r: 'x' };` (uni-object-prop-type-mismatch)
    assert_eq!(
        assign(
            &t,
            t.object_literal(vec![prop("r", t.string_literal("x"), false)]),
            t.union(vec![
                t.object_literal(vec![prop("r", n, false)]),
                t.object_literal(vec![prop("w", n, false)]),
            ])
        ),
        Verdict::NotAssignable
    );
    // `const bad: P = { v: 1 };` with `v: string | null`
    // (uni-nullable-field-mismatch)
    assert_eq!(
        assign(
            &t,
            t.object_literal(vec![prop("v", t.number_literal(1.0), false)]),
            t.object_literal(vec![prop("v", t.union(vec![s, t.null()]), false)])
        ),
        Verdict::NotAssignable
    );
    // `const bad: F = () => true;` with `F = (() => string) | (() => number)`
    // (uni-function-return-mismatch)
    assert_eq!(
        assign(
            &t,
            t.function(Vec::new(), t.boolean()),
            t.union(vec![t.function(Vec::new(), s), t.function(Vec::new(), n),])
        ),
        Verdict::NotAssignable
    );
    // `const bad: (string | number)[] = [true];` (uni-array-element-mismatch)
    assert_eq!(
        assign(&t, t.array(t.boolean()), t.array(id_union)),
        Verdict::NotAssignable
    );

    // `const bad: T = [1];` with `T = string | number`
    // (uni-array-whole-mismatch): neither member accepts the array.
    assert_eq!(assign(&t, t.array(n), id_union), Verdict::NotAssignable);
}

#[test]
fn oracle_object_literal_mismatches_are_not_assignable() {
    let t = TyInterner::new();
    let n = t.number();
    let s = t.string();

    // `interface P { x: number; y: number } const bad: P = { x: 1 };`
    // (obj-missing-property) — the relation is decided even though the named
    // target belongs to P4.5/P4.7; here the target is the equivalent literal.
    assert_eq!(
        assign(
            &t,
            t.object_literal(vec![prop("x", t.number_literal(1.0), false)]),
            t.object_literal(vec![prop("x", n, false), prop("y", n, false)])
        ),
        Verdict::NotAssignable
    );
    // `const bad: P = { x: 'x' };` (obj-wrong-prop-type)
    assert_eq!(
        assign(
            &t,
            t.object_literal(vec![prop("x", s, false)]),
            t.object_literal(vec![prop("x", n, false)])
        ),
        Verdict::NotAssignable
    );
    // `const bad: Outer = { inner: { v: 'x' } };` (obj-nested-prop-mismatch)
    assert_eq!(
        assign(
            &t,
            t.object_literal(vec![prop(
                "inner",
                t.object_literal(vec![prop("v", s, false)]),
                false
            )]),
            t.object_literal(vec![prop(
                "inner",
                t.object_literal(vec![prop("v", n, false)]),
                false
            )])
        ),
        Verdict::NotAssignable
    );
}

#[test]
fn oracle_function_mismatches_are_not_assignable() {
    let t = TyInterner::new();
    let n = t.number();
    let s = t.string();
    let void = t.void();

    // `function bad(): number { return 'x'; }` (fn-return-mismatch)
    assert_eq!(
        assign(&t, t.function(Vec::new(), s), t.function(Vec::new(), n)),
        Verdict::NotAssignable
    );
    // `const f: (x: number) => number = (x: string) => 0;`
    // (fn-arrow-param-annot-mismatch): neither parameter direction relates.
    assert_eq!(
        assign(
            &t,
            t.function(vec![param(s, false)], n),
            t.function(vec![param(n, false)], n)
        ),
        Verdict::NotAssignable
    );
    // `f((a: number, b: number) => {});` (fn-more-callback-params)
    assert_eq!(
        assign(
            &t,
            t.function(vec![param(n, false), param(n, false)], void),
            t.function(vec![param(n, false)], void)
        ),
        Verdict::NotAssignable
    );
    // `const bad: number = g();` where `g(): void` (fn-value-from-void)
    assert_eq!(
        assign(&t, t.function(Vec::new(), void), n),
        Verdict::NotAssignable
    );
    // `function f(): number { return undefined; }` (fn-return-undefined)
    assert_eq!(
        assign(
            &t,
            t.function(Vec::new(), t.undefined()),
            t.function(Vec::new(), n)
        ),
        Verdict::NotAssignable
    );
    // `f('x')` where `f(x: number)` (fn-param-mismatch): the argument type is
    // checked against the parameter annotation by the caller (P4.4b), and the
    // pair itself is not assignable.
    assert_eq!(assign(&t, s, n), Verdict::NotAssignable);
}

#[test]
fn object_check_reports_missing_and_excess_sorted_by_name() {
    let t = TyInterner::new();
    let n = t.number();
    let s = t.string();

    let source = t.object_literal(vec![
        prop("z", n, false),
        prop("a", n, false),
        prop("x", n, false),
    ]);
    let target = t.object_literal(vec![prop("y", s, false), prop("x", n, false)]);
    let check = check_object_literal(&t, source, target);
    assert_eq!(
        check,
        ObjectCheck {
            verdict: Verdict::NotAssignable,
            missing: vec!["y".to_string()],
            excess: vec!["a".to_string(), "z".to_string()],
        }
    );

    // Equal literals: assignable and both lists empty.
    assert_eq!(
        check_object_literal(&t, target, target),
        ObjectCheck {
            verdict: Verdict::Assignable,
            missing: Vec::new(),
            excess: Vec::new(),
        }
    );

    // Non-object-operand shapes never report property lists (the verdict is
    // still the full assignability answer).
    for (left, right) in [
        (t.number(), t.number()),
        (t.object_literal(vec![prop("x", n, false)]), t.object()),
        (t.object(), t.object_literal(vec![prop("x", n, false)])),
        (t.reference("P", Vec::new()), t.object_literal(Vec::new())),
        (t.array(n), t.array(n)),
    ] {
        let check = check_object_literal(&t, left, right);
        assert_eq!(check.verdict, is_assignable(&t, left, right));
        assert!(check.missing.is_empty());
        assert!(check.excess.is_empty());
    }
}

// --- recovery ------------------------------------------------------------

#[test]
fn deeply_nested_types_degrade_to_unknown_without_overflow() {
    let t = TyInterner::new();
    let mut deep_number = t.number();
    let mut deep_string = t.string();
    for _ in 0..10_000 {
        deep_number = t.array(deep_number);
        deep_string = t.array(deep_string);
    }
    assert_eq!(assign(&t, deep_number, deep_number), Verdict::Assignable);
    assert_eq!(assign(&t, deep_number, deep_string), Verdict::Unknown);
    assert_eq!(assign(&t, deep_string, deep_number), Verdict::Unknown);

    let mut nested_number = t.object_literal(vec![prop("v", t.number(), false)]);
    let mut nested_string = t.object_literal(vec![prop("v", t.string(), false)]);
    for _ in 0..10_000 {
        nested_number = t.object_literal(vec![prop("v", nested_number, false)]);
        nested_string = t.object_literal(vec![prop("v", nested_string, false)]);
    }
    assert_eq!(
        assign(&t, nested_number, nested_number),
        Verdict::Assignable
    );
    assert_eq!(assign(&t, nested_number, nested_string), Verdict::Unknown);

    // A shallow prefix of the same chains still decides exactly: the depth
    // cap degrades to `Unknown`, it does not corrupt nearby answers.
    let shallow_number = t.array(t.array(t.number()));
    let shallow_string = t.array(t.array(t.string()));
    assert_eq!(
        assign(&t, shallow_number, shallow_number),
        Verdict::Assignable
    );
    assert_eq!(
        assign(&t, shallow_number, shallow_string),
        Verdict::NotAssignable
    );
}

#[test]
fn wide_unions_stay_bounded() {
    let t = TyInterner::new();
    let members: Vec<TyId> = (0..10_000)
        .map(|value| t.number_literal(f64::from(value)))
        .collect();
    let wide = t.union(members);
    assert_eq!(assign(&t, wide, t.number()), Verdict::Assignable);
    assert_eq!(assign(&t, wide, t.boolean()), Verdict::NotAssignable);
    assert_eq!(assign(&t, t.number(), wide), Verdict::NotAssignable);

    // A quadratic pair of wide reference unions exhausts the node budget and
    // degrades to `Unknown` instead of running unbounded.
    let left: Vec<TyId> = (0..10_000)
        .map(|index| t.reference(&format!("Left{index}"), Vec::new()))
        .collect();
    let right: Vec<TyId> = (0..10_000)
        .map(|index| t.reference(&format!("Right{index}"), Vec::new()))
        .collect();
    let wide_left = t.union(left);
    let wide_right = t.union(right);
    assert_eq!(assign(&t, wide_left, wide_right), Verdict::Unknown);

    // Wide object literals stay linear and decide exactly.
    let source = t.object_literal(
        (0..10_000)
            .map(|index| prop(&format!("p{index}"), t.number(), false))
            .collect(),
    );
    let same = t.object_literal(
        (0..10_000)
            .map(|index| prop(&format!("p{index}"), t.number(), false))
            .collect(),
    );
    assert_eq!(assign(&t, source, same), Verdict::Assignable);
    let mut extra = (0..10_000)
        .map(|index| prop(&format!("p{index}"), t.number(), false))
        .collect::<Vec<ObjectProp>>();
    extra.push(prop("required", t.string(), false));
    let wider = t.object_literal(extra);
    assert_eq!(assign(&t, source, wider), Verdict::NotAssignable);
    let check = check_object_literal(&t, source, wider);
    assert_eq!(check.missing, ["required"]);
    assert!(check.excess.is_empty());
}

#[test]
fn repeated_queries_are_byte_identical() {
    let t = TyInterner::new();
    let source = t.object_literal(vec![
        prop("x", t.number(), false),
        prop("y", t.array(t.union(vec![t.string(), t.null()])), true),
    ]);
    let target = t.object_literal(vec![prop("x", t.number(), false)]);

    let first = assign(&t, source, target);
    let second = assign(&t, source, target);
    assert_eq!(first, second);
    assert_eq!(format!("{first:?}"), format!("{second:?}"));

    let first_check = check_object_literal(&t, source, target);
    let second_check = check_object_literal(&t, source, target);
    assert_eq!(first_check, second_check);
    assert_eq!(format!("{first_check:?}"), format!("{second_check:?}"));

    // Interning order must not matter: the same structural pair built in a
    // different order yields the same verdict and payload.
    let other = TyInterner::new();
    let other_target = other.object_literal(vec![prop("x", other.number(), false)]);
    let other_source = other.object_literal(vec![
        prop("x", other.number(), false),
        prop(
            "y",
            other.array(other.union(vec![other.null(), other.string()])),
            true,
        ),
    ]);
    assert_eq!(assign(&other, other_source, other_target), first);
    assert_eq!(
        format!(
            "{:?}",
            check_object_literal(&other, other_source, other_target)
        ),
        format!("{first_check:?}")
    );
}

#[test]
fn unknown_and_error_propagate_without_cascading() {
    let t = TyInterner::new();
    let n = t.number();
    let unknown = t.unknown();

    // `unknown` as a source only relates to `unknown`/`error`.
    assert_eq!(assign(&t, unknown, n), Verdict::NotAssignable);
    assert_eq!(assign(&t, unknown, t.unknown()), Verdict::Assignable);
    assert_eq!(assign(&t, unknown, t.error()), Verdict::Assignable);
    assert_eq!(assign(&t, n, unknown), Verdict::Assignable);

    // Union/intersection canonicalization folds nested unknowns and errors
    // before the relation ever runs.
    assert_eq!(t.union(vec![n, unknown]), unknown);
    assert_eq!(t.intersection(vec![n, unknown]), n);
    assert_eq!(t.union(vec![n, t.error()]), t.error());

    // An unknown member inside a union makes the aggregate unknown rather
    // than failing or succeeding.
    let union_with_unknown = t.union(vec![t.boolean(), t.reference("Unresolved", Vec::new())]);
    assert_eq!(assign(&t, n, union_with_unknown), Verdict::Unknown);

    // An `unknown` property type is a definite mismatch (TS 2322), while an
    // unresolved named-type property leaves the verdict undecided; the
    // reported lists stay truthful in both cases.
    let unknown_property = t.object_literal(vec![prop("x", unknown, false), prop("b", n, false)]);
    let target = t.object_literal(vec![prop("x", n, false)]);
    let check = check_object_literal(&t, unknown_property, target);
    assert_eq!(check.verdict, Verdict::NotAssignable);
    assert!(check.missing.is_empty());
    assert_eq!(check.excess, ["b"]);

    let named_property = t.object_literal(vec![
        prop("x", t.reference("Unresolved", Vec::new()), false),
        prop("b", n, false),
    ]);
    let check = check_object_literal(&t, named_property, target);
    assert_eq!(check.verdict, Verdict::Unknown);
    assert!(check.missing.is_empty());
    assert_eq!(check.excess, ["b"]);
}

#[test]
fn every_pair_of_a_type_matrix_is_total_and_deterministic() {
    let t = TyInterner::new();
    let mut types = vec![
        t.error(),
        t.unknown(),
        t.never(),
        t.void(),
        t.null(),
        t.undefined(),
        t.boolean(),
        t.number(),
        t.string(),
        t.bigint(),
        t.symbol(),
        t.object(),
        t.bool_literal(true),
        t.number_literal(1.0),
        t.string_literal("x"),
        t.bigint_literal("1"),
        t.union(vec![t.number(), t.string()]),
        t.intersection(vec![
            t.object_literal(vec![prop("a", t.number(), false)]),
            t.object_literal(vec![prop("b", t.string(), false)]),
        ]),
        t.array(t.number()),
        t.tuple(vec![field(t.number(), false), field(t.string(), true)]),
        t.function(vec![param(t.number(), false)], t.string()),
        t.object_literal(vec![prop("x", t.number(), false)]),
        t.reference("P", Vec::new()),
        t.reference("Array", vec![t.number()]),
        t.type_parameter("T", Some(t.number())),
        t.type_parameter("U", None),
    ];
    types.push(t.object_literal(vec![prop("x", t.unknown(), false)]));

    let mut first = Vec::new();
    let mut second = Vec::new();
    for pass in 0..2 {
        let mut rendered = Vec::new();
        for source in &types {
            for target in &types {
                let verdict = assign(&t, *source, *target);
                let check = check_object_literal(&t, *source, *target);
                assert_eq!(check.verdict, verdict);
                rendered.push(format!("{source:?}->{target:?}={verdict:?}"));
            }
        }
        if pass == 0 {
            first = rendered;
        } else {
            second = rendered;
        }
    }
    assert_eq!(first, second);
    assert_eq!(first.len(), types.len() * types.len());
    assert_eq!(
        assign(&t, t.number(), t.number()),
        Verdict::Assignable,
        "the matrix ran to completion"
    );
}

#[test]
fn api_is_reachable_through_module_path_and_reexport() {
    let t = TyInterner::new();
    let via_module: assignability_module::Verdict =
        assignability_module::is_assignable(&t, t.number(), t.number());
    let via_reexport: Verdict = is_assignable(&t, t.number(), t.number());
    assert_eq!(via_module, via_reexport);
    assert_eq!(via_module, Verdict::Assignable);

    let check: assignability_module::ObjectCheck =
        assignability_module::check_object_literal(&t, t.number(), t.number());
    assert_eq!(check.verdict, Verdict::Assignable);
    assert!(check.missing.is_empty());
    assert!(check.excess.is_empty());
}

// --- empty object type `{}` as top type ----------------------

/// `{}` accepts every non-nullish source: primitives, literals, aggregates,
/// object shapes and references. Under strictNullChecks the reference
/// (TypeScript 4.9.5) treats `{}` as "any non-null/undefined value".
#[test]
fn empty_object_type_accepts_non_nullish_sources() {
    let t = TyInterner::new();
    let empty = t.object_literal(vec![]);

    // Primitives and their literal forms.
    for source in [
        t.boolean(),
        t.number(),
        t.string(),
        t.bigint(),
        t.symbol(),
        t.bool_literal(true),
        t.number_literal(1.0),
        t.string_literal("x"),
        t.bigint_literal("10"),
    ] {
        assert_eq!(
            assign(&t, source, empty),
            Verdict::Assignable,
            "primitive/literal must fit empty object type"
        );
    }

    // Aggregates and object shapes.
    assert_eq!(
        assign(&t, t.array(t.number()), empty),
        Verdict::Assignable,
        "array fits empty object type"
    );
    assert_eq!(
        assign(
            &t,
            t.tuple(vec![field(t.number(), false), field(t.string(), false)]),
            empty
        ),
        Verdict::Assignable,
        "tuple fits empty object type"
    );
    assert_eq!(
        assign(&t, t.function(Vec::new(), t.void()), empty),
        Verdict::Assignable,
        "function fits empty object type"
    );
    assert_eq!(
        assign(
            &t,
            t.object_literal(vec![prop("x", t.number(), false)]),
            empty
        ),
        Verdict::Assignable,
        "non-empty object literal fits empty object type"
    );
    assert_eq!(
        assign(&t, t.object(), empty),
        Verdict::Assignable,
        "`object` fits empty object type"
    );
    assert_eq!(
        assign(&t, t.reference("P", Vec::new()), empty),
        Verdict::Assignable,
        "named reference fits empty object type"
    );
}

/// `null`, `undefined` and `void` are still rejected by `{}` — strictNullChecks
/// must hold even against the top-like empty object type.
#[test]
fn empty_object_type_rejects_nullish_and_void() {
    let t = TyInterner::new();
    let empty = t.object_literal(vec![]);

    assert_eq!(
        assign(&t, t.null(), empty),
        Verdict::NotAssignable,
        "null must not fit empty object type"
    );
    assert_eq!(
        assign(&t, t.undefined(), empty),
        Verdict::NotAssignable,
        "undefined must not fit empty object type"
    );
    assert_eq!(
        assign(&t, t.void(), empty),
        Verdict::NotAssignable,
        "void must not fit empty object type"
    );
}

/// A union target containing `{}` decides through `any_of`: any source that
/// fits the empty member is assignable to the whole union.
#[test]
fn union_with_empty_object_accepts_any_non_nullish() {
    let t = TyInterner::new();
    let target = t.union(vec![
        t.object_literal(vec![prop("a", t.number(), false)]),
        t.object_literal(vec![]),
    ]);

    for source in [
        t.string(),
        t.number(),
        t.bool_literal(true),
        t.array(t.number()),
    ] {
        assert_eq!(
            assign(&t, source, target),
            Verdict::Assignable,
            "non-nullish source must fit union with empty object member"
        );
    }

    // Nullish sources are still rejected by every member.
    assert_eq!(
        assign(&t, t.null(), target),
        Verdict::NotAssignable,
        "null must not fit union with empty object member"
    );
    assert_eq!(
        assign(&t, t.undefined(), target),
        Verdict::NotAssignable,
        "undefined must not fit union with empty object member"
    );
}

/// A non-empty object literal target still rejects mismatched sources — the
/// fix for `{}` must not bleed into the general object-literal relation.
#[test]
fn non_empty_object_literal_still_rejects_mismatched_source() {
    let t = TyInterner::new();
    let with_prop = t.object_literal(vec![prop("a", t.number(), false)]);

    // `string` is not assignable to `{ a: number }`.
    assert_eq!(
        assign(&t, t.string(), with_prop),
        Verdict::NotAssignable,
        "string must not fit non-empty object literal"
    );
    // An object literal missing the required property is not assignable.
    assert_eq!(
        assign(&t, t.object_literal(vec![]), with_prop),
        Verdict::NotAssignable,
        "empty object literal must not fit non-empty object literal"
    );
}
