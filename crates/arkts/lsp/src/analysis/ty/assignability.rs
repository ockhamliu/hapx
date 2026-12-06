//! Assignability: the structural relation behind type diagnostics
//! (gap plan §6 P4.4, first segment P4.4a).
//!
//! This module answers one question — "is a value of type `source` assignable
//! to an annotation/parameter of type `target`?" — for the interned types of
//! [`super`]. It is a pure, total function over POD values: no IO, no
//! environment, no LSP dependency, no mutation of the interner, and no
//! panics for ids produced by the interner it is handed. Results are
//! deterministic and repeatable: the same `(source, target)` pair always
//! yields the same [`Verdict`]/[`ObjectCheck`].
//!
//! It is the relation behind the diagnostic pipeline's type stage: mapping a
//! [`Verdict::NotAssignable`] plus an [`ObjectCheck`] onto a diagnostic
//! (code, message, source-map range) lives in [`super::diagnostics`] (P4.4b);
//! this module produces neither messages nor ranges.
//!
//! # Three-valued semantics
//!
//! [`Verdict`] is intentionally ternary:
//!
//! - [`Verdict::Assignable`] — the relation holds for everything this module
//!   models; the checker must stay silent.
//! - [`Verdict::NotAssignable`] — the relation provably fails, and the
//!   reference checker (DevEco's bundled TypeScript 4.9 in strict mode)
//!   agrees for the shapes modelled here. Only this verdict may become a
//!   diagnostic.
//! - [`Verdict::Unknown`] — the shapes are structurally undecidable in this
//!   module: named-type structure, constraints, generics and inheritance
//!   belong to P4.5/P4.7. This is never an error.
//!
//! The asymmetry is the point: a fabricated `2322` on correct code is far
//! more damaging than a missing one, so anything not definitely incompatible
//! degrades to `Unknown` instead of guessing. Every rule below is written so
//! that `NotAssignable` requires a definite structural mismatch.
//!
//! # Reference alignment
//!
//! The target is TypeScript 4.9 in strict mode, as captured by the checker
//! oracle (`crates/arkts/lsp/tests/reference/types/type_baseline.json`, §9.14). The
//! diagnostics this relation must eventually justify are:
//!
//! | code | reference message |
//! |------|-------------------|
//! | 2322 | `Type 'x' is not assignable to type 'y'.` |
//! | 2345 | `Argument of type 'x' is not assignable to parameter of type 'y'.` |
//! | 2741 | `Property 'y' is missing in type 'x' but required in type 'z'.` |
//!
//! `2345` is the argument-to-parameter form of the same relation; `2741` is
//! [`ObjectCheck::missing`] rendered by the caller. Message text and UTF-16
//! ranges are produced by P4.4b from the caller's source map, never here.
//!
//! # Rule table (evaluation order)
//!
//! 1. identical [`TyId`]s relate; `error` on either side suppresses the
//!    relation (P4.4b must not cascade a recovery type into a second
//!    diagnostic);
//! 2. target `unknown` accepts everything; source `unknown` only relates to
//!    `unknown`/`error`; `never` is assignable to everything;
//! 3. a `TypeParameter` target stays `Unknown` (a different type parameter
//!    says nothing), and a `TypeParameter` source is checked through its
//!    constraint, or stays `Unknown` when unconstrained;
//! 4. union/intersection aggregates — placed before the scalar rules so a
//!    `null`/`undefined`/`void` source still sees every member: any
//!    assignable member decides a union target and an intersection source;
//!    all members must be assignable for a union source and an intersection
//!    target; a mixed aggregate (some `NotAssignable`, some `Unknown`, none
//!    decisive) stays `Unknown`;
//! 5. only `never`/`error` reach a `never` target;
//! 6. `void` sources reach `void`/`object`/`unknown`, `void` targets accept
//!    `void`/`undefined`/`error`;
//! 7. strict `null`/`undefined`: `null` relates only to `null`,
//!    `undefined` to `undefined`/`void`; no object-like target accepts
//!    either;
//! 8. `object` accepts object shapes (array, tuple, function, object
//!    literal, named reference, `object`) and rejects primitives, literals
//!    and the nullish types;
//! 9. primitive scalars relate only when identical; a literal widens to its
//!    own base primitive (`1` → `number`, `'a'` → `string`, `true` →
//!    `boolean`, `1n` → `bigint`); every cross-primitive/cross-literal pair
//!    fails, and so does a primitive against a concrete non-primitive shape
//!    in either direction (a named reference stays `Unknown`, since it may
//!    be an alias for a primitive);
//! 10. `T[]` recurses on elements; a tuple is checked element-wise against
//!     an array element (optional elements are skipped), an array never fits
//!     a tuple, and tuple-to-tuple requires the target's required count to
//!     be covered by the source's required count (a missing optional tail is
//!     fine);
//! 11. function signatures are covariant in the return type — except that a
//!     `void` target return accepts any source return (the TS return-`void`
//!     exception); the source may not *require* more parameters than the
//!     target requires, so a required source parameter does not fit a `?`,
//!     default or `...` target slot (`(a: number) => void` against
//!     `(a?: number) => void`) while an optional source parameter fits a
//!     required target slot; a `...` parameter is compared through its
//!     element type; parameter types use TS method-style bivariance — one
//!     assignable direction suffices, both directions failing is
//!     `NotAssignable`;
//! 12. object-literal targets check required properties, reject required
//!     properties that are optional in the source, and recurse into property
//!     types; an optional target property is `T | undefined` under
//!     strictNullChecks, so an explicit `undefined` (or a source type that
//!     already admits it) is assignable to `a?: T` but not to `a: T`. Excess
//!     properties never change the verdict and are reported by
//!     [`check_object_literal`];
//! 13. reference-to-reference compares generic arguments when path and arity
//!     match, and stays `Unknown` otherwise (inheritance and wrong generic
//!     arity are P4.5/P4.7 concerns);
//! 14. every other combination is `Unknown`.
//!
//! # Division of labour
//!
//! Deliberately **not** decided here, and left to the later milestones:
//!
//! - P4.5: constraints, generic substitution, overload resolution,
//!   candidate inference, and structural resolution of named types (so an
//!   object literal against an interface is `Unknown`, not a guess);
//! - P4.6: control-flow narrowing — a narrowed type is an input to this
//!   relation, not something it performs;
//! - P4.7: SDK/ArkUI declaration semantics and component metadata;
//! - P4.4b: the excess-property policy (TS 2322's "Object literal may only
//!   specify known properties" clause), diagnostic codes/messages/ranges,
//!   and severity mapping — see [`super::diagnostics`].
//!
//! # Error suppression
//!
//! `TyData::Error` is the recovery marker of the type core and is sticky in
//! canonical unions/intersections. Treating it as assignable in both
//! directions means one failed inference cannot produce a cascade of
//! follow-up `2322`s — the same containment strategy the interner applies to
//! construction.
//!
//! # Bounds and totality
//!
//! Recursion is capped at [`MAX_ASSIGNABILITY_DEPTH`] and each top-level call
//! spends at most [`MAX_ASSIGNABILITY_NODES`] nodes; exceeding either budget
//! yields [`Verdict::Unknown`]. Type graphs are DAGs whose comparison can be
//! quadratic (or worse) through repeated subterms, so both bounds are
//! required for the "10k-deep/10k-wide inputs must finish safely" contract.
//! The cap also bounds the native stack: the recursion never nests deeper
//! than the cap, so no input can overflow it.
//!
//! # Known conservative divergences from TS 4.9 strict
//!
//! These are recorded so P4.4b does not silently treat them as reference
//! behaviour:
//!
//! - a `void` source is accepted by an `object` target (TS 4.9 reports
//!   2322); the task contract chooses acceptance, which can only suppress a
//!   diagnostic;
//! - a tuple source longer than its target is accepted (TS 4.9 reports an
//!   element-count error); the count rules above only require the target's
//!   required positions to be covered;
//! - parameters are bivariant (TS `strictFunctionTypes` is contravariant for
//!   function type positions, bivariant for methods) — a superset of the
//!   reference relation, so again only ever a missing diagnostic;
//! - excess properties never make [`is_assignable`] fail; callers that want
//!   the TS behavior read [`ObjectCheck::excess`].
//!
//! The TS return-type-`void` exception **is** modelled (see
//! [`Checker::function_assignable`]): a function value returning anything
//! fits a signature whose return type is `void`.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};

