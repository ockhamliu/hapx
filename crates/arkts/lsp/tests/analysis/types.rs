//! Pure unit tests for the P4.1 type core (gap plan task N2): interning
//! stability, equivalence-based ID sharing, canonical union/intersection,
//! stable display, error-type recovery, and panic-free construction under
//! degenerate, oversized, and deeply nested inputs.
//!
//! These tests never touch the filesystem, the environment, or the LSP
//! layer; the only concurrency is in-process `std::thread` against a
//! `Mutex`-synchronized interner.

use std::sync::{Arc, Mutex};

use arkts_lsp::analysis::ty::{
    FnParam, FunctionSig, IndexSignature, ObjectProp, TupleField, TyData, TyInterner,
    TypeParameter, TypeReference, instantiate,
};

fn field(ty: arkts_lsp::analysis::ty::TyId, optional: bool) -> TupleField {
    TupleField { ty, optional }
}

fn param(ty: arkts_lsp::analysis::ty::TyId, optional: bool) -> FnParam {
    FnParam {
        ty,
        optional,
        rest: false,
    }
}

fn prop(name: &str, ty: arkts_lsp::analysis::ty::TyId, optional: bool) -> ObjectProp {
    ObjectProp {
        name: name.into(),
        ty,
        optional,
    }
}

// --- interning stability -------------------------------------------------

#[test]
fn scalars_are_stably_interned_and_distinct() {
    let t = TyInterner::new();
    let first = t.boolean();
    assert_eq!(first, t.boolean());
    assert_eq!(first, t.boolean());

    let scalars = [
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
    ];
    for (i, a) in scalars.iter().enumerate() {
        for b in scalars.iter().skip(i + 1) {
            assert_ne!(a, b, "scalar types must have distinct ids");
        }
    }
}

#[test]
fn equivalent_structural_types_share_one_id() {
    let t = TyInterner::new();
    let number = t.number();
    let string = t.string();

    // Object properties are canonicalized by name: insertion order is
    // irrelevant to identity.
    let obj_a = t.object_literal(vec![prop("x", number, false), prop("y", string, false)]);
    let obj_b = t.object_literal(vec![prop("y", string, false), prop("x", number, false)]);
    assert_eq!(obj_a, obj_b);

    // Tuple element order is significant.
    assert_ne!(
        t.tuple(vec![field(number, false), field(string, false)]),
        t.tuple(vec![field(string, false), field(number, false)])
    );
    // Tuple optionality is significant.
    assert_ne!(
        t.tuple(vec![field(number, false)]),
        t.tuple(vec![field(number, true)])
    );

    let fn_a = t.function(vec![param(number, false), param(string, true)], t.void());
    let fn_b = t.function(vec![param(number, false), param(string, true)], t.void());
    assert_eq!(fn_a, fn_b);

    assert_eq!(t.array(number), t.array(number));
    assert_eq!(
        t.reference("Array", vec![number]),
        t.reference("Array", vec![number])
    );
    assert_ne!(
        t.reference("Array", vec![number]),
        t.reference("Array", vec![string])
    );
    assert_eq!(
        t.type_parameter("T", Some(number)),
        t.type_parameter("T", Some(number))
    );

    assert_eq!(t.string_literal("go"), t.string_literal("go"));
    assert_ne!(t.string_literal("go"), t.string_literal("stop"));
    assert_eq!(t.number_literal(1.0), t.number_literal(1.0));
    assert_eq!(t.bool_literal(true), t.bool_literal(true));
    assert_ne!(t.bool_literal(true), t.bool_literal(false));
    assert_eq!(t.bigint_literal("10"), t.bigint_literal("10"));

    // Nested equivalence: array of a canonical union built in either
    // argument order is one type.
    let u1 = t.union(vec![number, string]);
    let u2 = t.union(vec![string, number]);
    assert_eq!(t.array(u1), t.array(u2));
}

// --- canonical union ------------------------------------------------------

#[test]
fn canonical_union_is_commutative_idempotent_and_flattening() {
    let t = TyInterner::new();
    let b = t.boolean();
    let n = t.number();
    let s = t.string();

    let u = t.union(vec![n, s]);
    assert_eq!(u, t.union(vec![s, n]), "commutative");
    assert_eq!(u, t.union(vec![u]), "singleton self");
    assert_eq!(t.union(vec![n, n, s]), u, "idempotent on duplicates");
    assert_eq!(
        t.union(vec![t.union(vec![n, s]), b]),
        t.union(vec![n, s, b]),
        "nested unions flatten"
    );
    assert_eq!(
        t.union(vec![t.union(vec![n, s]), t.union(vec![n])]),
        u,
        "flattening plus dedup"
    );
    assert_eq!(t.union(vec![n, n]), n, "singleton collapse");

    // Canonical member order is the structural preorder, independent of input.
    let members = t.with_data(t.union(vec![s, n, b]), |data| match data {
        TyData::Union(members) => members.clone(),
        other => panic!("expected union, got {other:?}"),
    });
    assert_eq!(members.as_slice(), [b, n, s]);
}

#[test]
fn union_absorbs_never_unknown_and_error() {
    let t = TyInterner::new();
    let n = t.number();
    let s = t.string();

    assert_eq!(t.union(vec![n, t.never(), s]), t.union(vec![n, s]));
    assert_eq!(t.union(vec![n]), n);

    // `unknown` swallows every alternative (nothing else is assignable to
    // it), and `error` is sticky so recovery wins over fabricated unions.
    assert_eq!(t.union(vec![n, t.unknown()]), t.unknown());
    assert_eq!(t.union(vec![n, s, t.error()]), t.error());

    // Degenerate input: the empty union is the identity element, never.
    assert_eq!(t.union(vec![]), t.never());
}

