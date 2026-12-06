//! Message rendering for [`super::type_diagnostics`].

use std::cell::Cell;

use super::*;
use crate::analysis::ty::assignability::{
    is_assignable, required_parameter_count, rest_element_type,
};
use crate::analysis::ty::{Candidate, CandidateShape, OverloadBudget, first_mismatch};

/// Maximum number of type nodes one rendered message may visit.
///
/// [`MAX_RENDER_DEPTH`] alone does not bound the work: interned types form a
/// DAG, so a diamond shares one large subtree between many parents and a
/// depth-only cap permits a node count exponential in the depth. The budget
/// is per message (a fresh one per public entry) so exhausting it suppresses
/// one message rather than every later one; past it the renderer answers
/// `None`, which the callers already read as "suppress the report".
const MAX_RENDER_NODES: usize = 100_000;

/// One message's render budget.
struct RenderBudget {
    remaining: Cell<usize>,
}

impl RenderBudget {
    fn new() -> Self {
        Self {
            remaining: Cell::new(MAX_RENDER_NODES),
        }
    }

    /// Spend one node; `false` once the budget is exhausted.
    fn charge(&self) -> bool {
        let remaining = self.remaining.get();
        if remaining == 0 {
            return false;
        }
        self.remaining.set(remaining - 1);
        true
    }
}

