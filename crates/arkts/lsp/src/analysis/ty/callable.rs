//! The one call-target verdict: what a **call** or a **`new`**
//! site's callee can definitely be used as.
//!
//! The verdict lives beside the type core because it is a property of the
//! callee's *type*: the shared inference query computes it once per call/`new`
//! expression and records it in [`InferenceResult::call_targets`], and the type
//! stage reads that record instead of classifying the callee again. Nothing
//! here parses, reads a file or selects an overload signature — a call's
//! *signature* is the shared overload query's answer
//! ([`super::overload::select`], recorded beside this verdict).
//!
//! [`InferenceResult::call_targets`]: crate::analysis::infer::InferenceResult
//!
//! # The definite answers and the undecided one
//!
//! A call target is [`CallTargetVerdict::Callable`] or
//! [`CallTargetVerdict::NotCallable`]; a `new` target is
//! [`CallTargetVerdict::Constructable`] or
//! [`CallTargetVerdict::NotConstructable`]; everything this bounded model
//! cannot prove is [`CallTargetVerdict::Indeterminate`] with a recorded reason.
//! A consumer may publish a diagnostic only on a definite answer, and the
//! undecided variant is data rather than `None`, so the ledger of *why* a
//! target stayed silent is queryable.
//!
//! # Reference evidence
//!
//! The classification was probed against **vanilla TypeScript 4.9.5**
//! (`strict`, `target: ES2020`), the version the committed oracle was collected
//! with (no DevEco installation is available in this environment):
//!
//! | callee type | `callee()` | `new callee()` |
//! |-------------|-----------|-----------------|
//! | `function` / arrow / method / `() => T` | silent (callable) | **TS 7009** (`noImplicitAny`) |
//! | `number`/`string`/`boolean`/`bigint`/`symbol` (and literals) | 2349 `Type 'Number' …` | 2351 `Type 'Number' …` |
//! | `object` keyword | 2349 `Type '{}' …` | 2351 `Type '{}' …` |
//! | array / tuple / object literal type | 2349 | 2351 |
//! | `void`, `never` | 2349 | 2351 |
//! | class instance `A`, interface `I`, type alias `C`, enum | 2349 | 2351 |
//! | class **value** (`const b = A; b()`) | **2348** ("did you mean `new`?") | silent (constructable) |
//! | interface with a call signature | silent (callable) | 7009 |
//! | `null` / `undefined` | 2721/2722 (strict 18047/18048) | 18047/18048 |
//! | `any` / `unknown` | silent / 18046 | silent / 18046 |
//! | union or intersection | 2349 in one of *three* message shapes | 2351 for a non-function union |
//!
//! ArkUI adds one deliberate exception that vanilla TypeScript cannot show: a
//! **`struct` value** written as its bare declaration name (`Index()`, the
//! component construction syntax inside `build`/`@Builder`) is callable. The
//! inference entry records [`CallTargetVerdict::Callable`] for it instead of the
//! class-value 2348. The exception is limited to the direct
//! declaration name: a **parenthesised** (`(Index)()`) or **aliased**
//! (`const p = Index; p()`) struct keeps the class-value 2348, and an
//! **annotated** binding (`let p: Index`) keeps the instance side's 2349.
//!
//! Three of those rows keep a verdict **indeterminate** instead of guessing the
//! reference's answer:
//!
//! * a **named reference** is one interned type for a class instance, a class
//!   *value* and a callable interface, and the reference answers those with
//!   2349, 2348 and silence (and with 2351 or silence for `new`). This table has
//!   no declaration, so it keeps the reference undecided
//!   ([`Indeterminate::UnresolvedName`]); the classification enters through the
//!   verdict the **inference entry** records, whose nominal half reads the
//!   callee's own declaration (`analysis::infer`'s `CalleeNominal`) — which is
//!   why [`CallTargetVerdict::ValueNotCallable`] has no producer here;
//! * a **function type** is TS 7009 on the `new` side (an `any`-inference
//!   report this stage does not own), so `new` over one is
//!   [`Indeterminate::FunctionAsConstructor`];
//! * a **union or intersection** uses three message shapes whose member order
//!   this repository already records as unreproducible, so the verdict stays
//!   undecided.
//!
//! `null`/`undefined` are [`Indeterminate::Nullish`] for the same reason: the
//! reference answers with the 2721/2722 family, not with 2349/2351.
//!
//! # The declaration facts this table cannot see
//!
//! [`call_verdict`]/[`construct_verdict`] take only interned types, so the named
//! reference rows are answered by the **inference entry** instead: it resolves
//! the callee's declaration and records
//! [`CallTargetVerdict::ValueNotCallable`] (a class value),
//! [`CallTargetVerdict::Callable`] (an ArkUI struct value, the component
//! construction exception),
//! [`CallTargetVerdict::NotCallable`]/[`CallTargetVerdict::NotConstructable`] (an
//! instance, or an interface with neither signature) or the positive answer (a
//! callable/constructable interface) on the site.
//!
//! What still fails closed on that route, each a registered batch miss:
//!
//! * a **parameter** annotated with a class and a **class expression**
//!   (`const C = class {}`) — neither is a declaration this table resolves;
//! * a **type alias** to an object type used as a callee (the call position does
//!   not expand the alias, so the callee stays a named reference);
//! * `new` over a **call-only interface** — the reference's TS 7009 family,
//!   which this stage does not own ([`Indeterminate::FunctionAsConstructor`]);
//! * an **SDK-declared** callee of any kind: the pure stage runs with
//!   [`super::nominal::NoNominal`], so even the declaration file is out of
//!   reach; the SDK half is reachable only through
//!   [`crate::analysis::sdk_surface`]'s seam, which the *query* path uses and
//!   the pure stage does not.
//!
//! # Why a primitive's message is capitalised
//!
//! The reference's elaboration names the **apparent** type: `number` prints as
//! `Number`, `'a'` as `String`, `object` as `{}`. The message renderer owns
//! that spelling ([`crate::analysis::ty::diagnostics`]); the fact that a
//! literal must first widen to its base primitive belongs to this
//! classification, so [`apparent_primitive`] answers only for types whose
//! apparent spelling the renderer can reproduce faithfully.