#[test]
fn display_collisions_still_order_and_dedupe_by_structure() {
    let t = TyInterner::new();
    let reference = t.reference("T", vec![]);
    let param = t.type_parameter("T", None);
    assert_ne!(reference, param, "distinct shapes, same display");

    // Both members render as `T[]` with the same variant rank; canonical
    // order must still be independent of argument order.
    let arr_of_ref = t.array(reference);
    let arr_of_param = t.array(param);
    assert_eq!(t.display(arr_of_ref), t.display(arr_of_param));

    let first = t.union(vec![arr_of_ref, arr_of_param]);
    let second = t.union(vec![arr_of_param, arr_of_ref]);
    assert_eq!(first, second, "union is commutative under key collisions");
    let members = t.with_data(first, |data| match data {
        TyData::Union(members) => members.clone(),
        other => panic!("expected union, got {other:?}"),
    });
    assert_eq!(members.len(), 2, "distinct members stay distinct");
    assert_eq!(members.as_slice(), [arr_of_ref, arr_of_param]);
    // Re-interning the same member set converges to the same id.
    assert_eq!(t.union(vec![arr_of_ref, arr_of_param]), first);

    // The same law holds for intersections.
    let i1 = t.intersection(vec![arr_of_ref, arr_of_param]);
    let i2 = t.intersection(vec![arr_of_param, arr_of_ref]);
    assert_eq!(i1, i2);
}

// --- canonical intersection ----------------------------------------------

#[test]
fn canonical_intersection_flattens_and_collapses_identities() {
    let t = TyInterner::new();
    let n = t.number();
    let s = t.string();

    let i = t.intersection(vec![n, s]);
    assert_eq!(i, t.intersection(vec![s, n]), "commutative");
    assert_eq!(
        t.intersection(vec![t.intersection(vec![n, s]), n]),
        i,
        "flatten plus dedup"
    );
    assert_eq!(t.intersection(vec![n, n]), n, "singleton collapse");

    // unknown is the intersection identity; never absorbs; error is sticky.
    assert_eq!(t.intersection(vec![t.unknown(), n]), n);
    assert_eq!(t.intersection(vec![t.unknown(), t.unknown()]), t.unknown());
    assert_eq!(t.intersection(vec![n, t.never()]), t.never());
    assert_eq!(t.intersection(vec![n, s, t.error()]), t.error());

    // TS semantics: an empty intersection list is never.
    assert_eq!(t.intersection(vec![]), t.never());
}

// --- display --------------------------------------------------------------

#[test]
fn display_is_stable_across_all_shape_families() {
    let t = TyInterner::new();
    let b = t.boolean();
    let n = t.number();
    let s = t.string();

    assert_eq!(t.display(t.error()), "error");
    assert_eq!(t.display(t.unknown()), "unknown");
    assert_eq!(t.display(t.never()), "never");
    assert_eq!(t.display(t.void()), "void");
    assert_eq!(t.display(t.null()), "null");
    assert_eq!(t.display(t.undefined()), "undefined");
    assert_eq!(t.display(t.boolean()), "boolean");
    assert_eq!(t.display(t.number()), "number");
    assert_eq!(t.display(t.string()), "string");
    assert_eq!(t.display(t.bigint()), "bigint");
    assert_eq!(t.display(t.symbol()), "symbol");
    assert_eq!(t.display(t.object()), "object");

    assert_eq!(t.display(t.bool_literal(true)), "true");
    assert_eq!(t.display(t.number_literal(1.0)), "1");
    assert_eq!(t.display(t.number_literal(1.5)), "1.5");
    assert_eq!(t.display(t.string_literal("go")), "'go'");
    assert_eq!(t.display(t.string_literal("a'b\\c")), "'a\\'b\\\\c'");
    assert_eq!(t.display(t.bigint_literal("10")), "10n");
    assert_eq!(t.display(t.bigint_literal("007")), "7n");
    assert_eq!(t.display(t.bigint_literal("-0")), "0n");

    assert_eq!(t.display(t.union(vec![n, s])), "number | string");
    assert_eq!(
        t.display(t.union(vec![b, n, s])),
        "boolean | number | string"
    );
    assert_eq!(
        t.display(t.union(vec![t.bool_literal(true), t.bool_literal(false)])),
        "false | true"
    );
    assert_eq!(t.display(t.intersection(vec![n, s])), "number & string");

    assert_eq!(t.display(t.array(n)), "number[]");
    assert_eq!(t.display(t.array(t.array(n))), "number[][]");
    assert_eq!(
        t.display(t.array(t.union(vec![n, s]))),
        "(number | string)[]"
    );
    assert_eq!(
        t.display(t.array(t.function(vec![], t.void()))),
        "(() => void)[]"
    );

    assert_eq!(t.display(t.tuple(vec![])), "[]");
    assert_eq!(
        t.display(t.tuple(vec![field(s, false), field(n, true)])),
        "[string, number?]"
    );

    assert_eq!(t.display(t.function(vec![], t.void())), "() => void");
    assert_eq!(
        t.display(t.function(vec![param(n, false), param(s, true)], n)),
        "(number, string?) => number"
    );
    assert_eq!(
        t.display(t.function(vec![], t.function(vec![param(n, false)], t.void()))),
        "() => (number) => void"
    );

    assert_eq!(t.display(t.object_literal(vec![])), "{}");
    assert_eq!(
        t.display(t.object_literal(vec![prop("b", s, true), prop("a", n, false),])),
        "{ a: number; b?: string }"
    );

    assert_eq!(t.display(t.reference("Point", vec![])), "Point");
    assert_eq!(
        t.display(t.reference("Map", vec![s, t.reference("Array", vec![n])])),
        "Map<string, Array<number>>"
    );

    assert_eq!(t.display(t.type_parameter("T", None)), "T");
    assert_eq!(
        t.display(t.type_parameter("T", Some(n))),
        "T extends number"
    );

    // Union and intersection members wrap by precedence so the string
    // re-parses to the same shape. Member order is the canonical preorder
    // (variant rank first), so wrapping happens after sorting; a function
    // member therefore sorts after the `string` scalar (rank 20 vs 8).
    let fn_ty = t.function(vec![], t.void());
    assert_eq!(t.display(t.union(vec![fn_ty, s])), "string | (() => void)");
    assert_eq!(
        t.display(t.intersection(vec![t.union(vec![n, s]), b])),
        "boolean & (number | string)"
    );
}