use super::{FunctionSig, ObjectProp, TyData, TyId, TyInterner};

/// Maximum structural recursion depth for one relation query. Subterms
/// deeper than this degrade to [`Verdict::Unknown`].
pub const MAX_ASSIGNABILITY_DEPTH: u32 = 64;

/// Maximum number of compared type nodes for one top-level query. The budget
/// bounds quadratic (or DAG-amplified) comparisons; exhausting it degrades
/// the remaining queries to [`Verdict::Unknown`].
pub const MAX_ASSIGNABILITY_NODES: usize = 100_000;

/// Outcome of an assignability query.
///
/// The three values are not a boolean with an error case: `Unknown` is the
/// deliberate conservative answer for shapes this module cannot decide (see
/// the module docs), and it must never be reported as a type error.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Verdict {
    /// The relation holds; no diagnostic may be produced.
    Assignable,
    /// The relation provably fails while matching the reference checker;
    /// this is the only verdict that may become a `2322`/`2345`/`2741`.
    NotAssignable,
    /// Structurally undecidable here; never a diagnostic.
    Unknown,
}

/// Result of [`check_object_literal`]: the verdict plus the property names a
/// diagnostic may quote.
///
/// `missing` lists target-required properties absent from the source (the
/// `2741` payload: `Property 'y' is missing in type 'x' but required in type
/// 'z'.`); `excess` lists source properties unknown to the target (the TS
/// 2322 excess-property clause). Both are sorted by name and are empty
/// whenever the operands are not two object literals.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ObjectCheck {
    pub verdict: Verdict,
    pub missing: Vec<String>,
    pub excess: Vec<String>,
}

