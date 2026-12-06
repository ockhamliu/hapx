//! Control-flow facts over the lowered HIR (, the narrowing slice of
//! parent 's `P4.6`).
//!
//! This module is the **control-flow half** of flow-sensitive narrowing: it
//! reads a lowered condition expression and answers the abstract facts that
//! hold when the condition is true (and, by negation, when it is false), plus
//! whether a statement definitely terminates. It deliberately knows nothing
//! about narrowing *application* — [`crate::analysis::infer`] owns the lexical
//! environment, the budget ledger and the answer written into the shared
//! inference result; [`crate::analysis::ty::narrowing`] owns the type-level
//! filter. The three-way split is the dependency rule: `flow` depends on the
//! HIR and the interned type core, never on inference.
//!
//! # The bounded fact language
//!
//! A [`Fact`] is a small boolean formula over [`Atom`]s. Extraction is
//! deliberately partial: a shape this model does not understand yields `None`
//! and the caller narrows nothing, which is the fail-closed direction.
//! Supported atoms:
//!
//! * truthiness (`x` / `!x`);
//! * `typeof x === 'string'` (and the other runtime `typeof` strings), with
//!   `!==` as the negation;
//! * `x === null`, `x == null`, `x === undefined`, `x == undefined` and their
//!   negations (strict-null-checks alignment; `== null` also matches
//!   `undefined`);
//! * a literal equality `x === 'go'` / `x !== 'go'`;
//! * a discriminant property equality `u.kind === 'go'`, whose subject is the
//!   object and whose property is read through the member probe;
//! * `x instanceof C`, where `C` resolves to a class reference.
//!
//! `&&` conjoins and `!` negates (De Morgan). `||` in *truthy* position is
//! deliberately unsupported: the disjunction of two narrowings is a union the
//! bounded member model cannot express faithfully, so it yields `None` rather
//! than a guess. `switch` narrowing is expressed by the caller as per-case
//! atoms rather than as a fact formula.
//!
//! # Closures and statements
//!
//! [`terminates`] answers whether a statement definitely leaves its enclosing
//! body (`return`/`throw`, or an `if`/`switch`/block all of whose paths do).
//! It is the shape an early `return` is read through. Loops never count as
//! terminating (a `while (true)` with no `break` is not modelled), which keeps
//! the early-return rule fail closed.

use crate::analysis::body::{BinOp, Body, Case, Expr, ExprId, Lit, UnaryOp};
use crate::analysis::ty::TypeofKind;
use crate::analysis::ty::{TyData, TyId, TyInterner, same_literal_data};

/// One flow fact: an atom, a conjunction, a disjunction or a negation.
#[derive(Clone, PartialEq, Debug)]
pub enum Fact {
    Atom(Atom),
    And(Vec<Fact>),
    Or(Vec<Fact>),
    Not(Box<Fact>),
}

/// One irreducible flow fact about a **binding name**.
#[derive(Clone, PartialEq, Debug)]
pub enum Atom {
    /// The binding is (or is not) truthy.
    Truthy(Box<str>),
    Falsy(Box<str>),
    /// `typeof binding` is (or is not) the kind.
    TypeofEq(Box<str>, TypeofKind),
    TypeofNe(Box<str>, TypeofKind),
    /// `binding` is (or is not) null; `loose` marks `== null`, which also
    /// matches `undefined`.
    NullEq(Box<str>, bool),
    NullNe(Box<str>, bool),
    /// `binding` is (or is not) undefined; `loose` marks `== undefined`.
    UndefinedEq(Box<str>, bool),
    UndefinedNe(Box<str>, bool),
    /// `binding` is (or is not) exactly the literal type.
    LiteralEq(Box<str>, TyId),
    LiteralNe(Box<str>, TyId),
    /// `binding` is (or is not) an instance of the class reference.
    InstanceOf(Box<str>, TyId),
    InstanceOfNe(Box<str>, TyId),
    /// The discriminant `binding.prop` is (or is not) the literal type.
    PropEq(Box<str>, Box<str>, TyId),
    PropNe(Box<str>, Box<str>, TyId),
}

impl Fact {
    /// The single subject this fact constrains, when there is exactly one.
    /// `None` for a mixed conjunction/disjunction, which the caller applies
    /// conjunct by conjunct.
    pub fn subject(&self) -> Option<&str> {
        match self {
            Fact::Atom(atom) => Some(atom.subject()),
            _ => None,
        }
    }

    /// The logical negation, with `Not` pushed down to the atoms.
    pub fn negate(self) -> Fact {
        match self {
            Fact::Atom(atom) => Fact::Atom(atom.negate()),
            Fact::And(items) => Fact::Or(items.into_iter().map(Fact::negate).collect()),
            Fact::Or(items) => Fact::And(items.into_iter().map(Fact::negate).collect()),
            Fact::Not(inner) => *inner,
        }
    }
}

impl Atom {
    /// The binding name the atom constrains.
    pub fn subject(&self) -> &str {
        match self {
            Atom::Truthy(name)
            | Atom::Falsy(name)
            | Atom::TypeofEq(name, _)
            | Atom::TypeofNe(name, _)
            | Atom::NullEq(name, _)
            | Atom::NullNe(name, _)
            | Atom::UndefinedEq(name, _)
            | Atom::UndefinedNe(name, _)
            | Atom::LiteralEq(name, _)
            | Atom::LiteralNe(name, _)
            | Atom::InstanceOf(name, _)
            | Atom::InstanceOfNe(name, _)
            | Atom::PropEq(name, _, _)
            | Atom::PropNe(name, _, _) => name,
        }
    }

    /// The negated atom. Every atom's negation is another atom, so negation
    /// never has to fall back on a formula.
    pub fn negate(self) -> Atom {
        match self {
            Atom::Truthy(name) => Atom::Falsy(name),
            Atom::Falsy(name) => Atom::Truthy(name),
            Atom::TypeofEq(name, kind) => Atom::TypeofNe(name, kind),
            Atom::TypeofNe(name, kind) => Atom::TypeofEq(name, kind),
            Atom::NullEq(name, loose) => Atom::NullNe(name, loose),
            Atom::NullNe(name, loose) => Atom::NullEq(name, loose),
            Atom::UndefinedEq(name, loose) => Atom::UndefinedNe(name, loose),
            Atom::UndefinedNe(name, loose) => Atom::UndefinedEq(name, loose),
            Atom::LiteralEq(name, literal) => Atom::LiteralNe(name, literal),
            Atom::LiteralNe(name, literal) => Atom::LiteralEq(name, literal),
            Atom::InstanceOf(name, class) => Atom::InstanceOfNe(name, class),
            Atom::InstanceOfNe(name, class) => Atom::InstanceOf(name, class),
            Atom::PropEq(name, prop, literal) => Atom::PropNe(name, prop, literal),
            Atom::PropNe(name, prop, literal) => Atom::PropEq(name, prop, literal),
        }
    }
}

/// The fact that holds when `cond` is `truthy` (and, negated, when it is not).
///
/// `resolve` answers the interned type of a value name; it is used only to type
/// the right-hand side of `instanceof`. Extraction never fails the caller: an
/// unsupported shape is `None`.
pub fn condition_fact(
    body: &Body,
    cond: ExprId,
    truthy: bool,
    types: &TyInterner,
    resolve: &mut dyn FnMut(&str) -> TyId,
) -> Option<Fact> {
    let fact = fact_true(body, cond, types, resolve)?;
    Some(if truthy { fact } else { fact.negate() })
}

/// The fact of a strict equality between `lhs` and `rhs` alone. This is the
/// shape a `switch` case contributes (`switch (d) { case L: … }` narrows `d`
/// by `d === L`), read through the same equality reader `if` conditions use.
pub fn equality_fact_of(body: &Body, lhs: ExprId, rhs: ExprId, types: &TyInterner) -> Option<Fact> {
    equality_fact(body, lhs, rhs, types, true)
}

