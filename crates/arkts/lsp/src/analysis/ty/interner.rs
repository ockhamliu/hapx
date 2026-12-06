//! Hash-consing interner over [`TyData`].
//!
//! Every constructor canonicalizes its input before interning, so structurally
//! equivalent types share one [`TyId`]:
//!
//! - **Union**: nested unions flatten; `Error` is sticky (any member →
//!   `Error`); `Unknown` absorbs the union (nothing else is assignable to
//!   it); `Never` members are dropped (identity); remaining members are
//!   deduplicated and sorted by the canonical preorder ([`preorder`]: variant
//!   rank, then the variant's components depth-first), so members that render
//!   identically but are structurally distinct — e.g. `T[]` over a
//!   `Reference("T")` versus over a `TypeParameter("T")` — still get a
//!   position independent of interning order; members that compare fully
//!   equal are the same interned id and are deduplicated); a singleton
//!   collapses to that member; the empty union is `Never`.
//! - **Intersection**: nested intersections flatten; `Error` is sticky;
//!   `Never` absorbs; `Unknown` members are dropped (identity); the empty
//!   list is `Never` (TypeScript semantics) and an all-`Unknown` list
//!   collapses to `Unknown`; remaining members are deduplicated/sorted like
//!   unions; singletons collapse. Because a written `any` and a written
//!   `unknown` intern to the one `Unknown`, the reference's *absorption*
//!   of `any` in an intersection (`{ a: number } & any` is `any`) is not
//!   expressible here; the return-annotation predicate re-derives the
//!   written `any` from the syntax before interning (see
//!   [`crate::analysis::infer::return_annotation_ty`], ).
//! - **Object**: properties sort by name; a duplicate name keeps the
//!   occurrence its *context* selects — the **last** one for an expression
//!   object literal ([`TyInterner::object_literal`]) and the **first** one
//!   for a type literal / interface body ([`TyInterner::type_literal`]).
//!   Both constructors produce the same canonical shape, so a property list
//!   without duplicates interned either way lands on one [`TyId`].
//! - **Tuples / signatures**: order and optionality are significant and kept.
//!
//! Number literals reject non-finite values and normalize `-0.0` to `0.0`;
//! bigint literals must be (optionally signed) digit strings and are stripped
//! of leading zeros (`-0` becomes `0`). Invalid literals recover to `Error`.
//!
//! All constructors take `&self`: interning is always available while a
//! reference to the interner is held, which keeps type-building code
//! (including nested constructor calls) free of borrow conflicts. The
//! interner is not `Sync`; for multi-threaded use, wrap it in
//! `std::sync::Mutex` — results stay deterministic under any interleaving
//! because every constructor canonicalizes before interning.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use super::{
    FnParam, IndexSignature, ObjectProp, TupleField, TyData, TyId, TypeParameter, TypeReference,
};
use crate::metrics::lifecycle::{LifecycleClass, LifecycleGuard};

/// Which occurrence of a duplicated object property name survives
/// canonicalization; see [`TyInterner::object_literal`] (expression objects,
/// last) and [`TyInterner::type_literal`] (type bodies, first).
#[derive(Clone, Copy)]
enum DuplicateWinner {
    First,
    Last,
}

/// Interning key: an owned, hashable mirror of the canonical [`TyData`].
#[derive(Clone, PartialEq, Eq, Hash)]
enum TyKey {
    Error,
    Unknown,
    Never,
    Void,
    Null,
    Undefined,
    Boolean,
    Number,
    String,
    BigInt,
    Symbol,
    Object,
    BoolLiteral(bool),
    /// Number literals are keyed by their IEEE-754 bit pattern; the
    /// constructor normalizes `-0.0` to `0.0` and rejects non-finite
    /// values, so equal bit patterns imply equal literals.
    NumberLiteral(u64),
    StringLiteral(Box<str>),
    BigIntLiteral(Box<str>),
    Union(Vec<TyId>),
    Intersection(Vec<TyId>),
    Array(TyId),
    Tuple(Vec<(TyId, bool)>),
    /// `(parameter type, optional, rest)` per parameter, then the return
    /// type: a `?`/default parameter and a `...` parameter are distinct
    /// shapes, so both flags are part of the key.
    Function(Vec<(TyId, bool, bool)>, TyId),
    /// `(name, type, optional)` per property, `(name, key, value, readonly)`
    /// per index signature, plus the literal's **openness** (see
    /// [`TyData::ObjectLiteral`]): a closed and an open literal with the same
    /// named properties are distinct keys.
    ObjectLiteral(
        Vec<(Box<str>, TyId, bool)>,
        Vec<(Box<str>, TyId, TyId, bool)>,
        bool,
        bool,
    ),
    Reference(Box<str>, Vec<TyId>),
    TypeParameter(Box<str>, Option<TyId>),
}