/// **Contract.** An index signature renders as the source
/// spells it — `[k: string]: number`, with the parameter name before the key
/// type and the modifier in front — and a literal that writes one beside a
/// property prints the signature first.
///
/// The stack pops in output order, so every piece is pushed in reverse; getting
/// that wrong produced `{ [: k]string: number }`, which hover showed verbatim.
#[test]
fn display_renders_index_signatures_in_source_order() {
    let t = TyInterner::new();
    let s = t.string();
    let n = t.number();

    let plain = t.type_literal_with_index_signatures(
        vec![],
        vec![IndexSignature {
            name: "k".into(),
            key: s,
            value: n,
            readonly: false,
        }],
    );
    assert_eq!(t.display(plain), "{ [k: string]: number }");

    let readonly = t.type_literal_with_index_signatures(
        vec![],
        vec![IndexSignature {
            name: "k".into(),
            key: s,
            value: n,
            readonly: true,
        }],
    );
    assert_eq!(t.display(readonly), "{ readonly [k: string]: number }");

    let with_property = t.type_literal_with_index_signatures(
        vec![prop("a", n, false)],
        vec![IndexSignature {
            name: "key".into(),
            key: s,
            value: n,
            readonly: false,
        }],
    );
    assert_eq!(
        t.display(with_property),
        "{ [key: string]: number; a: number }"
    );
}

#[test]
fn display_is_identical_regardless_of_union_argument_order() {
    let a = TyInterner::new();
    let b = TyInterner::new();
    let (an, as_, ab) = (a.number(), a.string(), a.boolean());
    let (bn, bs, bb) = (b.number(), b.string(), b.boolean());

    let left = a.union(vec![an, as_, ab]);
    let right = b.union(vec![bb, bs, bn]);
    assert_eq!(a.display(left), b.display(right));

    let left_nested = a.union(vec![a.union(vec![as_, an]), ab]);
    let right_nested = b.union(vec![bn, b.union(vec![bb, bs])]);
    assert_eq!(a.display(left_nested), b.display(right_nested));
}

// --- error recovery -------------------------------------------------------

#[test]
fn error_members_never_interrupt_construction() {
    let t = TyInterner::new();
    let error = t.error();
    let n = t.number();

    // Error poisons unions and intersections but construction succeeds and
    // yields the error type itself.
    assert_eq!(t.union(vec![n, error]), error);
    assert_eq!(t.intersection(vec![n, error]), error);

    // Error in structural positions stays a member; display stays total.
    let obj = t.object_literal(vec![prop("bad", error, false), prop("x", n, false)]);
    assert_eq!(t.display(obj), "{ bad: error; x: number }");

    let f = t.function(vec![param(error, false)], error);
    assert_eq!(t.display(f), "(error) => error");

    let arr = t.array(error);
    assert_eq!(t.display(arr), "error[]");
    assert!(t.with_data(
        arr,
        |data| matches!(data, TyData::Array(inner) if *inner == error)
    ));

    // Deeply error-contaminated chains still render.
    let chain = t.array(t.union(vec![error, error]));
    assert_eq!(t.display(chain), "error[]");
}

#[test]
fn invalid_literal_inputs_recover_to_error() {
    let t = TyInterner::new();
    let error = t.error();

    assert_eq!(t.number_literal(f64::NAN), error);
    assert_eq!(t.number_literal(f64::INFINITY), error);
    assert_eq!(t.number_literal(f64::NEG_INFINITY), error);

    assert_eq!(t.bigint_literal("1.5"), error);
    assert_eq!(t.bigint_literal(""), error);
    assert_eq!(t.bigint_literal("12x"), error);
    assert_eq!(t.bigint_literal("-"), error);

    // Error types still intern stably and display.
    assert_eq!(t.display(error), "error");
}

#[test]
fn number_literal_normalizes_negative_zero() {
    let t = TyInterner::new();
    let positive = t.number_literal(0.0);
    // `-0.0 == 0.0` in Rust, so the constructor must collapse the two
    // bit patterns onto one interned literal instead of keying by bits.
    assert_eq!(t.number_literal(-0.0), positive);
    assert_eq!(t.display(t.number_literal(-0.0)), "0");
    assert_eq!(t.display(positive), "0");
}

// --- boundary: oversized and deeply nested construction -------------------

#[test]
fn oversized_and_deep_constructions_display_without_panicking() {
    let t = TyInterner::new();
    let n = t.number();
    let s = t.string();
    let b = t.boolean();

    // A wide union (flattening grows the member list, not the depth).
    let mut members = Vec::new();
    for i in 0..10_000 {
        members.push(match i % 3 {
            0 => n,
            1 => s,
            _ => b,
        });
    }
    let wide = t.union(members);
    let wide_len = t.with_data(wide, |data| match data {
        TyData::Union(m) => m.len(),
        other => panic!("expected union, got {other:?}"),
    });
    assert_eq!(wide_len, 3, "wide union canonicalizes");
    assert_eq!(t.display(wide), "boolean | number | string");

    // Deep nesting that survives canonicalization: arrays and function
    // returns compose without absorbing.
    let mut deep = n;
    for _ in 0..20_000 {
        deep = t.array(deep);
    }
    let deep_display = t.display(deep);
    assert_eq!(deep_display.len(), 2 * 20_000 + 6, "number[][]…[]");

    let mut fn_deep = t.void();
    for _ in 0..5_000 {
        fn_deep = t.function(vec![param(fn_deep, false)], fn_deep);
    }
    assert!(t.display(fn_deep).contains("=>"));

    let mut obj_props = Vec::new();
    for i in 0..5_000 {
        obj_props.push(prop(&format!("p{i:04}"), n, false));
    }
    let obj = t.object_literal(obj_props);
    assert!(t.display(obj).starts_with("{ p0000: number;"));

    let tuple = t.tuple((0..5_000).map(|_| field(n, false)).collect());
    assert!(t.display(tuple).starts_with("[number, number"));
}