/// The fact that holds when `cond` is truthy.
fn fact_true(
    body: &Body,
    cond: ExprId,
    types: &TyInterner,
    resolve: &mut dyn FnMut(&str) -> TyId,
) -> Option<Fact> {
    match body.exprs.get(cond.index())? {
        Expr::Paren(inner) => fact_true(body, *inner, types, resolve),
        Expr::Unary {
            op: UnaryOp::Not,
            operand,
        } => fact_true(body, *operand, types, resolve).map(Fact::negate),
        Expr::Binary {
            op: BinOp::And,
            lhs,
            rhs,
        } => {
            let mut items = Vec::new();
            if let Some(fact) = fact_true(body, *lhs, types, resolve) {
                items.push(fact);
            }
            if let Some(fact) = fact_true(body, *rhs, types, resolve) {
                items.push(fact);
            }
            match items.len() {
                0 => None,
                1 => items.pop(),
                _ => Some(Fact::And(items)),
            }
        }
        // `a || b` truthy is a disjunction of two narrowings; the bounded
        // member model cannot express the union faithfully, so refuse it.
        Expr::Binary { op: BinOp::Or, .. } => None,
        Expr::Binary {
            op: BinOp::Eq | BinOp::StrictEq,
            lhs,
            rhs,
        } => equality_fact(body, *lhs, *rhs, types, is_strict(body, cond)),
        Expr::Binary {
            op: BinOp::Neq | BinOp::StrictNeq,
            lhs,
            rhs,
        } => equality_fact(body, *lhs, *rhs, types, is_strict(body, cond)).map(Fact::negate),
        Expr::Binary {
            op: BinOp::InstanceOf,
            lhs,
            rhs,
        } => {
            let name = read_subject(body, *lhs)?;
            let Expr::Name(class) = body.exprs.get(rhs.index())? else {
                return None;
            };
            let class = resolve(class);
            Some(Fact::Atom(Atom::InstanceOf(name, class)))
        }
        Expr::Name(name) => Some(Fact::Atom(Atom::Truthy(name.clone()))),
        // A **member path** is not a binding, but the reference narrows it
        // exactly like one: `if (b.v) { … }` refines `b.v` for the branch, and
        // `b.v && b.v.length` refines it for the right operand. The path's own
        // text is the atom's subject, so the applier can hand the same fact to
        // the same narrowing machinery (`Context::apply_atom`).
        Expr::Member { .. } => path_subject(body, cond).map(|path| Fact::Atom(Atom::Truthy(path))),
        _ => None,
    }
}

/// Whether the `===`/`!==` spelling of the condition is strict. The HIR
/// records `Eq`/`Neq` for the loose pair and `StrictEq`/`StrictNeq` for the
/// strict pair; this helper keeps the equality reader readable.
fn is_strict(body: &Body, cond: ExprId) -> bool {
    matches!(
        body.exprs.get(cond.index()),
        Some(Expr::Binary {
            op: BinOp::StrictEq | BinOp::StrictNeq,
            ..
        })
    )
}

/// The fact of an equality between two expressions: `typeof`, a nullish
/// comparison, a literal comparison, or a discriminant property comparison.
fn equality_fact(
    body: &Body,
    lhs: ExprId,
    rhs: ExprId,
    types: &TyInterner,
    strict: bool,
) -> Option<Fact> {
    if let Some((name, kind)) = typeof_subject(body, lhs, rhs) {
        return Some(Fact::Atom(Atom::TypeofEq(name, kind)));
    }
    if let Some(name) = null_subject(body, lhs, rhs) {
        return Some(Fact::Atom(Atom::NullEq(name, !strict)));
    }
    if let Some(name) = undefined_subject(body, lhs, rhs) {
        return Some(Fact::Atom(Atom::UndefinedEq(name, !strict)));
    }
    // A literal on either side, and a name or discriminant member on the
    // other. A non-literal right-hand side (a name, a call) is deliberately
    // not modelled: the reference reads its type, which this bounded stage
    // does not propagate into a fact.
    //
    // A **nested** member path (`b.c.v === 'a'`) is the path's own subject: it
    // is not a binding, so it takes `LiteralEq` on the text rather than the
    // discriminant `PropEq` a one-link member read contributes (that atom
    // narrows the *binding*, which is what a discriminated union needs).
    if let Some(literal) = literal_ty(body, rhs, types) {
        if let Some((object, prop)) = member_subject(body, lhs) {
            return Some(Fact::Atom(Atom::PropEq(object, prop, literal)));
        }
        if let Some(name) = subject_name(body, lhs) {
            return Some(Fact::Atom(Atom::LiteralEq(name, literal)));
        }
        if let Some(path) = nested_path_subject(body, lhs) {
            return Some(Fact::Atom(Atom::LiteralEq(path, literal)));
        }
    }
    if let Some(literal) = literal_ty(body, lhs, types) {
        if let Some((object, prop)) = member_subject(body, rhs) {
            return Some(Fact::Atom(Atom::PropEq(object, prop, literal)));
        }
        if let Some(name) = subject_name(body, rhs) {
            return Some(Fact::Atom(Atom::LiteralEq(name, literal)));
        }
        if let Some(path) = nested_path_subject(body, rhs) {
            return Some(Fact::Atom(Atom::LiteralEq(path, literal)));
        }
    }
    None
}

/// `typeof x === 'kind'` in either operand order.
fn typeof_subject(body: &Body, lhs: ExprId, rhs: ExprId) -> Option<(Box<str>, TypeofKind)> {
    for (operand, literal) in [(lhs, rhs), (rhs, lhs)] {
        let Expr::Unary {
            op: UnaryOp::Typeof,
            operand: inner,
        } = body.exprs.get(operand.index())?
        else {
            continue;
        };
        let name = read_subject(body, *inner)?;
        let Some(Expr::Lit(Lit::Str(text))) = body.exprs.get(literal.index()) else {
            continue;
        };
        if let Some(kind) = TypeofKind::parse(text) {
            return Some((name, kind));
        }
    }
    None
}

/// `x === null` / `null === x`.
fn null_subject(body: &Body, lhs: ExprId, rhs: ExprId) -> Option<Box<str>> {
    if is_lit(body, rhs, Lit::Null) {
        return read_subject(body, lhs);
    }
    if is_lit(body, lhs, Lit::Null) {
        return read_subject(body, rhs);
    }
    None
}

/// `x === undefined` / `undefined === x`.
fn undefined_subject(body: &Body, lhs: ExprId, rhs: ExprId) -> Option<Box<str>> {
    if is_lit(body, rhs, Lit::Undefined) {
        return read_subject(body, lhs);
    }
    if is_lit(body, lhs, Lit::Undefined) {
        return read_subject(body, rhs);
    }
    None
}

/// The interned type of a literal operand, or `None` for a non-literal.
fn literal_ty(body: &Body, expression: ExprId, types: &TyInterner) -> Option<TyId> {
    match body.exprs.get(expression.index())? {
        Expr::Lit(Lit::Str(text)) => Some(types.string_literal(text)),
        Expr::Lit(Lit::Number(value)) => Some(types.number_literal(*value)),
        Expr::Lit(Lit::Bool(value)) => Some(types.bool_literal(*value)),
        Expr::Lit(Lit::BigInt(digits)) => Some(types.bigint_literal(digits)),
        _ => None,
    }
}

/// A simple binding reference: a name, through any parentheses.
fn subject_name(body: &Body, expression: ExprId) -> Option<Box<str>> {
    match body.exprs.get(expression.index())? {
        Expr::Paren(inner) => subject_name(body, *inner),
        Expr::Name(name) => Some(name.clone()),
        _ => None,
    }
}

/// The subject a fact is about: a simple name, or the **member path** the
/// reference narrows the same way (`b.v`, `b.c.v`).
///
/// The two spellings are disjoint by shape ([`subject_name`] refuses a member
/// access, [`path_subject`]'s answer for a member has at least two segments), so
/// trying them in order cannot mistake one for the other.
fn read_subject(body: &Body, expression: ExprId) -> Option<Box<str>> {
    subject_name(body, expression).or_else(|| path_subject(body, expression))
}

/// A **member path** rooted at a name through non-optional, named links —
/// `b.v`, `b.c.v` — which is exactly the receiver shape
/// `isEntityNameExpression` reads and the nullish member rule anchors
/// on. The text is the path the source wrote, dot-joined, so an atom's subject
/// and the rule's own receiver text are the same string.
///
/// `None` for every other receiver shape: an optional link (`b?.v`), an element
/// access, a call, a `this` root, a parenthesized non-path. Reporting those is
/// the `Object is possibly …` family (TS 2531–2533), which this stage registers
/// as out of scope rather than answering with the wrong code or anchor.
pub(super) fn path_subject(body: &Body, expression: ExprId) -> Option<Box<str>> {
    match body.exprs.get(expression.index())? {
        Expr::Paren(inner) => path_subject(body, *inner),
        Expr::Name(name) => Some(name.clone()),
        Expr::Member {
            object,
            name: Some(prop),
            optional: false,
        } => {
            let object = path_subject(body, *object)?;
            Some(format!("{object}.{prop}").into())
        }
        _ => None,
    }
}