/// Is a value of type `source` assignable to `target`?
///
/// `source` is the type of the assigned expression (initializer, argument,
/// `return` operand); `target` is the annotation or parameter type. Both ids
/// must come from `types` — the same contract as [`TyInterner::with_data`].
pub fn is_assignable(types: &TyInterner, source: TyId, target: TyId) -> Verdict {
    Checker::new(types).assignable(source, target, 0)
}

/// [`is_assignable`] plus the object-literal property report.
///
/// `missing`/`excess` are computed only when both operands are object
/// literals; every other pair returns the [`is_assignable`] verdict with both
/// lists empty. The verdict itself is exactly [`is_assignable`]'s: excess
/// properties never make a relation fail here, because deciding that policy
/// belongs to the P4.4b caller.
pub fn check_object_literal(types: &TyInterner, source: TyId, target: TyId) -> ObjectCheck {
    let verdict = is_assignable(types, source, target);
    types.with_data2(source, target, |source_data, target_data| {
        match (source_data, target_data) {
            (
                TyData::ObjectLiteral(source_props, source_index, _, _),
                TyData::ObjectLiteral(target_props, target_index, _, _),
            ) => {
                // A signature admits keys this stage cannot enumerate, so a
                // "missing"/"excess" claim on either side would be a guess
                if !source_index.is_empty() || !target_index.is_empty() {
                    return ObjectCheck {
                        verdict,
                        missing: Vec::new(),
                        excess: Vec::new(),
                    };
                }
                ObjectCheck {
                    verdict,
                    missing: missing_properties(source_props, target_props),
                    excess: excess_properties(source_props, target_props),
                }
            }
            _ => ObjectCheck {
                verdict,
                missing: Vec::new(),
                excess: Vec::new(),
            },
        }
    })
}

/// [`is_assignable`] for the value of an **optional** target property.
///
/// `target` is the property's declared type `T`; the relation is asked against
/// `T | undefined`, the type `a?: T` has under strictNullChecks (TS 4.9 does
/// not distinguish an absent property from one whose value is `undefined`
/// unless `exactOptionalPropertyTypes` is on, which this stage does not
/// model). So `{ a: undefined }` and `{ a: number | undefined }` both fit
/// `{ a?: number }`, while `{ a: number }` and `{ a: undefined }` remain
/// unrelated.
///
/// The synthetic union is never interned: this module holds the interner
/// immutably, and a constructor inside a relation would also be a second
/// canonicalization source. `undefined` is instead decided structurally, per
/// the `assignable` precedence order.
pub fn is_assignable_to_optional_property(
    types: &TyInterner,
    source: TyId,
    target: TyId,
) -> Verdict {
    Checker::new(types).optional_property_assignable(source, target, 0)
}

