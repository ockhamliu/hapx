//! Immutable, interned type core (gap plan P4.1, task N2).
//!
//! This module is the structural type skeleton the later checker stages
//! build on: an opaque [`TyId`] handle, the interned [`TyData`] shape, a
//! hash-consing [`TyInterner`], and a canonical [`TyInterner::display`].
//! The relations over those types live beside it: assignability in
//! [`assignability`] (P4.4a) as a pure three-valued function with no IO and
//! no LSP coupling, and the literal-identity predicate the `switch`
//! guard-coverage reading and the narrowing filter share in `literal`;
//! [`diagnostics`] (P4.4b) consumes assignability to produce the
//! pipeline's type-diagnostic stage; and [`instantiate`] (P4.5a) rewrites a
//! generic signature's type parameters into a call site's type arguments, so
//! the checker relates *instantiated* types. Named-type structure and
//! constraint solving beyond a declaration's own `extends` clause still arrive
//! with P4.5 (gap plan N4/N6); [`narrowing`] is the bounded, fail-closed half
//! of P4.6 — the type-level filter the shared inference result
//! applies, with the control-flow facts supplied by
//! [`crate::analysis::flow`] — and [`overload`] is the overload/method/
//! constructor slice of P4.5: the candidate-shape model,
//! assignability-filtered ranking and fail-closed reasons the shared inference
//! result and the SDK-surface presentation both apply. [`callable`] is the
//! one call-target verdict: whether a call or `new` site's callee
//! can definitely be used as callable/constructable, or why the bounded model
//! could not prove either.
//!
//! Design properties (task N2 acceptance):
//!
//! - **Interning stability**: every constructor is hash-consed; calling it
//!   twice with structurally equivalent input yields the same [`TyId`].
//! - **Equivalence shares IDs**: canonical forms (sorted object properties,
//!   flattened/deduplicated unions) make structurally equal types share one
//!   [`TyId`] regardless of construction order.
//! - **Error containment**: invalid inputs (non-finite number literals,
//!   malformed bigint literals) and error-contaminated set operations
//!   recover to an interned `Error` type instead of panicking or cascading.
//! - **Total construction**: construction and display are iterative; deeply
//!   nested or very large types cannot overflow the stack.
//!
//! Type identity is structural: parameter names are intentionally not part
//! of a signature (they do not affect ArkTS/TS assignability), so `(a:
//! number) => void` and `(b: number) => void` are the same [`TyId`]. Source
//! positions never enter a [`TyData`]; per the architecture (§3.4) types
//! are looked up through side maps keyed by [`TyId`]-producing queries, and
//! URIs/paths are foreign to this module.

pub mod assignability;
pub mod callable;
pub mod diagnostics;
pub mod display;
pub mod instantiate;
pub mod interner;
mod literal;
pub mod narrowing;
pub mod nominal;
pub mod overload;
pub mod portable;

pub use assignability::{
    ObjectCheck, Verdict, check_object_literal, is_assignable, is_assignable_to_optional_property,
};
pub use callable::{
    CallTargetVerdict, Indeterminate, apparent_primitive, call_verdict, construct_verdict,
};
pub use diagnostics::{
    disabled_by_non_strict_null_checks, type_diagnostics, type_diagnostics_counted,
};
pub use instantiate::instantiate;
pub use interner::TyInterner;
pub(crate) use literal::same_literal_data;
pub use narrowing::{MemberProbe, NarrowBudget, NarrowOp, NarrowReason, TypeofKind};
pub use nominal::{
    DeclOrigin, DeclaredSignature, Degradation, NoNominal, NominalDeclaration, NominalEnv,
    NominalMember, NominalSignature, NominalType,
};
pub use overload::{
    Candidate, CandidateShape, OverloadBudget, OverloadReason, ParamShape, Ranking, first_mismatch,
    rank_shapes, select,
};
pub use portable::{TyNode, TyTable};

/// Opaque, cheap-to-copy handle to an interned type. IDs are only meaningful
/// within the [`TyInterner`] that produced them.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct TyId(u32);