/// A member path with at least one link: what [`path_subject`] answers for a
/// member access, and never for a bare name.
fn nested_path_subject(body: &Body, expression: ExprId) -> Option<Box<str>> {
    path_subject(body, expression).filter(|path| path.contains('.'))
}

/// A non-optional discriminant member read `object.prop` whose object is a
/// simple name.
fn member_subject(body: &Body, expression: ExprId) -> Option<(Box<str>, Box<str>)> {
    match body.exprs.get(expression.index())? {
        Expr::Paren(inner) => member_subject(body, *inner),
        Expr::Member {
            object,
            name: Some(prop),
            optional: false,
        } => Some((subject_name(body, *object)?, prop.clone())),
        _ => None,
    }
}

fn is_lit(body: &Body, expression: ExprId, lit: Lit) -> bool {
    matches!(body.exprs.get(expression.index()), Some(Expr::Lit(found)) if *found == lit)
}

/// Whether `statement` can *certainly* reach its own end: a **must** analysis,
/// so `false` also covers every shape this bounded model does not read.
///
/// It is the polarity [`terminates`] does not give. `terminates` refuses to
/// call a loop terminating (so an early-return rule never relies on a loop that
/// might be infinite); this refuses to call a statement falling through
/// whenever a path might leave. The checker's missing-return rule
/// ([`crate::analysis::ty::diagnostics`]) reports only on a proven fall-through,
/// which is exactly what keeps `while (true) {}` and an exhaustive `switch` from
/// being accused of a missing return.
///
/// `expr_ty` answers the interned type of an expression through the shared
/// inference query. It is read twice: to decide whether a `switch`'s case guards
/// can cover its discriminant (a `boolean` needs both `true` and `false`), and to
/// recognise a value statement that never completes. The second reading is not
/// "the statement's type is `never`" but the reference's own control-flow
/// reading of a `never`-returning call: a call in the statement's expression or
/// in a comma operand leaves the statement without a completion, while the same
/// call behind a parenthesis does not (see [`diverges_at_a_flow_call`]). A `None`
/// answer leaves both questions open, which suppresses the report.
///
/// The reading is deliberately narrower than "control may reach the end". A
/// loop whose condition is not a literal `true` may run zero times, so reaching
/// its end is possible (verified against the reference: a `for…of` tail is
/// TS 2366); a loop that is provably infinite is not, but a `break` is lowered
/// to [`Expr::Empty`] and cannot be seen, so `while (true)` stays suppressed.
pub(crate) fn falls_through(
    body: &Body,
    statement: ExprId,
    types: &TyInterner,
    expr_ty: &mut dyn FnMut(ExprId) -> Option<TyId>,
) -> bool {
    match body.exprs.get(statement.index()) {
        Some(Expr::Return(_) | Expr::Throw(_)) => false,
        // To reach the end of a block every statement must fall through; an
        // empty block trivially does.
        Some(Expr::Block(statements)) => statements_fall_through(body, statements, types, expr_ty),
        // The statement's own head is read first: a head that reaches a
        // `never`-returning flow call never completes, so the statement's end is
        // unreachable whatever its arms do. `if ((fail(), true)) { }` and
        // `while ((fail(), false)) { }` are silent in the reference for exactly
        // that reason, while a *bare* `if (fail())` still reports TS 2366
        // (measured): only a comma operand is a call position, which is what
        // [`head_diverges`] reads.
        //
        // The end of an `if` is reachable when some arm that can be entered
        // reaches its own end: branch 0 is the `then` arm and branch 1 the
        // `else`, which is a path whether or not the source wrote one (a
        // missing `else` reaches the end trivially). A literal condition
        // selects the single arm that runs, so the arm it rules out is no path
        // at all -- which is why `if (true) { return 1; }` never reaches the
        // end while `if ((true)) { return 1; }` does.
        Some(Expr::If { cond, branches }) => {
            if head_diverges(body, Some(*cond), types, expr_ty) {
                return false;
            }
            let live = boolean_condition(body, *cond);
            let enters = |index: usize| live.is_none_or(|live| live == (index == 0));
            [branches.first().copied(), branches.get(1).copied()]
                .into_iter()
                .enumerate()
                .any(|(index, branch)| {
                    enters(index)
                        && branch.is_none_or(|branch| falls_through(body, branch, types, expr_ty))
                })
        }
        Some(Expr::Labeled(inner)) => {
            inner.is_some_and(|inner| falls_through(body, inner, types, expr_ty))
        }
        Some(Expr::Switch {
            discriminant,
            cases,
        }) => {
            !head_diverges(body, *discriminant, types, expr_ty)
                && switch_falls_through(body, *discriminant, cases, types, expr_ty)
        }
        // A `while` may run zero times, so its end is normally reachable; only
        // a literal `true` condition (which a `break` cannot be seen to leave)
        // suppresses the report.
        Some(Expr::While { cond, .. }) => {
            !head_diverges(body, *cond, types, expr_ty)
                && cond.is_some_and(|cond| !literal_true(body, cond))
        }
        // `for (;;)` is infinite; any written condition may be false at once.
        Some(Expr::For { cond: None, .. }) => false,
        Some(Expr::For {
            init,
            cond: Some(cond),
            ..
        }) => {
            !head_diverges(body, *init, types, expr_ty)
                && !head_diverges(body, Some(*cond), types, expr_ty)
                && !literal_true(body, *cond)
        }
        // `for…in`/`for…of` may iterate zero times.
        Some(Expr::ForIn { .. }) => true,
        // A `do…while` runs its body at least once, so an always-leaving body
        // leaves the loop; otherwise the condition must be able to be false.
        Some(Expr::DoWhile { body: inner, cond }) => {
            !head_diverges(body, *cond, types, expr_ty)
                && inner.is_some_and(|inner| falls_through(body, inner, types, expr_ty))
                && matches!(cond, Some(cond) if !literal_true(body, *cond))
        }
        // A `try` completes normally through its block or a handler; an
        // escaping exception does not, and a `finally` that always leaves
        // overrides both.
        Some(Expr::Try {
            block,
            catch_block,
            finally_block,
            ..
        }) => {
            let overridden =
                finally_block.is_some_and(|finally| !falls_through(body, finally, types, expr_ty));
            !overridden
                && (block.is_some_and(|block| falls_through(body, block, types, expr_ty))
                    || catch_block.is_some_and(|catch| falls_through(body, catch, types, expr_ty)))
        }
        // A `with` body may not run; the reference's `with` handling is a
        // separate rule.
        Some(Expr::With { .. }) => false,
        // A parsed error is a shape whose control flow is not known, so it
        // never proves a fall-through.
        Some(Expr::Error) => false,
        // A declaration, expression statement, nested callable, bare `break`
        // (lowered to `Empty`) and every other value statement reaches its end
        // — unless evaluating it reaches a `never`-returning call on the
        // reference's own control-flow path, which leaves the statement as a
        // whole without a normal completion (see
        // [`diverges_at_a_flow_call`]).
        Some(_) => !diverges_at_a_flow_call(body, statement, types, expr_ty, true),
        None => false,
    }
}