/// The number of parameters a caller must pass: every parameter that is
/// neither optional (a `?` or default initializer) nor a rest parameter.
///
/// This is the count the function-signature relation compares
/// ([`Checker::function_assignable`]); the diagnostic renderer reads the same
/// function so its report guard cannot drift from the decision.
pub(crate) fn required_parameter_count(signature: &FunctionSig) -> usize {
    signature
        .params
        .iter()
        .filter(|param| !param.optional && !param.rest)
        .count()
}

/// The element type a `...` parameter's arguments have: `T[]` and
/// `Array<T>`/`ReadonlyArray<T>` both take `T`s; any other type keeps its
/// declared type. Shared by the relation and the diagnostic guard that decides
/// whether a `...` target slot explains a required-parameter count.
pub(super) fn rest_element_type(types: &TyInterner, ty: TyId) -> TyId {
    types.with_data(ty, |data| match data {
        TyData::Array(element) => *element,
        TyData::Reference(reference) => match reference.args.as_slice() {
            [element] if matches!(reference.path.as_ref(), "Array" | "ReadonlyArray") => *element,
            _ => ty,
        },
        _ => ty,
    })
}

/// Per-call relation state: the interner plus the node budget.
struct Checker<'a> {
    types: &'a TyInterner,
    budget: Cell<usize>,
}

impl<'a> Checker<'a> {
    fn new(types: &'a TyInterner) -> Self {
        Self {
            types,
            budget: Cell::new(MAX_ASSIGNABILITY_NODES),
        }
    }

    /// Whether the query may still descend: it is inside the depth cap and the
    /// node budget. The depth comparison lives here so the three relation
    /// entries cannot drift apart on it.
    fn within_budget(&self, depth: u32) -> bool {
        depth <= MAX_ASSIGNABILITY_DEPTH && self.charge()
    }

    /// Spend one node of the budget; `false` once it is exhausted.
    fn charge(&self) -> bool {
        let remaining = self.budget.get();
        if remaining == 0 {
            return false;
        }
        self.budget.set(remaining - 1);
        true
    }