/// The interned shape of a type. Every variant stored by the interner is
/// already canonical; see [`TyInterner`] for the canonicalization rules.
#[derive(Clone, PartialEq, Debug)]
pub enum TyData {
    /// Recovery marker. Sticky in unions/intersections so a single failure
    /// does not fabricate plausible-looking alternatives.
    Error,
    /// The top type (`unknown`). Absorbs unions, is the intersection identity.
    Unknown,
    /// The bottom type (`never`): intersection absorber, union identity.
    Never,
    /// `void`: the result type of functions with no useful return value.
    Void,
    /// `null`.
    Null,
    /// `undefined`.
    Undefined,
    /// `boolean`.
    Boolean,
    /// `number`.
    Number,
    /// `string`.
    String,
    /// `bigint`.
    BigInt,
    /// `symbol`.
    Symbol,
    /// The `object` type: anything non-primitive.
    Object,
    /// `true` / `false`.
    BoolLiteral(bool),
    /// A finite `number` literal (e.g. `1`, `1.5`). `-0.0` normalizes to
    /// `0.0`; NaN/infinity never intern (constructors recover to `Error`).
    NumberLiteral(f64),
    /// A `string` literal (e.g. `'go'`).
    StringLiteral(Box<str>),
    /// A `bigint` literal in canonical decimal form (e.g. `10n`, `-7n`).
    BigIntLiteral(Box<str>),
    /// Canonical union: flattened, deduplicated, sorted by display order.
    /// Never contains `Error`, `Unknown`, nested unions, or `Never`.
    Union(Vec<TyId>),
    /// Canonical intersection: flattened, deduplicated, sorted by display
    /// order. Never contains `Error`, `Never`, nested intersections, or
    /// `Unknown` members.
    Intersection(Vec<TyId>),
    /// `T[]`.
    Array(TyId),
    /// `[T0, T1?, …]` — element order and optionality are significant.
    Tuple(Vec<TupleField>),
    /// `(P0, P1?) => R`; a rest parameter renders as `(...T[]) => R`.
    /// Parameter names are not part of type identity.
    Function(FunctionSig),
    /// `{ name: T; other?: U }` — properties sorted by name. A duplicate name
    /// collapses to the occurrence its context selects: the **last** one for
    /// an expression object literal ([`TyInterner::object_literal`]) and the
    /// **first** one for a type literal or interface body
    /// ([`TyInterner::type_literal`], DevEco/TS rule for both contexts).
    ///
    /// Index-signature members (`[k: string]: number`), in source order. They
    /// are not properties: a read through one is not a named-member claim, and
    /// the relation between two literals ignores them (this stage cannot prove
    /// what a signature admits, so it keeps such relations `Unknown`). They are
    /// carried because the reference **spells** them in a `has no
    /// call/construct signatures` elaboration (`{ [k: string]: number; }`), and
    /// a message this stage cannot spell faithfully must not be published.
    ///
    /// The `bool` is the literal's **openness**. `false` means the property
    /// list is the member set in full: a type literal always is, and an
    /// expression object literal is unless it carries a spread or computed
    /// member ([`TyInterner::open_object_literal`]). `true` means the named
    /// properties are only a lower bound — the source's own properties are
    /// merged in by the reference but not by this stage — so no member may be
    /// called provably absent. Openness is part of the interned
    /// identity because a closed and an open literal with the same named
    /// properties must not collapse to one [`TyId`].
    ///
    /// The last `bool` is **renderability**: `false` means the literal writes a
    /// member whose spelling this stage cannot reproduce (a method or accessor
    /// signature, which the reference prints as `m(): void`, and a `readonly`
    /// property, whose modifier is not carried). Every relation still reads the
    /// literal — its properties are real — but no *message* may spell it, so
    /// [`crate::analysis::ty::diagnostics`] suppresses a report that would have
    /// to print it.
    ObjectLiteral(Vec<ObjectProp>, Vec<IndexSignature>, bool, bool),
    /// A named type reference, e.g. `Point` or `Map<string, number>`.
    Reference(TypeReference),
    /// A type parameter, e.g. `T` or `T extends number`.
    TypeParameter(TypeParameter),
}

/// A tuple element.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TupleField {
    pub ty: TyId,
    pub optional: bool,
}