impl TyKey {
    /// The key of an **already canonical** [`TyData`] shape.
    ///
    /// Every constructor in this module canonicalizes before it interns, so a
    /// shape stored in the arena is exactly the shape its key describes. This
    /// is that relation read backwards: it rebuilds the very key the
    /// constructor used, which is what lets
    /// [`TyInterner::import_canonical`] re-materialize a portable shape
    ///  through the same hash-consing path instead of a second,
    /// parallel interning rule.
    ///
    /// The mapping is the exact inverse on canonical input and is pinned by
    /// `import_canonical_reproduces_the_constructor_id`: for every variant,
    /// importing the shape this interner stored answers the same id again.
    /// Non-canonical input cannot arise through the public surface — the
    /// arena only ever holds constructor output — so the function does not
    /// "fix" a shape it is given.
    fn of(data: &TyData) -> TyKey {
        match data {
            TyData::Error => TyKey::Error,
            TyData::Unknown => TyKey::Unknown,
            TyData::Never => TyKey::Never,
            TyData::Void => TyKey::Void,
            TyData::Null => TyKey::Null,
            TyData::Undefined => TyKey::Undefined,
            TyData::Boolean => TyKey::Boolean,
            TyData::Number => TyKey::Number,
            TyData::String => TyKey::String,
            TyData::BigInt => TyKey::BigInt,
            TyData::Symbol => TyKey::Symbol,
            TyData::Object => TyKey::Object,
            TyData::BoolLiteral(value) => TyKey::BoolLiteral(*value),
            TyData::NumberLiteral(value) => TyKey::NumberLiteral(value.to_bits()),
            TyData::StringLiteral(value) => TyKey::StringLiteral(value.clone()),
            TyData::BigIntLiteral(value) => TyKey::BigIntLiteral(value.clone()),
            TyData::Union(members) => TyKey::Union(members.clone()),
            TyData::Intersection(members) => TyKey::Intersection(members.clone()),
            TyData::Array(element) => TyKey::Array(*element),
            TyData::Tuple(fields) => {
                TyKey::Tuple(fields.iter().map(|f| (f.ty, f.optional)).collect())
            }
            TyData::Function(signature) => TyKey::Function(
                signature
                    .params
                    .iter()
                    .map(|param| (param.ty, param.optional, param.rest))
                    .collect(),
                signature.ret,
            ),
            TyData::ObjectLiteral(properties, index, open, renderable) => TyKey::ObjectLiteral(
                properties
                    .iter()
                    .map(|property| (property.name.clone(), property.ty, property.optional))
                    .collect(),
                index
                    .iter()
                    .map(|signature| {
                        (
                            signature.name.clone(),
                            signature.key,
                            signature.value,
                            signature.readonly,
                        )
                    })
                    .collect(),
                *open,
                *renderable,
            ),
            TyData::Reference(reference) => {
                TyKey::Reference(reference.path.clone(), reference.args.clone())
            }
            TyData::TypeParameter(parameter) => {
                TyKey::TypeParameter(parameter.name.clone(), parameter.constraint)
            }
        }
    }
}

/// Owns every interned [`TyData`] and hands out stable [`TyId`]s.
///
/// The arena is append-only and interners are single-threaded by design;
/// `RefCell` only serves the `&self` constructor surface.
pub struct TyInterner {
    data: RefCell<Vec<TyData>>,
    keys: RefCell<HashMap<TyKey, TyId>>,
    /// The lifecycle account of this arena.
    ///
    /// One account per `TyInterner::new`; the type is never cloned, so the
    /// final release is the arena's drop. Measurement state only, and never
    /// read: the guard is held for its `Drop`.
    #[expect(
        dead_code,
        reason = "the guard is never read; it is held for its Drop, which records the final release"
    )]
    lifecycle: Arc<LifecycleGuard>,
}

impl Default for TyInterner {
    fn default() -> Self {
        TyInterner::new()
    }
}

impl TyInterner {
    pub fn new() -> Self {
        TyInterner {
            data: RefCell::new(Vec::new()),
            keys: RefCell::new(HashMap::new()),
            lifecycle: LifecycleClass::TypeInterner.track(),
        }
    }