    /// The relation, in the precedence order documented on the module.
    fn assignable(&self, source: TyId, target: TyId, depth: u32) -> Verdict {
        if !self.within_budget(depth) {
            return Verdict::Unknown;
        }
        if source == target {
            return Verdict::Assignable;
        }
        let types = self.types;
        types.with_data2(source, target, |source_data, target_data| {
            // Error suppression: a recovery type never produces a diagnostic and
            // never propagates into one.
            if matches!(source_data, TyData::Error) || matches!(target_data, TyData::Error) {
                return Verdict::Assignable;
            }

            // Top and bottom types.
            if matches!(target_data, TyData::Unknown) {
                return Verdict::Assignable;
            }
            if matches!(source_data, TyData::Unknown) {
                return Verdict::NotAssignable;
            }
            if matches!(source_data, TyData::Never) {
                return Verdict::Assignable;
            }

            // Type parameters: an unresolved target says nothing; a constrained
            // source is only as assignable as its constraint.
            if matches!(target_data, TyData::TypeParameter(_)) {
                return Verdict::Unknown;
            }
            if let TyData::TypeParameter(parameter) = source_data {
                return match parameter.constraint {
                    Some(constraint) => self.assignable(constraint, target, depth + 1),
                    None => Verdict::Unknown,
                };
            }

            // Union/intersection aggregates. They precede the scalar rules below
            // so that `null`/`undefined`/`void` still see every member — e.g.
            // `null` is assignable to `string | null`. A union target and an
            // intersection source are satisfied by one member; a union source and
            // an intersection target need every member.
            if let TyData::Union(members) = source_data {
                return all_of(
                    members
                        .iter()
                        .map(|member| self.assignable(*member, target, depth + 1)),
                );
            }
            if let TyData::Intersection(members) = source_data {
                return any_of(
                    members
                        .iter()
                        .map(|member| self.assignable(*member, target, depth + 1)),
                );
            }
            if let TyData::Union(members) = target_data {
                return any_of(
                    members
                        .iter()
                        .map(|member| self.assignable(source, *member, depth + 1)),
                );
            }
            if let TyData::Intersection(members) = target_data {
                return all_of(
                    members
                        .iter()
                        .map(|member| self.assignable(source, *member, depth + 1)),
                );
            }

            if matches!(target_data, TyData::Never) {
                return Verdict::NotAssignable;
            }

            // `void`.
            if matches!(source_data, TyData::Void) {
                return if matches!(target_data, TyData::Void | TyData::Object) {
                    Verdict::Assignable
                } else {
                    Verdict::NotAssignable
                };
            }
            if matches!(target_data, TyData::Void) {
                return if matches!(source_data, TyData::Undefined) {
                    Verdict::Assignable
                } else {
                    Verdict::NotAssignable
                };
            }

            // strictNullChecks.
            if matches!(source_data, TyData::Null) {
                return if matches!(target_data, TyData::Null) {
                    Verdict::Assignable
                } else {
                    Verdict::NotAssignable
                };
            }
            if matches!(source_data, TyData::Undefined) {
                return if matches!(target_data, TyData::Undefined) {
                    Verdict::Assignable
                } else {
                    Verdict::NotAssignable
                };
            }
            if matches!(target_data, TyData::Null | TyData::Undefined) {
                return Verdict::NotAssignable;
            }

            // Union/intersection aggregates are resolved above, so what remains
            // here are genuine structural shapes.

            // The `object` type: every non-primitive shape, nothing else.
            if matches!(target_data, TyData::Object) {
                return if is_object_shaped(source_data) {
                    Verdict::Assignable
                } else {
                    Verdict::NotAssignable
                };
            }

            // An empty object literal type `{}` is a top type under
            // strictNullChecks: it accepts any non-nullish value. The
            // `null`/`undefined` sources were already rejected above, and
            // `void` (which the reference treats as `undefined`) was
            // rejected before them, so anything reaching here fits. This
            // covers primitives (`string` → `{}`), aggregates (arrays,
            // functions, tuples) and object shapes alike; a union target
            // containing `{}` decides through `any_of` on the union arm.
            if let TyData::ObjectLiteral(props, index, _, _) = target_data
                && props.is_empty()
                && index.is_empty()
            {
                return Verdict::Assignable;
            }

            // Primitive scalars and their literal forms.
            match (primitive_form(source_data), primitive_form(target_data)) {
                (Some(source_form), Some(target_form)) => {
                    return if source_form.literal
                        && !target_form.literal
                        && source_form.kind == target_form.kind
                    {
                        Verdict::Assignable
                    } else {
                        Verdict::NotAssignable
                    };
                }
                // A primitive never fits a concrete non-primitive shape, and a
                // concrete non-primitive shape never fits a primitive. A named
                // reference may resolve to either (a type alias for `number`, an
                // interface), so it stays `Unknown` until P4.5/P4.7.
                (Some(_), None) | (None, Some(_)) => {
                    return if matches!(source_data, TyData::Reference(_))
                        || matches!(target_data, TyData::Reference(_))
                    {
                        Verdict::Unknown
                    } else {
                        Verdict::NotAssignable
                    };
                }
                (None, None) => {}
            }

            match (source_data, target_data) {
                (TyData::Array(source_element), TyData::Array(target_element)) => {
                    self.assignable(*source_element, *target_element, depth + 1)
                }
                (TyData::Tuple(source_fields), TyData::Array(target_element)) => {
                    all_of(source_fields.iter().filter(|field| !field.optional).map(
                        |source_field| self.assignable(source_field.ty, *target_element, depth + 1),
                    ))
                }
                (TyData::Array(_), TyData::Tuple(_)) => Verdict::NotAssignable,
                (TyData::Tuple(source_fields), TyData::Tuple(target_fields)) => {
                    let source_required =
                        source_fields.iter().filter(|field| !field.optional).count();
                    let target_required =
                        target_fields.iter().filter(|field| !field.optional).count();
                    if target_required > source_required {
                        return Verdict::NotAssignable;
                    }
                    all_of(source_fields.iter().zip(target_fields.iter()).map(
                        |(source_field, target_field)| {
                            self.assignable(source_field.ty, target_field.ty, depth + 1)
                        },
                    ))
                }
                (TyData::Function(source_signature), TyData::Function(target_signature)) => {
                    self.function_assignable(source_signature, target_signature, depth)
                }
                (
                    TyData::ObjectLiteral(source_props, source_index, _, _),
                    TyData::ObjectLiteral(target_props, target_index, _, _),
                ) => {
                    // What an index signature admits is not modelled: relating
                    // two literals through one would be a guess, so the pair
                    // stays undecided (the pre- answer for the same source)
                    // instead of dropping the signature from the relation.
                    if !source_index.is_empty() || !target_index.is_empty() {
                        return Verdict::Unknown;
                    }
                    self.object_literal_assignable(source_props, target_props, depth)
                }
                // Object literals have no structure of their own: against a named
                // type or a shape they do not directly match, P4.5/P4.7 decide.
                (TyData::ObjectLiteral(..), _) | (_, TyData::ObjectLiteral(..)) => Verdict::Unknown,
                (TyData::Reference(source_reference), TyData::Reference(target_reference)) => {
                    if source_reference.path != target_reference.path
                        || source_reference.args.len() != target_reference.args.len()
                    {
                        return Verdict::Unknown;
                    }
                    all_of(
                        source_reference
                            .args
                            .iter()
                            .zip(target_reference.args.iter())
                            .map(|(source_arg, target_arg)| {
                                self.assignable(*source_arg, *target_arg, depth + 1)
                            }),
                    )
                }
                _ => Verdict::Unknown,
            }
        })
    }

