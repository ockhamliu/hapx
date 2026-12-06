//! The **member-existence verdict**: the one answer to "does the type this
//! receiver denotes have a member spelled `name`?", and the only place "is this
//! member *provably* absent?" is decided.
//!
//! Before this module the question was answered twice, in different
//! vocabularies: [`crate::analysis::infer`] decides it to pick a **display
//! type**, and the editor surfaces of [`crate::features::navigation`] decide
//! which body a receiver denotes. Neither published "this member does not
//! exist", so a typo at a member position stayed silent while the same typo at
//! a name position or a qualified type name (TS 2694,
//! already reported. [`crate::analysis::ty::diagnostics`] turns a
//! [`MemberLookup::DefinitelyMissing`] into TS 2339, and `infer` keeps its
//! display policy on top of the same answer. No consumer may re-derive it.
//!
//! # High confidence, deliberately
//!
//! * [`MemberLookup::Found`] — the member set is known in full and carries the
//!   name.
//! * [`MemberLookup::DefinitelyMissing`] — known in full, name absent. The only
//!   outcome a diagnostic may come from.
//! * [`MemberLookup::Indeterminate`] — everything the layer cannot prove:
//!   silence, never a guess in either direction. [`MEMBER_COVERAGE`] lists what
//!   lands here and why.
//!
//! "Known in full" has exactly one shape today: a **closed expression object
//! literal** (no spread, no computed member), interned as
//! [`TyData::ObjectLiteral`] from the literal's own property list, which
//! carries no heritage and no enumeration bound. Two facts keep the claim
//! honest: the literal also inherits [`OBJECT_PROTOTYPE_MEMBERS`], so those
//! names are removed from the reportable set; and a literal with a spread or
//! computed member is **open**, so every name answers `Indeterminate`
//!
//! # The primitive member surface
//!
//! A primitive receiver (`string`, `number`, `boolean`, `bigint`, `symbol`) and
//! a literal receiver (whose reference *apparent* type is its wrapper) answer
//! the members the wrapper's own pinned `lib.esnext.d.ts` interface declares
//! (`STRING_MEMBERS` and siblings, measured in
//! `tests/analysis/primitive_member_types.rs`). The literal never answers its
//! own identity through a member: `'a'.valueOf()` is `string`, not `'a'`.
//!
//! The table is the **whole** plain-identifier surface of its wrapper, which is
//! what answers existence: a name neither the wrapper nor
//! [`OBJECT_PROTOTYPE_MEMBERS`] declares is provably absent, so `n.length` on
//! `number` is the reference's TS 2339 while `s.length` stays silent. The
//! surface is bounded by the pinned declarations, never by a global scan.
//!
//! That closure is **program-dependent**: a declaration file
//! (`*.d.ets`/`*.d.ts`) or `declare global` that writes `interface String {
//! foo }` is declaration merging, so `s.foo` is legal; a **source**
//! `interface String` is local and adds nothing (the committed DevEco LSP
//! reports 2339 for it, in the same file and across source files).
//! [`crate::analysis::BuiltinAugmentations`] carries the added names and the
//! 2339 publisher suppresses only those.
//!
//! Three deliberate refusals keep the source honest:
//!
//! * a declared member whose type is not modelled (`String#split`,
//!   `String#at`) is `Indeterminate`, never `DefinitelyMissing`;
//! * a modelled method's parameters are not modelled
//!   (`(…args: unknown[]) => R`), so no 2554/2345 is fabricated;
//! * union receivers stay refused: the reference pairs a union with a
//!   per-constituent record this verdict cannot reproduce, so it reports
//!   nothing rather than half a message. A narrowed **single** primitive is not
//!   a union and does report.
//!
//! # What is deliberately not proven (each refusal is silence)
//!
//! * **named types**: `TyData::Reference` reaches its declaration through a
//!   [`NominalEnv`](crate::analysis::ty::NominalEnv), and the checker's own
//!   inference runs on [`Seam::none`](crate::analysis::infer), with no nominal
//!   environment; no model here carries the **static side** (`typeof C`, an
//!   enum's members) a bare-name receiver denotes, and reading an instance list
//!   off a static receiver would accuse `C.m` of not existing. The roadmap
//!   registers the nominal side as this issue's follow-up slice.
//! * **union/intersection receivers** (and a conditional yielding one),
//!   `unknown`/`never`/`void`/`null`/`undefined`/`any`: fail-closed by
//!   A **call or object-method result** is deliberately not on this
//!   list: an inferred object literal is a member set known in full and reports.
//! * **the `object` type's inherited members**: `object` is closed, so a name
//!   outside [`OBJECT_PROTOTYPE_MEMBERS`] is `DefinitelyMissing`; the seven
//!   inherited names stay silence.
//! * **budget-truncated or incomplete surfaces**: refused by construction,
//!   because the only source this verdict reads is a type the interner already
//!   holds in full.

use crate::analysis::ty::{FnParam, TyData, TyId, TyInterner};

/// One outcome of the member-existence question.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MemberLookup {
    /// The receiver's member set is known in full and **carries** the name,
    /// with that member's own type. The read is part of the verdict so the
    /// checker and [`crate::analysis::infer`] walk the same member list rather
    /// than each writing its own.
    Found(TyId),
    /// The receiver's member set is known in full and does **not** carry the
    /// name. The only outcome TS 2339 is answered from.
    DefinitelyMissing,
    /// The receiver's member set cannot be proved complete, or the receiver's
    /// meaning is one this model does not carry: silence in both directions.
    Indeterminate,
}