use super::{TyData, TyId, TyInterner};

/// What one call or `new` site's callee can definitely be used as.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CallTargetVerdict {
    /// The callee type carries a call signature: a call through it is legal as
    /// far as callability goes (argument relations are a separate question).
    Callable,
    /// The callee type carries a construct signature, or the callee's declaration
    /// proves it constructable (a class value this file declares, an interface
    /// with a construct signature), so a `new` through it is legal as far as
    /// constructability goes.
    Constructable,
    /// The callee is a **class value**: the constructor object itself
    /// (`class A {}`, `const b = A`), which the reference answers with TS 2348
    /// ("Value of type 'typeof A' is not callable. Did you mean to include
    /// 'new'?") rather than the 2349 family.
    ///
    /// Only a nominal declaration can produce this verdict: the interned type of
    /// a class value is the same [`super::TyData::Reference`] an instance has,
    /// so [`call_verdict`] itself never answers it. The message names the
    /// **constructor object** (`typeof A`).
    ValueNotCallable,
    /// The callee's **type** is constructable but not callable — an interface
    /// that declares only a construct signature. The reference answers a call
    /// through it with TS 2348 too, but spells the type itself:
    /// `Value of type 'C' is not callable. Did you mean to include 'new'?`
    /// (no `typeof`, because the value is not a constructor object).
    ValueNotCallableType,
    /// The callee type provably has no call signature (reference TS 2349).
    NotCallable,
    /// The callee type provably has no construct signature (reference TS 2351).
    NotConstructable,
    /// The bounded model cannot prove either answer; the reason is recorded so
    /// a consumer can tell "no diagnostic needed" from "gave up".
    Indeterminate(Indeterminate),
}

impl CallTargetVerdict {
    /// Whether the verdict is a definite *not callable* answer — the only
    /// verdict that may publish TS 2349.
    pub fn is_definitely_not_callable(self) -> bool {
        matches!(self, CallTargetVerdict::NotCallable)
    }

    /// Whether the verdict is a definite *not constructable* answer — the only
    /// verdict that may publish TS 2351.
    pub fn is_definitely_not_constructable(self) -> bool {
        matches!(self, CallTargetVerdict::NotConstructable)
    }