    /// Function-to-function relation: return covariance (with the TS
    /// return-`void` exception), the required-arity rule, and bivariant
    /// parameter types.
    fn function_assignable(
        &self,
        source: &FunctionSig,
        target: &FunctionSig,
        depth: u32,
    ) -> Verdict {
        // The reference compares the two signatures' **minimum argument
        // counts**, not their declared parameter counts: a caller going
        // through the target may omit every `?`/default parameter and the
        // trailing `...` argument list, so a source that requires more than
        // the target requires would be called with too few arguments
        // (`(a: number) => void` does not fit `(a?: number) => void` nor
        // `(...xs: number[]) => void`). The direction is not symmetric: an
        // optional source parameter still fits a required target slot
        // (`(a?: number) => void` is assignable to `(a: number) => void`),
        // and a source that ignores arguments fits a longer target
        // (`() => void` is assignable to `(a: number) => void`).
        let source_required = required_parameter_count(source);
        let target_required = required_parameter_count(target);
        if source_required > target_required {
            return Verdict::NotAssignable;
        }

        let mut saw_unknown = false;
        // TS return-type `void` exception: a function value returning
        // anything fits a signature whose return type is `void` (the caller
        // ignores the result). Without it, every `onClick(() => value)`
        // callback argument would be a false 2345.
        if !self
            .types
            .with_data(target.ret, |ret| matches!(ret, TyData::Void))
        {
            match self.assignable(source.ret, target.ret, depth + 1) {
                Verdict::NotAssignable => return Verdict::NotAssignable,
                Verdict::Unknown => saw_unknown = true,
                Verdict::Assignable => {}
            }
        }

        for (source_param, target_param) in source.params.iter().zip(target.params.iter()) {
            // A `...` parameter's *arguments* are its element type, so that
            // is what the other side's parameter is compared against:
            // `(...xs: number[])` fits `(a: number) => void` while
            // `(...xs: number[])` against `(xs: number[])` is the
            // reference's 2322.
            let source_ty = if source_param.rest {
                self.rest_element(source_param.ty)
            } else {
                source_param.ty
            };
            let target_ty = if target_param.rest {
                self.rest_element(target_param.ty)
            } else {
                target_param.ty
            };
            let forward = self.assignable(source_ty, target_ty, depth + 1);
            if forward == Verdict::Assignable {
                continue;
            }
            let backward = self.assignable(target_ty, source_ty, depth + 1);
            if backward == Verdict::Assignable {
                continue;
            }
            if forward == Verdict::NotAssignable && backward == Verdict::NotAssignable {
                return Verdict::NotAssignable;
            }
            saw_unknown = true;
        }

        if saw_unknown {
            Verdict::Unknown
        } else {
            Verdict::Assignable
        }
    }