/// A function parameter.
///
/// `optional` covers both source spellings (`?` and a default initializer);
/// `rest` marks a `...` parameter, whose declared type is the *array* type of
/// the arguments it absorbs. Both are part of a signature's identity: `(a?: T)
/// => R` and `(...xs: T[]) => R` are different types, not `(a: T) => R`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FnParam {
    pub ty: TyId,
    pub optional: bool,
    pub rest: bool,
}

/// A function signature.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FunctionSig {
    pub params: Vec<FnParam>,
    pub ret: TyId,
}

/// An object type property.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ObjectProp {
    pub name: Box<str>,
    pub ty: TyId,
    pub optional: bool,
}

/// One index-signature member of an object type literal
/// (`{ [k: string]: number }`).
///
/// `key` is the signature's key type (`string`/`number`/`symbol` in the shapes
/// this stage models) and `value` the type every read through it answers.
///
/// `name` and `readonly` are **presentation**, but they are part of the interned
/// identity ([`super::interner::TyKey::ObjectLiteral`]): the reference prints
/// them in a `has no call/construct signatures` elaboration, so two literals
/// that differ only here must not collapse to one [`TyId`] — the second spelling
/// would otherwise be reported with the first one's text.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct IndexSignature {
    pub name: Box<str>,
    pub key: TyId,
    pub value: TyId,
    pub readonly: bool,
}

/// A named type reference with generic arguments.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct TypeReference {
    pub path: Box<str>,
    pub args: Vec<TyId>,
}

/// A type parameter with an optional constraint.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct TypeParameter {
    pub name: Box<str>,
    pub constraint: Option<TyId>,
}

/// Whether `ty` is, or contains as a union member, `undefined`.
///
/// The one reading of "this type admits `undefined`" the analysis layers share:
/// inference's parameter-typing rule (an optional parameter's declared type, and
/// a default initializer that keeps the union alive) and the checker's
/// possibly-undefined return both ask it. A non-union `undefined` counts, a
/// union counts through one of its members, and `unknown` does **not** (it is
/// the top type and the inference sentinel at once, and no rule may read
/// `undefined` out of it).
pub fn includes_undefined(types: &TyInterner, ty: TyId) -> bool {
    types.with_data(ty, |data| match data {
        TyData::Undefined => true,
        TyData::Union(members) => members
            .iter()
            .any(|member| includes_undefined(types, *member)),
        _ => false,
    })
}

/// Whether `ty` is, or contains as a union member, `null` or `undefined`.
pub fn includes_nullish(types: &TyInterner, ty: TyId) -> bool {
    types.with_data(ty, |data| match data {
        TyData::Null | TyData::Undefined => true,
        TyData::Union(members) => members
            .iter()
            .any(|member| includes_nullish(types, *member)),
        _ => false,
    })
}

/// `ty` with every `undefined` member removed: the reference drops exactly
/// `undefined` (never `null`) from a defaulted parameter's type. `never` when
/// nothing is left, and a bare `undefined` collapses to `never`; a type that
/// does not carry `undefined` is returned unchanged (including the `unknown`
/// sentinel of an unannotated parameter, which [`includes_undefined`]
/// deliberately refuses to read as `undefined`).
pub fn without_undefined(types: &TyInterner, ty: TyId) -> TyId {
    without_members(types, ty, false)
}

/// [`without_undefined`] plus `null`: the type the reference prints as the
/// target of a failed *assignment* when the assigned value is not nullish.
pub fn without_nullish(types: &TyInterner, ty: TyId) -> TyId {
    without_members(types, ty, true)
}

fn without_members(types: &TyInterner, ty: TyId, remove_null: bool) -> TyId {
    let dropped = |candidate: TyId| {
        types.with_data(candidate, |data| match data {
            TyData::Undefined => true,
            TyData::Null => remove_null,
            _ => false,
        })
    };
    let members = types.with_data(ty, |data| match data {
        TyData::Union(members) => Some(members.clone()),
        _ => None,
    });
    match members {
        Some(members) => types.union(
            members
                .iter()
                .copied()
                .filter(|member| !dropped(*member))
                .collect(),
        ),
        None => {
            if dropped(ty) {
                types.never()
            } else {
                ty
            }
        }
    }
}
