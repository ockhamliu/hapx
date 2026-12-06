//! Literal identity over interned types.
//!
//! This module owns the **one** decision "do these two interned shapes denote
//! the same literal value?". It is a pure, total predicate over [`TyData`]
//! with no IO, no HIR and no budget: the callers that need it are the
//! `switch` guard-coverage reading in [`crate::analysis::flow`] (a guard
//! covers a discriminant member exactly when the two are the same literal) and
//! the narrowing filter in [`super::narrowing`] (a negative literal fact drops
//! a member exactly when the member *is* that literal, and a positive fact
//! keeps it when the two can overlap at all).
//!
//! The relation is structural rather than an id comparison for one measured
//! reason: `void` and `undefined` are distinct constructors, but a `switch`
//! -- and a `=== undefined` fact -- treats them as one value, so their
//! interned ids differ while their literal values do not. Keeping the rule
//! here means a new literal constructor is taught to both consumers at once
//! instead of drifting between two copies of the same `match`.

use super::TyData;

/// Whether two interned shapes denote the same literal value.
///
/// `true` for two equal string/number/boolean/bigint literals, for two `null`s,
/// and for any pair among `undefined`/`void`. Every other pair -- including two
/// *distinct* literals of one primitive, and a literal against its primitive --
/// is `false`: the callers that need "can these overlap at all" compose this
/// predicate with their own widening rather than being answered here.
pub(crate) fn same_literal_data(a: &TyData, b: &TyData) -> bool {
    match (a, b) {
        (TyData::StringLiteral(a), TyData::StringLiteral(b)) => a == b,
        (TyData::NumberLiteral(a), TyData::NumberLiteral(b)) => a == b,
        (TyData::BoolLiteral(a), TyData::BoolLiteral(b)) => a == b,
        (TyData::BigIntLiteral(a), TyData::BigIntLiteral(b)) => a == b,
        (TyData::Null, TyData::Null) => true,
        (TyData::Undefined | TyData::Void, TyData::Undefined | TyData::Void) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::ty::TyInterner;

    /// Every shape that denotes the same literal value, and every neighbouring
    /// pair that does not. The `void`/`undefined` row is the reason the
    /// relation is structural: the interner gives the two constructors
    /// different ids, and the relation still says `true`.
    #[test]
    fn same_literal_reads_every_literal_constructor() {
        let types = TyInterner::new();
        let text = types.string_literal("a");
        let other = types.string_literal("b");
        let number = types.number_literal(1.0);
        let truthy = types.bool_literal(true);
        let falsy = types.bool_literal(false);
        let bigint = types.bigint_literal("1");
        let other_bigint = types.bigint_literal("2");
        let null = types.null();
        let undefined = types.undefined();
        let void = types.void();
        let string = types.string();

        for (a, b) in [
            (text, text),
            (number, number),
            (truthy, truthy),
            (bigint, bigint),
            (null, null),
            (undefined, undefined),
            (void, void),
            (undefined, void),
        ] {
            assert!(
                types.with_data2(a, b, same_literal_data),
                "the same literal value must match: {a:?}/{b:?}"
            );
        }
        assert_ne!(undefined, void, "the two constructors stay distinct");
        for (a, b) in [
            (text, other),
            (number, string),
            (truthy, falsy),
            (bigint, other_bigint),
            (text, string),
            (null, undefined),
            (truthy, number),
        ] {
            assert!(
                !types.with_data2(a, b, same_literal_data),
                "distinct values must not match: {a:?}/{b:?}"
            );
        }
    }
}
