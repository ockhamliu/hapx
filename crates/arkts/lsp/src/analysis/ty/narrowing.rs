//! Bounded, fail-closed narrowing of interned types (, the
//! narrowing slice of parent 's `P4.6`).
//!
//! This module owns the **type half** of flow-sensitive narrowing: given a
//! type and one abstract flow fact (`typeof`, a `null`/`undefined` comparison,
//! truthiness, a literal equality, `instanceof`, or a discriminant property
//! comparison), it answers the narrowed type or a **reason** it refused to
//! narrow. It has no knowledge of HIR, scopes or files — the control-flow half
//! (which facts hold at which statement, and which binding they concern) lives
//! in [`crate::analysis::flow`], and their application to a def's lexical
//! environment lives in [`crate::analysis::infer`]. Keeping the two apart is
//! the dependency rule: this module depends on the interned type core alone,
//! so hover, completion, signature help and diagnostics can only ever see a
//! narrowed type through the one shared inference result.
//!
//! # The model and its bounds
//!
//! Narrowing is **one level deep**. A union is filtered member by member; a
//! non-union is a one-member scan. The only structure a discriminant fact may
//! look through is a single property of a member, read through a
//! [`MemberProbe`] — a named reference is never expanded by this module, so a
//! recursive (cyclic) named type cannot be traversed and cannot recurse. That
//! is why the bound that is actually reachable is the **member budget**
//! ([`NarrowBudget`]), and why a cycle anywhere upstream is answered by
//! inference's own cycle guard as a recovery sentinel, which this module then
//! refuses to narrow ([`NarrowReason::UnknownBase`]/[`ErrorBase`]).
//!
//! # Fail closed
//!
//! Every path that cannot decide returns `Err(reason)` and the caller keeps
//! the un-narrowed type:
//!
//! * `unknown` and `error` bases never narrow — a narrowed type built on a
//!   recovery sentinel would be a fabrication, not an observation;
//! * a type parameter or an intersection (an advanced/conditional shape this
//!   stage does not model) never narrows;
//! * a discriminant whose member shape is unknown never narrows;
//! * exceeding the member budget abandons the whole request rather than
//!   returning a partial filter, so a truncated scan can never look like a
//!   complete one.
//!
//! The reasons are data ([`NarrowReason::reason`]); the caller records them in
//! the shared inference result's ledger, which is what makes the give-ups
//! observable instead of silent.

use super::{TyData, TyId, TyInterner, same_literal_data};

/// Why a narrowing request was refused. Recorded by the caller's ledger.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NarrowReason {
    /// The base is the `unknown` recovery sentinel.
    UnknownBase,
    /// The base is the `error` recovery sentinel.
    ErrorBase,
    /// The base is a shape this bounded model does not narrow (a type
    /// parameter, an intersection, an unrecognized reference shape).
    UnsupportedShape,
    /// The fact does not select any of the base's members, so the type is
    /// unchanged. Not a failure: an observation that the fact was vacuous here.
    NoOverlap,
    /// The member budget was exhausted before the scan finished.
    BudgetExhausted,
}

impl NarrowReason {
    /// The stable, machine-matchable word the ledger records.
    pub fn reason(self) -> &'static str {
        match self {
            NarrowReason::UnknownBase => "unknown-base",
            NarrowReason::ErrorBase => "error-base",
            NarrowReason::UnsupportedShape => "unsupported-shape",
            NarrowReason::NoOverlap => "no-overlap",
            NarrowReason::BudgetExhausted => "budget-exhausted",
        }
    }
}

/// The `typeof` result a fact tests, restricted to the strings this model
/// understands. An unrecognized string produces no fact at all (see
/// [`TypeofKind::parse`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TypeofKind {
    String,
    Number,
    Boolean,
    BigInt,
    Symbol,
    Object,
    Function,
    Undefined,
}

