//! Body inference v1 (ra-architecture §3.4, gap plan task package N4):
//! computes the type of every lowered expression and pattern of a def's
//! body, plus the def's return-type summary, over the interned type core
//! (`analysis::ty`).
//!
//! Inference is a pure per-request computation: `infer_def` takes a lowered
//! [`BodyMap`] and a fresh [`TyInterner`], walks the body's arenas with a
//! lexical environment, and fills POD side maps (`ExprId`/`PatId` →
//! `TyId`). The **body map** is shared across requests since (the
//! host-owned semantic cache's body stage), but the inference results are not:
//! their `TyId`s are relative to the query's interner, so a cross-interner reuse
//! would fabricate type identity. Results are therefore recomputed per request;
//! `QueryKind::Inference` records that work, and follow-up owns the
//! design that would memoize `(InferenceResult, TyInterner)` with a
//! visible-surface key.
//!
//! Semantics (v1 decisions, conservative where the reference behavior is
//! not yet probed — see the report notes):
//!
//! * **widening** — `const` bindings keep their literal types; `let`/`var`
//!   widen number/string/boolean/bigint literals to their primitives
//!   (including union members). `null`/`undefined` never widen
//!   (strict-null-checks alignment).
//! * **expected type** — annotated declarators and annotated return types
//!   propagate down as context types, widening literals in those positions
//!   (`const x: number = 1` reads as `number`); annotations win for the
//!   binding.
//! * **operators** — conservative: arithmetic over number-ish operands gives
//!   `number`, over two bigints gives `bigint`; any string operand makes `+`
//!   produce `string`; comparisons give `boolean`; `&&`/`||`/`??` union
//!   their sides. Everything else recovers to `error` instead of fabricating
//!   a plausible type. (TS keeping `1 + 2` as literal `3` is deliberately
//!   simplified to `number`.)
//! * **calls** — a known function type yields its return type; an overload
//!   group is resolved by the deterministic, fail-closed selection of
//!   [`crate::analysis::ty::overload`]. Two sources feed that one selection:
//!   a same-scope `function` group whose candidates are the
//!   group's **bodyless** declarations (the implementation is never a
//!   candidate), and a project-source class **method or constructor** group
//!   the receiver's declaration answers through the nominal
//!   environment ([`NominalEnv`]). Each candidate is instantiated with the
//!   call site's type arguments (or the types inferred from the arguments)
//!   before the arity/optional/rest/assignability ranking; the selected
//!   candidate's instantiated return type is the call's type. The group and
//!   its selection are recorded in [`InferenceResult::call_overloads`] (the
//!   shared query's one representation, consumed by signature help), and a
//!   group the model cannot decide (`ambiguous`, `no-match`, an undecidable
//!   relation, an exhausted budget) answers `unknown` instead of the first
//!   declaration. Unknown callees stay `unknown`, non-function callees recover
//!   to `error`. Beside the selection, every call and `new` site records a
//!   [`CallTarget`] — the one
//!   [`CallTargetVerdict`] saying
//!   whether the callee can definitely be called/constructed, plus the
//!   instantiated signature the site relates its arguments to — so the type
//!   stage publishes TS 2349/2351 and checks arguments against **that** one
//!   answer instead of classifying the callee or re-selecting a signature.
//! * **member access** — object-literal properties resolve by name; a
//!   missing property on a known object literal is an `error`, receivers
//!   whose members are not modeled yet (references, arrays) give `unknown`.
//!   Optional chains union `undefined`.
//! * **flow-sensitive narrowing** — a binding read inside a
//!   branch is the type the branch's condition proves: `typeof x === 's'`,
//!   `x === null`/`undefined`, truthiness, `x instanceof C`, a literal or
//!   discriminant-property equality, and the negation every `if` after an
//!   early `return` leaves behind. The fact language lives in
//!   [`crate::analysis::flow`], the type filter in
//!   [`crate::analysis::ty::narrowing`]; the result is written into this
//!   def's [`InferenceResult::expr_tys`], which is the one shared query every
//!   consumer (hover, completion, signature help, diagnostics) reads. An
//!   unsupported shape, a recovery base or an exhausted budget narrows
//!   nothing and is recorded in [`InferenceResult::narrowing`] instead of
//!   guessed.
//! * **error containment** — recovery types never panic and stay local;
//!   conditional branches ignore a failed condition so one bad operand does
//!   not poison the whole body.
//! * **self-reference** — resolving a def already being inferred answers
//!   `unknown`, so self-referential initializers and recursive functions
//!   terminate.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use crate::analysis::body::{
    BinOp, Body, BodyMap, BodyOwner, BodySourceMap, Callable, DeclKind, Declarator, DefWithBody,
    Expr, ExprId, Lit, Param, Pat, PatId, TypeParamDecl, TypeRef, TypeRefId, UnaryOp,
};
use crate::analysis::def_map::Space;
use crate::analysis::flow::{self, Atom, Fact};
use crate::analysis::inference_memo::{CachedInference, DefInferenceKey, InferenceMemo};
use crate::analysis::item_tree::LocalId;
use crate::analysis::member_lookup::{MemberLookup, lookup};
use crate::analysis::query::{LoweredFile, QueryCounters, QueryKind};
use crate::analysis::sdk_surface::SurfaceType;
use crate::analysis::ty::TypeofKind;
use crate::analysis::ty::narrowing::{
    self, MemberProbe, NarrowBudget, NarrowOp, NarrowReason, ShortCircuit,
};
use crate::analysis::ty::overload::{self, Candidate, OverloadBudget};
use crate::analysis::ty::{
    CallTargetVerdict, DeclOrigin, FnParam, FunctionSig, Indeterminate, NoNominal, NominalEnv,
    NominalSignature, ObjectProp, TupleField, TyData, TyId, TyInterner, TypeReference, Verdict,
    callable, instantiate, is_assignable,
};
use crate::base_db::FileId;
use crate::syntax::ast::ItemKind;
use crate::syntax::{ParseConfig, parse_with_config};
use crate::text::{TextPosition, TextRange};

use super::sdk_types::{NominalValueEnv, SdkTypeEnv, surface_type_of};

/// One argument's contribution to a declared type parameter: the parameter
/// index it binds (into `declared`) and the type inferred for it.
///
/// Only a *direct* occurrence counts. `x: T` takes the argument's own type;
/// `xs: T[]` and `xs: Array<T>` take the element type of an array argument.
/// Anything else — an object literal's property, a nested callback, a union
/// member — returns `None`, which leaves that position contributing nothing
/// rather than a guess.
fn direct_inference(
    types: &TyInterner,
    param_ty: TyId,
    argument_ty: TyId,
    declared: &[(Box<str>, Option<TyId>)],
) -> Option<(usize, TyId)> {
    // `x: T` — the argument's own type.
    if let Some(index) = parameter_position(types, param_ty, declared) {
        return Some((index, argument_ty));
    }
    // `xs: T[]` / `xs: Array<T>` — the element type of an array argument.
    let index = parameter_position(types, element_of(types, param_ty)?, declared)?;
    let element = element_of(types, argument_ty)?;
    Some((index, element))
}

/// The declaration position of `ty` when it is exactly a type parameter.
fn parameter_position(
    types: &TyInterner,
    ty: TyId,
    declared: &[(Box<str>, Option<TyId>)],
) -> Option<usize> {
    types.with_data(ty, |data| match data {
        TyData::TypeParameter(parameter) => position_of(declared, &parameter.name),
        _ => None,
    })
}

/// The element type of an array-shaped type: `T[]`, `Array<T>` or
/// `ReadonlyArray<T>`.
fn element_of(types: &TyInterner, ty: TyId) -> Option<TyId> {
    types.with_data(ty, |data| match data {
        TyData::Array(element) => Some(*element),
        TyData::Reference(reference) => reference_element(reference),
        _ => None,
    })
}

/// The element type `reference` denotes when it is `Array<T>` or
/// `ReadonlyArray<T>`. One rule, shared by the annotation-shape reader
/// ([`element_of`]) and element access ([`Context::element_ty`]).
fn reference_element(reference: &TypeReference) -> Option<TyId> {
    match reference.args.as_slice() {
        [element] if matches!(reference.path.as_ref(), "Array" | "ReadonlyArray") => Some(*element),
        _ => None,
    }
}

/// The declaration position of the type parameter named `name`.
fn position_of(declared: &[(Box<str>, Option<TyId>)], name: &str) -> Option<usize> {
    declared
        .iter()
        .position(|(declared, _)| declared.as_ref() == name)
}

/// Whether `ty` is exactly the type parameter `name`.
fn is_type_parameter(types: &TyInterner, ty: TyId, name: &str) -> bool {
    types.with_data(
        ty,
        |data| matches!(data, TyData::TypeParameter(parameter) if parameter.name.as_ref() == name),
    )
}

/// The smallest number of explicit type arguments a call may write for
/// `decls`: one past the last parameter that carries no `= Default` clause.
///
/// The reference's own rule (TS 4.9 `getMinTypeArgumentCount`): a defaulted
/// parameter may be omitted, so `f<number>(1)` is legal against
/// `<T, U = string>`, while a *required* one may not (`f()` against `<T, U =
/// string>` is `Expected 1-2 type arguments, but got 0.`). A required
/// parameter after a defaulted one is a grammar error elsewhere; the count
/// then follows the last required position, which is the conservative
/// reading.
fn minimum_type_arguments(decls: &[TypeParamDecl]) -> usize {
    decls
        .iter()
        .rposition(|decl| !decl.has_default)
        .map_or(0, |position| position + 1)
}

/// Whether `ty` contains an unresolved sentinel — a recovery type or a type
/// parameter inference did not bind. An argument that carries one proves
/// nothing about the instantiation.
fn contains_unresolved(types: &TyInterner, ty: TyId) -> bool {
    let mut visited: HashSet<TyId> = HashSet::new();
    let mut stack = vec![ty];
    while let Some(current) = stack.pop() {
        if !visited.insert(current) {
            continue;
        }
        let unresolved = types.with_data(current, |data| match data {
            TyData::Error | TyData::Unknown | TyData::TypeParameter(_) => true,
            TyData::Union(members) | TyData::Intersection(members) => {
                stack.extend(members.iter().copied());
                false
            }
            TyData::Array(element) => {
                stack.push(*element);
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
            TyData::Never
            | TyData::Void
            | TyData::Null
            | TyData::Undefined
            | TyData::Boolean
            | TyData::Number
            | TyData::String
            | TyData::BigInt
            | TyData::Symbol
            | TyData::Object
            | TyData::BoolLiteral(_)
            | TyData::NumberLiteral(_)
            | TyData::StringLiteral(_)
            | TyData::BigIntLiteral(_) => false,
        });
        if unresolved {
            return true;
        }
    }
    false
}

/// How many `const g = f;` renamings a callee's declaration search follows
/// before giving up. Nothing in a real source chains more than a handful.
const MAX_VALUE_ALIAS_DEPTH: usize = 8;

/// How many module-level `type` aliases one annotation may expand through
/// (`type A = B; type B = C; …`) before the chain is refused. A chain longer
/// than this — and a cycle, which the same stack detects — keeps the
/// fail-closed [`TyData::Reference`] reading instead of expanding forever.
const MAX_ALIAS_EXPANSION_DEPTH: usize = 16;

/// How many flow facts one inference **query** may apply before further facts
/// are refused (and recorded) as `budget-exhausted`. The bound is per query,
/// not per def: nested defs and on-demand inference share the ledger, so a
/// pathological body cannot make narrowing unbounded.
const MAX_NARROW_APPLICATIONS: usize = 4096;

/// The inferred types of one def's body.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct InferenceResult {
    /// Type per expression id.
    pub expr_tys: Vec<TyId>,
    /// Type per pattern id.
    pub pattern_tys: Vec<TyId>,
    /// The body's `return` statements, in source order.
    pub returns: Vec<ReturnAt>,
    /// The widened union of the returns (`None` when the body has no
    /// `return` statements; the function's return type is then `void`).
    pub return_summary: Option<TyId>,
    /// The expression that declared each queried name binding inside this
    /// body (a declarator initializer or a nested function declaration), so
    /// the POD façade resolves a callee's parameter list through the same
    /// lexical binding inference used instead of re-deriving scopes.
    pub origins: HashMap<ExprId, ExprId>,
    /// Per expression id: a plain name read whose type is the reference's own
    /// narrowed type for the flow facts that hold at this position — an
    /// in-force override produced by a fact the model narrows *exactly*
    /// (see `Narrowed::exact`), whether it refined the type or evaluated a
    /// nullish comparison that removed nothing. A relation over such a read is
    /// checked over that answer; a read the flow model never reached, or one
    /// only a fact it narrows more weakly than the reference decided, keeps the
    /// declared-union guard.
    pub narrowed_reads: Vec<bool>,
    /// Per expression id: whether the binding a plain name read resolved to was
    /// **written** before this position ([`Frame::reassigned`], set by
    /// [`Context::invalidate_narrowing`]). The reference's type for such a read
    /// is the *assigned* type. records that type where the write's
    /// shape is provable (a traceable right-hand side, a plain binding, no
    /// callable barrier), but this flag stays the conservative marker for every
    /// write it does not: the declared type is never assumed to be the value's
    /// type here.
    pub reassigned_reads: Vec<bool>,
    /// Per expression id: whether the binding a plain name read resolved to is
    /// one the flow model **never engaged** ([`Frame::engaged`]) — no fact was
    /// applied to it and no condition mentioning it was read. The read then
    /// observes exactly its declared type, with no narrowing the reference
    /// could hold and this model could not name.
    pub declared_only_reads: Vec<bool>,
    /// Per expression id: the pattern that declared the binding a plain name
    /// read resolved to, when the pattern wrote an annotation. Interning a
    /// union loses the declaration's member order (canonical structural
    /// order), so a message that must name the read the way the source wrote
    /// it reads the annotation through this pattern — after checking that the
    /// read still observes exactly the declared type.
    ///
    /// This is recorded for every annotated name read, decided or not: a fact
    /// that removed nothing (`NarrowReason::NoOverlap`) leaves the read on the
    /// declared type while still being a decision, and that read needs the
    /// declaration's order just as much.
    pub declared_reads: Vec<Option<PatId>>,
    /// Per expression id: the **declaration** whose binding this plain name
    /// read may observe unassigned on a reachable path (reference TS 2454,
    /// The entry is the declaring pattern's own name range, not
    /// the read's: the checker anchors the report on the read and reads the
    /// declaration to stay silent where the declaration itself exempts the
    /// binding (`let x!: T`).
    ///
    /// A read is recorded only where the reference's own condition holds: the
    /// binding is declared in the read's flow container without an
    /// initializer, its declared type admits neither `undefined` nor
    /// `any`/`unknown`/`void`, and some reachable path reaches the read
    /// without assigning it. Everything the bounded model cannot prove stays
    /// `None`, which is the fail-closed direction — no report rather than a
    /// guessed one.
    pub unassigned_reads: Vec<Option<TextRange>>,
    /// Per expression id: a non-optional member read whose type the model can
    /// claim is the reference's own type **at this position**.
    ///
    /// A union-typed read straddling a relation's target is not related
    /// directly: an unmodelled flow fact may have narrowed the value to the
    /// member that fits, and reporting the declared union would fabricate a
    /// TS 2322 the reference does not print (see
    /// `ty::diagnostics::Context::narrowing_may_apply`). This flag is the
    /// positive half of that guard for one shape: a member projection the
    /// shared inference query computed **exactly** — every constituent of the
    /// receiver's union answered a known member type — over a receiver this
    /// model can prove no flow fact could have narrowed (see
    /// `Context::member_read_is_decided`). A read the model only knows more
    /// weakly (a named interface's member, an unresolved sentinel, a receiver
    /// an unmodelled condition or an assignment could have refined) stays
    /// `false`, so the declared-union guard keeps the relation silent.
    pub decided_member_reads: Vec<bool>,
    /// Per expression id: the **declared** type of a non-optional member read,
    /// projected over the receiver's type at this position **before** any flow
    /// override for the member path applies — the type an assignment to that
    /// member is checked against.
    ///
    /// The reference splits reading a property from writing it: a *read*
    /// observes the flow type of the path (inside `if (!C.instance) { … }` the
    /// property read is `never`), while a **write** relates the value to the
    /// property's declared type on the receiver's apparent type — the very
    /// projection recorded here (`C.instance` is `C`, not `never`). A consumer
    /// that relates an assignment target must read this fact instead of the
    /// target expression's narrowed read type.
    ///
    /// `None` for every expression that is not a non-optional member access: a
    /// plain name target reads [`InferenceResult::declared_reads`] instead, and
    /// an element target's read type is already the declared element type. A
    /// consumer falls back to the read type, which keeps this fact additive.
    pub declared_member_reads: Vec<Option<TyId>>,
    /// Per expression id: the type an override **in force for the same binding
    /// past a callable barrier** gives a plain name read, when one is in force
    /// ([`Context::narrowed_enclosing`]).
    ///
    /// The read's own type still comes from [`Context::narrowed_at`], which
    /// stops at a barrier — this stage's conservative rule for closure reads.
    /// The reference keeps the enclosing refinement there for a name binding,
    /// so a rule that would otherwise report on the visible (wider) type reads
    /// this answer first and stays silent when it has been narrowed (
    /// review). Recorded for names only: a member path read inside a deferred
    /// closure keeps the declared type in the reference too.
    pub enclosing_narrowed_reads: Vec<Option<TyId>>,
    /// Whether **some** assignment in this body wrote a member or element
    /// target (`obj.x = …`), which invalidates no binding but does change a
    /// member read: this stage types `obj.x` from the declaration alone, so
    /// after such a write the read is not the reference's own type. Coarse on
    /// purpose (per body, not per member), and consumed only as a silence
    /// guard.
    pub member_writes: bool,
    /// Per expression id: what a call site resolved about its callee's type
    /// parameters (P4.5a). Keyed by the *call* expression.
    pub call_type_args: Vec<Option<CallTypeArgs>>,
    /// What flow-sensitive narrowing did for this def: how many
    /// facts refined a binding's type, and why the rest were refused. The
    /// ledger is the observable half of the fail-closed contract — a consumer
    /// can tell "no narrowing applied" from "narrowing gave up".
    pub narrowing: NarrowLedger,
    /// What overload selection did for this def: how many call
    /// sites resolved to a unique best candidate, and why the rest were
    /// refused. The ledger is the observable half of the fail-closed
    /// contract — a consumer can tell "no overload group" from "the group
    /// could not be decided".
    pub overloads: OverloadLedger,
    /// Per expression id: the overload group a call site's callee names, the
    /// selected candidate, and the fail-closed outcome. Keyed by the **call**
    /// expression; the POD façade finds the entry by callee expression.
    pub call_overloads: Vec<Option<CallOverload>>,
    /// Per expression id: the **call-target verdict** of a call or `new` site
    /// Keyed by the call/`new` expression itself, because the
    /// verdict is about the *site*: one callee expression read as a call and
    /// as a `new` target answers differently (a function type is callable and
    /// is not provably constructable). The signature the site's arguments are
    /// related to stays in [`InferenceResult::call_overloads`] — the overload
    /// query's one selection — and is not copied here.
    ///
    /// A consumer may publish TS 2349/2351 only on the definite negative
    /// verdicts; everything undecided carries its
    /// [`crate::analysis::ty::Indeterminate`] reason rather than a guess.
    pub call_targets: Vec<Option<CallTarget>>,
}

impl InferenceResult {
    /// Visit every interned type this result holds, in a fixed order
    ///
    /// This is the **whole** type surface of an answer: the per-expression and
    /// per-pattern slots, the return summary and its per-return entries, the
    /// declared/enclosing read overrides, the generic instantiation records and
    /// every overload candidate signature. A consumer that moves a result
    /// across interners must go through this list and
    /// [`remap_types`](Self::remap_types) and nothing else — the two are
    /// parallel by construction, which is what makes a portable copy total.
    ///
    /// The order is `expr_tys`, `pattern_tys`, `return_summary`, `returns`,
    /// `declared_member_reads`, `enclosing_narrowed_reads`, `call_type_args`,
    /// `call_overloads`. It is a contract between the two methods, not an
    /// external API: no other code may assume it.
    pub fn collect_types(&self, out: &mut Vec<TyId>) {
        out.extend(self.expr_tys.iter().copied());
        out.extend(self.pattern_tys.iter().copied());
        out.extend(self.return_summary);
        for entry in &self.returns {
            out.extend(entry.ty);
        }
        out.extend(self.declared_member_reads.iter().copied().flatten());
        out.extend(self.enclosing_narrowed_reads.iter().copied().flatten());
        for entry in self.call_type_args.iter().flatten() {
            if let Some(declared) = &entry.declared {
                out.extend(declared.iter().filter_map(|(_, constraint)| *constraint));
            }
            out.extend(entry.args.iter().copied());
            out.extend(entry.mapping.iter().map(|(_, ty)| *ty));
        }
        for entry in self.call_overloads.iter().flatten() {
            for candidate in &entry.candidates {
                out.extend(candidate.signature.params.iter().map(|param| param.ty));
                out.push(candidate.signature.ret);
            }
        }
    }

    /// Rewrite every type slot through `map`, in the order
    /// [`collect_types`](Self::collect_types) lists them.
    ///
    /// A mapping that does not cover the collected count leaves later slots
    /// untouched and therefore yields a result with a foreign id; the one
    /// caller feeds ids one per
    /// collected slot and asserts that count first.
    pub fn remap_types(&mut self, mut map: impl FnMut(TyId) -> TyId) {
        for ty in &mut self.expr_tys {
            *ty = map(*ty);
        }
        for ty in &mut self.pattern_tys {
            *ty = map(*ty);
        }
        self.return_summary = self.return_summary.map(&mut map);
        for entry in &mut self.returns {
            entry.ty = entry.ty.map(&mut map);
        }
        for slot in self.declared_member_reads.iter_mut().flatten() {
            *slot = map(*slot);
        }
        for slot in self.enclosing_narrowed_reads.iter_mut().flatten() {
            *slot = map(*slot);
        }
        for entry in self.call_type_args.iter_mut().flatten() {
            if let Some(declared) = &mut entry.declared {
                for (_, constraint) in declared.iter_mut() {
                    *constraint = constraint.map(&mut map);
                }
            }
            for ty in &mut entry.args {
                *ty = map(*ty);
            }
            for (_, ty) in &mut entry.mapping {
                *ty = map(*ty);
            }
        }
        for entry in self.call_overloads.iter_mut().flatten() {
            for candidate in &mut entry.candidates {
                for param in &mut candidate.signature.params {
                    param.ty = map(param.ty);
                }
                candidate.signature.ret = map(candidate.signature.ret);
            }
        }
    }
}

/// Which side of the call-target question a site asks: a call is
/// classified callable/not-callable, a `new` expression constructable/not.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SiteSide {
    Call,
    Construct,
}

/// One call or `new` site's target verdict, as the shared query computed it
///
/// The instantiated signature a call relates its arguments to is **not**
/// duplicated here: it is the selected candidate of
/// [`InferenceResult::call_overloads`] when the call resolved through a group
/// (that record's `candidates[selected].signature`), and the callee's own
/// function type otherwise. One fact, one place.
#[derive(Debug, Clone, PartialEq)]
pub struct CallTarget {
    /// What the site's callee can definitely be used as.
    pub verdict: CallTargetVerdict,
}

/// The count of applied narrowings and the refusal reasons of one def.
///
/// Reasons are aggregated by their stable word ([`NarrowReason::reason`]) in
/// `degraded`, in first-seen order, so an answer is reproducible.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NarrowLedger {
    /// Facts that produced a strictly narrower type.
    pub applied: usize,
    /// Refusal reasons with their occurrence count, in first-seen order.
    pub degraded: Vec<NarrowDegradation>,
}

/// One refusal reason and how often it occurred.
#[derive(Debug, Clone, PartialEq)]
pub struct NarrowDegradation {
    /// The stable word from [`NarrowReason::reason`], or `"budget-exhausted"`
    /// for the per-def application cap.
    pub reason: &'static str,
    pub count: usize,
}

impl NarrowLedger {
    /// Record one refused fact.
    pub fn record(&mut self, reason: &'static str) {
        match self
            .degraded
            .iter_mut()
            .find(|entry| entry.reason == reason)
        {
            Some(entry) => entry.count += 1,
            None => self.degraded.push(NarrowDegradation { reason, count: 1 }),
        }
    }
}

/// One call site's overload group as the shared query resolved it.
///
/// The **call** expression keys this: the group was gathered for its callee,
/// the ordering selected (or refused) one candidate with the call's argument
/// types, and the call's own type is the selected candidate's instantiated
/// return type. The POD façade finds the entry from the queried callee
/// expression, so signature help reads the same selection the type answer used.
#[derive(Debug, Clone, PartialEq)]
pub struct CallOverload {
    /// The callee expression the group was gathered for.
    pub callee: ExprId,
    /// The candidates' instantiated signatures, in source order.
    pub candidates: Vec<CallOverloadCandidate>,
    /// The selected candidate's position in `candidates`, when the ordering
    /// produced a unique best.
    pub selected: Option<usize>,
    /// The stable outcome word: `"selected"`, or the refusal reason
    /// ([`crate::analysis::ty::OverloadReason::reason`]).
    pub outcome: &'static str,
    /// Where the group's declaration lives, carried from the
    /// declaring member or, for a lowered same-scope `function` group, the
    /// queried project document.
    pub origin: DeclOrigin,
}

/// One candidate of a call site's overload group: its instantiated signature
/// and, when the group was gathered from lowered declarations, the def index
/// that owns the declaration's parameter names and spans.
///
/// The def index is `None` for a group the nominal environment answered (a
/// class method or constructor, ): its declaration is not a lowered
/// body in this map. [`declared`](Self::declared) then carries the
/// declaration's rendered surface text when that text is a
/// faithful declaration surface for the instantiation, so the POD façade can
/// still render the candidate from its declaration rather than from its
/// instantiated signature alone. A lowered candidate carries `declared: None`
/// and keeps rendering through [`def`](Self::def), and so does a nominal
/// candidate whose declaration text spells one of the referenced declaration's
/// type parameters
/// ([`NominalSignature::declared`](crate::analysis::ty::NominalSignature::declared)).
#[derive(Debug, Clone, PartialEq)]
pub struct CallOverloadCandidate {
    /// The lowered def index of the candidate's declaration, when it is one.
    pub def: Option<usize>,
    /// The declaration's rendered surface text, when the candidate did not come
    /// from a lowered body ([`def`](Self::def) is `None`) and that text is a
    /// faithful declaration surface for the instantiation.
    pub declared: Option<crate::analysis::ty::DeclaredSignature>,
    /// The candidate's instantiated signature.
    pub signature: FunctionSig,
    /// Each declared parameter's **name**, in source order, when the group's
    /// declaration named them all.
    ///
    /// Presentation data only: the reference's TS 2769 message spells a
    /// candidate's signature as `(x: number): void`,
    /// so the declared names have to travel beside the instantiated types. A
    /// declaration surface this stage could not name every parameter of — a
    /// nominal candidate, a destructuring binding — carries `None`, which
    /// suppresses that message instead of printing an invented name.
    pub param_names: Option<Vec<Box<str>>>,
}

/// One call site's overload group as the query gathered it: the instantiated
/// candidates the shared selection ranks, plus the declarations the POD façade
/// presents. The two are parallel by construction and are built together, so a
/// selection index always names a presentable candidate.
struct OverloadGroup {
    candidates: Vec<Candidate>,
    declarations: Vec<CallOverloadCandidate>,
    /// Where the group's declaration lives: the declaring member's
    /// own origin for a nominal group, [`DeclOrigin::Project`] for the lowered
    /// same-scope `function` group (it is a body of the queried project
    /// document).
    origin: DeclOrigin,
}

/// The count of resolved overload groups and the refusal reasons of one def.
///
/// Reasons are aggregated by their stable word in `degraded`, in first-seen
/// order, so an answer is reproducible.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct OverloadLedger {
    /// Call sites whose overload group resolved to a unique best candidate.
    pub selected: usize,
    /// Refusal reasons with their occurrence count, in first-seen order.
    pub degraded: Vec<OverloadDegradation>,
}

/// One overload refusal reason and how often it occurred.
#[derive(Debug, Clone, PartialEq)]
pub struct OverloadDegradation {
    /// The stable word from [`crate::analysis::ty::OverloadReason::reason`].
    pub reason: &'static str,
    pub count: usize,
}

impl OverloadLedger {
    /// Record one refused selection.
    pub fn record(&mut self, reason: &'static str) {
        match self
            .degraded
            .iter_mut()
            .find(|entry| entry.reason == reason)
        {
            Some(entry) => entry.count += 1,
            None => self.degraded.push(OverloadDegradation { reason, count: 1 }),
        }
    }
}

/// One call site's type-argument facts (P4.5a).
///
/// [`Self::declared`] is the load-bearing distinction: `Some` means the
/// callee's *declaration* was reached structurally, so its type-parameter
/// count and constraints are known and a mismatch is provable; `None` means
/// only the interned function type is available (an imported callee, a class
/// method, a value typed by a function-type annotation), where a count or
/// constraint report would be invented rather than observed.
#[derive(Debug, Clone, PartialEq)]
pub struct CallTypeArgs {
    /// The callee's declared type parameters in source order, each with its
    /// interned `extends` constraint.
    pub declared: Option<Vec<(Box<str>, Option<TyId>)>>,
    /// The smallest number of explicit type arguments the declaration accepts:
    /// its leading parameters that carry no `= Default` clause. A call may
    /// write fewer arguments than [`Self::declared`] has entries — the
    /// defaulted tail is filled in — which is what makes
    /// `f<number>(1)` legal against `<T, U = string>`.
    pub min_args: usize,
    /// The call's explicit type arguments, interned in source order. Empty
    /// when the source wrote none.
    pub args: Vec<TyId>,
    /// The instantiation actually applied: each declared type parameter bound
    /// to the type substituted for it — an explicit type argument, or (when
    /// the source wrote none) the type inferred from the arguments. Empty when
    /// no substitution ran, which is what keeps the checker reading the
    /// callee's own signature and its declared annotations.
    pub mapping: Vec<(Box<str>, TyId)>,
}

/// A callee declaration's type parameters in source order, each with its
/// interned `extends` constraint, plus the smallest number of type arguments a
/// call may write ([`minimum_type_arguments`]).
type DeclaredTypeParams = (Vec<(Box<str>, Option<TyId>)>, usize);

/// One type-parameter substitution: each declared name bound to the type
/// substituted for it, in declaration order (`T` → `number`). Empty when no
/// substitution ran, which is what keeps every consumer on the callee's own
/// annotations.
type TypeSubstitution = Vec<(Box<str>, TyId)>;

/// A `new` site's file-local constructor group plus the substitution applied to
/// its **one** candidate (empty for a multi-candidate group, where no single
/// substitution describes the group).
type LocalConstructorGroup = (OverloadGroup, TypeSubstitution);

/// What a call or `new` site's **callee declaration** says about the value it
/// denotes, when this file declares that value.
///
/// The interned type cannot answer this: a class *value*, a class *instance* and
/// a class-annotated binding all carry the same [`TyData::Reference`]. The
/// declaration does — the callee's binding, its annotation and the declared
/// signature members are the facts the reference itself reads, and they are all
/// available to the inference entry (`BodyMap`) even though it has no nominal
/// *type* environment.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CalleeNominal {
    /// The class **value**: the constructor object itself (`class A {}`),
    /// including a binding that only names it (`const b = A`).
    ClassValue,
    /// An **ArkUI `struct` value** written as its bare declaration name
    /// (`Index()`). ArkUI's component syntax calls the struct to construct the
    /// component, so the call is legal even though the interned type is the
    /// same reference a class value carries. Only the direct
    /// declaration name answers this; an alias or an annotation keeps the
    /// class/instance semantics below.
    StructValue,
    /// An **instance**: the result of `new A()`, or a binding whose annotation
    /// names a class (an annotation denotes the instance side).
    Instance,
    /// An **interface**, with the signature members it declares.
    Interface { call: bool, construct: bool },
}

impl InferenceResult {
    fn empty() -> InferenceResult {
        InferenceResult {
            expr_tys: Vec::new(),
            pattern_tys: Vec::new(),
            returns: Vec::new(),
            return_summary: None,
            origins: HashMap::new(),
            narrowed_reads: Vec::new(),
            reassigned_reads: Vec::new(),
            declared_only_reads: Vec::new(),
            declared_reads: Vec::new(),
            unassigned_reads: Vec::new(),
            decided_member_reads: Vec::new(),
            declared_member_reads: Vec::new(),
            enclosing_narrowed_reads: Vec::new(),
            member_writes: false,
            call_type_args: Vec::new(),
            narrowing: NarrowLedger::default(),
            overloads: OverloadLedger::default(),
            call_overloads: Vec::new(),
            call_targets: Vec::new(),
        }
    }

    fn new(exprs: usize, patterns: usize, unknown: TyId) -> InferenceResult {
        InferenceResult {
            expr_tys: vec![unknown; exprs],
            pattern_tys: vec![unknown; patterns],
            returns: Vec::new(),
            return_summary: None,
            origins: HashMap::new(),
            narrowed_reads: vec![false; exprs],
            reassigned_reads: vec![false; exprs],
            declared_only_reads: vec![false; exprs],
            declared_reads: vec![None; exprs],
            unassigned_reads: vec![None; exprs],
            decided_member_reads: vec![false; exprs],
            declared_member_reads: vec![None; exprs],
            enclosing_narrowed_reads: vec![None; exprs],
            member_writes: false,
            call_type_args: vec![None; exprs],
            narrowing: NarrowLedger::default(),
            overloads: OverloadLedger::default(),
            call_overloads: vec![None; exprs],
            call_targets: vec![None; exprs],
        }
    }

    /// What the call at `id` resolved about its callee's type parameters.
    pub fn call_type_args(&self, id: ExprId) -> Option<&CallTypeArgs> {
        self.call_type_args.get(id.index())?.as_ref()
    }

    /// The overload group the call at `id` resolved, when it named one.
    pub fn call_overload(&self, id: ExprId) -> Option<&CallOverload> {
        self.call_overloads.get(id.index())?.as_ref()
    }

    /// The call-target verdict of the call or `new` site at `id`, when the
    /// query recorded one.
    pub fn call_target(&self, id: ExprId) -> Option<&CallTarget> {
        self.call_targets.get(id.index())?.as_ref()
    }
}

/// One collected `return` statement. `ty` is `None` for a bare `return;`
/// (its contribution to the summary is `undefined`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReturnAt {
    pub expr: Option<ExprId>,
    pub range: TextRange,
    pub ty: Option<TyId>,
}

/// The POD façade answer: the queried node's type, its canonical display
/// string, and the range it was resolved at.
#[derive(Debug, Clone, PartialEq)]
pub struct TypeAt {
    /// The interned type id (valid within this query's interner).
    pub ty: TyId,
    pub display: String,
    pub range: TextRange,
    /// Whether inference reached a recovery sentinel (`error` or
    /// `unknown`). IDE consumers may omit this answer instead of exposing
    /// an implementation fallback as useful type information.
    pub is_recovery: bool,
    /// Object-literal members, when the queried type has a structural
    /// property set. This keeps the query self-contained: callers never
    /// need access to the private interner that owns `ty`.
    pub members: Option<Vec<TypeMember>>,
    /// The callable signature, when the queried type is a function type and
    /// the queried expression's declaration can be resolved structurally.
    /// Signature *identity* deliberately excludes parameter names, so the
    /// names, the recovery state of each parameter type, and the declared
    /// source spans are resolved per query from the declaration's lowered
    /// body — never keyed by a structural `TyId`, which would leak one
    /// same-signature declaration's names into another's answer.
    pub signature: Option<TypeSignatureAt>,
    /// The overload group the queried expression is the callee of, when the
    /// shared query resolved one: every candidate the group
    /// modelled, the candidate the ordering selected, and the fail-closed
    /// outcome. `None` when the queried expression is not an overloaded
    /// callee's call.
    pub overloads: Option<TypeOverloadAt>,
}

/// The declaration identity an inferred type names.
///
/// `typeDefinition` may answer only what the type stage proves: a named type
/// reference resolves to its declarations, a union/intersection answers the
/// deduplicated set of its constituents' declarations, and any shape the stage
/// cannot place — a recovery sentinel, a type parameter, a named reference with
/// no readable declaration — is [`Incomplete`](Self::Incomplete) rather than a
/// silently partial list. Primitives, literals and structural types are
/// [`NotNominal`](Self::NotNominal): they genuinely have no declaration to
/// jump to, which is a different fact from an unresolved one.
#[derive(Debug, Clone, PartialEq)]
pub enum NominalAt {
    /// The type denotes no declaration (a primitive, literal, structural or
    /// function type).
    NotNominal,
    /// Every named constituent resolved: stable, deduplicated declaration
    /// identities in `(path, range)` order.
    Declarations(Vec<crate::analysis::ty::NominalDeclaration>),
    /// At least one constituent has no provable declaration: the whole answer
    /// fails closed.
    Incomplete,
}

/// The overload group behind a queried callable: every modelled candidate in
/// source order, the one the shared query selected (with the call's own
/// argument types), and the outcome word.
///
/// `selected` is `None` for every fail-closed outcome (`ambiguous`,
/// `no-match`, `unsupported-shape`, `unknown`, `budget-exhausted`); all
/// candidates stay presented so a consumer can show the group without
/// inventing a choice.
#[derive(Debug, Clone, PartialEq)]
pub struct TypeOverloadAt {
    pub signatures: Vec<TypeSignatureAt>,
    pub selected: Option<usize>,
    pub outcome: &'static str,
    /// Where the group's declaration lives: a project source file or a file
    /// the SDK owns, ambient or module.
    ///
    /// This is the shared model's fact, carried with the answer so a consumer
    /// can tell a project class's constructor group from an SDK class's
    /// **without** asking whether the querying document is the one that
    /// declares the name. A lowered same-scope `function` group is always a
    /// project declaration (it is a body of the queried document); a nominal
    /// group takes its member's own [`DeclOrigin`].
    pub origin: DeclOrigin,
}

/// The rendered parameter list of one inferred callable type. Kept as
/// self-contained POD (display strings, source spans) so consumers never
/// touch the query-local interner.
#[derive(Debug, Clone, PartialEq)]
pub struct TypeSignatureAt {
    /// The declaration's rendered signature header, name through the parameter
    /// list's closing `)` (: `run(value: number)`,
    /// `pair<T, U>(x: T, y: U)`), when the candidate came from a nominal
    /// declaration whose rendered text is a faithful declaration surface for
    /// the instantiation — the environment substituted the reference's type
    /// arguments into it (`Box<number>`'s `m(x: T)` therefore reads
    /// `m(x: number)` since, exactly as an inherited
    /// `Base<number>` member reads `g(x: number)`). `None` for a candidate
    /// lowered from this file's body, whose header the presentation layer
    /// recovers from the declaration spans instead, and for a nominal candidate
    /// whose declaration text still spells one of the referenced declaration's
    /// type parameters — no argument was supplied for it, or the type expression
    /// is one the surface reader keeps verbatim (`keyof T`, a conditional type,
    /// an indexed access) — which falls back to the instantiated parameter
    /// displays.
    pub label: Option<String>,
    /// One entry per declared parameter, in source order.
    pub params: Vec<TypeParamAt>,
}

/// One parameter of an inferred callable signature.
#[derive(Debug, Clone, PartialEq)]
pub struct TypeParamAt {
    /// The declared name, when the parameter pattern binds exactly one
    /// name; `None` for destructuring patterns and unresolvable
    /// declarations.
    pub name: Option<String>,
    /// The inferred parameter type's canonical display.
    pub display: String,
    /// Whether the inferred parameter type is a recovery sentinel
    /// (`error`/`unknown`). Consumers may then prefer the declared source
    /// text behind [`TypeParamAt::decl_range`].
    pub is_recovery: bool,
    /// The declared parameter's source span: the binding pattern through
    /// its annotation, or the whole comma-delimited slice for declarations
    /// lowered through the token path (object-literal methods). `None` when
    /// the declaration could not be resolved structurally. This is the only
    /// channel for surface syntax the type core erases (`?`, `...`,
    /// destructuring).
    pub decl_range: Option<TextRange>,
    /// The declared parameter's rendered text (`value: number`,
    /// `...xs: string[]`, `a: number = 1`), when the candidate came from a
    /// nominal declaration whose rendered text is a faithful declaration
    /// surface for the instantiation: the environment substituted
    /// the reference's type arguments into it (`Box<number>`'s `x: T` therefore
    /// reads `x: number` since ). Parallel to the candidate's
    /// parameter list; `None` beyond it, for every lowered candidate — whose
    /// declared text is recovered from
    /// [`decl_range`](Self::decl_range) instead — and for a nominal candidate
    /// whose declaration text still spells one of the referenced declaration's
    /// type parameters.
    pub declared: Option<String>,
    /// Whether the declared parameter may be omitted (`?` or a default
    /// initializer). The shape half of overload selection,
    /// exposed so a consumer can apply the one shared ordering
    /// ([`crate::analysis::ty::overload::rank_shapes`]) without re-reading
    /// the declaration.
    pub optional: bool,
    /// Whether the declared parameter is a `...` rest parameter.
    pub rest: bool,
}

/// One inference-backed member exposed through the POD façade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeMember {
    pub name: String,
    pub kind: TypeMemberKind,
}

/// The completion-relevant shape of an inferred object member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeMemberKind {
    Property,
    Method,
}

/// The optional nominal seam an inference run consults: the type environment
/// ([`NominalEnv`]) and, when the environment also answers value names, its
/// value half ([`NominalValueEnv`]).
///
/// [`Seam::none`] is the historical environment no name resolves in, which is
/// what every entry point written before the seam passes: a named receiver
/// still reads as `unknown` rather than a fabricated type.
#[derive(Clone, Copy)]
struct Seam<'a> {
    nominal: &'a dyn NominalEnv,
    values: Option<&'a dyn NominalValueEnv>,
    /// Whether this seam has **no** nominal environment at all
    /// ([`Seam::none`], the checker's inference entry).
    ///
    /// A consumer that owns a second source of the same fact may then use it
    /// instead of failing closed — today the file's own lowered class
    /// constructor signatures. The flag is on the
    /// seam rather than guessed from "the environment answered `None`", because
    /// `None` also means "this declaration has no overloads" (an
    /// implementation-only constructor), and that path must keep its historical
    /// shape in the query entry.
    file_local_facts: bool,
}

impl<'a> Seam<'a> {
    fn none() -> Seam<'a> {
        Seam {
            nominal: &NoNominal,
            values: None,
            file_local_facts: true,
        }
    }

    /// The full seam an [`SdkTypeEnv`] provides: it answers both what a type
    /// name looks like and what a value name is.
    fn of(env: &'a SdkTypeEnv<'_>) -> Seam<'a> {
        Seam {
            nominal: env,
            values: Some(env),
            file_local_facts: false,
        }
    }
}

/// Infer one def's body. `index` is the def's position in the extended index
/// ([`BodyMap::def_at`], `0..`[`BodyMap::def_count`]), so the synthetic
/// module body is a valid index; defs referenced through calls infer on
/// demand with a cycle guard.
pub fn infer_def(map: &BodyMap, index: usize, interner: &mut TyInterner) -> InferenceResult {
    infer_def_inner(map, index, interner, None, Seam::none())
}

/// [`infer_def`] as one counted execution of [`QueryKind::Inference`]: the
/// snapshot-driven paths (the check pipeline's type stage and the inference
/// façade) go through this form, so the counter reports the inference calls
/// that actually ran. Recording cannot change the result (see
/// [`crate::analysis::query`]).
pub fn infer_def_counted(
    map: &BodyMap,
    index: usize,
    interner: &mut TyInterner,
    counters: &QueryCounters,
) -> InferenceResult {
    infer_def_inner(map, index, interner, Some(counters), Seam::none())
}

/// [`infer_def`] over a nominal environment: named types and imported/ambient
/// value names resolve through `nominal`/`values` instead of stopping at
/// `unknown`, which is what lets an SDK-typed expression continue into its
/// members, its call result and its property chain.
///
/// The same body as [`infer_def`]; the environment is read-only and never
/// changes the answer of a name inference already resolves (a lexical binding
/// or a DefMap entry still wins).
pub fn infer_def_with_env(
    map: &BodyMap,
    index: usize,
    interner: &mut TyInterner,
    nominal: &dyn NominalEnv,
    values: Option<&dyn NominalValueEnv>,
) -> InferenceResult {
    infer_def_inner(
        map,
        index,
        interner,
        None,
        Seam {
            nominal,
            values,
            file_local_facts: false,
        },
    )
}

/// [`infer_def_with_env`] as one counted execution of [`QueryKind::Inference`].
pub fn infer_def_counted_with_env(
    map: &BodyMap,
    index: usize,
    interner: &mut TyInterner,
    counters: &QueryCounters,
    nominal: &dyn NominalEnv,
    values: Option<&dyn NominalValueEnv>,
) -> InferenceResult {
    infer_def_inner(
        map,
        index,
        interner,
        Some(counters),
        Seam {
            nominal,
            values,
            file_local_facts: false,
        },
    )
}

/// One read a module-level path may reach with its binding unassigned: the def
/// whose arena owns the read, the read itself, and the declaration the report
/// is about.
pub type ModuleUnassignedRead = (usize, ExprId, TextRange);

/// The module top level's definite-assignment facts (reference TS 2454, issue
///
/// The lowering splits a module's top-level statements across defs: one body
/// per declarator initializer, plus the synthetic module body over the
/// statements no declaration owns. The reference analyzes the module as **one**
/// flow container, so this pass walks those items in source order inside one
/// [`Context`] and answers every read a reachable path may leave unassigned.
///
/// The pass is a checker-only entry, beside [`return_annotation_ty`]: it is
/// never part of a hover/completion/member query, and it changes nothing the
/// shared per-def results carry — [`crate::analysis::ty::diagnostics`] merges
/// the marks it returns into the results of the defs that own them. Inside a
/// function it is not needed at all: a top-level function's own body is one def
/// and already carries its own flow, and a module-level binding read from
/// inside a nested callable is the reference's `isOuterVariable` case, which
/// no report touches.
pub fn module_unassigned_reads(
    map: &BodyMap,
    interner: &mut TyInterner,
) -> Vec<ModuleUnassignedRead> {
    module_unassigned_reads_inner(map, interner, None)
}

/// [`module_unassigned_reads`] as one counted execution of
/// [`QueryKind::Inference`]: the walk infers the module's top-level items
/// exactly as a body inference does, so the check pipeline counts it.
pub fn module_unassigned_reads_counted(
    map: &BodyMap,
    interner: &mut TyInterner,
    counters: &QueryCounters,
) -> Vec<ModuleUnassignedRead> {
    module_unassigned_reads_inner(map, interner, Some(counters))
}

/// One top-level item of the module's flow, in source order: a declarator the
/// lowering gave its own def, or a statement of the synthetic module body.
enum ModuleFlowItem {
    Declarator(usize),
    Statement(ExprId),
}

fn module_unassigned_reads_inner(
    map: &BodyMap,
    interner: &mut TyInterner,
    counters: Option<&QueryCounters>,
) -> Vec<ModuleUnassignedRead> {
    if let Some(counters) = counters {
        counters.record_execution(QueryKind::Inference);
    }
    let mut context = Context {
        map,
        types: interner,
        memo: HashMap::new(),
        stack: Vec::new(),
        // The module frame resolves every top-level name lazily; the frame
        // pushed above it is where this pass declares the declarators it walks,
        // so a later top-level read resolves to the declaration's own tracked
        // state instead of the lazy module binding.
        env: vec![Frame::clone(module_frame(map, counters)), Frame::default()],
        type_params: Vec::new(),
        module_frame: module_frame(map, counters),
        current_def: map.def_count(),
        source_map: BodySourceMap::default(),
        ret_stack: Vec::new(),
        enclosing_class: None,
        results: HashMap::new(),
        seam: Seam::none(),
        narrow_used: 0,
        flow_gap: false,
        member_write_paths: HashSet::new(),
        alias_surfaces: RefCell::new(HashMap::new()),
        alias_expansion: Vec::new(),
        expand_aliases: false,
        current_type_at: None,
        flow_reachable: true,
        iife_callee: None,
        flow_depth: 0,
        single_arena: true,
        immediate_callee: None,
        read_defs: RefCell::new(HashSet::new()),
    };
    let module_index = map.def_count().saturating_sub(1);
    let module_body = map.module_def().map(|def| def.body.clone());
    let mut marks = Vec::new();
    for item in module_flow_items(map) {
        let (index, body) = match item {
            ModuleFlowItem::Declarator(index) => {
                let Some(def) = map.def_at(index) else {
                    continue;
                };
                (index, def.body.clone())
            }
            ModuleFlowItem::Statement(_) => match &module_body {
                Some(body) => (module_index, body.clone()),
                None => continue,
            },
        };
        context.current_def = index;
        context.source_map = map
            .def_at(index)
            .map(|def| def.source_map.clone())
            .unwrap_or_default();
        let mut scratch = InferenceResult::new(
            body.exprs.len(),
            body.patterns.len(),
            context.types.unknown(),
        );
        match item {
            ModuleFlowItem::Declarator(_) => {
                context.infer_declarator_def(&body, &mut scratch);
            }
            ModuleFlowItem::Statement(id) => context.infer_statement(&body, id, &mut scratch),
        }
        for (expr, declaration) in scratch.unassigned_reads.iter().enumerate() {
            if let Some(declaration) = declaration {
                marks.push((index, ExprId::from_index(expr), *declaration));
            }
        }
        // Reachability is sticky across the module's top-level items too: a
        // statement that cannot reach its own end (`throw`, a `never` call, a
        // provably infinite loop) leaves the following items unreachable, so
        // neither reports nor assigns. A `break` this stage cannot see keeps
        // the reference's report out of reach rather than inventing one.
        let last = match item {
            ModuleFlowItem::Declarator(_) => None,
            ModuleFlowItem::Statement(id) => Some(id),
        };
        if context.flow_reachable
            && let Some(id) = last
            && !context.falls_through(&body, id, &scratch)
        {
            context.flow_reachable = false;
        }
    }
    marks
}

/// The module's top-level items in source order: every declarator def the
/// lowering created, merged with the synthetic module body's statements by
/// their own start offset.
fn module_flow_items(map: &BodyMap) -> Vec<ModuleFlowItem> {
    let mut items: Vec<(TextPosition, ModuleFlowItem)> = Vec::new();
    for (index, def) in map.defs().iter().enumerate() {
        let Some(declarator) = def.body.declarator.as_ref() else {
            continue;
        };
        if let Some(range) = def.source_map.pat_range(declarator.pattern) {
            items.push((range.start(), ModuleFlowItem::Declarator(index)));
        }
    }
    if let Some(module) = map.module_def()
        && let Some(root) = module.body.root_expr
        && let Some(Expr::Block(statements)) = module.body.exprs.get(root.index())
    {
        for statement in statements {
            if let Some(range) = module.source_map.expr_range(*statement) {
                items.push((range.start(), ModuleFlowItem::Statement(*statement)));
            }
        }
    }
    items.sort_by_key(|(start, _)| *start);
    items.into_iter().map(|(_, item)| item).collect()
}

fn infer_def_inner(
    map: &BodyMap,
    index: usize,
    interner: &mut TyInterner,
    counters: Option<&QueryCounters>,
    seam: Seam<'_>,
) -> InferenceResult {
    infer_def_inner_tracked(map, index, interner, counters, seam).0
}

/// [`infer_def_inner`] plus the **def bodies** the run read, in discovery
/// order.
///
/// The memo needs the trace to key an answer on the defs it actually depends
/// on: two top-level bodies in one file are independent only when the run never
/// read one while answering the other. The set is produced by the inference
/// walk itself, not derived from a call graph, so a resolver path that reads a
/// body cannot be missed by an out-of-date dependency rule.
fn infer_def_inner_tracked(
    map: &BodyMap,
    index: usize,
    interner: &mut TyInterner,
    counters: Option<&QueryCounters>,
    seam: Seam<'_>,
) -> (InferenceResult, Vec<usize>) {
    if let Some(counters) = counters {
        counters.record_execution(QueryKind::Inference);
    }
    let mut context = Context {
        map,
        types: interner,
        memo: HashMap::new(),
        stack: Vec::new(),
        env: Vec::new(),
        type_params: Vec::new(),
        module_frame: module_frame(map, counters),
        current_def: index,
        source_map: BodySourceMap::default(),
        ret_stack: Vec::new(),
        enclosing_class: map.def_at(index).and_then(DefWithBody::enclosing_class),
        results: HashMap::new(),
        seam,
        narrow_used: 0,
        flow_gap: false,
        member_write_paths: HashSet::new(),
        alias_surfaces: RefCell::new(HashMap::new()),
        alias_expansion: Vec::new(),
        expand_aliases: false,
        current_type_at: None,
        flow_reachable: true,
        iife_callee: None,
        flow_depth: 0,
        single_arena: false,
        immediate_callee: None,
        read_defs: RefCell::new(HashSet::new()),
    };
    context.ty_of_def(index);
    let result = context
        .results
        .remove(&index)
        .unwrap_or_else(InferenceResult::empty);
    let body_reads = context.read_defs.into_inner().into_iter().collect();
    (result, body_reads)
}

/// Intern the type of one lowered annotation of def `index` (the P4.4b
/// checker hook).
///
/// The checker needs a def's declared return annotation as a [`TyId`] to
/// compare `return` operands against it; no expression carries that type, so
/// this exposes exactly the resolution inference uses internally
/// ([`Context::type_ref_ty`]). Interpreting an annotation through any other
/// path would risk two different readings of the same source text.
///
/// A module-level `type` alias keeps its named [`TyData::Reference`] reading
/// here: the reference prints the alias in a type display and treats it as
/// opaque to assignability, so the relation and display consumers must see the
/// name. [`return_annotation_ty`] is the one entry that expands it, for the
/// missing-ending-return predicate alone.
pub fn type_ref_ty(
    map: &BodyMap,
    index: usize,
    type_ref: TypeRefId,
    interner: &TyInterner,
) -> TyId {
    type_ref_ty_with_env(map, index, type_ref, interner, &NoNominal, None)
}

/// [`type_ref_ty`] over a nominal environment: an annotation naming an SDK
/// type resolves through the same seam the body does, so the checker and the
/// body can never read one annotation two ways.
pub fn type_ref_ty_with_env(
    map: &BodyMap,
    index: usize,
    type_ref: TypeRefId,
    interner: &TyInterner,
    nominal: &dyn NominalEnv,
    values: Option<&dyn NominalValueEnv>,
) -> TyId {
    let mut context = annotation_context(
        map,
        index,
        interner,
        Seam {
            nominal,
            values,
            file_local_facts: false,
        },
        false,
    );
    let body = &map.def_at(index).expect("def index").body;
    // The annotation is read in the def's own type-parameter scope, exactly
    // like the body inference that owns the same annotation.
    context.enter_type_params(&body.type_params);
    let ty = context.type_ref_ty(body, type_ref);
    context.leave_type_params();
    ty
}

/// [`type_ref_ty_with_env`] with an extra **class** type-parameter scope.
///
/// A class member's annotation is written inside the class's own
/// `<T, U>` scope, but it is lowered into the *module* arena, whose body
/// declares no type parameters. Reading it through
/// [`type_ref_ty_with_env`] alone therefore resolves `T` as the named reference
/// `T` instead of the class's type parameter — a difference no consumer can
/// see in the spelling but every substitution can: `instantiate` rewrites a
/// [`TyData::TypeParameter`] and leaves a [`TyData::Reference`] path untouched.
/// That is exactly why `new Box<number>('x')` stayed silent before:
/// the constructor's `v: T` was the reference `T`, so the site's substitution
/// had nothing to bind.
///
/// `class_params` is the declaring class's own list
/// ([`BodyMap::class_type_params`]), entered **on top of** the module body's
/// (empty) scope, the same order a member's own body uses for its callable's
/// parameters.
fn type_ref_ty_with_class_scope(
    map: &BodyMap,
    index: usize,
    type_ref: TypeRefId,
    interner: &TyInterner,
    nominal: &dyn NominalEnv,
    values: Option<&dyn NominalValueEnv>,
    class_params: &[TypeParamDecl],
) -> TyId {
    let mut context = annotation_context(
        map,
        index,
        interner,
        Seam {
            nominal,
            values,
            file_local_facts: false,
        },
        false,
    );
    let body = &map.def_at(index).expect("def index").body;
    context.enter_type_params(&body.type_params);
    context.enter_type_params(class_params);
    let ty = context.type_ref_ty(body, type_ref);
    context.leave_type_params();
    context.leave_type_params();
    ty
}

/// The type a **return annotation** denotes for the missing-ending-return rule
/// (TS 2366): the same resolution as [`type_ref_ty`], with a module-level
/// `type` alias expanded through its shared lowering, and with an
/// intersection that *spells* a bare `any` member absorbed to the top type
/// (: the reference resolves `{ a: number } & any` to `any`, which
/// admits `undefined`; see [`Context::writes_any`]).
///
/// This is the only entry that expands an alias, and the only consumer that
/// needs it: "does this declared return type admit `undefined`" cannot be
/// answered while `type Maybe = string | null` stays a named reference. Every
/// other reading keeps the name, so nothing else changes:
///
/// * the **display** consumers still print `Maybe` (the reference's own
///   `typeToString` keeps the alias), and
/// * the **assignability** consumers still see an opaque
///   [`TyData::Reference`], which is what keeps `const t: T = [1]` with
///   `type T = [string] | [number]` silent — a contextual tuple relation is
///   not the alias's business.
///
/// The `any` absorption belongs to this reading for the same reason and is
/// keyed on the same flag: the interner fuses written `any` with written
/// `unknown` (and with the inference sentinel) into one `Unknown` and drops
/// it from an intersection, so a later predicate cannot tell the two
/// spellings apart — while the `& unknown` identity spelling is TS 2366 in
/// the reference and must keep reporting. Only this reading re-derives the
/// distinction from the written shape.
///
/// `type_params` are the callable's own declared parameters, pushed on top of
/// the def's exactly like [`Context::infer_callable`] does, so a nested
/// callable's `T` resolves to a [`TyData::TypeParameter`] and not to a named
/// reference.
pub fn return_annotation_ty(
    map: &BodyMap,
    index: usize,
    type_ref: TypeRefId,
    type_params: &[TypeParamDecl],
    interner: &TyInterner,
) -> TyId {
    let mut context = annotation_context(map, index, interner, Seam::none(), true);
    let body = &map.def_at(index).expect("def index").body;
    context.enter_type_params(&body.type_params);
    context.enter_type_params(type_params);
    let ty = context.type_ref_ty(body, type_ref);
    context.leave_type_params();
    context.leave_type_params();
    ty
}

/// The context one annotation reading runs in. `expand_aliases` is the one
/// difference between the relation/display reading and
/// [`return_annotation_ty`]'s (see that entry).
fn annotation_context<'a>(
    map: &'a BodyMap,
    index: usize,
    interner: &'a TyInterner,
    seam: Seam<'a>,
    expand_aliases: bool,
) -> Context<'a> {
    Context {
        map,
        types: interner,
        memo: HashMap::new(),
        stack: Vec::new(),
        env: Vec::new(),
        type_params: Vec::new(),
        module_frame: module_frame(map, None),
        current_def: index,
        source_map: BodySourceMap::default(),
        ret_stack: Vec::new(),
        enclosing_class: map.def_at(index).and_then(DefWithBody::enclosing_class),
        results: HashMap::new(),
        seam,
        narrow_used: 0,
        flow_gap: false,
        member_write_paths: HashSet::new(),
        alias_surfaces: RefCell::new(HashMap::new()),
        alias_expansion: Vec::new(),
        expand_aliases,
        current_type_at: None,
        flow_reachable: true,
        iife_callee: None,
        flow_depth: 0,
        single_arena: false,
        immediate_callee: None,
        read_defs: RefCell::new(HashSet::new()),
    }
}

/// Kernel façade: the type at one byte offset of `source`.
///
/// No snapshot, so no counters, no memo and no nominal environment: this entry
/// parses on its own and takes the parse's lowering from [`LoweredFile::lower`],
/// the crate's one lowering site. Its work belongs to no snapshot's
/// measurement. The snapshot form is [`expr_type_in_file`].
pub fn expr_type_at(source: &str, offset: TextPosition) -> Option<TypeAt> {
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let lowered = LoweredFile::lower(&parsed);
    let map = BodyMap::lower_from(&parsed, &lowered);
    type_in_parse(&map, offset, None, Seam::none(), None, false, false).map(|(at, _)| at)
}

/// Snapshot façade: the type at one byte offset of a file the snapshot
/// publishes.
///
/// The entry answers for the text the snapshot holds for the file — the
/// client's overlay when the file is open, the input a load froze when it is
/// closed — so a query about a file the editor just closed and one about the
/// same file open answer the same thing instead of the type line appearing and
/// disappearing with the client's buffer. A file nothing published answers
/// `None` and records no query at all.
///
/// The parse is the snapshot's one parse entry point
/// ([`AnalysisSnapshot::parse_id`]): one [`QueryKind::Parse`] execution on the
/// first ask and a hit on every repeat. The file's bodies come from
/// [`AnalysisSnapshot::body_map_of`](crate::analysis::snapshot::AnalysisSnapshot::body_map_of),
/// the snapshot's body entry into the same host-owned semantic cache: a new
/// snapshot of unchanged inputs answers with the map it already built, and a
/// check and a caret query over one file in one snapshot share it.
/// The inference work on top of that map is still recomputed per request, and
/// [`QueryKind::Inference`] records it.
///
/// The query also builds the request's nominal environment
/// ([`SdkTypeEnv`]) over the file's own path and its **already-lowered** import
/// bindings. The environment reads nothing until a name is looked up, and an
/// import binding whose specifier resolves to no published file is answered
/// `None` without any declaration read, so a caret query over a file's own
/// declarations costs exactly the parse and the lowering it always did — the
/// declaration graph is the feature layer's own, built from published inputs
/// with no provider fallback.
pub fn expr_type_in_file(
    snapshot: &crate::analysis::snapshot::AnalysisSnapshot,
    file: FileId,
    offset: TextPosition,
) -> Option<TypeAt> {
    expr_type_in_file_inner(snapshot, file, offset, false, false).map(|(at, _)| at)
}

/// The inferred expression type at `offset`, projected back to the structured
/// surface representation through the same interner that inferred it.
pub(crate) fn surface_type_in_file(
    snapshot: &crate::analysis::snapshot::AnalysisSnapshot,
    file: FileId,
    offset: TextPosition,
) -> Option<SurfaceType> {
    if snapshot.cancelled() || snapshot.text(file).is_none() {
        return None;
    }
    let counters = snapshot.query_counters();
    let parsed = snapshot.parse_id(file)?;
    let map = snapshot.body_map_of(&parsed);
    let index = def_index_at_offset(&map, offset, true)?;
    let def = map.def_at(index)?;
    let env = SdkTypeEnv::for_file(snapshot, file, map.tree().imports.clone());
    let seam = match &env {
        Some(env) => Seam::of(env),
        None => Seam::none(),
    };
    let text = snapshot.text(file)?;
    let memo = snapshot.path(file).map(|path| MemoContext {
        memo: snapshot.inference_memo(),
        path,
        text: &text,
        epoch: snapshot.structural_epoch(),
        recovered: !parsed.output.errors.is_empty(),
        env: env.as_ref(),
        snapshot,
    });
    let mut interner = TyInterner::new();
    let result = match memo.as_ref() {
        Some(memo) => memo.infer(&map, index, Some(counters), seam, &mut interner),
        None => infer_one(&map, index, Some(counters), seam, &mut interner),
    };
    let (expression_id, _) = best_range_containing(def.source_map.expr_ranges(), offset)?;
    let ty = result.expr_tys.get(expression_id).copied()?;
    surface_type_of(&interner, ty, 0)
}

/// Snapshot façade: the **nominal declaration identity** of the type at one
/// byte offset.
///
/// Runs the same inference as [`expr_type_in_file`] but also projects the
/// inferred type to the declarations it names ([`NominalAt`]), which is the
/// answer `textDocument/typeDefinition` consumes. The projection is skipped by
/// the hover path's entry, so no existing consumer pays for it.
pub fn nominal_in_file(
    snapshot: &crate::analysis::snapshot::AnalysisSnapshot,
    file: FileId,
    offset: TextPosition,
) -> Option<NominalAt> {
    expr_type_in_file_inner(snapshot, file, offset, true, false).map(|(_, nominal)| nominal)
}

/// [`expr_type_in_file`] **including the module body**.
///
/// `BodyMap::def_index_at_offset` deliberately keeps to the ItemTree-owned
/// `defs`, so a caret in the module body — a top-level call's argument or a
/// `const` inside a top-level statement block — has no type answer there. The
/// inlay-hint scan must answer those positions (they are the ordinary locals
/// and calls the issue's acceptance names), and the module body's arena is
/// already part of the extended index inference iterates; this entry only
/// widens the **def lookup**, never the inference. The innermost range still
/// wins, so a position inside a declaration keeps answering that declaration's
/// def exactly as before.
///
/// No other consumer takes this entry: hover and signature help keep the
/// historical boundary, so adding a type line at a comment between top-level
/// declarations (the module body's root contains it) stays a hint-layer
/// decision, not a change to their answers.
///
/// The module body's inference is memoized under the whole-file address
/// ([`module_body_file_key`]), so one request that answers several top-level
/// candidates pays one module-body inference; any edit misses, which is the
/// conservative exact answer for a body with no per-def span.
pub fn expr_type_in_file_with_module_body(
    snapshot: &crate::analysis::snapshot::AnalysisSnapshot,
    file: FileId,
    offset: TextPosition,
) -> Option<TypeAt> {
    expr_type_in_file_inner(snapshot, file, offset, false, true).map(|(at, _)| at)
}

/// [`nominal_in_file`] **including the module body**.
///
/// The nominal counterpart of [`expr_type_in_file_with_module_body`]: a member
/// callee at a top-level statement needs its receiver's declaration identity
/// from the same widened def lookup.
pub fn nominal_in_file_with_module_body(
    snapshot: &crate::analysis::snapshot::AnalysisSnapshot,
    file: FileId,
    offset: TextPosition,
) -> Option<NominalAt> {
    expr_type_in_file_inner(snapshot, file, offset, true, true).map(|(_, nominal)| nominal)
}

fn expr_type_in_file_inner(
    snapshot: &crate::analysis::snapshot::AnalysisSnapshot,
    file: FileId,
    offset: TextPosition,
    with_nominal: bool,
    include_module_body: bool,
) -> Option<(TypeAt, NominalAt)> {
    // The snapshot's text for the file: the overlay when it is open, the
    // frozen input when it is closed. A file with neither is refused before
    // any query runs.
    let text = snapshot.text(file)?;
    // A cancelled request neither reads nor publishes a shared answer: it
    // stops here, before the parse entry would refuse it anyway, and records
    // the skip so the memo's counters can tell a cancelled ask from a miss.
    if snapshot.cancelled() {
        snapshot.inference_memo().record_cancelled();
        return None;
    }
    let counters = snapshot.query_counters();
    let parsed = snapshot.parse_id(file)?;
    // The shared body map: a check and a hover over the same file
    // in one snapshot share this value, and a later snapshot of unchanged
    // inputs answers from the host-owned cache instead of re-lowering.
    let map = snapshot.body_map_of(&parsed);
    let env = SdkTypeEnv::for_file(snapshot, file, map.tree().imports.clone());
    let seam = match &env {
        Some(env) => Seam::of(env),
        None => Seam::none(),
    };
    // The host's cross-snapshot inference memo. A
    // file the snapshot publishes no path for has no address the memo could key
    // on, so it simply computes.
    let memo = snapshot.path(file).map(|path| MemoContext {
        memo: snapshot.inference_memo(),
        path,
        text: &text,
        epoch: snapshot.structural_epoch(),
        recovered: !parsed.output.errors.is_empty(),
        env: env.as_ref(),
        snapshot,
    });
    type_in_parse(
        &map,
        offset,
        Some(counters),
        seam,
        memo.as_ref(),
        with_nominal,
        include_module_body,
    )
}

/// The memo address of the module body: the whole file as its span, and the
/// file's text digest as both halves of the key.
///
/// The module body has no per-def span (its root is synthetic), and any edit
/// inside the file can change a top-level statement, so the whole file is the
/// exact — and deliberately conservative — address. `None` only when the text
/// length does not fit the `u32` coordinate space, which no input can reach.
fn module_body_file_key(text: &str) -> Option<(TextRange, u64, u64)> {
    let end = u32::try_from(text.len()).ok()?;
    let digest = text_digest(text);
    Some((TextRange::new(0u32.into(), end.into()), digest, digest))
}

/// One request's handle on the host-owned inference memo
/// ([`crate::analysis::inference_memo`]).
///
/// Built by [`expr_type_in_file`] from the snapshot's own facts: the file's
/// address and text, the structural epoch, the cancellation state and the
/// nominal environment an inference here would read. The memo is consulted
/// only for this one def, and only when the request is not cancelled.
struct MemoContext<'a> {
    memo: &'a InferenceMemo,
    path: PathBuf,
    text: &'a str,
    epoch: u64,
    /// The file's parse produced recovery errors, so per-def body spans are
    /// not a proof of equivalence and the key falls back to the whole text.
    recovered: bool,
    env: Option<&'a SdkTypeEnv<'a>>,
    /// The request's snapshot: its cancellation flag is re-read before the
    /// answer is published, so a cancellation that arrives *during* the
    /// inference keeps the request's work private.
    snapshot: &'a crate::analysis::snapshot::AnalysisSnapshot,
}

impl MemoContext<'_> {
    /// The def's inference result: the memo's portable answer imported into
    /// `interner` when every dependency still holds, otherwise a fresh
    /// inference that is then offered to the memo.
    fn infer(
        &self,
        map: &BodyMap,
        index: usize,
        counters: Option<&QueryCounters>,
        seam: Seam<'_>,
        interner: &mut TyInterner,
    ) -> InferenceResult {
        // The module body (the extended index's last entry) has no per-def
        // span: its synthetic root carries no source range and no declaration
        // contains it. Its answers are keyed by the **whole file** instead —
        // the exact address, since any edit at all must miss — so a request
        // that answers several top-level candidates pays one module-body
        // inference, not one per candidate.
        let module_body_key = match map.defs().get(index) {
            Some(_) => None,
            None => module_body_file_key(self.text),
        };
        let Some((body, body_digest, shell)) = module_body_key.or_else(|| {
            let body = map.def_body_span(index)?;
            // A recovery parse is a legitimate state for a caret query
            // (completion routinely runs over a half-written `receiver.`), but
            // per-def spans are not a proof there: the file text digest is the
            // only address that makes the answer provably current, so an edit
            // of any kind misses.
            let (body_digest, shell) = if self.recovered {
                self.memo.record_recovery();
                let full = text_digest(self.text);
                (full, full)
            } else {
                let body_digest = map.body_digest_at(index, self.text)?;
                let shell = map.shell_digest(self.text)?;
                (body_digest, shell)
            };
            Some((body, body_digest, shell))
        }) else {
            self.memo.record_unrebasable();
            return infer_one(map, index, counters, seam, interner);
        };
        let key = DefInferenceKey::new(self.path.clone(), index, body_digest, shell, self.epoch);
        if let Some(cached) = self.memo.get(
            &key,
            |edge| self.env.and_then(|env| env.module_edge_target(edge)),
            |dependency| self.env.and_then(|env| env.surface_digest(dependency)),
            |read| map.body_digest_at(read, self.text),
        ) {
            return cached.import(interner, body.start());
        }
        let (result, body_reads) = infer_one_tracked(map, index, counters, seam, interner);
        self.memo.record_recompute();
        // A cancellation that arrived during the inference must not publish:
        // the work is this request's own, and a cancelled request may not seed
        // a shared answer.
        if self.snapshot.cancelled() {
            self.memo.record_cancelled();
            return result;
        }
        // The bodies this run read are dependencies too. The current def is the
        // key itself and the module body is the file's shell proof, so neither
        // is duplicated here; any read whose body digest cannot be re-proved
        // makes the answer unretainable.
        let body_reads = body_reads
            .into_iter()
            .filter(|read| *read != index && *read < map.defs().len())
            .try_fold(Vec::new(), |mut body_reads, read| {
                let digest = map.body_digest_at(read, self.text)?;
                body_reads.push((read, digest));
                Some(body_reads)
            });
        let Some(body_reads) = body_reads else {
            self.memo.record_unrebasable();
            return result;
        };
        match self.env.and_then(|env| {
            env.module_edges(map.tree())
                .map(|edges| (env.read_surfaces(), edges))
        }) {
            // An inference that could not follow one of its module edges read
            // nothing, so its read set would look like "depends on no other
            // module" while the missing input is the reason for the answer.
            // Retaining that would serve a degraded answer after the input
            // returns.
            Some((surfaces, edges)) => match CachedInference::capture(&result, interner, body) {
                Some(value) => self
                    .memo
                    .insert(key, edges, surfaces, body_reads, Arc::new(value)),
                // A source range that leaves the def's own body cannot be
                // rebased to a later generation, so the answer stays private.
                None => self.memo.record_unrebasable(),
            },
            None => self.memo.record_unprovable(),
        }
        result
    }
}

/// Run `infer_def` for one def, counting it when the caller has counters.
fn infer_one(
    map: &BodyMap,
    index: usize,
    counters: Option<&QueryCounters>,
    seam: Seam<'_>,
    interner: &mut TyInterner,
) -> InferenceResult {
    match counters {
        Some(counters) => {
            infer_def_counted_with_env(map, index, interner, counters, seam.nominal, seam.values)
        }
        None => infer_def_with_env(map, index, interner, seam.nominal, seam.values),
    }
}

/// [`infer_one`] plus the other def bodies the run read
/// ([`infer_def_inner_tracked`]).
fn infer_one_tracked(
    map: &BodyMap,
    index: usize,
    counters: Option<&QueryCounters>,
    seam: Seam<'_>,
    interner: &mut TyInterner,
) -> (InferenceResult, Vec<usize>) {
    infer_def_inner_tracked(map, index, interner, counters, seam)
}

/// A deterministic content digest of a file's text: the memo's whole-file
/// fallback proof for a recovery parse.
fn text_digest(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// The def index containing `offset`, optionally including the module body.
///
/// The historical [`BodyMap::def_index_at_offset`] keeps to the `defs` slice
/// (the ItemTree-owned def table); this widening adds the module body, whose
/// arena is already part of the extended index inference iterates
/// ([`BodyMap::def_count`]/[`BodyMap::def_at`]). The innermost containing
/// range wins in both directions: a position inside a declaration is answered
/// by that declaration's def, exactly as before.
fn def_index_at_offset(
    map: &BodyMap,
    offset: TextPosition,
    include_module_body: bool,
) -> Option<usize> {
    if !include_module_body {
        return map.def_index_at_offset(offset);
    }
    let mut best: Option<(usize, TextRange)> = None;
    for index in 0..map.def_count() {
        let Some(def) = map.def_at(index) else {
            continue;
        };
        let Some(range) = def
            .source_map
            .expr_ranges()
            .iter()
            .chain(def.source_map.pat_ranges().iter())
            .copied()
            .find(|range| range.contains(offset))
        else {
            continue;
        };
        let better = match best {
            None => true,
            Some((_, best_range)) => range.len() < best_range.len(),
        };
        if better {
            best = Some((index, range));
        }
    }
    best.map(|(index, _)| index)
}

fn type_in_parse(
    map: &BodyMap,
    offset: TextPosition,
    counters: Option<&QueryCounters>,
    seam: Seam<'_>,
    memo: Option<&MemoContext<'_>>,
    with_nominal: bool,
    include_module_body: bool,
) -> Option<(TypeAt, NominalAt)> {
    let index = def_index_at_offset(map, offset, include_module_body)?;
    let def = map.def_at(index)?;
    let mut interner = TyInterner::new();
    let result = match memo {
        Some(memo) => memo.infer(map, index, counters, seam, &mut interner),
        None => infer_one(map, index, counters, seam, &mut interner),
    };
    // The innermost lowered node containing the offset: expressions first,
    // patterns (binding names) break ties by being the shorter span.
    let expression =
        best_range_containing(def.source_map.expr_ranges(), offset).and_then(|(id, range)| {
            result
                .expr_tys
                .get(id)
                .copied()
                .map(|ty| (ExprId::from_index(id), ty, range))
        });
    let pattern = best_range_containing(def.source_map.pat_ranges(), offset)
        .and_then(|(id, range)| result.pattern_tys.get(id).copied().map(|ty| (ty, range)));
    let (ty, range, expression_id) = match (expression, pattern) {
        (Some((expr_id, expr_ty, expr_range)), Some((pat_ty, pat_range))) => {
            if pat_range.len() < expr_range.len() {
                (pat_ty, pat_range, None)
            } else {
                (expr_ty, expr_range, Some(expr_id))
            }
        }
        (Some((expr_id, expr_ty, expr_range)), None) => (expr_ty, expr_range, Some(expr_id)),
        (None, Some((pat_ty, pat_range))) => (pat_ty, pat_range, None),
        (None, None) => return None,
    };
    let (is_recovery, members) = interner.with_data(ty, |data| {
        let is_recovery = matches!(data, TyData::Error | TyData::Unknown);
        let members = match data {
            TyData::ObjectLiteral(properties, _, _, _) => Some(
                properties
                    .iter()
                    .map(|property| TypeMember {
                        name: property.name.to_string(),
                        kind: if interner
                            .with_data(property.ty, |data| matches!(data, TyData::Function(_)))
                        {
                            TypeMemberKind::Method
                        } else {
                            TypeMemberKind::Property
                        },
                    })
                    .collect(),
            ),
            _ => None,
        };
        (is_recovery, members)
    });
    let signature = callable_signature(map, def, &result, expression_id, ty, &interner);
    let overloads = call_overload(map, &result, expression_id, &interner);
    let nominal = match with_nominal {
        true => nominal_at(&interner, ty, seam.nominal),
        false => NominalAt::NotNominal,
    };
    Some((
        TypeAt {
            ty,
            display: interner.display(ty),
            range,
            is_recovery,
            members,
            signature,
            overloads,
        },
        nominal,
    ))
}

/// Project an inferred type to the declarations it names.
///
/// The rules are the type stage's own: a reference answers its resolved
/// declarations, a **union** answers the deduplicated union of its countable
/// constituents and ignores the no-declaration ones it may legitimately contain
/// (`undefined`, a literal), and a **named constituent that cannot be placed**
/// fails the whole answer. An **intersection** is stricter: every constituent
/// must be a placed named type, because an intersection's meaning is the
/// conjunction and an unplaceable member would make a partial list dishonest.
fn nominal_at(interner: &TyInterner, ty: TyId, env: &dyn NominalEnv) -> NominalAt {
    enum Shape {
        Reference(TypeReference),
        Union(Vec<TyId>),
        Intersection(Vec<TyId>),
        Other,
    }
    // Clone the shape out before recursing: `with_data` holds the interner's
    // borrow, and a nested read would re-enter it.
    let shape = interner.with_data(ty, |data| match data {
        TyData::Reference(reference) => Shape::Reference(reference.clone()),
        TyData::Union(members) => Shape::Union(members.clone()),
        TyData::Intersection(members) => Shape::Intersection(members.clone()),
        _ => Shape::Other,
    });
    match shape {
        Shape::Reference(reference) => match env.declarations(&reference) {
            Some(declarations) if !declarations.is_empty() => NominalAt::Declarations(declarations),
            _ => NominalAt::Incomplete,
        },
        Shape::Union(members) => {
            let mut declarations = Vec::new();
            for member in members {
                match nominal_at(interner, member, env) {
                    NominalAt::NotNominal => {}
                    NominalAt::Declarations(found) => declarations.extend(found),
                    NominalAt::Incomplete => return NominalAt::Incomplete,
                }
            }
            normalize_nominal(declarations)
        }
        Shape::Intersection(members) => {
            let mut declarations = Vec::new();
            for member in members {
                match nominal_at(interner, member, env) {
                    NominalAt::Declarations(found) => declarations.extend(found),
                    NominalAt::NotNominal | NominalAt::Incomplete => return NominalAt::Incomplete,
                }
            }
            normalize_nominal(declarations)
        }
        Shape::Other => match interner.with_data(ty, |data| {
            matches!(
                data,
                TyData::Error | TyData::Unknown | TyData::TypeParameter(_)
            )
        }) {
            true => NominalAt::Incomplete,
            false => NominalAt::NotNominal,
        },
    }
}

/// Stable deduplication of a nominal declaration set.
fn normalize_nominal(mut declarations: Vec<crate::analysis::ty::NominalDeclaration>) -> NominalAt {
    declarations.retain(|declaration| !declaration.name_range.is_empty());
    declarations.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| a.name_range.start().cmp(&b.name_range.start()))
            .then_with(|| a.name_range.end().cmp(&b.name_range.end()))
    });
    declarations.dedup_by(|a, b| a.path == b.path && a.name_range == b.name_range);
    match declarations.is_empty() {
        true => NominalAt::NotNominal,
        false => NominalAt::Declarations(declarations),
    }
}

/// The overload group POD behind a queried callee expression, when that
/// expression is the callee of a call the shared query resolved an overload
/// group for.
///
/// The **call** expression owns the selection (it is the one the argument
/// types were read at); the caller here queries the *callee*, so the entry is
/// found by callee identity. Every candidate is rendered from its own
/// declaration's parameter list, exactly like [`callable_signature`], so the
/// names, spans and instantiated displays of the whole group are available
/// without a second query.
fn call_overload(
    map: &BodyMap,
    result: &InferenceResult,
    expression: Option<ExprId>,
    types: &TyInterner,
) -> Option<TypeOverloadAt> {
    let expression = expression?;
    let call = result
        .call_overloads
        .get(expression.index())
        .and_then(|entry| entry.as_ref())
        .or_else(|| {
            result
                .call_overloads
                .iter()
                .flatten()
                .find(|call| call.callee == expression)
        })?;
    let signatures = call
        .candidates
        .iter()
        .map(|candidate| signature_at(map, candidate, types))
        .collect();
    Some(TypeOverloadAt {
        signatures,
        selected: call.selected,
        outcome: call.outcome,
        origin: call.origin,
    })
}

/// The POD signature of one candidate declaration: the instantiated parameter
/// types paired with the declaration's own parameter names and spans.
///
/// A lowered candidate (`candidate.def` is `Some`) resolves names and spans
/// from the lowered body. A nominal candidate has none
/// ([`CallOverloadCandidate::declared`] carries the declaration's rendered
/// surface text instead); its parameters are then rendered from that text, and
/// fall back to the instantiated display for an index beyond it.
fn signature_at(
    map: &BodyMap,
    candidate: &CallOverloadCandidate,
    types: &TyInterner,
) -> TypeSignatureAt {
    let lowered = candidate
        .def
        .and_then(|index| map.def_at(index))
        .and_then(params_of);
    let nominal = candidate.declared.as_ref();
    let params = candidate
        .signature
        .params
        .iter()
        .enumerate()
        .map(|(position, param)| {
            let declared = lowered.as_ref().and_then(|declared| declared.get(position));
            TypeParamAt {
                name: declared.and_then(|param| param.name.clone()),
                display: types.display(param.ty),
                is_recovery: types.with_data(param.ty, |data| {
                    matches!(data, TyData::Error | TyData::Unknown)
                }),
                decl_range: declared.and_then(|param| param.range),
                declared: nominal
                    .and_then(|declared| declared.params.get(position))
                    .map(ToString::to_string),
                optional: param.optional,
                rest: param.rest,
            }
        })
        .collect();
    TypeSignatureAt {
        label: nominal.map(|declared| declared.label.to_string()),
        params,
    }
}

/// The callable-signature POD for a queried function type, with the
/// declaration's parameter list resolved structurally through the body
/// arenas (never by re-parsing or by `TyId` identity).
fn callable_signature(
    map: &BodyMap,
    def: &DefWithBody,
    result: &InferenceResult,
    expression: Option<ExprId>,
    ty: TyId,
    types: &TyInterner,
) -> Option<TypeSignatureAt> {
    types.with_data(ty, |data| {
        let TyData::Function(signature) = data else {
            return None;
        };
        let declared = expression.and_then(|id| declared_params(map, def, result, id));
        let params = signature
            .params
            .iter()
            .enumerate()
            .map(|(index, param)| {
                let declared = declared.as_ref().and_then(|declared| declared.get(index));
                TypeParamAt {
                    name: declared.and_then(|param| param.name.clone()),
                    display: types.display(param.ty),
                    is_recovery: types.with_data(param.ty, |data| {
                        matches!(data, TyData::Error | TyData::Unknown)
                    }),
                    decl_range: declared.and_then(|param| param.range),
                    declared: None,
                    optional: param.optional,
                    rest: param.rest,
                }
            })
            .collect();
        Some(TypeSignatureAt {
            label: None,
            params,
        })
    })
}

/// One resolved declaration parameter: the single name it binds (when the
/// pattern binds exactly one) and its declared source span.
struct ResolvedParam {
    name: Option<String>,
    range: Option<TextRange>,
}

/// The declared parameter list behind a queried callable expression. A name
/// uses the lexical binding inference resolved (a declarator or nested
/// function inside the queried body), falling back to the module value space
/// (function declarations and declarator initializers); a member access
/// resolves through the receiver's object literal. Anything else — function
/// parameters, imports, `this`, nested chains without a literal — has no
/// resolvable declaration, which leaves the POD parameters display-only.
fn declared_params(
    map: &BodyMap,
    def: &DefWithBody,
    result: &InferenceResult,
    expression: ExprId,
) -> Option<Vec<ResolvedParam>> {
    match def.body.exprs.get(expression.index())? {
        Expr::Name(name) => {
            if let Some(initializer) = result.origins.get(&expression)
                && let Some(params) = callable_params(def, *initializer)
            {
                return Some(resolved_params(def, params));
            }
            let owner = binding_owner(map, name)?;
            params_of(map.def_for_owner(owner)?)
        }
        Expr::Member { object, name, .. } => {
            let name = name.as_deref()?;
            let (target, value) = receiver_value(map, def, result, *object)?;
            let Expr::Object(members) = target.body.exprs.get(value.index())? else {
                return None;
            };
            let member = members
                .iter()
                .find(|member| member.name.as_deref() == Some(name))?;
            let params = callable_params(target, member.value)?;
            Some(resolved_params(target, params))
        }
        Expr::Paren(inner) => declared_params(map, def, result, *inner),
        _ => None,
    }
}

/// The declared parameters of a def with a body: a function body's own
/// parameters, or the parameters of a declarator's callable initializer.
fn params_of(target: &DefWithBody) -> Option<Vec<ResolvedParam>> {
    let params: &[Param] = match target.body.declarator.as_ref() {
        None => &target.body.params,
        Some(declarator) => callable_params(target, declarator.initializer?)?,
    };
    Some(resolved_params(target, params))
}

/// The callable a value expression holds; parentheses unwrap and any other
/// expression is not a callable declaration.
fn callable_of(body: &Body, expression: ExprId) -> Option<&Callable> {
    let mut expression = expression;
    loop {
        match body.exprs.get(expression.index())? {
            Expr::Paren(inner) => expression = *inner,
            Expr::Arrow(callable) | Expr::Function(callable) => return Some(callable),
            _ => return None,
        }
    }
}

/// The parameter patterns of the callable a value expression holds.
fn callable_params(target: &DefWithBody, expression: ExprId) -> Option<&[Param]> {
    callable_of(&target.body, expression).map(|callable| callable.params.as_slice())
}

/// The name and declared span of each parameter pattern, in source order.
fn resolved_params(target: &DefWithBody, params: &[Param]) -> Vec<ResolvedParam> {
    params
        .iter()
        .map(|param| declared_param(target, param.pat))
        .collect()
}

/// One parameter's declared name and span. A simple binding spans its name
/// through its annotation; every other pattern spans whatever the lowering
/// recorded (destructuring annotations are not part of the pattern).
fn declared_param(target: &DefWithBody, pattern: PatId) -> ResolvedParam {
    match target.body.patterns.get(pattern.index()) {
        Some(Pat::Bind { name, ty, .. }) => {
            let range = target.source_map.pat_range(pattern).map(|binding| {
                ty.and_then(|ty| target.source_map.type_ref_range(ty))
                    .map_or(binding, |annotation| {
                        TextRange::new(binding.start(), annotation.end())
                    })
            });
            ResolvedParam {
                name: name.as_ref().map(ToString::to_string),
                range,
            }
        }
        Some(Pat::Object { .. } | Pat::Array { .. }) => ResolvedParam {
            name: None,
            range: target.source_map.pat_range(pattern),
        },
        _ => ResolvedParam {
            name: None,
            range: None,
        },
    }
}

/// The body-carrying declaration a top-level name binds to (module value
/// space). Local frames, imports, and type-only entries have no body.
fn binding_owner(map: &BodyMap, name: &str) -> Option<LocalId> {
    map.def_map()
        .lookup(Space::Value, name)?
        .iter()
        .copied()
        .find(|id| map.def_for_owner(*id).is_some())
}

/// Resolve a receiver expression to the def owning its value plus the value
/// expression carrying its members: an inline object literal stays in the
/// queried def, a name follows the binding inference resolved (a local
/// declarator or a module-level declaration), and a nested member follows
/// the property of the receiver's object literal.
fn receiver_value<'m>(
    map: &'m BodyMap,
    def: &'m DefWithBody,
    result: &InferenceResult,
    expression: ExprId,
) -> Option<(&'m DefWithBody, ExprId)> {
    match def.body.exprs.get(expression.index())? {
        Expr::Paren(inner) => receiver_value(map, def, result, *inner),
        Expr::Object(_) => Some((def, expression)),
        Expr::Name(name) => {
            if let Some(initializer) = result.origins.get(&expression) {
                return Some((def, *initializer));
            }
            let owner = binding_owner(map, name)?;
            let target = map.def_for_owner(owner)?;
            let initializer = target.body.declarator.as_ref()?.initializer?;
            Some((target, initializer))
        }
        Expr::Member { object, name, .. } => {
            let name = name.as_deref()?;
            let (target, value) = receiver_value(map, def, result, *object)?;
            let Expr::Object(members) = target.body.exprs.get(value.index())? else {
                return None;
            };
            let member = members
                .iter()
                .find(|member| member.name.as_deref() == Some(name))?;
            Some((target, member.value))
        }
        _ => None,
    }
}

/// The (id, range) pair with the shortest range containing `offset`.
fn best_range_containing(ranges: &[TextRange], offset: TextPosition) -> Option<(usize, TextRange)> {
    ranges
        .iter()
        .enumerate()
        .filter(|(_, range)| range.contains(offset))
        .min_by_key(|(_, range)| range.len())
        .map(|(id, range)| (id, *range))
}

// ------------------------------------------------------------- environment

/// A variable binding: a computed type, or a top-level def resolved lazily.
/// The optional expression on `Ready` is the declarator initializer (or the
/// nested function declaration) that bound the name *inside the def being
/// inferred*; name resolution already picked the innermost binding, so the
/// façade can resolve the declaration's parameters from it without guessing
/// scopes again.
#[derive(Clone, Copy, Debug)]
enum Binding {
    Ready(TyId, Option<ExprId>),
    Lazy(usize),
    /// A top-level value item the lowering gave no body (an ambient `declare`
    /// or an overload signature): it resolves to `unknown`, but the answer is
    /// produced at **read** time so the cached module frame stays independent
    /// of the query's interner. Interning `unknown` while building
    /// the frame would bind the cache to one `TyInterner`'s id space.
    Missing,
}

/// One lexical frame (module top level, function parameters, block).
///
/// The frame owns three maps. `bindings` is the lexical environment; `narrow`
/// holds **flow overrides** for names whose owning frame is this one or an
/// outer one — a narrow scope writes here and restores it on exit, which is
/// how a branch's refinement disappears after the branch. `declared` keeps the
/// declaration annotation of the names this frame declares, because the
/// interned type alone cannot spell a union the way the declaration wrote it.
/// `reassigned` marks the bindings this frame declares whose value an
/// assignment disturbed. records the reference's assigned flow type
/// as an override where the write's shape is provable; the mark remains for
/// every write it cannot name (a destructured/member target, a callable
/// barrier, an unnameable right-hand side), where the declared type must not be
/// trusted.
/// Every spelling that writes a binding marks it — a plain or compound `=`,
/// `++`/`--`, every destructuring leaf (nested, defaulted, rested), and a
/// `for (v of xs)`/`for (v in xs)` head; a member/element target writes a
/// property and marks nothing ([`assignment_targets`]).
/// `barrier` marks a nested callable's parameter frame: a lookup that has to
/// leave the frame to find its binding must not see a narrowing from outside
/// the callable, so a closure never captures a narrowing (the reference's own
/// conservative rule for mutable bindings, applied to every capture here). The
/// one exception is a callable the source **invokes immediately**
/// (`(() => v.length)()`): the reference keeps the enclosing refinement there
/// for names *and* member paths, so that frame is not a barrier and its
/// enclosing overrides stay visible.
///
/// `reassigned` is deliberately **monotonic**: it only grows, and
/// [`Context::begin_narrow`]/[`Context::end_narrow`] do not snapshot it. A
/// refinement is dropped at a join (only one arm may have refined the value),
/// but an assignment is *kept* at a join — either arm may have assigned, and
/// the merged state is then "may hold the assigned value", which is exactly
/// what the mark says.
#[derive(Clone, Debug, Default)]
pub(super) struct Frame {
    /// The lexical bindings, shared copy-on-write.
    ///
    /// The module frame is cloned into every def's lexical stack
    /// ([`Context::infer_def_inner`]); a plain `HashMap` there would copy one
    /// entry per top-level value for every def, which is the second half of
    ///  O(defs²). The binds that target the module frame
    /// ([`Context::infer_declarator_def`]) re-declare a name the frame already
    /// carries, so [`Frame::bind`]'s present-name path copies nothing; a bind
    /// of a genuinely new name still works through [`Arc::make_mut`] and copies
    /// only that def's view.
    bindings: Arc<HashMap<String, Binding>>,
    narrow: HashMap<String, Narrowed>,
    declared: HashMap<String, PatId>,
    /// The bindings this frame declares as an **unannotated declarator with no
    /// initializer** (`let v;`). The reference's declared type for such a
    /// binding is its `autoType`, and an assignment takes the widened assigned
    /// type rather than keeping the declaration
    /// (`getTypeAtFlowAssignment`'s `autoType` branch). The name is recorded
    /// at declaration time because the inferred binding type alone cannot tell
    /// this spelling from an annotated `unknown`.
    auto_declarations: HashSet<String>,
    reassigned: HashSet<String>,
    /// Bindings this frame declares whose flow the model has **engaged**: a
    /// fact about the binding was applied, or a condition mentioning it was
    /// read (whether or not the model turned that condition into a fact).
    ///
    /// Monotonic like [`Frame::reassigned`], and for the same reason: a fact's
    /// *effect* may be dropped at a join or by leaving a nested block, while the
    /// fact itself still happened, and the reference may then hold a narrower
    /// type than this model can name. The mark is the fail-closed half — "the
    /// binding's declared type is no longer trustworthy *because the flow
    /// touched it at all*" — and a consumer that reads meaning out of the
    /// declaration must stand down once it is set (
    /// `declared_only_reads`).
    engaged: HashSet<String>,
    /// The bindings this frame declares whose **definite assignment** the
    /// reference checks: the name, the declaration's name range
    /// and whether every path reaching the current point assigned it.
    ///
    /// An entry is present only where the reference's own gate admits the
    /// binding — a parameter, a declaration whose type admits
    /// `undefined`/`any`/`unknown`/`void`, and a `let x` with neither
    /// annotation nor initializer are exempt and stay absent, so a read of them
    /// can never be reported. The state is the must-analysis half of the flow
    /// walk: unlike [`Frame::reassigned`] it is not monotonic (a join keeps a
    /// binding assigned only where every completing arm assigned it) and unlike
    /// [`Frame::narrow`] it is not restored by [`Context::end_narrow`] but met
    /// by the branch that owns the join ([`Context::join_arms`]).
    tracked: HashMap<String, Tracked>,
    barrier: bool,
}

/// One binding the definite-assignment rule tracks.
#[derive(Clone, Copy, Debug)]
struct Tracked {
    /// The declaration's own name range, which the report records so the
    /// checker can read the declaration's own exemptions (`let x!: T`).
    declaration: TextRange,
    /// Whether every path reaching the current point assigned the binding.
    assigned: bool,
    /// The callable nesting depth the binding was declared at
    /// ([`Context::flow_depth`]). A read or write only touches the entry when
    /// the walk is at the same depth, which is the reference's own container
    /// rule: a nested callable owns its flow, an immediately invoked one does
    /// not.
    depth: usize,
}

/// A snapshot of every frame's definite-assignment state: what a branch arm is
/// walked from, and what the arms' exits are met into.
type TrackedState = Vec<HashMap<String, Tracked>>;

/// Meet two arms' exit states: a binding stays assigned only where both arms
/// assigned it, and a binding only one arm declared is dropped (the other arm
/// never declared it, so no read after the join resolves to it either).
fn meet_tracked(into: &mut TrackedState, other: &TrackedState) {
    for (frame, other) in into.iter_mut().zip(other.iter()) {
        frame.retain(|name, tracked| match other.get(name) {
            Some(other) => {
                tracked.assigned = tracked.assigned && other.assigned;
                true
            }
            None => false,
        });
    }
}

/// One flow override in a [`Frame`]: the type a recognized fact decided for a
/// binding, and whether that decision is **exact**.
///
/// `exact` is true only for a `null`/`undefined` comparison, whose narrowing
/// this model performs exactly: a value's nullishness is never split across a
/// union member, so filtering members by it yields the reference's own narrowed
/// type. Truthiness, a literal equality, `instanceof` and a discriminant test
/// can instead *rewrite* a member the filter can only keep or drop (`boolean`
/// becomes `false`, `string` becomes `'a'`, a base class becomes an
/// intersection), so for those the model's answer may be wider than the
/// reference's. A read they decided is therefore not evidence that its type is
/// the reference's narrowed type, and the declared-union guard in the relation
/// stage still applies to it.
///
/// # The invariant
///
/// An override is `exact` only when **every** fact in the chain that produced
/// it is exact: the fact being applied must narrow exactly *and* the type it is
/// applied to must itself be exact — the declared type when no override is in
/// force ([`Context::underlying_exactness`]). `exact` therefore describes the
/// whole narrowing decision, never the last atom alone: a nullish comparison
/// over the wider result of a filtering fact stays inexact.
///
/// Every write to a frame's `narrow` map upholds it. The two `apply_atom` sites
/// store `atom_exact && base_exact`; a disjunction (`Fact::Or`) is always
/// inexact because its disjuncts need not share a fact kind.
///
/// An assignment is the third case, and it is why exactness cannot be read off
/// the map alone: a write the model cannot name — a destructured/member target,
/// a callable barrier, an unnameable right-hand side — removes the override
/// and records the disturbance in the declaring frame's `reassigned` set
/// A write it *can* name records the
/// reference's assigned flow type as an assignment override instead (issue
/// whose own `exact` flag carries the chain; any fact applied afterwards
/// inherits that through [`Context::underlying_exactness`].
///
/// Which spellings assign is decided in one place, [`assignment_targets`]:
/// a plain name, every destructuring leaf of an array/object target (nested,
/// defaulted or rested), a `for (v of xs)`/`for (v in xs)` head, and `++`/`--`.
/// A member or element target (`obj.x = …`) writes no binding and marks none.
#[derive(Clone, Copy, Debug)]
struct Narrowed {
    ty: TyId,
    exact: bool,
    /// Whether this override was written by an **assignment** rather than by
    /// a condition fact. A write changes the binding for every later path, so
    /// a block scope lifts an assignment override into its parent frame on
    /// exit (the reference's flow follows the value, not the lexical block).
    /// A condition fact stays block-local: this model deliberately drops it at
    /// the block boundary rather than risk reading a refinement the reference
    /// does not hold.
    assignment: bool,
    /// Whether the facts that produced this override filtered `undefined` out
    /// of the value set: a truthy test, `!== undefined`, a
    /// `typeof` `undefined` cannot satisfy. The definite-assignment report
    /// reads the reference's *flow* type, which carries the unassigned marker
    /// as `undefined`, so a read whose in-force narrowing excluded `undefined`
    /// is not an uninitialized read even though the binding itself was never
    /// assigned.
    undefined_excluded: bool,
}

/// Whether applying `op` filters `undefined` out of the value set it is
/// applied to. The reference narrows with the marker's `undefined`
/// included, so every op whose filter rejects `undefined` removes it from the
/// read's flow type exactly as this predicate says. The discriminant member
/// comparison stays out: whether the reference's flow type drops the marker
/// there is not measured, and the fail-closed answer keeps the report.
fn op_excludes_undefined(op: &NarrowOp<'_>) -> bool {
    match op {
        NarrowOp::Truthy(positive) => *positive,
        NarrowOp::Typeof { kind, positive } => {
            if *positive {
                *kind != TypeofKind::Undefined
            } else {
                *kind == TypeofKind::Undefined
            }
        }
        NarrowOp::Null { positive, .. } => *positive,
        NarrowOp::Undefined { positive, .. } => !*positive,
        NarrowOp::Literal { positive, .. } => *positive,
        NarrowOp::InstanceOf { positive, .. } => *positive,
        NarrowOp::Property { .. } => false,
    }
}

/// Whether `fact`'s own filter removes `undefined`. A conjunction
/// removes it when any conjunct does — the facts are applied in order and
/// narrowing never adds a value back — while a disjunction removes it only when
/// **every** alternative does, because the union it produces keeps `undefined`
/// whenever one branch of it does.
fn fact_excludes_undefined(fact: &Fact) -> bool {
    match fact {
        Fact::Atom(atom) => atom_excludes_undefined(atom),
        Fact::And(items) => items.iter().any(fact_excludes_undefined),
        Fact::Or(items) => items.iter().all(fact_excludes_undefined),
        Fact::Not(inner) => fact_excludes_undefined(&(**inner).clone().negate()),
    }
}

/// [`op_excludes_undefined`] read on an atom.
fn atom_excludes_undefined(atom: &Atom) -> bool {
    match atom {
        Atom::Truthy(_) => true,
        Atom::Falsy(_) => false,
        Atom::TypeofEq(_, kind) => *kind != TypeofKind::Undefined,
        Atom::TypeofNe(_, kind) => *kind == TypeofKind::Undefined,
        Atom::NullEq(_, _) => true,
        Atom::NullNe(_, _) => false,
        Atom::UndefinedEq(_, _) => false,
        Atom::UndefinedNe(_, _) => true,
        Atom::LiteralEq(_, _) => true,
        Atom::LiteralNe(_, _) => false,
        Atom::InstanceOf(_, _) => true,
        Atom::InstanceOfNe(_, _) => false,
        Atom::PropEq(_, _, _) | Atom::PropNe(_, _, _) => false,
    }
}

impl Frame {
    fn bind(&mut self, name: &str, binding: Binding) {
        // `entry(..).or_insert(..)` semantics, but the shared table is only
        // copied when the name is actually absent. A top-level declarator's own
        // def re-binds the name the module frame already carries
        // ([`Context::infer_declarator_def`] into the frame `infer_def_inner`
        // seeded), so the common path is a lookup that finds the entry and
        // copies nothing (: an unconditional `make_mut` here cloned
        // the whole module frame once per def).
        if self.bindings.get(name).is_some() {
            return;
        }
        Arc::make_mut(&mut self.bindings).insert(name.to_string(), binding);
    }

    fn lookup(&self, name: &str) -> Option<Binding> {
        self.bindings.get(name).copied()
    }
}

/// The module frame: every top-level value name resolves lazily through its
/// def's own inference.
///
/// The frame is built **once per [`BodyMap`]** and cached on it:
/// the type stage's per-def loop, the module flow walk and the annotation
/// readers all ask through here, and only the first ask pays the build. The
/// cache lives on the map rather than in a global because a `BodyMap` is
/// immutable and replaced on every edit, so the frame expires exactly when the
/// lowering it was derived from does (see [`BodyMap::module_frame_cell`]).
///
/// The frame is interner-independent: every binding is either a def index
/// ([`Binding::Lazy`]) or [`Binding::Missing`], whose `unknown` is interned at
/// read time. That is what makes sharing one frame across the pulls of one
/// map safe even though each query owns a fresh [`TyInterner`].
fn module_frame<'a>(map: &'a BodyMap, counters: Option<&QueryCounters>) -> &'a Frame {
    map.module_frame_cell()
        .get_or_init(|| {
            if let Some(counters) = counters {
                counters.record_module_frame_build();
            }
            Arc::new(build_module_frame(map))
        })
        .as_ref()
}

/// Build the module frame from the map's top-level value items. Split from
/// [`module_frame`] so the cache is the one place that decides whether the
/// build happens.
fn build_module_frame(map: &BodyMap) -> Frame {
    let mut frame = Frame::default();
    for item in &map.tree().items {
        let Some(name) = item.name.as_deref() else {
            continue;
        };
        if matches!(
            item.kind,
            ItemKind::Function
                | ItemKind::ArrowFunction
                | ItemKind::Const
                | ItemKind::Let
                | ItemKind::Var
        ) {
            let binding = match map.def_index_of(item.id) {
                Some(index) => Binding::Lazy(index),
                None => Binding::Missing,
            };
            frame.bind(name, binding);
        }
    }
    frame
}

/// The one binding name every fact of `items` constrains, when there is one.
/// A disjunction over mixed subjects has no single base type to narrow, so it
/// is not applied.
fn common_subject(items: &[Fact]) -> Option<String> {
    let mut name: Option<&str> = None;
    for item in items {
        let subject = item.subject()?;
        match name {
            None => name = Some(subject),
            Some(current) if current == subject => {}
            Some(_) => return None,
        }
    }
    name.map(ToString::to_string)
}

/// A simple binding reference (a name, through parentheses).
fn simple_name(body: &Body, expression: ExprId) -> Option<String> {
    match body.exprs.get(expression.index())? {
        Expr::Paren(inner) => simple_name(body, *inner),
        Expr::Name(name) => Some(name.to_string()),
        _ => None,
    }
}

/// The callable expression a call's callee ultimately names, through any
/// parentheses — what [`Context::immediate_callee`] records so a callable the
/// source invokes on the spot can keep an enclosing narrowing. Any other callee
/// shape (`f`, `a.b`, `a[i]`, a conditional, a cast) names something this walk
/// does not read as an inline callable, so it answers the callee itself and no
/// frame is treated as immediate.
fn immediate_callable(body: &Body, callee: ExprId) -> ExprId {
    match body.exprs.get(callee.index()) {
        Some(Expr::Paren(inner)) => immediate_callable(body, *inner),
        _ => callee,
    }
}

/// The receiver and member name a callee expression ultimately names (issue
///
/// Three spellings are one member access, so they answer one
/// [`CalleeTarget`] and are read by one rule:
///
/// * `c.m` — the plain member read;
/// * `c?.m` — the optional chain, which is the **same** read behind a `?.`. The
///   question `?.` raises is whether the receiver may be `undefined`, and that
///   is answered by the receiver's own type (a union is not a named reference,
///   so a possibly-absent receiver forms no group), never by a second member
///   rule;
/// * `c['m']` — the element access whose index the source spells out. A
///   computed index (`c[key]`) names no member the declaration could be asked
///   about, so it is no group at all.
///
/// Parentheses are followed, as everywhere else in this module.
fn callee_target(body: &Body, callee: ExprId) -> Option<CalleeTarget> {
    match body.exprs.get(callee.index())? {
        Expr::Paren(inner) => callee_target(body, *inner),
        Expr::Member {
            object,
            name: Some(name),
            ..
        } => Some(CalleeTarget {
            receiver: *object,
            name: name.to_string(),
        }),
        Expr::Element { object, index, .. } => {
            let Expr::Lit(Lit::Str(name)) = body.exprs.get(index.index())? else {
                return None;
            };
            Some(CalleeTarget {
                receiver: *object,
                name: name.to_string(),
            })
        }
        _ => None,
    }
}

/// One callee's receiver expression and the member name it reads.
struct CalleeTarget {
    /// The receiver expression whose inferred type the group is gathered from.
    receiver: ExprId,
    /// The member name, spelled for the nominal environment's member table.
    name: String,
}

/// Whether a nested callable's body sees the enclosing `this`.
///
/// The two spellings differ in exactly this, and nothing else about how a body
/// is inferred — which is why this is a parameter of the one body-inference
/// path ([`Context::infer_callable`]) rather than a second copy of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThisBinding {
    /// An arrow function **captures** the `this` of the scope it is written
    /// in, so inside a class member body it is that class's instance.
    Captured,
    /// A `function` expression declares its **own** dynamic `this`. This model
    /// does not track that binding, so the enclosing class is shadowed and the
    /// body's `this` answers `unknown`: undecidable, and therefore failed
    /// closed rather than proving a dynamic receiver to be the enclosing class.
    Shadowed,
}

// ------------------------------------------------------------ the context

struct Context<'a> {
    map: &'a BodyMap,
    types: &'a TyInterner,
    /// Binding type per def owner, memoized for this query. The key is the
    /// body's own owner ([`BodyOwner`]), so a class member body memoizes
    /// exactly like a top-level declaration body and the two can never answer
    /// for each other.
    memo: HashMap<BodyOwner, TyId>,
    /// Def owners currently being inferred (cycle guard).
    stack: Vec<BodyOwner>,
    /// Lexical frames, innermost last.
    env: Vec<Frame>,
    /// Declared type parameters in scope, innermost last (P4.5a). A name in
    /// this stack is what makes `T` in an annotation a
    /// [`TyData::TypeParameter`] rather than a named type reference.
    type_params: Vec<HashMap<String, TyId>>,
    /// The shared, per-`BodyMap` module frame. Read-only: the
    /// lexical stack below is seeded by cloning it, and no inference step
    /// mutates the shared copy.
    module_frame: &'a Frame,
    /// The def index currently being inferred (its arena owns the expression
    /// and type-reference ids the resolver is handed).
    current_def: usize,
    /// The source map of the def being inferred (return ranges).
    source_map: BodySourceMap,
    /// Annotated return types of the callables being inferred, innermost last.
    ret_stack: Vec<Option<TyId>>,
    /// The class declaration whose **member body** is being inferred, and so
    /// the instance `this` denotes.
    ///
    /// It is threaded through the inference context beside `source_map` and
    /// `ret_stack` — saved and restored on every `ty_of_def` re-entry — rather
    /// than re-derived from a CST walk or passed alongside the receiver: the
    /// body map already knows which class each member body belongs to
    /// ([`BodyOwner::enclosing_class`]), and the receiver question
    /// (`Expr::This`) is the only consumer. `None` for every other body, where
    /// `this` keeps its historical `unknown`.
    enclosing_class: Option<LocalId>,
    /// Inference results per def index.
    results: HashMap<usize, InferenceResult>,
    /// The nominal environment: what a named type looks like and what an
    /// imported/ambient value name is. [`Seam::none`] for every caller that
    /// has none.
    seam: Seam<'a>,
    /// How many narrowing facts this **query** has applied. The cap keeps a
    /// pathological body from making the walk unbounded; the moment it is
    /// reached every later fact is recorded as `budget-exhausted` instead.
    narrow_used: usize,
    /// Whether this inference run has passed a control-flow event whose effect
    /// on a binding's type this model cannot account for: a
    /// condition no flow fact could be derived from (a call, an `in`, a
    /// variable comparison), a derived fact whose narrowing was refused, or an
    /// assignment whose result type the model cannot name ( records
    /// the nameable ones as flow overrides instead).
    ///
    /// The flag is **monotone**: once set, every later read in the run is
    /// possibly narrower in the reference than this model computed, which is
    /// exactly the ambiguity
    /// [`crate::analysis::ty::diagnostics`]'s declared-union guard exists for.
    /// It is read only by [`Context::member_read_is_decided`], and it can only
    /// make that predicate answer `false` — a model that never set it would
    /// report more, never less, so the flag is the fail-closed half of the
    /// slice.
    flow_gap: bool,
    /// The **member paths** a write target named in this def (`w.v = 1`,
    /// `u.v.n++`), so only a later read whose own path the write covers is
    /// refused. A write covers a read when its path is
    /// a prefix of the read's — the same path, or a receiver the write may have
    /// replaced — which keeps `w.v = 1` from closing an unrelated `u.v`, and
    /// `u.w = 1` from closing a sibling `u.v`. A binding write stays covered by
    /// [`Frame::reassigned`], and every target shape this helper cannot name
    /// keeps the monotone [`Context::flow_gap`].
    member_write_paths: HashSet<Vec<Box<str>>>,
    /// The member surfaces of module-level `type` aliases already read by this
    /// query, keyed by the alias name. `None` is a refusal and is
    /// memoized too, so a name with no expandable surface is not re-resolved at
    /// every member read. The map is bounded by the alias names one inference
    /// run actually reads — no external key, no cross-query state.
    alias_surfaces: RefCell<HashMap<Box<str>, Option<TyId>>>,
    /// Module-level `type` aliases currently being expanded, outermost first
    /// ([`Context::alias_ty`]). The stack is both the cycle guard and the
    /// budget: a name already on it, or a chain longer than
    /// [`MAX_ALIAS_EXPANSION_DEPTH`], is refused and keeps its
    /// [`TyData::Reference`] reading.
    alias_expansion: Vec<Box<str>>,
    /// Whether a module-level `type` alias is expanded at a named annotation.
    /// `false` for every relation and display reading (the alias name is what
    /// the reference prints and what stays opaque to assignability) and `true`
    /// only for [`return_annotation_ty`] — where the same flag additionally
    /// marks the reading that re-derives written-`any` intersection
    /// absorption from the syntax.
    expand_aliases: bool,
    /// The position of the annotation currently being read when the reading
    /// may refuse a module alias for a **statement-scope** shadow (issue
    /// `None` for every other reading: the member-surface and display
    /// readers have no single use-site offset and ask the coarse whole-def
    /// question, the fail-closed direction.
    current_type_at: Option<TextPosition>,
    /// Whether control can reach the statement being walked.
    /// Unreachable code neither reports an unassigned read nor assigns: the
    /// reference's flow query answers the declared type at an unreachable
    /// reference, so a statement after a `return`, a `throw`, a
    /// `never`-returning call or a provably infinite loop is silent here too.
    flow_reachable: bool,
    /// The callable expression the call currently being inferred invokes
    /// immediately. The reference's `getControlFlowContainer`
    /// skips an immediately invoked callable, so such a body shares the
    /// enclosing flow container: its writes reach the enclosing state and its
    /// reads are the enclosing container's reads. `None` everywhere else.
    iife_callee: Option<ExprId>,
    /// Whether this context walks items from **different lowered arenas**
    /// ( module-level definite-assignment pass: one declarator def
    /// per item, plus the synthetic module body). An expression id is
    /// arena-relative, so a binding this walk declares must then publish **no
    /// origin**: the declarator's initializer id belongs to another def's
    /// arena, and a later item reading it as its own would resolve a different
    /// expression entirely (`type_param_decls` follows an origin through the
    /// body it was handed, which is how a cross-arena origin becomes a cycle).
    /// The per-def paths keep their origins: there the initializer and the read
    /// share one arena by construction.
    single_arena: bool,
    /// How many nested callables the definite-assignment walk is inside
    /// A def's own body is depth 0, an immediately invoked
    /// callable keeps the enclosing depth, and any other nested callable adds
    /// one: a [`Tracked`] entry only answers at its own depth, which is how a
    /// closure's write stays inside the closure and a closure's read of an
    /// outer binding stays un-reported.
    flow_depth: usize,
    /// The callable expression the **call currently being inferred** invokes,
    /// when its callee is one: `(() => v.length)()` is an immediately-invoked
    /// callable, and the reference keeps an enclosing narrowing inside it
    /// Compared by [`ExprId`] — not as a "we are inside a
    /// callee" flag — so a callable that merely *appears* in a callee
    /// expression (`(cond ? (() => v) : f)()`) keeps its barrier.
    immediate_callee: Option<ExprId>,
    /// Every def index whose **body** this run read.
    /// Recorded by [`Context::note_def_read`] at each body-map resolution that
    /// can reach another def, so an inference memo can key the answer on the
    /// bodies it actually depended on. Diagnostic-only state: it never changes
    /// an answer.
    read_defs: RefCell<HashSet<usize>>,
}

/// One plain-binding assignment write captured before the invalidation drops
/// the antecedent narrowing, plus the value type inferred afterwards (issue
/// The record keeps the flow branch readable and bounded.
struct AssignmentWrite {
    spelling: BinOp,
    name: String,
    declared: TyId,
    is_auto: bool,
    antecedent: TyId,
    antecedent_exact: bool,
    value_ty: TyId,
}

impl<'a> Context<'a> {
    // -------------------------------------------------- name resolution

    /// Record that this run read `index`'s body through the body map.
    ///
    /// Every site that can answer from a def other than
    /// [`current_def`](Self::current_def) calls this before the read; the
    /// inference memo re-proves those bodies at lookup.
    /// The current def and the module body are not recorded: the first is the
    /// memo key itself, the second's text is the file's body-excluded proof.
    fn note_def_read(&self, index: usize) {
        if index < self.map.defs().len() {
            self.read_defs.borrow_mut().insert(index);
        }
    }

    fn ty_of_def(&mut self, index: usize) -> TyId {
        let Some(def) = self.map.def_at(index) else {
            return self.types.unknown();
        };
        self.note_def_read(index);
        let owner = def.owner;
        if let Some(&ty) = self.memo.get(&owner) {
            return ty;
        }
        if self.stack.contains(&owner) {
            return self.types.unknown();
        }
        self.stack.push(owner);
        let binding = self.infer_def_inner(index);
        self.stack.pop();
        self.memo.insert(owner, binding);
        binding
    }

    /// The type of `name` and, when the innermost binding is a declarator
    /// inside the def being inferred, the expression that declares it.
    /// Module-level names answer no origin: their declaration is found
    /// through the DefMap instead.
    ///
    /// This is the **type-space** counterpart of the binder's
    /// `scope::find_symbol`, not a second implementation of it: the frames here
    /// are inference's own (seeded per def, innermost last) and hold a `TyId`
    /// or a lazily inferred def, where a `Symbol` is a declaration with a name
    /// span. The lookup rules differ for that reason — this one walks outward
    /// through the frames and then falls back to the DefMap's value space to
    /// compute a type, while `find_symbol` scans one scope's symbol list and
    /// never leaves it (`scope::lookup_symbol` is the position-aware one).
    ///
    /// A flow override ([`Self::narrowed_at`]) wins over the declared type for
    /// the binding the innermost frame declares, which is what makes every
    /// consumer of the shared result read the same narrowed type.
    fn lookup_origin(&mut self, name: &str) -> (TyId, Option<ExprId>) {
        let Some(owner) = self
            .env
            .iter()
            .rposition(|frame| frame.lookup(name).is_some())
        else {
            return (self.top_level(name), None);
        };
        let narrowed = self.narrowed_at(name, owner);
        let Some(binding) = self.env[owner].lookup(name) else {
            return (self.top_level(name), None);
        };
        let (ty, origin) = match binding {
            Binding::Ready(ty, origin) => (ty, origin),
            Binding::Lazy(index) => (self.ty_of_def(index), None),
            Binding::Missing => (self.types.unknown(), None),
        };
        // The annotation alone is not always a *parameter* binding's body type,
        // but main's already publishes that reading at the binding itself
        // ([`Context::declared_param_ty`]/[`Context::param_leaf_ty`]: the `?`
        // marker adds `undefined`, a default that cannot itself be `undefined`
        // removes it), so a read keeps no second copy of the fact. The shape this
        // replaced was coarser and silenced a real report:
        // `function f(v: number | undefined = undefined): number { return v; }`
        // is the reference's TS 2322@56..65, pinned byte for byte by main's
        // `the_possibly_undefined_return_is_measured_and_fail_closed` row
        // `default-initializer-undefined`, so it cannot regress silently.
        let ty = narrowed.map_or(ty, |narrowed| narrowed.ty);
        (ty, origin)
    }

    /// The narrowing override in force for `name` whose binding lives in frame
    /// `owner`.
    ///
    /// The override may have been written in any frame at or inside `owner`
    /// (a branch scope writes to the frame it runs in), and the innermost one
    /// wins. The walk stops at a callable barrier above `owner`, so a closure
    /// never captures a narrowing from outside its own body.
    fn narrowed_at(&self, name: &str, owner: usize) -> Option<Narrowed> {
        for depth in (owner..self.env.len()).rev() {
            if self.env[depth].barrier && depth != owner {
                break;
            }
            if let Some(narrowed) = self.env[depth].narrow.get(name) {
                return Some(*narrowed);
            }
        }
        None
    }

    /// Whether some frame in scope binds `name` (so a fact about it can be
    /// applied at all).
    fn binds(&self, name: &str) -> bool {
        self.env.iter().any(|frame| frame.lookup(name).is_some())
    }

    /// The declaring pattern of the binding `name` resolves to, when the frame
    /// that owns the binding recorded one. The pattern is what carries the
    /// declaration's annotation, and with it the union order interning loses.
    fn binding_declaration(&self, name: &str) -> Option<PatId> {
        let owner = self
            .env
            .iter()
            .rposition(|frame| frame.lookup(name).is_some())?;
        self.env[owner].declared.get(name).copied()
    }

    /// Whether the binding `name` resolves to was written before this
    /// position. The **declaring** frame marks every binding a plain
    /// assignment targets ([`Context::invalidate_narrowing`]), and the mark is
    /// monotonic, so it holds for every later read — including reads after the
    /// branch that wrote it ([`Frame::reassigned`] is not restored by
    /// [`Context::end_narrow`]).
    fn binding_reassigned(&self, name: &str) -> bool {
        self.env
            .iter()
            .rposition(|frame| frame.lookup(name).is_some())
            .is_some_and(|owner| self.env[owner].reassigned.contains(name))
    }

    /// Mark the binding `name` resolves to as flow-engaged
    /// ([`Frame::engaged`]).
    fn engage_flow(&mut self, name: &str) {
        if let Some(owner) = self
            .env
            .iter()
            .rposition(|frame| frame.lookup(name).is_some())
        {
            self.env[owner].engaged.insert(name.to_string());
        }
    }

    /// Whether some flow fact or condition has already engaged the binding
    /// `name` resolves to ([`Frame::engaged`]).
    fn binding_engaged(&self, name: &str) -> bool {
        self.env
            .iter()
            .rposition(|frame| frame.lookup(name).is_some())
            .is_some_and(|owner| self.env[owner].engaged.contains(name))
    }

    /// Mark every binding named anywhere inside `expression` as engaged: the
    /// condition of an `if`/loop/ternary is where the reference narrows, and a
    /// condition this model reads as *no* fact (a user-defined type guard, an
    /// unmodelled comparison) still narrows there, so a consumer may not keep
    /// trusting the declaration for a binding the condition mentions.
    ///
    /// The walk is iterative over [`crate::analysis::body::child_exprs`] and
    /// bounded by the body's own expression count (a lowered body has no
    /// sharing, so the bound is never reached in practice; it keeps the scan
    /// total for a body built by anything else).
    fn engage_condition(&mut self, body: &Body, expression: ExprId) {
        let mut names = Vec::new();
        let mut stack = vec![expression];
        let mut budget = body.exprs.len() + 1;
        while let Some(current) = stack.pop() {
            if budget == 0 {
                break;
            }
            budget -= 1;
            match body.exprs.get(current.index()) {
                Some(Expr::Name(name)) => names.push(name.to_string()),
                Some(expr) => stack.extend(crate::analysis::body::child_exprs(expr)),
                None => {}
            }
        }
        for name in names {
            self.engage_flow(&name);
        }
    }

    /// Whether an **exact** narrowing override is in force for `name` at this
    /// position — the same lookup a read performs, so `true` means the read's
    /// type is the reference's own narrowed type for the facts that hold here,
    /// not merely the model's possibly wider answer.
    ///
    /// Two things qualify. The override may be *vacuous*
    /// (`NarrowReason::NoOverlap`): the fact was recognized and evaluated
    /// against the binding and it left the type unchanged, which for a nullish
    /// comparison is exactly what the reference does too. And it may be a real
    /// refinement. What it may *not* be is a fact whose narrowing this model
    /// performs more weakly than the reference ([`Narrowed::exact`]), or a read
    /// the flow model never reached at all (an unmodelled comparison, a write
    ///  does not name).
    fn exact_narrowing_in_force(&self, name: &str) -> bool {
        let Some(owner) = self
            .env
            .iter()
            .rposition(|frame| frame.lookup(name).is_some())
        else {
            return false;
        };
        self.narrowed_at(name, owner)
            .is_some_and(|narrowed| narrowed.exact)
    }

    /// Whether the type a new override for `name` would be applied to is itself
    /// exact: the declared type when no override is in force and no assignment
    /// disturbed the binding, otherwise the in-force override's own exactness.
    ///
    /// This is what keeps [`Narrowed::exact`] closed under chaining. A fact
    /// that narrows exactly (a nullish comparison) still answers over whatever
    /// type it is handed, so applying it to a filtering fact's wider result —
    /// or to the declared type an assignment has already invalidated — produces
    /// a wider result too. The chain, not the last atom, decides.
    fn underlying_exactness(&self, name: &str) -> bool {
        let Some(owner) = self
            .env
            .iter()
            .rposition(|frame| frame.lookup(name).is_some())
        else {
            return true;
        };
        match self.narrowed_at(name, owner) {
            Some(narrowed) => narrowed.exact,
            None => !self.env[owner].reassigned.contains(name),
        }
    }

    // ------------------------------------------------ definite assignment

    /// The declaration of the binding `name` reads when a reachable path may
    /// leave it unassigned — the reference's TS 2454 condition at a read
    ///
    /// Two conditions decide. The binding must be declared in the read's own
    /// flow container: a read of an outer binding from inside a nested callable
    /// is the reference's `isOuterVariable` case, whose `assumeInitialized`
    /// suppresses the report, and an IIFE is not a barrier for exactly the
    /// opposite reason. And the binding's tracked entry must still be
    /// unassigned. An untracked name — a parameter, an outer binding, a
    /// declaration the type gate exempted, a global — answers `None`, so this
    /// can only ever add a report a tracked declaration asked for.
    fn unassigned_read(&self, name: &str) -> Option<TextRange> {
        let owner = self
            .env
            .iter()
            .rposition(|frame| frame.lookup(name).is_some())?;
        let tracked = self.env[owner].tracked.get(name)?;
        if tracked.depth != self.flow_depth || tracked.assigned {
            return None;
        }
        // The reference's report reads the flow type *after* narrowing: a fact
        // that removed `undefined` (a truthy test, `!== undefined`, a `typeof`
        // `undefined` cannot satisfy) has removed the unassigned marker's
        // `undefined` with it.
        if self.undefined_excluded(name) {
            return None;
        }
        Some(tracked.declaration)
    }

    /// Record that a definite assignment left `name` assigned for every path
    /// that reaches the following statements. A write from inside a nested
    /// callable does not escape it — the reference's flow query never enters a
    /// nested function's flow — and a write in unreachable code does not run at
    /// all.
    fn mark_assigned(&mut self, name: &str) {
        if !self.flow_reachable {
            return;
        }
        let Some(owner) = self
            .env
            .iter()
            .rposition(|frame| frame.lookup(name).is_some())
        else {
            return;
        };
        if let Some(tracked) = self.env[owner].tracked.get_mut(name)
            && tracked.depth == self.flow_depth
        {
            tracked.assigned = true;
        }
    }

    /// The override in force for `name` when the **callable barrier is
    /// ignored**: the innermost override at or inside the binding's declaring
    /// frame, whether or not a nested callable's frame lies between.
    ///
    /// [`Self::narrowed_at`] stops at a barrier, which is this model's
    /// conservative rule for the *type* a closure read gets. The reference does
    /// not: it keeps an enclosing refinement inside a deferred closure for a
    /// name binding (`function f(v: string | undefined) { if (v) { const g =
    /// () => v.length; } }` is silent) while a **member path** read there is
    /// *not* narrowed (`if (b.v) { const g = () => b.v.length; }` is the
    /// reference's 18048, measured). So the crossing answer exists for names
    /// alone, and the nullish member rule reads it as the fail-closed direction
    /// whenever the visible type would report.
    fn narrowed_enclosing(&self, name: &str) -> Option<Narrowed> {
        let owner = self
            .env
            .iter()
            .rposition(|frame| frame.lookup(name).is_some())?;
        (owner..self.env.len())
            .rev()
            .find_map(|depth| self.env[depth].narrow.get(name).copied())
    }

    /// The override in force for a **member-path** subject (`b.v`), under the
    /// same callable-barrier rule [`Self::narrowed_at`] applies to a name: an
    /// override written inside a nested callable does not cross out, and an
    /// enclosing one does not cross in. Measured against the reference, which
    /// keeps a *deferred* closure's member-path read on the declared type
    /// (`if (b.v) { const g = () => b.v.length; }` is its 18048), so the barrier
    /// is right for paths even though the name rule needs to see past it
    /// ([`Self::narrowed_enclosing`]). A callable the source **invokes
    /// immediately** is not a barrier at all ([`Frame::barrier`]), so the IIFE
    /// spelling is the one both forms share.
    fn narrowed_path(&self, path: &str) -> Option<Narrowed> {
        for depth in (0..self.env.len()).rev() {
            if let Some(narrowed) = self.env[depth].narrow.get(path) {
                return Some(*narrowed);
            }
            if self.env[depth].barrier {
                break;
            }
        }
        None
    }

    /// The declared type of a member-path subject (`b.v`, `b.c.v`): the root
    /// name's in-force type, then one member read per link through the same
    /// [`Context::member_ty`] a real access uses, so the narrowing base and the
    /// read the rule reports cannot disagree.
    fn path_ty(&mut self, path: &str) -> Option<TyId> {
        let mut segments = path.split('.');
        let root = segments.next()?;
        let mut ty = self.lookup_origin(root).0;
        let mut links = 0usize;
        for segment in segments {
            ty = self.member_ty(ty, Some(segment));
            links += 1;
        }
        (links > 0).then_some(ty)
    }

    /// Whether a binding declared with type `declared` is one the rule tracks:
    /// the reference's `assumeInitialized` type gate read on the type side.
    /// `any`, `unknown` (one interned variant, and the sentinel an unannotated
    /// `let x` without an initializer degrades to) and `void` are exempt by the
    /// reference's own test, as is a declared type that admits `undefined` —
    /// such a read is already allowed to be `undefined`, so silence is the
    /// reference's answer. A recovery type is never a basis for a report.
    fn definite_assignment_tracked(&self, declared: TyId) -> bool {
        !self.types.with_data(declared, |data| {
            matches!(data, TyData::Unknown | TyData::Error | TyData::Void)
        }) && !contains_undefined(self.types, declared)
    }

    /// The declared type the gate above is read over for one declared leaf
    /// or `None` when it must stay **off** because the
    /// annotation is an alias this stage cannot read through.
    ///
    /// The reference's `assumeInitialized` test reads the *resolved* declared
    /// type, so `type U = number | undefined; let x: U;` exempts the binding
    /// exactly like the written union does — while the name a **display** or an
    /// assignability relation sees must stay the alias the source wrote, which
    /// is why this reading exists only here and never touches
    /// [`Binding::Ready`].
    ///
    /// `None` (gate off) is the fail-closed answer for every alias whose
    /// expansion this stage refuses: a `type A = A | number` cycle or a chain
    /// past the budget (the expansion leaves the name standing), a generic
    /// alias (`BodyMap::alias_type_ref` never registers one), a name a nested
    /// `type` declaration shadows **in this def's scope** (: the
    /// question is asked of [`BodyMap::shadows_alias`] with
    /// [`Context::current_def`], so an unrelated body's local alias no longer
    /// closes this read), and a name an import clause binds.
    ///
    /// The reference does **not** recover those declarations to a type that
    /// admits everything: it resolves them with its own rules and reports its
    /// own diagnostic (a generic alias instantiated to a non-`undefined` type,
    /// a shadowed module alias, and a chain past the budget all report TS 2454
    /// at the read — measured against the pinned compiler and recorded as
    /// [`FAMILY_BOUNDARY`](crate::analysis::infer) rows in
    /// `tests/analysis/flow_narrowing.rs`). Turning the gate off is therefore a
    /// **silent false negative**, kept because the expansion the gate would
    /// need is not built here; the alternative — reporting over the
    /// unexpanded name — invents reports, which is the worse failure.
    fn definite_assignment_gate_ty(
        &mut self,
        body: &Body,
        declarator: &Declarator,
        leaf: PatId,
        named: TyId,
    ) -> Option<TyId> {
        let Some(type_ref) = leaf_type_ref(body, leaf).or(declarator.type_ref) else {
            // No annotation: the declared type is the initializer's (or the
            // `let` recovery sentinel), and nothing needs expanding.
            return Some(named);
        };
        let saved = std::mem::replace(&mut self.expand_aliases, true);
        // The expansion must ask the shadow question at the **same** use site
        // the reading does, or a sibling block's nested `type` would refuse the
        // alias here and then the gate's own scoped check would see the
        // unexpanded name.
        let at = self
            .source_map
            .type_ref_range(type_ref)
            .map(|range| range.start());
        let saved_at = std::mem::replace(&mut self.current_type_at, at);
        let expanded = self.type_ref_ty(body, type_ref);
        self.current_type_at = saved_at;
        self.expand_aliases = saved;
        if self.unreadable_alias(body, type_ref, expanded) {
            return None;
        }
        Some(expanded)
    }

    /// Whether the annotation `type_ref` names a `type` alias whose expansion
    /// this stage could not read, so the definite-assignment gate must stay
    /// off.
    ///
    /// The shadow question is asked with the **annotation's own position**
    /// ([`BodySourceMap::type_ref_range`](crate::analysis::body::BodySourceMap::type_ref_range)),
    /// so a nested `type X` in a sibling block or in a nested function body —
    /// the same def, a different statement scope — does not close this read
    /// A missing range keeps the coarse whole-def answer, the
    /// fail-closed direction.
    fn unreadable_alias(&self, body: &Body, type_ref: TypeRefId, expanded: TyId) -> bool {
        let name = match body.type_refs.get(type_ref.index()) {
            Some(TypeRef::Name(name) | TypeRef::Generic { base: name, .. }) => name.as_ref(),
            _ => return false,
        };
        let at = self
            .source_map
            .type_ref_range(type_ref)
            .map(|range| range.start());
        if self.binds_import(name) {
            return true;
        }
        if !self.declares_alias(name) {
            // Not a module-level alias. A name a nested `type` may shadow with
            // **no module-level declaration to fall back to** is a local alias
            // this stage never reads (`local-alias-union`): the annotation has
            // no meaning here, so the gate stays off, and the reference is
            // silent for it too. A module-level `interface`/`class` of the same
            // name is the opposite case: the nested `type` shadows only an
            // *alias*'s expansion, the declaration stays readable, and the
            // reference reports TS 2454 at the read (measured for both kinds,
            // 2454@51..52 and 43..44). A primitive annotation (`number`) has no
            // declaration and is readable — the base reading this gate always
            // had.
            return self.map.shadows_alias(name, self.current_def, at)
                && self.map.def_map().lookup(Space::Type, name).is_none();
        }
        if self.map.shadows_alias(name, self.current_def, at) {
            return true;
        }
        // The expansion left an alias standing **at its own top level**: the
        // cycle guard or the depth budget refused it (`type A = A | number`,
        // a generic `type Box<T> = T | undefined`, a chain that ends in one of
        // those). A refusal the expansion buried in a property is not the same
        // answer — the reference reads `type Node = { next: Node }` as an
        // object type and still reports on an unassigned read of it — and an
        // alias that resolved to a *different* name (`type C = SomeClass`) did
        // expand.
        self.names_unreadable_alias(expanded)
    }

    /// Whether the top level of `ty` still names a `type` alias this stage could
    /// not expand, descending through the unions a self-referential alias
    /// writes (`type A = A | number` answers the union `A | number`).
    fn names_unreadable_alias(&self, ty: TyId) -> bool {
        if let Some(members) = self.types.with_data(ty, |data| match data {
            TyData::Union(members) => Some(members.clone()),
            _ => None,
        }) {
            return members
                .into_iter()
                .any(|member| self.names_unreadable_alias(member));
        }
        let path = self.types.with_data(ty, |data| match data {
            TyData::Reference(reference) => Some(reference.path.clone()),
            _ => None,
        });
        path.is_some_and(|path| self.declares_alias(&path))
    }

    /// Whether this file declares a top-level `type` alias of `name` — asked of
    /// the DefMap's type space so a **generic** alias (never registered as an
    /// expandable one) is told apart from a class or an interface.
    fn declares_alias(&self, name: &str) -> bool {
        self.map
            .def_map()
            .lookup(Space::Type, name)
            .is_some_and(|ids| {
                ids.iter().any(|id| {
                    self.map
                        .tree()
                        .get(*id)
                        .is_some_and(|item| item.kind == ItemKind::TypeAlias)
                })
            })
    }

    /// Whether an import clause of this file binds `name` (the module-level
    /// half of [`Context::top_level`]'s resolution).
    fn binds_import(&self, name: &str) -> bool {
        self.map
            .tree()
            .imports
            .iter()
            .any(|binding| binding.binding == name)
    }

    /// Whether the narrowing already in force for `name` filtered `undefined`
    /// out of its value set — the reference's own reason a read
    /// inside a truthy branch is not an uninitialized read.
    fn undefined_excluded(&self, name: &str) -> bool {
        let Some(owner) = self
            .env
            .iter()
            .rposition(|frame| frame.lookup(name).is_some())
        else {
            return false;
        };
        self.narrowed_at(name, owner)
            .is_some_and(|narrowed| narrowed.undefined_excluded)
    }

    /// The definite-assignment state of every frame in scope.
    fn tracked_snapshot(&self) -> TrackedState {
        self.env.iter().map(|frame| frame.tracked.clone()).collect()
    }

    /// Restore a state taken by [`Context::tracked_snapshot`].
    fn restore_tracked(&mut self, state: &TrackedState) {
        for (frame, saved) in self.env.iter_mut().zip(state.iter()) {
            frame.tracked = saved.clone();
        }
    }

    /// Enter one arm of a branch: the shared entry state, restored, and the
    /// reachability the arm starts from.
    fn begin_arm(&mut self, entry: &TrackedState, reachable: bool) {
        self.restore_tracked(entry);
        self.flow_reachable = reachable;
    }

    /// Leave one arm: its exit state, and whether the arm can reach its own
    /// end. Reachability is the same reading the missing-return rule uses
    /// ([`flow::falls_through`]), so a `return`, a `throw`, a `never` call, a
    /// provably infinite loop and a literal-condition `if` all answer here
    /// exactly what they answer there.
    fn end_arm(
        &mut self,
        body: &Body,
        arm: ExprId,
        result: &InferenceResult,
    ) -> (TrackedState, bool) {
        let completes = self.falls_through(body, arm, result);
        (self.tracked_snapshot(), self.flow_reachable && completes)
    }

    /// Join the arms of a branch that can complete: the state they agree on,
    /// and whether any of them reaches the code after the statement. No
    /// completing arm means the statement never completes, which is
    /// unreachable code for everything that follows it.
    fn join_arms(&mut self, arms: &[(TrackedState, bool)], entry_reachable: bool) {
        let mut live = arms.iter().filter(|(_, reachable)| *reachable);
        match live.next() {
            Some((first, _)) => {
                let mut joined = first.clone();
                for (other, _) in live {
                    meet_tracked(&mut joined, other);
                }
                self.restore_tracked(&joined);
                self.flow_reachable = entry_reachable;
            }
            None => self.flow_reachable = false,
        }
    }

    /// Whether `statement` can reach its own end, read over the results this
    /// walk has already produced (the expression types `falls_through` needs to
    /// see a `never` call and a `switch`'s guard coverage).
    fn falls_through(&self, body: &Body, statement: ExprId, result: &InferenceResult) -> bool {
        let types = self.types;
        let mut expr_ty = |expression: ExprId| result.expr_tys.get(expression.index()).copied();
        flow::falls_through(body, statement, types, &mut expr_ty)
    }

    /// Whether the immediately invoked callable `callable` can neither return
    /// nor complete, so the call invoking it never completes either.
    fn iife_cannot_complete(
        &self,
        body: &Body,
        callable: ExprId,
        result: &InferenceResult,
    ) -> bool {
        let types = self.types;
        let mut expr_ty = |expression: ExprId| result.expr_tys.get(expression.index()).copied();
        flow::iife_cannot_complete_at(body, callable, types, &mut expr_ty)
    }

    /// The module-level meaning of an unbound name (DefMap value space).
    fn top_level(&mut self, name: &str) -> TyId {
        if let Some(group) = self.map.def_map().lookup(Space::Value, name) {
            let ids: Vec<LocalId> = group.to_vec();
            for id in ids {
                let Some(item) = self.map.tree().get(id) else {
                    continue;
                };
                match item.kind {
                    ItemKind::Function
                    | ItemKind::ArrowFunction
                    | ItemKind::Const
                    | ItemKind::Let
                    | ItemKind::Var => {
                        return self
                            .map
                            .def_index_of(id)
                            .map_or_else(|| self.types.unknown(), |index| self.ty_of_def(index));
                    }
                    ItemKind::Class | ItemKind::Struct | ItemKind::Enum => {
                        return self.class_reference(name);
                    }
                    _ => continue,
                }
            }
            return self.types.unknown();
        }
        // An imported binding names a declaration outside this file, so the
        // DefMap cannot type it: ask the nominal environment's value half
        // (the SDK surface resolves the import binding to its declaration).
        if self
            .map
            .tree()
            .imports
            .iter()
            .any(|binding| binding.binding == name)
        {
            if let Some(ty) = self.nominal_value(name) {
                return ty;
            }
            return self.types.unknown();
        }
        // An ambient/global name the file does not declare either: the same
        // environment may still know it (an SDK global), before the historical
        // `error` recovery.
        if let Some(ty) = self.nominal_value(name) {
            return ty;
        }
        self.types.error()
    }

    /// The type the nominal environment's value half gives `name`, or `None`
    /// when there is no environment or it knows no such value.
    fn nominal_value(&self, name: &str) -> Option<TyId> {
        self.seam.values?.value(self.types, name)
    }

    /// The instance type `this` denotes in the body being inferred (issue
    /// the enclosing class declaration's own named reference, spelled by
    /// [`Self::class_reference`] — the same spelling `new C()` produces — so
    /// `this.m(1)` and `c.m(1)` are two receivers of one kind and are decided
    /// by [`Self::nominal_member_overloads`] and [`overload::select`] exactly
    /// alike. Nothing downstream of the receiver can tell which spelling the
    /// call was written with.
    ///
    /// `unknown` when the body is not a class member's (a module-level
    /// function's `this` names no class this stage models), which is the
    /// historical answer and stays fail-closed rather than guessing.
    ///
    /// Also `unknown` inside a nested `function` expression, whose own dynamic
    /// `this` shadows the class one: [`Context::infer_callable`] takes
    /// [`ThisBinding::Shadowed`] for that spelling and clears the enclosing
    /// class for exactly that body. An arrow function takes
    /// [`ThisBinding::Captured`] and keeps the class, because capturing the
    /// enclosing `this` is what an arrow does.
    fn this_ty(&mut self) -> TyId {
        let Some(class) = self.enclosing_class else {
            return self.types.unknown();
        };
        let Some(name) = self
            .map
            .tree()
            .get(class)
            .and_then(|item| item.name.as_deref())
        else {
            return self.types.unknown();
        };
        self.class_reference(name)
    }

    /// A class declaration's own named reference. The one place a class name
    /// becomes a type, so `new C()`, a class name in type position and `this`
    /// inside `C`'s own member body all read the same reference.
    fn class_reference(&self, name: &str) -> TyId {
        self.types.reference(name, Vec::new())
    }

    // ------------------------------------------------------ def walking

    /// Infer one def's body: the result is stashed for the façade and the
    /// def's binding type returned (a function's signature type, a
    /// declarator's widened initializer type).
    fn infer_def_inner(&mut self, index: usize) -> TyId {
        let body = self.map.def_at(index).expect("def index").body.clone();
        self.source_map = self
            .map
            .def_at(index)
            .expect("def index")
            .source_map
            .clone();
        // `this` belongs to the body being inferred, so a def reached on demand
        // (`ty_of_def`) replaces it and the caller's own is restored below,
        // exactly like the source map and the frames.
        let saved_class = std::mem::replace(
            &mut self.enclosing_class,
            self.map
                .def_at(index)
                .and_then(DefWithBody::enclosing_class),
        );
        // A def's body is a flow container of its own: reachability starts
        // there and the enclosing walk gets its own back, exactly like the
        // frames, the source map and the enclosing class below. Without this a
        // `return` in a lazily inferred def (`ty_of_def` on a module-level
        // function) would leak into the caller's reachability.
        let saved_reachable = std::mem::replace(&mut self.flow_reachable, true);
        let saved_iife = self.iife_callee.take();
        let saved_depth = std::mem::replace(&mut self.flow_depth, 0);
        let saved_env = std::mem::take(&mut self.env);
        let saved_member_writes = std::mem::take(&mut self.member_write_paths);
        self.env = vec![Frame::clone(self.module_frame)];
        let mut result =
            InferenceResult::new(body.exprs.len(), body.patterns.len(), self.types.unknown());
        let is_function = body
            .root_expr
            .is_some_and(|root| matches!(body.exprs.get(root.index()), Some(Expr::Block(_))));
        let binding = if is_function {
            self.infer_function_def(&body, &mut result)
        } else {
            self.infer_declarator_def(&body, &mut result)
        };
        result.return_summary = self.return_summary_of(&result);
        self.results.insert(index, result);
        self.env = saved_env;
        self.member_write_paths = saved_member_writes;
        self.enclosing_class = saved_class;
        self.flow_reachable = saved_reachable;
        self.iife_callee = saved_iife;
        self.flow_depth = saved_depth;
        binding
    }

    /// The declared type an **unannotated** parameter leaf takes from its
    /// parameter's default initializer.
    ///
    /// The reference infers the parameter's type from the default value —
    /// `function f(v = 1)` types `v` as `number`, `= 'x'` as `string`, `= []`
    /// as `never[]` — so `v = undefined` inside such a body is the reference's
    /// TS 2322 and a legal `v = 2` stays silent. The widening is the one a
    /// `let` declarator's initializer takes (a literal widens to its
    /// primitive), and a destructured leaf takes its property's type off the
    /// same container, exactly like `Context::infer_declarator`.
    ///
    /// `None` when there is no default value (an unannotated parameter keeps
    /// the `unknown` sentinel) or when the leaf is neither the pattern itself
    /// nor a property of it.
    fn default_initializer_leaf_ty(
        &self,
        name: &str,
        leaf: PatId,
        pattern: PatId,
        initializer: Option<TyId>,
    ) -> Option<TyId> {
        let container = initializer?;
        match self.leaf_prop_ty(container, name) {
            Some(leaf_ty) => Some(leaf_ty),
            None if leaf == pattern => Some(self.widen(container, true)),
            None => None,
        }
    }

    fn infer_function_def(&mut self, body: &Body, result: &mut InferenceResult) -> TyId {
        // The function's own type parameters are in scope for its parameter
        // annotations, its return annotation, and its body alike.
        self.enter_type_params(&body.type_params);
        // Parameters share the body's root frame (source order).
        let mut frame = Frame::default();
        let mut params = Vec::with_capacity(body.params.len());
        for param in &body.params {
            let pattern = param.pat;
            let annotation = self.pattern_annotation(body, pattern);
            let param_ty = annotation.unwrap_or_else(|| self.types.unknown());
            params.push(FnParam {
                ty: param_ty,
                optional: param.is_optional(),
                rest: param.rest,
            });
            // A default initializer is inferred here, with the parameters bound
            // so far in scope: `= <expr>` may name an earlier parameter. Its
            // type decides whether the binding can still hold `undefined`
            // ([`Context::param_leaf_ty`]).
            let initializer_ty = param.initializer.map(|initializer| {
                self.env.push(frame.clone());
                let ty = self.infer_expr(body, initializer, Some(param_ty), result);
                self.env.pop();
                ty
            });
            for (name, leaf) in pattern_leaves(body, pattern) {
                // A leaf the source annotated keeps that annotation; with
                // nothing written anywhere, a **default value** is the
                // declaration.
                let annotated = self
                    .leaf_annotation(body, leaf)
                    .or_else(|| (leaf == pattern).then_some(annotation).flatten())
                    .or_else(|| {
                        annotation.is_none().then(|| {
                            self.default_initializer_leaf_ty(&name, leaf, pattern, initializer_ty)
                        })?
                    })
                    .unwrap_or_else(|| self.types.unknown());
                // Two facts, two homes: `pattern_tys` keeps the
                // **declared** type — the written annotation plus the `?`
                // marker's `undefined` — which the assignment relation reads,
                // while the frame binds the **flow** type a read observes (a
                // default initializer that cannot be `undefined` removes it).
                let declared_ty = self.declared_param_ty(param, annotated);
                let binding_ty = self.param_leaf_ty(param, annotated, initializer_ty);
                // The signature's parameter type is the same declaration: the
                // reference's `function f(v = 1) {}` is `(v?: number) => void`,
                // so a call's argument relation reads `number` there (issue
                // Only an **unannotated** parameter with a default value
                // retypes the signature: an annotation stays the written
                // spelling the signature label prints (`b?: string`, not
                // `b?: undefined | string`).
                if annotation.is_none()
                    && leaf == pattern
                    && let Some(slot) = params.last_mut()
                {
                    slot.ty = declared_ty;
                }
                result.pattern_tys[leaf.index()] = declared_ty;
                frame.bind(&name, Binding::Ready(binding_ty, None));
                declare_leaf(&mut frame, body, &name, leaf);
            }
        }
        self.env.push(frame);
        let annotated_ret = body.ret.map(|ty| self.type_ref_ty(body, ty));
        self.ret_stack.push(annotated_ret);
        self.infer_statement_opt(body, body.root_expr, result);
        let summary = self.return_summary_of(result);
        let ret = match body.ret {
            Some(tr) => self.type_ref_ty(body, tr),
            None => summary.unwrap_or_else(|| self.types.void()),
        };
        self.ret_stack.pop();
        self.leave_type_params();
        self.types.function(params, ret)
    }

    fn infer_declarator_def(&mut self, body: &Body, result: &mut InferenceResult) -> TyId {
        // A top-level declarator reuses the statement declarator logic with
        // the def's own declarator data (annotation = expected type).
        let Some(declarator) = body.declarator.clone() else {
            return self.types.unknown();
        };
        let mutable = pattern_mutable(body, declarator.pattern);
        let binding = self.infer_declarator(&declarator, body, mutable, result);
        if let Some(frame) = self.env.last_mut() {
            for (name, leaf) in pattern_leaves(body, declarator.pattern) {
                let leaf_ty = result
                    .pattern_tys
                    .get(leaf.index())
                    .copied()
                    .unwrap_or_else(|| self.types.unknown());
                frame.bind(
                    &name,
                    Binding::Ready(
                        leaf_ty,
                        body.declarator.as_ref().and_then(|d| d.initializer),
                    ),
                );
                declare_leaf(frame, body, &name, leaf);
            }
        }
        binding
    }

    /// The widened union of a body's collected returns; `None` when the body
    /// has none (bare returns contribute `undefined`).
    fn return_summary_of(&self, result: &InferenceResult) -> Option<TyId> {
        let mut union: Option<TyId> = None;
        for at in &result.returns {
            let contribution = at.ty.unwrap_or_else(|| self.types.undefined());
            union = Some(match union {
                Some(current) => self.types.union(vec![current, contribution]),
                None => contribution,
            });
        }
        union
    }

    // ------------------------------------------------------ flow narrowing

    /// The fact a condition proves for `truthy` (`true`) or its negation
    /// (`false`). `None` for a shape the bounded fact language does not read.
    ///
    /// The name resolver is used only to type an `instanceof` right-hand side;
    /// it goes through the same binding resolution every other read uses.
    fn condition_fact(&mut self, body: &Body, cond: ExprId, truthy: bool) -> Option<Fact> {
        let types = self.types;
        let mut resolve = |name: &str| self.lookup_origin(name).0;
        flow::condition_fact(body, cond, truthy, types, &mut resolve)
    }

    /// The fact that holds for the right operand of a short-circuit operator:
    /// `a && b` reads `b` with `a` truthy, `a || b` with `a` falsy, and
    /// `a ?? b` with `a` nullish.
    fn short_circuit_fact(&mut self, body: &Body, op: BinOp, lhs: ExprId) -> Option<Fact> {
        match op {
            BinOp::And => self.condition_fact(body, lhs, true),
            BinOp::Or => self.condition_fact(body, lhs, false),
            BinOp::Nullish => Some(Fact::Atom(Atom::NullEq(
                simple_name(body, lhs)?.into(),
                true,
            ))),
            _ => None,
        }
    }

    /// Whether `statement` definitely leaves its enclosing body.
    fn terminates(&self, body: &Body, statement: ExprId) -> bool {
        flow::terminates(body, statement)
    }

    /// A saved narrowing scope: the frame whose overrides a branch may extend,
    /// and the map to restore when the branch ends.
    ///
    /// Only `narrow` is saved: a refinement may legitimately be dropped at the
    /// join, while [`Frame::reassigned`] is monotonic and must survive it.
    fn begin_narrow(&mut self) -> (usize, HashMap<String, Narrowed>) {
        let frame = self.env.len().saturating_sub(1);
        (frame, self.env[frame].narrow.clone())
    }

    fn end_narrow(&mut self, saved: (usize, HashMap<String, Narrowed>)) {
        let (frame, overrides) = saved;
        self.env[frame].narrow = overrides;
    }

    /// Apply one fact to the bindings in scope, extending the current frame's
    /// overrides. `result` receives the observable ledger entry.
    fn apply_fact(&mut self, fact: &Fact, result: &mut InferenceResult) {
        match fact {
            Fact::Atom(atom) => self.apply_atom(atom, result),
            Fact::And(items) => {
                for item in items {
                    self.apply_fact(item, result);
                }
            }
            Fact::Or(items) => {
                // A disjunction holds for one unknown alternative: narrow by
                // each and union the results. The subject must be common to
                // every disjunct, and any unsupported disjunct aborts the
                // whole request (a partially-known union would be a guess).
                let Some(name) = common_subject(items) else {
                    result
                        .narrowing
                        .record(NarrowReason::UnsupportedShape.reason());
                    // A fact the model recognized but cannot apply leaves the
                    // binding at its declared (possibly wider) type while the
                    // reference narrows: ambiguous from here on.
                    self.flow_gap = true;
                    return;
                };
                if !self.binds(&name) {
                    return;
                }
                self.engage_flow(&name);
                if !self.spend_narrow(result) {
                    return;
                }
                let base = self.lookup_origin(&name).0;
                let mut budget = NarrowBudget::new(NarrowBudget::DEFAULT);
                let undefined_excluded =
                    self.undefined_excluded(&name) || fact_excludes_undefined(fact);
                match self.narrow_by_fact(base, fact, &mut budget) {
                    Ok(next) => {
                        // A disjunction's disjuncts need not share a fact kind,
                        // so its result is never an exact decision.
                        self.env
                            .last_mut()
                            .expect("a frame is in scope")
                            .narrow
                            .insert(
                                name,
                                Narrowed {
                                    ty: next,
                                    exact: false,
                                    assignment: false,
                                    undefined_excluded,
                                },
                            );
                        result.narrowing.applied += 1;
                    }
                    Err(reason) => result.narrowing.record(reason.reason()),
                }
            }
            Fact::Not(inner) => {
                let negated = (**inner).clone().negate();
                self.apply_fact(&negated, result);
            }
        }
    }

    /// Apply one atom to the binding it names.
    fn apply_atom(&mut self, atom: &Atom, result: &mut InferenceResult) {
        let name = atom.subject().to_string();
        if !self.binds(&name) {
            // A **member path** (`b.v`) is not a binding, but the reference
            // narrows it exactly like one: `if (b.v) { … }` refines `b.v` for
            // the branch. The same `narrowing::narrow` decides it, over the
            // path's declared member type, and the override is keyed by the
            // path's own text so a member read finds it. Every other unbound
            // subject is refused here, recording nothing, exactly as before.
            if let Some(op) = self.narrow_op(atom) {
                self.narrow_path_subject(&name, op, result);
            }
            return;
        }
        // A fact the model recognizes is *engagement* even when it changes
        // nothing ([`Frame::engaged`]): the binding's flow has been touched, and
        // a consumer reading the declared type must stand down from here on.
        self.engage_flow(&name);
        if !self.spend_narrow(result) {
            return;
        }
        let base = self.lookup_origin(&name).0;
        let Some(op) = self.narrow_op(atom) else {
            // A recognized fact with no type-level reading: the binding keeps
            // the declared type where the reference narrows it.
            self.flow_gap = true;
            return;
        };
        // A literal comparison on `object.prop` (`if (d.kind === 'a')`) narrows
        // the **binding** below, which is what a discriminated union needs, and
        // the **path** here, which is what a member read off a declared member
        // needs. The path is decided first, over the declared member type: the
        // binding's own answer can collapse the receiver to `never` when the
        // literal cannot overlap any of its members.
        match atom {
            Atom::PropEq(_, prop, literal) => {
                self.narrow_path_subject(
                    &format!("{name}.{prop}"),
                    NarrowOp::Literal {
                        literal: *literal,
                        positive: true,
                    },
                    result,
                );
            }
            Atom::PropNe(_, prop, literal) => {
                self.narrow_path_subject(
                    &format!("{name}.{prop}"),
                    NarrowOp::Literal {
                        literal: *literal,
                        positive: false,
                    },
                    result,
                );
            }
            _ => {}
        }
        // Exactness is a property of the whole decision chain, not of the last
        // atom: a nullish comparison narrows exactly, but only over a base that
        // is itself exact. Applying it to the result of a filtering fact that
        // answered wider than the reference would keep that wider type while
        // stamping it exact. See [`Narrowed::exact`].
        let base_exact = self.underlying_exactness(&name);
        let exact = base_exact && matches!(op, NarrowOp::Null { .. } | NarrowOp::Undefined { .. });
        let undefined_excluded = self.undefined_excluded(&name) || op_excludes_undefined(&op);
        let mut budget = NarrowBudget::new(NarrowBudget::DEFAULT);
        match narrowing::narrow(self.types, base, op, &mut budget, self) {
            Ok(next) => {
                self.env
                    .last_mut()
                    .expect("a frame is in scope")
                    .narrow
                    .insert(
                        name,
                        Narrowed {
                            ty: next,
                            exact,
                            assignment: false,
                            undefined_excluded,
                        },
                    );
                result.narrowing.applied += 1;
            }
            Err(reason) => {
                // A recognized fact that leaves the type unchanged still
                // *decided* the binding here. Recording the decision (with the
                // very type the fact was evaluated against) is what lets a
                // later read tell "the flow model evaluated this fact and it
                // removed nothing" from "the flow model never reached this
                // binding". The ledger keeps counting it as a refusal, because
                // the type did not get narrower.
                if reason == NarrowReason::NoOverlap {
                    self.env
                        .last_mut()
                        .expect("a frame is in scope")
                        .narrow
                        .insert(
                            name,
                            Narrowed {
                                ty: base,
                                exact,
                                assignment: false,
                                undefined_excluded,
                            },
                        );
                } else {
                    // A fact the model recognized but could not apply (an
                    // unsupported base, an exhausted budget): the binding keeps
                    // a type the reference may have narrowed.
                    self.flow_gap = true;
                }
                result.narrowing.record(reason.reason());
            }
        }
    }

    /// Apply one recognized fact to a **member-path** subject (`b.v`,
    /// `b.c.v`), keyed by the path's own text. The base is the path's declared
    /// member type, read exactly as a member access reads it
    /// ([`Context::path_ty`]), so a chain over the same path composes and a
    /// path this stage cannot type refuses.
    ///
    /// The override's `exact` is `false`: exactness is read only for a *name*
    /// lookup ([`Context::exact_narrowing_in_force`]), and a path key never
    /// answers one. Only a subject with a link is handled; a bare unbound name
    /// keeps the caller's refusal, ledger entry and all.
    fn narrow_path_subject(&mut self, path: &str, op: NarrowOp<'_>, result: &mut InferenceResult) {
        if !path.contains('.') {
            return;
        }
        if !self.spend_narrow(result) {
            return;
        }
        // The base is the type the read itself sees: an override already in
        // force for this path composes, so `switch (b.v) { case undefined: …;
        // case null: …; default: … }` excludes both — exactly as two `if`
        // guards would — instead of the second atom re-reading the declared
        // member type. Read through the same barrier rule the member read uses
        // ([`Self::narrowed_path`]), so the base and the read cannot disagree.
        let Some(base) = self
            .narrowed_path(path)
            .map(|narrowed| narrowed.ty)
            .or_else(|| self.path_ty(path))
        else {
            return;
        };
        let exact = false;
        let undefined_excluded = self
            .narrowed_path(path)
            .is_some_and(|narrowed| narrowed.undefined_excluded)
            || op_excludes_undefined(&op);
        let mut budget = NarrowBudget::new(NarrowBudget::DEFAULT);
        match narrowing::narrow(self.types, base, op, &mut budget, self) {
            Ok(next) => {
                self.env
                    .last_mut()
                    .expect("a frame is in scope")
                    .narrow
                    .insert(
                        path.to_string(),
                        Narrowed {
                            ty: next,
                            exact,
                            assignment: false,
                            undefined_excluded,
                        },
                    );
                result.narrowing.applied += 1;
            }
            Err(reason) => {
                if reason == NarrowReason::NoOverlap {
                    self.env
                        .last_mut()
                        .expect("a frame is in scope")
                        .narrow
                        .insert(
                            path.to_string(),
                            Narrowed {
                                ty: base,
                                exact,
                                assignment: false,
                                undefined_excluded,
                            },
                        );
                }
                result.narrowing.record(reason.reason());
            }
        }
    }

    /// Apply the **union** of a fall-through chain's entry conditions to a
    /// `case`'s shared body. `case 'a': case 'b': …` reaches the body by
    /// matching either guard, so the body's type is the union of the two
    /// narrowings — the reference is silent there.
    ///
    /// The caller passes the chain only when **every** guard on it produced a
    /// fact: a guard the reader refused may match `undefined`, and narrowing to
    /// the readable literals alone would then drop it.
    ///
    /// A name discriminant takes the existing disjunction reader (every fact
    /// shares the name as its subject). A member path narrows by the same union
    /// over the path's own type ([`Context::narrow_path_union`]), where a
    /// one-link literal guard is rewritten onto the path.
    fn apply_entry_union(
        &mut self,
        chain: &[Fact],
        path: Option<&str>,
        result: &mut InferenceResult,
    ) {
        match path {
            Some(path) => self.narrow_path_union(path, chain, result),
            None if chain.len() == 1 => self.apply_fact(&chain[0], result),
            None => self.apply_fact(&Fact::Or(chain.to_vec()), result),
        }
    }

    /// Apply `condition` in a scratch narrowing scope and answer the
    /// overrides it produced, leaving the enclosing frame untouched.
    ///
    /// The base every override is computed against is read through the whole
    /// frame chain, so an enclosing refinement still composes; only the
    /// *result* is kept out of the enclosing frame until the caller decides
    /// how the alternatives join.
    fn condition_overrides(
        &mut self,
        condition: &Fact,
        result: &mut InferenceResult,
    ) -> HashMap<String, Narrowed> {
        let frame = self.env.len();
        self.env.push(Frame::default());
        self.apply_fact(condition, result);
        let overrides = std::mem::take(&mut self.env[frame].narrow);
        self.env.pop();
        overrides
    }

    /// Narrow the enclosing frame to the **union** of the alternatives that
    /// reach the code after a `switch`.
    ///
    /// A subject every alternative narrowed takes the union of the
    /// alternatives' types; a subject an alternative did not narrow keeps the
    /// declared type, because that alternative's value is unconstrained there.
    /// A single alternative is copied verbatim, so the `default`-less switch
    /// whose every body leaves keeps the exact, non-union answer it had.
    fn join_fall_out(&mut self, alternatives: &[HashMap<String, Narrowed>]) {
        if alternatives.is_empty() {
            return;
        }
        let frame = self.env.len().saturating_sub(1);
        if let [single] = alternatives {
            for (key, narrowed) in single {
                self.env[frame].narrow.insert(key.clone(), *narrowed);
            }
            return;
        }
        let mut keys: Vec<&String> = alternatives[0].keys().collect();
        keys.sort();
        for key in keys {
            let mut members = Vec::with_capacity(alternatives.len());
            let mut undefined_excluded = true;
            let mut complete = true;
            for alternative in alternatives {
                match alternative.get(key) {
                    Some(narrowed) => {
                        members.push(narrowed.ty);
                        undefined_excluded &= narrowed.undefined_excluded;
                    }
                    None => {
                        complete = false;
                        break;
                    }
                }
            }
            if !complete {
                continue;
            }
            let ty = self.types.union(members);
            self.env[frame].narrow.insert(
                key.clone(),
                Narrowed {
                    ty,
                    // A union of alternatives is never an exact decision.
                    exact: false,
                    assignment: false,
                    undefined_excluded,
                },
            );
        }
    }

    /// Narrow a member-path subject by the **union** of `facts`' conditions,
    /// over the override already in force (or the declared member type). The
    /// path form of [`Context::apply_fact`]'s disjunction reading.
    fn narrow_path_union(&mut self, path: &str, facts: &[Fact], result: &mut InferenceResult) {
        if !path.contains('.') || facts.is_empty() {
            return;
        }
        if !self.spend_narrow(result) {
            return;
        }
        let Some(base) = self
            .narrowed_path(path)
            .map(|narrowed| narrowed.ty)
            .or_else(|| self.path_ty(path))
        else {
            return;
        };
        let union = if facts.len() == 1 {
            path_fact(&facts[0], path)
        } else {
            Fact::Or(facts.iter().map(|fact| path_fact(fact, path)).collect())
        };
        let exact = false;
        let undefined_excluded = self
            .narrowed_path(path)
            .is_some_and(|narrowed| narrowed.undefined_excluded)
            || fact_excludes_undefined(&union);
        let mut budget = NarrowBudget::new(NarrowBudget::DEFAULT);
        match self.narrow_by_fact(base, &union, &mut budget) {
            Ok(next) => {
                self.env
                    .last_mut()
                    .expect("a frame is in scope")
                    .narrow
                    .insert(
                        path.to_string(),
                        Narrowed {
                            ty: next,
                            exact,
                            assignment: false,
                            undefined_excluded,
                        },
                    );
                result.narrowing.applied += 1;
            }
            Err(reason) => {
                if reason == NarrowReason::NoOverlap {
                    self.env
                        .last_mut()
                        .expect("a frame is in scope")
                        .narrow
                        .insert(
                            path.to_string(),
                            Narrowed {
                                ty: base,
                                exact,
                                assignment: false,
                                undefined_excluded,
                            },
                        );
                }
                result.narrowing.record(reason.reason());
            }
        }
    }

    /// Charge one fact against the per-query cap, recording `budget-exhausted`
    /// when the cap is reached so a truncated run is observable.
    fn spend_narrow(&mut self, result: &mut InferenceResult) -> bool {
        if self.narrow_used >= MAX_NARROW_APPLICATIONS {
            result
                .narrowing
                .record(NarrowReason::BudgetExhausted.reason());
            return false;
        }
        self.narrow_used += 1;
        true
    }

    /// The type-level operation an atom denotes.
    fn narrow_op<'b>(&self, atom: &'b Atom) -> Option<NarrowOp<'b>> {
        Some(match atom {
            Atom::Truthy(_) => NarrowOp::Truthy(true),
            Atom::Falsy(_) => NarrowOp::Truthy(false),
            Atom::TypeofEq(_, kind) => NarrowOp::Typeof {
                kind: *kind,
                positive: true,
            },
            Atom::TypeofNe(_, kind) => NarrowOp::Typeof {
                kind: *kind,
                positive: false,
            },
            Atom::NullEq(_, loose) => NarrowOp::Null {
                positive: true,
                loose: *loose,
            },
            Atom::NullNe(_, loose) => NarrowOp::Null {
                positive: false,
                loose: *loose,
            },
            Atom::UndefinedEq(_, loose) => NarrowOp::Undefined {
                positive: true,
                loose: *loose,
            },
            Atom::UndefinedNe(_, loose) => NarrowOp::Undefined {
                positive: false,
                loose: *loose,
            },
            Atom::LiteralEq(_, literal) => NarrowOp::Literal {
                literal: *literal,
                positive: true,
            },
            Atom::LiteralNe(_, literal) => NarrowOp::Literal {
                literal: *literal,
                positive: false,
            },
            Atom::InstanceOf(_, class) => NarrowOp::InstanceOf {
                class: *class,
                positive: true,
            },
            Atom::InstanceOfNe(_, class) => NarrowOp::InstanceOf {
                class: *class,
                positive: false,
            },
            Atom::PropEq(_, prop, literal) => NarrowOp::Property {
                prop,
                literal: *literal,
                positive: true,
            },
            Atom::PropNe(_, prop, literal) => NarrowOp::Property {
                prop,
                literal: *literal,
                positive: false,
            },
        })
    }

    /// Narrow `base` by a whole fact formula, recursively. `Err` is the reason
    /// to record; for a conjunction an unsupported conjunct is skipped (less
    /// narrowing is sound) while budget exhaustion aborts the request.
    fn narrow_by_fact(
        &mut self,
        base: TyId,
        fact: &Fact,
        budget: &mut NarrowBudget,
    ) -> Result<TyId, NarrowReason> {
        match fact {
            Fact::Atom(atom) => {
                let Some(op) = self.narrow_op(atom) else {
                    return Err(NarrowReason::UnsupportedShape);
                };
                narrowing::narrow(self.types, base, op, budget, self)
            }
            Fact::And(items) => {
                let mut current = base;
                let mut applied = false;
                for item in items {
                    match self.narrow_by_fact(current, item, budget) {
                        Ok(next) => {
                            current = next;
                            applied = true;
                        }
                        Err(NarrowReason::BudgetExhausted) => {
                            return Err(NarrowReason::BudgetExhausted);
                        }
                        Err(_) => {}
                    }
                }
                if applied {
                    Ok(current)
                } else {
                    Err(NarrowReason::NoOverlap)
                }
            }
            Fact::Or(items) => {
                let mut union: Option<TyId> = None;
                for item in items {
                    let next = self.narrow_by_fact(base, item, budget)?;
                    union = Some(match union {
                        Some(current) => self.types.union(vec![current, next]),
                        None => next,
                    });
                }
                match union {
                    Some(narrowed) if narrowed != base => Ok(narrowed),
                    _ => Err(NarrowReason::NoOverlap),
                }
            }
            Fact::Not(inner) => {
                let negated = (**inner).clone().negate();
                self.narrow_by_fact(base, &negated, budget)
            }
        }
    }

    /// Drop any narrowing for `name` because an assignment may change it. The
    /// declared type (not a narrowed one) is what a later read observes, which
    /// matches the reference's rule that an assignment resets narrowing.
    ///
    /// The removal alone is not enough for exactness: the reference's type here
    /// is the *assigned* type. records it as an assignment override
    /// where the write is provable; for every other write the declaring frame
    /// still marks the binding as disturbed ([`Frame::reassigned`]). Without
    /// that mark, "no override" would read as "the declared type, therefore
    /// exact" and a later nullish comparison would be stamped exact over a type
    /// the reference has already changed.
    ///
    /// The mark goes on the **declaring** frame, not the current one: an
    /// assignment inside a branch body writes through a nested block frame that
    /// is popped before the branch merge, while the declaring frame is the one
    /// [`Context::end_narrow`] restores — and its `reassigned` set is not
    /// restored, so the disturbance survives the join.
    ///
    /// Callers collect the names through [`Context::invalidate_assignment_targets`],
    /// so a destructuring target invalidates every leaf it binds.
    fn invalidate_narrowing(&mut self, name: &str) {
        for frame in &mut self.env {
            frame.narrow.remove(name);
        }
        if let Some(owner) = self
            .env
            .iter()
            .rposition(|frame| frame.lookup(name).is_some())
        {
            self.env[owner].reassigned.insert(name.to_string());
        }
    }

    /// Drop any narrowing in force for a **member path** an assignment writes.
    ///
    /// The read of a property observes the flow type of its path, while a write
    /// changes that property; the reference resets the path's refinement at the
    /// write exactly as it resets a binding's (the assigned type it then
    /// observes is the member rule's own slice, so the declared member type is
    /// the honest approximation here). Removing the override from **every** frame
    /// mirrors [`Context::invalidate_narrowing`]: the guard ran in the frame
    /// that held the branch, while a later read may run in a nested block. A
    /// written path also invalidates its **subtree** (`u.v` replaces the object
    /// a recorded `u.v.n` fact read), so both the exact key and its descendants
    /// go.
    ///
    /// Without this, `u.v = …` left the guard's `never` (or narrowed member) in
    /// force for the rest of the branch and a later read of `u.v` observed a
    /// value the write had replaced. The write's own read is
    /// invalidated too, which is why the target expression's recorded
    /// [`InferenceResult::declared_member_reads`] entry — not its read type —
    /// is what the assignment relation consumes.
    fn invalidate_member_path(&mut self, path: &[Box<str>]) {
        let written = path.join(".");
        let mut nested = written.clone();
        nested.push('.');
        for frame in &mut self.env {
            frame
                .narrow
                .retain(|subject, _| subject != &written && !subject.starts_with(&nested));
        }
    }

    /// Record what an assignment (or `++`/`--`) target disturbs for the
    /// relation guard. A member or element path names the root binding whose
    /// reads the reference may have narrowed — neither the written path's
    /// assigned type nor the path projection is tracked — so only reads of that
    /// binding are refused. A plain binding needs nothing
    /// here ([`Context::invalidate_narrowing`] marks it reassigned for the same
    /// purpose) but keeps the monotone per-run ambiguity, because the
    /// collector's own coverage of destructuring targets is deliberately
    /// partial.
    fn note_assignment_disturbance(&mut self, body: &Body, target: ExprId) {
        // Only a member or element chain names a path the refinement can use; a
        // plain binding is already covered by [`Frame::reassigned`] and keeps
        // the monotone per-run ambiguity every other target shape keeps.
        match body.exprs.get(target.index()) {
            Some(Expr::Paren(inner)) => self.note_assignment_disturbance(body, *inner),
            Some(Expr::Member { .. } | Expr::Element { .. }) => {
                if let Some(path) = self.named_path(body, target) {
                    self.invalidate_member_path(&path);
                    self.member_write_paths.insert(path);
                } else {
                    self.flow_gap = true;
                }
            }
            _ => self.flow_gap = true,
        }
    }

    /// The binding path a name or a non-optional member chain names (`u`,
    /// `u.v`, `u.v.n`), or `None` for every expression this model cannot spell
    /// as one — an element access, a call result, a parenthesised cast.
    fn named_path(&self, body: &Body, expression: ExprId) -> Option<Vec<Box<str>>> {
        match body.exprs.get(expression.index())? {
            Expr::Paren(inner) => self.named_path(body, *inner),
            Expr::Name(name) => Some(vec![name.clone()]),
            Expr::Member {
                object,
                name: Some(name),
                optional: false,
            } => {
                let mut path = self.named_path(body, *object)?;
                path.push(name.clone());
                Some(path)
            }
            _ => None,
        }
    }

    /// Invalidate every binding an assignment target writes
    /// ([`assignment_targets`]): a plain name, and every destructuring leaf —
    /// nested, defaulted or rested. `obj.x = …` writes no binding, so it
    /// invalidates nothing; it is recorded instead as
    /// [`InferenceResult::member_writes`], because it does change a member read
    /// this stage types from the declaration alone.
    fn invalidate_assignment_targets(
        &mut self,
        body: &Body,
        target: ExprId,
        result: &mut InferenceResult,
    ) {
        let mut names = Vec::new();
        assignment_targets(body, target, &mut names);
        if names.is_empty() {
            result.member_writes = true;
        }
        for name in names {
            self.invalidate_narrowing(&name);
        }
    }

    /// The binding `name` resolves to, with its **declared** type (any flow
    /// override ignored) — the `declaredType` the reference's assignment rule
    /// branches on.
    fn declared_binding(&mut self, name: &str) -> Option<(usize, TyId)> {
        let owner = self
            .env
            .iter()
            .rposition(|frame| frame.lookup(name).is_some())?;
        let ty = match self.env[owner].lookup(name)? {
            Binding::Ready(ty, _) => ty,
            Binding::Lazy(index) => self.ty_of_def(index),
            Binding::Missing => self.types.unknown(),
        };
        Some((owner, ty))
    }

    /// `getAssignmentReducedType` (TS 4.9.5 `typescript.js:71112`) over a
    /// declared union, with the reference's internal `boolean` = `true|false`
    /// reading. `None` means the declaration is not a union, so the reference's
    /// flow type is the declaration unchanged.
    fn reduced_assignment_type(&self, declared: TyId, assigned: TyId) -> Option<TyId> {
        enum Members {
            Union(Vec<TyId>),
            Boolean,
            Other,
        }
        let members = match self.types.with_data(declared, |data| match data {
            TyData::Union(members) => Members::Union(members.clone()),
            TyData::Boolean => Members::Boolean,
            _ => Members::Other,
        }) {
            Members::Union(members) => members,
            Members::Boolean => {
                vec![
                    self.types.bool_literal(true),
                    self.types.bool_literal(false),
                ]
            }
            Members::Other => return None,
        };
        // Remove the declared members no assigned constituent can be
        // assignable to, then refuse the reduction unless the assigned type
        // fits the remainder (the reference's reduction heuristic).
        let reduced: Vec<TyId> = members
            .into_iter()
            .filter(|member| is_assignable(self.types, assigned, *member) != Verdict::NotAssignable)
            .collect();
        if reduced.is_empty() {
            return Some(declared);
        }
        let reduced = self.types.union(reduced);
        Some(
            if is_assignable(self.types, assigned, reduced) == Verdict::Assignable {
                reduced
            } else {
                declared
            },
        )
    }

    /// Whether the right-hand side's modelled type is one the assignment rule
    /// may name: a literal, or a read whose type is the reference's own
    /// (a declared-only read or a decided narrowing). Every other shape — a
    /// call result, a compound expression, a parenthesized cast — is a model
    /// approximation this rule must not turn into a narrower flow type.
    fn assignment_value_is_closed(
        &self,
        body: &Body,
        rhs: ExprId,
        value_ty: TyId,
        result: &InferenceResult,
    ) -> bool {
        if contains_unresolved(self.types, value_ty) {
            return false;
        }
        match body.exprs.get(rhs.index()) {
            Some(Expr::Lit(_)) => true,
            Some(Expr::Name(_)) => {
                result
                    .declared_only_reads
                    .get(rhs.index())
                    .copied()
                    .unwrap_or(false)
                    || result
                        .narrowed_reads
                        .get(rhs.index())
                        .copied()
                        .unwrap_or(false)
            }
            _ => false,
        }
    }

    /// Record the reference's `getTypeAtFlowAssignment` answer for one plain
    /// binding write, as the flow override the next read observes.
    ///
    /// The branches are the reference's own:
    ///
    /// * a **plain `=`** reduces a union declaration by the assigned type
    ///   ([`Self::reduced_assignment_type`]); a non-union declaration keeps the
    ///   declared type; an unannotated `let v;` (`Frame::auto_declarations`)
    ///   takes the widened assigned type;
    /// * a **compound** write takes `getBaseTypeOfLiteralType` of the
    ///   antecedent flow, never the right-hand side;
    /// * a **logical** write (`??=`/`||=`/`&&=`) joins the path that ran the
    ///   assignment with the path that skipped it, which the reference's flow
    ///   walk keeps as two antecedents.
    ///
    /// Every branch is fail-closed: a type carrying an unresolved sentinel, a
    /// value shape this rule cannot name, a union member set it cannot reduce,
    /// or a write from inside a nested callable (the reference resets a
    /// captured binding at the call, a container rule this model does not
    /// implement) records nothing and leaves the existing invalidation in
    /// place.
    fn record_assignment_flow(
        &mut self,
        write: AssignmentWrite,
        rhs: ExprId,
        body: &Body,
        result: &InferenceResult,
    ) {
        let AssignmentWrite {
            spelling,
            name,
            declared,
            is_auto,
            antecedent,
            antecedent_exact,
            value_ty,
        } = write;
        let Some(owner) = self
            .env
            .iter()
            .rposition(|frame| frame.lookup(&name).is_some())
        else {
            return;
        };
        // A write through a nested callable does not run on this path.
        if self.env[owner + 1..].iter().any(|frame| frame.barrier) {
            return;
        }
        let value_is_closed = self.assignment_value_is_closed(body, rhs, value_ty, result);
        let (ty, exact) = match spelling {
            BinOp::Assign => {
                if is_auto {
                    if !value_is_closed {
                        return;
                    }
                    (self.widen(value_ty, true), true)
                } else if let Some(reduced) = self.reduced_assignment_type(declared, value_ty) {
                    if !value_is_closed {
                        return;
                    }
                    (reduced, true)
                } else {
                    // A non-union declaration's flow type does not change.
                    if contains_unresolved(self.types, declared) {
                        return;
                    }
                    (declared, true)
                }
            }
            BinOp::AssignCompound => {
                if !antecedent_exact || contains_unresolved(self.types, antecedent) {
                    return;
                }
                (self.widen(antecedent, true), true)
            }
            BinOp::AssignNullish | BinOp::AssignOr | BinOp::AssignAnd => {
                if !value_is_closed || contains_unresolved(self.types, antecedent) {
                    return;
                }
                let assigned = match self.reduced_assignment_type(declared, value_ty) {
                    Some(assigned) => assigned,
                    None if !contains_unresolved(self.types, declared) => declared,
                    None => return,
                };
                let (op, filter_exact) = match spelling {
                    BinOp::AssignNullish => (
                        NarrowOp::Null {
                            positive: false,
                            loose: true,
                        },
                        true,
                    ),
                    BinOp::AssignOr => (
                        NarrowOp::Truthy(true),
                        // A truthiness filter keeps a `string`/`number` member
                        // whole, exactly as the reference does; a `boolean`
                        // member is the one shape the reference rewrites
                        // (`true`), so its presence makes the filter weaker
                        // than the reference and the override inexact.
                        !contains_boolean_family(self.types, antecedent),
                    ),
                    BinOp::AssignAnd => (NarrowOp::Truthy(false), false),
                    _ => unreachable!("the outer match narrowed the spelling"),
                };
                let mut budget = NarrowBudget::new(NarrowBudget::DEFAULT);
                let skipped = match narrowing::narrow(self.types, antecedent, op, &mut budget, self)
                {
                    Ok(skipped) => skipped,
                    Err(NarrowReason::NoOverlap) => antecedent,
                    Err(_) => return,
                };
                let ty = self.types.union(vec![skipped, assigned]);
                (ty, antecedent_exact && filter_exact)
            }
            _ => return,
        };
        let undefined_excluded = !contains_undefined(self.types, ty);
        self.env
            .last_mut()
            .expect("a frame is in scope")
            .narrow
            .insert(
                name.to_string(),
                Narrowed {
                    ty,
                    exact,
                    assignment: true,
                    undefined_excluded,
                },
            );
    }

    /// Join the flow overrides of the arms of an `if` (including the implicit
    /// `else`), writing the union back into `frame`.
    ///
    /// A binding an arm did not override holds the entry flow type, which is
    /// the fallback. The joined override is deliberately **inexact**: the
    /// union of the model's arm answers may be wider than the reference's
    /// (a filtering fact can answer wider), so it must not bypass the
    /// declared-union guard. The target shape still converges because its join
    /// (`'x'` on one arm, `string` on the other) is the non-union `string`,
    /// which the guard does not apply to.
    fn join_narrow_arms(
        &mut self,
        frame: usize,
        entry: &HashMap<String, Narrowed>,
        arms: &[(HashMap<String, Narrowed>, bool)],
    ) {
        // Only an arm that can reach the code after the statement contributes
        // its flow type; a `return`/`throw` arm is no path at all.
        let arms: Vec<&HashMap<String, Narrowed>> = arms
            .iter()
            .filter_map(|(narrow, reachable)| reachable.then_some(narrow))
            .collect();
        if arms.is_empty() {
            return;
        }
        let mut joined = entry.clone();
        let mut keys: Vec<String> = entry.keys().cloned().collect();
        for arm in &arms {
            for key in arm.keys() {
                if !keys.iter().any(|known| known == key) {
                    keys.push(key.clone());
                }
            }
        }
        for key in keys {
            // A member-path subject (`b.v`) is narrowed by a fact but is not a
            // binding: its fallback is not a declaration this join can name,
            // and the path's own block-local override is deliberately left
            // alone here (the path rules already restore it at the write).
            if !self.binds(&key) {
                continue;
            }
            if !arms.iter().any(|arm| arm.contains_key(&key)) {
                continue;
            }
            let fallback = self.lookup_origin(&key).0;
            let mut members = Vec::with_capacity(arms.len());
            for arm in &arms {
                members.push(arm.get(&key).map_or(fallback, |narrowed| narrowed.ty));
            }
            let ty = self.types.union(members);
            joined.insert(
                key,
                Narrowed {
                    ty,
                    exact: false,
                    assignment: false,
                    // A join can include a path that never assigned the
                    // binding, and its flow type then carries the reference's
                    // unassigned marker. Reporting `undefined` as excluded
                    // here would suppress the definite-assignment read on the
                    // very path that needs it (`if (cond()) { x = 1; }`).
                    undefined_excluded: false,
                },
            );
        }
        self.env[frame].narrow = joined;
    }

    // ------------------------------------------------------- statements

    fn infer_statement(&mut self, body: &Body, id: ExprId, result: &mut InferenceResult) {
        let expr = body.exprs[id.index()].clone();
        let ty = match expr {
            Expr::Block(statements) => {
                self.env.push(Frame::default());
                for statement in &statements {
                    self.infer_statement(body, *statement, result);
                    // Reachability is sticky: once a statement
                    // cannot reach its own end, no later one runs, so neither
                    // reports an unassigned read nor assigns a binding. The
                    // reading is the missing-return rule's own
                    // [`flow::falls_through`], which is what makes a `return`, a
                    // `throw`, a `never` call and a provably infinite loop end
                    // the walk here exactly as they do there.
                    if self.flow_reachable && !self.falls_through(body, *statement, result) {
                        self.flow_reachable = false;
                    }
                }
                // A write changes the binding for every later path, so an
                // assignment override survives the lexical block it was written
                // in — the reference's flow follows the value, not the brace.
                // A condition fact does not: this model deliberately drops it
                // at the block boundary rather than read a refinement the
                // reference may not hold, which is why only `assignment`
                // overrides are lifted. A name the block itself declares stays
                // (the write belonged to that inner binding).
                let mut frame = self.env.pop().expect("the block frame is in scope");
                let narrow = std::mem::take(&mut frame.narrow);
                if let Some(parent) = self.env.last_mut() {
                    for (name, narrowed) in narrow {
                        if narrowed.assignment && frame.lookup(&name).is_none() {
                            parent.narrow.insert(name, narrowed);
                        }
                    }
                }
                self.types.undefined()
            }
            Expr::Decl { kind, declarators } => self.infer_decl(kind, &declarators, body, result),
            Expr::Return(operand) => {
                let expected_ret = self.ret_stack.last().copied().flatten();
                let returned = operand.map(|operand| {
                    let ty = self.infer_expr(body, operand, expected_ret, result);
                    // Return position has no const context: literals widen
                    // (TS's return-type rule).
                    self.widen(ty, true)
                });
                let range = self
                    .source_map
                    .expr_range(id)
                    .unwrap_or_else(|| TextRange::empty(0u32.into()));
                result.returns.push(ReturnAt {
                    expr: operand,
                    range,
                    ty: returned,
                });
                self.flow_reachable = false;
                returned.unwrap_or_else(|| self.types.undefined())
            }
            Expr::If { cond, branches } => {
                self.infer_expr(body, cond, None, result);
                self.engage_condition(body, cond);
                let truthy = self.condition_fact(body, cond, true);
                let falsy = self.condition_fact(body, cond, false);
                // A condition this model derives no fact from is a
                // control-flow event it cannot account for: the reference may
                // have narrowed a binding on either side of it, so every read
                // from here on is ambiguous (`Context::flow_gap`).
                if truthy.is_none() || falsy.is_none() {
                    self.flow_gap = true;
                }
                let then_terminates = branches
                    .first()
                    .is_some_and(|branch| self.terminates(body, *branch));
                let else_terminates = branches
                    .get(1)
                    .is_some_and(|branch| self.terminates(body, *branch));
                // The definite-assignment join: every arm is
                // walked from the same entry state, and the code after the `if`
                // keeps a binding assigned only where every arm that can
                // complete assigned it. An arm a literal condition rules out is
                // no path at all — the same specialisation
                // [`flow::falls_through`] reads of the same condition.
                let entry = self.tracked_snapshot();
                let entry_reachable = self.flow_reachable;
                let (narrow_frame, entry_narrow) = self.begin_narrow();
                let live = flow::boolean_condition(body, cond);
                let mut arms: Vec<(TrackedState, bool)> = Vec::new();
                let mut narrow_arms: Vec<(HashMap<String, Narrowed>, bool)> = Vec::new();
                for (index, branch) in branches.iter().enumerate() {
                    let facts = if index == 0 { &truthy } else { &falsy };
                    let saved = self.begin_narrow();
                    self.begin_arm(&entry, entry_reachable);
                    if let Some(facts) = facts {
                        self.apply_fact(facts, result);
                    }
                    self.infer_statement(body, *branch, result);
                    // The arm's flow state, captured before `end_narrow`
                    // restores the entry overrides: a write inside the arm (or
                    // inside a block the arm opened) is what the join needs.
                    let arm_narrow = self.env[narrow_frame].narrow.clone();
                    self.end_narrow(saved);
                    let arm_state = self.end_arm(body, *branch, result);
                    if live.is_none_or(|live| live == (index == 0)) {
                        narrow_arms.push((arm_narrow, arm_state.1));
                        arms.push(arm_state);
                    }
                }
                if live != Some(true) && branches.len() < 2 {
                    // A missing `else` is a path of its own, and it is the path
                    // a literal `true` rules out. The reference applies the
                    // **negated** condition fact there; when the `then` arm
                    // definitely leaves, the early-return residual below is the
                    // same fact and applying it twice would be redundant, so
                    // that shape keeps the entry state for the join.
                    arms.push((entry, entry_reachable));
                    if then_terminates {
                        // Only this path reaches the code after the `if`; the
                        // early-return residual below applies the negated fact.
                        narrow_arms.push((entry_narrow.clone(), entry_reachable));
                    } else {
                        let saved = self.begin_narrow();
                        if let Some(facts) = &falsy {
                            self.apply_fact(facts, result);
                        }
                        narrow_arms.push((self.env[narrow_frame].narrow.clone(), entry_reachable));
                        self.end_narrow(saved);
                    }
                }
                self.join_arms(&arms, entry_reachable);
                if entry_reachable && self.flow_reachable {
                    self.join_narrow_arms(narrow_frame, &entry_narrow, &narrow_arms);
                }
                // Early return: a branch that definitely leaves the body lets
                // the code after the `if` rely on the opposite fact for the
                // branch that did not run.
                let residual: Option<&Fact> = if then_terminates && !else_terminates {
                    falsy.as_ref()
                } else if else_terminates && !then_terminates {
                    truthy.as_ref()
                } else {
                    None
                };
                if let Some(residual) = residual {
                    self.apply_fact(residual, result);
                }
                self.types.undefined()
            }
            Expr::While {
                cond,
                body: loop_body,
            } => {
                let facts = match cond {
                    Some(cond) => {
                        self.infer_expr(body, cond, None, result);
                        self.engage_condition(body, cond);
                        self.condition_fact(body, cond, true)
                    }
                    None => None,
                };
                // The exit path passes the condition, so the state the
                // condition left is the zero-iteration arm; the body's own exit
                // is the other one.
                let entry = self.tracked_snapshot();
                let entry_reachable = self.flow_reachable;
                // A loop's **exit** fact is not applied (a `break` may bypass
                // it), so a read inside or after a `while`/`for` may be
                // narrower in the reference than the loop body's own fact
                // leaves it — the same ambiguity, recorded once.
                if cond.is_some() {
                    self.flow_gap = true;
                }
                self.env.push(Frame::default());
                self.begin_arm(&entry, entry_reachable);
                if let Some(facts) = &facts {
                    self.apply_fact(facts, result);
                }
                self.infer_statement_opt(body, loop_body, result);
                let arm = loop_body.map(|arm| self.end_arm(body, arm, result));
                self.env.pop();
                let mut arms = vec![(entry, entry_reachable)];
                if let Some(arm) = arm {
                    arms.push(arm);
                }
                self.join_arms(&arms, entry_reachable);
                self.types.undefined()
            }
            Expr::DoWhile {
                body: loop_body,
                cond,
            } => {
                // The body runs before the condition is ever evaluated, so no
                // fact from it holds there; the loop's exit fact is not
                // modelled either (a `break` may bypass it), which keeps the
                // early-return rule fail closed. The loop-exit ambiguity both
                // loop shapes carry is recorded for the relation guard too.
                let entry = self.tracked_snapshot();
                let entry_reachable = self.flow_reachable;
                if cond.is_some() {
                    self.flow_gap = true;
                }
                self.env.push(Frame::default());
                self.begin_arm(&entry, entry_reachable);
                self.infer_statement_opt(body, loop_body, result);
                self.env.pop();
                if let Some(cond) = cond {
                    self.infer_expr(body, cond, None, result);
                    self.engage_condition(body, cond);
                }
                // The body always runs at least once, so the loop's only exit
                // runs the condition: its state is the exit state, and an arm
                // the condition cannot leave is handled by the enclosing
                // reachability fold.
                let arm = (self.tracked_snapshot(), self.flow_reachable);
                self.join_arms(&[arm], entry_reachable);
                self.types.undefined()
            }
            Expr::For {
                init,
                cond,
                update,
                body: loop_body,
            } => {
                // The head shares one frame with the body (the binder's
                // for-scope rule).
                self.env.push(Frame::default());
                if let Some(init) = init {
                    self.infer_statement(body, init, result);
                }
                let facts = match cond {
                    Some(cond) => {
                        self.infer_expr(body, cond, None, result);
                        self.engage_condition(body, cond);
                        self.condition_fact(body, cond, true)
                    }
                    None => None,
                };
                // The zero-iteration arm is the state the head left; the body's
                // own exit is the other one. The update runs after
                // the body in the reference; walking it before the arm keeps
                // this stage's existing order and only ever applies more
                // assignments than the reference, which is the fail-closed
                // direction.
                let entry = self.tracked_snapshot();
                let entry_reachable = self.flow_reachable;
                // The same loop-exit ambiguity `while` records.
                if cond.is_some() {
                    self.flow_gap = true;
                }
                if let Some(update) = update {
                    self.infer_expr(body, update, None, result);
                }
                self.begin_arm(&entry, entry_reachable);
                if let Some(facts) = &facts {
                    self.apply_fact(facts, result);
                }
                self.infer_statement_opt(body, loop_body, result);
                let arm = loop_body.map(|arm| self.end_arm(body, arm, result));
                self.env.pop();
                let mut arms = vec![(entry, entry_reachable)];
                if let Some(arm) = arm {
                    arms.push(arm);
                }
                self.join_arms(&arms, entry_reachable);
                self.types.undefined()
            }
            Expr::ForIn {
                head,
                iterable,
                body: loop_body,
            } => {
                // A `for…of`/`for…in` head may write an outer binding — the
                // lowering drops that spelling's operands, so the model cannot
                // tell whether the read a relation asks about will have been
                // assigned by the loop. Ambiguous, and recorded as such.
                self.flow_gap = true;
                self.env.push(Frame::default());
                if let Some(head) = head {
                    // A `for (const v of xs)` head declares a *new* binding and
                    // writes nothing already in scope, so it invalidates
                    // nothing. The other spelling — `for (v of xs)` /
                    // `for (v in xs)` — never reaches here: the lowering drops
                    // both operands of a head that is not a declaration
                    // (`ForIn { head: None, iterable: None }`, measured), so
                    // there is no target to collect. That is a latent
                    // inconsistency rather than a fabrication: the reference's
                    // post-loop type always includes the zero-iteration path,
                    // so the declared type this model reads is never narrower
                    // than the reference's, and a relation it reports is one
                    // the reference reports too (pinned by the
                    // `loop head assignment, incompatible target` row in
                    // `flow_narrowing.rs`). It needs the lowering fixed, which
                    // is out of this slice.
                    self.infer_statement(body, head, result);
                    match body.exprs.get(head.index()) {
                        // A `for (const v of xs)` head declares and assigns `v`
                        // before the body runs, so the body's read is not an
                        // uninitialized one.
                        Some(Expr::Decl { declarators, .. }) => {
                            let mut names = Vec::new();
                            for declarator in declarators {
                                for (name, _) in pattern_leaves(body, declarator.pattern) {
                                    names.push(name.to_string());
                                }
                            }
                            for name in names {
                                self.mark_assigned(&name);
                            }
                        }
                        // The other spelling — `for (v of xs)` / `for (v in xs)`
                        // — writes an existing binding. The head is an
                        // assignment target in the reference's own sense
                        // (`AssignmentKind::Definite`), so its own read is not
                        // reported, but it does **not** make the binding
                        // definitely assigned: the loop may iterate zero times,
                        // which is what the exit arm below still says.
                        Some(_) => {
                            for leaf in assignment_target_leaves(body, head) {
                                result.unassigned_reads[leaf.index()] = None;
                            }
                        }
                        None => {}
                    }
                }
                if let Some(iterable) = iterable {
                    self.infer_expr(body, iterable, None, result);
                }
                // `for…of`/`for…in` may iterate zero times, so the state before
                // the body is an exit arm of its own.
                let entry = self.tracked_snapshot();
                let entry_reachable = self.flow_reachable;
                self.infer_statement_opt(body, loop_body, result);
                let arm = loop_body.map(|arm| self.end_arm(body, arm, result));
                self.env.pop();
                let mut arms = vec![(entry, entry_reachable)];
                if let Some(arm) = arm {
                    arms.push(arm);
                }
                self.join_arms(&arms, entry_reachable);
                self.types.undefined()
            }
            Expr::Try {
                block,
                catch_binding,
                catch_block,
                finally_block,
            } => {
                // An exception can leave the `try` block at any point, so the
                // handler starts from the state the block was entered in — the
                // pre-try state, never the block's exit. A handler
                // that certainly leaves contributes no exit.
                let entry = self.tracked_snapshot();
                let entry_reachable = self.flow_reachable;
                // The two arms meet at the exit, but the catch arm starts from
                // the **pre-try** flow (an exception can leave the block at any
                // point). Assignment overrides a block lift outward would
                // otherwise leak from the try path into the handler, so the
                // entry narrowing is restored between the arms and after the
                // join; the `finally` block then runs on top of it.
                let (narrow_frame, entry_narrow) = self.begin_narrow();
                self.begin_arm(&entry, entry_reachable);
                self.infer_statement_opt(body, block, result);
                let mut arms: Vec<(TrackedState, bool)> = Vec::new();
                if let Some(block) = block {
                    arms.push(self.end_arm(body, block, result));
                }
                self.env[narrow_frame].narrow = entry_narrow.clone();
                if let Some(catch_block) = catch_block {
                    let mut frame = Frame::default();
                    if let Some(binding) = catch_binding {
                        let ty = self
                            .pattern_annotation(body, binding)
                            .unwrap_or_else(|| self.types.unknown());
                        result.pattern_tys[binding.index()] = ty;
                        for (name, leaf) in pattern_leaves(body, binding) {
                            let leaf_ty = self.leaf_annotation(body, leaf).unwrap_or(ty);
                            result.pattern_tys[leaf.index()] = leaf_ty;
                            frame.bind(&name, Binding::Ready(leaf_ty, None));
                            declare_leaf(&mut frame, body, &name, leaf);
                        }
                    }
                    self.env.push(frame);
                    self.begin_arm(&entry, entry_reachable);
                    self.infer_statement(body, catch_block, result);
                    arms.push(self.end_arm(body, catch_block, result));
                    self.env.pop();
                }
                self.env[narrow_frame].narrow = entry_narrow.clone();
                self.join_arms(&arms, entry_reachable);
                self.env[narrow_frame].narrow = entry_narrow;
                // The `finally` block runs on every exit that keeps going, so
                // its writes apply to the joined state; when no arm completed it
                // is unreachable code like the rest of the statement's tail.
                self.infer_statement_opt(body, finally_block, result);
                if let Some(finally) = finally_block
                    && self.flow_reachable
                    && !self.falls_through(body, finally, result)
                {
                    self.flow_reachable = false;
                }
                self.types.undefined()
            }
            Expr::Switch {
                discriminant,
                cases,
            } => {
                let discriminant = match discriminant {
                    Some(discriminant) => {
                        self.infer_expr(body, discriminant, None, result);
                        Some(discriminant)
                    }
                    None => None,
                };
                let types = self.types;
                // The discriminant's own flow subject, when it has one: a
                // member path (`b.v`) is narrowed **as a path**, so a shared
                // body and a `default` reach the read the rule consumes.
                let path = discriminant.and_then(|discriminant| {
                    // `path_subject` answers a bare name as well; only a member
                    // path is narrowed as a path (a name takes the same union
                    // through its binding).
                    flow::path_subject(body, discriminant)
                        .filter(|path| path.contains('.'))
                        .map(|path| path.to_string())
                });
                // All cases share one lexical scope (the binder's rule); each
                // case body additionally gets a narrowing scope of its own,
                // restored before the next case.
                self.env.push(Frame::default());
                // Each case is entered either from the switch head or by
                // falling through the previous case; a case body that can
                // complete is also an exit arm, because the `break` this stage
                // cannot see is one of the ways a case body ends.
                // A `switch` with no `default` has the unmatched path as an arm
                // of its own.
                let head = self.tracked_snapshot();
                let head_reachable = self.flow_reachable;
                let mut case_entry = head.clone();
                let mut case_entry_reachable = head_reachable;
                let mut arms: Vec<(TrackedState, bool)> = Vec::new();
                let mut has_default = false;
                // Phase one: type every guard and collect its fact **before any
                // body runs**, so a `default` negates every case guard wherever
                // it sits — the reference's `default` is order-independent
                let mut case_facts: Vec<Option<Fact>> = Vec::with_capacity(cases.len());
                for case in &cases {
                    let fact = match (discriminant, case.expr) {
                        (Some(discriminant), Some(guard)) => {
                            self.infer_expr(body, guard, None, result);
                            let fact = flow::equality_fact_of(body, discriminant, guard, types);
                            if fact.is_none() {
                                // A guard the equality reader refuses is a
                                // control-flow event this walk cannot account
                                // for, which is main's fact: a later read
                                // may be narrower in the reference than this
                                // model can name.
                                self.flow_gap = true;
                            }
                            fact
                        }
                        (_, Some(guard)) => {
                            self.infer_expr(body, guard, None, result);
                            self.flow_gap = true;
                            None
                        }
                        _ => None,
                    };
                    case_facts.push(fact);
                }
                // Exactly the guards the reader **can** turn into a fact. A
                // guard it refuses (`case h():`) contributes none, and that
                // omission is what keeps the negations below honest: they
                // exclude the guards that are provable and never guess at the
                // ones that are not.
                let guard_facts: Vec<Fact> = case_facts.iter().flatten().cloned().collect();
                // Phase two: the bodies.
                let mut fallthrough = false;
                // The guards of the fall-through chain that reaches the case
                // being inferred: a shared body (`case 'a': case 'b': …`) is
                // entered by matching **any** of them.
                let mut chain: Vec<Fact> = Vec::new();
                // Whether every guard in that chain produced a fact. Only then
                // is the chain's union the body's whole type: a guard the
                // reader refused could hold `undefined` for all this stage
                // knows, so narrowing to the readable guards alone would drop
                // it and silence a report the reference makes.
                let mut chain_complete = true;
                // The narrowing every clause body that can **complete** exits
                // with, and whether one of them exited under a condition this
                // model could not read. The code after the switch
                // is reached under the union of those alternatives plus, for a
                // `default`-less switch, the values that matched no readable
                // guard.
                let mut fall_out: Vec<HashMap<String, Narrowed>> = Vec::new();
                let mut fall_out_unreadable = false;
                for (index, case) in cases.iter().enumerate() {
                    let entered_by_fallthrough = fallthrough;
                    if !fallthrough {
                        chain.clear();
                        chain_complete = true;
                    }
                    match &case_facts[index] {
                        Some(fact) => chain.push(fact.clone()),
                        None if case.expr.is_some() => chain_complete = false,
                        None => {}
                    }
                    // Whether this clause's *entry* condition is one the fact
                    // reader can express. A clause entered by falling through
                    // needs the whole chain readable; a `default` needs at
                    // least one readable guard to exclude.
                    let entry_readable = if entered_by_fallthrough {
                        chain_complete && !chain.is_empty()
                    } else if case_facts[index].is_some() {
                        true
                    } else {
                        case.expr.is_none()
                    };
                    let saved = self.begin_narrow();
                    self.begin_arm(&case_entry, case_entry_reachable);
                    if case.expr.is_none() {
                        has_default = true;
                    }
                    if !fallthrough {
                        // The case is reached from the switch head, not by
                        // falling through, so its own guard is a fact. A
                        // `default` is the negation of every readable case
                        // guard: the value reaching it matched none of them,
                        // wherever in the switch they sit. (A guard the reader
                        // cannot express is simply not excluded — the
                        // conservative side, since excluding less can only keep
                        // a report the reference also makes.)
                        if let Some(fact) = &case_facts[index] {
                            self.apply_fact(fact, result);
                        } else if case.expr.is_none() && !guard_facts.is_empty() {
                            // The `default` reaches exactly the values that
                            // matched **no** case guard, so its fact is the
                            // conjunction of the negated guards — not the
                            // negation of their conjunction, which would be the
                            // weaker `d !== g1 || d !== g2` and would keep a
                            // member's `undefined` after `case undefined`
                            self.apply_fact(&negated_conjunction(&guard_facts), result);
                        }
                    } else if case.expr.is_some() && chain_complete && chain.len() > 1 {
                        // A **shared** body: it is entered by matching this
                        // case's guard or by falling into it from any earlier
                        // case in the chain, so its type is the **union** of
                        // those entry conditions — `case 'a': case 'b': return
                        // b.v.length;` is the reference's silence because the
                        // body is `'a' | 'b'` there.
                        self.apply_entry_union(&chain, path.as_deref(), result);
                    }
                    for statement in &case.body {
                        self.infer_statement(body, *statement, result);
                    }
                    // The clause's exit narrowing — its entry condition plus
                    // whatever its own body refined — read before the case
                    // scope is restored.
                    let exited = self.env.last().expect("a frame is in scope").narrow.clone();
                    self.end_narrow(saved);
                    if let Some(last) = case.body.last() {
                        arms.push(self.end_arm(body, *last, result));
                    } else {
                        arms.push((self.tracked_snapshot(), self.flow_reachable));
                    }
                    case_entry = self.tracked_snapshot();
                    case_entry_reachable = self.flow_reachable;
                    fallthrough = !case
                        .body
                        .last()
                        .is_some_and(|statement| self.terminates(body, *statement));
                    if fallthrough {
                        if entry_readable {
                            fall_out.push(exited);
                        } else {
                            fall_out_unreadable = true;
                        }
                    }
                }
                if !has_default {
                    arms.push((head, head_reachable));
                }
                self.env.pop();
                self.join_arms(&arms, head_reachable);
                // The fall-out condition: a value
                // reaches the code after the switch because a clause body that
                // can complete carried it out — under the condition that
                // clause was **entered** by — or, for a `default`-less switch,
                // because it matched no readable guard. The tail's type is the
                // **union** of those alternatives per subject: a subject every
                // alternative narrowed takes the union of their types, and a
                // subject only some of them narrowed stays at its declared
                // type, because the alternatives that did not narrow it can
                // hold anything.
                //
                // This is what makes `switch (v) { case undefined: return 0;
                // case 'a': ; } return v.length;` silent (`'a' | string` is
                // `string`) while `case undefined: break;` still reports
                // (`undefined | string`). A clause whose condition the reader
                // could not express makes the whole tail fail closed: narrowing
                // to the readable alternatives alone could drop a value the
                // reference keeps.
                if !fall_out_unreadable {
                    let mut alternatives = fall_out;
                    if cases.iter().all(|case| case.expr.is_some()) && !guard_facts.is_empty() {
                        alternatives.push(
                            self.condition_overrides(&negated_conjunction(&guard_facts), result),
                        );
                    }
                    self.join_fall_out(&alternatives);
                }
                self.types.undefined()
            }
            Expr::Throw(operand) => {
                self.infer_expr_opt(body, operand, result);
                self.flow_reachable = false;
                self.types.undefined()
            }
            Expr::With {
                cond,
                body: with_body,
            } => {
                if let Some(cond) = cond {
                    self.infer_expr(body, cond, None, result);
                }
                let entry = self.tracked_snapshot();
                let entry_reachable = self.flow_reachable;
                self.env.push(Frame::default());
                self.begin_arm(&entry, entry_reachable);
                self.infer_statement_opt(body, with_body, result);
                let arm = with_body.map(|arm| self.end_arm(body, arm, result));
                self.env.pop();
                // The body may not run at all, so the entry state is an arm of
                // its own — the same reading the missing-return rule makes of
                // this shape.
                let mut arms = vec![(entry, entry_reachable)];
                if let Some(arm) = arm {
                    arms.push(arm);
                }
                self.join_arms(&arms, entry_reachable);
                self.types.undefined()
            }
            Expr::Labeled(inner) => {
                self.infer_statement_opt(body, inner, result);
                self.types.undefined()
            }
            // A nested function declaration: its own signature type.
            Expr::Function(callable) => {
                let immediate = self.immediate_callee == Some(id);
                let ty = self.infer_callable(
                    body,
                    id,
                    &callable,
                    ThisBinding::Shadowed,
                    result,
                    immediate,
                );
                if let (Some(name), Some(frame)) = (callable.name.as_deref(), self.env.last_mut()) {
                    frame.bind(name, Binding::Ready(ty, Some(id)));
                }
                ty
            }
            // Any value expression at statement position.
            _ => self.infer_expr(body, id, None, result),
        };
        result.expr_tys[id.index()] = ty;
    }

    fn infer_statement_opt(
        &mut self,
        body: &Body,
        statement: Option<ExprId>,
        result: &mut InferenceResult,
    ) {
        if let Some(statement) = statement {
            self.infer_statement(body, statement, result);
        }
    }

    fn infer_expr_opt(
        &mut self,
        body: &Body,
        expression: Option<ExprId>,
        result: &mut InferenceResult,
    ) {
        if let Some(expression) = expression {
            self.infer_expr(body, expression, None, result);
        }
    }

    fn infer_decl(
        &mut self,
        kind: DeclKind,
        declarators: &[Declarator],
        body: &Body,
        result: &mut InferenceResult,
    ) -> TyId {
        let mutable = kind != DeclKind::Const;
        let mut bindings = Vec::with_capacity(declarators.len());
        for declarator in declarators {
            bindings.push(self.infer_declarator(declarator, body, mutable, result));
        }
        // The declaration statement's own type is the union of its bindings
        // (what a query on the statement shows).
        let first = bindings.first().copied();
        let mut union = first.unwrap_or_else(|| self.types.undefined());
        for binding in bindings.iter().skip(1) {
            union = self.types.union(vec![union, *binding]);
        }
        union
    }

    /// One declarator: infer its initializer with the annotation as the
    /// expected type, widen per the binding kind, bind the pattern's leaves
    /// into the current frame.
    fn infer_declarator(
        &mut self,
        declarator: &Declarator,
        body: &Body,
        mutable: bool,
        result: &mut InferenceResult,
    ) -> TyId {
        let expected = declarator.type_ref.map(|tr| self.type_ref_ty(body, tr));
        let initializer_ty = declarator
            .initializer
            .map(|init| self.infer_expr(body, init, expected, result));
        let binding = match (declarator.type_ref, initializer_ty) {
            (Some(tr), _) => self.type_ref_ty(body, tr),
            (None, Some(ty)) => self.widen(ty, mutable),
            (None, None) => self.types.unknown(),
        };
        for (name, leaf) in pattern_leaves(body, declarator.pattern) {
            let leaf_ty = match initializer_ty {
                // Destructured leaves take their property's type.
                Some(container) => self.leaf_prop_ty(container, &name),
                None => None,
            };
            let leaf_ty = self
                .leaf_annotation(body, leaf)
                .or(leaf_ty)
                .or_else(|| (leaf == declarator.pattern).then_some(binding));
            let leaf_ty = leaf_ty.unwrap_or_else(|| self.types.unknown());
            result.pattern_tys[leaf.index()] = leaf_ty;
            // The definite-assignment state of this declaration:
            // the binding starts assigned exactly when the declarator wrote an
            // initializer, and it is tracked only where the reference's gate
            // admits its declared type — read through the alias-expanding
            // reader, since the reference reads the *resolved* declared type.
            let tracked = self
                .definite_assignment_gate_ty(body, declarator, leaf, leaf_ty)
                .is_some_and(|declared| self.definite_assignment_tracked(declared));
            let declaration = self.source_map.pat_range(leaf);
            let assigned = declarator.initializer.is_some();
            let depth = self.flow_depth;
            // The declarator's initializer is an expression of *this* def's
            // arena; the multi-arena module pass must not hand it to a later
            // item as an origin ([`Context::single_arena`]).
            let origin = (!self.single_arena)
                .then_some(declarator.initializer)
                .flatten();
            if let Some(frame) = self.env.last_mut() {
                frame.bind(&name, Binding::Ready(leaf_ty, origin));
                declare_leaf(frame, body, &name, leaf);
                track_declared_leaf(frame, &name, declaration, tracked, assigned, depth);
                if declarator.type_ref.is_none()
                    && declarator.initializer.is_none()
                    && leaf == declarator.pattern
                {
                    frame.auto_declarations.insert(name.to_string());
                }
            }
        }
        binding
    }

    // ----------------------------------------------------- expressions

    fn infer_expr(
        &mut self,
        body: &Body,
        id: ExprId,
        expected: Option<TyId>,
        result: &mut InferenceResult,
    ) -> TyId {
        let ty = self.infer_expr_value(body, id, expected, result);
        result.expr_tys[id.index()] = ty;
        ty
    }

    fn infer_expr_value(
        &mut self,
        body: &Body,
        id: ExprId,
        expected: Option<TyId>,
        result: &mut InferenceResult,
    ) -> TyId {
        let expr = body.exprs[id.index()].clone();
        match expr {
            Expr::Error => self.types.error(),
            Expr::Lit(lit) => self.literal_ty(lit, expected),
            Expr::Name(name) => {
                let (ty, origin) = self.lookup_origin(&name);
                if let Some(origin) = origin {
                    result.origins.insert(id, origin);
                }
                // The read's provenance. The two facts are orthogonal: a
                // decided read may still observe the declared type (a fact
                // that removed nothing), and then the declaration remains the
                // faithful spelling. The consumer pairs them, using the
                // declaration only while the read's type is that declared type.
                if self.exact_narrowing_in_force(&name) {
                    result.narrowed_reads[id.index()] = true;
                }
                result.reassigned_reads[id.index()] = self.binding_reassigned(&name);
                result.declared_only_reads[id.index()] = !self.binding_engaged(&name);
                result.enclosing_narrowed_reads[id.index()] =
                    self.narrowed_enclosing(&name).map(|narrowed| narrowed.ty);
                result.declared_reads[id.index()] = self.binding_declaration(&name);
                // The definite-assignment mark: the declaration
                // this read may observe unassigned, recorded only while control
                // can reach the read.
                if self.flow_reachable
                    && let Some(declaration) = self.unassigned_read(&name)
                {
                    result.unassigned_reads[id.index()] = Some(declaration);
                }
                ty
            }
            Expr::This => self.this_ty(),
            Expr::Array(elements) => {
                let mut members = Vec::with_capacity(elements.len());
                for element in elements {
                    let ty = self.infer_expr(body, element, None, result);
                    // TS widens array literal elements before the union.
                    members.push(self.widen(ty, true));
                }
                self.types.array(self.types.union(members))
            }
            Expr::Object(members) => {
                let mut props = Vec::with_capacity(members.len());
                // A member without a static name (a spread or a computed key)
                // makes the literal's own property list a lower bound rather
                // than the whole member set; the interned type records that so
                // the member-existence verdict fails closed.
                let open = members.iter().any(|member| member.name.is_none());
                for member in members {
                    let ty = self.infer_expr(body, member.value, None, result);
                    // TS widens object literal property values.
                    let ty = self.widen(ty, true);
                    result.expr_tys[member.value.index()] = ty;
                    if let Some(name) = member.name {
                        props.push(ObjectProp {
                            name,
                            ty,
                            optional: false,
                        });
                    }
                }
                if open {
                    self.types.open_object_literal(props)
                } else {
                    self.types.object_literal(props)
                }
            }
            Expr::Member {
                object,
                name,
                optional,
            } => {
                let receiver = self.infer_expr(body, object, None, result);
                let (member, exact) = self.member_projection(receiver, name.as_deref());
                // The property's **declared** type over the receiver's type at
                // this position, recorded before the path override below: an
                // assignment relates its value to this type, while the read
                // observes the narrowed one. The receiver is the
                // expression's own (possibly narrowed) type, which is exactly
                // the reference's apparent type for the write relation.
                if !optional {
                    result.declared_member_reads[id.index()] = Some(member);
                }
                // A non-optional projection the model answered exactly over a
                // receiver no unmodelled event disturbed: the relation guard
                // may consume it as the reference's own type here.
                if !optional && self.member_read_is_decided(body, id, exact) {
                    result.decided_member_reads[id.index()] = true;
                }
                // A fact about this very path (`if (b.v) { … }`) narrows the
                // member read itself, exactly as the reference does, and the
                // narrowing base is the same declared member type read here (if
                // the path is not in force this is a no-op).
                let member = flow::path_subject(body, id)
                    .and_then(|path| self.narrowed_path(&path))
                    .map_or(member, |narrowed| narrowed.ty);
                if optional {
                    self.types.union(vec![member, self.types.undefined()])
                } else {
                    member
                }
            }
            Expr::Element {
                object,
                index,
                optional,
            } => {
                let receiver = self.infer_expr(body, object, None, result);
                let index_ty = self.infer_expr(body, index, None, result);
                let element = self.element_ty(receiver, index_ty);
                if optional {
                    self.types.union(vec![element, self.types.undefined()])
                } else {
                    element
                }
            }
            Expr::Call {
                callee,
                args,
                type_args,
            } => {
                // The callable this call invokes, looked through parentheses, so
                // a callable this stage infers next can tell it is immediately
                // invoked (`(() => v.length)()`).
                // The callee of an immediately invoked synchronous callable is
                // inferred with `iife_callee` set, so the callable body it
                // reaches shares this flow container.
                let iife = flow::immediately_invoked_callable(body, callee);
                let saved_iife = std::mem::replace(&mut self.iife_callee, iife);
                let saved_immediate = self.immediate_callee;
                self.immediate_callee = Some(immediate_callable(body, callee));
                let callee_ty = self.infer_expr(body, callee, None, result);
                self.iife_callee = saved_iife;
                self.immediate_callee = saved_immediate;
                // An IIFE whose body can neither return nor complete leaves the
                // call without a completion, so the statement holding it is
                // unreachable code for everything after it — the reading the
                // missing-return rule makes of the same shape.
                if let Some(iife) = iife
                    && self.iife_cannot_complete(body, iife, result)
                {
                    self.flow_reachable = false;
                }
                for arg in &args {
                    self.infer_expr(body, *arg, None, result);
                }
                let explicit: Vec<TyId> = type_args
                    .iter()
                    .map(|type_ref| self.type_ref_ty(body, *type_ref))
                    .collect();
                // The callee's signature, its declared type parameters and the
                // substitution applied to it are read **before** the group
                // check, because the entry they feed is the group's early
                // return must not skip. `CallTypeArgs` is the only input to
                // the checker's 2558 / 2344 reports and to the type-argument
                // inlay decision, so an overload group that answers the call's
                // type first still has to leave that entry behind.
                //
                // `signature` stays `None` for a nominal receiver group: its
                // callee is a `TyData::Reference`, not a `TyData::Function`,
                // so there is no single signature to instantiate. The entry is
                // still recorded — the declared parameter list where
                // `callee_type_params` could read one, and an empty
                // substitution otherwise — because that is the pre-
                // contract, and `declared: None` keeps the reports silent
                // exactly as it does on the single-signature path. The
                // `let Some(signature)` guard stays **below** the group check
                // for the same reason: hoisting it would reject the call
                // before selection ever ran.
                let signature = self.types.with_data(callee_ty, |data| match data {
                    TyData::Function(sig) => Some(sig.clone()),
                    _ => None,
                });
                let declared = self.callee_type_params(body, result, callee);
                let mapping = match &signature {
                    Some(signature) => self.call_mapping(
                        declared.as_ref().map(|(declared, _)| declared.as_slice()),
                        signature,
                        &explicit,
                        &args,
                        body,
                        result,
                    ),
                    None => Vec::new(),
                };
                // An overload group decides the call before the
                // single-signature path: a same-scope `function` group
                //  or a class method the receiver's declaration
                // answers. The one shared ordering selects a
                // candidate or fails closed to `unknown`; either way the
                // outcome is recorded in the def's ledger and the call's POD
                // entry, never guessed from the first declaration.
                if let Some(group) =
                    self.callee_overload_group(body, result, callee, &explicit, &args)
                {
                    self.record_call_type_args(id, declared, &explicit, &mapping, result);
                    return self.resolve_overload_call(
                        id,
                        callee,
                        group,
                        &args,
                        result,
                        SiteSide::Call,
                    );
                }
                let Some(signature) = signature else {
                    // No single signature and no group: the callee is not a
                    // function type. The verdict says whether that is provable
                    // (a primitive/object/array shape), which named declaration
                    // it is, or undecided (`unknown`/`any`, an unreadable
                    // declaration), so the type stage never has to classify the
                    // callee a second time.
                    let verdict = match self.callee_nominal(body, callee) {
                        Some(CalleeNominal::ClassValue) => CallTargetVerdict::ValueNotCallable,
                        // ArkUI's component syntax (`Index() { … }` or the
                        // plain `Index()` a `@Builder` writes) constructs the
                        // component; the reference compiler accepts it and the
                        // rule must not turn it into a class-value 2348
                        Some(CalleeNominal::StructValue) => CallTargetVerdict::Callable,
                        Some(CalleeNominal::Instance) => CallTargetVerdict::NotCallable,
                        // A callable interface is silent; one without a call
                        // signature is the 2349 family.
                        Some(CalleeNominal::Interface { call: true, .. }) => {
                            CallTargetVerdict::Callable
                        }
                        // A construct-only interface is the reference's 2348
                        // with the type's own spelling (`Value of type 'C' …`),
                        // not the 2349 family.
                        Some(CalleeNominal::Interface {
                            call: false,
                            construct: true,
                        }) => CallTargetVerdict::ValueNotCallableType,
                        Some(CalleeNominal::Interface { call: false, .. }) => {
                            CallTargetVerdict::NotCallable
                        }
                        None => callable::call_verdict(self.types, callee_ty),
                    };
                    result.call_targets[id.index()] = Some(CallTarget { verdict });
                    let is_unknown = self
                        .types
                        .with_data(callee_ty, |data| matches!(data, TyData::Unknown));
                    return if is_unknown {
                        self.types.unknown()
                    } else {
                        self.types.error()
                    };
                };
                self.record_call_type_args(id, declared, &explicit, &mapping, result);
                // A function type is callable, and its own (instantiated)
                // signature is the one the call relates its arguments to; the
                // selected-candidate record above stays untouched.
                result.call_targets[id.index()] = Some(CallTarget {
                    verdict: CallTargetVerdict::Callable,
                });
                instantiate(self.types, signature.ret, &mapping)
            }
            Expr::New {
                callee,
                args,
                type_args,
            } => {
                let callee_ty = self.infer_expr(body, callee, None, result);
                for arg in &args {
                    self.infer_expr(body, *arg, None, result);
                }
                // The construct site's **own** type-argument list:
                // `new Box<number>(1)` writes one, and it is related to the
                // *class's* declared type parameters exactly like a call's list
                // is related to its callee's. The same substitution then
                // instantiates the constructor's parameters, which is what
                // makes `new Box<number>('x')` the reference's 2345 rather than
                // a silent refusal.
                let explicit: Vec<TyId> = type_args
                    .iter()
                    .map(|type_ref| self.type_ref_ty(body, *type_ref))
                    .collect();
                let declared = self.class_type_parameters(body, callee);
                // The constructor group, from the two sources the one
                // selection serves: this file's class declaration (
                //  §2 — the checker's inference entry has no
                // nominal environment, so a project class's constructor has to
                // come from the lowered class members) and, when an
                // environment answers, the nominal declaration.
                // The shared ordering selects (or refuses) a constructor and
                // the outcome is recorded in the ledger, while the call keeps
                // the class type — a constructor's identity does not change
                // the instance type it produces.
                //
                // The nominal route answers only a class with **bodyless**
                // constructor declarations, so a class whose constructor has a
                // body is
                // always the file-local route's.
                let group = match self
                    .constructor_overload_group(callee_ty, body, result, &explicit, &args)
                {
                    Some(group) => Some((group, Vec::new())),
                    None => self.file_local_constructor_group(
                        body,
                        result,
                        callee,
                        declared.as_ref(),
                        &explicit,
                        &args,
                    ),
                };
                if let Some((group, mapping)) = group {
                    self.record_call_type_args(id, declared, &explicit, &mapping, result);
                    self.resolve_overload_call(
                        id,
                        callee,
                        group,
                        &args,
                        result,
                        SiteSide::Construct,
                    );
                } else {
                    self.record_call_type_args(id, declared, &explicit, &[], result);
                    // No group to select from. A class *value* this file
                    // declares is definitely constructable (the reference's
                    // silence), an instance is not, and an interface answers by
                    // the construct signature it writes; everything else falls
                    // back to the type-derived verdict, which never invents a
                    // constructable answer.
                    let verdict = match self.callee_nominal(body, callee) {
                        Some(CalleeNominal::ClassValue | CalleeNominal::StructValue) => {
                            CallTargetVerdict::Constructable
                        }
                        Some(CalleeNominal::Instance) => CallTargetVerdict::NotConstructable,
                        Some(CalleeNominal::Interface {
                            construct: true, ..
                        }) => CallTargetVerdict::Constructable,
                        // A call-only interface is the reference's TS 7009
                        // (implicit `any`) family, which this stage does not
                        // report: stay indeterminate rather than claim 2351.
                        Some(CalleeNominal::Interface {
                            construct: false,
                            call: true,
                        }) => {
                            CallTargetVerdict::Indeterminate(Indeterminate::FunctionAsConstructor)
                        }
                        Some(CalleeNominal::Interface {
                            construct: false,
                            call: false,
                        }) => CallTargetVerdict::NotConstructable,
                        None => {
                            if self.value_item_of(body, callee).is_some() {
                                CallTargetVerdict::Constructable
                            } else {
                                callable::construct_verdict(self.types, callee_ty)
                            }
                        }
                    };
                    result.call_targets[id.index()] = Some(CallTarget { verdict });
                }
                let is_reference = self
                    .types
                    .with_data(callee_ty, |data| matches!(data, TyData::Reference(_)));
                if is_reference {
                    callee_ty
                } else {
                    self.types.unknown()
                }
            }
            Expr::Unary { op, operand } => {
                if op == UnaryOp::IncDec {
                    // `v++` writes `v`, so a later read sees the declared
                    // type again; the target itself is read before the write.
                    // A member target writes no binding, which the collector
                    // already knows — the increment's own flow type is not
                    // tracked (the reference's compound branch), so the
                    // declared type is the fail-closed answer.
                    self.note_assignment_disturbance(body, operand);
                    self.invalidate_assignment_targets(body, operand, result);
                }
                let operand_ty = self.infer_expr(body, operand, None, result);
                // The reference mints a fresh negated literal only when the
                // operand *is* a numeric/bigint literal: it switches on
                // `node.operand.kind` in `checkPrefixUnaryExpression`. Minting
                // from the operand's inferred type instead would make `- -1`,
                // `-(-1)` and `-a` (`const a = 1`) type `1`/`-1` where the
                // reference types them `number`, hiding the reference's 2322
                // on `const n: 1 = - -1;`.
                let literal_operand = matches!(
                    body.exprs.get(operand.index()),
                    Some(Expr::Lit(Lit::Number(_) | Lit::BigInt(_)))
                );
                self.unary_ty(op, operand_ty, literal_operand)
            }
            Expr::Binary { op, lhs, rhs } => {
                if matches!(
                    op,
                    BinOp::Assign
                        | BinOp::AssignCompound
                        | BinOp::AssignNullish
                        | BinOp::AssignOr
                        | BinOp::AssignAnd
                ) {
                    // An assignment target is related to its **declared** type,
                    // not the flow-refined one (verified against the reference:
                    // `flow-narrow-lost-assign` reports at the *return*, never at
                    // a legal `v = 'x'` inside a `number` branch). Reading the
                    // target after dropping the refinement is therefore both the
                    // correct relation and what keeps this from fabricating a
                    // report at the assignment.
                    //
                    // The flow type a later read observes *is* the reference's
                    // `getTypeAtFlowAssignment` answer, and the HIR's assignment
                    // spelling is what tells the branches apart. The
                    // antecedent flow and the declaration are captured before
                    // the invalidation below removes the refinement; the write's
                    // own result is recorded after the value is inferred.
                    // `obj.x = …` writes no binding at all, so the collector
                    // below cannot see it either; a member/element target names
                    // only its own root binding, so an unrelated receiver keeps
                    // its judgement.
                    let assigned = simple_name(body, lhs).and_then(|name| {
                        let (owner, declared) = self.declared_binding(&name)?;
                        let antecedent = self.lookup_origin(&name).0;
                        let antecedent_exact = self.underlying_exactness(&name);
                        let is_auto = self.env[owner].auto_declarations.contains(&name);
                        Some((name, declared, is_auto, antecedent, antecedent_exact))
                    });
                    self.note_assignment_disturbance(body, lhs);
                    self.invalidate_assignment_targets(body, lhs, result);
                    let _ = self.infer_expr(body, lhs, None, result);
                    // The definite-assignment effect. The
                    // reference reads the target of a **definite** assignment
                    // without the uninitialized-variable report and marks the
                    // binding assigned; this stage keeps reading every
                    // assignment write as the definite one (the
                    // fail-closed direction: a compound write the reference
                    // leaves unassigned can only lose a later report, never
                    // invent one). `x++`/`--` is its own arm and stays the
                    // reference's `Compound` kind, which neither clears the
                    // target read nor assigns the binding.
                    for leaf in assignment_target_leaves(body, lhs) {
                        result.unassigned_reads[leaf.index()] = None;
                    }
                    let mut names = Vec::new();
                    assignment_targets(body, lhs, &mut names);
                    for name in names {
                        self.mark_assigned(&name);
                    }
                    let value_ty = self.infer_expr(body, rhs, None, result);
                    if let Some((name, declared, is_auto, antecedent, antecedent_exact)) = assigned
                    {
                        self.record_assignment_flow(
                            AssignmentWrite {
                                spelling: op,
                                name,
                                declared,
                                is_auto,
                                antecedent,
                                antecedent_exact,
                                value_ty,
                            },
                            rhs,
                            body,
                            result,
                        );
                    }
                    return value_ty;
                }
                let lhs_ty = self.infer_expr(body, lhs, None, result);
                // The right operand of `&&`/`||`/`??` runs only for one side of
                // the left operand: narrow it by that side before reading it.
                if matches!(op, BinOp::And | BinOp::Or | BinOp::Nullish) {
                    // The right operand runs only on one side of the left one,
                    // so the state after the operator is the meet of the path
                    // that skipped it with the path that ran it.
                    let entry = self.tracked_snapshot();
                    let entry_reachable = self.flow_reachable;
                    let facts = self.short_circuit_fact(body, op, lhs);
                    // An operand this reader derives no fact from is the same
                    // control-flow ambiguity an `if` condition is.
                    if facts.is_none() {
                        self.flow_gap = true;
                    }
                    let saved = self.begin_narrow();
                    if let Some(facts) = &facts {
                        self.apply_fact(facts, result);
                    }
                    let rhs_ty = self.infer_expr(body, rhs, None, result);
                    self.end_narrow(saved);
                    let right_arm = (self.tracked_snapshot(), self.flow_reachable);
                    self.join_arms(&[(entry, entry_reachable), right_arm], entry_reachable);
                    return self.binary_ty(op, lhs_ty, rhs_ty, result);
                }
                let rhs_ty = self.infer_expr(body, rhs, None, result);
                self.binary_ty(op, lhs_ty, rhs_ty, result)
            }
            Expr::Cond { cond, then, els } => {
                // The condition's own failure stays local: the branches still
                // infer (no error poisoning), each with the fact its side of
                // the condition proves.
                self.infer_expr(body, cond, None, result);
                self.engage_condition(body, cond);
                let truthy = self.condition_fact(body, cond, true);
                let falsy = self.condition_fact(body, cond, false);
                // Both arms of a conditional expression run on their own path,
                // so the state after it is their meet.
                let entry = self.tracked_snapshot();
                let entry_reachable = self.flow_reachable;
                // The ternary's two sides are conditions like an `if`'s: a
                // polarity with no fact is an ambiguity for every read from
                // here on.
                if truthy.is_none() || falsy.is_none() {
                    self.flow_gap = true;
                }
                let saved = self.begin_narrow();
                self.begin_arm(&entry, entry_reachable);
                if let Some(truthy) = &truthy {
                    self.apply_fact(truthy, result);
                }
                let then_ty = self.infer_expr(body, then, None, result);
                self.end_narrow(saved);
                let then_arm = (self.tracked_snapshot(), self.flow_reachable);
                let saved = self.begin_narrow();
                self.begin_arm(&entry, entry_reachable);
                if let Some(falsy) = &falsy {
                    self.apply_fact(falsy, result);
                }
                let else_ty = self.infer_expr(body, els, None, result);
                self.end_narrow(saved);
                let else_arm = (self.tracked_snapshot(), self.flow_reachable);
                self.join_arms(&[then_arm, else_arm], entry_reachable);
                self.types.union(vec![then_ty, else_ty])
            }
            Expr::Seq(items) => {
                let mut last = None;
                for item in items {
                    last = Some(self.infer_expr(body, item, None, result));
                }
                last.unwrap_or_else(|| self.types.undefined())
            }
            Expr::Template(interpolations) => {
                for interpolation in interpolations {
                    self.infer_expr(body, interpolation, None, result);
                }
                self.types.string()
            }
            Expr::TaggedTemplate(tag) => {
                self.infer_expr_opt(body, tag, result);
                self.types.unknown()
            }
            Expr::Spread(operand) => {
                self.infer_expr_opt(body, operand, result);
                self.types.unknown()
            }
            Expr::Assert { inner, ty } => {
                let asserted = ty.map(|tr| self.type_ref_ty(body, tr));
                let inner_ty = self.infer_expr(body, inner, asserted, result);
                asserted.unwrap_or(inner_ty)
            }
            Expr::Arrow(callable) => {
                let immediate = self.immediate_callee == Some(id);
                self.infer_callable(
                    body,
                    id,
                    &callable,
                    ThisBinding::Captured,
                    result,
                    immediate,
                )
            }
            Expr::Function(callable) => {
                let immediate = self.immediate_callee == Some(id);
                self.infer_callable(
                    body,
                    id,
                    &callable,
                    ThisBinding::Shadowed,
                    result,
                    immediate,
                )
            }
            Expr::Paren(inner) => self.infer_expr(body, inner, expected, result),
            Expr::Yield(operand) => {
                self.infer_expr_opt(body, operand, result);
                self.types.unknown()
            }
            // Statement shapes reached in value position carry no value.
            _ => self.types.undefined(),
        }
    }

    // ------------------------------------------- callee type parameters

    /// Record the call's type-argument bookkeeping at `id`.
    ///
    /// [`CallTypeArgs`] is the only input the checker reads for its 2558
    /// (`check_type_argument_count`) and 2344
    /// (`check_type_argument_constraints`) reports, and for the
    /// type-argument inlay decision, and the call's own argument relations
    /// are instantiated from the entry's `mapping` — so every call that wrote
    /// a type-argument list or named a callee with declared type parameters
    /// must carry one. That includes a call an overload group resolved first:
    /// selection answers the call's *type*, and skipping this would silently
    /// drop every type-argument report for an overloaded callee.
    ///
    /// Nothing is recorded for a call with neither an explicit list nor a
    /// reachable declaration: there is no list to relate, and the reference
    /// infers there.
    fn record_call_type_args(
        &self,
        id: ExprId,
        declared: Option<DeclaredTypeParams>,
        explicit: &[TyId],
        mapping: &[(Box<str>, TyId)],
        result: &mut InferenceResult,
    ) {
        if explicit.is_empty() && declared.is_none() {
            return;
        }
        let (declared, min_args) =
            declared.map_or((None, 0), |(declared, minimum)| (Some(declared), minimum));
        result.call_type_args[id.index()] = Some(CallTypeArgs {
            declared,
            min_args,
            args: explicit.to_vec(),
            mapping: mapping.to_vec(),
        });
    }

    /// The callee declaration's type parameters in source order, each with
    /// its interned `extends` constraint (P4.5a), plus the smallest number of
    /// type arguments a call may write ([`Self::minimum_type_arguments`]).
    ///
    /// `None` means the declaration could not be reached — an imported
    /// callee, a class member, a value whose type came from a function-type
    /// annotation, an object-literal method lowered through the token path.
    /// It is never "zero parameters": the checker may only report a
    /// type-argument count or constraint from `Some`, so an unreachable
    /// declaration stays silent instead of inventing a mismatch.
    fn callee_type_params(
        &mut self,
        body: &Body,
        result: &InferenceResult,
        callee: ExprId,
    ) -> Option<DeclaredTypeParams> {
        let (owner, decls) = self.type_param_decls(body, self.current_def, result, callee)?;
        self.note_def_read(owner);
        let map = self.map;
        let target = map.def_at(owner)?;
        let constraints = decls
            .iter()
            .map(|decl| {
                decl.constraint
                    .map(|type_ref| self.type_ref_ty(&target.body, type_ref))
            })
            .collect::<Vec<_>>();
        let minimum = minimum_type_arguments(&decls);
        Some((
            decls
                .into_iter()
                .zip(constraints)
                .map(|(decl, constraint)| (decl.name, constraint))
                .collect(),
            minimum,
        ))
    }

    // ------------------------------------------------------ overload groups

    /// The def indices of the module-level overload group `name` names: its
    /// **bodyless** `function` signatures, in source order.
    ///
    /// `None` when the name is not a same-scope function overload group. That
    /// is the common case and keeps every non-overloaded call on its historical
    /// path:
    ///
    /// * a name the DefMap does not carry, or whose group holds a non-function
    ///   declaration (a `const` beside a `function`), is not a function group;
    /// * a group whose members all have bodies is JavaScript's duplicate
    ///   `function` pair, where the later declaration wins at run time and
    ///   there is no signature set to select from;
    /// * a group with no bodyless signature at all has nothing callable to
    ///   choose (the implementation signature is deliberately **not** a
    ///   candidate: the reference never considers it for an external call).
    ///
    /// The group itself is the ItemTree's
    /// [`function_overload_group`](crate::analysis::item_tree::ItemTree::function_overload_group):
    /// its bodyless `LocalId`s, in source order, read once during lowering from
    /// the typed `FunctionDecl`/`OverloadGroup` views. The
    /// implementation is excluded because a bodyless declaration is exactly a
    /// signature; a recovered declaration with no brace body stays conservative
    /// and counts as one, reading the same typed `has_body` fact.
    fn module_overload_group(&self, name: &str) -> Option<Vec<usize>> {
        let ids = self.map.tree().function_overload_group(name)?;
        let mut indices = Vec::new();
        for id in ids {
            let index = self.map.def_index_of(*id)?;
            self.note_def_read(index);
            let def = self.map.defs().get(index)?;
            if def.body.declarator.is_some() {
                continue;
            }
            indices.push(index);
        }
        if indices.is_empty() {
            None
        } else {
            Some(indices)
        }
    }

    /// The same-scope `function` overload group a callee expression names,
    /// when it names one.
    ///
    /// Only a bare name that resolves to the module value space forms a group:
    /// a local declarator, a nested function, a parameter and an imported or
    /// ambient value are single declarations here (their own overload sets, if
    /// any, are the nominal environment's — see
    /// [`Self::nominal_member_overloads`]). A parenthesized name is followed.
    fn function_overload_group(
        &self,
        body: &Body,
        result: &InferenceResult,
        callee: ExprId,
    ) -> Option<Vec<usize>> {
        match body.exprs.get(callee.index())? {
            Expr::Paren(inner) => self.function_overload_group(body, result, *inner),
            Expr::Name(name) => {
                if result.origins.contains_key(&callee) || self.local_binding(name) {
                    return None;
                }
                self.module_overload_group(name)
            }
            _ => None,
        }
    }

    // ------------------------------------------------- receiver overloads

    /// The overload group a call's callee names, when it names one, from
    /// either source the one selection serves: this file's same-scope
    /// `function` group or a class method the receiver's
    /// declaration answers through the nominal environment.
    ///
    /// The member half is reached through [`callee_target`], so the four
    /// receiver shapes names — `c.m`, `c?.m`, `c['m']` and a `this`
    /// receiver inside a class member body — all arrive here as one
    /// *`(receiver expression, member name)`* pair and are decided by the same
    /// [`Self::nominal_member_overloads`] question and the same
    /// [`overload::select`] ordering. Nothing downstream can tell which
    /// spelling the call was written with, which is exactly the property the
    /// issue asks for.
    ///
    /// `result` already holds the callee's receiver type, so the member half
    /// reads it from the shared result ([`InferenceResult::expr_tys`]) rather
    /// than walking the receiver expression a second time — one inference of
    /// the receiver, one group, one selection.
    fn callee_overload_group(
        &mut self,
        body: &Body,
        result: &InferenceResult,
        callee: ExprId,
        explicit: &[TyId],
        args: &[ExprId],
    ) -> Option<OverloadGroup> {
        if let Some(indices) = self.function_overload_group(body, result, callee) {
            let (candidates, signatures) =
                self.overload_candidates(body, result, &indices, explicit, args);
            let declarations = indices
                .iter()
                .zip(signatures)
                .map(|(index, signature)| {
                    // The declaration's own parameter names, for a consumer that
                    // must spell the signature (TS 2769's candidate line). A
                    // destructuring binding has no name, and then no spelling is
                    // fabricated.
                    let param_names =
                        self.map
                            .def_at(*index)
                            .and_then(params_of)
                            .and_then(|params| {
                                params
                                    .into_iter()
                                    .map(|param| param.name.map(Into::into))
                                    .collect::<Option<Vec<Box<str>>>>()
                            });
                    CallOverloadCandidate {
                        def: Some(*index),
                        declared: None,
                        signature,
                        param_names,
                    }
                })
                .collect();
            return Some(OverloadGroup {
                candidates,
                declarations,
                // A same-scope `function` group is lowered from this project
                // document's own body.
                origin: DeclOrigin::Project,
            });
        }
        let target = callee_target(body, callee)?;
        let receiver = result.expr_tys.get(target.receiver.index()).copied()?;
        if let Some((origin, overloads)) = self.nominal_member_overloads(receiver, &target.name) {
            return Some(
                self.instantiate_nominal_group(body, result, origin, &overloads, explicit, args),
            );
        }
        // No nominal environment (the checker's inference entry): a project
        // class's bodyless method signatures are the only other source of the
        // same group.
        self.file_local_method_group(receiver, &target.name)
    }

    /// The method overload group of a **class this file declares**, gathered
    /// from the lowered bodyless method signatures.
    ///
    /// The checker's inference entry has no nominal environment, so a project
    /// class's method group is only reachable through
    /// [`BodyMap::class_methods`] — the same reason
    /// [`Self::file_local_constructor_group`] exists for `new`. Only a
    /// **bodyless** signature forms a group: a method that writes only its
    /// implementation has no entry, which keeps this stage's pre-existing
    /// silence for implementation-only methods.
    ///
    /// Fail closed: a receiver reference that carries type arguments (a
    /// generic instantiation), a generic class (its methods' annotations would
    /// need a class substitution this route does not carry), and a group whose
    /// signatures are not all lowered [`TypeRef::Function`]s return `None`, so
    /// the pre-existing answer stands rather than being replaced by a guess.
    fn file_local_method_group(&self, receiver: TyId, method: &str) -> Option<OverloadGroup> {
        if !self.seam.file_local_facts {
            return None;
        }
        let reference = self.types.with_data(receiver, |data| match data {
            TyData::Reference(reference) => Some(reference.clone()),
            _ => None,
        })?;
        if !reference.args.is_empty() {
            return None;
        }
        if self
            .map
            .class_type_params(&reference.path)
            .is_some_and(|params| !params.is_empty())
        {
            return None;
        }
        let signatures = self
            .map
            .class_methods(&reference.path)?
            .signatures
            .get(method)?;
        if signatures.is_empty() {
            return None;
        }
        let module_index = self.map.def_count().checked_sub(1)?;
        let module = self.map.def_at(module_index)?;
        let mut candidates = Vec::with_capacity(signatures.len());
        let mut declarations = Vec::with_capacity(signatures.len());
        for declared in signatures {
            let TypeRef::Function { params, ret, .. } =
                module.body.type_refs.get(declared.signature.index())?
            else {
                return None;
            };
            let params: Vec<FnParam> = params
                .iter()
                .map(|param| FnParam {
                    ty: type_ref_ty(self.map, module_index, param.ty, self.types),
                    optional: param.optional,
                    rest: param.rest,
                })
                .collect();
            let ret = type_ref_ty(self.map, module_index, *ret, self.types);
            let param_names = declared
                .parameters
                .iter()
                .all(|name| !name.is_empty())
                .then(|| declared.parameters.clone());
            candidates.push(Candidate::new(&params, ret));
            declarations.push(CallOverloadCandidate {
                // The candidates come from the module arena, not from a lowered
                // body of their own; the signature is the whole answer.
                def: None,
                declared: None,
                signature: FunctionSig { params, ret },
                param_names,
            });
        }
        Some(OverloadGroup {
            candidates,
            declarations,
            // The class is a declaration of this project document.
            origin: DeclOrigin::Project,
        })
    }

    /// The class/struct declaration a call or `new` callee names in **this
    /// file**, when it names one.
    ///
    /// The question is the binder's, not a text guess: a bare name that is not
    /// a local binding and whose module value declaration is a `class`/`struct`
    /// item is that declaration's value. A parenthesized name is followed. A
    /// name bound by a declarator (`const b = A; new b()`), a parameter or a
    /// local is deliberately `None`: the value it holds is not decidable from
    /// its name, and a class *instance* shares the same interned reference as
    /// the class value this function would need to tell apart.
    fn value_item_of(&self, body: &Body, callee: ExprId) -> Option<LocalId> {
        let mut current = callee;
        loop {
            match body.exprs.get(current.index())? {
                Expr::Paren(inner) => current = *inner,
                Expr::Name(name) => {
                    if self.local_binding(name) {
                        return None;
                    }
                    return self
                        .map
                        .def_map()
                        .lookup(Space::Value, name)?
                        .iter()
                        .copied()
                        .find(|id| {
                            self.map.tree().get(*id).is_some_and(|item| {
                                matches!(item.kind, ItemKind::Class | ItemKind::Struct)
                            })
                        });
                }
                _ => return None,
            }
        }
    }

    /// The value a directly named class/struct declaration denotes: a class
    /// value keeps the reference's 2348 family, while a `struct` value is the
    /// ArkUI component constructor and a call through it constructs the
    /// component.
    fn value_nominal(&self, item: LocalId) -> CalleeNominal {
        match self.map.tree().get(item).map(|item| item.kind) {
            Some(ItemKind::Struct) => CalleeNominal::StructValue,
            _ => CalleeNominal::ClassValue,
        }
    }

    /// The nominal fact about a call or `new` site's callee, when this file
    /// declares the value it denotes.
    ///
    /// The interned type cannot answer this — a class value, a class instance
    /// and a class-annotated binding are one [`TyData::Reference`] — so the
    /// answer comes from the declaration the callee names, which is the fact the
    /// reference itself reads:
    ///
    /// * a bare class name is the class **value**; a bare `struct` name is the
    ///   ArkUI **component value** (: calling it is component
    ///   construction, not a class-value call);
    /// * a binding whose **annotation** names a class is an **instance** (a type
    ///   annotation denotes the instance side) and one whose annotation names an
    ///   interface is that interface, with the signature members it declares;
    /// * a binding whose **initializer** is `new …` is an instance, and one that
    ///   merely names a class is that class's **value**;
    /// * anything else — a parameter, a local, an import, a chained alias, an
    ///   unreadable declaration — is `None`, which keeps the caller on the
    ///   type-derived verdict.
    fn callee_nominal(&self, body: &Body, callee: ExprId) -> Option<CalleeNominal> {
        match body.exprs.get(callee.index())? {
            // A parenthesised component name is not the ArkUI component form:
            // keep the class-value spelling for a struct behind parentheses,
            // exactly as a class value keeps its 2348.
            Expr::Paren(inner) => match self.callee_nominal(body, *inner) {
                Some(CalleeNominal::StructValue) => Some(CalleeNominal::ClassValue),
                verdict => verdict,
            },
            // A call over a `new` expression (`new (new A())()`) is a call over
            // an instance.
            Expr::New { .. } => Some(CalleeNominal::Instance),
            Expr::Name(name) => {
                if let Some(item) = self.value_item_of(body, callee) {
                    return Some(self.value_nominal(item));
                }
                if self.local_binding(name) {
                    return None;
                }
                let owner = binding_owner(self.map, name)?;
                let index = self.map.def_index_of(owner)?;
                self.note_def_read(index);
                let def = self.map.defs().get(index)?;
                let declarator = def.body.declarator.as_ref()?;
                if let Some(type_ref) = declarator.type_ref {
                    // A **generic** annotation (`A<number>`) denotes the same
                    // declaration as its base name, and its instantiation does
                    // not change which nominal fact answers the value.
                    return match def.body.type_refs.get(type_ref.index())? {
                        TypeRef::Name(named) => self.named_type_nominal(named),
                        TypeRef::Generic { base, .. } => self.named_type_nominal(base),
                        _ => None,
                    };
                }
                let initializer = declarator.initializer?;
                match def.body.exprs.get(initializer.index())? {
                    Expr::New { .. } => Some(CalleeNominal::Instance),
                    Expr::Name(inner) if self.module_names_a_class(inner) => {
                        Some(CalleeNominal::ClassValue)
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// What a **type name** denotes for a value annotated with it: the instance
    /// side of a class, or an interface with the signature members it declares.
    fn named_type_nominal(&self, name: &str) -> Option<CalleeNominal> {
        for id in self.map.def_map().lookup(Space::Type, name)? {
            let item = self.map.tree().get(*id)?;
            match item.kind {
                ItemKind::Class | ItemKind::Struct => return Some(CalleeNominal::Instance),
                ItemKind::Interface => {
                    let signatures = self.map.type_signatures(name)?;
                    return Some(CalleeNominal::Interface {
                        call: signatures.call,
                        construct: signatures.construct,
                    });
                }
                _ => {}
            }
        }
        None
    }

    /// Whether the module value space binds `name` to a class/struct item.
    fn module_names_a_class(&self, name: &str) -> bool {
        self.map
            .def_map()
            .lookup(Space::Value, name)
            .is_some_and(|items| {
                items.iter().any(|id| {
                    self.map
                        .tree()
                        .get(*id)
                        .is_some_and(|item| matches!(item.kind, ItemKind::Class | ItemKind::Struct))
                })
            })
    }

    /// The constructor group of a class **this file declares**, gathered from
    /// the lowered class members.
    ///
    /// The checker's inference entry has no nominal environment, so a project
    /// class's constructor is not reachable through
    /// [`Self::constructor_overload_group`]; the lowering records the
    /// constructor's member body ([`BodyMap::class_constructor`]) precisely so
    /// the `new` site's arguments can still be related to the declared
    /// parameters. Three shapes are decided:
    ///
    /// * **no constructor at all** — the language's implicit zero-argument
    ///   constructor is the one candidate, so `class A {} new A(1)` reports the
    ///   reference's 2554;
    /// * **one constructor body** — that declaration is the candidate, and its
    ///   instantiated signature is the site's selected one;
    /// * **a bodyless constructor group** — those declarations are the
    ///   candidates, in source order, exactly like the implementation.
    ///
    /// `declared_class` is the **class's** own declared type parameters
    /// ([`Self::class_type_parameters`]) and `explicit` the `new` site's type
    /// arguments. Every candidate's parameter list is instantiated under the
    /// substitution those two produce — the written list positionally, otherwise
    /// the types inferred from the arguments — so
    /// `new Box<number>('x')` relates `'x'` to `number` instead of to an unbound
    /// `T`. The substitution applied to the group's **one** candidate is
    /// returned beside it; a multi-candidate group returns an empty one, because
    /// no single substitution describes it.
    ///
    /// This function is the only place a construct site's parameters acquire a
    /// class-type-parameter substitution: the nominal route never sees the
    /// class's list (its reference carries the arguments a *type annotation*
    /// wrote, and a `new` site's are not those), which is why a class that
    /// writes a constructor body — the generic inference shape — always lands
    /// here.
    fn file_local_constructor_group(
        &mut self,
        body: &Body,
        result: &InferenceResult,
        callee: ExprId,
        declared_class: Option<&DeclaredTypeParams>,
        explicit: &[TyId],
        args: &[ExprId],
    ) -> Option<LocalConstructorGroup> {
        // The query entry's nominal environment already owns this fact,
        // including its "implementation-only constructor is not a group" rule.
        if !self.seam.file_local_facts {
            return None;
        }
        let class = self.value_item_of(body, callee)?;
        let mut name: Box<str> = self.map.tree().get(class)?.name.clone()?.into();
        // The **named** class's name is what the reference spells as a
        // constructor's return type (`new A(true)` → `(x: number): A`, even
        // when the constructor is inherited), so it is captured before the
        // heritage walk below renames `name` to an ancestor.
        let declared_name = name.clone();
        // The constructor surface of the class, or — when it writes none — the
        // one it inherits. A derived class with no constructor of its own gets
        // its base's constructor (the implicit `constructor(...args) { super(
        // ...args) }`), so the relation has to follow the `extends` edge
        // Three outcomes:
        //
        // * the class (or an ancestor) writes a constructor → its declarations
        //   are the group;
        // * the chain ends at a class with **no** `extends` → the language's
        //   implicit zero-argument constructor;
        // * the chain reaches an `extends` base this lowering did not read as a
        //   plain identifier, or a cycle/bound → `None`, so the relation fails
        //   closed instead of assuming zero arguments.
        //
        // The walk is bounded and revisits nothing: a heritage cycle is a syntax
        // error, and a bounded walk keeps this total regardless.
        const MAX_HERITAGE_DEPTH: usize = 8;
        // The **named** class's own type parameters scope its constructor's
        // annotations. The walk below may travel to a base, but a base's type
        // parameters are not this site's: `class D extends Base<number>` does
        // not instantiate the base's `T` here (the heritage arguments are not
        // lowered), so reading the base's list would bind a name the site's
        // substitution cannot justify. The derived class's list is the one that
        // is provably in scope.
        let class_params: Vec<TypeParamDecl> = self
            .map
            .class_type_params(&name)
            .map(<[_]>::to_vec)
            .unwrap_or_default();
        let mut chosen: Vec<crate::analysis::body::DeclaredSignatureRef> = Vec::new();
        let mut depth = 0usize;
        loop {
            // Visited by the type-body lowering, so the constructor surface is
            // known; `None` (a nested class no pass reached) is not this
            // route's business.
            let facts = self.map.class_constructors(&name)?;
            // The reference's overload set: bodyless declarations when the
            // class writes any, the implementation otherwise. An implementation
            // is never a candidate beside a signature.
            let own = if facts.signatures.is_empty() {
                &facts.implementations
            } else {
                &facts.signatures
            };
            if !own.is_empty() {
                chosen = own.clone();
                break;
            }
            match self.map.class_heritage(&name)? {
                crate::analysis::body::Heritage::None => break,
                crate::analysis::body::Heritage::Named(base) if depth < MAX_HERITAGE_DEPTH => {
                    name = base.clone();
                    depth += 1;
                }
                _ => return None,
            }
        }
        let module_index = self.map.def_count().checked_sub(1)?;
        // A construct signature's return type is the **instance** of the named
        // class, which is what the reference's TS 2769 candidate line prints
        // (`(x: number): A`). A generic class's instance type carries its type
        // arguments, which this route does not produce, so it keeps the
        // recovery sentinel and a consumer that must spell the signature fails
        // closed there.
        let ret = if class_params.is_empty() {
            self.types.reference(&declared_name, Vec::new())
        } else {
            self.types.unknown()
        };
        let params_of = |type_ref: TypeRefId| -> Vec<FnParam> {
            let Some(def) = self.map.def_at(module_index) else {
                return Vec::new();
            };
            let Some(TypeRef::Function { params, .. }) = def.body.type_refs.get(type_ref.index())
            else {
                return Vec::new();
            };
            params
                .iter()
                .map(|param| FnParam {
                    ty: type_ref_ty_with_class_scope(
                        self.map,
                        module_index,
                        param.ty,
                        self.types,
                        self.seam.nominal,
                        self.seam.values,
                        &class_params,
                    ),
                    optional: param.optional,
                    rest: param.rest,
                })
                .collect()
        };
        // The declared name list is presentation data (TS 2769's candidate
        // line); a declaration this reader could not name every parameter of
        // carries `None` and the message is suppressed rather than guessed.
        let named = |parameters: &[Box<str>]| -> Option<Vec<Box<str>>> {
            parameters
                .iter()
                .all(|name| !name.is_empty())
                .then(|| parameters.to_vec())
        };
        let declared: Vec<(FunctionSig, Option<Vec<Box<str>>>)> = if chosen.is_empty() {
            vec![(
                FunctionSig {
                    params: Vec::new(),
                    ret,
                },
                Some(Vec::new()),
            )]
        } else {
            chosen
                .iter()
                .map(|declared| {
                    (
                        FunctionSig {
                            params: params_of(declared.signature),
                            ret,
                        },
                        named(&declared.parameters),
                    )
                })
                .collect()
        };
        // Bind the class's declared type parameters once per candidate: the
        // written list positionally, otherwise from the argument types this
        // candidate's own parameter positions name. A candidate whose
        // substitution is not provable keeps its unbound parameters, which the
        // shared selection then refuses instead of guessing.
        let mut applied: TypeSubstitution = Vec::new();
        let mut instantiated: Vec<(FunctionSig, Option<Vec<Box<str>>>)> =
            Vec::with_capacity(declared.len());
        for (signature, names) in &declared {
            let mapping = match declared_class {
                Some((params, _)) if !params.is_empty() => self.call_mapping(
                    Some(params.as_slice()),
                    signature,
                    explicit,
                    args,
                    body,
                    result,
                ),
                _ => Vec::new(),
            };
            let params = signature
                .params
                .iter()
                .map(|param| FnParam {
                    ty: instantiate(self.types, param.ty, &mapping),
                    optional: param.optional,
                    rest: param.rest,
                })
                .collect();
            let ret = instantiate(self.types, signature.ret, &mapping);
            if declared.len() == 1 {
                applied = mapping;
            }
            instantiated.push((FunctionSig { params, ret }, names.clone()));
        }
        let candidates = instantiated
            .iter()
            .map(|(signature, _)| Candidate::new(&signature.params, signature.ret))
            .collect();
        let declarations = instantiated
            .into_iter()
            .map(|(signature, param_names)| CallOverloadCandidate {
                // The candidates come from the module arena, not from a lowered
                // body of their own; the signature is the whole answer.
                def: None,
                declared: None,
                signature,
                param_names,
            })
            .collect();
        Some((
            OverloadGroup {
                candidates,
                declarations,
                // The class is a declaration of this project document.
                origin: DeclOrigin::Project,
            },
            applied,
        ))
    }

    /// The declared type parameters of the class a `new` expression's callee
    /// names **in this file**, in source order, with each `extends` constraint
    /// interned.
    ///
    /// `None` when the callee does not name a class this file declares: the
    /// shared [`BodyMap::class_type_params`] record only carries declarations a
    /// lowering visit reached, and a count or constraint report may only come
    /// from a declaration that was read. An **empty** list is the different,
    /// reportable statement "this class is not generic" — it is what makes
    /// `new A<number>(…)` over `class A {}` the reference's
    /// `Expected 0 type arguments, but got 1.`
    fn class_type_parameters(&mut self, body: &Body, callee: ExprId) -> Option<DeclaredTypeParams> {
        let class = self.value_item_of(body, callee)?;
        let name = self.map.tree().get(class)?.name.clone()?;
        let decls = self.map.class_type_params(&name)?.to_vec();
        let map = self.map;
        let module_index = map.def_count().checked_sub(1)?;
        let module = map.def_at(module_index)?;
        let constraints = decls
            .iter()
            .map(|decl| {
                decl.constraint
                    .map(|type_ref| self.type_ref_ty(&module.body, type_ref))
            })
            .collect::<Vec<_>>();
        let minimum = minimum_type_arguments(&decls);
        Some((
            decls
                .into_iter()
                .zip(constraints)
                .map(|(decl, constraint)| (decl.name, constraint))
                .collect(),
            minimum,
        ))
    }

    /// The declared overload group of the member `name` on a receiver whose
    /// type is the named reference `receiver`, when the member has **any**
    /// bodyless declaration.
    ///
    /// Non-empty, not "more than one": a member with a single
    /// bodyless declaration still leaves the historical single-signature path
    /// with an `Intersection` callee type when its implementation's shape
    /// differs, which that path cannot turn into a signature and reports as
    /// `error`. Routing it through the same selection the same-named `function`
    /// group and the SDK surface use gives it the declaration's type instead.
    ///
    /// A member with **no** bodyless declaration is a different case and keeps
    /// the historical path: its `overloads` is empty by construction (the
    /// surface filters implementations out), so an `implementation-only` member
    /// never reroutes and no non-overloaded member changes behavior. `None` also
    /// covers a receiver the nominal environment does not know (an SDK type with
    /// no overloads, an unmodelled receiver) and a member that is not callable.
    ///
    /// The member's own [`DeclOrigin`] travels beside its signatures (issue
    /// so the group's consumer can tell a project declaration from an
    /// SDK one without asking whether the querying document declares the name.
    fn nominal_member_overloads(
        &mut self,
        receiver: TyId,
        name: &str,
    ) -> Option<(DeclOrigin, Vec<NominalSignature>)> {
        let reference = self.types.with_data(receiver, |data| match data {
            TyData::Reference(reference) => Some(reference.clone()),
            _ => None,
        })?;
        let nominal = self.seam.nominal.nominal(self.types, &reference)?;
        let member = nominal.member(name)?;
        (!member.overloads.is_empty()).then(|| (member.origin, member.overloads.clone()))
    }

    /// The declared constructor overload group of the class a `new` callee
    /// resolves to, when it declares any bodyless constructor.
    ///
    /// The same boundary draws for a method: one bodyless
    /// constructor declaration is already a group, and a class whose only
    /// constructor has a body has an empty `overloads` and keeps the historical
    /// path. Selection never changes the instance type a `new` produces (see
    /// the `Expr::New` arm); it decides and records the constructor.
    ///
    /// `explicit` is the `new` site's own type-argument list. It binds the
    /// **constructor's** declared type parameters positionally, exactly as a
    /// call's list does; a class type parameter is bound on the nominal route
    /// only through the reference's arguments, so a `new Box<number>(…)` over a
    /// nominal project class stays with the *count* report (2558) and leaves the
    /// parameter substitution unproven — the file-local route, which does carry
    /// the class's own list, answers the class this file declares.
    fn constructor_overload_group(
        &mut self,
        callee_ty: TyId,
        body: &Body,
        result: &InferenceResult,
        explicit: &[TyId],
        args: &[ExprId],
    ) -> Option<OverloadGroup> {
        let reference = self.types.with_data(callee_ty, |data| match data {
            TyData::Reference(reference) => Some(reference.clone()),
            _ => None,
        })?;
        let nominal = self.seam.nominal.nominal(self.types, &reference)?;
        let member = nominal.member("constructor")?;
        if member.overloads.is_empty() {
            return None;
        }
        Some(self.instantiate_nominal_group(
            body,
            result,
            member.origin,
            &member.overloads,
            explicit,
            args,
        ))
    }

    /// Instantiate a nominal overload group per candidate, in source order,
    /// with the call site's explicit type arguments or the types inferred from
    /// the arguments at each candidate's own parameter positions.
    ///
    /// `origin` is the declaring member's [`DeclOrigin`]; it is copied into the
    /// group so the answer carries where its declaration lives.
    ///
    /// Selection is the same rule the same-scope `function` path applies
    /// ([`Self::overload_candidates`]): each candidate is instantiated on its
    /// own, in source order, and the selection decides between the
    /// instantiations. The `extends` clause travels with each candidate
    /// ([`NominalSignature::type_params`] carries the interned constraint),
    /// so a constrained generic *method* binds `T` by the same rule the
    /// same-shape generic *function* does — falling back to the constraint
    /// when the inferred type violates it. A candidate whose
    /// instantiation is not provable keeps its unbound type parameters, which
    /// the selection then refuses as an undecidable relation rather than
    /// guessing.
    fn instantiate_nominal_group(
        &mut self,
        body: &Body,
        result: &InferenceResult,
        origin: DeclOrigin,
        overloads: &[NominalSignature],
        explicit: &[TyId],
        args: &[ExprId],
    ) -> OverloadGroup {
        let mut candidates = Vec::with_capacity(overloads.len());
        let mut declarations = Vec::with_capacity(overloads.len());
        for overload in overloads {
            let signature = overload.function_sig();
            let declared: Vec<(Box<str>, Option<TyId>)> = overload.type_params.clone();
            let mapping = if declared.is_empty() {
                Vec::new()
            } else {
                self.call_mapping(
                    Some(declared.as_slice()),
                    &signature,
                    explicit,
                    args,
                    body,
                    result,
                )
            };
            let params: Vec<FnParam> = overload
                .params
                .iter()
                .map(|param| FnParam {
                    ty: instantiate(self.types, param.ty, &mapping),
                    optional: param.optional,
                    rest: param.rest,
                })
                .collect();
            let ret = instantiate(self.types, overload.ret, &mapping);
            candidates.push(Candidate::new(&params, ret));
            declarations.push(CallOverloadCandidate {
                def: None,
                declared: overload.declared.clone(),
                signature: FunctionSig { params, ret },
                // The nominal route's declaration text is the rendered surface
                // the POD presents, not a name list this query read; a
                // consumer that must spell the signature fails closed on it.
                param_names: None,
            });
        }
        OverloadGroup {
            candidates,
            declarations,
            origin,
        }
    }

    /// Run the one shared selection for a gathered group, record it in the
    /// def's ledger and the site's POD entries, and answer the call's type.
    ///
    /// A refusal (`ambiguous`, `no-match`, `unsupported-shape`, `unknown`,
    /// `budget-exhausted`) answers `unknown`: the model does not fabricate a
    /// candidate it could not prove.
    ///
    /// The recorded call-target verdict follows the refusal's *direction*
    /// a **multi-candidate** group that selected
    /// nothing is [`Indeterminate::Overload`], so no signature is related to the
    /// group's first declaration — the reference answers that shape with its
    /// TS 2769 family, which the diagnostic stage renders from this record
    /// A group of **one** candidate keeps the
    /// historical single-signature relation (the group *is* that declaration),
    /// exactly like a non-overloaded function.
    fn resolve_overload_call(
        &mut self,
        id: ExprId,
        callee: ExprId,
        group: OverloadGroup,
        args: &[ExprId],
        result: &mut InferenceResult,
        side: SiteSide,
    ) -> TyId {
        let arg_tys: Vec<TyId> = args
            .iter()
            .map(|arg| {
                result
                    .expr_tys
                    .get(arg.index())
                    .copied()
                    .unwrap_or_else(|| self.types.unknown())
            })
            .collect();
        let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
        let selected = overload::select(self.types, &group.candidates, &arg_tys, &mut budget);
        let outcome = match &selected {
            Ok(_) => "selected",
            Err(reason) => reason.reason(),
        };
        if selected.is_ok() {
            result.overloads.selected += 1;
        } else {
            result.overloads.record(outcome);
        }
        // The call-target record: a group is a set of function
        // signatures, so a *selected* (or single-candidate) group answers the
        // positive verdict. The signature the site relates its arguments to is
        // this record's selected candidate; a multi-candidate refusal leaves
        // `selected: None` and the site's verdict indeterminate, because the
        // reference's answer there is its TS 2769 family ( review
        // 1209 §3). `declarations` is the candidate list; a group of one is the
        // declaration itself.
        let decided = selected.is_ok() || group.declarations.len() == 1;
        let verdict = match (side, decided) {
            (SiteSide::Call, true) => CallTargetVerdict::Callable,
            (SiteSide::Call, false) => CallTargetVerdict::Indeterminate(Indeterminate::Overload),
            (SiteSide::Construct, true) => CallTargetVerdict::Constructable,
            (SiteSide::Construct, false) => {
                CallTargetVerdict::Indeterminate(Indeterminate::Overload)
            }
        };
        result.call_targets[id.index()] = Some(CallTarget { verdict });
        result.call_overloads[id.index()] = Some(CallOverload {
            callee,
            candidates: group.declarations,
            selected: selected.ok(),
            outcome,
            origin: group.origin,
        });
        selected.map_or_else(
            |_| self.types.unknown(),
            |index| group.candidates[index].ret,
        )
    }

    /// Instantiate one candidate signature per def index, in source order,
    /// along with the instantiated signatures themselves (what the POD façade
    /// renders).
    ///
    /// Each candidate is read in its **own** declaration scope (`T` in its
    /// annotations is its own type parameter), instantiated with the call
    /// site's explicit type arguments or the types inferred from the arguments
    /// at that candidate's own parameter positions. A candidate whose
    /// instantiation is not provable keeps its unbound type parameters, which
    /// the selection then refuses as an undecidable relation rather than
    /// guessing.
    fn overload_candidates(
        &mut self,
        body: &Body,
        result: &InferenceResult,
        indices: &[usize],
        explicit: &[TyId],
        args: &[ExprId],
    ) -> (Vec<Candidate>, Vec<FunctionSig>) {
        let mut candidates = Vec::with_capacity(indices.len());
        let mut signatures = Vec::with_capacity(indices.len());
        for &index in indices {
            let Some(target) = self.map.def_at(index).map(|def| def.body.clone()) else {
                continue;
            };
            // Today every overload candidate is a declared signature (bodyless
            // or nominal, `def: None`), so this records nothing on the common
            // path; it stays because the loop is the one place a future
            // body-backed candidate would be read.
            self.note_def_read(index);
            self.enter_type_params(&target.type_params);
            let mut params = Vec::with_capacity(target.params.len());
            for param in &target.params {
                let ty = self
                    .pattern_annotation(&target, param.pat)
                    .unwrap_or_else(|| self.types.unknown());
                params.push(FnParam {
                    ty,
                    optional: param.is_optional(),
                    rest: param.rest,
                });
            }
            let ret = target
                .ret
                .map(|type_ref| self.type_ref_ty(&target, type_ref))
                .unwrap_or_else(|| self.types.void());
            let constraints = target
                .type_params
                .iter()
                .map(|decl| {
                    decl.constraint
                        .map(|type_ref| self.type_ref_ty(&target, type_ref))
                })
                .collect::<Vec<_>>();
            let declared = target
                .type_params
                .iter()
                .zip(constraints)
                .map(|(decl, constraint)| (decl.name.clone(), constraint))
                .collect::<Vec<_>>();
            self.leave_type_params();
            let signature = FunctionSig {
                params: params.clone(),
                ret,
            };
            let mapping = self.call_mapping(
                if target.type_params.is_empty() {
                    None
                } else {
                    Some(declared.as_slice())
                },
                &signature,
                explicit,
                args,
                body,
                result,
            );
            let instantiated = params
                .iter()
                .map(|param| FnParam {
                    ty: instantiate(self.types, param.ty, &mapping),
                    optional: param.optional,
                    rest: param.rest,
                })
                .collect::<Vec<_>>();
            let ret = instantiate(self.types, signature.ret, &mapping);
            candidates.push(Candidate::new(&instantiated, ret));
            signatures.push(FunctionSig {
                params: instantiated,
                ret,
            });
        }
        (candidates, signatures)
    }

    /// The substitution a call applies to its callee's signature: the
    /// explicit type arguments when the source wrote a list, and otherwise the
    /// types inferred from the argument types (P4.5a).
    ///
    /// The inferred path is deliberately narrow, because a wrong
    /// instantiation is a fabricated diagnostic while a missing one is only a
    /// loss:
    ///
    /// - a declared parameter is inferred only from a **direct** occurrence in
    ///   the parameter type at the argument's own position (`x: T`, `xs: T[]`,
    ///   `xs: Array<T>`), never from a nested position this stage would have to
    ///   guess at;
    /// - a declared parameter that occurs in *any* other shape as well
    ///   (`{ v: T }`, `[T]`, `T | null`, `(x: T) => void`) makes the whole
    ///   inference give up ([`Self::direct_parameter_positions`]): the
    ///   reference reads a candidate from those positions too, and binding
    ///   the direct one alone relates an argument the reference never related
    ///   (`f({ v: 1 }, 1)` against `f<T>(o: { v: T }, n: T)` would compare
    ///   the object literal's widened `number` property against the literal
    ///   `1` the argument bound);
    /// - *every* declared parameter must be inferred: a partial mapping would
    ///   leave a type parameter standing next to substituted ones;
    /// - two positions that disagree give up (no substitution at all) rather
    ///   than picking one, because the reference's own tie-break is not
    ///   something this stage can reproduce;
    /// - an argument whose type contains a recovery sentinel, a spread
    ///   argument, and a missing argument all give up;
    /// - an inferred type that violates the parameter's `extends` clause falls
    ///   back to that constraint, which is the reference's rule: with
    ///   `f<T extends string>(x: T)` the call `f(1)` reports its argument
    ///   against `string`, not against `1`.
    fn call_mapping(
        &mut self,
        declared: Option<&[(Box<str>, Option<TyId>)]>,
        signature: &FunctionSig,
        explicit: &[TyId],
        args: &[ExprId],
        body: &Body,
        result: &InferenceResult,
    ) -> Vec<(Box<str>, TyId)> {
        let Some(declared) = declared else {
            return Vec::new();
        };
        if !explicit.is_empty() {
            // Explicit type arguments bind positionally, as far as they go: a
            // wrong count is the checker's 2558 to report, and TypeScript
            // still instantiates with the arguments it was given.
            return declared
                .iter()
                .zip(explicit.iter().copied())
                .map(|((name, _constraint), argument)| (name.clone(), argument))
                .collect();
        }
        let inferred = self.infer_type_arguments(declared, signature, args, body, result);
        let Some(inferred) = inferred else {
            return Vec::new();
        };
        declared
            .iter()
            .zip(inferred)
            .map(|((name, constraint), candidate)| {
                let candidate = match constraint {
                    Some(constraint)
                        if is_assignable(self.types, candidate, *constraint)
                            == Verdict::NotAssignable =>
                    {
                        *constraint
                    }
                    _ => candidate,
                };
                (name.clone(), candidate)
            })
            .collect()
    }

    /// Infer one type per declared type parameter from the argument types, or
    /// `None` when any part of the inference is not directly provable
    /// ([`Self::call_mapping`] documents the rules).
    fn infer_type_arguments(
        &self,
        declared: &[(Box<str>, Option<TyId>)],
        signature: &FunctionSig,
        args: &[ExprId],
        body: &Body,
        result: &InferenceResult,
    ) -> Option<Vec<TyId>> {
        let params = &signature.params;
        let trailing_rest = params.last().is_some_and(|param| param.rest);
        // The direct shapes are the *only* sites this stage reads a candidate
        // from, so a declared parameter that also occurs somewhere else makes
        // the mapping unprovable: the reference infers from the nested site as
        // well and keeps the candidate literals there, while this stage would
        // bind the direct candidate alone.
        if !self.direct_parameter_positions(declared, params) {
            return None;
        }
        let mut candidates: Vec<Option<TyId>> = vec![None; declared.len()];
        for (position, argument) in args.iter().enumerate() {
            let parameter = if position < params.len() {
                position
            } else if trailing_rest {
                params.len().checked_sub(1)?
            } else {
                break;
            };
            if matches!(body.exprs.get(argument.index()), Some(Expr::Spread(_))) {
                return None;
            }
            let argument_ty = *result.expr_tys.get(argument.index())?;
            if contains_unresolved(self.types, argument_ty) {
                return None;
            }
            let param = params[parameter];
            let rest_element = param.rest && parameter + 1 == params.len();
            let param_ty = if rest_element {
                element_of(self.types, param.ty)?
            } else {
                param.ty
            };
            let Some((index, candidate)) =
                direct_inference(self.types, param_ty, argument_ty, declared)
            else {
                continue;
            };
            match candidates[index] {
                Some(previous) if previous != candidate => return None,
                _ => candidates[index] = Some(candidate),
            }
        }
        candidates.into_iter().collect()
    }

    /// Whether every occurrence of every declared type parameter in the
    /// parameter list is a shape [`direct_inference`] reads a candidate from.
    ///
    /// A parameter's own type at the argument's position is read as `x: T`;
    /// an array-shaped one (`T[]`, `Array<T>`, `ReadonlyArray<T>`, and a
    /// trailing rest parameter's element) is read through its element. Any
    /// *other* occurrence of the same name — an object literal's property, a
    /// tuple element, a union member, a callback's parameter — is a site the
    /// reference infers from and this stage does not, so a candidate from the
    /// direct sites alone is not the reference's instantiation. The check is
    /// deliberately conservative: giving up loses a diagnostic, while binding
    /// the wrong type invents one (`f<T>(o: { v: T }, n: T)` called
    /// `f({ v: 1 }, 1)` relates the object literal's widened `number` property
    /// to the literal `1`).
    fn direct_parameter_positions(
        &self,
        declared: &[(Box<str>, Option<TyId>)],
        params: &[FnParam],
    ) -> bool {
        let last = params.len().saturating_sub(1);
        for (position, param) in params.iter().enumerate() {
            // The trailing rest parameter is read through its element type,
            // exactly as [`Self::infer_type_arguments`] does; a rest parameter
            // whose declared type is not array-shaped already gives up there.
            let base = if param.rest && position == last {
                let Some(element) = element_of(self.types, param.ty) else {
                    return false;
                };
                element
            } else {
                param.ty
            };
            for (name, _) in declared {
                if !self.mentions_type_parameter(param.ty, name) {
                    continue;
                }
                let direct = is_type_parameter(self.types, base, name)
                    || element_of(self.types, base)
                        .is_some_and(|element| is_type_parameter(self.types, element, name));
                if !direct {
                    return false;
                }
            }
        }
        true
    }

    /// True when `ty` is, or structurally contains, the type parameter `name`.
    fn mentions_type_parameter(&self, ty: TyId, name: &str) -> bool {
        let mut visited: HashSet<TyId> = HashSet::new();
        let mut stack = vec![ty];
        while let Some(current) = stack.pop() {
            if !visited.insert(current) {
                continue;
            }
            let mentions = self.types.with_data(current, |data| match data {
                TyData::TypeParameter(parameter) => parameter.name.as_ref() == name,
                TyData::Union(members) | TyData::Intersection(members) => {
                    stack.extend(members.iter().copied());
                    false
                }
                TyData::Array(element) => {
                    stack.push(*element);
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
                TyData::Never
                | TyData::Error
                | TyData::Unknown
                | TyData::Void
                | TyData::Null
                | TyData::Undefined
                | TyData::Boolean
                | TyData::Number
                | TyData::String
                | TyData::BigInt
                | TyData::Symbol
                | TyData::Object
                | TyData::BoolLiteral(_)
                | TyData::NumberLiteral(_)
                | TyData::StringLiteral(_)
                | TyData::BigIntLiteral(_) => false,
            });
            if mentions {
                return true;
            }
        }
        false
    }

    /// Resolve the declaration that owns a callee expression's type
    /// parameters: the def whose arena holds them plus the declarations
    /// themselves.
    ///
    /// The lexical shape mirrors [`declared_params`]: a name follows the
    /// binding inference resolved (a local declarator, a nested function, or
    /// the module value space), a member access follows the receiver's object
    /// literal, and anything else has no reachable declaration.
    fn type_param_decls(
        &self,
        body: &Body,
        index: usize,
        result: &InferenceResult,
        callee: ExprId,
    ) -> Option<(usize, Vec<TypeParamDecl>)> {
        match body.exprs.get(callee.index())? {
            Expr::Paren(inner) => self.type_param_decls(body, index, result, *inner),
            Expr::Arrow(callable) | Expr::Function(callable) => {
                Some((index, callable.type_params.clone()?))
            }
            Expr::Name(name) => {
                if let Some(origin) = result.origins.get(&callee) {
                    return self.type_param_decls(body, index, result, *origin);
                }
                // A name this def's own frames bind, with no declaring
                // expression recorded, is a *local* declaration whose
                // type-parameter list this stage cannot read: a parameter
                // (bound without an origin) or an annotated declarator with
                // no initializer. Falling back to the module value space
                // would read a same-named declaration's list instead and
                // report *its* count (`let f: (x: number) => number;
                // f<number, string>(1);` reported `Expected 1 type
                // arguments` where the reference says `0`).
                if self.local_binding(name) {
                    return None;
                }
                self.module_type_param_decls(name)
            }
            Expr::Member { object, name, .. } => {
                let name = name.as_deref()?;
                let map = self.map;
                let current = map.def_at(index)?;
                let (target, value) = receiver_value(map, current, result, *object)?;
                let target_index = map.def_index_for(&target.owner)?;
                self.note_def_read(target_index);
                let Expr::Object(members) = target.body.exprs.get(value.index())? else {
                    return None;
                };
                let member = members
                    .iter()
                    .find(|member| member.name.as_deref() == Some(name))?;
                match target.body.exprs.get(member.value.index())? {
                    Expr::Arrow(callable) | Expr::Function(callable) => {
                        Some((target_index, callable.type_params.clone()?))
                    }
                    // A member that merely *names* another declaration
                    // (`{ m: id }`) is followed through the module space.
                    Expr::Name(inner) => self.module_type_param_decls(inner),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// True when the def being inferred binds `name` in one of its **own**
    /// lexical frames — a parameter, a local declarator, or a nested function
    /// declaration — rather than in the module frame every def starts with
    /// (`self.env[0]`, established by [`Self::infer_def_inner`]).
    fn local_binding(&self, name: &str) -> bool {
        self.env
            .iter()
            .skip(1)
            .any(|frame| frame.lookup(name).is_some())
    }

    /// The type parameters a module-level value declaration declares, when
    /// its shape is modelled: a function declaration (its own
    /// [`Body::type_params`]), or an *unannotated* declarator whose
    /// initializer is a callable.
    ///
    /// An annotated declarator (`const f: <T>(x: T) => T = …`) answers
    /// `None`: the annotation owns the type and this stage records no
    /// type-parameter list for a function type annotation, so reading the
    /// callable's empty list as "not generic" would invent a count mismatch.
    fn module_type_param_decls(&self, name: &str) -> Option<(usize, Vec<TypeParamDecl>)> {
        let map = self.map;
        let mut name = name.to_string();
        for _ in 0..MAX_VALUE_ALIAS_DEPTH {
            let owner = binding_owner(map, &name)?;
            let index = map.def_index_of(owner)?;
            self.note_def_read(index);
            let target = map.defs().get(index)?;
            match target.body.declarator.as_ref() {
                None => return Some((index, target.body.type_params.clone())),
                Some(declarator) => {
                    if declarator.type_ref.is_some() {
                        return None;
                    }
                    let initializer = declarator.initializer?;
                    if let Some(callable) = callable_of(&target.body, initializer) {
                        return Some((index, callable.type_params.clone()?));
                    }
                    // `const g = id;` — a binding that only *names* another
                    // value declares no type parameters of its own, so the
                    // search follows the name. The bound makes a cyclic alias
                    // chain answer `None` instead of spinning.
                    match target.body.exprs.get(initializer.index())? {
                        Expr::Name(next) => name = next.to_string(),
                        _ => return None,
                    }
                }
            }
        }
        None
    }

    // --------------------------------------------------- callable shapes

    /// An inline (or nested) callable: parameter types from annotations, the
    /// return type from the annotation or the body, with the callable's own
    /// returns collected separately from the enclosing body's summary.
    fn infer_callable(
        &mut self,
        body: &Body,
        id: ExprId,
        callable: &Callable,
        this: ThisBinding,
        result: &mut InferenceResult,
        immediate: bool,
    ) -> TyId {
        // A `function` expression declares its own dynamic `this`, which
        // shadows the enclosing one. Clear the class here
        // for exactly the body that follows, and put it back below, so a
        // `this` inside that body answers `unknown` and fails closed instead of
        // proving a dynamic receiver to be the enclosing class. An arrow
        // function captures the enclosing `this` and changes nothing.
        let shadowed = this == ThisBinding::Shadowed;
        let saved_class = shadowed.then(|| self.enclosing_class.take());
        // A generic arrow/function expression declares its own type
        // parameters (`<T>(x: T): T => x`), in scope for its own signature
        // and body only.
        if let Some(decls) = callable.type_params.as_deref() {
            self.enter_type_params(decls);
        }
        // A nested callable is a narrowing barrier: the reference does not let
        // an outer narrowing cross into a function body, and this model follows
        // that conservative rule for `let` and `const` alike. A callable the
        // source invokes immediately is the exception (`immediate`), where the
        // reference keeps the enclosing refinement.
        //
        // The definite-assignment rule reads the same boundary,
        // with the reference's one exception: an **immediately invoked**
        // callable is not a flow container (`getControlFlowContainer` skips
        // it), so its body shares the enclosing state — its writes reach the
        // enclosing flow and its reads are the enclosing container's reads.
        // `iife_callee` is set by the call that invokes this callable, and only
        // a synchronous one reaches here.
        let shares_flow = self.iife_callee == Some(id);
        let mut frame = Frame {
            barrier: !immediate,
            ..Frame::default()
        };
        let mut params = Vec::with_capacity(callable.params.len());
        for param in &callable.params {
            let pattern = param.pat;
            let annotation = self.pattern_annotation(body, pattern);
            let param_ty = annotation.unwrap_or_else(|| self.types.unknown());
            params.push(FnParam {
                ty: param_ty,
                optional: param.is_optional(),
                rest: param.rest,
            });
            // A default initializer is inferred here, with the parameters bound
            // so far in scope: `= <expr>` may name an earlier parameter. Its
            // type decides whether the binding can still hold `undefined`
            // ([`Context::param_leaf_ty`]).
            let initializer_ty = param.initializer.map(|initializer| {
                self.env.push(frame.clone());
                let ty = self.infer_expr(body, initializer, Some(param_ty), result);
                self.env.pop();
                ty
            });
            for (name, leaf) in pattern_leaves(body, pattern) {
                // Same two-sided reading as the function-declaration path
                // above: a written annotation, else the default value
                let annotated = self
                    .leaf_annotation(body, leaf)
                    .or_else(|| (leaf == pattern).then_some(annotation).flatten())
                    .or_else(|| {
                        annotation.is_none().then(|| {
                            self.default_initializer_leaf_ty(&name, leaf, pattern, initializer_ty)
                        })?
                    })
                    .unwrap_or_else(|| self.types.unknown());
                // Two facts, two homes: `pattern_tys` keeps the
                // **declared** type — the written annotation plus the `?`
                // marker's `undefined` — which the assignment relation reads,
                // while the frame binds the **flow** type a read observes (a
                // default initializer that cannot be `undefined` removes it).
                let declared_ty = self.declared_param_ty(param, annotated);
                let binding_ty = self.param_leaf_ty(param, annotated, initializer_ty);
                // Only an **unannotated** parameter with a default value
                // retypes the signature: an annotation stays the written
                // spelling the signature label prints (`b?: string`, not
                // `b?: undefined | string`).
                if annotation.is_none()
                    && leaf == pattern
                    && let Some(slot) = params.last_mut()
                {
                    slot.ty = declared_ty;
                }
                result.pattern_tys[leaf.index()] = declared_ty;
                frame.bind(&name, Binding::Ready(binding_ty, None));
                declare_leaf(&mut frame, body, &name, leaf);
            }
        }
        self.env.push(frame);
        // A callable body starts reachable whatever the enclosing statement
        // left behind: a `return` inside it is its own body's end, never the
        // enclosing statement's.
        let saved_reachable = std::mem::replace(&mut self.flow_reachable, true);
        let depth = self.flow_depth + usize::from(!shares_flow);
        let saved_depth = std::mem::replace(&mut self.flow_depth, depth);
        let annotated_ret = callable.ret.map(|tr| self.type_ref_ty(body, tr));
        self.ret_stack.push(annotated_ret);
        // Nested callables keep their returns out of the enclosing summary.
        let saved_returns = std::mem::take(&mut result.returns);
        let ret = match (callable.ret, callable.body) {
            // A written annotation fixes the signature's return type, but the
            // body is still inferred: its reads are the types the relation
            // rules observe, and a body this stage never inferred left every
            // annotated callable **expression** — an arrow, a `function`
            // expression, an object literal's method — with `unknown` reads,
            // so the possibly-undefined return never fired for
            // them while the same shape written as a function declaration
            // reported.
            (Some(tr), body_expr) => {
                if let Some(body_expr) = body_expr {
                    self.infer_callable_body(body, body_expr, annotated_ret, result);
                }
                self.type_ref_ty(body, tr)
            }
            (None, Some(body_expr)) => {
                self.infer_callable_body(body, body_expr, annotated_ret, result)
            }
            (None, None) => self.types.void(),
        };
        result.returns = saved_returns;
        self.flow_reachable = saved_reachable;
        self.flow_depth = saved_depth;
        self.ret_stack.pop();
        if callable.type_params.is_some() {
            self.leave_type_params();
        }
        if let Some(saved) = saved_class {
            self.enclosing_class = saved;
        }
        self.types.function(params, ret)
    }

    /// Infer one callable body for the reads the relation rules consume,
    /// answering the return summary a callable with **no** written annotation
    /// uses as its own return type.
    ///
    /// One body, one inference: an expression body is inferred as an
    /// expression (its type is the summary, widened like every value), a block
    /// body statement by statement (the summary is its collected returns).
    /// Both are reached whether or not the callable wrote an annotation, which
    /// is what keeps a callable expression's reads inferable at all
    fn infer_callable_body(
        &mut self,
        body: &Body,
        body_expr: ExprId,
        annotated_ret: Option<TyId>,
        result: &mut InferenceResult,
    ) -> TyId {
        if is_block(body, body_expr) {
            self.infer_statement(body, body_expr, result);
            self.return_summary_of(result)
                .unwrap_or_else(|| self.types.void())
        } else {
            let ty = self.infer_expr(body, body_expr, annotated_ret, result);
            self.widen(ty, true)
        }
    }

    // ----------------------------------------------------- type helpers

    /// A literal's type, widened towards the position's expected type.
    fn literal_ty(&self, lit: Lit, expected: Option<TyId>) -> TyId {
        let ty = match lit {
            Lit::Number(value) => self.types.number_literal(value),
            Lit::Str(text) => self.types.string_literal(&text),
            Lit::Bool(value) => self.types.bool_literal(value),
            Lit::BigInt(digits) => self.types.bigint_literal(&digits),
            Lit::Null => self.types.null(),
            Lit::Undefined => self.types.undefined(),
            Lit::Regex => self.types.unknown(),
        };
        self.widen_towards(ty, expected)
    }

    /// Member access on a known receiver: object-literal properties resolve
    /// by name (a missing property on a known object literal is an `error`),
    /// a module-level local `type` alias is read through its own shared
    /// lowering, a union distributes over its constituents, a
    /// named reference the local reading cannot expand resolves through the
    /// nominal environment, and every other unmodeled receiver stays `unknown`.
    ///
    /// The existence question is not decided here. It comes from
    /// [`crate::analysis::member_lookup::lookup`] — the crate's one answer — so
    /// this display half and the checker's TS 2339 rule cannot
    /// disagree about whether a member is present; this function owns only what
    /// to **do** with the verdict.
    ///
    /// A member the environment's answer does not carry is `unknown`, never an
    /// `error`: [`NominalType`](crate::analysis::ty::NominalType) says how much
    /// of the declaration it read, and an incomplete answer must not accuse the
    /// source of a missing property. Only an object literal is known in full.
    fn member_ty(&self, receiver: TyId, name: Option<&str>) -> TyId {
        self.member_projection(receiver, name).0
    }

    /// [`Context::member_ty`] together with the projection's **exactness**:
    /// whether *every* constituent of `receiver` answered a known member type.
    /// The display type alone cannot carry that answer — an unresolved
    /// constituent returns the very `unknown` a resolved one can never return,
    /// but the union of a resolved and an unresolved constituent does not say
    /// which was which — and the relation guard needs it
    /// ([`Context::member_read_is_decided`]).
    fn member_projection(&self, receiver: TyId, name: Option<&str>) -> (TyId, bool) {
        let mut expanding = Vec::new();
        self.member_projection_expanding(receiver, name, &mut expanding)
    }

    /// [`Context::member_projection`] with the alias-expansion stack in hand:
    /// `expanding` carries the module-level `type` alias names currently being
    /// read, so a recursive or over-long alias chain refuses instead of
    /// recursing (`type A = A`, `type A = A | { v: number }`).
    fn member_projection_expanding(
        &self,
        receiver: TyId,
        name: Option<&str>,
        expanding: &mut Vec<Box<str>>,
    ) -> (TyId, bool) {
        // A receiver that is already the recovery marker propagates instead of
        // answering a second time. The verdict refuses the same shape as a
        // report, which is why a chained access reports one provable level and
        // stops.
        if self
            .types
            .with_data(receiver, |data| matches!(data, TyData::Error))
        {
            return (self.types.error(), false);
        }
        // A union distributes: the member of `A | B` is the union of the two
        // members' answers. An unresolved constituent answers `unknown`, which
        // the interner makes absorb the whole union, and the exactness flag
        // records the same fact positively — so a relation over a partially
        // known projection stays fail-closed through both channels.
        if let Some(members) = self.union_members(receiver) {
            let mut answers = Vec::with_capacity(members.len());
            let mut exact = true;
            for member in members {
                let (ty, member_exact) = self.member_projection_expanding(member, name, expanding);
                exact &= member_exact;
                answers.push(ty);
            }
            return (self.types.union(answers), exact);
        }
        match lookup(self.types, Some(receiver), name) {
            MemberLookup::Found(ty) => (ty, true),
            MemberLookup::DefinitelyMissing => (self.types.error(), false),
            MemberLookup::Indeterminate => {
                let Some(name) = name else {
                    return (self.types.unknown(), false);
                };
                // A local `type` alias the file lowers once: read the member
                // off that shared surface instead of stopping at the
                // fail-closed named reference. The expansion is the annotation
                // reading's own ([`Context::alias_surface_ty`]) and it is
                // cycle- and depth-guarded; every refusal falls through to the
                // nominal answer, which is `unknown` when no environment is
                // wired in.
                if let Some(alias) = self.alias_name_of(receiver)
                    && !expanding.contains(&alias)
                    && expanding.len() < MAX_ALIAS_EXPANSION_DEPTH
                    && let Some(surface) = self.alias_surface_ty(&alias)
                {
                    expanding.push(alias);
                    let answer = self.member_projection_expanding(surface, Some(name), expanding);
                    expanding.pop();
                    return answer;
                }
                (self.declared_member_ty(receiver, name), false)
            }
        }
    }

    /// The members of a union, or `None` when `receiver` is not a union.
    fn union_members(&self, receiver: TyId) -> Option<Vec<TyId>> {
        self.types.with_data(receiver, |data| match data {
            TyData::Union(members) => Some(members.clone()),
            _ => None,
        })
    }

    /// The written path of a named reference with no type arguments, or `None`
    /// for every other receiver. A generic spelling (`Box<number>`) is refused
    /// here: instantiating one needs a type-argument mapping this stage does
    /// not build, and the alias map already omits generic declarations.
    fn alias_name_of(&self, receiver: TyId) -> Option<Box<str>> {
        self.types.with_data(receiver, |data| match data {
            TyData::Reference(reference) if reference.args.is_empty() => {
                Some(reference.path.clone())
            }
            _ => None,
        })
    }

    /// The interned right-hand side of the module-level `type` alias `name`
    /// read through the **same** shared lowering every other
    /// alias reading uses: [`BodyMap::alias_type_ref`] hands over the id the
    /// file's one lowering produced and [`Context::type_ref_ty`] interns it,
    /// with the alias-expanding reading that already carries the cycle and
    /// depth guards ([`Context::alias_ty`]).
    ///
    /// `None` when the file declares no such alias — a generic alias is absent
    /// from the map by construction, and a name a nested `type` declaration
    /// binds in the reading def's scope is refused by
    /// [`BodyMap::alias_type_ref`]'s own shadow check — so the
    /// caller keeps its fail-closed [`TyData::Reference`] reading rather than
    /// guessing a surface.
    fn alias_surface_ty(&self, name: &str) -> Option<TyId> {
        if let Some(answer) = self.alias_surfaces.borrow().get(name) {
            return *answer;
        }
        let answer = self.resolve_alias_surface(name);
        self.alias_surfaces.borrow_mut().insert(name.into(), answer);
        answer
    }

    /// [`Context::alias_surface_ty`] without the memo: the one resolution.
    fn resolve_alias_surface(&self, name: &str) -> Option<TyId> {
        let map = self.map;
        let type_ref = map.alias_type_ref(name, self.current_def, None)?;
        let module = map.def_index_for(&BodyOwner::Module)?;
        let body = &map.module_def()?.body;
        let mut context = annotation_context(map, module, self.types, self.seam, true);
        Some(context.type_ref_ty(body, type_ref))
    }

    /// Whether the member read `object.name` at this position is one a relation
    /// may consume as the reference's own type.
    ///
    /// Every clause is a refusal when it does not hold:
    ///
    /// * the projection must be **exact** — every constituent of the receiver's
    ///   union answered a known member type — so an unresolved constituent
    ///   never turns a narrower reference answer into a fabricated report;
    /// * the receiver must be a simple binding read this run can place: a name
    ///   (through parentheses) bound in a frame *inside* the def, never the
    ///   module frame, because a module-level binding can be reassigned by a
    ///   body this run never inferred;
    /// * neither the binding nor the read's own path may carry a disturbance:
    ///   an assignment ([`Frame::reassigned`] for a binding,
    ///   [`Context::member_write_paths`] for a written path that covers this
    ///   read) or a control-flow event this model cannot account for
    ///   ([`Context::flow_gap`]) can leave the reference's type at this
    ///   position narrower than the union the model computed.
    fn member_read_is_decided(&self, body: &Body, id: ExprId, exact: bool) -> bool {
        if !exact || self.flow_gap {
            return false;
        }
        let Some(path) = self.named_path(body, id) else {
            return false;
        };
        let Some(root) = path.first() else {
            return false;
        };
        let Some(owner) = self
            .env
            .iter()
            .rposition(|frame| frame.lookup(root.as_ref()).is_some())
        else {
            return false;
        };
        if owner == 0
            || self.env[owner].reassigned.contains(root.as_ref())
            || self
                .member_write_paths
                .iter()
                .any(|write| path.starts_with(write))
        {
            return false;
        }
        // An override in force must be one this model narrows *exactly*
        // ([`Narrowed::exact`]); an inexact one means the binding's type here
        // is the model's weaker answer, not the reference's. `type U = A | B;
        // if (u.kind === 'a')` is the measured shape: the discriminant fact
        // cannot filter a base that is a single named reference, so `u` keeps
        // the alias and `u.v` keeps its union where the reference has already
        // narrowed to `A`.
        match self.narrowed_at(root.as_ref(), owner) {
            Some(narrowed) => narrowed.exact,
            None => true,
        }
    }

    /// Member access on a named reference: the declaration's own member type,
    /// read from the **file's** member surface first
    /// ([`BodyMap::type_member_ref`], the annotation this file's lowering read
    /// once — ) and from the nominal environment otherwise.
    ///
    /// The local surface is what makes the checker and the editor's member read
    /// one fact rather than two readings of the same source: both reach a
    /// declared property through this function. A member the surface does not
    /// carry answers the environment's answer, and an unknown name stays
    /// `unknown` — never an accusation, which is
    /// [`crate::analysis::member_lookup`]'s business alone.
    fn declared_member_ty(&self, receiver: TyId, name: &str) -> TyId {
        let map = self.map;
        let owner = self.types.with_data(receiver, |data| match data {
            TyData::Reference(reference) => Some(reference.path.clone()),
            _ => None,
        });
        if let Some(owner) = owner
            && let Some(member) = map.type_member_ref(&owner, name)
            && map.module_def().is_some()
        {
            // The annotation lives in the **module** body's arena — the last
            // def the extended index names. It is resolved through the shared
            // annotation entry (a fresh annotation context, no flow state), so
            // this read cannot depend on the caller's narrowing and needs no
            // mutable context of its own.
            let index = map.def_count().saturating_sub(1);
            let ty = type_ref_ty_with_env(
                map,
                index,
                member.type_ref,
                self.types,
                self.seam.nominal,
                self.seam.values,
            );
            return if member.optional {
                self.types.union(vec![ty, self.types.undefined()])
            } else {
                ty
            };
        }
        self.nominal_member_ty(receiver, name)
    }

    /// Member access on a named reference through the nominal environment: the
    /// declaration's member type, or `unknown` when the environment does not
    /// know the name or the declaration does not carry the member.
    ///
    /// The receiver's [`TypeReference`] is copied out of the arena **before**
    /// the environment runs: its implementation interns through this same
    /// interner, and interning inside a [`TyInterner::with_data`] borrow would
    /// panic.
    fn nominal_member_ty(&self, receiver: TyId, name: &str) -> TyId {
        let reference = self.types.with_data(receiver, |data| match data {
            TyData::Reference(reference) => Some(reference.clone()),
            _ => None,
        });
        let Some(reference) = reference else {
            return self.types.unknown();
        };
        let Some(nominal) = self.seam.nominal.nominal(self.types, &reference) else {
            return self.types.unknown();
        };
        nominal
            .member(name)
            .map_or_else(|| self.types.unknown(), |member| member.ty)
    }

    /// Element access: array element types (`T[]`, `Array<T>`,
    /// `ReadonlyArray<T>`), string-keyed object-literal properties, otherwise
    /// unknown.
    fn element_ty(&self, receiver: TyId, index: TyId) -> TyId {
        let found = self
            .types
            .with_data2(receiver, index, |receiver, index| match receiver {
                TyData::Array(element) => Some(Some(*element)),
                TyData::Reference(reference) => reference_element(reference).map(Some),
                TyData::ObjectLiteral(props, _, _, _) => match index {
                    TyData::StringLiteral(text) => props
                        .iter()
                        .find(|prop| prop.name.as_ref() == text.as_ref())
                        .map(|prop| Some(prop.ty)),
                    _ => None,
                },
                TyData::Error => Some(None),
                _ => None,
            });
        match found {
            Some(Some(ty)) => ty,
            Some(None) => self.types.error(),
            None => self.types.unknown(),
        }
    }

    fn leaf_prop_ty(&self, container: TyId, name: &str) -> Option<TyId> {
        self.types.with_data(container, |data| match data {
            TyData::ObjectLiteral(props, _, _, _) => props
                .iter()
                .find(|prop| prop.name.as_ref() == name)
                .map(|prop| prop.ty),
            _ => None,
        })
    }

    /// `literal_operand` is whether the negated operand is syntactically a
    /// numeric/bigint literal (`-1`, `-1n`), not merely an expression whose
    /// inferred type happens to be a literal (`- -1`, `-(-1)`, `-a` with
    /// `const a = 1`). Only the former mints the fresh negated literal type in
    /// the reference.
    fn unary_ty(&self, op: UnaryOp, operand: TyId, literal_operand: bool) -> TyId {
        /// The negation to intern, decided under the arena borrow.
        enum NegPlan {
            NumberLiteral(f64),
            BigIntLiteral(Box<str>),
            Number,
            BigInt,
        }
        match op {
            UnaryOp::Not | UnaryOp::Delete => self.types.boolean(),
            UnaryOp::Neg => {
                let plan = self.types.with_data(operand, |data| match data {
                    // `-1` is a *fresh* number-literal type in the reference
                    // checker (like `-10n`), which is what makes a negative
                    // literal type annotation assignable: `const n: -1 = -1;`
                    // is reference-clean, and typing the operand as plain
                    // `number` fabricated a 2322 once the parser learned to
                    // read `-1` as a type. `number_literal` normalizes `-0`
                    // back to `0`.
                    TyData::NumberLiteral(value) if literal_operand => {
                        NegPlan::NumberLiteral(*value)
                    }
                    TyData::BigIntLiteral(digits) if literal_operand => {
                        NegPlan::BigIntLiteral(digits.clone())
                    }
                    // A non-literal operand of literal type negates to the
                    // plain scalar, exactly as the reference's
                    // `checkPrefixUnaryExpression` falls through for a
                    // non-literal `node.operand`.
                    TyData::NumberLiteral(_) => NegPlan::Number,
                    TyData::BigIntLiteral(_) | TyData::BigInt => NegPlan::BigInt,
                    _ => NegPlan::Number,
                });
                match plan {
                    NegPlan::NumberLiteral(value) => self.types.number_literal(-value),
                    NegPlan::BigIntLiteral(digits) => self.neg_bigint(&digits),
                    NegPlan::Number => self.types.number(),
                    NegPlan::BigInt => self.types.bigint(),
                }
            }
            UnaryOp::Plus => self.types.number(),
            UnaryOp::BitNot => self.bigint_operand_ty(operand),
            UnaryOp::Typeof => self.types.string(),
            UnaryOp::Void => self.types.undefined(),
            UnaryOp::Await => self.types.unknown(),
            UnaryOp::IncDec => self.bigint_operand_ty(operand),
        }
    }

    /// `bigint` when the operand is a bigint (or bigint literal), `number`
    /// otherwise: the shared answer of `~` and `++`/`--`.
    fn bigint_operand_ty(&self, operand: TyId) -> TyId {
        let is_bigint = self.types.with_data(operand, |data| {
            matches!(data, TyData::BigIntLiteral(_) | TyData::BigInt)
        });
        if is_bigint {
            self.types.bigint()
        } else {
            self.types.number()
        }
    }

    fn neg_bigint(&self, digits: &str) -> TyId {
        let flipped = match digits.strip_prefix('-') {
            Some(rest) => rest.to_string(),
            None => format!("-{digits}"),
        };
        self.types.bigint_literal(&flipped)
    }

    /// The two operand types of a binary expression, for every operator whose
    /// result is a function of them alone.
    ///
    /// The short-circuiting operators are **not** a plain union of their
    /// operands: `a && b`, `a || b` and `a?? b` consume a fact
    /// of the left operand and only union the right one in when it can run.
    /// That reading is the shared type core's
    /// ([`crate::analysis::ty::narrowing::short_circuit_ty`]), and a refused
    /// read — an exhausted member budget — falls back to the union modelling,
    /// which is the fail-closed direction. The refusal is recorded in the
    /// narrowing ledger so it cannot pass for a decided answer.
    fn binary_ty(&mut self, op: BinOp, lhs: TyId, rhs: TyId, result: &mut InferenceResult) -> TyId {
        let short = match op {
            BinOp::And => Some(ShortCircuit::And),
            BinOp::Or => Some(ShortCircuit::Or),
            BinOp::Nullish => Some(ShortCircuit::Nullish),
            _ => None,
        };
        if let Some(short) = short {
            let mut budget = NarrowBudget::new(NarrowBudget::DEFAULT);
            match narrowing::short_circuit_ty(self.types, lhs, short, &mut budget) {
                Ok(answer) if answer.tail => {
                    return self.literal_reduced_union(&[answer.head, rhs]);
                }
                Ok(answer) => return self.literal_reduced_union(&[answer.head]),
                // A refused read keeps the plain union below and records why,
                // so a degraded answer cannot pass for a decided one.
                Err(reason) => result.narrowing.record(reason.reason()),
            }
        }
        match op {
            BinOp::Eq
            | BinOp::Neq
            | BinOp::StrictEq
            | BinOp::StrictNeq
            | BinOp::Lt
            | BinOp::Gt
            | BinOp::LtEq
            | BinOp::GtEq
            | BinOp::In
            | BinOp::InstanceOf => self.types.boolean(),
            BinOp::And | BinOp::Or | BinOp::Nullish => self.types.union(vec![lhs, rhs]),
            BinOp::Assign
            | BinOp::AssignCompound
            | BinOp::AssignNullish
            | BinOp::AssignOr
            | BinOp::AssignAnd => self.types.undefined(),
            BinOp::Add
            | BinOp::Sub
            | BinOp::Mul
            | BinOp::Div
            | BinOp::Mod
            | BinOp::Pow
            | BinOp::BitAnd
            | BinOp::BitOr
            | BinOp::BitXor
            | BinOp::Shl
            | BinOp::Shr
            | BinOp::UShr => self.arithmetic_ty(op, lhs, rhs),
        }
    }

    /// The reference's `UnionReduction.Literal`, read for a short-circuit
    /// operator's result: a literal whose own primitive is already
    /// one of the members is absorbed by it. `v ?? 0` on `v: number | undefined`
    /// is that union of `number` and the fresh `0`, and the reference answers
    /// `number`; `string || 0` keeps both, because `string` does not subsume
    /// `0`. Without this the model would print `number | 0` where the reference
    /// prints `number`, which is a different message on the same relation.
    fn literal_reduced_union(&self, sources: &[TyId]) -> TyId {
        let mut members: Vec<TyId> = Vec::new();
        for source in sources {
            match self.types.with_data(*source, |data| match data {
                TyData::Union(inner) => Some(inner.clone()),
                _ => None,
            }) {
                Some(inner) => members.extend(inner),
                None => members.push(*source),
            }
        }
        // [number, string, boolean, bigint] — the four primitives a literal
        // member can be subsumed by. `symbol` has no literal shape here.
        let mut primitives = [false; 4];
        for member in &members {
            self.types.with_data(*member, |data| match data {
                TyData::Number => primitives[0] = true,
                TyData::String => primitives[1] = true,
                TyData::Boolean => primitives[2] = true,
                TyData::BigInt => primitives[3] = true,
                _ => {}
            });
        }
        members.retain(|member| {
            !self.types.with_data(*member, |data| match data {
                TyData::NumberLiteral(_) => primitives[0],
                TyData::StringLiteral(_) => primitives[1],
                TyData::BoolLiteral(_) => primitives[2],
                TyData::BigIntLiteral(_) => primitives[3],
                _ => false,
            })
        });
        self.types.union(members)
    }

    /// Conservative arithmetic: errors stay errors, one unknown side stays
    /// unknown, any string operand makes `+` string, two bigints stay
    /// bigint, two number-ish sides give number, everything else errors.
    fn arithmetic_ty(&self, op: BinOp, lhs: TyId, rhs: TyId) -> TyId {
        /// The scalar to intern, decided under the arena borrow.
        enum ArithPlan {
            Error,
            Unknown,
            String,
            BigInt,
            Number,
        }
        let plan = self.types.with_data2(lhs, rhs, |lhs, rhs| {
            if matches!(lhs, TyData::Error) || matches!(rhs, TyData::Error) {
                return ArithPlan::Error;
            }
            if matches!(lhs, TyData::Unknown) || matches!(rhs, TyData::Unknown) {
                return ArithPlan::Unknown;
            }
            let stringish =
                |data: &TyData| matches!(data, TyData::String | TyData::StringLiteral(_));
            if op == BinOp::Add && (stringish(lhs) || stringish(rhs)) {
                return ArithPlan::String;
            }
            let bigint = |data: &TyData| matches!(data, TyData::BigInt | TyData::BigIntLiteral(_));
            let numberish =
                |data: &TyData| matches!(data, TyData::Number | TyData::NumberLiteral(_));
            if bigint(lhs) && bigint(rhs) {
                return ArithPlan::BigInt;
            }
            if numberish(lhs) && numberish(rhs) {
                return ArithPlan::Number;
            }
            ArithPlan::Error
        });
        match plan {
            ArithPlan::Error => self.types.error(),
            ArithPlan::Unknown => self.types.unknown(),
            ArithPlan::String => self.types.string(),
            ArithPlan::BigInt => self.types.bigint(),
            ArithPlan::Number => self.types.number(),
        }
    }

    /// Literal widening at binding sites: `const` keeps literals, `let`/`var`
    /// widen literals (union members included) to their primitives.
    fn widen(&self, ty: TyId, mutable: bool) -> TyId {
        /// The widening to intern, decided under the arena borrow. A union's
        /// members are copied out because the recursion interns (see
        /// `substitute` for the borrow rule).
        enum WidenPlan {
            Number,
            String,
            Boolean,
            BigInt,
            Union(Vec<TyId>),
            Keep,
        }
        if !mutable {
            return ty;
        }
        let plan = self.types.with_data(ty, |data| match data {
            TyData::NumberLiteral(_) => WidenPlan::Number,
            TyData::StringLiteral(_) => WidenPlan::String,
            TyData::BoolLiteral(_) => WidenPlan::Boolean,
            TyData::BigIntLiteral(_) => WidenPlan::BigInt,
            TyData::Union(members) => WidenPlan::Union(members.clone()),
            _ => WidenPlan::Keep,
        });
        match plan {
            WidenPlan::Number => self.types.number(),
            WidenPlan::String => self.types.string(),
            WidenPlan::Boolean => self.types.boolean(),
            WidenPlan::BigInt => self.types.bigint(),
            WidenPlan::Union(members) => self.types.union(
                members
                    .into_iter()
                    .map(|member| self.widen(member, true))
                    .collect(),
            ),
            WidenPlan::Keep => ty,
        }
    }

    /// A literal widens to the position's expected primitive (contextual
    /// typing); anything else stays as inferred.
    fn widen_towards(&self, ty: TyId, expected: Option<TyId>) -> TyId {
        let Some(expected) = expected else {
            return ty;
        };
        self.types
            .with_data2(ty, expected, |ty_data, expected_data| {
                match (ty_data, expected_data) {
                    (TyData::NumberLiteral(_), TyData::Number) => expected,
                    (TyData::StringLiteral(_), TyData::String) => expected,
                    (TyData::BoolLiteral(_), TyData::Boolean) => expected,
                    (TyData::BigIntLiteral(_), TyData::BigInt) => expected,
                    _ => ty,
                }
            })
    }

    // ----------------------------------------------------- annotation tys

    /// The type an annotation lowers to.
    fn primitive_ty(&self, name: &str) -> TyId {
        match name {
            "number" => self.types.number(),
            "string" => self.types.string(),
            "boolean" => self.types.boolean(),
            "bigint" => self.types.bigint(),
            "symbol" => self.types.symbol(),
            "object" => self.types.object(),
            "any" | "unknown" => self.types.unknown(),
            "void" => self.types.void(),
            "never" => self.types.never(),
            "null" => self.types.null(),
            "undefined" => self.types.undefined(),
            "true" => self.types.bool_literal(true),
            "false" => self.types.bool_literal(false),
            _ => self.types.reference(name, Vec::new()),
        }
    }

    /// A type name in annotation position: a declared type parameter in scope
    /// interns as [`TyData::TypeParameter`], a module-level `type` alias is
    /// expanded through its shared lowering when the caller asked for that
    /// reading, and every other name keeps the primitive/named-reference
    /// reading.
    ///
    /// The occurrences never carry the constraint: `x: T` reads as `T` in
    /// every display and relation (the reference's `typeToString` prints the
    /// bare name too). The constraint is bound separately, from the same
    /// declaration, where a call site's explicit type argument is checked
    /// against it.
    ///
    /// A type parameter shadows a same-named alias (the reference's lexical
    /// rule), which is why the parameter lookup comes first.
    fn named_annotation_ty(&mut self, name: &str) -> TyId {
        if let Some(ty) = self.lookup_type_param(name) {
            return ty;
        }
        if self.expand_aliases
            && let Some(ty) = self.alias_ty(name)
        {
            return ty;
        }
        self.primitive_ty(name)
    }

    /// Expand a module-level `type X = …` annotation through the alias's own
    /// shared lowering ([`BodyMap::alias_type_ref`]), or `None` when `name` is
    /// not an expandable module alias.
    ///
    /// The right-hand side is read from the **module body's** arena, because
    /// that is where [`BodyMap`] lowered the declaration once for the whole
    /// file; the expansion is therefore the same reading of the same source
    /// text every consumer sees, not a second interpretation of the
    /// annotation.
    ///
    /// Both failure paths keep the caller's fail-closed [`TyData::Reference`]
    /// reading rather than guessing: a name already being expanded (a cycle —
    /// `type A = B; type B = A;`, which the reference reports as TS 2456 and
    /// this stage does not model) and a chain longer than
    /// [`MAX_ALIAS_EXPANSION_DEPTH`]. A nested `type` declaration of the same
    /// name **in the reading def's scope** is a third refusal
    /// passing
    /// [`Context::current_def`] keeps it lexical instead of file-wide.
    fn alias_ty(&mut self, name: &str) -> Option<TyId> {
        let map = self.map;
        let type_ref = map.alias_type_ref(name, self.current_def, self.current_type_at)?;
        if self.alias_expansion.len() >= MAX_ALIAS_EXPANSION_DEPTH
            || self
                .alias_expansion
                .iter()
                .any(|expanding| expanding.as_ref() == name)
        {
            return Some(self.types.reference(name, Vec::new()));
        }
        let body = &map.module_def()?.body;
        self.alias_expansion.push(name.into());
        let ty = self.type_ref_ty(body, type_ref);
        self.alias_expansion.pop();
        Some(ty)
    }

    /// Whether the **written** shape behind `type_ref` resolves to the bare
    /// `any` primitive in a position whose reference semantics propagate it
    /// through a composite:
    ///
    /// * the name `any`, not shadowed — a type parameter or a module alias of
    ///   that name shadows the keyword, so the lookup follows
    ///   [`Context::named_annotation_ty`]'s order (parameter, alias,
    ///   primitive) and a shadowed `any` answers `false` like the type it
    ///   really denotes;
    /// * a union or intersection with such a member — `X & (any | Y)` and
    ///   `X & (Y & any)` are `any` in the reference, because `any` absorbs
    ///   both composites;
    /// * a module alias whose expansion resolves this way — with
    ///   `type B = { b: number } & any`, the reference resolves
    ///   `{ a: number } & B` to `any`.
    ///
    /// Every other shape answers `false`: `any[]`, a tuple, a signature, an
    /// object literal and a generic reference are not `any`, and a written
    /// `unknown` is the intersection's identity, not its absorber (the
    /// measured polarity the `& unknown` control row in
    /// `tests/analysis/flow_narrowing.rs` pins).
    ///
    /// Only [`Context::type_ref_ty`]'s alias-expanding reading consults this
    /// The alias recursion shares [`Context::alias_ty`]'s cycle
    /// and depth guards through the same `alias_expansion` stack: a chain the
    /// expansion already refuses answers `false` here too, so the guard never
    /// turns a fail-closed reading into a report — the annotation keeps
    /// exactly the lowering it had before this predicate existed (a cyclic or
    /// over-budget member lowers to its [`TyData::Reference`] and stays
    /// silent in `return_admits_undefined`, as measured). Recursion is
    /// bounded: syntactic shapes are finite trees and every alias step pushes
    /// the shared budget stack.
    fn writes_any(&mut self, body: &Body, type_ref: TypeRefId) -> bool {
        let Some(ty) = body.type_refs.get(type_ref.index()).cloned() else {
            return false;
        };
        match ty {
            TypeRef::Name(name) => {
                if self.lookup_type_param(&name).is_some() {
                    return false;
                }
                let Some(expansion) = self.map.alias_type_ref(&name, self.current_def, None) else {
                    return &*name == "any";
                };
                if self.alias_expansion.len() >= MAX_ALIAS_EXPANSION_DEPTH
                    || self
                        .alias_expansion
                        .iter()
                        .any(|expanding| expanding == &name)
                {
                    return false;
                }
                let map = self.map;
                let Some(module_body) = map.module_def().map(|def| &def.body) else {
                    return false;
                };
                self.alias_expansion.push(name);
                let found = self.writes_any(module_body, expansion);
                self.alias_expansion.pop();
                found
            }
            TypeRef::Union(members) | TypeRef::Intersection(members) => {
                members.iter().any(|member| self.writes_any(body, *member))
            }
            _ => false,
        }
    }

    /// The interned type parameter `name` currently denotes, if any.
    fn lookup_type_param(&self, name: &str) -> Option<TyId> {
        self.type_params
            .iter()
            .rev()
            .find_map(|frame| frame.get(name).copied())
    }

    /// Open one frame of declared type parameters (innermost last). The frame
    /// is pushed before any annotation in the callable's own scope is read,
    /// so a parameter annotation and the return annotation see the same
    /// bindings as the body.
    fn enter_type_params(&mut self, decls: &[TypeParamDecl]) {
        let mut frame = HashMap::with_capacity(decls.len());
        for decl in decls {
            frame.insert(
                decl.name.to_string(),
                self.types.type_parameter(&decl.name, None),
            );
        }
        self.type_params.push(frame);
    }

    fn leave_type_params(&mut self) {
        self.type_params.pop();
    }

    fn type_ref_ty(&mut self, body: &Body, tr: TypeRefId) -> TyId {
        let ty = body.type_refs.get(tr.index()).cloned();
        let Some(ty) = ty else {
            return self.types.unknown();
        };
        match ty {
            TypeRef::Name(name) => self.named_annotation_ty(&name),
            TypeRef::Generic { base, args } => {
                let args = args
                    .iter()
                    .map(|arg| self.type_ref_ty(body, *arg))
                    .collect();
                self.types.reference(&base, args)
            }
            TypeRef::Array(element) => self.types.array(self.type_ref_ty(body, element)),
            TypeRef::Tuple { fields } => {
                let fields = fields
                    .iter()
                    .map(|(ty, optional)| TupleField {
                        ty: self.type_ref_ty(body, *ty),
                        optional: *optional,
                    })
                    .collect();
                self.types.tuple(fields)
            }
            TypeRef::Union(members) => {
                let members = members
                    .iter()
                    .map(|member| self.type_ref_ty(body, *member))
                    .collect();
                self.types.union(members)
            }
            TypeRef::Intersection(members) => {
                // The reference resolves an intersection that *spells* a bare
                // `any` member to `any` (`{ a: number } & any` is `any`, which
                // admits `undefined`), while a written `unknown` is the
                // intersection's identity (`{ a: number } & unknown` stays
                // `{ a: number }` and keeps reporting). The interner cannot
                // keep that split — it normalizes both spellings to one
                // `Unknown` and drops it as the identity — so the
                // return-annotation reading re-derives the written `any` from
                // the shape here. `expand_aliases` is exactly
                // that reading (`return_annotation_ty` is its only carrier);
                // every other reading keeps the interner's normalization
                // untouched, which is the deliberate scope of this slice.
                if self.expand_aliases
                    && members.iter().any(|member| self.writes_any(body, *member))
                {
                    return self.types.unknown();
                }
                let members = members
                    .iter()
                    .map(|member| self.type_ref_ty(body, *member))
                    .collect();
                self.types.intersection(members)
            }
            TypeRef::Function { params, ret, .. } => {
                let params = params
                    .iter()
                    .map(|param| FnParam {
                        ty: self.type_ref_ty(body, param.ty),
                        optional: param.optional,
                        rest: param.rest,
                    })
                    .collect();
                self.types.function(params, self.type_ref_ty(body, ret))
            }
            TypeRef::Literal(lit) => self.literal_ty(lit, None),
            TypeRef::Object {
                props,
                call_signature,
                construct_signature,
                index_signatures,
                unmodeled_index_signature,
                unmodeled_member,
            } => {
                // A call/construct signature is not modelled (
                // review): the literal cannot be proven to lack one, so the
                // recovery sentinel keeps every reader on the fail-closed side
                // (no 2349/2351, no member claims) instead of inventing an
                // object type the source did not write. An index signature the
                // lowering could not read has the same consequence, because a
                // message would have to spell a member this reader never saw.
                if call_signature || construct_signature || unmodeled_index_signature {
                    return self.types.unknown();
                }
                // A `TypeRef::Object` is a *type literal* (`{ a: number }` in
                // a parameter/variable annotation, or the body of `type T =
                // …`): DevEco's TypeScript resolves a duplicated property name
                // there to the **first** declaration (`type T = { a: number;
                // a: string }` types `t.a` as `number` — probe in
                // [`TyInterner::type_literal`]), unlike an expression object
                // literal, which is last-wins. The reference additionally
                // reports 2300/2717 for the duplicate; those live in
                // [`crate::analysis::type_members`].
                let props = props
                    .iter()
                    .filter_map(|(name, ty, optional)| {
                        name.clone().map(|name| ObjectProp {
                            name,
                            ty: self.type_ref_ty(body, *ty),
                            optional: *optional,
                        })
                    })
                    .collect();
                // Index signatures travel with the literal so a
                // `has no call/construct signatures` elaboration can print the
                // source type faithfully (`{ [k: string]: number; }`); no
                // relation reads them.
                let index: Vec<crate::analysis::ty::IndexSignature> = index_signatures
                    .iter()
                    .map(|signature| crate::analysis::ty::IndexSignature {
                        name: signature.name.clone(),
                        key: self.type_ref_ty(body, signature.key),
                        value: self.type_ref_ty(body, signature.value),
                        readonly: signature.readonly,
                    })
                    .collect();
                // A member whose spelling this stage cannot reproduce keeps the
                // literal's **properties** (relations read them) but marks it
                // unprintable, so no message has to render a different type
                // (`m: () => void` for `m(): void`, a missing `readonly`).
                if unmodeled_member {
                    return self
                        .types
                        .type_literal_with_unprintable_members(props, index);
                }
                if index.is_empty() {
                    return self.types.type_literal(props);
                }
                self.types.type_literal_with_index_signatures(props, index)
            }
            TypeRef::Unknown => self.types.unknown(),
        }
    }

    fn pattern_annotation(&mut self, body: &Body, pattern: PatId) -> Option<TyId> {
        match body.patterns.get(pattern.index())? {
            Pat::Bind { ty: Some(tr), .. } => Some(self.type_ref_ty(body, *tr)),
            _ => None,
        }
    }

    fn leaf_annotation(&mut self, body: &Body, leaf: PatId) -> Option<TyId> {
        match body.patterns.get(leaf.index())? {
            Pat::Bind { ty: Some(tr), .. } => Some(self.type_ref_ty(body, *tr)),
            _ => None,
        }
    }

    /// The type a parameter's **binding** observes inside the callable body.
    ///
    /// The written annotation is the parameter's declared type, and two source
    /// facts rewrite it:
    ///
    /// * a `?` marker makes the *argument* omittable, and the reference's
    ///   declared type for such a parameter is `T | undefined` — a read of the
    ///   binding is related as that union (`function f(v?: number): number
    ///   { return v; }` reports TS 2322 for `number | undefined` against
    ///   `number`), and a hover on the parameter names it;
    /// * a **default initializer** runs for an omitted *or explicitly
    ///   `undefined`* argument, so the binding no longer holds `undefined`:
    ///   `function f(v: number | undefined = 1): number { return v; }` is
    ///   accepted by the reference. The union survives only when the
    ///   initializer **itself may be `undefined`** (`= undefined`, `= maybe()`
    ///   with `() => number | undefined`, `= 1 as number | undefined`), and
    ///   then the reference reports. `null` is *not* removed — `f(v: string |
    ///   null = 'x'): string { return v; }` still reports, because passing
    ///   `null` keeps it and only `undefined` triggers the default. All four
    ///   polarities are measured (DevEco 26.0.0.851 identity via the committed
    ///   baseline, vanilla TS 4.9.5 for the rest) and pinned in
    ///   `tests/analysis/flow_narrowing.rs`.
    ///
    /// A rest parameter never widens or narrows this way: its declared type is
    /// the array of absorbed arguments. The three markers are independent source
    /// facts ([`Param`]).
    ///
    /// The [`FnParam::ty`] the same loops push stays the written annotation: it
    /// is the *signature's* parameter type, which only the argument relation and
    /// arity read, and there the markers are already the whole story.
    fn param_leaf_ty(&self, param: &Param, annotated: TyId, initializer: Option<TyId>) -> TyId {
        if param.rest {
            return annotated;
        }
        match initializer {
            Some(initializer) => {
                if crate::analysis::ty::includes_undefined(self.types, initializer) {
                    annotated
                } else {
                    crate::analysis::ty::without_undefined(self.types, annotated)
                }
            }
            None => self.declared_param_ty(param, annotated),
        }
    }

    /// The parameter's **declared** type: the written annotation, plus
    /// `undefined` exactly when the `?` marker makes the argument omittable.
    ///
    /// This is the type the declaration itself denotes — the one an assignment
    /// target relation is checked against and the one the declaration's own
    /// type answer shows — and deliberately **not** the flow type a read
    /// observes (a default initializer narrows that one, see
    /// [`Context::param_leaf_ty`]). The reference splits the two:
    /// `function f(v: number | undefined = 1): void { v = undefined; }` is
    /// accepted because the declaration admits `undefined`, while `return v`
    /// observes `number`.
    fn declared_param_ty(&self, param: &Param, annotated: TyId) -> TyId {
        if param.optional && !param.rest {
            self.types.union(vec![annotated, self.types.undefined()])
        } else {
            annotated
        }
    }
}

/// Record the pattern a leaf binding was declared by, when that pattern wrote
/// an annotation. The annotation is the read's faithful union order, which
/// interning the type loses.
fn declare_leaf(frame: &mut Frame, body: &Body, name: &str, leaf: PatId) {
    let annotated = matches!(
        body.patterns.get(leaf.index()),
        Some(Pat::Bind { ty: Some(_), .. })
    );
    if annotated {
        frame.declared.insert(name.to_string(), leaf);
    }
}

/// Register one declared leaf with its frame's definite-assignment state
/// `tracked` is the reference's own gate on the declared type;
/// `assigned` is true when the declaration itself initialized the binding (an
/// initializer, a parameter, a `for…of` head, a catch binding).
fn track_declared_leaf(
    frame: &mut Frame,
    name: &str,
    declaration: Option<TextRange>,
    tracked: bool,
    assigned: bool,
    depth: usize,
) {
    let (true, Some(declaration)) = (tracked, declaration) else {
        return;
    };
    frame.tracked.insert(
        name.to_string(),
        Tracked {
            declaration,
            assigned,
            depth,
        },
    );
}

/// The annotation a leaf pattern itself wrote, when it wrote one (a
/// destructuring leaf may be annotated where its parent is not).
fn leaf_type_ref(body: &Body, leaf: PatId) -> Option<TypeRefId> {
    match body.patterns.get(leaf.index())? {
        Pat::Bind {
            ty: Some(type_ref), ..
        } => Some(*type_ref),
        _ => None,
    }
}
/// The conjunction of the negations of `facts`: the fact that holds when **none**
/// of them does. A `switch`'s `default` and the fall-out path of a
/// `default`-less switch both reach exactly the values that matched no case
/// guard, and this is that condition as one fact.
fn negated_conjunction(facts: &[Fact]) -> Fact {
    Fact::And(facts.iter().map(|fact| fact.clone().negate()).collect())
}

/// `fact` rewritten onto the member path's own flow subject. A one-link literal
/// guard (`case 'a':` on `switch (b.v)`) contributes
/// `PropEq(object, prop, literal)` — the **binding** fact a discriminated union
/// needs — while the discriminant's own subject, and the one a member read
/// resolves, is the path `object.prop`; the same case condition there is
/// `literal === object.prop`. Every other atom already names its subject and is
/// kept as it is.
fn path_fact(fact: &Fact, path: &str) -> Fact {
    match fact {
        Fact::Atom(atom) => Fact::Atom(path_atom(atom, path)),
        Fact::And(items) => Fact::And(items.iter().map(|item| path_fact(item, path)).collect()),
        Fact::Or(items) => Fact::Or(items.iter().map(|item| path_fact(item, path)).collect()),
        Fact::Not(inner) => Fact::Not(Box::new(path_fact(inner, path))),
    }
}

/// One atom of [`path_fact`].
fn path_atom(atom: &Atom, path: &str) -> Atom {
    let Some((object, prop)) = path.rsplit_once('.') else {
        return atom.clone();
    };
    match atom {
        Atom::PropEq(owner, name, literal) if &**owner == object && &**name == prop => {
            Atom::LiteralEq(path.into(), *literal)
        }
        Atom::PropNe(owner, name, literal) if &**owner == object && &**name == prop => {
            Atom::LiteralNe(path.into(), *literal)
        }
        other => other.clone(),
    }
}

fn is_block(body: &Body, id: ExprId) -> bool {
    matches!(body.exprs.get(id.index()), Some(Expr::Block(_)))
}
fn pattern_mutable(body: &Body, pattern: PatId) -> bool {
    matches!(
        body.patterns.get(pattern.index()),
        Some(Pat::Bind { mutable: true, .. })
    )
}

/// The leaf bindings of a pattern (source order): simple binds bind
/// themselves; destructured patterns bind every leaf.
/// Every binding name an **assignment target** writes, in source order.
///
/// The declaration side models its patterns as [`Pat`] ([`pattern_leaves`]);
/// an assignment target is an *expression*, so this is that walk's counterpart
/// and the one place that decides which spellings write a binding: names
/// (through parentheses), array/object destructuring (nested, defaulted and
/// rested) and a destructuring default's left side. A member or element target
/// (`obj.x = …`, `obj[k] = …`) writes a property, not a binding, so nothing
/// under it is collected — its object and index are *reads*.
fn assignment_targets(body: &Body, expression: ExprId, names: &mut Vec<String>) {
    for leaf in assignment_target_leaves(body, expression) {
        if let Some(Expr::Name(name)) = body.exprs.get(leaf.index()) {
            names.push(name.to_string());
        }
    }
}

/// The `ExprId` of every **name** an assignment target writes, in source order
/// — [`assignment_targets`]' expression-side counterpart, used by the
/// definite-assignment rule to tell the target of an assignment
/// (which the reference reads without the uninitialized-variable report) from
/// the operands around it.
fn assignment_target_leaves(body: &Body, expression: ExprId) -> Vec<ExprId> {
    let mut leaves = Vec::new();
    collect_assignment_target_leaves(body, expression, &mut leaves);
    leaves
}

fn collect_assignment_target_leaves(body: &Body, expression: ExprId, leaves: &mut Vec<ExprId>) {
    match body.exprs.get(expression.index()) {
        Some(Expr::Paren(inner)) => {
            collect_assignment_target_leaves(body, *inner, leaves);
        }
        Some(Expr::Name(_)) => leaves.push(expression),
        Some(Expr::Array(elements)) => {
            for element in elements {
                collect_assignment_target_leaves(body, *element, leaves);
            }
        }
        Some(Expr::Object(members)) => {
            for member in members {
                collect_assignment_target_leaves(body, member.value, leaves);
            }
        }
        Some(Expr::Spread(Some(inner))) => {
            collect_assignment_target_leaves(body, *inner, leaves);
        }
        // `[v = fallback] = xs`: the left side is the target, the right side is
        // only read when the target is `undefined`.
        Some(Expr::Binary {
            op: BinOp::Assign,
            lhs,
            ..
        }) => {
            collect_assignment_target_leaves(body, *lhs, leaves);
        }
        _ => {}
    }
}

/// Whether `ty` admits `undefined` through any union nesting — the reference's
/// `containsUndefinedType` read over the interned type. A written
/// `void` is *not* an alias for it here: the reference exempts a bare `void`
/// annotation but reports a `number | void` read, which is why the two are
/// separate tests ([`Context::definite_assignment_tracked`]).
///
/// Whether a top-level union member of `ty` is a boolean (or a boolean
/// literal). A truthiness filter keeps such a member whole while the reference
/// rewrites it (`true`/`false`), so the filter answers wider than the reference
/// exactly there.
fn contains_boolean_family(types: &TyInterner, ty: TyId) -> bool {
    types
        .with_data(ty, |data| match data {
            TyData::Boolean | TyData::BoolLiteral(_) => Some(true),
            TyData::Union(members) => Some(members.iter().any(|member| {
                types.with_data(*member, |member| {
                    matches!(member, TyData::Boolean | TyData::BoolLiteral(_))
                })
            })),
            _ => None,
        })
        .unwrap_or_default()
}

fn contains_undefined(types: &TyInterner, ty: TyId) -> bool {
    match types.with_data(ty, |data| match data {
        TyData::Undefined => Some(None),
        TyData::Union(members) => Some(Some(members.clone())),
        _ => None,
    }) {
        Some(None) => true,
        Some(Some(members)) => members
            .into_iter()
            .any(|member| contains_undefined(types, member)),
        None => false,
    }
}

fn pattern_leaves(body: &Body, pattern: PatId) -> Vec<(Box<str>, PatId)> {
    fn collect(body: &Body, pattern: PatId, leaves: &mut Vec<(Box<str>, PatId)>) {
        match body.patterns.get(pattern.index()) {
            Some(Pat::Bind {
                name: Some(name), ..
            }) => leaves.push((name.clone(), pattern)),
            Some(Pat::Object { fields, rest }) => {
                for (_, sub) in fields {
                    collect(body, *sub, leaves);
                }
                if let Some(rest) = rest {
                    collect(body, *rest, leaves);
                }
            }
            Some(Pat::Array { elements, rest }) => {
                for element in elements.iter().flatten() {
                    collect(body, *element, leaves);
                }
                if let Some(rest) = rest {
                    collect(body, *rest, leaves);
                }
            }
            _ => {}
        }
    }
    let mut leaves = Vec::new();
    collect(body, pattern, &mut leaves);
    leaves
}

/// The discriminant seam for flow narrowing: a fact may read **one** property
/// of a union member.
///
/// The answer is `None` whenever the member's shape is not known well enough
/// to decide — a named reference the nominal environment cannot resolve, a
/// recovery sentinel — so narrowing refuses instead of guessing. A known
/// object literal answers `Some(undefined)` for a property it does not carry,
/// which is the structural fact a discriminant filter needs.
impl MemberProbe for Context<'_> {
    fn member(&self, types: &TyInterner, receiver: TyId, name: &str) -> Option<TyId> {
        let literal = types.with_data(receiver, |data| {
            // Only a **closed** object literal has a known member set; an open
            // one (spread/computed) may carry the name the source does not
            // spell, so it must refuse rather than answer `undefined`.
            matches!(data, TyData::ObjectLiteral(_, _, false, _) | TyData::Error)
        });
        let member = self.member_ty(receiver, Some(name));
        let is_error = types.with_data(member, |data| matches!(data, TyData::Error));
        let is_unknown = types.with_data(member, |data| matches!(data, TyData::Unknown));
        if literal {
            // A known object literal: a missing property is `undefined`.
            Some(if is_error { types.undefined() } else { member })
        } else if is_unknown {
            None
        } else {
            Some(member)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::query::LoweredFile;
    use crate::analysis::scope::bind_parsed;
    use crate::analysis::ty::diagnostics::type_diagnostics_counted;
    use crate::syntax::{ParseConfig, parse_with_config};

    /// A deterministic module of `decls` top-level `const` declarations: every
    /// one becomes a def, so the type stage's per-def loop runs once per
    /// declaration (plus the synthetic module body).
    fn module_source(decls: usize) -> String {
        let mut source = String::new();
        for index in 0..decls {
            source.push_str(&format!("const value{index} = {index};\n"));
        }
        source
    }

    /// the module frame is built **once per pull**, not once per
    /// def.
    ///
    /// The counter is analysis-internal (`QueryCounters::module_frame_builds`
    /// is `pub(super)`), so this assertion lives beside the inference it
    /// measures rather than in `tests/performance/diagnostics_scale.rs`; the
    /// integration test cannot read it without growing the ledgered public
    /// surface by one item, which the issue keeps unchanged.
    ///
    /// Before the fix this is `def_count()`: every `infer_def` built its own
    /// frame. After it, the first def builds the one `BodyMap` cache and every
    /// later def (and the module flow walk) reuses it.
    #[test]
    fn one_pull_builds_the_module_frame_once() {
        let source = module_source(2_000);
        let parsed = parse_with_config(&source, ParseConfig::arkts());
        let lowered = LoweredFile::lower(&parsed);
        let counters = QueryCounters::new();
        let scope = bind_parsed(&parsed);
        let body_map = BodyMap::lower_counted_from(&parsed, &lowered, &counters);
        let diagnostics =
            type_diagnostics_counted(&parsed, &body_map, &counters, &source, &scope, None, None);

        // The def table the pull walks: one def per declaration plus the
        // synthetic module body.
        let defs = body_map.def_count();
        assert_eq!(defs, 2_001, "2000 declarations plus the module body");
        assert_eq!(
            counters.module_frame_builds(),
            1,
            "one pull must build the module frame once, not once per def ({defs} defs); \
             diagnostics={diagnostics:?}"
        );
    }
}