/// Whether evaluating `expression` reaches a `never`-returning call that the
/// reference records in its control flow, so the enclosing statement never
/// completes.
///
/// The reference's binder adds a control-flow *call* node for a call that is
/// the whole expression of a statement (`bindExpressionStatement`) or an
/// operand of a comma expression (the comma arm of `bindBinaryExpressionFlow`),
/// and its reachability walk answers "unreachable" for a path through such a
/// node whose signature returns `never`. `call_position` carries exactly that
/// distinction. Two measured consequences shape the walk:
///
/// * a parenthesis is a transparent **container**, never a call position of
///   its own: `fail(), 0;` and `(fail(), 0);` leave the body's end unreachable
///   (no TS 2366) while `(fail()), 0;` still reports it;
/// * *every* operand of *every* comma expression is a call position, at any
///   depth inside the statement's expression (`const q = (fail(), 1);` is
///   silent too), so the walk descends through the value containers a comma
///   can be nested in.
///
/// A nested callable owns its own flow and is not entered, with one measured
/// exception: an **immediately invoked** callable shares the enclosing flow in
/// the reference, so control after it leaves only through the callable's own
/// `return`s (its return target) or through its normal completion. A body that
/// neither returns nor completes — `(() => { throw new Error(); })()`,
/// `(() => { while (true) {} })()` — therefore leaves the enclosing statement
/// without a completion too, which is why the `Expr::Call` arm below reads it
/// instead of walking into every callable. Both spellings are lowered
/// ([`immediately_invoked_body`] reads `Expr::Arrow` and `Expr::Function`), so
/// the `function`-expression IIFE that used to be a registered false positive
/// answers here too.
///
/// The same walk reads a control-flow statement's **head** — see
/// [`head_diverges`], which calls this with `call_position == false` so a bare
/// `if (fail())` keeps reporting TS 2366 while a comma operand inside the head
/// does not.
fn diverges_at_a_flow_call(
    body: &Body,
    expression: ExprId,
    types: &TyInterner,
    expr_ty: &mut dyn FnMut(ExprId) -> Option<TyId>,
    call_position: bool,
) -> bool {
    if call_position && is_never_returning_call(body, expression, types, expr_ty) {
        return true;
    }
    match body.exprs.get(expression.index()) {
        // Comma operands run in evaluation order and each is a call position.
        Some(Expr::Seq(items)) => items
            .iter()
            .any(|&item| diverges_at_a_flow_call(body, item, types, expr_ty, true)),
        // A parenthesis is searched for nested commas but is never a call
        // position itself.
        Some(Expr::Paren(inner)) => diverges_at_a_flow_call(body, *inner, types, expr_ty, false),
        // The remaining value shapes are containers: a comma expression inside
        // one still contributes its call positions.
        Some(Expr::Decl { declarators, .. }) => declarators.iter().any(|declarator| {
            declarator
                .initializer
                .is_some_and(|init| diverges_at_a_flow_call(body, init, types, expr_ty, false))
        }),
        Some(Expr::Assign { target, value }) => {
            container_diverges(body, [*target, *value], types, expr_ty)
        }
        Some(Expr::Binary { op, lhs, rhs })
            if matches!(op, BinOp::And | BinOp::Or | BinOp::Nullish) =>
        {
            // The left operand always runs; the right only runs when the
            // binder's constant boolean condition selects it. Nullish
            // coalescing keeps both paths even for a literal null/undefined.
            let right_runs = match op {
                BinOp::And => boolean_condition(body, *lhs) == Some(true),
                BinOp::Or => boolean_condition(body, *lhs) == Some(false),
                _ => false,
            };
            diverges_at_a_flow_call(body, *lhs, types, expr_ty, false)
                || (right_runs && diverges_at_a_flow_call(body, *rhs, types, expr_ty, false))
        }
        Some(Expr::Binary { lhs, rhs, .. }) => {
            container_diverges(body, [*lhs, *rhs], types, expr_ty)
        }
        Some(Expr::Cond { cond, then, els }) => {
            // After evaluating the condition, every branch it can select must
            // diverge to prove that the whole expression cannot complete.
            diverges_at_a_flow_call(body, *cond, types, expr_ty, false)
                || match boolean_condition(body, *cond) {
                    Some(true) => diverges_at_a_flow_call(body, *then, types, expr_ty, false),
                    Some(false) => diverges_at_a_flow_call(body, *els, types, expr_ty, false),
                    None => {
                        diverges_at_a_flow_call(body, *then, types, expr_ty, false)
                            && diverges_at_a_flow_call(body, *els, types, expr_ty, false)
                    }
                }
        }
        Some(Expr::Unary { operand, .. }) => container_diverges(body, [*operand], types, expr_ty),
        Some(Expr::Assert { inner, .. }) => container_diverges(body, [*inner], types, expr_ty),
        Some(Expr::Member { object, .. }) => container_diverges(body, [*object], types, expr_ty),
        Some(Expr::Element { object, index, .. }) => {
            container_diverges(body, [*object, *index], types, expr_ty)
        }
        Some(Expr::Call { callee, args, .. }) => {
            iife_cannot_complete(body, *callee, types, expr_ty)
                || container_diverges(
                    body,
                    std::iter::once(*callee).chain(args.iter().copied()),
                    types,
                    expr_ty,
                )
        }
        Some(Expr::New { callee, args, .. }) => container_diverges(
            body,
            std::iter::once(*callee).chain(args.iter().copied()),
            types,
            expr_ty,
        ),
        Some(Expr::Array(items) | Expr::Template(items)) => {
            container_diverges(body, items.iter().copied(), types, expr_ty)
        }
        Some(Expr::Object(members)) => container_diverges(
            body,
            members.iter().map(|member| member.value),
            types,
            expr_ty,
        ),
        Some(Expr::TaggedTemplate(item) | Expr::Spread(item) | Expr::Yield(item)) => {
            container_diverges(body, item.iter().copied(), types, expr_ty)
        }
        // Leaves, statements and nested callables hold no comma of their own.
        _ => false,
    }
}

/// Whether a control-flow statement's own head — an `if`/loop condition, a
/// `for` initializer, a `switch` discriminant — reaches a `never`-returning
/// flow call, so the statement as a whole never completes and its end is
/// unreachable.
///
/// The head expression's **own** position is never a call position: a bare
/// `if (fail()) { }` still reports TS 2366 under the reference (measured), and
/// so does a bare `for (fail(); …; )`. Every operand of a comma expression
/// inside the head is a call position, which is what makes
/// `if ((fail(), true)) { }`, `while (fail(), false) { }`,
/// `for ((fail(), 0); …; )` and `switch ((fail(), v)) { … }` silent — the same
/// reading [`diverges_at_a_flow_call`] applies to a value statement.
fn head_diverges(
    body: &Body,
    head: Option<ExprId>,
    types: &TyInterner,
    expr_ty: &mut dyn FnMut(ExprId) -> Option<TyId>,
) -> bool {
    head.is_some_and(|head| diverges_at_a_flow_call(body, head, types, expr_ty, false))
}

/// Whether any of `children` -- the sub-expressions of a container shape --
/// reaches a flow call. A container's own position is never a call position.
fn container_diverges(
    body: &Body,
    children: impl IntoIterator<Item = ExprId>,
    types: &TyInterner,
    expr_ty: &mut dyn FnMut(ExprId) -> Option<TyId>,
) -> bool {
    children
        .into_iter()
        .any(|child| diverges_at_a_flow_call(body, child, types, expr_ty, false))
}

/// Whether `callee` is an immediately invoked callable whose body neither
/// returns nor completes, so the reference's shared flow is unreachable after
/// the call: `(() => { throw new Error(); })()`,
/// `(() => { while (true) {} })()`.
fn iife_cannot_complete(
    body: &Body,
    callee: ExprId,
    types: &TyInterner,
    expr_ty: &mut dyn FnMut(ExprId) -> Option<TyId>,
) -> bool {
    immediately_invoked_callable(body, callee)
        .is_some_and(|callable| iife_cannot_complete_at(body, callable, types, expr_ty))
}

/// [`iife_cannot_complete`] read from the **callable expression** rather than
/// the callee: the definite-assignment rule holds the callable it
/// already classified as immediately invoked, and re-deriving it from the
/// callee would be a second classifier for one question.
pub(crate) fn iife_cannot_complete_at(
    body: &Body,
    callable: ExprId,
    types: &TyInterner,
    expr_ty: &mut dyn FnMut(ExprId) -> Option<TyId>,
) -> bool {
    let inner = match body.exprs.get(callable.index()) {
        Some(Expr::Arrow(callable) | Expr::Function(callable)) => callable.body,
        _ => None,
    };
    inner.is_some_and(|inner| {
        !falls_through(body, inner, types, expr_ty) && !contains_reachable_return(body, inner)
    })
}

/// The **callable expression** `callee` denotes when it is immediately
/// invoked, or `None` for every other callee shape. Async callables return a
/// promise even when their body throws, so only synchronous ones share the
/// caller's flow — for the missing-return rule ([`immediately_invoked_body`],
/// its one consumer was) and for the definite-assignment rule,
/// which needs the callee **expression** because the reference's
/// `getControlFlowContainer` skips exactly those callables when it decides a
/// read's flow container. Parentheses are skipped: the reference's own IIFE
/// reading takes the callee through `skipParentheses`.
pub(crate) fn immediately_invoked_callable(body: &Body, mut callee: ExprId) -> Option<ExprId> {
    loop {
        match body.exprs.get(callee.index())? {
            Expr::Paren(inner) => callee = *inner,
            Expr::Arrow(callable) | Expr::Function(callable) => {
                return (!callable.is_async).then_some(callee);
            }
            _ => return None,
        }
    }
}

/// Whether `expression` is a call whose interned type is `never`: the one shape
/// the reference's control-flow reading cannot continue past.
fn is_never_returning_call(
    body: &Body,
    expression: ExprId,
    types: &TyInterner,
    expr_ty: &mut dyn FnMut(ExprId) -> Option<TyId>,
) -> bool {
    matches!(body.exprs.get(expression.index()), Some(Expr::Call { .. }))
        && matches!(
            expr_ty(expression),
            Some(ty) if types.with_data(ty, |data| matches!(data, TyData::Never))
        )
}