    /// Whether the verdict is a **value-not-callable** answer — the 2348 family,
    /// whose spelling depends on which of the two it is.
    pub fn is_value_not_callable(self) -> bool {
        matches!(
            self,
            CallTargetVerdict::ValueNotCallable | CallTargetVerdict::ValueNotCallableType
        )
    }

    /// Whether the 2348 answer is the **class value** one, which spells the
    /// constructor object (`typeof A`).
    pub fn is_value_not_callable_constructor(self) -> bool {
        matches!(self, CallTargetVerdict::ValueNotCallable)
    }

    /// The stable word a trace or a test uses for this verdict.
    pub fn reason(self) -> &'static str {
        match self {
            CallTargetVerdict::Callable => "callable",
            CallTargetVerdict::Constructable => "constructable",
            CallTargetVerdict::ValueNotCallable => "value-not-callable",
            CallTargetVerdict::ValueNotCallableType => "value-not-callable-type",
            CallTargetVerdict::NotCallable => "not-callable",
            CallTargetVerdict::NotConstructable => "not-constructable",
            CallTargetVerdict::Indeterminate(reason) => reason.reason(),
        }
    }
}

/// Why a call target could not be decided.
///
/// Every variant is a *documented* boundary (module docs): each names a shape
/// the reference answers with a code or a message this stage does not own, or
/// with information (a nominal declaration) this inference entry does not have.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Indeterminate {
    /// `unknown`, `any`, or inference's recovery sentinel: nothing is provable
    /// about a shape the model never resolved.
    Recovery,
    /// `null` or `undefined`: the reference reports the 2721/2722 family (and
    /// 18047/18048 in strict mode), not callability.
    Nullish,
    /// A `union`/`intersection`: the reference decides it, but spells the
    /// answer in one of three message shapes over a member order this layout
    /// cannot reproduce.
    Composite,
    /// A named reference or type parameter: class value, class instance and
    /// callable interface are one interned type here, and no nominal
    /// declaration is available to tell them apart.
    UnresolvedName,
    /// A **function type** on the `new` side: the reference reports TS 7009
    /// (implicit `any`) for it, a code outside this batch.
    FunctionAsConstructor,
    /// A **multi-candidate overload group** whose selection refused every
    /// candidate (`no-match`, `ambiguous`, an undecidable relation or an
    /// exhausted budget). The callee is callable/constructable, but the call's
    /// *signature* is not decided: the reference answers a multi-candidate
    /// mismatch with its TS 2769 family ("No overload matches this call"), not
    /// 2345/2554, so this stage must not relate the arguments to the group's
    /// first declaration.
    ///
    /// The verdict stays `Indeterminate` because the **selector** decided
    /// nothing; the diagnostic stage is the one that reads the shared record and
    /// renders the reference's 2769 for the bounded shapes it can prove
    /// (`no-match` with 2–3 arity-viable candidates), and stays silent for the
    /// rest.
    ///
    /// The finer word stays observable in the shared selection record
    /// ([`CallOverload::outcome`](crate::analysis::infer::CallOverload)) and in
    /// the def's overload ledger.
    Overload,
}

impl Indeterminate {
    /// The stable word a trace or a test records.
    pub fn reason(self) -> &'static str {
        match self {
            Indeterminate::Recovery => "recovery",
            Indeterminate::Nullish => "nullish",
            Indeterminate::Composite => "composite",
            Indeterminate::UnresolvedName => "unresolved-name",
            Indeterminate::FunctionAsConstructor => "function-as-constructor",
            Indeterminate::Overload => "overload",
        }
    }
}

/// The call-target verdict for `callee(args)`.
pub fn call_verdict(types: &TyInterner, callee: TyId) -> CallTargetVerdict {
    classify(types, callee, Side::Call)
}

/// The call-target verdict for `new callee(args)`.
pub fn construct_verdict(types: &TyInterner, callee: TyId) -> CallTargetVerdict {
    classify(types, callee, Side::Construct)
}

/// Which side of the verdict a site asks about.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Call,
    Construct,
}

/// What one leaf type can be, before the site's side is applied.
#[derive(Clone, Copy)]
enum Leaf {
    Function,
    NotCallable,
    Undecided(Indeterminate),
}