    /// Borrow the canonical shape behind `id` and call `f` with it. The id
    /// must have been produced by this interner; foreign ids panic by
    /// contract.
    ///
    /// This is the closure-style read that replaced the old by-value
    /// `data()`: the arena is borrowed for the duration of `f`, so no payload
    /// (`Union(Vec)`, `ObjectLiteral(Vec)`, …) is cloned on a read path.
    ///
    /// `f` must **not** intern (any constructor mutates the arena through a
    /// `borrow_mut`, which would panic while this borrow is live). Read-only
    /// consumers — including recursive ones, since immutable borrows nest —
    /// are exactly the intended callers; a constructor call belongs after the
    /// borrow ends.
    pub fn with_data<R>(&self, id: TyId, f: impl FnOnce(&TyData) -> R) -> R {
        let data = self.data.borrow();
        f(data
            .get(id.0 as usize)
            .expect("TyId must come from this interner"))
    }

    /// Borrow two canonical shapes at once. Pairwise relations
    /// ([`super::is_assignable`], the canonical preorder below) read two ids
    /// per step; taking one borrow of the arena avoids a second `RefCell`
    /// borrow per pair and makes the "neither shape is cloned" contract
    /// explicit.
    pub fn with_data2<R>(&self, a: TyId, b: TyId, f: impl FnOnce(&TyData, &TyData) -> R) -> R {
        let data = self.data.borrow();
        let a = data
            .get(a.0 as usize)
            .expect("TyId must come from this interner");
        let b = data
            .get(b.0 as usize)
            .expect("TyId must come from this interner");
        f(a, b)
    }

    fn intern_key(&self, key: TyKey, make: impl FnOnce() -> TyData) -> TyId {
        if let Some(&id) = self.keys.borrow().get(&key) {
            return id;
        }
        let id = TyId(self.data.borrow().len() as u32);
        self.data.borrow_mut().push(make());
        self.keys.borrow_mut().insert(key, id);
        id
    }

    /// Intern an **already canonical** shape, answering the id hash-consing
    /// gives it in *this* interner.
    ///
    /// This is the one entry the portable [`super::portable::TyTable`] import
    /// uses. It is not a second constructor: the key comes from
    /// [`TyKey::of`], the exact inverse of the canonicalization every
    /// constructor applies, so a shape this arena already holds answers its
    /// existing id and a shape it does not hold is interned exactly as the
    /// matching constructor would have interned it. Callers must intern a
    /// shape's children first (the portable table is ordered for exactly
    /// this).
    pub(crate) fn import_canonical(&self, data: TyData) -> TyId {
        let key = TyKey::of(&data);
        self.intern_key(key, || data)
    }

    fn scalar(&self, key: TyKey, data: TyData) -> TyId {
        self.intern_key(key, || data)
    }

    pub fn error(&self) -> TyId {
        self.scalar(TyKey::Error, TyData::Error)
    }

    pub fn unknown(&self) -> TyId {
        self.scalar(TyKey::Unknown, TyData::Unknown)
    }

    pub fn never(&self) -> TyId {
        self.scalar(TyKey::Never, TyData::Never)
    }

    pub fn void(&self) -> TyId {
        self.scalar(TyKey::Void, TyData::Void)
    }

    pub fn null(&self) -> TyId {
        self.scalar(TyKey::Null, TyData::Null)
    }

    pub fn undefined(&self) -> TyId {
        self.scalar(TyKey::Undefined, TyData::Undefined)
    }

    pub fn boolean(&self) -> TyId {
        self.scalar(TyKey::Boolean, TyData::Boolean)
    }

    pub fn number(&self) -> TyId {
        self.scalar(TyKey::Number, TyData::Number)
    }

    pub fn string(&self) -> TyId {
        self.scalar(TyKey::String, TyData::String)
    }

    pub fn bigint(&self) -> TyId {
        self.scalar(TyKey::BigInt, TyData::BigInt)
    }

    pub fn symbol(&self) -> TyId {
        self.scalar(TyKey::Symbol, TyData::Symbol)
    }

    pub fn object(&self) -> TyId {
        self.scalar(TyKey::Object, TyData::Object)
    }

    pub fn bool_literal(&self, value: bool) -> TyId {
        self.scalar(TyKey::BoolLiteral(value), TyData::BoolLiteral(value))
    }

    pub fn number_literal(&self, value: f64) -> TyId {
        if !value.is_finite() {
            return self.error();
        }
        let value = if value == 0.0 { 0.0 } else { value };
        let key = TyKey::NumberLiteral(value.to_bits());
        self.scalar(key, TyData::NumberLiteral(value))
    }

    pub fn string_literal(&self, value: &str) -> TyId {
        let value: Box<str> = value.into();
        let key = TyKey::StringLiteral(value.clone());
        self.scalar(key, TyData::StringLiteral(value))
    }