/// The member names every object inherits from `Object.prototype`, as the
/// pinned reference declares them on the `Object` interface in
/// `lib.es5.d.ts` (probed with the committed compiler `a5edb97f…`, `strict` +
/// `lib.esnext.d.ts`, `26.0.0.821`). An expression object literal's member set
/// is its own properties **plus** these, so a name in this set is never
/// provably absent.
///
/// The set is exactly the `Object` interface's own members. `__proto__`,
/// `__defineGetter__` and the other legacy accessors are **not** on it: the
/// reference reports TS 2339 for `o.__proto__` (probed), so they stay
/// reportable — the earlier review note listing `__proto__` alongside
/// `toString` was mistaken about the reference.
pub const OBJECT_PROTOTYPE_MEMBERS: &[&str] = &[
    "constructor",
    "hasOwnProperty",
    "isPrototypeOf",
    "propertyIsEnumerable",
    "toLocaleString",
    "toString",
    "valueOf",
];

/// One primitive — or **literal** — receiver whose declared member surface this
/// verdict reads.
///
/// The reference's *apparent* type for a literal is its wrapper (`'a'` has
/// `String`'s members, `(1)` has `Number`'s), so both meanings answer one
/// surface; the primitive a member answers with is the wrapper's, never the
/// literal's own.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PrimitiveKind {
    String,
    Number,
    Boolean,
    BigInt,
    Symbol,
}

/// The type a member of a primitive's surface denotes, in the smallest
/// vocabulary the pinned wrapper interfaces need.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PrimitiveValue {
    /// The receiver's own primitive (`String#valueOf`, `Number#valueOf`, …),
    /// which for a literal receiver is the **wrapper** (`'a'.valueOf()` is
    /// `string`, probed).
    Own,
    Number,
    String,
    Boolean,
}

/// One member's shape: a data member, a method whose **result** is the value,
/// or a member the pinned wrapper interface declares whose type leaves the
/// modelled vocabulary.
///
/// The third case is what lets the table be the **whole** declared surface
/// rather than the modelled slice: an `Unmodelled` name is present, so it can
/// never be reported missing, but its type is not written down rather than
/// guessed. See [`PrimitiveKind::member`] for why the parameters are not
/// modelled.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PrimitiveMemberTy {
    Value(PrimitiveValue),
    Method(PrimitiveValue),
    /// Declared by the pinned wrapper interface, present on every receiver of
    /// this kind, with a type this verdict does not model (`String#split`'s
    /// `string[]`, `String#at`'s `string | undefined`, `Symbol#description`'s
    /// `string | undefined`, …). Presence is proved; the type is silence.
    Unmodelled,
}

/// `String`'s own interface members, with the type each denotes
/// (`lib.esnext.d.ts`; every row is measured against the reference in
/// `tests/analysis/primitive_member_types.rs`).
///
/// The list is the **whole** plain-identifier member set the pinned `String`
/// interface declares, not only the modelled slice: `Unmodelled` rows are the
/// names whose result leaves this verdict's vocabulary (`split`, `at`,
/// `codePointAt`, `match`, `matchAll`, the legacy HTML methods), and they are
/// what makes the table a closed surface — a name absent from it (and from
/// `Object.prototype`) is provably missing.
const STRING_MEMBERS: &[(&str, PrimitiveMemberTy)] = &[
    ("anchor", PrimitiveMemberTy::Unmodelled),
    ("at", PrimitiveMemberTy::Unmodelled),
    ("big", PrimitiveMemberTy::Unmodelled),
    ("blink", PrimitiveMemberTy::Unmodelled),
    ("bold", PrimitiveMemberTy::Unmodelled),
    ("charAt", PrimitiveMemberTy::Method(PrimitiveValue::String)),
    (
        "charCodeAt",
        PrimitiveMemberTy::Method(PrimitiveValue::Number),
    ),
    ("codePointAt", PrimitiveMemberTy::Unmodelled),
    ("concat", PrimitiveMemberTy::Method(PrimitiveValue::String)),
    (
        "endsWith",
        PrimitiveMemberTy::Method(PrimitiveValue::Boolean),
    ),
    ("fixed", PrimitiveMemberTy::Unmodelled),
    ("fontcolor", PrimitiveMemberTy::Unmodelled),
    ("fontsize", PrimitiveMemberTy::Unmodelled),
    (
        "includes",
        PrimitiveMemberTy::Method(PrimitiveValue::Boolean),
    ),
    ("indexOf", PrimitiveMemberTy::Method(PrimitiveValue::Number)),
    ("italics", PrimitiveMemberTy::Unmodelled),
    (
        "lastIndexOf",
        PrimitiveMemberTy::Method(PrimitiveValue::Number),
    ),
    ("length", PrimitiveMemberTy::Value(PrimitiveValue::Number)),
    (
        "localeCompare",
        PrimitiveMemberTy::Method(PrimitiveValue::Number),
    ),
    ("link", PrimitiveMemberTy::Unmodelled),
    ("match", PrimitiveMemberTy::Unmodelled),
    ("matchAll", PrimitiveMemberTy::Unmodelled),
    (
        "normalize",
        PrimitiveMemberTy::Method(PrimitiveValue::String),
    ),
    ("padEnd", PrimitiveMemberTy::Method(PrimitiveValue::String)),
    (
        "padStart",
        PrimitiveMemberTy::Method(PrimitiveValue::String),
    ),
    ("repeat", PrimitiveMemberTy::Method(PrimitiveValue::String)),
    ("replace", PrimitiveMemberTy::Method(PrimitiveValue::String)),
    (
        "replaceAll",
        PrimitiveMemberTy::Method(PrimitiveValue::String),
    ),
    ("search", PrimitiveMemberTy::Method(PrimitiveValue::Number)),
    ("slice", PrimitiveMemberTy::Method(PrimitiveValue::String)),
    ("small", PrimitiveMemberTy::Unmodelled),
    ("split", PrimitiveMemberTy::Unmodelled),
    (
        "startsWith",
        PrimitiveMemberTy::Method(PrimitiveValue::Boolean),
    ),
    ("strike", PrimitiveMemberTy::Unmodelled),
    ("sub", PrimitiveMemberTy::Unmodelled),
    ("substr", PrimitiveMemberTy::Method(PrimitiveValue::String)),
    (
        "substring",
        PrimitiveMemberTy::Method(PrimitiveValue::String),
    ),
    ("sup", PrimitiveMemberTy::Unmodelled),
    (
        "toLocaleLowerCase",
        PrimitiveMemberTy::Method(PrimitiveValue::String),
    ),
    (
        "toLocaleString",
        PrimitiveMemberTy::Method(PrimitiveValue::String),
    ),
    (
        "toLocaleUpperCase",
        PrimitiveMemberTy::Method(PrimitiveValue::String),
    ),
    (
        "toLowerCase",
        PrimitiveMemberTy::Method(PrimitiveValue::String),
    ),
    (
        "toString",
        PrimitiveMemberTy::Method(PrimitiveValue::String),
    ),
    (
        "toUpperCase",
        PrimitiveMemberTy::Method(PrimitiveValue::String),
    ),
    ("trim", PrimitiveMemberTy::Method(PrimitiveValue::String)),
    ("trimEnd", PrimitiveMemberTy::Method(PrimitiveValue::String)),
    (
        "trimLeft",
        PrimitiveMemberTy::Method(PrimitiveValue::String),
    ),
    (
        "trimRight",
        PrimitiveMemberTy::Method(PrimitiveValue::String),
    ),
    (
        "trimStart",
        PrimitiveMemberTy::Method(PrimitiveValue::String),
    ),
    ("valueOf", PrimitiveMemberTy::Method(PrimitiveValue::Own)),
];