/// Classify `ty` for `side`.
///
/// The leaf answer is per **type**, so both sides read one table and can never
/// drift: a type this model proves has no call signature also has no construct
/// signature (`void`, `never`, a primitive, `object`, an array, a tuple, an
/// object literal), and a function type is callable but *not* provably
/// constructable (the reference's 7009 gap above).
fn classify(types: &TyInterner, ty: TyId, side: Side) -> CallTargetVerdict {
    match leaf(types, ty) {
        Leaf::Function => match side {
            Side::Call => CallTargetVerdict::Callable,
            Side::Construct => {
                CallTargetVerdict::Indeterminate(Indeterminate::FunctionAsConstructor)
            }
        },
        Leaf::NotCallable => match side {
            Side::Call => CallTargetVerdict::NotCallable,
            Side::Construct => CallTargetVerdict::NotConstructable,
        },
        Leaf::Undecided(reason) => CallTargetVerdict::Indeterminate(reason),
    }
}

/// The leaf classification of one interned type.
///
/// The conservative direction is deliberate: only a type whose *apparent*
/// TS spelling this stage can render faithfully is `NotCallable`, so a
/// published 2349/2351 always carries a message the reference would also
/// print for that type.
fn leaf(types: &TyInterner, ty: TyId) -> Leaf {
    types.with_data(ty, |data| match data {
        // A call signature is exactly what a function type is.
        TyData::Function(_) => Leaf::Function,
        // Recovery sentinels and the top types: nothing provable.
        TyData::Error | TyData::Unknown => Leaf::Undecided(Indeterminate::Recovery),
        // The reference's own nullish-call family (2721/2722, 18047/18048),
        // which is not this batch's rule.
        TyData::Null | TyData::Undefined => Leaf::Undecided(Indeterminate::Nullish),
        // Three possible messages, over a member order this layout records as
        // unreproducible (module docs).
        TyData::Union(_) | TyData::Intersection(_) => Leaf::Undecided(Indeterminate::Composite),
        // One interned type covers a class value, a class instance and a
        // callable interface; the reference answers 2348, 2349 and silence.
        TyData::Reference(_) | TyData::TypeParameter(_) => {
            Leaf::Undecided(Indeterminate::UnresolvedName)
        }
        // `void` and `never` are the reference's own 2349/2351 sources
        // (`declare const v: void; v()` is `Type 'void' has no call
        // signatures.`), and both print through the ordinary display.
        TyData::Void | TyData::Never => Leaf::NotCallable,
        // The `object` keyword prints as `{}` in the reference's message
        // (`crate::analysis::ty::diagnostics`' renderer spells it); the
        // classification itself is exact.
        TyData::Object => Leaf::NotCallable,
        // Arrays, tuples and object-literal types print the way the relation
        // renderer already prints them (`number[]`, `[number]`,
        // `{ a: number; }`), so they need no special spelling.
        TyData::Array(_) | TyData::Tuple(_) | TyData::ObjectLiteral(..) => Leaf::NotCallable,
        // Primitives and their literals: the message widens a literal to its
        // base primitive and capitalises the apparent name (`Number`).
        TyData::Boolean
        | TyData::Number
        | TyData::String
        | TyData::BigInt
        | TyData::Symbol
        | TyData::BoolLiteral(_)
        | TyData::NumberLiteral(_)
        | TyData::StringLiteral(_)
        | TyData::BigIntLiteral(_) => Leaf::NotCallable,
    })
}

/// Whether `ty` is a type the reference renders as its **apparent** primitive
/// name in a `has no call signatures` message: a primitive or a literal of
/// one, which the message widens and capitalises (`1` → `Number`, `'a'` →
/// `String`).
///
/// This is a message-spelling question rather than a verdict one, but it is
/// answered here because the same table decides both: a consumer that had to
/// re-derive "is this a primitive?" could disagree with
/// [`call_verdict`]/[`construct_verdict`] about which types are reportable.
pub fn apparent_primitive(types: &TyInterner, ty: TyId) -> Option<&'static str> {
    types.with_data(ty, |data| match data {
        TyData::Boolean | TyData::BoolLiteral(_) => Some("Boolean"),
        TyData::Number | TyData::NumberLiteral(_) => Some("Number"),
        TyData::String | TyData::StringLiteral(_) => Some("String"),
        TyData::BigInt | TyData::BigIntLiteral(_) => Some("BigInt"),
        TyData::Symbol => Some("Symbol"),
        _ => None,
    })
}