    pub fn bigint_literal(&self, digits: &str) -> TyId {
        match normalize_bigint(digits) {
            Some(value) => {
                let key = TyKey::BigIntLiteral(value.clone());
                self.scalar(key, TyData::BigIntLiteral(value))
            }
            None => self.error(),
        }
    }

    pub fn array(&self, elem: TyId) -> TyId {
        let key = TyKey::Array(elem);
        self.intern_key(key, || TyData::Array(elem))
    }

    pub fn tuple(&self, fields: Vec<TupleField>) -> TyId {
        let key_fields: Vec<(TyId, bool)> = fields.iter().map(|f| (f.ty, f.optional)).collect();
        let key = TyKey::Tuple(key_fields);
        self.intern_key(key, || TyData::Tuple(fields))
    }

    pub fn function(&self, params: Vec<FnParam>, ret: TyId) -> TyId {
        let key_params: Vec<(TyId, bool, bool)> =
            params.iter().map(|p| (p.ty, p.optional, p.rest)).collect();
        let key = TyKey::Function(key_params, ret);
        self.intern_key(key, || TyData::Function(super::FunctionSig { params, ret }))
    }

    /// Intern an **expression object literal** type; properties are
    /// canonicalized by name.
    ///
    /// Duplicate names collapse to the **last** occurrence, including that
    /// occurrence's value and optionality: DevEco's bundled TypeScript
    /// resolves a duplicate property in an object literal expression to the
    /// last declaration (`{ a: 1, a: 'x' }` has type `{ a: string }` —
    /// `checker.getTypeAtLocation` oracle probe on the committed
    /// `26.0.0.821` compiler), and the runtime object literal value follows
    /// the same rule. A stable sort keeps duplicates adjacent in insertion
    /// order, so the surviving property is deterministic.
    ///
    /// A *type literal* is the opposite context; use
    /// [`TyInterner::type_literal`] there.
    ///
    /// The property list is the member set **in full** (the literal is closed):
    /// use [`TyInterner::open_object_literal`] for an expression literal with a
    /// spread or computed member.
    pub fn object_literal(&self, props: Vec<ObjectProp>) -> TyId {
        self.object_type(props, Vec::new(), DuplicateWinner::Last, false, true)
    }

    /// Intern an **expression object literal** whose property set is **open**:
    /// a spread (`{ ...base }`) or a computed (`{ [k]: v }`) member means the
    /// named properties are only a lower bound, because the reference merges
    /// the spread source's own properties in ( D2, probed against
    /// `26.0.0.821`). The named properties are still interned — they feed the
    /// excess/missing-property clauses — but no member of the literal may be
    /// called **provably absent**, so the verdict refuses it (fail closed).
    pub fn open_object_literal(&self, props: Vec<ObjectProp>) -> TyId {
        self.object_type(props, Vec::new(), DuplicateWinner::Last, true, true)
    }

    /// Intern a **type literal** type: the member list of a type-literal body
    /// (`type T = { … }`, an inline `{ … }` annotation), which is the shape an
    /// interface body follows as well. Properties are canonicalized by name
    /// exactly like [`TyInterner::object_literal`], but a duplicate name
    /// collapses to the **first** occurrence. A type literal is always closed
    /// (there is no spread in a type position).
    ///
    /// Probe evidence (DevEco Studio `26.0.0.821`, bundled customized
    /// TypeScript 4.9.5, `compilerSha256`
    /// `a5edb97f…69d514`, `ts.createProgram` + `checker.getTypeAtLocation`,
    /// `ScriptKind.ETS`, `strict`, `lib.esnext.d.ts`; scripts in
    /// `/tmp/hapx-n2-probe/probe*.js`, see the module docs of
    /// [`crate::analysis::type_members`] for the raw records):
    ///
    /// * `declare const t: T` with `type T = { a: number; a: string }` types
    ///   `t.a` as `number` (the first declaration) and `t` as `{ a: number }`;
    /// * `interface I { x: number; x: string }` types `i.x` as `number`;
    /// * optionality is taken from the first declaration too
    ///   (`{ a: number; a?: string }` types `a` as `number`, not
    ///   `number | undefined`).
    ///
    /// The reference also reports TS 2300 on every duplicated member name and
    /// TS 2717 on a later property whose type differs; those diagnostics come
    /// from [`crate::analysis::type_members`], not from this constructor.
    ///
    /// The canonical [`TyData::ObjectLiteral`] shape is shared with
    /// [`TyInterner::object_literal`]: a property list without duplicates
    /// interns to one [`TyId`] through either constructor, and a duplicate
    /// list interns to the same id as the plain list of its surviving
    /// occurrences.
    pub fn type_literal(&self, props: Vec<ObjectProp>) -> TyId {
        self.object_type(props, Vec::new(), DuplicateWinner::First, false, true)
    }