impl Context<'_> {
    /// The relation message for a value that does not fit its target.
    ///
    /// # Union source rendering
    ///
    /// `source_annotation` is the declaration the read spelled, when the read
    /// still observes its binding's declared type (see
    /// [`Context::read_declaration`]).
    ///
    /// # Known limit: a union source
    ///
    /// The two union clauses below are **bounded approximations**, not the
    /// reference's law, and no caller may treat them as one. Measured against
    /// DevEco 26.0.0.851 / TypeScript 4.9.5 (`ace-server`, sha256
    /// `a5edb97fa194adb6a0cb4dd45ec924371c98982e051303c580dec3721169d514`):
    ///
    /// * the reference prints a union's members in its own internal order,
    ///   which is *not* the written order — `v: null | string` prints
    ///   `string | null` and `v: number | string | null` prints
    ///   `string | number | null` (`render_source` prints the written order
    ///   when the read carries its declaration, and the interned canonical
    ///   order — sorted by the TypeFlags approximation
    ///   ([`union_member_sort_key`]) — otherwise; the fixture this stage was
    ///   pinned on,
    ///   `flow-compare-no-overlap`, matches because its declaration order
    ///   happens to coincide);
    /// * the reference prints the member clause for a union with several
    ///   failing members too, naming one by a selection rule this stage has not
    ///   reproduced (`v: string | number | undefined` against `string` names
    ///   `undefined`, while `v: string | number | boolean` names `number`), so
    ///   `union_member_clause` declines to guess whenever more than one member
    ///   fails and leaves the single-line message.
    ///
    /// Neither limit can invent a relation the reference does not report; both
    /// only change how a union source already being reported is spelled, or
    /// drop the clause. The follow-up issue tracking them is linked from the
    /// pull request.
    pub(super) fn not_assignable_message(
        &self,
        source: TyId,
        target: Expected,
        source_annotation: Option<Annotation>,
        source_names: Option<&[Box<str>]>,
    ) -> Option<String> {
        if self.is_recovery(source) {
            return None;
        }
        // A function signature with parameters has no canonical rendering (the
        // type core erases parameter names). The fallback spells it from the
        // relation's own `FunctionSig` plus the declaration's parameter names,
        // or a positional description when a name is not provable. It is a
        // last resort so every existing message path keeps its rendering.
        let source_text = match self.render_source(source, target, source_annotation) {
            Some(text) => text,
            None => self.signature_source_text(source, target.ty, source_names)?,
        };
        let target_text = match self.render_target(target) {
            Some(text) => text,
            None => self.signature_target_text(target)?,
        };
        let mut message =
            format!("Type '{source_text}' is not assignable to type '{target_text}'.");
        if let Some(second) = self.union_member_clause(source, target.ty, &target_text) {
            message.push_str("\n  ");
            message.push_str(&second);
        }
        Some(message)
    }

    /// [`Self::not_assignable_message`] for a relation whose source is the
    /// expression `expr`: the declared parameter names of an inline callable
    /// travel with it so a function-signature mismatch can be spelled.
    pub(super) fn relation_message(
        &self,
        index: usize,
        expr: ExprId,
        source: TyId,
        target: Expected,
        source_annotation: Option<Annotation>,
    ) -> Option<String> {
        let names = self.source_signature_names(index, expr, source);
        self.not_assignable_message(source, target, source_annotation, names.as_deref())
    }

    /// The declared parameter names of the function value `expr` holds, when
    /// the expression is an inline callable (parentheses followed) or a read
    /// whose declaration proves them.
    ///
    /// This is declaration-side presentation, resolved per occurrence exactly
    /// like [`crate::analysis::TypeAnalysis`]'s signature view: keying names by
    /// a structural [`TyId`] would leak one declaration's names into another
    /// same-shaped one. A read of an **annotated** binding uses the
    /// annotation's names even when the initializer spells different ones; an
    /// unannotated same-body binding may use its initializer; a reassigned or
    /// otherwise unprovable read gets no names, which the renderer turns into
    /// positional descriptions. A destructuring binding contributes an empty
    /// slot for the same reason.
    fn source_signature_names(
        &self,
        index: usize,
        expr: ExprId,
        source: TyId,
    ) -> Option<Vec<Box<str>>> {
        match self.expr(index, expr)? {
            Expr::Arrow(callable) | Expr::Function(callable) => {
                Some(self.callable_param_names(index, &callable.params))
            }
            Expr::Paren(inner) => self.source_signature_names(index, *inner, source),
            Expr::Name(_) => {
                // The relation's source is the binding's declared type when
                // it wrote an annotation (a read's flow type is narrowed from
                // that declaration), so the annotation owns the spelling.
                let pattern = self.results[index]
                    .declared_reads
                    .get(expr.index())
                    .copied()
                    .flatten();
                if let Some(pattern) = pattern
                    && matches!(
                        self.def(index).body.patterns.get(pattern.index()),
                        Some(Pat::Bind { ty: Some(_), .. })
                    )
                {
                    return Some(self.declared_read_names(index, pattern, source));
                }
                // An unannotated binding proves names only through its
                // same-body initializer; a reassigned binding's read is the
                // assigned type, not that initializer.
                if self.reassigned_read(index, expr) {
                    return None;
                }
                let initializer = *self.results[index].origins.get(&expr)?;
                self.source_signature_names(index, initializer, source)
            }
            _ => None,
        }
    }

    /// The names of the function type `source` this annotation declares, when
    /// `type_ref` still denotes exactly `source` and carries an aligned name
    /// list. Empty otherwise, which makes the renderer use positional
    /// descriptions instead of another declaration's names.
    fn declared_read_names(&self, index: usize, pattern: PatId, source: TyId) -> Vec<Box<str>> {
        let Some(Pat::Bind {
            ty: Some(type_ref), ..
        }) = self.def(index).body.patterns.get(pattern.index())
        else {
            return Vec::new();
        };
        if crate::analysis::infer::type_ref_ty(self.map, index, *type_ref, self.types) != source {
            return Vec::new();
        }
        let Some(TypeRef::Function {
            params,
            param_names,
            ..
        }) = self.type_ref(index, *type_ref)
        else {
            return Vec::new();
        };
        let Some(signature) = self.function_signature_of(source) else {
            return Vec::new();
        };
        if params.len() == signature.params.len() && param_names.len() == params.len() {
            param_names.clone()
        } else {
            Vec::new()
        }
    }

    fn callable_param_names(
        &self,
        index: usize,
        params: &[crate::analysis::body::Param],
    ) -> Vec<Box<str>> {
        let patterns = &self.def(index).body.patterns;
        params
            .iter()
            .map(|param| match patterns.get(param.pat.index()) {
                Some(Pat::Bind { name, .. }) => name.clone().unwrap_or_default(),
                _ => Box::default(),
            })
            .collect()
    }

    /// The source spelling of a relation whose source is a function type: the
    /// relation's own [`FunctionSig`] plus the declared names. `None` when the
    /// source is not a function, or when the target's `...` slot makes the
    /// relation stricter than the reference (the guard below).
    fn signature_source_text(
        &self,
        source: TyId,
        target: TyId,
        names: Option<&[Box<str>]>,
    ) -> Option<String> {
        let source_signature = self.function_signature_of(source)?;
        // 's required-parameter rule treats a `...` target slot as
        // omittable, which is stricter than TS 4.9 when the rest element
        // accepts every extra required source parameter (`(a: number) =>
        // void` against `(...xs: number[]) => void` is accepted). The relation
        // stays as decided; its report is withheld only for the shapes the
        // reference accepts rather than fabricated for them.
        if let Some(target_signature) = self.function_signature_of(target)
            && required_parameter_count(&source_signature)
                > required_parameter_count(&target_signature)
            && let Some(rest_index) = target_signature.params.iter().position(|param| param.rest)
            && rest_target_explains_required_count(
                self.types,
                &source_signature,
                &target_signature,
                rest_index,
            )
        {
            return None;
        }
        self.signature_text(&source_signature, names.unwrap_or(&[]))
    }

    /// The target spelling of a relation whose target is a function type: the
    /// relation's own [`FunctionSig`] plus the annotation's declared names
    /// when the annotation still denotes exactly this type.
    fn signature_target_text(&self, target: Expected) -> Option<String> {
        let signature = self.function_signature_of(target.ty)?;
        let mut names: Vec<Box<str>> = Vec::new();
        if let Some(annotation) = target.annotation
            && crate::analysis::infer::type_ref_ty(
                self.map,
                annotation.owner,
                annotation.type_ref,
                self.types,
            ) == target.ty
            && let Some(TypeRef::Function {
                params,
                param_names,
                ..
            }) = self.type_ref(annotation.owner, annotation.type_ref)
            && params.len() == signature.params.len()
            && param_names.len() == params.len()
        {
            names = param_names.clone();
        }
        self.signature_text(&signature, &names)
    }

    /// Render `signature` with one declared name per parameter, falling back
    /// to `第 N 个参数` for an unnamed slot. Optional parameters spell
    /// `T | undefined`, matching the reference's `typeToString`.
    fn signature_text(&self, signature: &FunctionSig, names: &[Box<str>]) -> Option<String> {
        let budget = RenderBudget::new();
        self.signature_text_at(signature, names, 0, &budget)
    }

    fn signature_text_at(
        &self,
        signature: &FunctionSig,
        names: &[Box<str>],
        depth: usize,
        budget: &RenderBudget,
    ) -> Option<String> {
        if depth > MAX_RENDER_DEPTH || !budget.charge() {
            return None;
        }
        let aligned = names.len() == signature.params.len();
        let mut parts = Vec::with_capacity(signature.params.len());
        for (position, param) in signature.params.iter().enumerate() {
            let label = names
                .get(position)
                .filter(|_| aligned)
                .filter(|name| !name.is_empty())
                .map_or_else(
                    || format!("第 {} 个参数", position + 1),
                    |name| name.to_string(),
                );
            let ty = self.render_ty_at(param.ty, false, depth + 1, budget)?;
            let ty = if param.optional && !self.ty_includes_undefined(param.ty) {
                format!("{ty} | undefined")
            } else {
                ty
            };
            let rest = if param.rest { "..." } else { "" };
            let optional = if param.optional { "?" } else { "" };
            parts.push(format!("{rest}{label}{optional}: {ty}"));
        }
        let ret = self.render_ty_at(signature.ret, false, depth + 1, budget)?;
        Some(format!("({}) => {ret}", parts.join(", ")))
    }

    /// Render a relation's source: the declaration's written order when the
    /// read carries its declaration and widening rewrites none of the members,
    /// the interned canonical order otherwise (a module-level binding, or a
    /// source that is not a name read at all) — `not_assignable_message`'s
    /// known limit: the reference uses neither order in general.
    fn render_source(
        &self,
        source: TyId,
        target: Expected,
        annotation: Option<Annotation>,
    ) -> Option<String> {
        let canonical = self.render_ty(source, self.widens_towards(target))?;
        let Some(annotation) = annotation else {
            return Some(canonical);
        };
        if !self
            .types
            .with_data(source, |data| matches!(data, TyData::Union(_)))
        {
            return Some(canonical);
        }
        // Widening rewrites literal members, which the written annotation does
        // not; only a source both spellings agree on may use the annotation.
        if self.render_ty(source, false)? != canonical {
            return Some(canonical);
        }
        let Some(reference) = self.type_ref(annotation.owner, annotation.type_ref) else {
            return Some(canonical);
        };
        let budget = RenderBudget::new();
        Some(
            self.render_type_ref_at(annotation.owner, reference, 0, &budget)
                .unwrap_or(canonical),
        )
    }

    /// The union-source elaboration: the second message line naming the member
    /// that does not fit the target, when the union singles out exactly one.
    /// Every committed reference case is of that shape
    /// (`flow-compare-no-overlap`: `string | null` against `string` names
    /// `null`; `flow-optional-number-return`: `number | undefined` names
    /// `undefined`; `flow-discriminant-union-return`: `string | number` names
    /// `string`), and for those the clause is the reference's verbatim.
    ///
    /// It is **not** the reference's general rule: the reference also elaborates
    /// a union with several failing members, choosing among them by a rule this
    /// stage has not reproduced (`not_assignable_message`'s known limit), so
    /// that shape keeps the single line rather than guessing a member name.
    fn union_member_clause(&self, source: TyId, target: TyId, target_text: &str) -> Option<String> {
        let members = self.types.with_data(source, |data| match data {
            TyData::Union(members) => Some(members.clone()),
            _ => None,
        })?;
        let mut failing = members
            .iter()
            .filter(|member| is_assignable(self.types, **member, target) == Verdict::NotAssignable);
        let member = failing.next()?;
        if failing.next().is_some() {
            return None;
        }
        let text = self.render_ty(*member, false)?;
        Some(format!(
            "Type '{text}' is not assignable to type '{target_text}'."
        ))
    }

    /// The relation message for an argument that does not fit its parameter.
    ///
    /// A union source carries the same member clause a `return` relation's
    /// 2322 does ([`Context::union_member_clause`]): the reference appends
    /// `Type '<member>' is not assignable to type '<target>'.` for
    /// `g(u.v)` with `u.v: string | number` against `number` (measured with the
    /// committed DevEco identity, `compilerSha256=a5edb97f…d514`; the read-only
    /// vanilla 4.9.5 checker prints the single line, which the pull request
    /// records as an identity difference rather than hiding). The clause is the
    /// same bounded approximation at every relation, and it declines on a union
    /// with several failing members.
    pub(super) fn argument_message(&self, source: TyId, target: Expected) -> Option<String> {
        if self.is_recovery(source) {
            return None;
        }
        let source_text = self.render_ty(source, self.widens_towards(target))?;
        let target_text = self.render_target(target)?;
        let mut message = format!(
            "Argument of type '{source_text}' is not assignable to parameter of type '{target_text}'."
        );
        if let Some(second) = self.union_member_clause(source, target.ty, &target_text) {
            message.push_str("\n  ");
            message.push_str(&second);
        }
        Some(message)
    }

    /// The reference's TS 2769 message for a **multi-candidate** group that
    /// selected nothing: the anchor and the complete
    /// message, or `None` when any part of it cannot be reproduced byte for
    /// byte.
    ///
    /// The reference (vanilla TypeScript 4.9.5, `strict`, ES2020) reports this
    /// shape as one diagnostic on the call/`new` site with one line per
    /// **arity-viable** candidate:
    ///
    /// ```text
    /// No overload matches this call.
    ///   Overload 1 of 2, '(x: number): void', gave the following error.
    ///     Argument of type 'boolean' is not assignable to parameter of type 'number'.
    ///   Overload 2 of 2, '(x: string): void', gave the following error.
    ///     Argument of type 'boolean' is not assignable to parameter of type 'string'.
    /// ```
    ///
    /// The anchor is the **argument** every candidate rejects in common (the
    /// first applicability diagnostic TS keeps); when the candidates reject
    /// different arguments it falls back to the whole call/`new` expression
    /// (`f(1, 'x')` anchors the call, `f(true, false)` anchors `true`).
    ///
    /// Every bound below is a shape this stage cannot prove, and each one
    /// suppresses the report rather than printing a guess:
    ///
    /// * the group has 2–3 candidates (`>3` is the reference's different
    ///   "The last overload gave the following error." message);
    /// * the selection's own outcome is `no-match` — `ambiguous`, an
    ///   undecidable relation and an exhausted budget stay silent, exactly as
    ///   before;
    /// * **every** candidate accepts the argument count. When some candidate
    ///   is arity-ineligible the reference numbers only the arity-viable ones
    ///   (a two-signature group with one arity mismatch is a TS 2345 instead),
    ///   a numbering this stage does not reproduce;
    /// * the site wrote no type-argument list (a wrong count is the
    ///   reference's 2558, and a bound list changes the candidate surface);
    /// * each parameter is a required, non-rest **primitive** and each
    ///   parameter name was declared: the candidate line spells declared names
    ///   and the reference's instantiated surface, and a name this stage did
    ///   not read (a destructuring binding, a nominal candidate) has no
    ///   faithful spelling;
    /// * the return type is a primitive, or — for a construct site — a named
    ///   class reference (`(x: number): A`);
    /// * the argument message is the single-line 2345 sentence (a union clause
    ///   would be an elaboration this message's indentation does not own).
    pub(super) fn overload_no_match(
        &self,
        index: usize,
        site: ExprId,
        args: &[ExprId],
        group: &CallOverload,
        construct: bool,
    ) -> Option<(TextRange, String)> {
        if group.outcome != "no-match" || !(2..=3).contains(&group.candidates.len()) {
            return None;
        }
        if self.site_wrote_type_arguments(index, site) {
            return None;
        }
        if args
            .iter()
            .any(|argument| matches!(self.expr(index, *argument), Some(Expr::Spread(_))))
        {
            // A spread argument's expanded type is not the expression's type,
            // and the reference answers a spread mismatch with its own code.
            return None;
        }
        let mut argument_tys = Vec::with_capacity(args.len());
        for argument in args {
            argument_tys.push(self.expr_ty(index, *argument)?);
        }
        let count = group.candidates.len();
        let mut message = String::from("No overload matches this call.");
        let mut rejected: Vec<usize> = Vec::with_capacity(count);
        for (position, candidate) in group.candidates.iter().enumerate() {
            let signature = &candidate.signature;
            let shape = CandidateShape::of(&signature.params);
            if !shape.accepts(args.len()) {
                return None;
            }
            let names = candidate.param_names.as_deref()?;
            if names.len() != signature.params.len() {
                return None;
            }
            let mut rendered = Vec::with_capacity(signature.params.len());
            for (name, param) in names.iter().zip(&signature.params) {
                if param.optional || param.rest || name.is_empty() {
                    return None;
                }
                rendered.push(format!("{name}: {}", self.primitive_text(param.ty)?));
            }
            let ret = self.overload_return_text(signature.ret, construct)?;
            let rank = Candidate::new(&signature.params, signature.ret);
            let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
            let (argument, target) =
                first_mismatch(self.types, &rank, &argument_tys, &mut budget).ok()??;
            let argument_message = self.argument_message(
                argument_tys[argument],
                Expected {
                    ty: target,
                    annotation: None,
                    missing_anchor: None,
                },
            )?;
            if argument_message.contains('\n') {
                return None;
            }
            rejected.push(argument);
            message.push_str(&format!(
                "\n  Overload {} of {}, '({}): {}', gave the following error.\n    {argument_message}",
                position + 1,
                count,
                rendered.join(", "),
                ret
            ));
        }
        // The reference anchors the shared first failed argument when every
        // candidate produced its diagnostic on the same node, and the whole
        // call otherwise.
        let anchor = rejected
            .first()
            .copied()
            .filter(|first| rejected.iter().all(|position| position == first))
            .and_then(|position| args.get(position).copied())
            .and_then(|argument| self.expr_range(index, argument))
            .or_else(|| self.expr_range(index, site))?;
        Some((anchor, message))
    }

    /// Whether the call/`new` site wrote an explicit type-argument list.
    fn site_wrote_type_arguments(&self, index: usize, site: ExprId) -> bool {
        match self.expr(index, site) {
            Some(Expr::Call { type_args, .. } | Expr::New { type_args, .. }) => {
                !type_args.is_empty()
            }
            _ => false,
        }
    }

    /// A parameter type the reference's candidate line can spell without a
    /// declaration surface: the primitive keywords only.
    fn primitive_text(&self, ty: TyId) -> Option<String> {
        self.types.with_data(ty, |data| {
            let text = match data {
                TyData::Never => "never",
                TyData::Void => "void",
                TyData::Null => "null",
                TyData::Undefined => "undefined",
                TyData::Boolean => "boolean",
                TyData::Number => "number",
                TyData::String => "string",
                TyData::BigInt => "bigint",
                TyData::Symbol => "symbol",
                _ => return None,
            };
            Some(text.to_string())
        })
    }

    /// A candidate's return type in the reference's candidate line: a
    /// primitive on either site, or a named class reference on a construct
    /// site (`new A(true)` prints `: A`).
    fn overload_return_text(&self, ty: TyId, construct: bool) -> Option<String> {
        if let Some(text) = self.primitive_text(ty) {
            return Some(text);
        }
        if !construct {
            return None;
        }
        let reference = self.types.with_data(ty, |data| match data {
            TyData::Reference(reference) if reference.args.is_empty() => Some(reference.clone()),
            _ => None,
        })?;
        Some(reference.path.to_string())
    }

    /// The `as` assertion relation's message (DevEco 2846).
    ///
    /// The reference's sentence is TypeScript 2352's head — with the trailing
    /// `If this was intentional, convert the expression to 'unknown' first.`
    /// sentence dropped, which is the one measured spelling difference between
    /// the two compilers. Both committed baseline cases pin it byte for byte:
    /// `flow-cast-mistake` prints the single line for `string` → `number`, and
    /// `flow-cast-unrelated` adds the relation's elaboration line
    /// (`\n  Type 'number' is not comparable to type 'boolean'.`) for a union
    /// operand this stage fails closed on.
    ///
    /// `source` is the operand **after**
    /// [`Context::assertion_operand_widened`]'s literal widening, because that
    /// is the type the reference prints (`1 as 'a'` reports
    /// `Conversion of type 'number' to type '"a"' …`, measured against the
    /// read-only TS 4.9.5 probe). The target keeps its literal spelling
    /// (`"a"`, TS's `typeToString`), which `render_ty` with `widen = false`
    /// already produces.
    pub(super) fn assertion_message(&self, source: TyId, target: TyId) -> Option<String> {
        if self.is_recovery(source) || self.is_recovery(target) {
            return None;
        }
        let source_text = self.render_ty(source, false)?;
        let target_text = self.render_ty(target, false)?;
        Some(format!(
            "Conversion of type '{source_text}' to type '{target_text}' may be a mistake because neither type sufficiently overlaps with the other."
        ))
    }

    /// The reference's TS 2349 message for a callee type the shared verdict
    /// already proved has **no call signature**.
    ///
    /// Two lines, exactly the reference's: `This expression is not callable.`
    /// and, indented by two spaces, `Type '<apparent>' has no call
    /// signatures.` The elaboration names the **apparent** type — a primitive
    /// or literal prints capitalised (`Number`, `String`, `BigInt`), the
    /// `object` keyword prints `{}` — because that is what the reference's
    /// `getTypeNameForErrorDisplay` prints (probed against vanilla TypeScript
    /// 4.9.5 `strict`; see `analysis::ty::callable`'s module docs for the
    /// table and for the shapes that stay silent).
    ///
    /// `None` when the type cannot be rendered faithfully, which suppresses
    /// the diagnostic rather than printing a message the reference would not.
    pub(super) fn no_call_signature_message(&self, callee: TyId) -> Option<String> {
        let text = self.no_signature_type_text(callee)?;
        Some(format!(
            "This expression is not callable.\n  Type '{text}' has no call signatures."
        ))
    }

    /// The reference's TS 2348 message for a **class value** called
    ///
    /// The reference names the constructor object (`typeof A`), not the instance
    /// type, so the class's own path is the only faithful source; a callee that
    /// is not a bare named reference is suppressed rather than spelled `typeof`
    /// something the reference would not print.
    pub(super) fn value_not_callable_message(&self, callee: TyId) -> Option<String> {
        let path = self.types.with_data(callee, |data| match data {
            TyData::Reference(reference) if reference.args.is_empty() => {
                Some(reference.path.clone())
            }
            _ => None,
        })?;
        Some(format!(
            "Value of type 'typeof {path}' is not callable. Did you mean to include 'new'?"
        ))
    }

    /// The same report for a value whose **type** is constructable but not
    /// callable (a construct-only interface). The reference spells the type
    /// itself — `Value of type 'C' is not callable. …` — because the value is not
    /// a constructor object.
    pub(super) fn value_not_callable_type_message(&self, callee: TyId) -> Option<String> {
        let text = self.no_signature_type_text(callee)?;
        Some(format!(
            "Value of type '{text}' is not callable. Did you mean to include 'new'?"
        ))
    }

    /// The reference's TS 2351 message for a `new` callee the shared verdict
    /// already proved has **no construct signature**.
    ///
    /// `This expression is not constructable.` plus the apparent-type
    /// elaboration, spelled exactly like [`Self::no_call_signature_message`]'s
    /// second line.
    pub(super) fn no_construct_signature_message(&self, callee: TyId) -> Option<String> {
        let text = self.no_signature_type_text(callee)?;
        Some(format!(
            "This expression is not constructable.\n  Type '{text}' has no construct signatures."
        ))
    }

    /// The apparent-type spelling a `has no call/construct signatures`
    /// elaboration prints.
    ///
    /// Three shapes need the reference's own rule: a primitive or literal
    /// widens to its base primitive and prints the capitalised **apparent**
    /// name (`Some("Number")`), the `object` keyword prints `{}`, and
    /// everything else — arrays, tuples, object-literal types, `void`, `never`
    /// — prints through the ordinary relation renderer with literal widening.
    fn no_signature_type_text(&self, callee: TyId) -> Option<String> {
        if self.is_recovery(callee) {
            return None;
        }
        if let Some(name) = callable::apparent_primitive(self.types, callee) {
            return Some(name.to_string());
        }
        if self
            .types
            .with_data(callee, |data| matches!(data, TyData::Object))
        {
            return Some("{}".to_string());
        }
        self.render_ty(callee, true)
    }

    /// TS style rendering of an interned type (`Some` only when every part
    /// could be rendered faithfully). Spends a fresh [`MAX_RENDER_NODES`]
    /// budget.
    pub(super) fn render_ty(&self, ty: TyId, widen: bool) -> Option<String> {
        let budget = RenderBudget::new();
        self.render_ty_at(ty, widen, 0, &budget)
    }

    fn render_ty_at(
        &self,
        ty: TyId,
        widen: bool,
        depth: usize,
        budget: &RenderBudget,
    ) -> Option<String> {
        if depth > MAX_RENDER_DEPTH || !budget.charge() {
            return None;
        }
        let types = self.types;
        types.with_data(ty, |data| {
            let rendered = match data {
                TyData::Error => "any".to_string(),
                TyData::Unknown => "unknown".to_string(),
                TyData::Never => "never".to_string(),
                TyData::Void => "void".to_string(),
                TyData::Null => "null".to_string(),
                TyData::Undefined => "undefined".to_string(),
                TyData::Boolean => "boolean".to_string(),
                TyData::Number => "number".to_string(),
                TyData::String => "string".to_string(),
                TyData::BigInt => "bigint".to_string(),
                TyData::Symbol => "symbol".to_string(),
                TyData::Object => "object".to_string(),
                TyData::BoolLiteral(value) => match (widen, value) {
                    (true, _) => "boolean".to_string(),
                    (false, true) => "true".to_string(),
                    (false, false) => "false".to_string(),
                },
                TyData::NumberLiteral(value) => {
                    if widen {
                        "number".to_string()
                    } else {
                        format_number_literal(*value)
                    }
                }
                TyData::StringLiteral(value) => {
                    if widen {
                        "string".to_string()
                    } else {
                        format_string_literal(value)
                    }
                }
                TyData::BigIntLiteral(digits) => {
                    if widen {
                        "bigint".to_string()
                    } else {
                        format!("{digits}n")
                    }
                }
                TyData::Union(members) => {
                    // Sort members in TypeScript's internal TypeFlags order so
                    // the rendering matches the reference's `typeToString`.
                    let mut sorted = members.clone();
                    sorted.sort_by_key(|m| union_member_sort_key(types, *m));
                    let mut parts = Vec::with_capacity(sorted.len());
                    for member in &sorted {
                        parts.push(self.render_ty_at(*member, widen, depth + 1, budget)?);
                    }
                    dedup_parts(parts).join(" | ")
                }
                TyData::Intersection(members) => {
                    let mut parts = Vec::with_capacity(members.len());
                    for member in members {
                        parts.push(self.render_ty_at(*member, widen, depth + 1, budget)?);
                    }
                    dedup_parts(parts).join(" & ")
                }
                TyData::Array(element) => {
                    let needs_parens = types.with_data(*element, |element| {
                        matches!(
                            element,
                            TyData::Union(_) | TyData::Intersection(_) | TyData::Function(_)
                        )
                    });
                    let text = self.render_ty_at(*element, widen, depth + 1, budget)?;
                    format!("{}[]", parenthesize(&text, needs_parens))
                }
                TyData::Tuple(fields) => {
                    let mut parts = Vec::with_capacity(fields.len());
                    for field in fields {
                        let text = self.render_ty_at(field.ty, widen, depth + 1, budget)?;
                        parts.push(if field.optional {
                            format!("{text}?")
                        } else {
                            text
                        });
                    }
                    format!("[{}]", parts.join(", "))
                }
                TyData::Function(signature) => {
                    // The reference spells parameter names inside a function
                    // type (`(v: string) => void`) and the type core erases
                    // them, so this canonical renderer has no faithful spelling
                    // for a parameterized signature. The relation message's
                    // declaration-aware fallback ([`Self::signature_text`])
                    // owns that case; here `None` keeps the caller's boundary.
                    if !signature.params.is_empty() {
                        return None;
                    }
                    let ret = self.render_ty_at(signature.ret, false, depth + 1, budget)?;
                    format!("() => {ret}")
                }
                // A literal that writes a member this stage cannot spell is
                // never rendered: a *different* type would be a wrong message,
                // and the report is suppressed instead (see the renderability
                // field's documentation).
                TyData::ObjectLiteral(_, _, _, false) => return None,
                TyData::ObjectLiteral(props, index, _, true) => {
                    self.render_object_props(props, index, depth, budget)?
                }
                TyData::Reference(reference) => {
                    if reference.args.is_empty() {
                        reference.path.to_string()
                    } else {
                        let mut parts = Vec::with_capacity(reference.args.len());
                        for arg in &reference.args {
                            parts.push(self.render_ty_at(*arg, false, depth + 1, budget)?);
                        }
                        format!("{}<{}>", reference.path, parts.join(", "))
                    }
                }
                // A type parameter that survived instantiation is a type this
                // stage cannot name: the reference prints what it *inferred*
                // (`number`), never the parameter, so a message carrying `T`
                // would be a wrong message. The report is suppressed instead
                // (module docs, "unresolved type parameters never diagnose").
                TyData::TypeParameter(_) => return None,
            };
            Some(rendered)
        })
    }

    /// TS style rendering of an annotation target, preferring the lowered
    /// [`TypeRef`] so union member order and surface spellings stay the
    /// source's. Spends a fresh [`MAX_RENDER_NODES`] budget.
    pub(super) fn render_target(&self, target: Expected) -> Option<String> {
        let budget = RenderBudget::new();
        self.render_target_at(target, 0, &budget)
    }

    fn render_target_at(
        &self,
        target: Expected,
        depth: usize,
        budget: &RenderBudget,
    ) -> Option<String> {
        if depth > MAX_RENDER_DEPTH || !budget.charge() {
            return None;
        }
        if let Some(annotation) = target.annotation
            && let Some(reference) = self.type_ref(annotation.owner, annotation.type_ref)
        {
            return self.render_type_ref_at(annotation.owner, reference, depth + 1, budget);
        }
        self.render_ty_at(target.ty, false, depth + 1, budget)
    }

    /// Render a lowered annotation `TypeRef` tree under `budget`.
    fn render_type_ref_at(
        &self,
        index: usize,
        reference: &TypeRef,
        depth: usize,
        budget: &RenderBudget,
    ) -> Option<String> {
        if depth > MAX_RENDER_DEPTH || !budget.charge() {
            return None;
        }
        let nested = |type_ref: TypeRefId| self.type_ref(index, type_ref);
        let rendered = match reference {
            TypeRef::Name(name) => name.to_string(),
            TypeRef::Generic { base, args } => {
                let mut parts = Vec::with_capacity(args.len());
                for arg in args {
                    parts.push(self.render_type_ref_at(index, nested(*arg)?, depth + 1, budget)?);
                }
                format!("{base}<{}>", parts.join(", "))
            }
            TypeRef::Array(inner) => {
                let inner_ref = nested(*inner)?;
                let text = self.render_type_ref_at(index, inner_ref, depth + 1, budget)?;
                let needs_parens = matches!(
                    inner_ref,
                    TypeRef::Union(_) | TypeRef::Intersection(_) | TypeRef::Function { .. }
                );
                format!("{}[]", parenthesize(&text, needs_parens))
            }
            TypeRef::Tuple { fields } => {
                let mut parts = Vec::with_capacity(fields.len());
                for (field, optional) in fields {
                    let text =
                        self.render_type_ref_at(index, nested(*field)?, depth + 1, budget)?;
                    parts.push(if *optional { format!("{text}?") } else { text });
                }
                format!("[{}]", parts.join(", "))
            }
            TypeRef::Union(members) => {
                let mut parts = Vec::with_capacity(members.len());
                for member in members {
                    parts.push(self.render_type_ref_at(
                        index,
                        nested(*member)?,
                        depth + 1,
                        budget,
                    )?);
                }
                parts.join(" | ")
            }
            TypeRef::Intersection(members) => {
                let mut parts = Vec::with_capacity(members.len());
                for member in members {
                    parts.push(self.render_type_ref_at(
                        index,
                        nested(*member)?,
                        depth + 1,
                        budget,
                    )?);
                }
                parts.join(" & ")
            }
            TypeRef::Function { params, ret, .. } => {
                // This renderer has no declaration-aware spelling for a
                // parameterized signature; [`Self::signature_text`] owns it
                // for a relation message.
                if !params.is_empty() {
                    return None;
                }
                let ret = self.render_type_ref_at(index, nested(*ret)?, depth + 1, budget)?;
                format!("() => {ret}")
            }
            TypeRef::Literal(literal) => format_literal(literal),
            TypeRef::Object { props, .. } => {
                if props.is_empty() {
                    "{}".to_string()
                } else {
                    let mut parts = Vec::with_capacity(props.len());
                    for (name, ty, optional) in props {
                        let field = nested(*ty)?;
                        let text = self.render_type_ref_at(index, field, depth + 1, budget)?;
                        let name = name.as_deref().unwrap_or("?");
                        let text = if *optional && !self.type_ref_includes_undefined(index, *ty) {
                            format!("{text} | undefined")
                        } else {
                            text
                        };
                        parts.push(format!(
                            "{name}{}: {text};",
                            if *optional { "?" } else { "" }
                        ));
                    }
                    format!("{{ {} }}", parts.join(" "))
                }
            }
            TypeRef::Unknown => "any".to_string(),
        };
        Some(rendered)
    }

    fn render_object_props(
        &self,
        props: &[ObjectProp],
        index: &[IndexSignature],
        depth: usize,
        budget: &RenderBudget,
    ) -> Option<String> {
        if props.is_empty() && index.is_empty() {
            return Some("{}".to_string());
        }
        let mut parts = Vec::with_capacity(props.len() + index.len());
        // Index signatures print before the properties, exactly like the
        // reference (`{ [k: string]: number; a: number; }`).
        for signature in index {
            let key = self.render_ty_at(signature.key, false, depth + 1, budget)?;
            let value = self.render_ty_at(signature.value, false, depth + 1, budget)?;
            parts.push(format!(
                "{}[{}: {key}]: {value};",
                if signature.readonly { "readonly " } else { "" },
                signature.name
            ));
        }
        for prop in props {
            let text = self.render_ty_at(prop.ty, false, depth + 1, budget)?;
            let text = if prop.optional && !self.ty_includes_undefined(prop.ty) {
                format!("{text} | undefined")
            } else {
                text
            };
            parts.push(format!(
                "{}{}: {text};",
                prop.name,
                if prop.optional { "?" } else { "" }
            ));
        }
        Some(format!("{{ {} }}", parts.join(" ")))
    }
}

