//! The nullish member-access rule.
//!
//! A property access on a receiver whose *narrowed* type still admits `null` or
//! `undefined` is reported on the receiver:
//!
//! ```text
//! function f(v: string | null): number { return v.length; }
//!                                    18047 [46,47) 'v' is possibly 'null'.
//! function f(v?: string): number { return v.length; }
//!                                    18048 [40,41) 'v' is possibly 'undefined'.
//! interface B { v?: string; }
//! function f(b: B): number { return b.v.length; }
//!                                    18048 [62,65) 'b.v' is possibly 'undefined'.
//! ```
//!
//! # The reference's own split
//!
//! The reference anchors on the receiver expression and takes its message from
//! `isEntityNameExpression`: an entity-name receiver (a name, or a property
//! access whose own receiver is an entity name) prints its **own source text**
//! (`'v'`, `'b.v'`) and picks 18047/18048/18049 by which nullish member the
//! type admits. Every other receiver takes the `Object is possibly …` family
//! (2531/2532/2533). This rule implements the entity-name half only;
//! `this.v`, `xs[0]`, `(v)`, `b['v']`, a call result and a `as`/`!` expression
//! stay silent and are registered in the module coverage list.
//!
//! # Silence is the default
//!
//! Every shape this stage cannot decide fails closed to silence:
//!
//! * an **optional** access (`v?.length`) or an optional link in the receiver
//!   path (`b?.v.length`) — the reference's optional chain absorbs the nullish
//!   case;
//! * a receiver whose **binding was reassigned** in this body
//!   ([`InferenceResult::reassigned_reads`]): the read keeps the declared type
//!   because this rule does not consume the assigned result type,
//!   and the reference is silent there (`v = 'x'; v.length` silent,
//!   `v = undefined; v.length` reports — the two are indistinguishable here);
//! * a **member-path** receiver in a body that writes a member or element
//!   ([`InferenceResult::member_writes`]), for the same reason one level out;
//! * an `unknown`/`any` receiver (the reference's 18046/2571, not this rule);
//! * a receiver the model never typed, and a type that is not a union of
//!   possibly-nullish members.
//!
//! A receiver whose narrowed type is exactly `null`/`undefined` is not special:
//! a binding annotated `null` reports 18047 like one annotated `string | null`,
//! and the literal receiver (`null.length`) is not an entity name.
//!
//! # Where the type comes from
//!
//! The receiver's type is the **flow-narrowed** one ([`Context::expr_ty`] of
//! the receiver expression), which is what keeps every guarded shape silent:
//!
//! * a **name** read is narrowed by the flow overrides, and an optional
//!   parameter's base type carries the `undefined` its annotation does not
//!   spell (`Frame::optional_params`), so `if (v) { return v.length; }` narrows
//!   to `string` exactly as the reference does; a parameter with an initializer
//!   has had `undefined` removed by its default. A read past a **callable
//!   barrier** reads the enclosing decision through
//!   [`InferenceResult::enclosing_narrowed_reads`];
//! * a **member path** (`b.v`, `b.c.v`) is a flow subject in its own right: the
//!   shared control-flow reader builds facts about the path's own text and
//!   `ty::narrowing` decides them, so `if (b.v) …`, `!b.v`,
//!   `typeof b.v === 'string'`, `b.v !== undefined`, `b.v == null` and
//!   `b.v === 'a'` all refine the read. The member type itself comes from the
//!   file's member surface
//!   ([`BodyMap::type_member_ref`](crate::analysis::body::BodyMap::type_member_ref)),
//!   the same fact the editor's member read consumes.
//!
//! A `switch` is the same two readers over its case guards: its `default`
//! reaches exactly the values that matched no guard, so its fact is the
//! conjunction of the negated **readable** guards, wherever the `default` sits.
//! A **shared** body (`case 'a': case 'b': …`) takes the **union** of its
//! entries' conditions, but only while every guard on the chain is readable. A
//! `default`-less switch whose every case body leaves applies the negation to
//! the code after the switch. All of it is conservative: a body that can fall
//! out of the switch, or ends in a `break`/`continue` the lowering cannot see,
//! declines the narrowing rather than guessing.
//!
//! The two callable spellings fall on either side of the **barrier**, like the
//! reference's answers: a **deferred** closure (`const g = () => b.v.length`)
//! does not keep the enclosing refinement for a member path and reports 18048,
//! while a name read inside it *is* narrowed. An **immediately-invoked**
//! callable (`(() => b.v.length)()`) keeps the refinement in both forms.

use crate::analysis::body::{Expr, ExprId};
use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::text::TextRange;

use super::super::{TyData, TyId};
use super::Context;