    /// Intern a **type literal** that writes index signatures
    /// (`{ [k: string]: number }`, optionally beside properties).
    ///
    /// The signatures travel with the literal because the reference spells them
    /// in a `has no call/construct signatures` elaboration; nothing here
    /// decides what a read through one answers, so every relation that meets a
    /// literal carrying them stays [`Verdict::Unknown`]
    /// ([`crate::analysis::ty::is_assignable`]).
    pub fn type_literal_with_index_signatures(
        &self,
        props: Vec<ObjectProp>,
        index: Vec<IndexSignature>,
    ) -> TyId {
        self.object_type(props, index, DuplicateWinner::First, false, true)
    }

    /// Intern a type literal whose **members cannot all be spelled**
    /// (`{ m(): void }`, `{ readonly a: number }`).
    ///
    /// The properties are real — every relation reads them — but no message may
    /// render the literal, because this stage would print a different type than
    /// the reference (`m: () => void` instead of `m(): void`, or a missing
    /// `readonly`). The flag travels in the interned shape so the renderer can
    /// refuse without a second source of truth.
    pub fn type_literal_with_unprintable_members(
        &self,
        props: Vec<ObjectProp>,
        index: Vec<IndexSignature>,
    ) -> TyId {
        self.object_type(props, index, DuplicateWinner::First, false, false)
    }

    /// Shared canonicalization for the two object contexts: sort by name, then
    /// collapse each duplicate run to the occurrence `winner` selects. `open`
    /// records whether the property list is a lower bound (an expression
    /// literal with a spread/computed member) or the whole member set.
    fn object_type(
        &self,
        mut props: Vec<ObjectProp>,
        index: Vec<IndexSignature>,
        winner: DuplicateWinner,
        open: bool,
        renderable: bool,
    ) -> TyId {
        props.sort_by(|a, b| a.name.cmp(&b.name));
        match winner {
            DuplicateWinner::Last => {
                let mut deduped: Vec<ObjectProp> = Vec::with_capacity(props.len());
                for prop in props {
                    if deduped
                        .last()
                        .is_some_and(|previous: &ObjectProp| previous.name == prop.name)
                    {
                        deduped.pop();
                    }
                    deduped.push(prop);
                }
                props = deduped;
            }
            DuplicateWinner::First => {
                // `dedup_by` keeps the first element of each equal run; the
                // sort is stable, so "first" is the first occurrence in the
                // caller's list.
                props.dedup_by(|later, first| later.name == first.name);
            }
        }
        let key_props: Vec<(Box<str>, TyId, bool)> = props
            .iter()
            .map(|p| (p.name.clone(), p.ty, p.optional))
            .collect();
        let key_index: Vec<(Box<str>, TyId, TyId, bool)> = index
            .iter()
            .map(|signature| {
                (
                    signature.name.clone(),
                    signature.key,
                    signature.value,
                    signature.readonly,
                )
            })
            .collect();
        let key = TyKey::ObjectLiteral(key_props, key_index, open, renderable);
        self.intern_key(key, || {
            TyData::ObjectLiteral(props, index, open, renderable)
        })
    }

    /// Intern the canonical union of `members`; see module docs for the
    /// absorption and ordering rules.
    pub fn union(&self, members: Vec<TyId>) -> TyId {
        let mut flat: Vec<TyId> = Vec::with_capacity(members.len());
        for member in members {
            self.with_data(member, |data| match data {
                TyData::Union(inner) => flat.extend(inner.iter().copied()),
                _ => flat.push(member),
            });
        }
        let mut has_error = false;
        let mut has_unknown = false;
        for member in &flat {
            self.with_data(*member, |data| match data {
                TyData::Error => has_error = true,
                TyData::Unknown => has_unknown = true,
                _ => {}
            });
        }
        if has_error {
            return self.error();
        }
        if has_unknown {
            return self.unknown();
        }
        flat.retain(|member| !self.with_data(*member, |data| matches!(data, TyData::Never)));

        let mut members = flat;
        // Canonical order is the structural preorder (`preorder`), a total
        // order over interned shapes that never renders a member to text and
        // never depends on interning order.
        members.sort_by(|a, b| preorder(self, *a, *b));
        members.dedup_by(|a, b| a == b);

        match members.len() {
            0 => self.never(),
            1 => members.remove(0),
            _ => {
                let key = TyKey::Union(members.clone());
                self.intern_key(key, || TyData::Union(members))
            }
        }
    }