/// Which side of a signature's argument-count range a call fell on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Arity {
    /// The count is inside `[minimum, maximum]`.
    Fits,
    /// Fewer arguments than the signature requires: one diagnostic on the
    /// whole call.
    Missing,
    /// More arguments than the signature accepts: one diagnostic spanning
    /// the excess arguments.
    Excess,
}

/// The reference's argument-count relation for one call. `maximum` is
/// `usize::MAX` when a trailing rest parameter makes the upper bound
/// unbounded, which no argument list can exceed.
pub(super) fn call_arity(count: usize, minimum: usize, maximum: usize) -> Arity {
    if count < minimum {
        Arity::Missing
    } else if count > maximum {
        Arity::Excess
    } else {
        Arity::Fits
    }
}

/// Whether TS 4.9's rest rule accepts a source that requires more parameters
/// than the target: every source parameter at or after the target's `...`
/// slot must be accepted by the rest element, and no required source slot may
/// fill an optional target slot (that optionality mismatch is reported
/// regardless of the rest parameter). `Unknown` stays on the conservative
/// side, like the relation itself.
fn rest_target_explains_required_count(
    types: &TyInterner,
    source: &FunctionSig,
    target: &FunctionSig,
    rest_index: usize,
) -> bool {
    let optional_slot_mismatch =
        source
            .params
            .iter()
            .zip(&target.params)
            .any(|(source, target)| {
                !source.optional && !source.rest && target.optional && !target.rest
            });
    if optional_slot_mismatch {
        return false;
    }
    let rest_ty = rest_element_type(types, target.params[rest_index].ty);
    source.params.iter().skip(rest_index).all(|param| {
        let ty = if param.rest {
            rest_element_type(types, param.ty)
        } else {
            param.ty
        };
        is_assignable(types, rest_ty, ty) != Verdict::NotAssignable
    })
}