/// `Number`'s own interface members. The pinned interface declares exactly
/// these six, so the list is the whole surface.
const NUMBER_MEMBERS: &[(&str, PrimitiveMemberTy)] = &[
    (
        "toExponential",
        PrimitiveMemberTy::Method(PrimitiveValue::String),
    ),
    ("toFixed", PrimitiveMemberTy::Method(PrimitiveValue::String)),
    (
        "toLocaleString",
        PrimitiveMemberTy::Method(PrimitiveValue::String),
    ),
    (
        "toPrecision",
        PrimitiveMemberTy::Method(PrimitiveValue::String),
    ),
    (
        "toString",
        PrimitiveMemberTy::Method(PrimitiveValue::String),
    ),
    ("valueOf", PrimitiveMemberTy::Method(PrimitiveValue::Own)),
];

/// `Boolean`'s own interface members. The pinned interface declares exactly
/// `valueOf`; `toString` is modelled here because the reference resolves it
/// (from `Object.prototype`) to `() => string`, and `toLocaleString` stays
/// refused for the same reason the other inherited members do.
const BOOLEAN_MEMBERS: &[(&str, PrimitiveMemberTy)] = &[
    (
        "toString",
        PrimitiveMemberTy::Method(PrimitiveValue::String),
    ),
    ("valueOf", PrimitiveMemberTy::Method(PrimitiveValue::Own)),
];

/// `BigInt`'s own interface members. The pinned interface declares exactly
/// these three.
const BIGINT_MEMBERS: &[(&str, PrimitiveMemberTy)] = &[
    (
        "toLocaleString",
        PrimitiveMemberTy::Method(PrimitiveValue::String),
    ),
    (
        "toString",
        PrimitiveMemberTy::Method(PrimitiveValue::String),
    ),
    ("valueOf", PrimitiveMemberTy::Method(PrimitiveValue::Own)),
];

/// `Symbol`'s own interface members. `description` is declared, but its
/// `string | undefined` result leaves the modelled vocabulary, so it is the
/// one `Unmodelled` row of this table.
const SYMBOL_MEMBERS: &[(&str, PrimitiveMemberTy)] = &[
    ("description", PrimitiveMemberTy::Unmodelled),
    (
        "toString",
        PrimitiveMemberTy::Method(PrimitiveValue::String),
    ),
    ("valueOf", PrimitiveMemberTy::Method(PrimitiveValue::Own)),
];

impl PrimitiveKind {
    /// The kind a receiver's interned type denotes, or `None` for every other
    /// meaning. A literal type answers its primitive: the reference's apparent
    /// type for `'a'` is `String`.
    fn of(data: &TyData) -> Option<PrimitiveKind> {
        match data {
            TyData::String | TyData::StringLiteral(_) => Some(PrimitiveKind::String),
            TyData::Number | TyData::NumberLiteral(_) => Some(PrimitiveKind::Number),
            TyData::Boolean | TyData::BoolLiteral(_) => Some(PrimitiveKind::Boolean),
            TyData::BigInt | TyData::BigIntLiteral(_) => Some(PrimitiveKind::BigInt),
            TyData::Symbol => Some(PrimitiveKind::Symbol),
            _ => None,
        }
    }