/// The literal boolean a condition spells, or `None` when it can be either.
///
/// The reference's binder applies a constant condition to an `if` and to every
/// loop, and it reads the condition *without* descending through parentheses
/// (it tests the expression node's own kind). So `if (true)` is specialised
/// while `if ((true))` is not: a parenthesised literal keeps both branches live
/// and the missing-return rule still reports. That asymmetry is measured, not
/// assumed — `function f(): number { if ((true)) { return 1; } }` and
/// `function f(): number { while ((true)) { return 1; } }` are both TS 2366
/// under the 4.9.5 reference, while their unparenthesised spellings are
/// silent.
///
/// A prefix `!` is folded over a literal (`!true` is `false`); every other
/// shape is `None`, which leaves both branches live — the fail-closed
/// direction, since a condition this model cannot read must not suppress a
/// path the reference sees.
pub(crate) fn boolean_condition(body: &Body, condition: ExprId) -> Option<bool> {
    match body.exprs.get(condition.index()) {
        Some(Expr::Lit(Lit::Bool(value))) => Some(*value),
        Some(Expr::Unary {
            op: UnaryOp::Not,
            operand,
        }) => match body.exprs.get(operand.index()) {
            Some(Expr::Lit(Lit::Bool(value))) => Some(!*value),
            _ => None,
        },
        _ => None,
    }
}

/// Whether a loop condition is the literal `true` (through any parentheses), so
/// the loop can only be left through a `break` this model cannot see.
fn literal_true(body: &Body, mut condition: ExprId) -> bool {
    loop {
        match body.exprs.get(condition.index()) {
            Some(Expr::Paren(inner)) => condition = *inner,
            Some(Expr::Lit(Lit::Bool(true))) => return true,
            _ => return false,
        }
    }
}

/// Whether `statement`'s own body — never a nested callable's — contains a
/// reachable `return`, with or without a value.
///
/// The reference splits a reachable end into two diagnostics: with no
/// reachable `return` at all the body "must return a value" (TS 2355), and
/// only when at least one exists but a path still falls out is it "lacks
/// ending return" (TS 2366). Both halves of this bounded stage ask this one
/// fact before reporting, which is what keeps the two codes strictly split: no
/// body ever gets both, and neither borrows the other's code.
///
/// The criterion is the reference's `NodeFlags.HasExplicitReturn`, which the
/// binder sets in `bindReturnOrThrow` for *any* `return` — a bare `return;`
/// included — but only while control flow is reachable. Two consequences are
/// read here, both measured against the 4.9.5 reference:
///
/// * a `return` in a statement position that cannot be entered does not count.
///   The binder only descends into a branch it can reach, so the then-arm of
///   `if (false)` and the body of `while (false)` hold no flag: those bodies
///   are the 2355 half rather than the 2366 half of the family;
/// * a statement after a `return` or `throw` is bound unreachable, so its
///   returns do not count either; the same holds after a loop that cannot be
///   left (`case 1: while (true) {} return 1;` is TS 2355, measured);
/// * a statement after an unreachable one stays unreachable: the sequence fold
///   below never re-opens `reached`, so an intermediate statement
///   (`throw new Error(); const q = 1; return 1;`) cannot resurrect it.
///
/// Everything else — a loop that may run zero times, a `try`'s handlers, a
/// `switch`'s cases — is walked without pruning, which is the fail-closed
/// direction: this predicate only ever *suppresses* a report, so an
/// unread shape must not be read as "no return here".
pub(crate) fn contains_reachable_return(body: &Body, statement: ExprId) -> bool {
    match body.exprs.get(statement.index()) {
        Some(Expr::Return(_)) => true,
        // A statement list is entered at its head and each following statement
        // is reachable only if the ones before it lexically leave; the fold
        // itself is [`statements_contain_reachable_return`].
        Some(Expr::Block(statements)) => statements_contain_reachable_return(body, statements),
        // A literal condition selects the branch that runs; a branch that
        // cannot be entered is not bound, so its `return` does not count.
        Some(Expr::If { cond, branches }) => {
            let live = boolean_condition(body, *cond);
            branches.iter().enumerate().any(|(index, branch)| {
                live.is_none_or(|live| live == (index == 0))
                    && contains_reachable_return(body, *branch)
            })
        }
        Some(Expr::While { cond, body: inner })
            if cond.is_some_and(|cond| boolean_condition(body, cond) == Some(false)) =>
        {
            let _ = inner;
            false
        }
        Some(Expr::For {
            cond: Some(cond),
            body: inner,
            ..
        }) if boolean_condition(body, *cond) == Some(false) => {
            let _ = inner;
            false
        }
        Some(
            Expr::While { body: inner, .. }
            | Expr::DoWhile { body: inner, .. }
            | Expr::For { body: inner, .. }
            | Expr::ForIn { body: inner, .. }
            | Expr::With { body: inner, .. },
        ) => inner.is_some_and(|inner| contains_reachable_return(body, inner)),
        Some(Expr::Try {
            block,
            catch_block,
            finally_block,
            ..
        }) => [*block, *catch_block, *finally_block]
            .into_iter()
            .flatten()
            .any(|inner| contains_reachable_return(body, inner)),
        // Each case body is entered by matching its own guard, so the bodies
        // are read independently -- and with the same statement-sequence fold
        // the block arm uses. A per-statement `any` would count a `return` the
        // case body's own control flow cannot reach (measured: the reference
        // reports TS 2355 for `case 1: throw new Error(); return 1;`).
        Some(Expr::Switch { cases, .. }) => cases
            .iter()
            .any(|case| statements_contain_reachable_return(body, &case.body)),
        Some(Expr::Labeled(inner)) => {
            inner.is_some_and(|inner| contains_reachable_return(body, inner))
        }
        // A nested callable owns its returns, and no other expression can hold
        // a `return` statement.
        _ => false,
    }
}

/// The one statement-sequence reachability fold, shared by a block body and by
/// every `switch` case body: whether the sequence holds a `return` control can
/// reach.
///
/// The sequence is entered at its head, and a statement is reachable only while
/// no earlier statement certainly leaves [`leaves_sequence`]. Reachability is
/// *sticky*: once a statement is unreachable every following one is too, so an
/// intermediate statement after a `throw` — which is not itself a leaver —
/// cannot re-open the walk (the measured case the review asked for:
/// `throw new Error(); const q = 1; return 1;` is TS 2355, so the trailing
/// `return` must not count).
fn statements_contain_reachable_return(body: &Body, statements: &[ExprId]) -> bool {
    let mut reached = true;
    for &statement in statements {
        if reached && contains_reachable_return(body, statement) {
            return true;
        }
        reached = reached && !leaves_sequence(body, statement);
    }
    false
}

/// Whether `statement` lexically prevents the following statements from running.
/// This is the binder's reachability reading for `HasExplicitReturn`, separate
/// from type-dependent flow calls and the narrowing predicate [`terminates`].
/// A `never` call does not erase a subsequent explicit return from that flag.
fn leaves_sequence(body: &Body, statement: ExprId) -> bool {
    match body.exprs.get(statement.index()) {
        Some(Expr::Return(_) | Expr::Throw(_)) => true,
        Some(Expr::Block(statements)) => statements.iter().any(|&item| leaves_sequence(body, item)),
        Some(Expr::If { cond, branches }) => {
            let live = boolean_condition(body, *cond);
            [branches.first().copied(), branches.get(1).copied()]
                .into_iter()
                .enumerate()
                .all(|(index, branch)| {
                    live.is_some_and(|live| live != (index == 0))
                        || branch.is_some_and(|branch| leaves_sequence(body, branch))
                })
        }
        Some(Expr::DoWhile { body: inner, .. }) => {
            is_provably_infinite_loop(body, statement)
                || inner.is_some_and(|inner| leaves_sequence(body, inner))
        }
        Some(Expr::While { .. } | Expr::For { .. }) => is_provably_infinite_loop(body, statement),
        Some(Expr::Try {
            block,
            catch_block,
            finally_block,
            ..
        }) => {
            finally_block.is_some_and(|inner| leaves_sequence(body, inner))
                || (block.is_some_and(|inner| leaves_sequence(body, inner))
                    && catch_block.is_none_or(|inner| leaves_sequence(body, inner)))
        }
        Some(Expr::Labeled(inner)) => inner.is_some_and(|inner| leaves_sequence(body, inner)),
        Some(Expr::Switch { cases, .. }) => {
            cases.iter().any(|case| case.expr.is_none())
                && cases
                    .iter()
                    .all(|case| case.body.iter().any(|&inner| leaves_sequence(body, inner)))
        }
        _ => false,
    }
}