/// The reference's arity placeholder for a 2554 message: the exact count
/// when the signature admits one, and the `min-max` range spelling when
/// optional (or defaulted) parameters widen it.
pub(super) fn arity_text(minimum: usize, maximum: usize) -> String {
    if minimum == maximum {
        minimum.to_string()
    } else {
        format!("{minimum}-{maximum}")
    }
}

pub(super) fn parenthesize(text: &str, needed: bool) -> String {
    if needed {
        format!("({text})")
    } else {
        text.to_string()
    }
}

/// TS picks one of three codes for absent required properties: 2741 for a
/// single property, 2739 for two to five, 2740 for six or more.
pub(super) fn missing_code(count: usize) -> DiagnosticCode {
    match count {
        0 | 1 => DiagnosticCode::TypeMissingProperty,
        2..=5 => DiagnosticCode::TypeMissingProperties,
        _ => DiagnosticCode::TypeMissingManyProperties,
    }
}

/// TS's missing-property messages. The list form names the properties in the
/// target's declaration order and abbreviates past five
/// (`a, b, c, d, and N more.`).
pub(super) fn missing_message(names: &[String], source: &str, target: &str) -> String {
    match names {
        [name] => format!(
            "Property '{name}' is missing in type '{source}' but required in type '{target}'."
        ),
        _ => {
            let listed = if names.len() > 5 {
                format!("{}, and {} more.", names[..4].join(", "), names.len() - 4)
            } else {
                names.join(", ")
            };
            format!(
                "Type '{source}' is missing the following properties from type '{target}': {listed}"
            )
        }
    }
}