    /// The wrapper's own interface members.
    fn members(self) -> &'static [(&'static str, PrimitiveMemberTy)] {
        match self {
            PrimitiveKind::String => STRING_MEMBERS,
            PrimitiveKind::Number => NUMBER_MEMBERS,
            PrimitiveKind::Boolean => BOOLEAN_MEMBERS,
            PrimitiveKind::BigInt => BIGINT_MEMBERS,
            PrimitiveKind::Symbol => SYMBOL_MEMBERS,
        }
    }

    /// The member's own type, or `None` when the wrapper's own interface does
    /// not give the name a modelled type — either because it does not declare
    /// it, or because it declares it with a type outside the vocabulary. The
    /// caller tells those two apart with [`PrimitiveKind::declares`].
    ///
    /// A method interns as `(…args: unknown[]) => R`: the trailing rest
    /// parameter makes every argument count fit and an `unknown` parameter
    /// makes every argument type fit, so the modelled signature describes the
    /// member's **result** without claiming a parameter list the wrapper
    /// interfaces overload. The constructors run after [`lookup`] released the
    /// receiver borrow, so interning here cannot re-enter the arena.
    fn member(self, types: &TyInterner, name: &str) -> Option<TyId> {
        let (_, member) = self
            .members()
            .iter()
            .find(|(spelling, _)| *spelling == name)?;
        Some(match member {
            PrimitiveMemberTy::Value(value) => value.intern(types, self),
            PrimitiveMemberTy::Method(result) => types.function(
                vec![FnParam {
                    ty: types.unknown(),
                    optional: false,
                    rest: true,
                }],
                result.intern(types, self),
            ),
            PrimitiveMemberTy::Unmodelled => return None,
        })
    }

    /// Whether the **closed** surface carries `name`: the pinned wrapper's own
    /// interface or the `Object.prototype` members every value inherits.
    ///
    /// This is the whole existence question. The wrapper table lists every
    /// plain-identifier member its pinned interface declares, so a name absent
    /// from both sources is provably missing; a name present at either source
    /// is never reported, whether or not this verdict models its type. The
    /// seven inherited names are one shared fact
    /// ([`OBJECT_PROTOTYPE_MEMBERS`]), the same list the object-literal arm
    /// reads, so the two receivers cannot disagree about them.
    fn declares(self, name: &str) -> bool {
        self.members().iter().any(|(spelling, _)| *spelling == name)
            || OBJECT_PROTOTYPE_MEMBERS.contains(&name)
    }
}

impl PrimitiveValue {
    /// The interned type. `Own` is the **wrapper's** primitive, so a literal
    /// receiver answers `string` for `'a'.valueOf()` rather than `'a'`.
    fn intern(self, types: &TyInterner, kind: PrimitiveKind) -> TyId {
        match self {
            PrimitiveValue::Own => match kind {
                PrimitiveKind::String => types.string(),
                PrimitiveKind::Number => types.number(),
                PrimitiveKind::Boolean => types.boolean(),
                PrimitiveKind::BigInt => types.bigint(),
                PrimitiveKind::Symbol => types.symbol(),
            },
            PrimitiveValue::Number => types.number(),
            PrimitiveValue::String => types.string(),
            PrimitiveValue::Boolean => types.boolean(),
        }
    }
}

/// The built-in declaration surface a receiver denotes.
///
/// The existence half's closure is only honest while the program cannot add a
/// member to the built-in interface: a project `interface String { foo }`
/// (script/global scope, `declare global`, or a project `.d.ets`) is
/// TypeScript declaration merging, so `s.foo` becomes legal and a 2339 there
/// would be exactly the false positive this verdict must never emit. The
/// augmentation **fact** — which names the program adds — is
/// [`crate::analysis::BuiltinAugmentations`]; this enum is only the receiver
/// classification the fact is asked about, so the verdict and the fact stay
/// separate.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BuiltinSurface {
    String,
    Number,
    Boolean,
    BigInt,
    Symbol,
    Object,
}

impl BuiltinSurface {
    /// This surface's slot in [`crate::analysis::BuiltinAugmentations`].
    pub(crate) fn index(self) -> usize {
        match self {
            BuiltinSurface::String => 0,
            BuiltinSurface::Number => 1,
            BuiltinSurface::Boolean => 2,
            BuiltinSurface::BigInt => 3,
            BuiltinSurface::Symbol => 4,
            BuiltinSurface::Object => 5,
        }
    }
}

/// Which built-in surface `receiver` denotes, for the augmentation gate: a
/// primitive/literal wrapper, the `object` type, or an **expression object
/// literal** (whose only inheritable built-in surface is `Object.prototype`,
/// exactly like the `object` type).
///
/// `None` for every other receiver: a named reference's members are not this
/// verdict's business, and the other primitive meanings (`never`, `void`,
/// `null`, `undefined`) are refused before the gate is asked.
pub fn builtin_surface_of(types: &TyInterner, receiver: TyId) -> Option<BuiltinSurface> {
    types.with_data(receiver, |data| match data {
        TyData::String | TyData::StringLiteral(_) => Some(BuiltinSurface::String),
        TyData::Number | TyData::NumberLiteral(_) => Some(BuiltinSurface::Number),
        TyData::Boolean | TyData::BoolLiteral(_) => Some(BuiltinSurface::Boolean),
        TyData::BigInt | TyData::BigIntLiteral(_) => Some(BuiltinSurface::BigInt),
        TyData::Symbol => Some(BuiltinSurface::Symbol),
        TyData::Object | TyData::ObjectLiteral(..) => Some(BuiltinSurface::Object),
        _ => None,
    })
}