/// Whether `statement` is a loop this bounded model reads as unbreakable:
/// `while (true)`, `for (;;)`, `for (; true;)` and `do … while (true)`.
///
/// A `break` lowers to [`Expr::Empty`] and cannot be seen, so a `while (true)`
/// actually left through one is read as infinite — the same reading, for the
/// same reason, that [`falls_through`] makes for that shape, so the two folds
/// agree about the shape neither can see through.
fn is_provably_infinite_loop(body: &Body, statement: ExprId) -> bool {
    match body.exprs.get(statement.index()) {
        Some(Expr::While {
            cond: Some(cond), ..
        }) => literal_true(body, *cond),
        Some(Expr::For { cond: None, .. }) => true,
        Some(Expr::For {
            cond: Some(cond), ..
        }) => literal_true(body, *cond),
        Some(Expr::DoWhile {
            cond: Some(cond), ..
        }) => literal_true(body, *cond),
        _ => false,
    }
}

/// Whether every statement of a case body or block can reach the end of that
/// body. An empty body falls through (`case A: case B: …`).
fn statements_fall_through(
    body: &Body,
    statements: &[ExprId],
    types: &TyInterner,
    expr_ty: &mut dyn FnMut(ExprId) -> Option<TyId>,
) -> bool {
    statements
        .iter()
        .all(|statement| falls_through(body, *statement, types, expr_ty))
}

/// Whether a `switch` can certainly reach its own end. Two independent proofs:
/// entering a case whose body and every following case body fall through walks
/// out of the switch, or — with no `default` — the guards provably cannot cover
/// the discriminant, so some value matches no case.
fn switch_falls_through(
    body: &Body,
    discriminant: Option<ExprId>,
    cases: &[Case],
    types: &TyInterner,
    expr_ty: &mut dyn FnMut(ExprId) -> Option<TyId>,
) -> bool {
    if cases.is_empty() {
        return true;
    }
    let tails: Vec<bool> = cases
        .iter()
        .map(|case| statements_fall_through(body, &case.body, types, expr_ty))
        .collect();
    // An unguarded (`default`) case whose body does not certainly reach its own
    // end makes every later case unreachable. The `!falls_through` reading is
    // deliberately wider than "certainly leaves": an uncertain body suppresses
    // the later cases rather than claiming they run.
    let blocked_from = cases
        .iter()
        .position(|case| case.expr.is_none())
        .filter(|index| !tails[*index])
        .map(|index| index + 1);
    // The maximal suffix of cases whose bodies all reach their end. Entering
    // its first case (when that case is reachable) never meets a `return` or
    // `throw`, so control leaves the switch.
    let suffix_start = tails
        .iter()
        .rposition(|tail| !*tail)
        .map_or(0, |last_leaving| last_leaving + 1);
    if suffix_start < cases.len() && blocked_from.is_none_or(|blocked| suffix_start < blocked) {
        return true;
    }
    // No `default` and guards that cannot cover the discriminant: an unmatched
    // value falls straight out of the switch.
    cases.iter().all(|case| case.expr.is_some())
        && matches!(
            guard_coverage(body, discriminant, cases, types, expr_ty),
            Coverage::Partial
        )
}

/// How well a bodyless `switch`'s case guards cover its discriminant.
enum Coverage {
    /// Every value of a finite discriminant has a matching guard.
    Full,
    /// At least one discriminant value provably has no guard.
    Partial,
    /// The discriminant or a guard is not a shape this model reads.
    Unknown,
}

/// Classify the guards against the discriminant. Only a finite, enumerable
/// discriminant (a `boolean`, a literal, `null`/`undefined`, or a union of
/// those) can ever be `Full`; a primitive with infinitely many values (`string`,
/// `number`, `bigint`, `symbol`) is always `Partial` whatever the guards are, so
/// their shapes are not even read; every other shape is `Unknown`, which
/// suppresses the report.
fn guard_coverage(
    body: &Body,
    discriminant: Option<ExprId>,
    cases: &[Case],
    types: &TyInterner,
    expr_ty: &mut dyn FnMut(ExprId) -> Option<TyId>,
) -> Coverage {
    let Some(discriminant) = discriminant else {
        return Coverage::Unknown;
    };
    let Some(discriminant) = expr_ty(discriminant) else {
        return Coverage::Unknown;
    };
    let members = match discriminant_members(types, discriminant) {
        Some(Members::Finite(members)) => members,
        // No finite guard list can cover an infinite primitive, so the guards
        // need not be readable (the reference reports here too: a `number`
        // discriminant with a call guard is TS 2366).
        Some(Members::Infinite) => return Coverage::Partial,
        // A `never` discriminant has no value any guard could match, so no
        // guard covers it and control falls out of the switch: the reference
        // reports TS 2366 for `switch (fail()) { case 1: return 2; }` and stays
        // silent once a `default` is written (both measured). The guards are
        // deliberately not read here — the discriminant alone decides.
        None if types.with_data(discriminant, |data| matches!(data, TyData::Never)) => {
            return Coverage::Partial;
        }
        None => return Coverage::Unknown,
    };
    let mut guards = Vec::with_capacity(cases.len());
    for case in cases {
        // A `default` is the caller's other proof; it is never a guard.
        let Some(expression) = case.expr else {
            return Coverage::Unknown;
        };
        let Some(guard) = guard_literal_ty(body, expression, types) else {
            return Coverage::Unknown;
        };
        guards.push(guard);
    }
    let covered = members.iter().all(|member| {
        guards
            .iter()
            .any(|guard| same_literal(types, *member, *guard))
    });
    if covered {
        Coverage::Full
    } else {
        Coverage::Partial
    }
}

/// The value set of a `switch` discriminant, as far as this model enumerates.
enum Members {
    /// The complete, finite set of literal values the discriminant can hold.
    Finite(Vec<TyId>),
    /// A primitive with more values than any finite guard list.
    Infinite,
}

/// The finite value set of `ty`, `Infinite` for a primitive no literal list can
/// cover, or `None` for a shape this model does not enumerate.
fn discriminant_members(types: &TyInterner, ty: TyId) -> Option<Members> {
    if let Some(members) = types.with_data(ty, |data| match data {
        TyData::Union(members) => Some(members.clone()),
        _ => None,
    }) {
        let mut out = Vec::with_capacity(members.len());
        for member in members {
            match discriminant_members(types, member)? {
                Members::Finite(list) => out.extend(list),
                Members::Infinite => return Some(Members::Infinite),
            }
        }
        return Some(Members::Finite(out));
    }
    // Classify under the arena borrow, then intern the `true`/`false` pair
    // outside it (interning inside `with_data` would re-enter the arena).
    let kind = types.with_data(ty, |data| match data {
        TyData::Boolean => 1u8,
        TyData::StringLiteral(_)
        | TyData::NumberLiteral(_)
        | TyData::BoolLiteral(_)
        | TyData::BigIntLiteral(_)
        | TyData::Null
        | TyData::Undefined
        | TyData::Void => 2,
        TyData::String | TyData::Number | TyData::BigInt | TyData::Symbol => 3,
        _ => 0,
    });
    match kind {
        1 => Some(Members::Finite(vec![
            types.bool_literal(true),
            types.bool_literal(false),
        ])),
        2 => Some(Members::Finite(vec![ty])),
        3 => Some(Members::Infinite),
        _ => None,
    }
}

/// The interned type of a `case` guard when it is a literal (`'a'`, `1`, `true`,
/// `null`, `undefined`), or `None` for every other guard shape.
fn guard_literal_ty(body: &Body, expression: ExprId, types: &TyInterner) -> Option<TyId> {
    match body.exprs.get(expression.index())? {
        Expr::Paren(inner) => guard_literal_ty(body, *inner, types),
        Expr::Lit(Lit::Null) => Some(types.null()),
        Expr::Lit(Lit::Undefined) => Some(types.undefined()),
        Expr::Lit(_) => literal_ty(body, expression, types),
        _ => None,
    }
}

/// Whether two enumerated members are the same literal value, through the
/// shared rule in [`crate::analysis::ty::same_literal_data`] — the same
/// predicate the narrowing filter applies to a negative literal fact, so a new
/// literal constructor cannot be taught to one consumer and not the other.
fn same_literal(types: &TyInterner, a: TyId, b: TyId) -> bool {
    types.with_data2(a, b, same_literal_data)
}