#[test]
fn deterministic_fuzz_construction_never_panics() {
    // xorshift64* keeps this fully deterministic without IO or entropy.
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = move || {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };

    let t = TyInterner::new();
    // The pool stays fixed: feeding freshly built composites back into the
    // pool lets shared subtrees diamond-explode the display size, which is a
    // deliberately out-of-scope stress (the dedicated deep/wide test plus the
    // display budget cover that path). A fixed pool keeps every construction
    // at bounded depth while still mixing all variants.
    let pool: Vec<arkts_lsp::analysis::ty::TyId> = vec![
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
        t.union(vec![t.number(), t.string()]),
        t.array(t.union(vec![t.string(), t.null()])),
        t.function(vec![param(t.number(), true)], t.string()),
        t.tuple(vec![field(t.boolean(), false), field(t.bigint(), true)]),
    ];
    for _ in 0..2_000 {
        let pick = |pool: &Vec<arkts_lsp::analysis::ty::TyId>, r: u64| {
            pool[(r % pool.len() as u64) as usize]
        };
        let kind = next() % 8;
        let ty = match kind {
            0 => {
                let a = pick(&pool, next());
                let b = pick(&pool, next());
                t.union(vec![a, b])
            }
            1 => {
                let a = pick(&pool, next());
                let b = pick(&pool, next());
                t.intersection(vec![a, b])
            }
            2 => t.array(pick(&pool, next())),
            3 => t.tuple(vec![
                field(pick(&pool, next()), false),
                field(pick(&pool, next()), true),
            ]),
            4 => t.function(
                vec![
                    param(pick(&pool, next()), false),
                    param(pick(&pool, next()), true),
                ],
                pick(&pool, next()),
            ),
            5 => t.object_literal(vec![
                prop("a", pick(&pool, next()), false),
                prop("b", pick(&pool, next()), true),
            ]),
            6 => t.reference("Ref", vec![pick(&pool, next()), pick(&pool, next())]),
            _ => {
                let r = next();
                if r % 2 == 0 {
                    t.number_literal((r % 1000) as f64 / 8.0)
                } else {
                    t.string_literal("lit")
                }
            }
        };
        // Every constructed type must render without panicking.
        assert!(!t.display(ty).is_empty());
    }
}

#[test]
fn display_budget_truncates_gigantic_types_deterministically() {
    use arkts_lsp::analysis::ty::display::MAX_DISPLAY_LEN;

    let t = TyInterner::new();
    let mut deep = t.number();
    for _ in 0..100_000 {
        deep = t.array(deep);
    }

    let truncated = t.display(deep);
    // The marker is part of the budget: the result never overshoots it.
    assert!(truncated.len() <= MAX_DISPLAY_LEN, "{}", truncated.len());
    assert!(truncated.ends_with('…'));
    assert!(truncated.starts_with("number[]"));

    // Two renders of the same type are byte-identical.
    let mut buffer = String::new();
    t.write_display(deep, &mut buffer);
    assert_eq!(buffer, truncated);

    // The budget is per call: appending to a non-empty buffer keeps the
    // caller's prefix and appends at most `MAX_DISPLAY_LEN` more bytes.
    let mut prefixed = String::from("prefix:");
    t.write_display(deep, &mut prefixed);
    assert!(prefixed.starts_with("prefix:number[]"));
    assert!(
        prefixed.len() <= "prefix:".len() + MAX_DISPLAY_LEN,
        "{}",
        prefixed.len()
    );
}

#[test]
fn beyond_budget_members_canonicalize_structurally_not_by_insertion_order() {
    use arkts_lsp::analysis::ty::display::MAX_DISPLAY_LEN;

    let t = TyInterner::new();
    // Two array chains whose displays both exceed the budget and truncate
    // to the same prefix: `T[]…[]` built over a `Reference("T")` and over
    // the bare type parameter `T`. Truncation removes the only observable
    // difference from the sort key, so the canonical order must come from
    // the structural tiebreak instead of insertion order.
    let mut from_ref = t.reference("T", vec![]);
    let mut from_param = t.type_parameter("T", None);
    for _ in 0..70_000 {
        from_ref = t.array(from_ref);
        from_param = t.array(from_param);
    }
    // Both displays exceed the budget and are cut at the same prefix, so
    // truncation removes the only observable difference from the sort key.
    assert!(t.display(from_ref).ends_with('…'));
    assert!(t.display(from_ref).len() <= MAX_DISPLAY_LEN);
    assert_eq!(t.display(from_ref), t.display(from_param));

    let first = t.union(vec![from_ref, from_param]);
    let second = t.union(vec![from_param, from_ref]);
    assert_eq!(
        first, second,
        "canonical order must not follow insertion order"
    );
}

// --- canonical object literal properties ----------------------------------

#[test]
fn object_literal_duplicate_properties_keep_the_last_occurrence() {
    let t = TyInterner::new();
    let n = t.number();
    let s = t.string();

    // DevEco's bundled TypeScript resolves a duplicate property in an object
    // literal *expression* to the last occurrence: `{ a: 1, a: 'x' }` has
    // type `{ a: string }` (oracle probe, `checker.getTypeAtLocation`), and
    // the same rule applies to the runtime value. The canonical form keeps
    // the last occurrence, so re-declaring a name collapses the earlier
    // property entirely.
    let duplicate = t.object_literal(vec![
        prop("a", n, false),
        prop("b", n, true),
        prop("a", s, false),
    ]);
    let winner_only = t.object_literal(vec![prop("a", s, false), prop("b", n, true)]);
    assert_eq!(
        duplicate, winner_only,
        "duplicate property collapses to last"
    );
    assert_eq!(
        t.display(duplicate),
        "{ a: string; b?: number }",
        "the earlier `a: number` must not survive"
    );

    let props = t.with_data(duplicate, |data| match data {
        TyData::ObjectLiteral(props, _, _, _) => props.clone(),
        other => panic!("expected object literal, got {other:?}"),
    });
    assert_eq!(props.len(), 2, "exactly one `a` remains");
    assert_eq!(props[0].name.as_ref(), "a");
    assert_eq!(props[0].ty, s, "last occurrence wins");
    assert!(!props[0].optional);
    assert_eq!(props[1].name.as_ref(), "b");
    assert!(props[1].optional);

    // Reverse the duplicate order and the other occurrence wins, so the
    // canonical identity is a deterministic function of the property list.
    let reversed = t.object_literal(vec![prop("a", s, false), prop("a", n, false)]);
    assert_eq!(reversed, t.object_literal(vec![prop("a", n, false)]));
    assert_ne!(reversed, t.object_literal(vec![prop("a", s, false)]));

    // Optionality is taken from the winning occurrence as well.
    let optional_winner = t.object_literal(vec![prop("a", n, true), prop("a", s, false)]);
    assert_eq!(
        optional_winner,
        t.object_literal(vec![prop("a", s, false)]),
        "the whole property, including optionality, is replaced"
    );
    assert_eq!(t.display(optional_winner), "{ a: string }");

    // Repeating the same construction shares one interned id, and distinct
    // property names still canonicalize independently of insertion order.
    let build = |t: &TyInterner| {
        t.object_literal(vec![
            prop("a", t.number(), false),
            prop("a", t.string(), false),
            prop("b", t.number(), false),
        ])
    };
    assert_eq!(build(&t), build(&t), "duplicate construction shares an id");
    assert_eq!(
        t.object_literal(vec![prop("b", n, true), prop("a", s, false)]),
        t.object_literal(vec![prop("a", s, false), prop("b", n, true)]),
        "permuting distinct names stays canonical"
    );

    // Two independent interners canonicalize and render the duplicate list
    // identically: the shape is a function of the property list, not of
    // interning history.
    let other = TyInterner::new();
    let left = t.object_literal(vec![prop("a", n, false), prop("a", s, false)]);
    let right = other.object_literal(vec![
        prop("a", other.number(), false),
        prop("a", other.string(), false),
    ]);
    assert_eq!(t.display(left), "{ a: string }");
    assert_eq!(t.display(left), other.display(right));
}