impl TypeofKind {
    /// The kind a `typeof` string literal denotes, or `None` for a spelling
    /// that is not a runtime `typeof` result.
    pub fn parse(text: &str) -> Option<TypeofKind> {
        match text {
            "string" => Some(TypeofKind::String),
            "number" => Some(TypeofKind::Number),
            "boolean" => Some(TypeofKind::Boolean),
            "bigint" => Some(TypeofKind::BigInt),
            "symbol" => Some(TypeofKind::Symbol),
            "object" => Some(TypeofKind::Object),
            "function" => Some(TypeofKind::Function),
            "undefined" => Some(TypeofKind::Undefined),
            _ => None,
        }
    }
}

/// One narrowing operation — the type-level reading of a single flow fact.
#[derive(Clone, Copy)]
pub enum NarrowOp<'a> {
    /// `x` is (or is not) truthy.
    Truthy(bool),
    /// `typeof x` is (or is not) `kind`.
    Typeof { kind: TypeofKind, positive: bool },
    /// `x` is (or is not) `null`; `loose` marks `== null`, which also matches
    /// `undefined` (strict-null-checks alignment).
    Null { positive: bool, loose: bool },
    /// `x` is (or is not) `undefined`; `loose` marks `== undefined`.
    Undefined { positive: bool, loose: bool },
    /// `x` is (or is not) exactly the literal type.
    Literal { literal: TyId, positive: bool },
    /// `x` is (or is not) an instance of the class reference.
    InstanceOf { class: TyId, positive: bool },
    /// The discriminant property `prop` of `x` is (or is not) the literal.
    Property {
        prop: &'a str,
        literal: TyId,
        positive: bool,
    },
}

/// The seam through which a discriminant fact reads one member of a receiver.
///
/// `None` means **the member shape is not known** and the narrowing must be
/// refused; it never means "the member is absent". A known object literal
/// answers `Some(undefined)` for a property it does not carry, which is the
/// structural fact a discriminant filter needs.
pub trait MemberProbe {
    fn member(&self, types: &TyInterner, receiver: TyId, name: &str) -> Option<TyId>;
}

/// A probe for every caller that has no member source: always refuses.
pub struct NoMembers;

impl MemberProbe for NoMembers {
    fn member(&self, _types: &TyInterner, _receiver: TyId, _name: &str) -> Option<TyId> {
        None
    }
}

/// The explicit member budget of one narrowing request. Every union member
/// visited (including the members `overlap` descends into) spends one unit;
/// exhausting the budget abandons the request.
#[derive(Clone, Copy, Debug)]
pub struct NarrowBudget {
    remaining: usize,
}

impl NarrowBudget {
    /// The default per-request budget. A real union is a handful of members;
    /// 64 leaves room for a discriminant property that is itself a union while
    /// still bounding a pathological input.
    pub const DEFAULT: usize = 64;

    pub fn new(limit: usize) -> NarrowBudget {
        NarrowBudget { remaining: limit }
    }

    fn spend(&mut self) -> bool {
        if self.remaining == 0 {
            return false;
        }
        self.remaining -= 1;
        true
    }
}

/// Narrow `base` by `op`. `Ok` is a strictly narrower type; `Err` is a refusal
/// with the reason the caller records.
pub fn narrow(
    types: &TyInterner,
    base: TyId,
    op: NarrowOp<'_>,
    budget: &mut NarrowBudget,
    probe: &dyn MemberProbe,
) -> Result<TyId, NarrowReason> {
    if let Some(reason) = types.with_data(base, |data| match data {
        TyData::Unknown => Some(NarrowReason::UnknownBase),
        TyData::Error => Some(NarrowReason::ErrorBase),
        TyData::TypeParameter(_) | TyData::Intersection(_) => Some(NarrowReason::UnsupportedShape),
        _ => None,
    }) {
        return Err(reason);
    }
    let members = union_members(types, base).unwrap_or_else(|| vec![base]);
    let mut kept = Vec::with_capacity(members.len());
    for member in members {
        if !budget.spend() {
            return Err(NarrowReason::BudgetExhausted);
        }
        match keep(types, member, op, budget, probe)? {
            Keep::Yes => kept.push(member),
            Keep::No => {}
            Keep::Unknown => return Err(NarrowReason::UnsupportedShape),
        }
    }
    let narrowed = types.union(kept);
    if narrowed == base {
        Err(NarrowReason::NoOverlap)
    } else {
        Ok(narrowed)
    }
}