/// Whether `statement` definitely leaves its enclosing body on every path.
pub fn terminates(body: &Body, statement: ExprId) -> bool {
    match body.exprs.get(statement.index()) {
        Some(Expr::Return(_) | Expr::Throw(_)) => true,
        Some(Expr::Block(statements)) => statements
            .last()
            .is_some_and(|statement| terminates(body, *statement)),
        Some(Expr::If { branches, .. }) => {
            branches.len() >= 2 && branches.iter().all(|branch| terminates(body, *branch))
        }
        Some(Expr::Labeled(inner)) => inner.is_some_and(|inner| terminates(body, inner)),
        Some(Expr::Switch { cases, .. }) => {
            !cases.is_empty()
                && cases.iter().any(|case| case.expr.is_none())
                && cases.iter().all(|case| {
                    case.body
                        .last()
                        .is_some_and(|statement| terminates(body, *statement))
                })
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::body::BodyMap;
    use crate::analysis::query::LoweredFile;
    use crate::syntax::{ParseConfig, parse_with_config};

    /// The first lowered `if`/`switch` condition of `source`, so the tests read
    /// the same HIR the pipeline does.
    fn body_of(source: &str) -> (BodyMap, ExprId) {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let lowered = LoweredFile::lower(&parsed);
        let map = BodyMap::lower_from(&parsed, &lowered);
        let cond = map
            .defs()
            .iter()
            .flat_map(|def| def.body.exprs.iter())
            .find_map(|expr| match expr {
                Expr::If { cond, .. } => Some(*cond),
                _ => None,
            })
            .expect("an if condition");
        (map, cond)
    }

    fn fact_of(source: &str, truthy: bool) -> Option<Fact> {
        let (map, cond) = body_of(source);
        let body = &map.defs()[0].body;
        let types = TyInterner::new();
        let mut resolve = |_name: &str| types.unknown();
        condition_fact(body, cond, truthy, &types, &mut resolve)
    }

    #[test]
    fn typeof_and_truthiness_extract() {
        assert!(matches!(
            fact_of(
                "function f(v: string | number) { if (typeof v === 'string') {} }",
                true
            ),
            Some(Fact::Atom(Atom::TypeofEq(_, TypeofKind::String)))
        ));
        assert!(matches!(
            fact_of("function f(v: string) { if (v) {} }", true),
            Some(Fact::Atom(Atom::Truthy(_)))
        ));
        assert!(matches!(
            fact_of("function f(v?: string) { if (!v) {} }", true),
            Some(Fact::Atom(Atom::Falsy(_)))
        ));
    }

    #[test]
    fn a_disjunction_is_deliberately_unsupported() {
        assert_eq!(
            fact_of(
                "function f(a: string | number, b: string | number) { if (a || b) {} }",
                true
            ),
            None
        );
    }

    #[test]
    fn conjunction_and_negation_push_down() {
        let fact = fact_of(
            "function f(a?: string, b?: string) { if (a && !b) {} }",
            true,
        )
        .expect("a conjunction of two facts");
        let Fact::And(items) = fact else {
            panic!("expected And, got {fact:?}");
        };
        assert_eq!(items.len(), 2);
        assert!(matches!(&items[0], Fact::Atom(Atom::Truthy(_))));
        assert!(matches!(&items[1], Fact::Atom(Atom::Falsy(_))));
    }

    #[test]
    fn terminates_reads_return_throw_and_total_ifs() {
        let source = "function f(v: number) { if (v > 0) { return 1; } return 2; }";
        let (map, _) = body_of(source);
        let body = &map.defs()[0].body;
        let block = body.root_expr.expect("function body");
        assert!(terminates(body, block));
    }

    /// The function body's root of the first lowered def.
    fn root_of(source: &str) -> (BodyMap, ExprId) {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let lowered = LoweredFile::lower(&parsed);
        let map = BodyMap::lower_from(&parsed, &lowered);
        let root = map.defs()[0].body.root_expr.expect("a body root");
        (map, root)
    }

    /// `falls_through` with no expression types: `never` statements and every
    /// `switch` coverage stay unknown, which is the fail-closed reading.
    fn falls(source: &str) -> bool {
        let (map, root) = root_of(source);
        let body = &map.defs()[0].body;
        let types = TyInterner::new();
        let mut expr_ty = |_id: ExprId| None;
        falls_through(body, root, &types, &mut expr_ty)
    }

    /// Whether the first def's own body contains a reachable `return`.
    fn has_reachable_return(source: &str) -> bool {
        let (map, root) = root_of(source);
        contains_reachable_return(&map.defs()[0].body, root)
    }

    #[test]
    fn falls_through_proves_an_if_chain_that_misses_a_path() {
        assert!(falls(
            "function f(v: number): number { if (v > 0) { return 1; } }"
        ));
        assert!(falls(
            "function f(v: number): string { if (v > 0) { return 'p'; } else if (v < 0) { return 'n'; } }"
        ));
        // An empty body falls through; a full if/else and a bare return do not.
        assert!(falls("function f(v: number): number { }"));
        assert!(!falls(
            "function f(v: number): number { if (v > 0) { return 1; } else { return 2; } }"
        ));
        assert!(!falls("function f(v: number): number { return v; }"));
        assert!(!falls(
            "function f(v: number): number { throw new Error('x'); }"
        ));
    }

    #[test]
    fn falls_through_reads_loops_that_may_not_run_and_rejects_infinite_ones() {
        // A loop whose condition is not a literal `true` may run zero times, so
        // the end of the function is reachable (the reference reports TS 2366).
        assert!(falls(
            "function f(v: number): number { while (v > 0) { return 1; } }"
        ));
        assert!(falls(
            "function f(xs: number[]): number { for (const x of xs) { return x; } }"
        ));
        assert!(falls(
            "function f(v: number): number { for (let i = 0; i < v; i = i + 1) { return 1; } }"
        ));
        // A provably infinite loop leaves no reachable end. A `break` is
        // lowered to `Empty` and cannot be seen, so `while (true)` stays
        // suppressed even when it would break out.
        assert!(!falls(
            "function f(): number { while (true) { return 1; } }"
        ));
        assert!(!falls("function f(): number { for (;;) { return 1; } }"));
        assert!(!falls(
            "function f(): number { for (; true; ) { return 1; } }"
        ));
        // A `do…while` runs its body at least once.
        assert!(!falls(
            "function f(v: number): number { do { return 1; } while (v > 0); }"
        ));
        assert!(falls(
            "function f(v: number): number { do { if (v > 0) { return 1; } } while (v > 0); }"
        ));
    }

    #[test]
    fn falls_through_reads_try_completions() {
        // A handler that reaches its end leaves the `try`.
        assert!(falls(
            "function f(): number { try { return 1; } catch { } }"
        ));
        // Both arms leave: the `try` does not fall out.
        assert!(!falls(
            "function f(): number { try { return 1; } catch { return 2; } }"
        ));
        // A `finally` that always leaves overrides a completing block.
        assert!(!falls(
            "function f(): number { try { } finally { return 1; } }"
        ));
        // An escaping exception is not a fall-through.
        assert!(!falls(
            "function f(): number { try { throw new Error('x'); } finally { } }"
        ));
    }

    #[test]
    fn contains_reachable_return_counts_bare_returns_and_ignores_dead_and_nested_ones() {
        // A `return` with a value or without one both count: the reference's
        // decision is `HasExplicitReturn`, not "returns a value".
        assert!(has_reachable_return(
            "function f(c: boolean): number { if (c) { return 1; } }"
        ));
        assert!(has_reachable_return(
            "function f(c: boolean): number { if (c) { return; } }"
        ));
        assert!(has_reachable_return("function f(): number { return; }"));
        assert!(!has_reachable_return("function f(): number { }"));
        assert!(!has_reachable_return(
            "function f(): number { const g = (): number => { return 1; }; }"
        ));
        assert!(!has_reachable_return(
            "function f(): number { function g(): number { return 1; } }"
        ));
        assert!(!has_reachable_return(
            "function f(): number { throw new Error('x'); }"
        ));
        // A `return` no control path can take does not count (the reference
        // reports TS 2355 for both of these, never 2366).
        assert!(!has_reachable_return(
            "function f(): number { while (false) { return 1; } }"
        ));
        assert!(!has_reachable_return(
            "function f(): number { if (false) { return 1; } }"
        ));
        // A statement after a leaving statement is unreachable too.
        assert!(has_reachable_return(
            "function f(c: boolean): number { return 1; return; }"
        ));
        assert!(!has_reachable_return(
            "function f(c: boolean): number { throw new Error('x'); const y = (): number => { return 1; }; }"
        ));
    }

    #[test]
    fn falls_through_keeps_a_total_switch_silent() {
        // Every case leaves and a `default` matches: the switch does not fall
        // out.
        assert!(!falls(
            "function f(v: number): number { switch (v) { case 1: return 1; default: return 2; } }"
        ));
        // A case body that reaches its end (`;` or a lowered `break`) does.
        assert!(falls(
            "function f(v: number): number { switch (v) { case 1: ; } }"
        ));
    }

    /// The `switch` the first def's body lowers, so a test can read the
    /// `Case` list the shared lowering produced.
    fn cases_of(source: &str) -> Vec<Case> {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let lowered = LoweredFile::lower(&parsed);
        let map = BodyMap::lower_from(&parsed, &lowered);
        map.defs()
            .iter()
            .flat_map(|def| def.body.exprs.iter())
            .find_map(|expr| match expr {
                Expr::Switch { cases, .. } => Some(cases.clone()),
                _ => None,
            })
            .expect("a lowered switch")
    }

    #[test]
    fn a_default_clause_lowers_without_a_guard_and_keeps_all_its_statements() {
        // `default:` has no guard, so its first statement must not be read as
        // one. Before the fix `default: fail();` lowered the call as the guard
        // of an empty `default`, which both lost the statement and let the
        // missing-return rule see an empty traversable body (TS 2366, wrong:
        // the reference is silent because `fail()` is `never`).
        let cases = cases_of(
            "function fail(): never { throw new Error(); }\nfunction f(v: number): number { switch (v) { case 1: return 1; default: fail(); } }",
        );
        assert_eq!(cases.len(), 2);
        assert!(cases[0].expr.is_some(), "a `case` keeps its guard");
        assert_eq!(cases[1].expr, None, "`default` has no guard");
        assert_eq!(cases[1].body.len(), 1, "the bare call is the body");
        assert!(matches!(
            map_expr(
                "function fail(): never { throw new Error(); }\nfunction f(v: number): number { switch (v) { case 1: return 1; default: fail(); } }",
                cases[1].body[0]
            ),
            Some(Expr::Call { .. })
        ));
        // The block spelling already lowered correctly and must stay so.
        let block = cases_of(
            "function fail(): never { throw new Error(); }\nfunction f(v: number): number { switch (v) { case 1: return 1; default: { fail(); } } }",
        );
        assert_eq!(block[1].expr, None);
        assert_eq!(block[1].body.len(), 1);
        assert!(matches!(
            map_expr(
                "function fail(): never { throw new Error(); }\nfunction f(v: number): number { switch (v) { case 1: return 1; default: { fail(); } } }",
                block[1].body[0]
            ),
            Some(Expr::Block(_))
        ));
    }

    #[test]
    fn a_case_clause_keeps_a_call_guard_and_its_own_body() {
        // The guard fix must not disturb a real `case`: the call stays the
        // guard and does not leak into the body.
        let source = "function g(): number { return 1; }\nfunction f(v: number): number { switch (v) { case 1: return 1; case g(): return 2; } }";
        let cases = cases_of(source);
        assert_eq!(cases.len(), 2);
        assert!(matches!(
            map_expr(source, cases[1].expr.expect("guard")),
            Some(Expr::Call { .. })
        ));
        assert_eq!(cases[1].body.len(), 1);
        assert!(matches!(
            map_expr(source, cases[1].body[0]),
            Some(Expr::Return(_))
        ));
    }

    /// The lowered expression at `id`, read from the def that owns it.
    fn map_expr(source: &str, id: ExprId) -> Option<Expr> {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let lowered = LoweredFile::lower(&parsed);
        let map = BodyMap::lower_from(&parsed, &lowered);
        map.defs()
            .iter()
            .find_map(|def| def.body.exprs.get(id.index()).cloned())
    }

    /// The sequence fold never re-opens reachability after an unreachable
    /// statement, and a loop that cannot be left ends it. Every expectation is
    /// tied to a reference answer: TS 2355 for the silent shapes and TS 2366
    /// for the positive one.
    #[test]
    fn contains_reachable_return_never_reopens_after_an_unreachable_statement() {
        // `throw` leaves; the `const` in between is unreachable and must not
        // re-open the walk for the following `return` (review measured the
        // reference as TS 2355 here, so the `return` must not count).
        assert!(!has_reachable_return(
            "function f(v: number): number { switch (v) { case 1: { throw new Error(); const q = 1; return 1; } } }"
        ));
        assert!(!has_reachable_return(
            "function f(v: number): number { switch (v) { case 1: { throw new Error(); return; } } }"
        ));
        // A loop that cannot be left ends the walk the same way.
        assert!(!has_reachable_return(
            "function f(v: number): number { switch (v) { case 1: { while (true) {} return 1; } } }"
        ));
        assert!(!has_reachable_return(
            "function f(): number { for (;;) {} return 1; }"
        ));
        // A `return` before the leaver still counts, and a case body entered by
        // its own guard keeps its own return.
        assert!(has_reachable_return(
            "function f(v: number): number { switch (v) { case 1: { return 1; return 2; } } }"
        ));
        assert!(has_reachable_return(
            "function f(v: number): number { switch (v) { case 1: throw new Error(); case 2: return 2; } }"
        ));
    }

    /// A `never`-returning call is not a sequence leaver: the reference's
    /// `HasExplicitReturn` is a binder flag that only tracks lexical
    /// reachability, so the call's own effect is read by [`falls_through`] and
    /// must not remove a later `return` from this fold.
    #[test]
    fn a_never_call_is_not_a_sequence_leaver() {
        assert!(has_reachable_return(
            "function f(v: number): number { switch (v) { case 1: { fail(); return 1; } } }"
        ));
    }

    #[test]
    fn a_boolean_literal_condition_is_read_without_unwrapping_parentheses() {
        // The reference specialises `if (true)` / `if (false)` and folds a
        // prefix `!`, but it does *not* descend through parentheses, so a
        // parenthesised literal stays unknown. Every expectation below is
        // measured against the 4.9.5 reference.
        assert_eq!(
            boolean_condition_of("function f(v: number): number { if (true) { return 1; } }"),
            Some(true)
        );
        assert_eq!(
            boolean_condition_of("function f(v: number): number { if (false) { return 1; } }"),
            Some(false)
        );
        assert_eq!(
            boolean_condition_of("function f(v: number): number { if (!true) { return 1; } }"),
            Some(false)
        );
        assert_eq!(
            boolean_condition_of("function f(v: number): number { if (!false) { return 1; } }"),
            Some(true)
        );
        assert_eq!(
            boolean_condition_of("function f(v: number): number { if ((true)) { return 1; } }"),
            None
        );
        assert_eq!(
            boolean_condition_of("function f(v: number): number { if (((true))) { return 1; } }"),
            None
        );
        assert_eq!(
            boolean_condition_of("function f(v: number): number { if (v) { return 1; } }"),
            None
        );
    }

    /// The lowered condition of the first `if` in `source`.
    fn boolean_condition_of(source: &str) -> Option<bool> {
        let (map, _) = root_of(source);
        let body = &map.defs()[0].body;
        let cond = body
            .exprs
            .iter()
            .find_map(|expr| match expr {
                Expr::If { cond, .. } => Some(*cond),
                _ => None,
            })
            .expect("an if condition");
        boolean_condition(body, cond)
    }

    #[test]
    fn an_if_with_a_literal_condition_prunes_the_arm_it_rules_out() {
        // `if (true)` with no `else`: the false path is not a path, so the end
        // of the body is unreachable and the reference stays silent.
        assert!(!falls(
            "function f(v: number): number { if (true) { return 1; } }"
        ));
        assert!(!falls(
            "function f(v: number): number { if (true) { return 1; } else { } }"
        ));
        assert!(!falls(
            "function f(v: number): number { if (false) { } else { return 1; } }"
        ));
        // A parenthesised literal is not specialised by the reference, so both
        // arms stay live and the end is reachable (TS 2366).
        assert!(falls(
            "function f(v: number): number { if ((true)) { return 1; } }"
        ));
        assert!(falls(
            "function f(v: number): number { if (((true))) { return 1; } }"
        ));
        assert!(falls(
            "function f(v: number): number { if ((false)) { } else { return 1; } }"
        ));
        // A condition the model cannot read keeps both arms live.
        assert!(falls(
            "function f(v: number): number { if (v) { return 1; } }"
        ));
        // A literal condition still reaches the end when its live arm does.
        assert!(falls("function f(v: number): number { if (true) { } }"));
        assert!(falls(
            "function f(v: number): number { if (false) { return 1; } }"
        ));
        // A caller-supplied `else` that leaves is not a fall-through either.
        assert!(!falls(
            "function f(v: number): number { if (false) { return 1; } else { return 2; } }"
        ));
    }
}