// --- canonical type-literal properties (first occurrence wins) -------------

#[test]
fn type_literal_duplicate_properties_keep_the_first_occurrence() {
    let t = TyInterner::new();
    let n = t.number();
    let s = t.string();

    // DevEco's bundled TypeScript resolves a duplicate property in a *type
    // literal* / interface body to the first declaration: with
    // `type T = { a: number; a: string }`, `t.a` has type `number` and `t`
    // renders as `{ a: number; }` (oracle probe, `checker.getTypeAtLocation`
    // + `typeToString`; see `TyInterner::type_literal`). The canonical form
    // therefore keeps the *first* occurrence and drops the later ones.
    let duplicate = t.type_literal(vec![
        prop("a", n, false),
        prop("b", n, true),
        prop("a", s, false),
    ]);
    let winner_only = t.type_literal(vec![prop("a", n, false), prop("b", n, true)]);
    assert_eq!(
        duplicate, winner_only,
        "duplicate property collapses to first"
    );
    assert_eq!(
        t.display(duplicate),
        "{ a: number; b?: number }",
        "the later `a: string` must not survive"
    );

    let props = t.with_data(duplicate, |data| match data {
        TyData::ObjectLiteral(props, _, _, _) => props.clone(),
        other => panic!("expected object literal, got {other:?}"),
    });
    assert_eq!(props.len(), 2, "exactly one `a` remains");
    assert_eq!(props[0].name.as_ref(), "a");
    assert_eq!(props[0].ty, n, "first occurrence wins");
    assert!(!props[0].optional);
    assert_eq!(props[1].name.as_ref(), "b");
    assert!(props[1].optional);

    // Reversing the duplicate order changes which occurrence survives, so the
    // canonical identity is a deterministic function of the property list.
    let reversed = t.type_literal(vec![prop("a", s, false), prop("a", n, false)]);
    assert_eq!(reversed, t.type_literal(vec![prop("a", s, false)]));
    assert_ne!(reversed, t.type_literal(vec![prop("a", n, false)]));

    // The whole property, optionality included, comes from the first
    // occurrence.
    let optional_first = t.type_literal(vec![prop("a", n, true), prop("a", s, false)]);
    assert_eq!(optional_first, t.type_literal(vec![prop("a", n, true)]));
    assert_eq!(t.display(optional_first), "{ a?: number }");

    // Three declarations of one name: the first wins and the rest vanish.
    let three = t.type_literal(vec![
        prop("a", n, false),
        prop("a", s, false),
        prop("a", t.boolean(), false),
    ]);
    assert_eq!(three, t.type_literal(vec![prop("a", n, false)]));
}

#[test]
fn type_literal_and_object_literal_share_the_canonical_shape() {
    let t = TyInterner::new();
    let n = t.number();
    let s = t.string();

    // The two contexts differ only in which occurrence of a duplicated name
    // survives, so a property list *without* duplicates interns to one id
    // through either constructor, in any insertion order.
    let literal = t.type_literal(vec![prop("a", n, false), prop("b", s, true)]);
    let expression = t.object_literal(vec![prop("b", s, true), prop("a", n, false)]);
    assert_eq!(literal, expression);
    assert_eq!(t.display(literal), t.display(expression));

    // A duplicate list interns to the same id as the plain list of the
    // occurrences its own context selects, so the two rules stay comparable
    // through one canonical shape.
    let duplicate = t.type_literal(vec![prop("a", n, false), prop("a", s, false)]);
    assert_eq!(duplicate, t.type_literal(vec![prop("a", n, false)]));
    assert_eq!(duplicate, t.object_literal(vec![prop("a", n, false)]));

    let expression_duplicate = t.object_literal(vec![prop("a", n, false), prop("a", s, false)]);
    assert_eq!(
        expression_duplicate,
        t.object_literal(vec![prop("a", s, false)])
    );
    assert_eq!(
        expression_duplicate,
        t.type_literal(vec![prop("a", s, false)])
    );
    assert_ne!(
        duplicate, expression_duplicate,
        "the two contexts must stay distinguishable by their winner"
    );

    // Empty and single-property bodies canonicalize identically as well.
    assert_eq!(t.type_literal(vec![]), t.object_literal(vec![]));
    assert_eq!(t.display(t.type_literal(vec![])), "{}");
}