/// A short-circuiting binary operator, whose result type is one side of its
/// **left** operand plus — only when the right operand can run at all — the
/// right operand itself.
///
/// The reference does not type `a && b`, `a || b` and `a ?? b` as the plain
/// union of their operands, and the fact it applies is *not* the
/// same one a condition narrows with: a condition keeps `string` as `string`
/// under falsiness (`if (!v) { … }` reads `v: string`), while the falsy half of
/// `v && 0` is the empty string — `declare const v: string; const n = v && 0;`
/// is `"" | 0` where `declare const v: number; … v || 0` is `number`. So this
/// is its own reading of the same interned core rather than a call into
/// [`narrow`]; the two must not drift, which is why both live in this module.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ShortCircuit {
    /// `a && b`: `a`'s **falsy** part, plus `b` when `a` can be truthy.
    And,
    /// `a || b`: `a`'s **truthy** part, plus `b` when `a` can be falsy.
    Or,
    /// `a ?? b`: `a`'s **non-nullish** part, plus `b` when `a` can be nullish.
    Nullish,
}

/// One short-circuiting operator's answer for its left operand.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ShortCircuitTy {
    /// The left operand's members the operator keeps.
    pub head: TyId,
    /// Whether the right operand's type belongs to the result at all. The
    /// reference drops it when no value of the left operand reaches it: `true
    /// ?? x` is `true`, `true || x` is `true`, `'' | undefined || x` is
    /// `'' | undefined`, and `never` op `x` is `never`.
    pub tail: bool,
}

/// One member's contribution to [`ShortCircuitTy::head`], before the
/// replacement literals are interned (the fact is read under a borrow of the
/// arena, so the interning happens after it is released).
#[derive(Clone, Copy, PartialEq, Debug)]
enum MemberStep {
    /// The operator's fact selects this member as it stands.
    Keep(TyId),
    /// The operator's fact rejects this member.
    Drop,
    /// The fact keeps the member but types it as the primitive's distinguished
    /// literal: `boolean` is `false` on the `&&` side and `true` on the `||`
    /// side.
    Bool(bool),
    Number(f64),
    EmptyString,
    ZeroBigInt,
}

/// Read a short-circuiting operator's left operand.
///
/// Fail closed: a member whose shape is undecidable (the recovery sentinel,
/// `unknown`, a type parameter, an intersection) is kept in **both** answers,
/// so an unmodelled operand can only widen the result — it can never drop a
/// member or a reachable right operand. `never` is the one base that answers
/// `never` with no tail: the reference types `never && x`, `never || x` and
/// `never ?? x` as `never`, because no value of the left operand exists.
///
/// Unlike [`narrow`] an answer equal to `base` is a **success**: `head` may be
/// exactly the operand, and that is what the caller unions the right operand
/// with.
pub fn short_circuit_ty(
    types: &TyInterner,
    base: TyId,
    op: ShortCircuit,
    budget: &mut NarrowBudget,
) -> Result<ShortCircuitTy, NarrowReason> {
    if types.with_data(base, |data| matches!(data, TyData::Never)) {
        return Ok(ShortCircuitTy {
            head: base,
            tail: false,
        });
    }
    let members = union_members(types, base).unwrap_or_else(|| vec![base]);
    let mut steps = Vec::with_capacity(members.len());
    let mut tail = false;
    for member in members {
        if !budget.spend() {
            return Err(NarrowReason::BudgetExhausted);
        }
        steps.push(operator_head(types, member, op));
        tail |= operator_tail(types, member, op);
    }
    let mut kept = Vec::with_capacity(steps.len());
    for step in steps {
        match step {
            MemberStep::Drop => {}
            MemberStep::Keep(member) => kept.push(member),
            MemberStep::Bool(value) => kept.push(types.bool_literal(value)),
            MemberStep::Number(value) => kept.push(types.number_literal(value)),
            MemberStep::EmptyString => kept.push(types.string_literal("")),
            MemberStep::ZeroBigInt => kept.push(types.bigint_literal("0")),
        }
    }
    Ok(ShortCircuitTy {
        head: types.union(kept),
        tail,
    })
}