    /// The element type a `...` parameter's arguments have: `T[]` and
    /// `Array<T>`/`ReadonlyArray<T>` both take `T`s. A rest parameter whose
    /// declared type is not a modelled array (a tuple rest, or a non-array
    /// type the reference rejects with 2370) keeps its declared type here,
    /// which can only make the relation more conservative.
    fn rest_element(&self, ty: TyId) -> TyId {
        rest_element_type(self.types, ty)
    }

    /// Object-literal-to-object-literal relation. Excess properties are not
    /// considered here (see [`check_object_literal`]).
    fn object_literal_assignable(
        &self,
        source: &[ObjectProp],
        target: &[ObjectProp],
        depth: u32,
    ) -> Verdict {
        let source_by_name: HashMap<&str, &ObjectProp> = source
            .iter()
            .map(|property| (property.name.as_ref(), property))
            .collect();
        let mut saw_unknown = false;
        for target_property in target {
            let Some(source_property) = source_by_name.get(target_property.name.as_ref()) else {
                if target_property.optional {
                    continue;
                }
                return Verdict::NotAssignable;
            };
            if source_property.optional && !target_property.optional {
                return Verdict::NotAssignable;
            }
            // `a?: T` reads as `T | undefined` under strictNullChecks, so the
            // value relation an optional target property asks is the wider
            // one.
            let verdict = if target_property.optional {
                self.optional_property_assignable(source_property.ty, target_property.ty, depth + 1)
            } else {
                self.assignable(source_property.ty, target_property.ty, depth + 1)
            };
            match verdict {
                Verdict::NotAssignable => return Verdict::NotAssignable,
                Verdict::Unknown => saw_unknown = true,
                Verdict::Assignable => {}
            }
        }
        if saw_unknown {
            Verdict::Unknown
        } else {
            Verdict::Assignable
        }
    }

    /// `source` → `target | undefined`, the relation an optional target
    /// property asks for.
    ///
    /// A union source is distributed over the synthetic target's two members
    /// exactly as [`Checker::assignable`] distributes it over a real union
    /// target: `number | undefined` fits `a?: number` even though neither
    /// member fits both members on its own, so testing `target` and
    /// `undefined` as two whole-source relations would reject it.
    fn optional_property_assignable(&self, source: TyId, target: TyId, depth: u32) -> Verdict {
        if !self.within_budget(depth) {
            return Verdict::Unknown;
        }
        let distributed = self.types.with_data(source, |data| match data {
            TyData::Union(members) => {
                Some(all_of(members.iter().map(|member| {
                    self.optional_property_assignable(*member, target, depth + 1)
                })))
            }
            _ => None,
        });
        if let Some(verdict) = distributed {
            return verdict;
        }
        any_of(
            [
                self.assignable(source, target, depth + 1),
                self.assignable_to_undefined(source, depth + 1),
            ]
            .into_iter(),
        )
    }

    /// `source` → `undefined`, the second member of the synthetic union
    /// above. Decided structurally so the union never has to be interned;
    /// only the shapes `assignable` can relate to `undefined` succeed.
    fn assignable_to_undefined(&self, source: TyId, depth: u32) -> Verdict {
        if !self.within_budget(depth) {
            return Verdict::Unknown;
        }
        self.types.with_data(source, |data| match data {
            TyData::Error | TyData::Never | TyData::Undefined => Verdict::Assignable,
            TyData::TypeParameter(parameter) => match parameter.constraint {
                Some(constraint) => self.assignable_to_undefined(constraint, depth + 1),
                None => Verdict::Unknown,
            },
            TyData::Union(members) => all_of(
                members
                    .iter()
                    .map(|member| self.assignable_to_undefined(*member, depth + 1)),
            ),
            TyData::Intersection(members) => any_of(
                members
                    .iter()
                    .map(|member| self.assignable_to_undefined(*member, depth + 1)),
            ),
            _ => Verdict::NotAssignable,
        })
    }
}