#[test]
fn type_literal_canonicalization_is_insertion_order_independent_and_bounded() {
    let t = TyInterner::new();

    // Permuting distinct names stays canonical, with duplicates anywhere in
    // the list.
    let build = |props: Vec<ObjectProp>| t.type_literal(props);
    let canonical = build(vec![
        prop("b", t.number(), false),
        prop("a", t.number(), false),
        prop("a", t.string(), false),
        prop("c", t.number(), false),
    ]);
    assert_eq!(
        canonical,
        build(vec![
            prop("c", t.number(), false),
            prop("a", t.number(), false),
            prop("b", t.number(), false),
            prop("a", t.string(), false),
        ])
    );
    assert_eq!(
        canonical,
        build(vec![
            prop("a", t.number(), false),
            prop("b", t.number(), false),
            prop("c", t.number(), false),
        ]),
        "the surviving occurrences are exactly the first of each name"
    );

    // Repeating the construction shares one interned id.
    assert_eq!(
        build(vec![
            prop("a", t.number(), false),
            prop("a", t.string(), false)
        ]),
        build(vec![
            prop("a", t.number(), false),
            prop("a", t.string(), false)
        ])
    );

    // Two independent interners canonicalize and render the same list
    // identically: the shape is a function of the property list, not of
    // interning history.
    let other = TyInterner::new();
    let left = t.type_literal(vec![
        prop("a", t.number(), false),
        prop("a", t.string(), false),
    ]);
    let right = other.type_literal(vec![
        prop("a", other.number(), false),
        prop("a", other.string(), false),
    ]);
    assert_eq!(t.display(left), "{ a: number }");
    assert_eq!(t.display(left), other.display(right));

    // A very wide property set with duplicates stays bounded and total: 10k
    // distinct names plus one repeated name canonicalizes without panic and
    // keeps only the first occurrence of the duplicate.
    let mut wide: Vec<ObjectProp> = (0..10_000)
        .map(|i| prop(&format!("p{i:05}"), t.number(), false))
        .collect();
    wide.push(prop("p00000", t.string(), false));
    wide.push(prop("p00000", t.boolean(), false));
    let wide_id = t.type_literal(wide);
    let props = t.with_data(wide_id, |data| match data {
        TyData::ObjectLiteral(props, _, _, _) => props.clone(),
        other => panic!("expected object literal, got {other:?}"),
    });
    assert_eq!(props.len(), 10_000);
    let first = props.iter().find(|p| p.name.as_ref() == "p00000");
    assert_eq!(
        first.map(|p| p.ty),
        Some(t.number()),
        "the first occurrence survives at scale"
    );
    assert_eq!(
        t.display(wide_id),
        t.display(
            t.type_literal(
                (0..10_000)
                    .map(|i| prop(&format!("p{i:05}"), t.number(), false))
                    .collect()
            )
        ),
        "the duplicate contributes nothing to the identity"
    );
}

// --- canonical intersection ----------------------------------------------

#[test]
fn empty_union_and_intersection_agree_on_never() {
    let t = TyInterner::new();

    // The two set constructors must be symmetric on the empty list: both
    // produce the bottom type `never` (TS semantics), and they share the
    // same interned id.
    let empty_union = t.union(vec![]);
    let empty_intersection = t.intersection(vec![]);
    assert_eq!(empty_union, t.never());
    assert_eq!(empty_intersection, t.never());
    assert_eq!(empty_union, empty_intersection);

    // `never` is the identity element of union and the absorber of
    // intersection, so a nested empty set collapses the same way.
    assert_eq!(t.union(vec![t.never()]), t.never());
    assert_eq!(t.intersection(vec![t.never()]), t.never());
    assert_eq!(t.union(vec![t.union(vec![])]), t.never());
    assert_eq!(t.intersection(vec![t.intersection(vec![])]), t.never());

    // `unknown` mirrors the pair in the other direction: it absorbs a union
    // and is the identity of an intersection.
    assert_eq!(t.union(vec![t.unknown()]), t.unknown());
    assert_eq!(t.intersection(vec![t.unknown()]), t.unknown());
    assert_eq!(t.intersection(vec![t.unknown(), t.unknown()]), t.unknown());

    // `error` is sticky in both constructors.
    assert_eq!(t.union(vec![t.error()]), t.error());
    assert_eq!(t.intersection(vec![t.error()]), t.error());
}

// --- display truncation ---------------------------------------------------

/// Byte offset of the first delimiter imbalance in `text`, or `None` when
/// every `<`/`(`/`[`/`{` outside a single-quoted string literal is closed in
/// LIFO order. `=>` is skipped because it is display syntax, not a generic
/// argument close.
fn first_imbalance(text: &str) -> Option<usize> {
    let mut expected: Vec<char> = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        match ch {
            '\'' => {
                let mut escaped = false;
                for (_, inner) in chars.by_ref() {
                    if escaped {
                        escaped = false;
                    } else if inner == '\\' {
                        escaped = true;
                    } else if inner == '\'' {
                        break;
                    }
                }
            }
            '=' if chars.peek().is_some_and(|(_, next)| *next == '>') => {
                chars.next();
            }
            '(' => expected.push(')'),
            '[' => expected.push(']'),
            '{' => expected.push('}'),
            '<' => expected.push('>'),
            _ => {}
        }
        // Closers are checked after the match: a match guard cannot call the
        // mutating `pop`, and clippy rejects the nested `if` form.
        if matches!(ch, ')' | ']' | '}' | '>') && expected.pop() != Some(ch) {
            return Some(index);
        }
    }
    if expected.is_empty() {
        None
    } else {
        Some(text.len())
    }
}

fn delimiters_are_balanced(text: &str) -> bool {
    first_imbalance(text).is_none()
}

/// Short, bounded rendering of `text` around its first imbalance, so a
/// failure never prints a 128 KiB string.
fn imbalance_window(text: &str) -> String {
    let at = first_imbalance(text).unwrap_or(0);
    let head_end = 80.min(text.len());
    let tail_start = text.len().saturating_sub(80);
    format!(
        "len={} imbalance_at={} head={:?} tail={:?}",
        text.len(),
        at,
        &text[..head_end],
        &text[tail_start..]
    )
}

/// Assert the display contract for any type: bounded by the budget, no
/// partial UTF-8 sequence, and no dangling bracket frame.
fn assert_display_invariants(t: &TyInterner, ty: arkts_lsp::analysis::ty::TyId) -> String {
    use arkts_lsp::analysis::ty::display::MAX_DISPLAY_LEN;

    let text = t.display(ty);
    assert!(
        text.len() <= MAX_DISPLAY_LEN,
        "display overshot the budget: {} bytes",
        text.len()
    );
    assert!(
        delimiters_are_balanced(&text),
        "truncation left an open bracket frame: {}",
        imbalance_window(&text)
    );
    text
}

/// [`assert_display_invariants`] plus the truncation marker, for types that
/// are known to exceed the budget.
fn assert_bounded_truncation(t: &TyInterner, ty: arkts_lsp::analysis::ty::TyId) -> String {
    let text = assert_display_invariants(t, ty);
    assert!(
        text.ends_with('…'),
        "truncated display must end in a marker"
    );
    text
}