/// The member a short-circuiting operator keeps, measured against the DevEco
/// 26.0.0.851 checker (see `tests/analysis/flow_narrowing.rs` for the anchors):
/// the two truthiness halves of `&&`/`||` and the non-nullish half of `??`.
fn operator_head(types: &TyInterner, member: TyId, op: ShortCircuit) -> MemberStep {
    types.with_data(member, |data| match op {
        ShortCircuit::Nullish => match data {
            TyData::Null | TyData::Undefined | TyData::Void | TyData::Never => MemberStep::Drop,
            _ => MemberStep::Keep(member),
        },
        ShortCircuit::And => match data {
            TyData::Never => MemberStep::Drop,
            TyData::Null | TyData::Undefined | TyData::Void => MemberStep::Keep(member),
            TyData::BoolLiteral(false) => MemberStep::Keep(member),
            TyData::BoolLiteral(true) => MemberStep::Drop,
            TyData::Boolean => MemberStep::Bool(false),
            TyData::Number => MemberStep::Number(0.0),
            TyData::NumberLiteral(value) if *value == 0.0 => MemberStep::Keep(member),
            TyData::NumberLiteral(_) => MemberStep::Drop,
            TyData::String => MemberStep::EmptyString,
            TyData::StringLiteral(text) if text.is_empty() => MemberStep::Keep(member),
            TyData::StringLiteral(_) => MemberStep::Drop,
            TyData::BigInt => MemberStep::ZeroBigInt,
            TyData::BigIntLiteral(digits) if is_zero_bigint(digits) => MemberStep::Keep(member),
            TyData::BigIntLiteral(_) => MemberStep::Drop,
            // A structural shape — and `symbol` — is always truthy in the
            // reference's reading, so the falsy half drops it entirely.
            TyData::Symbol
            | TyData::Object
            | TyData::ObjectLiteral(..)
            | TyData::Array(_)
            | TyData::Tuple(_)
            | TyData::Function(_)
            | TyData::Reference(_) => MemberStep::Drop,
            // Undecidable shapes are kept: fail closed.
            TyData::Unknown
            | TyData::Error
            | TyData::TypeParameter(_)
            | TyData::Intersection(_)
            | TyData::Union(_) => MemberStep::Keep(member),
        },
        ShortCircuit::Or => match data {
            TyData::Never | TyData::Null | TyData::Undefined | TyData::Void => MemberStep::Drop,
            TyData::BoolLiteral(true) => MemberStep::Keep(member),
            TyData::BoolLiteral(false) => MemberStep::Drop,
            TyData::Boolean => MemberStep::Bool(true),
            TyData::Number | TyData::String | TyData::BigInt => MemberStep::Keep(member),
            TyData::NumberLiteral(value) if *value != 0.0 => MemberStep::Keep(member),
            TyData::NumberLiteral(_) => MemberStep::Drop,
            TyData::StringLiteral(text) if !text.is_empty() => MemberStep::Keep(member),
            TyData::StringLiteral(_) => MemberStep::Drop,
            TyData::BigIntLiteral(digits) if !is_zero_bigint(digits) => MemberStep::Keep(member),
            TyData::BigIntLiteral(_) => MemberStep::Drop,
            TyData::Symbol
            | TyData::Object
            | TyData::ObjectLiteral(..)
            | TyData::Array(_)
            | TyData::Tuple(_)
            | TyData::Function(_)
            | TyData::Reference(_) => MemberStep::Keep(member),
            TyData::Unknown
            | TyData::Error
            | TyData::TypeParameter(_)
            | TyData::Intersection(_)
            | TyData::Union(_) => MemberStep::Keep(member),
        },
    })
}