    /// Intern the canonical intersection of `members`; see module docs for
    /// the absorption and ordering rules.
    pub fn intersection(&self, members: Vec<TyId>) -> TyId {
        if members.is_empty() {
            return self.never();
        }
        let mut flat: Vec<TyId> = Vec::with_capacity(members.len());
        for member in members {
            self.with_data(member, |data| match data {
                TyData::Intersection(inner) => flat.extend(inner.iter().copied()),
                _ => flat.push(member),
            });
        }
        let has_error = flat
            .iter()
            .any(|member| self.with_data(*member, |data| matches!(data, TyData::Error)));
        if has_error {
            return self.error();
        }
        let has_never = flat
            .iter()
            .any(|member| self.with_data(*member, |data| matches!(data, TyData::Never)));
        if has_never {
            return self.never();
        }
        flat.retain(|member| !self.with_data(*member, |data| matches!(data, TyData::Unknown)));
        if flat.is_empty() {
            return self.unknown();
        }

        let mut members = flat;
        members.sort_by(|a, b| preorder(self, *a, *b));
        members.dedup_by(|a, b| a == b);

        match members.len() {
            1 => members.remove(0),
            _ => {
                let key = TyKey::Intersection(members.clone());
                self.intern_key(key, || TyData::Intersection(members))
            }
        }
    }

    pub fn reference(&self, path: &str, args: Vec<TyId>) -> TyId {
        let path: Box<str> = path.into();
        let key = TyKey::Reference(path.clone(), args.clone());
        self.intern_key(key, || TyData::Reference(TypeReference { path, args }))
    }

    pub fn type_parameter(&self, name: &str, constraint: Option<TyId>) -> TyId {
        let name: Box<str> = name.into();
        let key = TyKey::TypeParameter(name.clone(), constraint);
        self.intern_key(key, || {
            TyData::TypeParameter(TypeParameter { name, constraint })
        })
    }
}

/// Canonical decimal form for a bigint literal, or `None` if malformed.
fn normalize_bigint(digits: &str) -> Option<Box<str>> {
    let (negative, rest) = match digits.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, digits),
    };
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let trimmed = rest.trim_start_matches('0');
    let canonical = if trimmed.is_empty() {
        "0".to_string()
    } else if negative {
        format!("-{trimmed}")
    } else {
        trimmed.to_string()
    };
    Some(canonical.into())
}

/// Variant rank used as a deterministic tiebreak when two distinct types
/// share a display string (e.g. `Reference("T")` vs `TypeParameter("T")`).
fn rank(data: &TyData) -> u8 {
    match data {
        TyData::Error => 0,
        TyData::Unknown => 1,
        TyData::Never => 2,
        TyData::Void => 3,
        TyData::Null => 4,
        TyData::Undefined => 5,
        TyData::Boolean => 6,
        TyData::Number => 7,
        TyData::String => 8,
        TyData::BigInt => 9,
        TyData::Symbol => 10,
        TyData::Object => 11,
        TyData::BoolLiteral(_) => 12,
        TyData::NumberLiteral(_) => 13,
        TyData::StringLiteral(_) => 14,
        TyData::BigIntLiteral(_) => 15,
        TyData::Union(_) => 16,
        TyData::Intersection(_) => 17,
        TyData::Array(_) => 18,
        TyData::Tuple(_) => 19,
        TyData::Function(_) => 20,
        TyData::ObjectLiteral(..) => 21,
        TyData::Reference(_) => 22,
        TyData::TypeParameter(_) => 23,
    }
}