#[test]
fn single_over_budget_token_is_bounded_and_leaves_balanced_frames() {
    use arkts_lsp::analysis::ty::display::MAX_DISPLAY_LEN;

    let t = TyInterner::new();

    // A string literal whose rendered form alone dwarfs the budget.
    let huge_literal = "x".repeat(MAX_DISPLAY_LEN * 2);
    let text = assert_bounded_truncation(&t, t.string_literal(&huge_literal));
    assert!(text.starts_with('\''));

    // A multi-byte token that crosses the budget boundary must not split a
    // scalar value (slicing inside one would panic before this assert).
    let multibyte = "中".repeat(MAX_DISPLAY_LEN);
    let text = assert_bounded_truncation(&t, t.string_literal(&multibyte));
    assert!(text.starts_with('\''));

    // A reference path is a single token emitted before the generic frame.
    let huge_path = "P".repeat(MAX_DISPLAY_LEN * 2);
    assert_bounded_truncation(&t, t.reference(&huge_path, vec![]));

    // A huge leaf inside a frame: the frame is either closed or dropped, so
    // the `<`/`[`/`{`/`(` seen in the output must still balance.
    let leaf = t.string_literal(&huge_literal);
    assert_bounded_truncation(&t, t.reference("R", vec![leaf]));
    assert_bounded_truncation(&t, t.tuple(vec![field(leaf, false), field(leaf, true)]));
    assert_bounded_truncation(&t, t.object_literal(vec![prop("k", leaf, false)]));
    assert_bounded_truncation(&t, t.function(vec![param(leaf, false)], leaf));
    assert_bounded_truncation(&t, t.array(leaf));

    // A huge multi-byte property name is the last emitted token before the
    // object frame closes.
    let huge_name = "名".repeat(MAX_DISPLAY_LEN);
    assert_bounded_truncation(
        &t,
        t.object_literal(vec![prop(&huge_name, t.number(), false)]),
    );
}

#[test]
fn wide_union_deep_nesting_and_fuzz_truncate_with_balanced_frames() {
    use arkts_lsp::analysis::ty::display::MAX_DISPLAY_LEN;

    let t = TyInterner::new();

    // 10k distinct members with long names exceed the budget together.
    let wide = t.union(
        (0..10_000)
            .map(|i| t.reference(&format!("Type{i:020}"), vec![]))
            .collect(),
    );
    let text = assert_bounded_truncation(&t, wide);
    assert!(text.starts_with("Type00000000000000000000"));

    // A union of function types keeps `(` frames open at the cut.
    let functions = t.union(
        (0..20_000)
            .map(|i| t.function(vec![param(t.number_literal(i as f64), false)], t.void()))
            .collect(),
    );
    assert_bounded_truncation(&t, functions);

    // 20k-deep nesting (the child appears twice per level, so the full
    // rendering is exponential and is cut early), plus a depth that
    // certainly fills the budget while brackets are still open.
    let mut deep = t.number();
    for _ in 0..20_000 {
        deep = t.function(vec![param(deep, false)], deep);
    }
    let text = assert_bounded_truncation(&t, deep);
    assert!(text.starts_with('('));

    let mut deep_tuple = t.number();
    for _ in 0..70_000 {
        deep_tuple = t.tuple(vec![field(deep_tuple, false)]);
    }
    let text = assert_bounded_truncation(&t, deep_tuple);
    assert!(text.starts_with('['));

    // Fuzz: compose a pool that mixes small types with a deliberately
    // over-budget literal, then check the invariants on every rendering.
    let huge = t.string_literal(&"z".repeat(MAX_DISPLAY_LEN + 4096));
    let pool = vec![
        t.error(),
        t.unknown(),
        t.never(),
        t.number(),
        t.string(),
        t.boolean(),
        t.union(vec![t.number(), t.string()]),
        t.array(t.union(vec![t.string(), t.null()])),
        t.function(vec![param(t.number(), true)], t.string()),
        t.tuple(vec![field(t.boolean(), false), field(t.bigint(), true)]),
        t.object_literal(vec![prop("a", t.number(), false)]),
        t.reference("Box", vec![t.number(), t.string()]),
        huge,
    ];
    let mut state: u64 = 0x243F_6A88_85A3_08D3;
    let mut next = move || {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };
    for _ in 0..400 {
        let pick = |r: u64| pool[(r % pool.len() as u64) as usize];
        let ty = match next() % 9 {
            0 => {
                let members = (0..(next() % 64)).map(|_| pick(next())).collect();
                t.union(members)
            }
            1 => {
                let members = (0..(next() % 64)).map(|_| pick(next())).collect();
                t.intersection(members)
            }
            2 => t.array(pick(next())),
            3 => t.tuple(
                (0..(next() % 8))
                    .map(|_| field(pick(next()), next() % 2 == 0))
                    .collect(),
            ),
            4 => t.function(
                (0..(next() % 8))
                    .map(|_| param(pick(next()), next() % 2 == 0))
                    .collect(),
                pick(next()),
            ),
            5 => t.object_literal(vec![
                prop("a", pick(next()), next() % 2 == 0),
                prop("b", pick(next()), next() % 2 == 0),
            ]),
            6 => t.reference("Ref", (0..(next() % 4)).map(|_| pick(next())).collect()),
            7 => t.union(vec![pick(next()), pick(next()), pick(next())]),
            _ => pick(next()),
        };
        let first = assert_display_invariants(&t, ty);
        let mut second = String::new();
        t.write_display(ty, &mut second);
        assert_eq!(first, second, "display must be deterministic");
    }
}

// --- determinism and concurrency ------------------------------------------

#[test]
fn identical_construction_sequences_yield_identical_ids() {
    let build = |t: &TyInterner| {
        let n = t.number();
        let s = t.string();
        let u = t.union(vec![n, s]);
        let obj = t.object_literal(vec![prop("v", u, false)]);
        let f = t.function(vec![param(obj, false)], t.reference("Opt", vec![u]));
        vec![n, s, u, obj, f]
    };

    let a = TyInterner::new();
    let b = TyInterner::new();
    let ids_a = build(&a);
    let ids_b = build(&b);
    for (ia, ib) in ids_a.iter().zip(ids_b.iter()) {
        assert_eq!(ia, ib, "same sequence must produce identical ids");
        assert_eq!(a.display(*ia), b.display(*ib));
    }
}