/// Whether the right operand of a short-circuiting operator runs for at least
/// one value of this member: the reference drops the right operand's type when
/// none does. The mirror of [`operator_head`], and the reason
/// `'' | undefined || x` is `'' | undefined` while `string || x` is
/// `string | typeof x`.
fn operator_tail(types: &TyInterner, member: TyId, op: ShortCircuit) -> bool {
    types.with_data(member, |data| match op {
        // A member that can be null is a member the right operand runs for.
        ShortCircuit::Nullish => match data {
            TyData::Null | TyData::Undefined | TyData::Void => true,
            TyData::Never => false,
            // `unknown` (and the recovery sentinel) admits `null`/`undefined`;
            // keeping the right operand is the fail-closed direction.
            TyData::Unknown
            | TyData::Error
            | TyData::TypeParameter(_)
            | TyData::Intersection(_) => true,
            _ => false,
        },
        ShortCircuit::And => match data {
            TyData::Never | TyData::Null | TyData::Undefined | TyData::Void => false,
            TyData::BoolLiteral(value) => *value,
            TyData::NumberLiteral(value) => *value != 0.0,
            TyData::StringLiteral(text) => !text.is_empty(),
            TyData::BigIntLiteral(digits) => !is_zero_bigint(digits),
            _ => true,
        },
        ShortCircuit::Or => match data {
            TyData::Never => false,
            TyData::Null | TyData::Undefined | TyData::Void => true,
            TyData::BoolLiteral(value) => !*value,
            TyData::NumberLiteral(value) => *value == 0.0,
            TyData::StringLiteral(text) => text.is_empty(),
            TyData::BigIntLiteral(digits) => is_zero_bigint(digits),
            TyData::Symbol
            | TyData::Object
            | TyData::ObjectLiteral(..)
            | TyData::Array(_)
            | TyData::Tuple(_)
            | TyData::Function(_)
            | TyData::Reference(_) => false,
            _ => true,
        },
    })
}

/// Whether one member survives a fact.
enum Keep {
    Yes,
    No,
    /// The member's shape is not known well enough to decide.
    Unknown,
}

fn keep(
    types: &TyInterner,
    member: TyId,
    op: NarrowOp<'_>,
    budget: &mut NarrowBudget,
    probe: &dyn MemberProbe,
) -> Result<Keep, NarrowReason> {
    let verdict = match op {
        NarrowOp::Truthy(positive) => {
            let keep = if positive {
                can_be_truthy(types, member)
            } else {
                can_be_falsy(types, member)
            };
            if keep { Keep::Yes } else { Keep::No }
        }
        NarrowOp::Typeof { kind, positive } => match typeof_kinds(types, member) {
            Some(kinds) => {
                let matches = if positive {
                    kinds.contains(&kind)
                } else {
                    kinds.iter().any(|candidate| *candidate != kind)
                };
                if matches { Keep::Yes } else { Keep::No }
            }
            None => Keep::Unknown,
        },
        NarrowOp::Null { positive, loose } => {
            // A single member is either nullish or not; `==` additionally
            // treats `undefined` as matching. So "can be nullish" and "always
            // nullish" coincide here and the two polarities are complements.
            let nullish = is_null(types, member) || (loose && is_undefined(types, member));
            if positive == nullish {
                Keep::Yes
            } else {
                Keep::No
            }
        }
        NarrowOp::Undefined { positive, loose } => {
            let undefinedish = is_undefined(types, member) || (loose && is_null(types, member));
            if positive == undefinedish {
                Keep::Yes
            } else {
                Keep::No
            }
        }
        NarrowOp::Literal { literal, positive } => {
            if positive {
                if overlap(types, member, literal, budget)? {
                    Keep::Yes
                } else {
                    Keep::No
                }
            } else if must_equal(types, member, literal, budget)? {
                Keep::No
            } else {
                Keep::Yes
            }
        }
        NarrowOp::InstanceOf { class, positive } => {
            let Some(class_path) = reference_path(types, class) else {
                return Ok(Keep::Unknown);
            };
            let matches = reference_path(types, member).is_some_and(|path| path == class_path);
            if matches == positive {
                Keep::Yes
            } else {
                Keep::No
            }
        }
        NarrowOp::Property {
            prop,
            literal,
            positive,
        } => match probe.member(types, member, prop) {
            None => Keep::Unknown,
            Some(property) => {
                if positive {
                    if overlap(types, property, literal, budget)? {
                        Keep::Yes
                    } else {
                        Keep::No
                    }
                } else if must_equal(types, property, literal, budget)? {
                    Keep::No
                } else {
                    Keep::Yes
                }
            }
        },
    };
    Ok(verdict)
}