/// Canonical **preorder** order over interned shapes.
///
/// This is the key that canonicalizes union and intersection members. It is a
/// lexicographic walk over a fixed component sequence per variant — variant
/// rank first, then the variant's components in a fixed order, recursing
/// depth-first — so comparing two ids is comparing their canonical preorder
/// serializations. That makes it a total order which never depends on
/// interning or insertion order and never renders a member to text. (The
/// previous key was the member's display string; it cost one render per member
/// per union and, past the display budget, was not injective.)
///
/// Equal ids compare `Equal` immediately — hash-consing keeps structurally
/// equal subtrees on one id — so `dedup_by` after the sort removes exactly the
/// duplicate members. The walk uses an explicit work stack and borrows shapes
/// through [`TyInterner::with_data2`], so it cannot overflow the stack and
/// never clones a payload.
fn preorder(t: &TyInterner, a: TyId, b: TyId) -> Ordering {
    enum Step {
        /// Compare two ids: variant rank first, then the shape components.
        Pair(TyId, TyId),
        /// Compare two names (object properties, reference paths, type
        /// parameters).
        Text(Box<str>, Box<str>),
        /// Compare two optionality flags.
        Opt(bool, bool),
        /// Compare two optional ids; `None` orders before `Some`.
        OptPair(Option<TyId>, Option<TyId>),
        /// Compare two element counts, processed after the element pairs.
        SeqLen(usize, usize),
    }

    if a == b {
        return Ordering::Equal;
    }
    let mut stack = vec![Step::Pair(a, b)];
    while let Some(step) = stack.pop() {
        let ordering = match step {
            Step::Text(l, r) => l.cmp(&r),
            Step::Opt(l, r) => l.cmp(&r),
            Step::SeqLen(l, r) => l.cmp(&r),
            Step::OptPair(l, r) => match (l, r) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Less,
                (Some(_), None) => Ordering::Greater,
                (Some(lc), Some(rc)) => {
                    stack.push(Step::Pair(lc, rc));
                    Ordering::Equal
                }
            },
            Step::Pair(l, r) => {
                if l == r {
                    Ordering::Equal
                } else {
                    // The closure decides the pair or answers `None` when the
                    // components tie and the walk must continue; child steps
                    // are pushed onto `stack`. Shapes are borrowed, never
                    // cloned.
                    let decided = t.with_data2(l, r, |dl, dr| {
                        let rank_order = rank(dl).cmp(&rank(dr));
                        if rank_order != Ordering::Equal {
                            return Some(rank_order);
                        }
                        match (dl, dr) {
                            (TyData::Error, TyData::Error)
                            | (TyData::Unknown, TyData::Unknown)
                            | (TyData::Never, TyData::Never)
                            | (TyData::Void, TyData::Void)
                            | (TyData::Null, TyData::Null)
                            | (TyData::Undefined, TyData::Undefined)
                            | (TyData::Boolean, TyData::Boolean)
                            | (TyData::Number, TyData::Number)
                            | (TyData::String, TyData::String)
                            | (TyData::BigInt, TyData::BigInt)
                            | (TyData::Symbol, TyData::Symbol)
                            | (TyData::Object, TyData::Object) => {}
                            (TyData::BoolLiteral(lv), TyData::BoolLiteral(rv)) => {
                                return Some(lv.cmp(rv));
                            }
                            (TyData::NumberLiteral(lv), TyData::NumberLiteral(rv)) => {
                                // Both values are finite (the constructor
                                // rejects non-finite input), and `-0.0` never
                                // reaches an interned literal.
                                return Some(lv.partial_cmp(rv).unwrap_or(Ordering::Equal));
                            }
                            (TyData::StringLiteral(lv), TyData::StringLiteral(rv)) => {
                                return Some(lv.cmp(rv));
                            }
                            (TyData::BigIntLiteral(lv), TyData::BigIntLiteral(rv)) => {
                                return Some(lv.cmp(rv));
                            }
                            (TyData::Union(lv), TyData::Union(rv))
                            | (TyData::Intersection(lv), TyData::Intersection(rv)) => {
                                stack.push(Step::SeqLen(lv.len(), rv.len()));
                                for (lm, rm) in lv.iter().zip(rv.iter()).rev() {
                                    stack.push(Step::Pair(*lm, *rm));
                                }
                            }
                            (TyData::Array(le), TyData::Array(re)) => {
                                stack.push(Step::Pair(*le, *re));
                            }
                            (TyData::Tuple(lf), TyData::Tuple(rf)) => {
                                stack.push(Step::SeqLen(lf.len(), rf.len()));
                                for (lfield, rfield) in lf.iter().zip(rf.iter()).rev() {
                                    stack.push(Step::Opt(lfield.optional, rfield.optional));
                                    stack.push(Step::Pair(lfield.ty, rfield.ty));
                                }
                            }
                            (TyData::Function(lf), TyData::Function(rf)) => {
                                stack.push(Step::SeqLen(lf.params.len(), rf.params.len()));
                                stack.push(Step::Pair(lf.ret, rf.ret));
                                for (lparam, rparam) in lf.params.iter().zip(rf.params.iter()).rev()
                                {
                                    stack.push(Step::Opt(lparam.rest, rparam.rest));
                                    stack.push(Step::Opt(lparam.optional, rparam.optional));
                                    stack.push(Step::Pair(lparam.ty, rparam.ty));
                                }
                            }
                            (
                                TyData::ObjectLiteral(lp, li, lo, lr),
                                TyData::ObjectLiteral(rp, ri, ro, rr),
                            ) => {
                                // Openness and renderability are part of the
                                // shape: a closed and an open literal, or a
                                // printable and an unprintable one, with the same
                                // properties must not compare equal.
                                stack.push(Step::Opt(*lr, *rr));
                                stack.push(Step::Opt(*lo, *ro));
                                stack.push(Step::SeqLen(li.len(), ri.len()));
                                for (lsig, rsig) in li.iter().zip(ri.iter()).rev() {
                                    stack.push(Step::Opt(lsig.readonly, rsig.readonly));
                                    stack.push(Step::Pair(lsig.value, rsig.value));
                                    stack.push(Step::Pair(lsig.key, rsig.key));
                                    stack.push(Step::Text(lsig.name.clone(), rsig.name.clone()));
                                }
                                stack.push(Step::SeqLen(lp.len(), rp.len()));
                                for (lprop, rprop) in lp.iter().zip(rp.iter()).rev() {
                                    stack.push(Step::Opt(lprop.optional, rprop.optional));
                                    stack.push(Step::Pair(lprop.ty, rprop.ty));
                                    stack.push(Step::Text(lprop.name.clone(), rprop.name.clone()));
                                }
                            }
                            (TyData::Reference(lr), TyData::Reference(rr)) => {
                                stack.push(Step::SeqLen(lr.args.len(), rr.args.len()));
                                for (larg, rarg) in lr.args.iter().zip(rr.args.iter()).rev() {
                                    stack.push(Step::Pair(*larg, *rarg));
                                }
                                stack.push(Step::Text(lr.path.clone(), rr.path.clone()));
                            }
                            (TyData::TypeParameter(lp), TyData::TypeParameter(rp)) => {
                                stack.push(Step::OptPair(lp.constraint, rp.constraint));
                                stack.push(Step::Text(lp.name.clone(), rp.name.clone()));
                            }
                            // Rank is a bijection over variants, so equal
                            // ranks imply the same variant above.
                            _ => {}
                        }
                        None
                    });
                    match decided {
                        Some(ordering) => return ordering,
                        None => Ordering::Equal,
                    }
                }
            }
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `TyKey::of` is the exact inverse of the constructors' canonicalization:
    /// re-interning every stored shape answers the id the constructor gave it
    /// That is the premise of the portable type table —
    /// an imported shape lands on the same `TyId` hash-consing would have
    /// produced, so a cached answer can never fabricate a distinct type for a
    /// shape this interner already holds.
    #[test]
    fn import_canonical_reproduces_the_constructor_id() {
        let types = TyInterner::new();
        let number = types.number();
        let text = types.string();
        let ids = vec![
            types.error(),
            types.unknown(),
            types.never(),
            types.void(),
            types.null(),
            types.undefined(),
            types.boolean(),
            number,
            text,
            types.bigint(),
            types.symbol(),
            types.object(),
            types.bool_literal(true),
            types.number_literal(1.5),
            types.number_literal(-0.0),
            types.string_literal("go"),
            types.bigint_literal("007"),
            types.array(number),
            types.tuple(vec![
                TupleField {
                    ty: number,
                    optional: false,
                },
                TupleField {
                    ty: text,
                    optional: true,
                },
            ]),
            types.function(
                vec![
                    FnParam {
                        ty: number,
                        optional: false,
                        rest: false,
                    },
                    FnParam {
                        ty: types.array(text),
                        optional: false,
                        rest: true,
                    },
                ],
                types.union(vec![number, types.null()]),
            ),
            types.object_literal(vec![
                ObjectProp {
                    name: "a".into(),
                    ty: number,
                    optional: false,
                },
                ObjectProp {
                    name: "a".into(),
                    ty: text,
                    optional: true,
                },
            ]),
            types.open_object_literal(vec![ObjectProp {
                name: "b".into(),
                ty: number,
                optional: true,
            }]),
            types.type_literal(vec![ObjectProp {
                name: "c".into(),
                ty: text,
                optional: false,
            }]),
            types.intersection(vec![number, text]),
            types.union(vec![number, text, types.string_literal("x")]),
            types.reference("Map", vec![text, number]),
            types.type_parameter("T", Some(number)),
            types.type_parameter("U", None),
        ];
        // Read every shape out first: `with_data` borrows the arena, and
        // interning takes a mutable borrow of it.
        let shapes: Vec<(TyId, TyData)> = ids
            .iter()
            .map(|&id| (id, types.with_data(id, |data| data.clone())))
            .collect();
        for (id, shape) in shapes {
            assert_eq!(
                types.import_canonical(shape),
                id,
                "a stored shape re-interns to its own id"
            );
        }
    }
}