#[test]
fn concurrent_interning_through_a_mutex_is_deterministic() {
    let interner = Arc::new(Mutex::new(TyInterner::new()));

    // Pre-intern the expected canonical union on the main thread.
    let expected_display = {
        let t = interner.lock().expect("interner lock");
        let u = t.union(vec![t.number(), t.string()]);
        t.display(u)
    };

    let ids: Vec<(arkts_lsp::analysis::ty::TyId, String)> = (0..4)
        .map(|i| {
            let interner = Arc::clone(&interner);
            std::thread::spawn(move || {
                let t = interner.lock().expect("interner lock");
                // Half the threads insert members in reverse order; the
                // canonical union must deduplicate to the same id.
                let u = if i % 2 == 0 {
                    t.union(vec![t.number(), t.string()])
                } else {
                    t.union(vec![t.string(), t.number()])
                };
                let display = t.display(u);
                (u, display)
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|handle| handle.join().expect("thread join"))
        .collect();

    let (first_id, first_display) = &ids[0];
    for (id, display) in &ids {
        assert_eq!(display, &expected_display);
        assert_eq!(display, first_display);
        assert_eq!(id, first_id, "all threads share one interned union");
    }
}

// --- type diagnostic stage ------------------------------------------------

#[test]
fn type_diagnostic_stage_is_deterministic_and_silent_on_valid_code() {
    // Reuse an existing parsed output through the public syntax API; the
    // stage consumes it and contributes nothing for a well-typed file.
    // (Reference-aligned negatives live in `tests/analysis/type_diagnostics.rs`.)
    let parsed = arkts_lsp::syntax::parse("const value: number = 1;");
    let first = arkts_lsp::analysis::ty::type_diagnostics(&parsed);
    let second = arkts_lsp::analysis::ty::type_diagnostics(&parsed);
    assert!(first.is_empty());
    assert_eq!(first, second);
}

#[test]
fn type_parameter_references_and_constraints_stay_distinct() {
    let t = TyInterner::new();
    let n = t.number();
    let bare = t.type_parameter("T", None);
    let constrained = t.type_parameter("T", Some(n));
    assert_ne!(bare, constrained);
    assert!(t.with_data(constrained, |data| matches!(
        data,
        TyData::TypeParameter(TypeParameter { constraint: Some(c), .. }) if *c == n
    )));
    assert!(t.with_data(t.reference("T", vec![]), |data| matches!(
        data,
        TyData::Reference(TypeReference { path, args }) if path.as_ref() == "T" && args.is_empty()
    )));
    // A reference to T and the type parameter itself are different things.
    assert_ne!(bare, t.reference("T", vec![]));
}

#[test]
fn function_signatures_carry_optionality_in_identity() {
    let t = TyInterner::new();
    let n = t.number();
    let plain = FunctionSig {
        params: vec![param(n, false)],
        ret: n,
    };
    let with_optional = FunctionSig {
        params: vec![param(n, true)],
        ret: n,
    };
    let f1 = t.function(plain.params, plain.ret);
    let f2 = t.function(with_optional.params, with_optional.ret);
    assert_ne!(f1, f2);
    assert_eq!(t.display(f1), "(number) => number");
    assert_eq!(t.display(f2), "(number?) => number");
}

#[test]
fn function_signatures_carry_rest_in_identity_and_display() {
    let t = TyInterner::new();
    let n = t.number();
    let s = t.string();
    let array = t.array(n);
    let rest = |ty| FnParam {
        ty,
        optional: false,
        rest: true,
    };
    // `(...xs: number[]) => number` and `(xs: number[]) => number` are
    // different types: the rest marker is part of the signature's identity,
    // not a rendering detail.
    let variadic = t.function(vec![rest(array)], n);
    let plain = t.function(vec![param(array, false)], n);
    assert_ne!(variadic, plain);
    assert_eq!(t.display(variadic), "(...number[]) => number");
    assert_eq!(t.display(plain), "(number[]) => number");
    // The markers compose in display order: `...T?`.
    let both = t.function(
        vec![FnParam {
            ty: s,
            optional: true,
            rest: true,
        }],
        n,
    );
    assert_eq!(t.display(both), "(...string?) => number");
    // A fixed head keeps its place before the rest parameter.
    let mixed = t.function(vec![param(n, false), rest(array)], n);
    assert_eq!(t.display(mixed), "(number, ...number[]) => number");
}

/// Whether any occurrence of a type parameter survives in `root`'s graph.
/// Hash-consing keeps the visited id set proportional to the number of
/// distinct shapes, not to the DAG's path count.
fn contains_type_parameter(t: &TyInterner, root: arkts_lsp::analysis::ty::TyId) -> bool {
    let mut visited = std::collections::HashSet::new();
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if !visited.insert(id) {
            continue;
        }
        let found = t.with_data(id, |data| match data {
            TyData::TypeParameter(_) => true,
            TyData::Array(element) => {
                stack.push(*element);
                false
            }
            TyData::Union(members) | TyData::Intersection(members) => {
                stack.extend(members.iter().copied());
                false
            }
            TyData::Tuple(fields) => {
                stack.extend(fields.iter().map(|field| field.ty));
                false
            }
            TyData::Function(signature) => {
                stack.push(signature.ret);
                stack.extend(signature.params.iter().map(|param| param.ty));
                false
            }
            TyData::ObjectLiteral(props, _, _, _) => {
                stack.extend(props.iter().map(|prop| prop.ty));
                false
            }
            TyData::Reference(reference) => {
                stack.extend(reference.args.iter().copied());
                false
            }
            _ => false,
        });
        if found {
            return true;
        }
    }
    false
}

#[test]
fn substitution_node_budget_stops_a_diamond_dag() {
    let t = TyInterner::new();
    let parameter = t.type_parameter("T", None);
    // A diamond: each level shares one child, so a full rewrite visits ~2^21
    // nodes for 21 interned ones. The depth (21) is far under the depth cap,
    // so only the node budget can stop the expansion.
    let mut diamond = t.tuple(vec![field(parameter, false), field(parameter, false)]);
    for _ in 0..20 {
        diamond = t.tuple(vec![field(diamond, false), field(diamond, false)]);
    }
    let mapping = [(Box::<str>::from("T"), t.string())];
    let rewritten = instantiate(&t, diamond, &mapping);
    assert!(
        contains_type_parameter(&t, rewritten),
        "past the node budget the rewrite must answer an un-rewritten (still `T`-carrying) type"
    );
    // A shallow diamond under the budget is rewritten completely.
    let shallow = t.tuple(vec![field(parameter, false), field(parameter, false)]);
    let rewritten = instantiate(&t, shallow, &mapping);
    assert!(
        !contains_type_parameter(&t, rewritten),
        "under the budget every `T` is substituted"
    );
}