impl Context<'_> {
    /// Report TS 18047/18048/18049 for `id`, a member access at `object` whose
    /// receiver is an entity name and whose narrowed type admits `null` and/or
    /// `undefined`.
    ///
    /// Called from the body walk for every lowered
    /// [`crate::analysis::body::Expr::Member`]. Nothing here reads the
    /// filesystem, the provider or the module graph: the receiver's interned
    /// type, its range and the file's own text are all the stage already holds
    /// (roadmap `R1-NO-QUERY-IO`).
    pub(super) fn check_member_nullish(
        &self,
        index: usize,
        id: ExprId,
        object: ExprId,
        name: Option<&str>,
        optional: bool,
        out: &mut Vec<Diagnostic>,
    ) {
        if optional {
            return;
        }
        // A computed member (`x[y]`) lowers to `Expr::Element`, and an access
        // whose name the lowering did not carry has no faithful receiver text.
        let Some(member) = name else {
            return;
        };
        let Some(root) = self.entity_name_root(index, object) else {
            return;
        };
        // The receiver's range is recovered from the **access**'s range minus
        // the `.` and the member token: the source map's entry for a member
        // receiver points at the chain's root name rather than the whole
        // receiver (`x.v.length`'s receiver `x.v` maps to `x`), while the
        // access's own range is the one the TS 2339 rule already anchors by.
        let Some(access) = self.expr_range(index, id) else {
            return;
        };
        let (start, end) = (u32::from(access.start()), u32::from(access.end()));
        let Some(receiver_end) = (end as usize).checked_sub(member.len() + 1) else {
            return;
        };
        if receiver_end <= start as usize || receiver_end > end as usize {
            return;
        }
        let range = TextRange::new(start.into(), (receiver_end as u32).into());
        let result = &self.results[index];
        if result
            .reassigned_reads
            .get(root.index())
            .copied()
            .unwrap_or(false)
        {
            return;
        }
        // A member-path receiver is typed from the declaration alone, so a body
        // that writes any member or element cannot be trusted here.
        if root != object && result.member_writes {
            return;
        }
        let Some(receiver) = self.expr_ty(index, object) else {
            return;
        };
        let (null, undefined) = self.admits_nullish(receiver);
        // The visible type is this stage's answer — unless an **enclosing** fact
        // narrowed the binding past a callable barrier, which the flow model
        // stops at. The reference keeps that refinement inside a deferred
        // closure for a name read (`if (v) { const g = () => v.length; }` is
        // silent) while a member-path read there is *not* narrowed
        // (`if (b.v) { const g = () => b.v.length; }` is its 18048, measured), so
        // the crossing answer exists for names alone and reading it is the
        // fail-closed direction.
        let (null, undefined) = if null || undefined {
            self.results[index]
                .enclosing_narrowed_reads
                .get(object.index())
                .copied()
                .flatten()
                .map_or((null, undefined), |enclosing| {
                    self.admits_nullish(enclosing)
                })
        } else {
            (null, undefined)
        };
        if !null && !undefined {
            return;
        }
        // Faithful spelling or nothing: `entityNameToString` prints the path the
        // source wrote, and a slice that is not exactly such a path (whitespace,
        // comments, an unreadable segment) is refused rather than reported.
        let Some(name) = self.entity_name_text(index, object, range) else {
            return;
        };
        let (code, spelled) = match (null, undefined) {
            (true, false) => (DiagnosticCode::TypePossiblyNull, "null"),
            (false, true) => (DiagnosticCode::TypePossiblyUndefined, "undefined"),
            _ => (
                DiagnosticCode::TypePossiblyNullOrUndefined,
                "null' or 'undefined",
            ),
        };
        out.push(Diagnostic::new(
            code,
            Severity::Error,
            range,
            format!("'{name}' is possibly '{spelled}'."),
        ));
    }

    /// The receiver as an **entity name**: its own range and the name read at
    /// its root. `None` for every other shape — an optional link, a `this`
    /// root, an element access, a call, a parenthesized receiver — which is
    /// exactly [`isEntityNameExpression`]'s refusal, and the reason those shapes
    /// are listed as this rule's boundary in the module docs.
    fn entity_name_root(&self, index: usize, id: ExprId) -> Option<ExprId> {
        match self.expr(index, id)? {
            Expr::Name(_) => Some(id),
            Expr::Member {
                object,
                name: Some(_),
                optional: false,
            } => self.entity_name_root(index, *object),
            _ => None,
        }
    }

    /// The entity name's source text, when the slice really is the path the
    /// reference's `entityNameToString` would print: dot-separated identifier
    /// segments with nothing else between them.
    fn entity_name_text(&self, index: usize, id: ExprId, range: TextRange) -> Option<String> {
        let start = u32::from(range.start()) as usize;
        let end = u32::from(range.end()) as usize;
        let text = self.source.get(start..end)?;
        let segments: Vec<&str> = text.split('.').collect();
        let readable = !text.is_empty()
            && segments.iter().all(|segment| {
                !segment.is_empty()
                    && segment
                        .chars()
                        .all(|c| c == '_' || c == '$' || c.is_alphanumeric())
            });
        if !readable {
            return None;
        }
        // The path must be the access's own chain: every segment after the first
        // is a member this walk can read, so the text and the HIR agree.
        let mut links = 0usize;
        let mut cursor = id;
        while let Some(Expr::Member { object, .. }) = self.expr(index, cursor) {
            links += 1;
            cursor = *object;
        }
        (links + 1 == segments.len()).then(|| text.to_string())
    }

    /// Which nullish members the type admits, as `(null, undefined)`. Only a
    /// union is decomposed: an intersection, a named reference and every
    /// unmodelled shape answer `(false, false)` — silence — because the
    /// reference's answer for them was not measured against the pinned
    /// compiler.
    fn admits_nullish(&self, ty: TyId) -> (bool, bool) {
        if let Some(members) = self.types.with_data(ty, |data| match data {
            TyData::Union(members) => Some(members.clone()),
            _ => None,
        }) {
            let mut null = false;
            let mut undefined = false;
            for member in members {
                let (member_null, member_undefined) = self.admits_nullish(member);
                null |= member_null;
                undefined |= member_undefined;
            }
            return (null, undefined);
        }
        self.types.with_data(ty, |data| match data {
            TyData::Null => (true, false),
            TyData::Undefined => (false, true),
            _ => (false, false),
        })
    }
}