/// The verdict for one receiver/member pair.
///
/// Pure over `types`: no snapshot, no module graph, no provider read, no file
/// system (roadmap `R1-NO-QUERY-IO`). The receiver is borrowed **once** and no
/// callee runs while that borrow is open, so the arena-reentry rule
/// [`crate::analysis::infer`] documents for nominal reads cannot be reached: a
/// primitive member's signature is interned after the borrow is released (see
/// [`PrimitiveKind::member`]).
///
/// * `types` — the interner the receiver [`TyId`] lives in.
/// * `receiver` — the type the receiver expression denotes, as inference
///   already interned it. A `None` receiver (an expression inference never
///   typed) answers [`MemberLookup::Indeterminate`].
/// * `name` — the member name as the access spells it. `None` (a shape the
///   lowering could not name) answers [`MemberLookup::Indeterminate`].
pub fn lookup(types: &TyInterner, receiver: Option<TyId>, name: Option<&str>) -> MemberLookup {
    let (Some(receiver), Some(name)) = (receiver, name) else {
        return MemberLookup::Indeterminate;
    };
    // A primitive or literal receiver's surface is the one arm whose answer
    // needs a constructor (a member method's signature), so it is resolved
    // **before** the borrow below is taken.
    //
    // The wrapper table is the **whole** declared surface, so
    // the three verdicts are exactly: a modelled member is `Found`; a member
    // the pinned interface declares without a modelled type is present and
    // therefore `Indeterminate`; a name neither it nor `Object.prototype`
    // declares is `DefinitelyMissing`. A **literal** receiver answers the same
    // surface; only the 2339 message keeps its own spelling, which is the
    // renderer's business, not this verdict's.
    if let Some(kind) = types.with_data(receiver, PrimitiveKind::of) {
        return match kind.member(types, name) {
            Some(member) => MemberLookup::Found(member),
            None if kind.declares(name) => MemberLookup::Indeterminate,
            None => MemberLookup::DefinitelyMissing,
        };
    }
    // The `object` type is the one non-wrapper closed surface: its members are
    // exactly the `Object.prototype` set (probed), so a name outside it is the
    // reference's TS 2339 on type `object`.
    if types.with_data(receiver, |data| matches!(data, TyData::Object)) {
        return if OBJECT_PROTOTYPE_MEMBERS.contains(&name) {
            MemberLookup::Indeterminate
        } else {
            MemberLookup::DefinitelyMissing
        };
    }
    // An expression object literal's own property list, plus the members it
    // inherits from `Object.prototype`. The literal only answers
    // `DefinitelyMissing` when it is **closed** (no spread/computed member, so
    // the named properties really are the whole of the source's own set) and
    // the name is neither an own property nor an inherited one. Every other
    // receiver meaning is silence (the primitive and literal meanings resolved
    // above): the reference *does* report some of them (a missing member of a
    // union is 2339 twice, `s.foo` against `string` is 2339, a typo against a
    // declared class is 2339), which is why each stays a refusal with its own
    // proof rather than a fallthrough.
    //
    // The property is **copied out** of the arena before the read answer is
    // interned: an optional declared member widens to `T | undefined`, and
    // interning inside this arena borrow would re-enter it and panic (the same
    // rule `analysis::infer`'s nominal read follows).
    let (property, missing_is_silence) = types.with_data(receiver, |data| match data {
        TyData::ObjectLiteral(properties, _, open, _) => (
            properties
                .iter()
                .find(|property| property.name.as_ref() == name)
                .map(|property| (property.ty, property.optional)),
            // An open literal's own set is only a lower bound; a name inherited
            // from `Object.prototype` is present but its type lives on the SDK
            // surface this stage does not read. Either way: silence, never a
            // 2339.
            *open || OBJECT_PROTOTYPE_MEMBERS.contains(&name),
        ),
        _ => (None, true),
    });
    let Some((ty, optional)) = property else {
        return if missing_is_silence {
            MemberLookup::Indeterminate
        } else {
            MemberLookup::DefinitelyMissing
        };
    };
    // The answer is the type a **read** of the member observes: an optional
    // declared member (`{ v?: number }`) carries `undefined` under the
    // strict-null-checks model the reference is pinned on, which is why the
    // verdict's read half — not the existence half — is what consumers relate.
    // The property list itself is still the whole member set.
    MemberLookup::Found(if optional {
        types.union(vec![ty, types.undefined()])
    } else {
        ty
    })
}