/// The members of a union, or `None` when `ty` is not a union.
fn union_members(types: &TyInterner, ty: TyId) -> Option<Vec<TyId>> {
    types.with_data(ty, |data| match data {
        TyData::Union(members) => Some(members.clone()),
        _ => None,
    })
}

/// Whether two types can share a value. Conservative on an undecidable shape
/// (a type parameter, an unrecognized sentinel) so the fact keeps the member.
fn overlap(
    types: &TyInterner,
    a: TyId,
    b: TyId,
    budget: &mut NarrowBudget,
) -> Result<bool, NarrowReason> {
    if !budget.spend() {
        return Err(NarrowReason::BudgetExhausted);
    }
    if let Some(members) = union_members(types, a) {
        for member in members {
            if overlap(types, member, b, budget)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    if let Some(members) = union_members(types, b) {
        for member in members {
            if overlap(types, a, member, budget)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    let verdict = types.with_data2(a, b, scalar_overlap);
    Ok(verdict)
}

/// Whether two non-union shapes can hold a common value. Two **distinct**
/// literals of one primitive are disjoint — `'a'` and `'b'` never overlap —
/// while a literal overlaps the primitive it belongs to. Categories that
/// differ never overlap; an undecidable shape (a type parameter, an
/// intersection) may overlap anything, so it is kept rather than dropped on a
/// guess.
///
/// The literal half is the shared identity in
/// [`crate::analysis::ty::same_literal_data`]: equal literals overlap, and two
/// literals of one primitive that are *not* equal are disjoint. Only then does
/// the category comparison widen a literal to the primitive it belongs to.
fn scalar_overlap(a: &TyData, b: &TyData) -> bool {
    if same_literal_data(a, b) {
        return true;
    }
    match (a, b) {
        (TyData::StringLiteral(_), TyData::StringLiteral(_))
        | (TyData::NumberLiteral(_), TyData::NumberLiteral(_))
        | (TyData::BoolLiteral(_), TyData::BoolLiteral(_))
        | (TyData::BigIntLiteral(_), TyData::BigIntLiteral(_)) => false,
        (a, b) => match (scalar_kind(a), scalar_kind(b)) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        },
    }
}

/// Whether `a` is *exactly* `literal` (or, for a union, all of its members
/// are). The scalar comparison is the shared literal identity in
/// [`crate::analysis::ty::same_literal_data`], so this rule and the `switch`
/// guard-coverage reading cannot drift apart.
fn must_equal(
    types: &TyInterner,
    a: TyId,
    literal: TyId,
    budget: &mut NarrowBudget,
) -> Result<bool, NarrowReason> {
    if !budget.spend() {
        return Err(NarrowReason::BudgetExhausted);
    }
    if let Some(members) = union_members(types, a) {
        let empty = members.is_empty();
        for member in members {
            if !must_equal(types, member, literal, budget)? {
                return Ok(false);
            }
        }
        return Ok(!empty);
    }
    let verdict = types.with_data2(a, literal, same_literal_data);
    Ok(verdict)
}

/// The `typeof` kinds a member can produce, or `None` when the member's shape
/// is not known well enough to enumerate them.
fn typeof_kinds(types: &TyInterner, member: TyId) -> Option<Vec<TypeofKind>> {
    types.with_data(member, |data| match data {
        TyData::String | TyData::StringLiteral(_) => Some(vec![TypeofKind::String]),
        TyData::Number | TyData::NumberLiteral(_) => Some(vec![TypeofKind::Number]),
        TyData::Boolean | TyData::BoolLiteral(_) => Some(vec![TypeofKind::Boolean]),
        TyData::BigInt | TyData::BigIntLiteral(_) => Some(vec![TypeofKind::BigInt]),
        TyData::Symbol => Some(vec![TypeofKind::Symbol]),
        TyData::Null => Some(vec![TypeofKind::Object]),
        TyData::Object
        | TyData::ObjectLiteral(..)
        | TyData::Array(_)
        | TyData::Tuple(_)
        | TyData::Reference(_) => Some(vec![TypeofKind::Object]),
        TyData::Function(_) => Some(vec![TypeofKind::Function]),
        TyData::Undefined | TyData::Void => Some(vec![TypeofKind::Undefined]),
        TyData::Never => Some(Vec::new()),
        TyData::Unknown | TyData::Error | TyData::TypeParameter(_) | TyData::Intersection(_) => {
            None
        }
        TyData::Union(_) => None,
    })
}

/// The scalar category an overlap test compares. `None` is an undecidable or
/// structural shape, which [`overlap`] keeps.
fn scalar_kind(data: &TyData) -> Option<Scalar> {
    match data {
        TyData::String | TyData::StringLiteral(_) => Some(Scalar::String),
        TyData::Number | TyData::NumberLiteral(_) => Some(Scalar::Number),
        TyData::Boolean | TyData::BoolLiteral(_) => Some(Scalar::Boolean),
        TyData::BigInt | TyData::BigIntLiteral(_) => Some(Scalar::BigInt),
        TyData::Symbol => Some(Scalar::Symbol),
        TyData::Null => Some(Scalar::Null),
        TyData::Undefined | TyData::Void => Some(Scalar::Undefined),
        TyData::Object
        | TyData::ObjectLiteral(..)
        | TyData::Array(_)
        | TyData::Tuple(_)
        | TyData::Function(_)
        | TyData::Reference(_) => Some(Scalar::Object),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scalar {
    String,
    Number,
    Boolean,
    BigInt,
    Symbol,
    Null,
    Undefined,
    Object,
}

fn is_null(types: &TyInterner, ty: TyId) -> bool {
    types.with_data(ty, |data| matches!(data, TyData::Null))
}

fn is_undefined(types: &TyInterner, ty: TyId) -> bool {
    types.with_data(ty, |data| matches!(data, TyData::Undefined | TyData::Void))
}

fn reference_path(types: &TyInterner, ty: TyId) -> Option<Box<str>> {
    types.with_data(ty, |data| match data {
        TyData::Reference(reference) => Some(reference.path.clone()),
        _ => None,
    })
}

/// Whether a member can hold a truthy value. `true`/`false` literals and the
/// empty/zero literals are the only falsy shapes the type core can spell.
fn can_be_truthy(types: &TyInterner, member: TyId) -> bool {
    types.with_data(member, |data| match data {
        TyData::Null | TyData::Undefined | TyData::Void | TyData::Never => false,
        TyData::BoolLiteral(value) => *value,
        TyData::NumberLiteral(value) => *value != 0.0,
        TyData::StringLiteral(text) => !text.is_empty(),
        TyData::BigIntLiteral(digits) => !is_zero_bigint(digits),
        _ => true,
    })
}

/// Whether a member can hold a falsy value.
fn can_be_falsy(types: &TyInterner, member: TyId) -> bool {
    types.with_data(member, |data| match data {
        TyData::Null | TyData::Undefined | TyData::Void | TyData::Never => true,
        TyData::BoolLiteral(value) => !*value,
        TyData::NumberLiteral(value) => *value == 0.0,
        TyData::StringLiteral(text) => text.is_empty(),
        TyData::BigIntLiteral(digits) => is_zero_bigint(digits),
        // A structural shape is always truthy in the type core's reading, the
        // same simplification the reference's freshness rules avoid modeling.
        TyData::Object
        | TyData::ObjectLiteral(..)
        | TyData::Array(_)
        | TyData::Tuple(_)
        | TyData::Function(_)
        | TyData::Reference(_)
        | TyData::Symbol => false,
        // Undecidable shapes may be either: never let truthiness drop them.
        TyData::Unknown
        | TyData::Error
        | TyData::TypeParameter(_)
        | TyData::Intersection(_)
        | TyData::Union(_) => true,
        TyData::Boolean | TyData::Number | TyData::String | TyData::BigInt => true,
    })
}

fn is_zero_bigint(digits: &str) -> bool {
    digits.chars().all(|digit| digit == '0')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::ty::TyInterner;

    fn literal_union(types: &TyInterner, values: &[&str]) -> TyId {
        types.union(
            values
                .iter()
                .map(|value| types.string_literal(value))
                .collect(),
        )
    }

    #[test]
    fn typeof_selects_and_drops_union_members() {
        let types = TyInterner::new();
        let base = types.union(vec![types.string(), types.number(), types.null()]);
        let mut budget = NarrowBudget::new(NarrowBudget::DEFAULT);
        let positive = narrow(
            &types,
            base,
            NarrowOp::Typeof {
                kind: TypeofKind::String,
                positive: true,
            },
            &mut budget,
            &NoMembers,
        )
        .expect("string survives");
        assert_eq!(types.display(positive), types.display(types.string()));
        let mut budget = NarrowBudget::new(NarrowBudget::DEFAULT);
        let negative = narrow(
            &types,
            base,
            NarrowOp::Typeof {
                kind: TypeofKind::String,
                positive: false,
            },
            &mut budget,
            &NoMembers,
        )
        .expect("the rest survives");
        assert_eq!(
            types.display(negative),
            types.display(types.union(vec![types.number(), types.null()]))
        );
    }

    #[test]
    fn sentinels_and_unmodeled_shapes_refuse() {
        let types = TyInterner::new();
        let mut budget = NarrowBudget::new(NarrowBudget::DEFAULT);
        assert_eq!(
            narrow(
                &types,
                types.unknown(),
                NarrowOp::Truthy(true),
                &mut budget,
                &NoMembers
            ),
            Err(NarrowReason::UnknownBase)
        );
        let mut budget = NarrowBudget::new(NarrowBudget::DEFAULT);
        assert_eq!(
            narrow(
                &types,
                types.error(),
                NarrowOp::Truthy(true),
                &mut budget,
                &NoMembers
            ),
            Err(NarrowReason::ErrorBase)
        );
        let mut budget = NarrowBudget::new(NarrowBudget::DEFAULT);
        let parameter = types.type_parameter("T", None);
        assert_eq!(
            narrow(
                &types,
                parameter,
                NarrowOp::Truthy(true),
                &mut budget,
                &NoMembers
            ),
            Err(NarrowReason::UnsupportedShape)
        );
    }

    #[test]
    fn a_vacuous_fact_narrows_to_never_and_a_no_op_reports_no_overlap() {
        let types = TyInterner::new();
        // A fact no member satisfies selects nothing: the narrowed type is
        // `never` (the branch is unreachable in the reference too).
        let mut budget = NarrowBudget::new(NarrowBudget::DEFAULT);
        let never = narrow(
            &types,
            types.string(),
            NarrowOp::Typeof {
                kind: TypeofKind::Number,
                positive: true,
            },
            &mut budget,
            &NoMembers,
        )
        .expect("a vacuous fact narrows to never");
        assert_eq!(types.display(never), types.display(types.never()));
        // A fact the type already satisfies leaves it unchanged.
        let mut budget = NarrowBudget::new(NarrowBudget::DEFAULT);
        assert_eq!(
            narrow(
                &types,
                types.string(),
                NarrowOp::Typeof {
                    kind: TypeofKind::String,
                    positive: true,
                },
                &mut budget,
                &NoMembers
            ),
            Err(NarrowReason::NoOverlap)
        );
    }

    #[test]
    fn the_member_budget_is_explicit_and_abandons_the_scan() {
        let types = TyInterner::new();
        let base = literal_union(&types, &["a", "b", "c"]);
        let mut budget = NarrowBudget::new(2);
        assert_eq!(
            narrow(
                &types,
                base,
                NarrowOp::Typeof {
                    kind: TypeofKind::String,
                    positive: true,
                },
                &mut budget,
                &NoMembers
            ),
            Err(NarrowReason::BudgetExhausted)
        );
    }

    #[test]
    fn truthiness_keeps_only_the_falsy_literals_on_negation() {
        let types = TyInterner::new();
        let base = types.union(vec![
            types.string_literal(""),
            types.string_literal("x"),
            types.undefined(),
        ]);
        let mut budget = NarrowBudget::new(NarrowBudget::DEFAULT);
        let falsy = narrow(
            &types,
            base,
            NarrowOp::Truthy(false),
            &mut budget,
            &NoMembers,
        )
        .expect("the empty string and undefined survive");
        assert_eq!(
            types.display(falsy),
            types.display(types.union(vec![types.string_literal(""), types.undefined()]))
        );
    }
}