/// Aggregate decided by a single `Assignable` member (union target,
/// intersection source): all members `NotAssignable` fails, anything else
/// mixed with `Unknown` degrades to `Unknown`.
fn any_of(verdicts: impl Iterator<Item = Verdict>) -> Verdict {
    let mut saw_unknown = false;
    for verdict in verdicts {
        match verdict {
            Verdict::Assignable => return Verdict::Assignable,
            Verdict::NotAssignable => {}
            Verdict::Unknown => saw_unknown = true,
        }
    }
    if saw_unknown {
        Verdict::Unknown
    } else {
        Verdict::NotAssignable
    }
}

/// Aggregate decided by a single `NotAssignable` member (union source,
/// intersection target): every member must be `Assignable`, and a mixed
/// aggregate degrades to `Unknown`.
fn all_of(verdicts: impl Iterator<Item = Verdict>) -> Verdict {
    let mut saw_unknown = false;
    for verdict in verdicts {
        match verdict {
            Verdict::Assignable => {}
            Verdict::NotAssignable => return Verdict::NotAssignable,
            Verdict::Unknown => saw_unknown = true,
        }
    }
    if saw_unknown {
        Verdict::Unknown
    } else {
        Verdict::Assignable
    }
}

/// Every shape the `object` type accepts.
fn is_object_shaped(data: &TyData) -> bool {
    matches!(
        data,
        TyData::Object
            | TyData::Array(_)
            | TyData::Tuple(_)
            | TyData::Function(_)
            | TyData::ObjectLiteral(..)
            | TyData::Reference(_)
    )
}

/// Base primitive of a scalar type, plus whether it is a literal form.
#[derive(Clone, Copy, PartialEq, Eq)]
struct PrimitiveForm {
    kind: PrimKind,
    literal: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PrimKind {
    Boolean,
    Number,
    String,
    BigInt,
    Symbol,
}

fn primitive_form(data: &TyData) -> Option<PrimitiveForm> {
    let (kind, literal) = match data {
        TyData::Boolean => (PrimKind::Boolean, false),
        TyData::BoolLiteral(_) => (PrimKind::Boolean, true),
        TyData::Number => (PrimKind::Number, false),
        TyData::NumberLiteral(_) => (PrimKind::Number, true),
        TyData::String => (PrimKind::String, false),
        TyData::StringLiteral(_) => (PrimKind::String, true),
        TyData::BigInt => (PrimKind::BigInt, false),
        TyData::BigIntLiteral(_) => (PrimKind::BigInt, true),
        TyData::Symbol => (PrimKind::Symbol, false),
        _ => return None,
    };
    Some(PrimitiveForm { kind, literal })
}

/// Target-required properties that `source` does not have, sorted by name.
///
/// A property that exists but is optional in the source is *not* missing —
/// it fails the relation as an optionality mismatch instead.
fn missing_properties(source: &[ObjectProp], target: &[ObjectProp]) -> Vec<String> {
    let present: HashSet<&str> = source
        .iter()
        .map(|property| property.name.as_ref())
        .collect();
    let mut missing: Vec<String> = target
        .iter()
        .filter(|property| !property.optional && !present.contains(property.name.as_ref()))
        .map(|property| property.name.to_string())
        .collect();
    missing.sort();
    missing
}

/// Source properties the target does not declare, sorted by name.
///
/// An empty target (`{}`) is a top type under strictNullChecks and has no
/// "known" properties to be excess relative to, so the result is empty —
/// the reference (TypeScript 4.9.5 strict) does not report excess-property
/// diagnostics against `{}`.
fn excess_properties(source: &[ObjectProp], target: &[ObjectProp]) -> Vec<String> {
    if target.is_empty() {
        return Vec::new();
    }
    let known: HashSet<&str> = target
        .iter()
        .map(|property| property.name.as_ref())
        .collect();
    let mut excess: Vec<String> = source
        .iter()
        .filter(|property| !known.contains(property.name.as_ref()))
        .map(|property| property.name.to_string())
        .collect();
    excess.sort();
    excess
}