/// The shapes the verdict answers, and the shapes it refuses. One line each,
/// kept next to the rule so the boundary is auditable without re-deriving it —
/// the same contract [`crate::analysis::type_members::COVERAGE`] writes for the
/// duplicate-member rules. The name is deliberately distinct from that
/// constant: the crate's `R2-ANALYSIS-PUB-LEDGER` scanner finds a consumer by
/// searching for the item's leaf **word** across `src/**`, so two constants
/// spelled `COVERAGE` would each be counted as the other's consumer and neither
/// could be ledgered honestly.
pub const MEMBER_COVERAGE: &[&str] = &[
    "proven: a receiver whose interned type is a **closed** object literal — the named property list is the whole of the source's own member set; reached directly, through a binding or a parameter's type-literal annotation, a nested property, or a call or object-method result that returns the literal. A member declared optional carries `undefined` in the read answer (`{ v?: number }` reads `number | undefined`), matching the strict-null-checks reference",
    "proven: an empty object-literal type `{}` — its (empty) own property list is the whole member set, so every name outside it and outside `Object.prototype` is absent",
    "proven: a single optional access `o?.b` — the optional spelling reports the same record",
    "refused: a name the literal inherits from `Object.prototype` (constructor, hasOwnProperty, isPrototypeOf, propertyIsEnumerable, toLocaleString, toString, valueOf) — present, but its type lives on the SDK surface this stage does not read; silence, never a 2339 (the reference answers 2339=0 for these; it *does* report `__proto__` and the legacy accessors, which are not in this set and stay reportable)",
    "refused: an **open** object literal — one with a spread (`{ ...base }`) or computed (`{ [k]: v }`) member; its named properties are only a lower bound, the reference merges the spread source's own properties in (probed: `{ ...x, a: 1 }` with `x = { b: 1 }` reports `o.b` as found and `o.zzz` on `{ a: number; b: number; }`), and this stage reads neither the spread source nor the computed key, so every name answers silence",
    "refused: a named type reference — no nominal environment reaches the type stage and no static side exists to answer `typeof C` / `typeof E`, so class and interface instances, statics, enum members and imported declarations stay silent. A local module-level `type` alias is the one receiver `analysis::infer` can read a *display* member off since  (its right-hand side, lowered once, is consulted by `Context::member_ty`), but this verdict still refuses the named reference, which is why a missing member of an alias receiver stays unreported",
    "proven: a primitive receiver (`string`, `number`, `boolean`, `bigint`, `symbol`) and a **literal** receiver (`'a'`, `1`, `true`, `1n`), whose reference apparent type is its wrapper — the **existence and the type** of every member the pinned wrapper interface declares (`String#length` is `number`, `String#charAt` is `string`, `Number#toString`/`Number#toFixed` are `string`, `Boolean#valueOf` is `boolean`), plus the `Object.prototype` rows the reference resolves on it (`String#toLocaleString` and `Boolean#toString` are inherited from `Object`, not declared by the wrapper's own interface; the table carries them because the reference resolves them to `string`); a literal answers the wrapper's member set but keeps its own spelling in the 2339 message (`Property 'length' does not exist on type '1'.`, probed), and `'a'.valueOf()` is `string`, never `'a'`",
    "proven: a name the pinned wrapper interface and `Object.prototype` do **not** declare — the table is the whole plain-identifier surface of each pinned wrapper, so an absent name is `DefinitelyMissing` and the reference's TS 2339 at the name token (`n.length`, `s.zzz`, `(1).length`, `true.zzz`, `1n.zzz`, `s.__proto__`, and `s.isWellFormed` against the pinned 4.9.5 lib, which does not declare it; all probed with the committed compiler)",
    "proven: the `object` type — its own property set is empty and its apparent members are exactly `Object.prototype`'s (probed), so a name outside that shared set is the reference's TS 2339 on type `object` (`o.zzz`, `o.__proto__`), while the inherited seven stay silence like every other inherited-name case",
    "refused: by name, a member a project **global declaration merges into a built-in interface** — a **declaration file**'s (`*.d.ets`/`*.d.ts`) script-level `interface String`/`Number`/`Boolean`/`BigInt`/`Symbol`/`Object`, or the members of a top-level `declare global { … }` block. A **source** `.ets`/`.ts` script's top-level interface is local (standardIndex reports TS 2339 for it), and so are a module's own interface and a `namespace` member. TypeScript declaration merging makes that **name** legal, so the publisher suppresses the 2339 for the names the augmentation adds (and for every name when the augmentation carries an index signature or heritage this layer does not resolve, or when the project fact is incomplete); an `interface Object { foo }` adds `foo` to every surface because every value inherits it. The unaugmented names keep reporting: `s.zzz` with `interface String { foo }` is still 2339, and `n.length` is still reported under `interface String`/`interface Object`",
    "refused: a member a wrapper interface **declares** but whose type leaves the modelled vocabulary (`split`'s `string[]`, `at`'s `string | undefined`, `codePointAt`'s `number | undefined`, `match`'s `RegExpMatchArray | null`, `matchAll`'s `IterableIterator<RegExpMatchArray>`, the legacy `anchor`/`big`/`blink`/`bold`/`fixed`/`fontcolor`/`fontsize`/`italics`/`link`/`small`/`strike`/`sub`/`sup` string methods, and `Symbol#description`'s `string | undefined`) — present, so `Indeterminate`, never a 2339",
    "refused: every `Object.prototype` member on a primitive/literal/`object` receiver (`hasOwnProperty`, `isPrototypeOf`, `propertyIsEnumerable`, `constructor`, and `toLocaleString` on `boolean`/`symbol`) — a different interface, present but unmodelled, exactly as for an object literal",
    "proven: a **call** of a primitive member answers the member's modelled result type in the shared inference result, so the one `return` relation reads it (`function f(v: string | number): number { if (typeof v === 'number') { return v.toString(); } return 0; }` is the reference's TS 2322 on the `string` result, while the same call in a `string`-annotated function is accepted)",
    "refused: a primitive member's **arity and argument types** — a modelled method's signature is `(…args: unknown[]) => R`, so no 2554/2345 is fabricated for a wrapper call whose parameter list the table does not describe (`s.repeat()`, `s.toString(16)`, `(1).toString(16, 2)` and `s.charAt(0, 1)` are the reference's 2554)",
    "refused: array, tuple, function and type-parameter receivers",
    "refused: unknown, never, void, null, undefined, `any` and the recovery error type",
    "refused: union and intersection receivers, and a conditional that yields one — the reference pairs a union with a per-constituent record this verdict cannot reproduce (`string | number`'s `.length` is 2339 with a second line on `number`), so a union is never reported even though a narrowed single constituent is",
    "refused: a computed (`o['b']`) or quoted (`o.\"b\"`) access (a different rule family: the reference's `s['zzz']` is TS 7015, not 2339), and an optional access chained below the first level (`o?.a?.c`)",
    "refused: a receiver inference never typed, and a member the lowering could not name",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::ty::ObjectProp;

    /// An object-literal type interned from `props` — the one shape the verdict
    /// proves complete.
    fn literal(types: &TyInterner, props: &[(&str, TyId)]) -> TyId {
        types.object_literal(
            props
                .iter()
                .map(|(name, ty)| ObjectProp {
                    name: (*name).into(),
                    ty: *ty,
                    optional: false,
                })
                .collect(),
        )
    }

    #[test]
    fn a_present_member_is_found_with_its_own_type() {
        let types = TyInterner::new();
        let literal = literal(&types, &[("a", types.number()), ("b", types.string())]);
        assert_eq!(
            lookup(&types, Some(literal), Some("b")),
            MemberLookup::Found(types.string()),
            "the read is part of the verdict so both consumers walk one list"
        );
    }

    #[test]
    fn an_absent_member_of_a_known_literal_is_definitely_missing() {
        let types = TyInterner::new();
        let literal = literal(&types, &[("a", types.number())]);
        assert_eq!(
            lookup(&types, Some(literal), Some("b")),
            MemberLookup::DefinitelyMissing
        );
    }

    #[test]
    fn an_empty_literal_makes_every_member_definitely_missing() {
        let types = TyInterner::new();
        let empty = types.object_literal(Vec::new());
        for name in ["a", "b", "__proto__"] {
            assert_eq!(
                lookup(&types, Some(empty), Some(name)),
                MemberLookup::DefinitelyMissing,
                "{name} is not in the (empty) known-in-full set"
            );
        }
    }

    #[test]
    fn a_named_reference_is_indeterminate() {
        let types = TyInterner::new();
        for receiver in [
            types.reference("C", Vec::new()),
            types.reference("Box", vec![types.number()]),
        ] {
            assert_eq!(
                lookup(&types, Some(receiver), Some("a")),
                MemberLookup::Indeterminate,
                "no nominal environment reaches the type stage to prove a named type"
            );
        }
    }

    #[test]
    fn a_non_literal_receiver_is_indeterminate() {
        let types = TyInterner::new();
        // The recovery/unknown markers: a receiver this verdict cannot place at
        // all is silence. (Primitives, literals and `object` are closed
        // surfaces since and are measured by their own tests.)
        for receiver in [types.error(), types.unknown(), types.never(), types.void()] {
            assert_eq!(
                lookup(&types, Some(receiver), Some("a")),
                MemberLookup::Indeterminate,
                "a receiver this verdict cannot prove complete is silence"
            );
        }
    }

    #[test]
    fn a_missing_receiver_or_name_is_indeterminate() {
        let types = TyInterner::new();
        let literal = literal(&types, &[("a", types.number())]);
        assert_eq!(lookup(&types, None, Some("a")), MemberLookup::Indeterminate);
        assert_eq!(
            lookup(&types, Some(literal), None),
            MemberLookup::Indeterminate
        );
        assert_eq!(lookup(&types, None, None), MemberLookup::Indeterminate);
    }

    /// The return type of a member's modelled signature: the value a call of
    /// that member answers with.
    fn signature_result(types: &TyInterner, member: TyId) -> TyId {
        types
            .with_data(member, |data| match data {
                TyData::Function(signature) => Some(signature.ret),
                _ => None,
            })
            .expect("a modelled member method interns as a function")
    }

    #[test]
    fn a_primitive_answers_the_members_its_wrapper_declares() {
        // the wrapper-interface slice of the SDK surface, with the
        // pinned `lib.esnext.d.ts` type of each member. Every row is measured
        // against the reference in `tests/analysis/primitive_member_types.rs`.
        let types = TyInterner::new();
        assert_eq!(
            lookup(&types, Some(types.string()), Some("length")),
            MemberLookup::Found(types.number()),
            "`String#length` is a data member"
        );
        for (receiver, name, result) in [
            (types.string(), "charAt", types.string()),
            (types.string(), "charCodeAt", types.number()),
            (types.string(), "includes", types.boolean()),
            (types.string(), "toUpperCase", types.string()),
            (types.string(), "valueOf", types.string()),
            (types.number(), "toString", types.string()),
            (types.number(), "toFixed", types.string()),
            (types.number(), "valueOf", types.number()),
            (types.boolean(), "valueOf", types.boolean()),
            (types.boolean(), "toString", types.string()),
            (types.bigint(), "toString", types.string()),
            (types.bigint(), "valueOf", types.bigint()),
            (types.symbol(), "toString", types.string()),
            (types.symbol(), "valueOf", types.symbol()),
        ] {
            let MemberLookup::Found(member) = lookup(&types, Some(receiver), Some(name)) else {
                panic!("{name} is a member of the wrapper's own interface");
            };
            assert_eq!(
                signature_result(&types, member),
                result,
                "{name}: the modelled call result"
            );
        }
    }

    #[test]
    fn a_modelled_method_accepts_every_argument_list() {
        // The parameter list is deliberately not modelled: a wrapper interface
        // overloads it, and the reference's own 2554 for a wrong count must not
        // be fabricated from a shape this table does not describe.
        let types = TyInterner::new();
        let MemberLookup::Found(member) = lookup(&types, Some(types.string()), Some("repeat"))
        else {
            panic!("`String#repeat` is declared");
        };
        let params = types
            .with_data(member, |data| match data {
                TyData::Function(signature) => Some(signature.params.clone()),
                _ => None,
            })
            .expect("a modelled member method interns as a function");
        assert_eq!(params.len(), 1, "one trailing rest parameter");
        assert!(
            params[0].rest && !params[0].optional,
            "a trailing rest makes the argument count unbounded"
        );
        assert_eq!(
            params[0].ty,
            types.unknown(),
            "an `unknown` parameter makes every argument type fit"
        );
    }

    #[test]
    fn a_literal_receiver_answers_its_wrapper_surface() {
        // The reference's apparent type for a literal is its wrapper, so a
        // literal answers the same members — and `valueOf` answers the wrapper,
        // never the literal's own identity.
        let types = TyInterner::new();
        for (literal, wrapper) in [
            (types.string_literal("a"), types.string()),
            (types.number_literal(1.0), types.number()),
            (types.bool_literal(true), types.boolean()),
            (types.bigint_literal("1"), types.bigint()),
        ] {
            assert_eq!(
                lookup(&types, Some(literal), Some("toString")),
                lookup(&types, Some(wrapper), Some("toString")),
                "a literal answers its wrapper's members"
            );
            let MemberLookup::Found(member) = lookup(&types, Some(literal), Some("valueOf")) else {
                panic!("`valueOf` is declared on every wrapper");
            };
            assert_eq!(
                signature_result(&types, member),
                wrapper,
                "`valueOf` widens the literal to its wrapper"
            );
        }
    }

    #[test]
    fn a_literal_receiver_shares_its_wrapper_s_existence_verdict() {
        // the literal answers the wrapper's **closed** surface, so
        // a name outside it is provably missing on `'a'`/`1`/`true`/`1n` too.
        // The 2339 message keeps the literal's own spelling, which is the
        // renderer's business (measured in the integration test).
        let types = TyInterner::new();
        for (literal, wrapper) in [
            (types.string_literal("a"), types.string()),
            (types.number_literal(1.0), types.number()),
            (types.bool_literal(true), types.boolean()),
            (types.bigint_literal("1"), types.bigint()),
        ] {
            for name in ["zzz", "isWellFormed"] {
                assert_eq!(
                    lookup(&types, Some(literal), Some(name)),
                    lookup(&types, Some(wrapper), Some(name)),
                    "{name}: a literal answers its wrapper's existence verdict"
                );
            }
            assert_eq!(
                lookup(&types, Some(literal), Some("length")),
                lookup(&types, Some(wrapper), Some("length")),
                "`length` is declared on `String` only"
            );
        }
    }

    #[test]
    fn a_declared_but_unmodelled_member_is_present_and_indeterminate() {
        //  closes the surface: a declared name is present even when
        // its type leaves the modelled vocabulary, so it is silence and never a
        // 2339. The rows are the pinned interfaces' own unmodelled members plus
        // the `Object.prototype` names every value inherits.
        let types = TyInterner::new();
        for (receiver, name) in [
            (types.string(), "split"),
            (types.string(), "at"),
            (types.string(), "codePointAt"),
            (types.string(), "match"),
            (types.string(), "matchAll"),
            (types.string(), "anchor"),
            (types.string(), "fontsize"),
            (types.string(), "sub"),
            (types.string(), "hasOwnProperty"),
            (types.string(), "constructor"),
            (types.boolean(), "toLocaleString"),
            (types.symbol(), "description"),
            (types.object(), "toString"),
            (types.object(), "hasOwnProperty"),
        ] {
            assert_eq!(
                lookup(&types, Some(receiver), Some(name)),
                MemberLookup::Indeterminate,
                "{name}: declared but unmodelled is presence without a type"
            );
        }
    }

    #[test]
    fn a_name_outside_the_pinned_surface_is_definitely_missing() {
        // the table is the whole declared surface, so an absent
        // name is the reference's TS 2339 — including a name the *modelled*
        // slice would never have carried. Every row was probed with the
        // committed compiler; `isWellFormed` is absent from the pinned 4.9.5
        // lib, which is why it is missing rather than merely unmodelled.
        let types = TyInterner::new();
        for (receiver, name) in [
            (types.number(), "length"),
            (types.string(), "zzz"),
            (types.string(), "isWellFormed"),
            (types.string(), "__proto__"),
            (types.boolean(), "length"),
            (types.bigint(), "zzz"),
            (types.symbol(), "zzz"),
            (types.object(), "zzz"),
        ] {
            assert_eq!(
                lookup(&types, Some(receiver), Some(name)),
                MemberLookup::DefinitelyMissing,
                "{name}: the pinned surface does not declare it"
            );
        }
    }

    #[test]
    fn the_primitive_boundary_is_stated_in_the_coverage_list() {
        for needle in [
            "proven: a primitive receiver",
            "refused: by name, a member a project",
            "proven: a name the pinned wrapper interface",
            "proven: the `object` type",
            "refused: a member a wrapper interface",
            "refused: every `Object.prototype` member",
            "proven: a **call** of a primitive member",
            "refused: a primitive member's **arity and argument types**",
        ] {
            assert!(
                MEMBER_COVERAGE.iter().any(|line| line.starts_with(needle)),
                "the coverage list states {needle:?}"
            );
        }
    }

    #[test]
    fn an_inherited_object_prototype_member_is_never_provably_absent() {
        // D1: an object literal inherits `Object.prototype`'s members, so none
        // of them is provably absent — the reference answers 2339=0 for each.
        let types = TyInterner::new();
        let literal = literal(&types, &[("a", types.number())]);
        for name in OBJECT_PROTOTYPE_MEMBERS {
            assert_eq!(
                lookup(&types, Some(literal), Some(name)),
                MemberLookup::Indeterminate,
                "{name} is inherited from Object.prototype and must stay silent"
            );
        }
        // A name the reference still reports stays reportable (probed: the
        // pinned compiler answers 2339 for `o.__proto__`).
        assert_eq!(
            lookup(&types, Some(literal), Some("__proto__")),
            MemberLookup::DefinitelyMissing
        );
        assert_eq!(
            lookup(&types, Some(literal), Some("zzz")),
            MemberLookup::DefinitelyMissing
        );
    }

    #[test]
    fn an_open_literal_proves_nothing_absent() {
        // D2: a spread/computed member makes the named properties a lower
        // bound; the spread source may have supplied the missing name.
        let types = TyInterner::new();
        let open = types.open_object_literal(vec![ObjectProp {
            name: "a".into(),
            ty: types.number(),
            optional: false,
        }]);
        assert_eq!(
            lookup(&types, Some(open), Some("a")),
            MemberLookup::Found(types.number()),
            "the named properties still resolve"
        );
        assert_eq!(
            lookup(&types, Some(open), Some("b")),
            MemberLookup::Indeterminate
        );
        assert_eq!(
            lookup(&types, Some(open), Some("zzz")),
            MemberLookup::Indeterminate
        );
    }

    #[test]
    fn a_closed_and_an_open_literal_are_distinct_types() {
        let types = TyInterner::new();
        let props = || {
            vec![ObjectProp {
                name: "a".into(),
                ty: types.number(),
                optional: false,
            }]
        };
        assert_ne!(
            types.object_literal(props()),
            types.open_object_literal(props()),
            "openness is part of the interned identity, so the two never collide"
        );
    }

    #[test]
    fn the_coverage_list_states_both_halves_of_the_boundary() {
        assert!(!MEMBER_COVERAGE.is_empty(), "the boundary is stated");
        for line in MEMBER_COVERAGE {
            assert!(
                line.starts_with("proven: ") || line.starts_with("refused: "),
                "every entry names a proven or a refused shape: {line:?}"
            );
        }
        assert!(
            MEMBER_COVERAGE
                .iter()
                .any(|line| line.starts_with("proven: ")),
            "the proven slice is stated"
        );
        assert!(
            MEMBER_COVERAGE
                .iter()
                .any(|line| line.starts_with("refused: ")),
            "the refused boundary is stated"
        );
    }
}