pub(super) fn dedup_parts(parts: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(parts.len());
    for part in parts {
        if !out.contains(&part) {
            out.push(part);
        }
    }
    out
}

/// TS renders finite number literals with `Number::toString`; Rust's `f64`
/// `Display` agrees for every finite value the interner accepts (it rejects
/// non-finite input).
pub(super) fn format_number_literal(value: f64) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    format!("{value}")
}

/// TS renders a string literal type with double quotes.
pub(super) fn format_string_literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

pub(super) fn format_literal(literal: &Lit) -> String {
    match literal {
        Lit::Number(value) => format_number_literal(*value),
        Lit::Str(value) => format_string_literal(value),
        Lit::Bool(true) => "true".to_string(),
        Lit::Bool(false) => "false".to_string(),
        Lit::BigInt(digits) => format!("{digits}n"),
        Lit::Null => "null".to_string(),
        Lit::Undefined => "undefined".to_string(),
        Lit::Regex => "RegExp".to_string(),
    }
}

/// TypeScript's internal `typeToString` order for union members, approximated
/// from the TypeFlags enum. Lower values sort first.
///
/// The reference orders union members roughly as: string family, number family,
/// boolean family, bigint family, symbol, object, then null/undefined last.
/// Literal types sort alongside their base primitive.
fn union_member_sort_key(types: &TyInterner, ty: TyId) -> u32 {
    types.with_data(ty, |data| match data {
        // String family: TypeFlags.String = 4, StringLiteral = 0x0000_0008
        TyData::String | TyData::StringLiteral(_) => 0,
        // Number family: TypeFlags.Number = 8, NumberLiteral = 0x0000_0010
        TyData::Number | TyData::NumberLiteral(_) => 1,
        // Boolean family: TypeFlags.Boolean = 16, BooleanLiteral = 0x0000_0020 | 0x0000_0040
        TyData::Boolean | TyData::BoolLiteral(_) => 2,
        // BigInt family: TypeFlags.BigInt = 0x0000_0080, BigIntLiteral = 0x0000_0100
        TyData::BigInt | TyData::BigIntLiteral(_) => 3,
        // Symbol: TypeFlags.ESSymbol = 0x0000_0200
        TyData::Symbol => 4,
        // Object: TypeFlags.Object = 0x0000_0800
        TyData::Object => 5,
        // Other complex types (arrays, tuples, functions, etc.)
        TyData::Array(_) | TyData::Tuple(_) | TyData::Function(_) | TyData::ObjectLiteral(..) => 6,
        TyData::Reference(_) => 7,
        TyData::Intersection(_) => 8,
        TyData::Union(_) => 9,
        // Null: TypeFlags.Null = 0x0000_1000
        TyData::Null => 10,
        // Undefined: TypeFlags.Undefined = 0x0001_0000
        TyData::Undefined => 11,
        // Void, Never, Error, Unknown, TypeParameter: rare in unions, sort last
        TyData::Void => 12,
        TyData::Never => 13,
        TyData::Error | TyData::Unknown => 14,
        TyData::TypeParameter(_) => 15,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::body::BodyMap;
    use crate::analysis::infer::InferenceResult;
    use crate::analysis::ty::TupleField;

    /// A diamond DAG whose depth is far under [`MAX_RENDER_DEPTH`]: each level
    /// shares one child, so rendering the whole graph visits ~2^levels nodes
    /// for `levels` interned ones. Only [`MAX_RENDER_NODES`] can stop it, and
    /// the renderer must answer `None` (suppress) rather than walk the
    /// exponential expansion.
    #[test]
    fn render_node_budget_stops_a_diamond_dag() {
        let types = TyInterner::new();
        let mut diamond = types.number();
        for _ in 0..20 {
            diamond = types.tuple(vec![
                TupleField {
                    ty: diamond,
                    optional: false,
                },
                TupleField {
                    ty: diamond,
                    optional: false,
                },
            ]);
        }
        let map = BodyMap::default();
        let results: Vec<InferenceResult> = Vec::new();
        let return_tys: Vec<Option<TyId>> = Vec::new();
        // The renderers never read the scope (only the value-use rule does);
        // an empty module's binding keeps the context constructible here.
        let scope = crate::analysis::scope::bind_parsed(&crate::syntax::parse(""));
        let context = Context {
            map: &map,
            types: &types,
            results: &results,
            return_tys: &return_tys,
            source: "",
            scope: &scope,
            augmentations: None,
        };
        assert_eq!(
            context.render_ty(diamond, false),
            None,
            "a diamond past the node budget must suppress the message"
        );
        // The same shape under the budget still renders faithfully.
        let small = types.tuple(vec![
            TupleField {
                ty: types.number(),
                optional: false,
            },
            TupleField {
                ty: types.string(),
                optional: false,
            },
        ]);
        assert_eq!(
            context.render_ty(small, false).as_deref(),
            Some("[number, string]")
        );
    }
}
