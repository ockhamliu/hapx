//! Assignability checking for [`super::type_diagnostics`].

use super::render::{Arity, arity_text, call_arity, missing_code, missing_message};
use super::*;

/// The site-specific inputs of [`Context::check_call_relation`]: which
/// expression anchors a count report, which callee the parameter annotations
/// are read from, the uninstantiated signature when the callee's own
/// declaration is known, and — for a call only — the expression whose
/// type-argument list the 2558/2344 checks read.
///
/// Bundled because the relation needs all four and a `new` site differs from a
/// call in exactly these facts, not in the relation itself ( review
/// 1209 §2).
pub(super) struct RelationSite<'a> {
    pub site: ExprId,
    pub callee: ExprId,
    pub declared: Option<&'a FunctionSig>,
    pub type_args: Option<ExprId>,
}

impl Context<'_> {
    /// Arrow/function-expression relation. A contextual function type (from
    /// the surrounding annotation or parameter) takes precedence over the
    /// callable's own return annotation, exactly like the reference: the
    /// context is what the expression is being checked against.
    pub(super) fn check_callable(
        &self,
        index: usize,
        id: ExprId,
        callable: &Callable,
        expected: Option<Expected>,
        depth: usize,
        out: &mut Vec<Diagnostic>,
    ) -> Outcome {
        let own_ret = self
            .function_signature(index, id)
            .map(|signature| Expected {
                ty: signature.ret,
                annotation: callable.ret.map(|type_ref| Annotation {
                    owner: index,
                    type_ref,
                }),
                missing_anchor: None,
            });
        let contextual_ret = expected.and_then(|expected| {
            let signature = self.function_signature_of(expected.ty)?;
            Some(Expected {
                ty: signature.ret,
                annotation: expected.annotation.and_then(|annotation| {
                    self.narrow(annotation, |this, type_ref| {
                        this.function_return_ref(annotation.owner, type_ref)
                    })
                }),
                missing_anchor: None,
            })
        });
        let contextual = contextual_ret.is_some();
        let effective_ret = contextual_ret.or(own_ret);

        let Some(body) = callable.body else {
            return Outcome::Unchecked;
        };
        // The missing-ending-return family (TS 2534 / TS 2366 / TS 2355) reads
        // the callable's **own** annotation, never a contextual return type: the
        // reference reports it from the written `: T`, and a context is not a
        // declaration. The callable's own type parameters are the scope its
        // annotation was written in, on top of the def's (see
        // [`return_annotation_ty`]).
        if let Some(annotation) = callable.ret
            && own_ret.is_some()
        {
            let type_params = callable.type_params.as_deref().unwrap_or(&[]);
            self.check_ending_return(
                index,
                annotation,
                body,
                type_params,
                callable.is_generator,
                out,
            );
        }
        // The TS return-`void` exception, diagnostic side: a signature that
        // expects `void` accepts any returned value (the caller ignores it),
        // so the body carries no relation to check — expression body and
        // block body alike. Verified against the reference (TS 4.9.5 strict):
        // `const cb: () => void = () => { return 1; };` is accepted, while an
        // *explicit* `void` annotation on the callable itself
        // (`const f = (): void => { return 1; };`) is not, which is why only
        // the contextual side is exempt here. Without this,
        // `const cb: () => void = () => 1;` would be a false 2322: the
        // assignability layer's half of the exception never runs, because the
        // body check short-circuits before it.
        if contextual_ret.is_some_and(|ret| {
            self.types
                .with_data(ret.ty, |data| matches!(data, TyData::Void))
        }) {
            let before = out.len();
            self.walk(index, body, Targets::default(), depth + 1, out);
            // The signature is still related by the caller (`check_whole`):
            // the return-`void` exception only frees the *body*, not the
            // parameter shape.
            return if out.len() > before {
                Outcome::Reported
            } else {
                Outcome::Unchecked
            };
        }
        let expression_body = !matches!(self.expr(index, body), Some(Expr::Block(_)));
        if expression_body {
            let Some(target) = effective_ret else {
                self.walk(index, body, Targets::default(), depth + 1, out);
                return Outcome::Unchecked;
            };
            // A contextual relation inside the body (nested elements,
            // properties, callbacks) already reports the innermost failure.
            let body_targets = Targets {
                expected: Some(target),
                ret: None,
            };
            if self
                .walk(index, body, body_targets, depth + 1, out)
                .reported()
            {
                return Outcome::Reported;
            }
            let anchor = self.expr_range(index, body);
            let before = out.len();
            if !contextual && callable.ret.is_some() {
                // The callable **wrote** this return type, so the body's
                // relation to it is the return relation — the
                // same rule a `return` statement's value is checked by.
                // A contextual target is the reference's function-type
                // assignability report on the whole callable, a different
                // rule with a different anchor, and stays with `check_whole`.
                self.check_return_relation(index, body, target, anchor, out);
            } else {
                self.check_whole(index, body, target, anchor, out);
            }
            // The body relation never covers the signature's parameter shape,
            // so an unanswered callable is left to the caller's whole-value
            // relation.
            if out.len() > before {
                Outcome::Reported
            } else {
                Outcome::Unchecked
            }
        } else {
            let before = out.len();
            self.walk(
                index,
                body,
                Targets {
                    expected: None,
                    ret: effective_ret,
                },
                depth + 1,
                out,
            );
            // A contextually typed block body was checked statement by
            // statement, which relates returns but not parameters; the
            // callable's signature relation is the caller's `check_whole`.
            if out.len() > before {
                Outcome::Reported
            } else {
                Outcome::Unchecked
            }
        }
    }

    /// Call relation: arity (2554/2555) and argument types (2345), decided
    /// by the parameter shape the lowering recorded (module docs).
    ///
    /// Arity follows the reference's own rule: the minimum is one past the
    /// last parameter that can neither be omitted (`?`/default) nor absorb
    /// arguments (`...`), and the maximum is the parameter count unless a
    /// **trailing** rest parameter makes it unbounded. A trailing rest
    /// parameter also changes the message: "Expected at least N arguments"
    /// (2555) instead of a "N-M" range (2554). A spread argument or an
    /// interior rest marker (`(...xs: T[], y: U)`, which the reference
    /// rejects with 1014) leaves the count unprovable, so no arity rule
    /// fires.
    pub(super) fn check_call(
        &self,
        index: usize,
        call_id: ExprId,
        callee: ExprId,
        args: &[ExprId],
        depth: usize,
        out: &mut Vec<Diagnostic>,
    ) -> Outcome {
        let Some(callee_ty) = self.expr_ty(index, callee) else {
            return Outcome::Unchecked;
        };
        // The call-target verdict is the shared inference query's
        // answer, recorded once per call site. A definite *not callable*
        // verdict is the only thing that may publish TS 2349, and it stops the
        // argument relations this stage would otherwise read from a signature
        // the call cannot reach: the reference prints the callability report
        // alone. Everything undecided fails closed here — no callability
        // report, and none of the argument/arity rules either, because a
        // callee the model cannot classify has no signature this stage may
        // trust.
        if let Some(target) = self.call_target(index, call_id) {
            if target.verdict.is_value_not_callable() {
                // The 2348 family. Two spellings: the class value names the
                // constructor object (`typeof A`), the construct-only interface
                // names its own type (`C`). Both need a type this stage can
                // render faithfully; otherwise they fail closed.
                //
                // Unlike 2349/2351 this report spans the **whole call**
                // (`A(1, 2)`, `(A)()`), which is the reference's anchor.
                let message = if target.verdict.is_value_not_callable_constructor() {
                    self.value_not_callable_message(callee_ty)
                } else {
                    self.value_not_callable_type_message(callee_ty)
                };
                if let (Some(range), Some(message)) = (self.expr_range(index, call_id), message) {
                    out.push(Diagnostic::new(
                        DiagnosticCode::TypeValueNotCallable,
                        Severity::Error,
                        range,
                        message,
                    ));
                    // The callability report is the whole answer: the reference
                    // prints no argument relation for it.
                    self.walk_arguments_without_target(index, args, depth, out);
                    return Outcome::Reported;
                }
                self.walk_arguments_without_target(index, args, depth, out);
                return Outcome::Unchecked;
            }
            if target.verdict.is_definitely_not_callable() {
                if let (Some(range), Some(message)) = (
                    self.expr_range(index, callee),
                    self.no_call_signature_message(callee_ty),
                ) {
                    out.push(Diagnostic::new(
                        DiagnosticCode::TypeNotCallable,
                        Severity::Error,
                        range,
                        message,
                    ));
                    // The arguments are still walked (a nested call's own
                    // report is not this call's relation), never related to a
                    // parameter.
                    self.walk_arguments_without_target(index, args, depth, out);
                    return Outcome::Reported;
                }
                // No anchor or no faithful message: fail closed, and relate
                // nothing to a signature that was never selected.
                self.walk_arguments_without_target(index, args, depth, out);
                return Outcome::Unchecked;
            }
            if matches!(target.verdict, CallTargetVerdict::Indeterminate(_)) {
                // The call's own **type-argument** syntax is still reportable
                // when no signature was selected: a wrong count (2558) and a
                // violated constraint (2344) are reports about what the source
                // wrote, keyed on the callee's *declared* type parameters, and
                // the reference prints them even when the overload set decides
                // nothing ( §3 keeps the arity/argument
                // relation silent, not these). The count precedes the
                // constraint, exactly like the callable path below. A report
                // from either one suppresses the multi-candidate message: the
                // reference prints its 2558 alone (`f<number>(true)` over a
                // non-generic group).
                if self.check_type_argument_count(index, call_id, out)
                    || self.check_type_argument_constraints(index, call_id, out)
                {
                    self.walk_arguments_without_target(index, args, depth, out);
                    return Outcome::Unchecked;
                }
                // A multi-candidate group that selected nothing is the
                // reference's TS 2769 family, whose candidate explanation this
                // stage can reproduce for the bounded shapes
                // [`Context::overload_no_match`] accepts ( criterion
                // 2). A refused rendering keeps the historical silence.
                if self.check_overload_no_match(index, call_id, args, false, out) {
                    self.walk_arguments_without_target(index, args, depth, out);
                    return Outcome::Reported;
                }
                self.walk_arguments_without_target(index, args, depth, out);
                return Outcome::Unchecked;
            }
        }
        // The call's **one** signature: the shared query's selected candidate
        // when the call resolved through an overload group,
        // otherwise the callee's own function type instantiated with the call
        // site's type arguments (P4.5a). Both are the query's answers — this
        // stage never selects or instantiates a candidate itself.
        let declared = self.types.with_data(callee_ty, |data| match data {
            TyData::Function(signature) => Some(signature.clone()),
            _ => None,
        });
        // The selection the shared overload query recorded, when the call
        // resolved through a group: the selected candidate's instantiated
        // signature. Reading it here is the whole point of 's "one selected
        // signature" rule — this stage never ranks candidates itself.
        let selected = self
            .call_overload(index, call_id)
            .and_then(|group| {
                let position = group.selected?;
                group.candidates.get(position)
            })
            .map(|candidate| candidate.signature.clone());
        // P4.5a: the call site's type arguments — written at the call or
        // inferred from the arguments — instantiate the callee's signature, so
        // the argument relations and the arity below are read from the
        // *instantiated* parameter list. Inference resolved the same
        // substitution when it typed the call, and recorded it in the call's
        // [`CallTypeArgs`], so both stages read one mapping.
        let mapping = self
            .call_type_args(index, call_id)
            .map_or(&[][..], |type_args| type_args.mapping.as_slice());
        let instantiated = match selected {
            Some(signature) => Some(signature),
            None => {
                let ty = instantiate(self.types, callee_ty, mapping);
                self.types.with_data(ty, |data| match data {
                    TyData::Function(signature) => Some(signature.clone()),
                    _ => None,
                })
            }
        };
        let Some(signature) = instantiated else {
            return Outcome::Unchecked;
        };
        // The arity and argument relations are the same rule for a call and a
        // `new` site: one function, two sites.
        self.check_call_relation(
            index,
            RelationSite {
                site: call_id,
                callee,
                declared: declared.as_ref(),
                type_args: Some(call_id),
            },
            args,
            &signature,
            depth,
            out,
        )
    }

    /// The arity and argument relations of one **call or `new` site** against
    /// the one signature the shared query selected for it.
    ///
    /// `site` is the expression whose range anchors a too-many/too-few report
    /// (the call, or the whole `new` expression), `declared` is the
    /// uninstantiated signature when the callee's own declaration is known (it
    /// keeps a parameter's written annotation for the message), and
    /// `site.type_args` is the expression whose **own** explicit type-argument
    /// list the 2558/2344 checks read — the call for a call site, the `new`
    /// expression for a construct site (: a `new` carries its list in
    /// the HIR now, in both the `new C<…>(…)` and the `new C<…>;` spelling).
    pub(super) fn check_call_relation(
        &self,
        index: usize,
        site: RelationSite<'_>,
        args: &[ExprId],
        signature: &FunctionSig,
        depth: usize,
        out: &mut Vec<Diagnostic>,
    ) -> Outcome {
        let declared_signature = site.declared.unwrap_or(signature);
        let params = &signature.params;
        let trailing_rest = params.last().is_some_and(|param| param.rest);
        let interior_rest = params
            .get(..params.len().saturating_sub(1))
            .is_some_and(|head| head.iter().any(|param| param.rest));
        let minimum = params
            .iter()
            .rposition(|param| !param.optional && !param.rest)
            .map_or(0, |position| position + 1);
        let maximum = if trailing_rest {
            usize::MAX
        } else {
            params.len()
        };
        // `f(...xs)` hides both the count and the types of the arguments the
        // spread expands to; the reference reports its own 2556 for the
        // non-rest shapes, so no arity relation is provable here.
        let spread = args
            .iter()
            .any(|argument| matches!(self.expr(index, *argument), Some(Expr::Spread(_))));
        let arity = if interior_rest || spread {
            Arity::Fits
        } else {
            call_arity(args.len(), minimum, maximum)
        };
        // The type-argument list is related to the callee's *declared*
        // parameters, never to the instantiated signature: a wrong count and
        // a violated constraint are both reports about the call's own syntax,
        // and the reference still relates the call's type to its context
        // afterwards (`const bad: string = pair<number>(1, 2);` is its 2322
        // *and* its 2558). Argument relations are what a failing type-argument
        // list suppresses: the reference never pairs an argument with a
        // parameter it could not instantiate.
        //
        // The precedence between those reports is the reference's (probed
        // against DevEco 26.0.0.821 / TS 4.9.5 strict, 2026-09-21): a wrong
        // *count* is reported before the call's arity is considered
        // (`id<number, string>()` is one 2558, no 2554), while a violated
        // *constraint* only surfaces once the arity fits (`f<string>()`
        // against `f<T extends number>(x: T)` is one 2554, no 2344).
        if let Some(call_id) = site.type_args
            && self.check_type_argument_count(index, call_id, out)
        {
            self.walk_arguments_without_target(index, args, depth, out);
            return Outcome::Unchecked;
        }
        let mut fired = false;
        // Too few: one diagnostic anchored on the whole call, before the
        // arguments it names.
        if arity == Arity::Missing
            && let Some(range) = self.expr_range(index, site.site)
        {
            // A rest parameter has no upper bound, and the reference words
            // that case "at least N" (2555) instead of the "N-M" range.
            let (code, expected) = if trailing_rest {
                (
                    DiagnosticCode::TypeArgumentCountAtLeast,
                    format!("at least {minimum}"),
                )
            } else {
                (
                    DiagnosticCode::TypeArgumentCount,
                    arity_text(minimum, maximum),
                )
            };
            out.push(Diagnostic::new(
                code,
                Severity::Error,
                range,
                format!("Expected {expected} arguments, but got {}.", args.len()),
            ));
            fired = true;
        }
        if arity != Arity::Fits {
            // A failing count short-circuits the argument-to-parameter
            // relation: the reference reports the count alone — `f(() =>
            // 'x', 1)` against a one-parameter callee is a single 2554, while
            // the same arrow at the exact arity reports its body mismatch.
            // The argument expressions are still walked (without a
            // contextual target, which is what the relation would have
            // supplied), so a nested call's own diagnostics survive:
            // `f(h(), 1)` reports `h`'s arity *and* the outer count.
            let before = out.len();
            for argument in args {
                self.walk(index, *argument, Targets::default(), depth + 1, out);
            }
            if arity == Arity::Excess
                && let Some(range) = self.excess_range(index, args, maximum)
            {
                out.push(Diagnostic::new(
                    DiagnosticCode::TypeArgumentCount,
                    Severity::Error,
                    range,
                    format!(
                        "Expected {} arguments, but got {}.",
                        arity_text(minimum, params.len()),
                        args.len()
                    ),
                ));
                fired = true;
            }
            // A recovered call without a range for its count (or for its
            // excess arguments) stays `Unchecked`: the count is provably
            // wrong but has no anchor, so an enclosing relation may still
            // report instead of this call claiming the failure.
            return if fired || out.len() > before {
                Outcome::Reported
            } else {
                Outcome::Unchecked
            };
        }

        if let Some(call_id) = site.type_args
            && self.check_type_argument_constraints(index, call_id, out)
        {
            self.walk_arguments_without_target(index, args, depth, out);
            return Outcome::Unchecked;
        }

        for (position, argument) in args.iter().enumerate() {
            let parameter = if position < params.len() {
                position
            } else if trailing_rest {
                params.len() - 1
            } else {
                // Excess arguments carry their own 2554 above; the reference
                // never relates them to a parameter type.
                break;
            };
            let param = params[parameter];
            let rest_element = param.rest && parameter + 1 == params.len();
            let Some(param_ty) = (if rest_element {
                self.rest_element_ty(param.ty)
            } else {
                Some(param.ty)
            }) else {
                continue;
            };
            // The declared annotation is only faithful while the parameter
            // type is the one the source wrote: an instantiated parameter
            // must render from its substituted type (`T` is `number` now),
            // and an untouched one keeps the annotation so a union target
            // still prints in source order.
            let substituted = match declared_signature.params.get(parameter) {
                Some(declared) if rest_element => {
                    self.rest_element_ty(declared.ty) != Some(param_ty)
                }
                Some(declared) => declared.ty != param.ty,
                None => true,
            };
            // An instantiated parameter renders from its substituted type,
            // except when the caller wrote a type argument for exactly that
            // type parameter: then the argument's own annotation is the
            // faithful spelling (`id<number | string>(…)` keeps the source's
            // member order, which canonicalizing the union would lose).
            let substituted_annotation = substituted.then(|| {
                let call_id = site.type_args?;
                declared_signature
                    .params
                    .get(parameter)
                    .and_then(|declared| {
                        self.type_argument_annotation(
                            index,
                            call_id,
                            declared.ty,
                            rest_element,
                            param_ty,
                        )
                    })
            });
            let expected = if rest_element {
                self.rest_element_target(
                    index,
                    site.callee,
                    parameter,
                    param_ty,
                    substituted,
                    substituted_annotation.flatten(),
                )
            } else {
                self.parameter_target(
                    index,
                    site.callee,
                    parameter,
                    param_ty,
                    substituted,
                    substituted_annotation.flatten(),
                )
            };
            // The reference reports at most one *relation* diagnostic per
            // call: the first argument whose relation to its parameter fails
            // stops the rest of the argument list (`f('x', 'y')` against two
            // `number` parameters reports `'x'` alone, and a nested
            // array-element or object-property failure in an earlier argument
            // stops a later 2345 too, because the literal's relation is what
            // failed).
            //
            // A nested **call**'s own report is not that relation. The
            // reference still relates the call's (declared or recovered) type
            // to the parameter and can report its own 2345, or go on to a
            // later argument: `f(h(), 'x')` with `h(a: number): number` is the
            // reference's 2554 on `h()` *and* its 2345 on `'x'`, and with
            // `h(a: number)` (a `void` return) its 2345 on `h()` *and* the
            // 2554 on `h()`. Both are probes against DevEco 26.0.0.821 /
            // TS 4.9.5 strict and pinned by
            // `a_nested_calls_report_does_not_suppress_the_outer_relation`.
            let mut related = self.expr(index, *argument);
            while let Some(Expr::Paren(inner)) = related {
                related = self.expr(index, *inner);
            }
            let nested_call = matches!(related, Some(Expr::Call { .. }));
            match self.walk(
                index,
                *argument,
                Targets {
                    expected: Some(expected),
                    ret: None,
                },
                depth + 1,
                out,
            ) {
                Outcome::Reported if !nested_call => return Outcome::Reported,
                Outcome::Checked => continue,
                Outcome::Unchecked | Outcome::Reported => {}
            }
            let Some(argument_ty) = self.expr_ty(index, *argument) else {
                continue;
            };
            // `undefined` is what an omitted argument is, so it is legal for
            // an optional parameter and for any parameter whose type already
            // accepts it (`string | undefined`, `void`, `unknown`). For a
            // required parameter that does not, it is the reference's 2345.
            if self
                .types
                .with_data(argument_ty, |data| matches!(data, TyData::Undefined))
                && (param.optional
                    || is_assignable(self.types, argument_ty, param_ty) != Verdict::NotAssignable)
            {
                continue;
            }
            if !self.definitely_incompatible(
                argument_ty,
                param_ty,
                self.decided_read(index, *argument),
            ) {
                continue;
            }
            let Some(message) = self.argument_message(argument_ty, expected) else {
                continue;
            };
            if let Some(range) = self.expr_range(index, *argument) {
                out.push(Diagnostic::new(
                    DiagnosticCode::TypeArgumentNotAssignable,
                    Severity::Error,
                    range,
                    message,
                ));
                return Outcome::Reported;
            }
        }
        Outcome::Unchecked
    }

    /// Array-literal elements against the contextual element type (2322 at
    /// the element, target = the element type). Tuple contexts check
    /// element-wise by position.
    pub(super) fn check_array(
        &self,
        index: usize,
        elements: &[ExprId],
        targets: Targets,
        depth: usize,
        out: &mut Vec<Diagnostic>,
    ) -> Outcome {
        let expected = targets.expected;
        let element_context = expected.and_then(|expected| {
            self.types.with_data(expected.ty, |data| match data {
                TyData::Array(element) => Some(Expected {
                    ty: *element,
                    annotation: expected.annotation.and_then(|annotation| {
                        self.narrow(annotation, |this, type_ref| {
                            this.array_element_ref(annotation.owner, type_ref)
                        })
                    }),
                    missing_anchor: None,
                }),
                // `Array<T>` interns as a named reference, not as `T[]`; its
                // type argument is the element context the reference uses
                // (`const bad: Array<number> = ['x']` → 2322 at `'x'`).
                TyData::Reference(reference)
                    if matches!(reference.path.as_ref(), "Array" | "ReadonlyArray") =>
                {
                    let element = *reference.args.first()?;
                    Some(Expected {
                        ty: element,
                        annotation: expected.annotation.and_then(|annotation| {
                            self.narrow(annotation, |this, type_ref| {
                                this.array_element_ref(annotation.owner, type_ref)
                            })
                        }),
                        missing_anchor: None,
                    })
                }
                _ => None,
            })
        });
        let tuple_context = expected.and_then(|expected| {
            self.types.with_data(expected.ty, |data| match data {
                TyData::Tuple(fields) => Some((fields.clone(), expected.annotation)),
                _ => None,
            })
        });
        let contextual = element_context.is_some() || tuple_context.is_some();

        let mut fired = false;
        for (position, element) in elements.iter().enumerate() {
            let target = element_context.or_else(|| {
                let (fields, annotation) = tuple_context.as_ref()?;
                let field = fields.get(position)?;
                Some(Expected {
                    ty: field.ty,
                    annotation: annotation.and_then(|annotation| {
                        self.narrow(annotation, |this, type_ref| {
                            this.tuple_field_ref(annotation.owner, type_ref, position)
                        })
                    }),
                    missing_anchor: None,
                })
            });
            let Some(target) = target else {
                self.walk(
                    index,
                    *element,
                    Targets {
                        expected: None,
                        ret: targets.ret,
                    },
                    depth + 1,
                    out,
                );
                continue;
            };
            let element_targets = Targets {
                expected: Some(target),
                ret: None,
            };
            match self.walk(index, *element, element_targets, depth + 1, out) {
                Outcome::Reported => {
                    fired = true;
                    continue;
                }
                Outcome::Checked => continue,
                Outcome::Unchecked => {}
            }
            let Some(source) = self.expr_ty(index, *element) else {
                continue;
            };
            if !self.definitely_incompatible(source, target.ty, self.decided_read(index, *element))
            {
                continue;
            }
            let Some(message) = self.relation_message(
                index,
                *element,
                source,
                target,
                self.read_declaration(index, *element, source),
            ) else {
                continue;
            };
            if let Some(range) = self.expr_range(index, *element) {
                out.push(Diagnostic::new(
                    DiagnosticCode::TypeNotAssignable,
                    Severity::Error,
                    range,
                    message,
                ));
                fired = true;
            }
        }
        if fired {
            Outcome::Reported
        } else if contextual {
            // Every element was compared with its contextual type; the
            // literal as a whole adds nothing the reference would print (it
            // reports the innermost failing expression, and an unfaithful
            // whole-literal rendering is worse than silence).
            Outcome::Checked
        } else {
            Outcome::Unchecked
        }
    }

    /// Object-literal relation against an *inline* object type: property
    /// types (2322 at the value), excess properties (2322 at the offending
    /// property, with the TS suffix), and missing required properties
    /// (2741/2739/2740 at the binding name).
    ///
    /// The precedence and multiplicity mirror the reference (verified against
    /// TS 4.9.5 strict):
    ///
    /// 1. a failing property type is the only report for that literal
    ///    (`{ x: 'a', y: 2 }` against `{ x: number }` reports `x` alone);
    /// 2. otherwise an excess property is reported **once**, naming the first
    ///    excess property in source order, and the missing-property report is
    ///    suppressed (`{ y: 1, z: 2 }` against `{ x: number }`);
    /// 3. otherwise the missing required properties are reported once: 2741
    ///    for one, 2739 for two to five, 2740 for six or more.
    ///
    /// Named-type targets never reach here (they intern as `Reference`).
    pub(super) fn check_object(
        &self,
        index: usize,
        id: ExprId,
        members: &[ObjectMember],
        targets: Targets,
        depth: usize,
        out: &mut Vec<Diagnostic>,
    ) -> Outcome {
        let Some(source_ty) = self.expr_ty(index, id) else {
            return Outcome::Unchecked;
        };
        let target = targets.expected.filter(|expected| {
            self.types
                .with_data2(expected.ty, source_ty, |expected_data, source_data| {
                    // An open source literal (`{ ...base, x: 'a' }`) still has
                    // its named members checked against the target's, so
                    // openness is deliberately ignored here.
                    matches!(expected_data, TyData::ObjectLiteral(..))
                        && matches!(source_data, TyData::ObjectLiteral(..))
                })
        });
        let Some(target) = target else {
            for member in members {
                self.walk(
                    index,
                    member.value,
                    Targets {
                        expected: None,
                        ret: targets.ret,
                    },
                    depth + 1,
                    out,
                );
            }
            return Outcome::Unchecked;
        };

        let check = check_object_literal(self.types, source_ty, target.ty);
        let mut fired = false;

        // 1. Property types first: the reference reports the innermost
        //    failure and drops the whole-literal clauses when one exists.
        let types = self.types;
        types.with_data(target.ty, |target_data| {
        let TyData::ObjectLiteral(target_props, _, _, _) = target_data else {
            return Outcome::Checked;
        };
        for target_prop in target_props {
            let Some(member) = members
                .iter()
                .find(|member| member.name.as_deref() == Some(target_prop.name.as_ref()))
            else {
                continue;
            };
            let property = Expected {
                ty: target_prop.ty,
                annotation: target.annotation.and_then(|annotation| {
                    self.narrow(annotation, |this, type_ref| {
                        this.object_property_ref(
                            annotation.owner,
                            type_ref,
                            target_prop.name.as_ref(),
                        )
                    })
                }),
                missing_anchor: None,
            };
            let property_targets = Targets {
                expected: Some(property),
                ret: None,
            };
            match self.walk(index, member.value, property_targets, depth + 1, out) {
                Outcome::Reported => {
                    fired = true;
                    continue;
                }
                Outcome::Checked => continue,
                Outcome::Unchecked => {}
            }
            let Some(source_prop_ty) = self.expr_ty(index, member.value) else {
                continue;
            };
            // `a?: T` is `T | undefined` under strictNullChecks, so an
            // explicit `undefined` value fits an optional property while the
            // same value against `a: T` keeps its 2322. The
            // guards below still decide whether a *failing* relation is
            // definite enough to publish.
            if target_prop.optional
                && is_assignable_to_optional_property(self.types, source_prop_ty, target_prop.ty)
                    != Verdict::NotAssignable
            {
                continue;
            }
            if !self.definitely_incompatible(
                source_prop_ty,
                target_prop.ty,
                self.decided_read(index, member.value),
            ) {
                continue;
            }
            let Some(message) = self.relation_message(
                index,
                member.value,
                source_prop_ty,
                property,
                self.read_declaration(index, member.value, source_prop_ty),
            ) else {
                continue;
            };
            // The reference anchors a property-type report at the property
            // *name* (baseline `obj-wrong-prop-type`: `x` at 44..45), not at
            // the value expression.
            let anchor = member
                .name_range
                .or_else(|| self.expr_range(index, member.value));
            if let Some(range) = anchor {
                out.push(Diagnostic::new(
                    DiagnosticCode::TypeNotAssignable,
                    Severity::Error,
                    range,
                    message,
                ));
                fired = true;
            }
        }
        if fired {
            return Outcome::Reported;
        }

        // 2/3. Excess properties and missing required properties. The message
        //      renders the *literal* from the lowered members, because the
        //      interned object type is canonicalized by name and the
        //      reference prints source order.
        let source_text = self.render_object_literal(index, members, 0);
        let target_text = self.render_target(target);
        if let (Some(source_text), Some(target_text)) = (&source_text, &target_text)
            && !self.contains_type_parameter(target.ty)
        {
            if let Some(member) = members.iter().find(|member| {
                member
                    .name
                    .as_deref()
                    .is_some_and(|name| check.excess.iter().any(|excess| excess == name))
            }) {
                let name = member.name.as_deref().unwrap_or_default();
                out.push(Diagnostic::new(
                    DiagnosticCode::TypeNotAssignable,
                    Severity::Error,
                    member.range,
                    format!(
                        "Type '{source_text}' is not assignable to type '{target_text}'.\n  Object literal may only specify known properties, and '{name}' does not exist in type '{target_text}'."
                    ),
                ));
                return Outcome::Reported;
            }
            if !check.missing.is_empty()
                && let Some(anchor) = target.missing_anchor.or_else(|| self.expr_range(index, id))
            {
                let names = self.missing_in_order(target, &check.missing);
                out.push(Diagnostic::new(
                    missing_code(names.len()),
                    Severity::Error,
                    anchor,
                    missing_message(&names, source_text, target_text),
                ));
                return Outcome::Reported;
            }
        }
        Outcome::Checked
        })
    }

    /// Missing required property names in the reference's order: the target
    /// annotation's declaration order. The interned object type is
    /// canonicalized by name, so only the annotation preserves it; a target
    /// without one of its own (a parameter's inline object type, whose
    /// [`Expected`] carries no [`TypeRefId`]) keeps the canonical order.
    pub(super) fn missing_in_order(&self, target: Expected, missing: &[String]) -> Vec<String> {
        let declaration_order = target.annotation.and_then(|annotation| {
            let Some(TypeRef::Object { props, .. }) =
                self.type_ref(annotation.owner, annotation.type_ref)
            else {
                return None;
            };
            Some(props)
        });
        let mut out: Vec<String> = Vec::with_capacity(missing.len());
        if let Some(props) = declaration_order {
            for (name, _, optional) in props {
                if *optional {
                    continue;
                }
                let Some(name) = name.as_deref() else {
                    continue;
                };
                if missing.iter().any(|missing| missing == name)
                    && !out.iter().any(|entry| entry == name)
                {
                    out.push(name.to_string());
                }
            }
        }
        for name in missing {
            if !out.iter().any(|entry| entry == name) {
                out.push(name.clone());
            }
        }
        out
    }

    /// TS style rendering of an object literal in *source* order (the
    /// interned object type is canonicalized by name). `None` when any member
    /// cannot be rendered faithfully — a computed or duplicated name, or a
    /// value whose type has no faithful rendering.
    pub(super) fn render_object_literal(
        &self,
        index: usize,
        members: &[ObjectMember],
        depth: usize,
    ) -> Option<String> {
        if depth > MAX_RENDER_DEPTH {
            return None;
        }
        if members.is_empty() {
            return Some("{}".to_string());
        }
        let mut parts = Vec::with_capacity(members.len());
        let mut seen: Vec<&str> = Vec::with_capacity(members.len());
        for member in members {
            let name = member.name.as_deref()?;
            // The type core collapses a duplicated key to its last
            // occurrence, which the source text cannot reproduce.
            if seen.contains(&name) {
                return None;
            }
            seen.push(name);
            let text = match self.expr(index, member.value) {
                Some(Expr::Object(nested)) => {
                    self.render_object_literal(index, nested, depth + 1)?
                }
                _ => self.render_ty(self.expr_ty(index, member.value)?, true)?,
            };
            parts.push(format!("{name}: {text};"));
        }
        Some(format!("{{ {} }}", parts.join(" ")))
    }

    /// Whole-expression fallback: `is_assignable` plus the 2322 message.
    pub(super) fn check_whole(
        &self,
        index: usize,
        id: ExprId,
        target: Expected,
        anchor: Option<TextRange>,
        out: &mut Vec<Diagnostic>,
    ) {
        let Some(source) = self.expr_ty(index, id) else {
            return;
        };
        if !self.definitely_incompatible(source, target.ty, self.decided_read(index, id)) {
            return;
        }
        let Some(message) = self.relation_message(
            index,
            id,
            source,
            target,
            self.read_declaration(index, id, source),
        ) else {
            return;
        };
        let Some(range) = anchor else {
            return;
        };
        out.push(Diagnostic::new(
            DiagnosticCode::TypeNotAssignable,
            Severity::Error,
            range,
            message,
        ));
    }

    /// The **return** relation for a callable's expression body:
    /// the value-form relation the `return` statement's arm applies, so a
    /// callable that wrote `: T` relates its body to `T` whether the body is
    /// an expression or a block.
    ///
    /// [`Context::check_whole`] cannot answer it: its union guard refuses
    /// exactly the union that straddles its target, which is the
    /// possibly-undefined read this rule exists for ([`Context::return_relation_is_definite`]).
    pub(super) fn check_return_relation(
        &self,
        index: usize,
        id: ExprId,
        target: Expected,
        anchor: Option<TextRange>,
        out: &mut Vec<Diagnostic>,
    ) {
        let Some(source) = self.expr_ty(index, id) else {
            return;
        };
        if !self.return_relation_is_definite(index, id, source, target.ty) {
            return;
        }
        let Some(message) = self.relation_message(
            index,
            id,
            source,
            target,
            self.read_declaration(index, id, source),
        ) else {
            return;
        };
        let Some(range) = anchor else {
            return;
        };
        out.push(Diagnostic::new(
            DiagnosticCode::TypeNotAssignable,
            Severity::Error,
            range,
            message,
        ));
    }

    /// The assignment relation: the type stage's first batch of
    /// assignment-family checks.
    ///
    /// Exactly one reference rule applies per plain `=` assignment, decided by
    /// the target's shape:
    ///
    /// * **2322** — the target *is* something writable (a reference, a
    ///   non-optional property access, or a non-optional element access) and
    ///   the value's type is not assignable to the target's declared type.
    ///   Anchored on the whole target expression, which is what the reference
    ///   anchors on: it passes `node.left` as the error node
    ///   (`checkAssignmentOperator`). The target's declared type is read from
    ///   inference's own result for the target expression, so a binding, an
    ///   inline object property and an array element all take one path.
    /// * **2364** — the target can never be an assignment target: a literal, a
    ///   call, a `new` expression, a conditional, a template, an
    ///   arrow/function expression, or bare `this`. Unconditional, like the
    ///   reference: the report is about the assignment's shape, not its types.
    ///
    /// # Reference evidence (DevEco 26.0.0.821 / TS 4.9.5 strict)
    ///
    /// Collected 2026-09-29 with the committed read-only driver and the
    /// installed opt-in toolchain (`HAPX_DEVECO_ROOT` points at the IDE root,
    /// whose `tools/node`, bundled customized TypeScript and
    /// `sdk/default/openharmony/ets` are all present):
    ///
    /// ```text
    /// node crates/arkts/lsp/tests/reference/types/type_oracle.js \
    ///   --typescript "$ROOT/plugins/openharmony/ace-server/node_modules/typescript/lib/typescript.js" \
    ///   --sdk "$ROOT/sdk/default/openharmony/ets" < assignment-cases.json
    /// ```
    ///
    /// ```text
    /// rule  code  anchor            source
    /// ----  ----  --------------    ------------------------------------------
    /// 2322  2322  `x`               let x: number;\nx = 'a';
    /// 2322  2322  `o.x`             const o: { x: number } = { x: 1 };\no.x = 'a';
    /// 2322  2322  `xs[0]`           const xs: number[] = [];\nxs[0] = 'a';
    /// 2322  2322  `(x)`             let x: number = 1;\n(x) = 'a';
    /// 2322  2322  `x`               let x: string | number;\nx = true;
    /// 2322  2322  `x`               let x: number = 1;\nx = undefined;
    /// 2322  2322  `x`               let x: string = 'a';\nx = null;
    /// 2364  2364  `f()`             function f(): number { return 1; }\nf() = 1;
    /// 2364  2364  `1`               1 = 2;
    /// 2364  2364  `new C()`         class C {}\nnew C() = 1;
    /// 2364  2364  `this`            class C { m() { this = 1; } }
    /// 2364  2364  `` `x` ``         `x` = 1;
    /// 2364  2364  `(() => 1)`       (() => 1) = 2;
    /// 2364  2364  `(f())`           function f(): number { return 1; }\n(f()) = 1;
    /// ```
    ///
    /// The target-shaped messages are the declarator ones verbatim:
    /// `Type 'string' is not assignable to type 'number'.`, and 2364's message
    /// is the reference's fixed sentence.
    ///
    /// # Deliberately not covered (fail closed, no diagnostic)
    ///
    /// Every bullet below is a *missing* diagnostic the reference does report,
    /// not reference silence; each is recorded in the module docs:
    ///
    /// * **Compound assignment operators** (`+=`, `-=`, `??=`, `||=`, `&&=`,
    ///   ...). The body HIR carries a distinct [`BinOp`] variant for every
    ///   spelling, and the walk only enters this rule for the plain
    ///   [`BinOp::Assign`]. The rule is genuinely different: the reference
    ///   relates the *compound operation's result type* to the target, so
    ///   `let x: number; x += 'a';` is a 2322 while `let s: string; s += 1;`
    ///   is silent (string concatenation). Relating the right operand directly
    ///   would fabricate that second 2322, so the whole family stays silent
    ///   here until inference types compound assignments.
    /// * **Optional property/element targets** (`o?.x = 1`, `xs?.[0] = 1`):
    ///   the reference reports its own 2779 ("may not be an optional property
    ///   access"), a different rule this stage does not own.
    /// * **Destructuring targets** (`[a, b] = …`, `({ a } = …)`) and every
    ///   other shape not proven above: reporting the relation would need
    ///   element-wise target positions, which the HIR does not carry.
    /// * **Named targets** (`let x: Id; x = true;` with `type Id = …`): the
    ///   target interns as a reference, so [`Context::definitely_incompatible`]
    ///   refuses it (P4.5 structural resolution).
    /// * **Read-only members**: the reference reports 2540 ("Cannot assign to
    ///   'id' because it is a read-only property") and *suppresses* the 2322;
    ///   the type core does not model `readonly`, so a mismatched value against
    ///   a read-only member whose declared type this stage can resolve is
    ///   reported here as a 2322 where the reference reports 2540. The
    ///   value-matching case is silent in both (the relation holds), so the
    ///   divergence only reaches code the reference already rejects.
    /// * **A tuple element target** (`const t: [number, string] = …; t[0] =
    ///   'x';`): [`Context`]'s element lookup has no tuple case, so the target
    ///   type is a recovery sentinel and the relation stays silent (a missing
    ///   diagnostic, never a guessed one).
    /// * **Assignment to a `const` binding** (`const x = 1; x = 2;`): the
    ///   reference reports 2588 ("Cannot assign to 'x' because it is a
    ///   constant") and no 2322. The binding's declaration kind is not
    ///   reachable from the type stage (name resolution owns it), so where the
    ///   value does not fit the target's inferred type the mismatch is reported
    ///   here as a 2322 at the same target instead of the 2588; where the
    ///   declared type does match (`const x: number = 1; x = 2;`) this stage is
    ///   silent, which is where the 2588 is lost. Both inputs are already
    ///   rejected by the reference, and the code — not the location — is what
    ///   differs.
    /// * **A narrowed union source**: `let v: string | boolean = 'a'; x = v;`
    ///   prints the declared union (`boolean | string`) where the reference
    ///   prints the member flow narrowing kept (`string`). The rule, code and
    ///   anchor agree; P4.6 owns the narrowing.
    /// * **Class/struct member bodies** (`this.n = 'a'` in a method): member
    ///   scopes own no def yet, so the assignment is never lowered.
    /// * An assignment whose message cannot be rendered faithfully stays
    ///   silent, like every other relation here; and a union target reached
    ///   without an annotation (a binding, not a member) renders in the
    ///   canonical interned order, so `let x: string | number; x = true;`
    ///   may print `number | string` where the reference prints the source
    ///   order.
    pub(super) fn check_assignment(
        &self,
        index: usize,
        target: ExprId,
        value: ExprId,
        out: &mut Vec<Diagnostic>,
    ) {
        // The anchor is the *whole* target expression, parentheses included
        // (probe `(x) = 'a'` and `(f()) = 1`).
        let Some(range) = self.expr_range(index, target) else {
            return;
        };
        match self.classify_assignment_target(index, target) {
            AssignmentTarget::Invalid => {
                out.push(Diagnostic::new(
                    DiagnosticCode::TypeInvalidAssignmentTarget,
                    Severity::Error,
                    range,
                    INVALID_ASSIGNMENT_TARGET_MESSAGE,
                ));
            }
            AssignmentTarget::Writable => {
                let (Some(flow_ty), Some(value_ty)) =
                    (self.expr_ty(index, target), self.expr_ty(index, value))
                else {
                    return;
                };
                // The reference splits the two questions a target answers: a
                // *read* observes the flow type, while an **assignment** relates
                // the value to the target's **declared** type.
                // `function f(v: number | undefined = 1): void { v = undefined;
                // }` is legal for exactly that reason — the declaration admits
                // `undefined` even though a later `return v` observes `number`.
                // The same split holds for a **member** target:
                // `if (!C.instance) { C.instance = new C(); }` reads `never` in
                // the branch, but the write is related to the property's
                // declared `C`, so reading the narrowed type here would relate a
                // legitimate value to `never`.
                let declared = self.assignment_declared_ty(index, target);
                let target_ty = declared.unwrap_or(flow_ty);
                if !self.definitely_incompatible(
                    value_ty,
                    target_ty,
                    self.decided_read(index, value),
                ) {
                    return;
                }
                // The failure's printed target is the declared type when the
                // value is nullish (there is no member a nullish value could
                // belong to, and the reference prints the whole declaration:
                // `Type 'null' is not assignable to type 'number | undefined'.`)
                // and the declared type without its nullish members otherwise
                // (`Type 'string' is not assignable to type 'number'.`). Both
                // spellings are measured and pinned in `tests/analysis/flow_narrowing.rs`;
                // a source that is neither nullish nor a member of the
                // declaration keeps the declaration's own text.
                let printed = match declared {
                    Some(declared) if !self.is_nullish(value_ty) => {
                        crate::analysis::ty::without_nullish(self.types, declared)
                    }
                    _ => target_ty,
                };
                let expected = Expected {
                    ty: printed,
                    annotation: self.read_declaration(index, target, printed),
                    missing_anchor: None,
                };
                let Some(message) = self.relation_message(
                    index,
                    value,
                    value_ty,
                    expected,
                    self.read_declaration(index, value, value_ty),
                ) else {
                    return;
                };
                out.push(Diagnostic::new(
                    DiagnosticCode::TypeNotAssignable,
                    Severity::Error,
                    range,
                    message,
                ));
            }
            // The reference has a rule for these, this stage does not: no
            // diagnostic rather than a guessed one.
            AssignmentTarget::OptionalAccess | AssignmentTarget::Unsupported => {}
        }
    }

    /// The `as` assertion relation.
    ///
    /// The reference (TypeScript 4.9's `checkAssertionWorker`, the rule
    /// DevEco publishes as 2846) compares the assertion's target type with the
    /// operand's type **after** `getBaseTypeOfLiteralType`/`getWidenedType`,
    /// and reports when the two are related in neither direction. This stage
    /// reads that relation from the shared assignability verdict
    /// ([`is_assignable`]) in both directions rather than growing a second
    /// relation:
    ///
    /// * a direction that is `Assignable` means the reference is silent, so
    ///   nothing is reported (`v as string` over `string | number`, `'a' as
    ///   string`, `string as 'a'`, `1 as 2`);
    /// * `Verdict::Unknown` is a shape this module cannot decide and never a
    ///   report, exactly like every other caller;
    /// * only **both** directions `NotAssignable` — a proven mismatch in each
    ///   — becomes a diagnostic, which can only lose reports the reference
    ///   makes, never invent one.
    ///
    /// The anchor is the **whole assertion expression** with its operand's
    /// parentheses and the written type, which is the reference's anchor: the
    /// committed baseline records `2846@39..50` on `v as number`
    /// (`flow-cast-mistake`), the probe adds `(v) as number` at `39..52` and
    /// the angle spelling `<number>v` at `39..48`, both lowerings of the same
    /// `Expr::Assert`.
    ///
    /// # Fail-closed boundary
    ///
    /// The reference's 2846 carries a second, indented line whenever the
    /// failure comes from a *nested* relation — a union constituent, a type
    /// parameter's constraint, a missing object property, a tuple's element
    /// count, a function's parameter comparison — and that elaboration is a
    /// rule this stage has not reproduced (the very limit
    /// [`Context::not_assignable_message`] records for the 2322 union clause,
    /// where the reference's member-selection rule among several failing
    /// members is not reproduced either). A diagnostic with the wrong message
    /// is worse than a missing one, so only the operand shapes whose reference
    /// failure is measured to be the single-line sentence may report
    /// ([`Context::assertion_operand_is_atomic`]); every aggregate, named
    /// reference, type parameter and recovery sentinel stays silent, and the
    /// rows where the reference does report are registered with their real
    /// polarity, anchor and reason in `tests/analysis/flow_narrowing.rs`.
    pub(super) fn check_assertion_relation(
        &self,
        index: usize,
        id: ExprId,
        inner: ExprId,
        out: &mut Vec<Diagnostic>,
    ) {
        let Some(range) = self.expr_range(index, id) else {
            return;
        };
        // The assertion's own inferred type is the asserted target (inference
        // returns `asserted.unwrap_or(inner_ty)`), and the operand's is the
        // read at this position — already narrowed by the shared flow query
        // when a fact applies, which is what the reference compares too:
        // `if (typeof v === 'string') { … v as number … }` still reports.
        let (Some(source), Some(target)) = (self.expr_ty(index, inner), self.expr_ty(index, id))
        else {
            return;
        };
        if !self.assertion_operand_is_atomic(source) || !self.assertion_operand_is_atomic(target) {
            return;
        }
        let source = self.assertion_operand_widened(source);
        if is_assignable(self.types, source, target) != Verdict::NotAssignable
            || is_assignable(self.types, target, source) != Verdict::NotAssignable
        {
            return;
        }
        let Some(message) = self.assertion_message(source, target) else {
            return;
        };
        out.push(Diagnostic::new(
            DiagnosticCode::TypeAssertionMistake,
            Severity::Error,
            range,
            message,
        ));
    }

    /// Whether the assertion relation may report on this operand shape at all.
    ///
    /// The reference's 2846 appends an elaboration line whenever the failure
    /// arises inside a *nested* relation; reproducing that chain is a rule this
    /// slice does not implement (see [`Context::check_assertion_relation`]).
    /// Only the shapes whose failure is measured as the single-line sentence
    /// are therefore eligible: the primitive scalars, their literals,
    /// `null`/`undefined`/`void`, `object`, and `never` (which is assignable to
    /// everything and so never reaches the relation). `unknown` is inference's
    /// recovery sentinel as well as the top type, so it is rejected by
    /// [`Context::is_recovery`] in the message path and is deliberately absent
    /// from this list.
    ///
    /// Everything else — `Union`, `Intersection`, `Array`, `Tuple`,
    /// `Function`, `ObjectLiteral`, `Reference` (`type N = number` and
    /// interface/class/enum names are **not** expanded by this stage's
    /// inference) and `TypeParameter` — fails closed. Measured against the
    /// read-only TS 4.9.5 probe over a 24×24 operand-kind matrix: inside this
    /// class every reported pair is the head sentence alone, and each pair
    /// outside it that carries a chain is registered in
    /// `tests/analysis/flow_narrowing.rs` with its reference polarity and anchor.
    fn assertion_operand_is_atomic(&self, ty: TyId) -> bool {
        self.types.with_data(ty, |data| {
            matches!(
                data,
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
                    | TyData::BigIntLiteral(_)
            )
        })
    }

    /// The operand type as the assertion relation reads it: TS applies
    /// `getBaseTypeOfLiteralType` before comparing, so a literal operand
    /// compares — and prints — as its base primitive.
    ///
    /// Both halves are measured: `1 as 2` is accepted (both sides widen to
    /// `number`) while `1 as 'a'` reports `Conversion of type 'number' to type
    /// '"a"' …`, and `true as number` prints `boolean`.
    ///
    /// This is deliberately **not** `analysis::infer`'s binding-site widening
    /// (`Infer::widen`): that one also reads the binding's mutability and keeps
    /// a `const` binding's literal, while the assertion position widens
    /// unconditionally — the two rules coincide only for `let`. Union members
    /// are not widened here because a union operand already fails closed in
    /// [`Context::assertion_operand_is_atomic`].
    fn assertion_operand_widened(&self, ty: TyId) -> TyId {
        /// The primitive a literal widens to; `None` is every other shape,
        /// which the relation compares as it stands.
        enum Base {
            Number,
            String,
            Boolean,
            BigInt,
        }
        // The plan is copied out of the arena before any constructor runs:
        // `with_data` holds the interner borrowed, and interning inside it
        // would nest the borrow (the same discipline `Infer::widen` follows).
        let plan = self.types.with_data(ty, |data| match data {
            TyData::NumberLiteral(_) => Some(Base::Number),
            TyData::StringLiteral(_) => Some(Base::String),
            TyData::BoolLiteral(_) => Some(Base::Boolean),
            TyData::BigIntLiteral(_) => Some(Base::BigInt),
            _ => None,
        });
        match plan {
            Some(Base::Number) => self.types.number(),
            Some(Base::String) => self.types.string(),
            Some(Base::Boolean) => self.types.boolean(),
            Some(Base::BigInt) => self.types.bigint(),
            None => ty,
        }
    }

    /// The **declared** type of an assignment target — the type a write is
    /// related to, as opposed to the flow type a read observes.
    ///
    /// Two shapes answer, and both are facts the owning analysis module already
    /// computed:
    ///
    /// * a **plain name** read of an annotated binding reads the pattern's own
    ///   type ([`InferenceResult::declared_reads`]) — the reference relates an
    ///   assignment to the declaration, which is why
    ///   `function f(v: number | undefined = 1) { v = undefined; }` is legal
    ///   while `return v` observes the narrowed `number`;
    /// * a **member** target reads the property's declared type on the
    ///   receiver's type, which inference records before any flow override for
    ///   the path applies ([`InferenceResult::declared_member_reads`], issue
    ///   Inside `if (!C.instance)` the *read* is `never`, but a write is
    ///   related to the declared `C` — reading the narrowed type here relates
    ///   the legitimate `new C()` to `never` and fabricates a TS 2322.
    ///
    /// `None` for an element target (its read type already is the declared
    /// element type), an unannotated binding, or a shape this stage cannot
    /// name; the caller then falls back to the read type, which keeps every
    /// unproven case at its previous, fail-closed reading.
    ///
    /// Parentheses are transparent, exactly like
    /// [`Context::classify_assignment_target`]'s own unwrap, so `(v) = undefined`
    /// reads the same declaration `v = undefined` does and `(o.x) = …` reads the
    /// same member declaration `o.x = …` does.
    fn assignment_declared_ty(&self, index: usize, target: ExprId) -> Option<TyId> {
        let mut current = target;
        for _ in 0..MAX_WALK_DEPTH {
            match self.expr(index, current) {
                Some(Expr::Paren(inner)) => current = *inner,
                _ => break,
            }
        }
        if let Some(declared) = self.results[index]
            .declared_member_reads
            .get(current.index())
            .copied()
            .flatten()
        {
            return Some(declared);
        }
        let pattern = self.declared_pattern(index, current)?;
        self.pattern_ty(index, pattern)
    }

    /// Whether `ty` is, or contains as a union member, `null` or `undefined`
    /// ([`crate::analysis::ty::includes_nullish`]): the assignment message's
    /// target-text split.
    fn is_nullish(&self, ty: TyId) -> bool {
        crate::analysis::ty::includes_nullish(self.types, ty)
    }

    /// What the reference's assignment rules can say about one target
    /// expression, with parentheses unwrapped first (the reference anchors on
    /// the parenthesized target but classifies the inner expression).
    ///
    /// The unwrap is depth-capped like the body walk itself: a lowered body is
    /// already depth-bounded (`analysis::body`'s `MAX_LOWER_DEPTH`), and the
    /// cap keeps this total for a body built by anything else. Past the cap the
    /// target is `Unsupported`, which is silence, never a panic.
    fn classify_assignment_target(&self, index: usize, target: ExprId) -> AssignmentTarget {
        let mut current = target;
        for _ in 0..MAX_WALK_DEPTH {
            match self.expr(index, current) {
                Some(Expr::Paren(inner)) => current = *inner,
                Some(Expr::Name(_)) => return AssignmentTarget::Writable,
                Some(Expr::Member { optional, .. }) | Some(Expr::Element { optional, .. }) => {
                    return if *optional {
                        AssignmentTarget::OptionalAccess
                    } else {
                        AssignmentTarget::Writable
                    };
                }
                // Shapes the reference rejects unconditionally with 2364.
                Some(
                    Expr::Lit(_)
                    | Expr::Call { .. }
                    | Expr::New { .. }
                    | Expr::Cond { .. }
                    | Expr::Template(_)
                    | Expr::TaggedTemplate(_)
                    | Expr::Arrow(_)
                    | Expr::Function(_)
                    | Expr::This,
                ) => return AssignmentTarget::Invalid,
                _ => return AssignmentTarget::Unsupported,
            }
        }
        AssignmentTarget::Unsupported
    }

    /// Whether the plain-assignment HIR node is also spelled `=` in the
    /// source.
    ///
    /// The HIR already carries the spelling as a [`BinOp`] variant, and the
    /// walk only enters this rule for [`BinOp::Assign`], so this check is a
    /// **defensive consistency guarantee** between the lowering and the source,
    /// not the decision point. The gap between the operands holds exactly the
    /// one operator token and its trivia, so the first non-trivia byte decides:
    /// `=` is the plain operator. An unreadable gap (a missing range, a
    /// reversed or out-of-bounds pair) answers `false` as well.
    pub(super) fn is_simple_assignment(&self, index: usize, target: ExprId, value: ExprId) -> bool {
        let (Some(target_range), Some(value_range)) = (
            self.expr_range(index, target),
            self.expr_range(index, value),
        ) else {
            return false;
        };
        let start = u32::from(target_range.end()) as usize;
        let end = u32::from(value_range.start()) as usize;
        let Some(gap) = self.source.get(start..end) else {
            return false;
        };
        first_significant_byte(gap) == Some(b'=')
    }

    /// The missing-return family (TS 2534 / TS 2366 / TS 2355): a callable whose
    /// source wrote an explicit return annotation and whose block body can
    /// *certainly* reach its end is reported at the return type annotation, with
    /// the code chosen by that annotation and the one shared reachability fact
    /// [`crate::analysis::flow::contains_reachable_return`]:
    ///
    /// * **TS 2534** ("A function returning 'never' cannot have a reachable end
    ///   point.") when the written annotation is the `never` keyword and the
    ///   body's end is reachable: the reference has a rule of its own for this
    ///   annotation, and it is the only code this family may report for it.
    ///   A **generator** callable is exempt: its effective return type is its
    ///   `Generator`/`AsyncGenerator`, so the reference answers its `never`
    ///   annotation with TS 2322 and never with 2534 (measured on
    ///   `function* f(): never { }` and its async/statement variants);
    /// * **TS 2366** ("Function lacks ending return statement and return type
    ///   does not include 'undefined'.") when a `return` — with or without a
    ///   value — sits on a path control can take, and
    ///   [`Context::return_admits_undefined`] proves the annotation does not
    ///   admit `undefined`;
    /// * **TS 2355** ("A function whose declared type is neither 'void' nor
    ///   'any' must return a value.") when the body reaches its end with *no*
    ///   reachable `return` at all, and [`Context::return_requires_value`]
    ///   proves the annotation is neither `void` nor `any`. That is the
    ///   reference's `HasExplicitReturn` boundary: the 2355/2366 pair never
    ///   fires on one callable and never borrows the other's code. The measured
    ///   gate is *not* the 2366 one — an annotation that admits `undefined`
    ///   (`function f(): string | undefined { }`) is still a 2355 in the
    ///   reference, while `void`, a union containing `void`, and `any` are
    ///   silent.
    ///
    /// Every clause is fail-closed:
    ///
    /// * the body must be a block (an arrow's expression body always yields a
    ///   value) and [`crate::analysis::flow::falls_through`] must prove a path
    ///   to its end — a provably infinite loop (`while (true)`, `for (;;)`), a
    ///   `with`, a definitely-throwing body, or any shape the bounded flow model
    ///   does not read keeps the callable silent, while a loop that may run
    ///   zero times, an `if`/loop whose condition is a bare `true`/`false`
    ///   literal, a `try` that completes through a handler and an exhaustive
    ///   `switch` are read;
    /// * the annotation is read through [`return_annotation_ty`] before the code
    ///   is chosen, so a `never` annotation can never fall through to the 2355
    ///   gate (which refuses `never` in turn) and a `never` body that always
    ///   leaves cannot borrow the 2534 code;
    /// * the two annotation gates refuse the named or advanced shapes this
    ///   stage cannot enumerate — [`Context::return_admits_undefined`] for
    ///   2366, [`Context::return_requires_value`] for 2355. A local `type`
    ///   alias is no longer one of them: the annotation is read through
    ///   [`return_annotation_ty`], the one entry that expands a module-level
    ///   alias (chains and intersections descended, a bare type parameter
    ///   interned in the callable's own scope), so `type Maybe = string | null`
    ///   reports TS 2366 like the written union would, `type Maybe =
    ///   string | undefined` stays silent, and `function f<T>(x: T): T` reports
    ///   whatever its constraint. The relation and display readings keep the
    ///   alias name. Where the reference still resolves a name this stage
    ///   refuses — a `: Promise<number>` async form, the `: unknown` spelling
    ///   (whose written `unknown` shares one interned variant with `any` and
    ///   with the inference sentinel), a generic alias, or a bare type
    ///   parameter on the TS 2355 side — the native answer is a measured
    ///   **false negative**, registered with its real reference answer in
    ///   `tests/analysis/flow_narrowing.rs`.
    ///
    /// The alias-expanding reading is computed **after** the flow gates, so
    /// the interning work happens only for a callable the rule is about to
    /// report on.
    pub(super) fn check_ending_return(
        &self,
        index: usize,
        annotation: TypeRefId,
        body: ExprId,
        type_params: &[TypeParamDecl],
        is_generator: bool,
        out: &mut Vec<Diagnostic>,
    ) {
        if !matches!(self.expr(index, body), Some(Expr::Block(_))) {
            return;
        }
        let def = self.def(index);
        let mut expr_ty = |expression: ExprId| self.expr_ty(index, expression);
        if !crate::analysis::flow::falls_through(&def.body, body, self.types, &mut expr_ty) {
            return;
        }
        // The alias-expanding reading replaces the inference surface's plain
        // annotation type for every gate of the family: an annotation that
        // resolves to a module-level `type` alias is read through to what the
        // reference resolves it to, while every other shape keeps the same
        // lowering the shared `ret_ty` carried before.
        let ret_ty = return_annotation_ty(self.map, index, annotation, type_params, self.types);
        let Some(range) = def.source_map.type_ref_range(annotation) else {
            return;
        };
        // `never` is answered by its own rule, before the 2355/2366 split: the
        // reference reports TS 2534 on the annotation for any reachable end and
        // never files the body under either sibling code. The rule is about the
        // keyword the source wrote: the reference resolves an alias to `never`
        // and reports TS 2534 on it (measured), but this stage reads only the
        // written keyword and stays silent — a registered fail-closed miss.
        //
        // A generator's effective return type is its `Generator`/`AsyncGenerator`
        // rather than the written annotation, so the reference takes its 2322
        // path there and never reports 2534 (, measured on
        // `function* f(): never { }` and its async/statement variants). The
        // family stays silent for that shape: 2534 would accuse the annotation
        // of being the callable's end type, which is exactly what a generator
        // is not.
        let written_never = self
            .source
            .get(usize::from(range.start())..usize::from(range.end()))
            == Some("never");
        if !is_generator
            && written_never
            && self
                .types
                .with_data(ret_ty, |data| matches!(data, TyData::Never))
        {
            out.push(Diagnostic::new(
                DiagnosticCode::TypeFunctionNeverHasReachableEnd,
                Severity::Error,
                range,
                "A function returning 'never' cannot have a reachable end point.",
            ));
            return;
        }
        // One shared reachability fact splits the family: any `return` on a
        // path control can take — bare or valued — makes the body a 2366 one;
        // a body that never returns is 2355. A `return` the body's own control
        // flow cannot reach (a dead loop, a statement after a `throw`) does
        // not count, exactly like the reference's flag.
        if crate::analysis::flow::contains_reachable_return(&def.body, body) {
            if self.return_admits_undefined(ret_ty) {
                return;
            }
            out.push(Diagnostic::new(
                DiagnosticCode::TypeFunctionLacksEndingReturn,
                Severity::Error,
                range,
                "Function lacks ending return statement and return type does not include 'undefined'.",
            ));
        } else if self.return_requires_value(ret_ty) {
            out.push(Diagnostic::new(
                DiagnosticCode::TypeFunctionMustReturnValue,
                Severity::Error,
                range,
                "A function whose declared type is neither 'void' nor 'any' must return a value.",
            ));
        }
    }

    /// Whether the TS 2355 gate accepts a return annotation: the reference
    /// measures the gate against the *written* annotation's identity, not its
    /// value set — only `void` and `any` are exempt (a `number` that can be
    /// produced by falling off the end is still accused). Primitives,
    /// literals, `null`, `undefined`, `object`, arrays, tuples, function
    /// types and object literals all require a value; a union requires one
    /// only when *every* member does, because the reference's exemption
    /// propagates through a written union member (`number | void` and the
    /// `any`-absorbed unions are silent, `string | undefined` is not).
    ///
    /// The refusals are fail-closed, each with its measured reference answer
    /// (read-only `type_oracle.js` session against the customized TypeScript
    /// `4.9.5-h1.AllScenario.devecostudio.r578`, `compilerSha256` byte-equal
    /// to the blessed baseline's identity — see the provenance note in
    /// `tests/analysis/flow_narrowing.rs`):
    ///
    /// * [`TyData::Unknown`]: `any` is silent in the reference (agreement);
    ///   a *written* `: unknown` reports TS 2355, but `analysis::infer`
    ///   interns both spellings into this one variant, and it is also the
    ///   sentinel an unresolved annotation degrades to — reporting would
    ///   fabricate a diagnostic on the sentinel, so the whole variant stays
    ///   silent and the `: unknown` answer is a registered false negative;
    /// * [`TyData::Error`]: a recovery shape no diagnostic may rest on;
    /// * [`TyData::Void`]: exempt by the reference's own message;
    /// * [`TyData::Never`]: the reference answers a fall-through `never` body
    ///   with TS 2534, never with 2355; [`Context::check_ending_return`] reports
    ///   that code before this gate is reached, so the refusal here only keeps a
    ///   `never` annotation from borrowing 2355's code;
    /// * [`TyData::Reference`], [`TyData::TypeParameter`] and
    ///   [`TyData::Intersection`]: opaque value sets — the reference resolves
    ///   `type Num = number`, a `Promise<number>` async annotation, a bare
    ///   `T`, and an intersection and reports TS 2355 on each; those measured
    ///   false negatives are the family.
    fn return_requires_value(&self, ty: TyId) -> bool {
        if let Some(members) = self.types.with_data(ty, |data| match data {
            TyData::Union(members) => Some(members.clone()),
            _ => None,
        }) {
            return members
                .iter()
                .all(|member| self.return_requires_value(*member));
        }
        !self.types.with_data(ty, |data| {
            matches!(
                data,
                TyData::Unknown
                    | TyData::Error
                    | TyData::Void
                    | TyData::Never
                    | TyData::Reference(_)
                    | TyData::TypeParameter(_)
                    | TyData::Intersection(_)
            )
        })
    }

    /// Whether a return annotation admits `undefined`, so the missing-return
    /// rule must stay silent. `any`/`unknown` are the top type and admit it;
    /// `never` is answered by its own rule; `void` and `undefined` obviously
    /// do. A **named** shape this stage cannot resolve is still refused: the
    /// annotation of an SDK type (`Promise<number>`) or of a generic alias
    /// keeps its [`TyData::Reference`] reading, its value set cannot be
    /// enumerated, and the rule stays silent rather than guess.
    ///
    /// A local `type` alias is no longer in that refused set: inference
    /// expands a module-level alias at the annotation through the alias's one
    /// shared lowering, so `type Maybe = string | null` arrives here as the
    /// union it names and reports exactly like the written union would. An
    /// alias that does admit `undefined` (`type Maybe = string | undefined`)
    /// still answers `true` and stays silent.
    ///
    /// A union **and an intersection** are descended: neither admits
    /// `undefined` by *containing* it, so a union does exactly when one of its
    /// members does (`string | undefined`) and an intersection — which the
    /// reference also reports TS 2366 for — does exactly when one of its
    /// members does (`{ a: number } & undefined`). `TyData::Intersection` used
    /// to be refused wholesale, which made
    /// `type A = { a: number } & { b: string }` a measured false negative.
    /// A *spelled* `any` member never reaches this descent: the
    /// alias-expanding reading already folded such an intersection into the
    /// top type (see [`crate::analysis::infer::return_annotation_ty`], issue
    /// while the `& unknown` identity spelling still arrives as the
    /// plain object intersection and still reports.
    ///
    /// A [`TyData::TypeParameter`] does **not** admit `undefined`, even when
    /// its declaration constrains it to `string | undefined`: the reference
    /// reports TS 2366 for `function f<T extends string | undefined>(x: T): T`
    /// (measured against the 4.9.5 reference), because `undefined` is not
    /// assignable to the type parameter itself. The occurrences deliberately
    /// carry no constraint, so nothing here needs one.
    fn return_admits_undefined(&self, ty: TyId) -> bool {
        if let Some(members) = self.types.with_data(ty, |data| match data {
            TyData::Union(members) | TyData::Intersection(members) => Some(members.clone()),
            _ => None,
        }) {
            return members
                .iter()
                .any(|member| self.return_admits_undefined(*member));
        }
        self.types.with_data(ty, |data| {
            matches!(
                data,
                TyData::Unknown
                    | TyData::Error
                    | TyData::Void
                    | TyData::Undefined
                    | TyData::Never
                    | TyData::Reference(_)
            )
        })
    }

    /// A `Verdict::NotAssignable` this stage is willing to report. A named
    /// target ([`TyData::Reference`]) is opaque to P4.4b — it may be an alias
    /// for a primitive, an interface, or a union that includes `null` — so
    /// the relation is never definite against it. The relation itself is
    /// definite for a `null`/`undefined` source (strictNullChecks), which is
    /// exactly why the guard has to live here: without it,
    /// `type Maybe = string | null; const ok: Maybe = null;` would be a false
    /// positive (module docs).
    ///
    /// A source that is *or contains* an inference sentinel is never reported
    /// either ([`Context::contains_recovery`]); the top-level check alone is
    /// not enough, because unsupported shapes intern a sentinel *inside* a
    /// compound type (`[...parts]` infers `unknown[]`).
    ///
    /// A union source whose members straddle the target is ambiguous
    /// ([`Context::narrowing_may_apply`]) **unless** the read at this position
    /// carries the reference's own narrowed type (`narrowed_read`): the
    /// reference narrows a union-typed read before relating it, and a read the
    /// flow model answers exactly — even a nullish comparison that removed
    /// nothing — is that same read, not a guess over a declared union. Every
    /// other read keeps the union guard, because there the model's answer may
    /// be wider than the reference's: a fact it does not narrow at all (an
    /// unmodelled comparison, a value whose refinement an assignment reset) and
    /// a fact it narrows only by filtering, where the reference may rewrite a
    /// member instead (`if (v) { … }` on `string | boolean` leaves `boolean`
    /// here but is `string | false` there).
    pub(super) fn definitely_incompatible(
        &self,
        source: TyId,
        target: TyId,
        narrowed_read: bool,
    ) -> bool {
        if self
            .types
            .with_data(target, |data| matches!(data, TyData::Reference(_)))
        {
            return false;
        }
        // The *target* is guarded as well as the source: a parameter type
        // that still carries an unresolved type parameter (`function
        // f<T>(o: { v: T })` called without an instantiation) is not a type
        // this stage can print, and the reference prints the instantiated one.
        if self.contains_recovery(source)
            || self.contains_recovery(target)
            || (self.narrowing_may_apply(source, target) && !narrowed_read)
        {
            return false;
        }
        is_assignable(self.types, source, target) == Verdict::NotAssignable
    }

    /// True when a member of the source union already fits the target, so a
    /// mismatch over the union could be a narrowing artifact.
    ///
    /// The shared inference query narrows a union-typed *reference* at the
    /// position that reads it, and the relation is definite only
    /// once that answer is the one being related. Where the flow model did not
    /// decide the read, an unmodelled fact may still have narrowed the value
    /// to one member before this position, so a union whose members straddle
    /// the target stays ambiguous: TS 4.9.5 strict accepts `function f(v:
    /// string | number): string { if (typeof v === 'string') { return v; }
    /// return 'n'; }` and the `null`-check form, while a relation over the
    /// declared union proves them incompatible. Reporting those would be a
    /// fabricated 2322 on valid code (the whole `flow` family of the checker
    /// oracle). Restricting the report to sources *no* member satisfies — or
    /// to reads the flow query decided — is the same trade the
    /// `Reference`-target guard makes: a missing diagnostic instead of a
    /// guessed one.
    pub(super) fn narrowing_may_apply(&self, source: TyId, target: TyId) -> bool {
        self.types.with_data(source, |data| match data {
            TyData::Union(members) => members
                .iter()
                .any(|member| is_assignable(self.types, *member, target) == Verdict::Assignable),
            _ => false,
        })
    }

    /// Whether the reference's **return** relation is definite for the read at
    /// `id`: the ordinary [`Context::definitely_incompatible`] verdict, or the
    /// possibly-undefined return below where that verdict declines only because
    /// the source union straddles its target.
    ///
    /// The two are one relation, so the caller asks this single question and
    /// keeps one report path: the second clause never replaces the first (a
    /// source the ordinary verdict already accepts is never reported), it only
    /// answers the reads the union guard would otherwise leave silent.
    pub(super) fn return_relation_is_definite(
        &self,
        index: usize,
        id: ExprId,
        source: TyId,
        target: TyId,
    ) -> bool {
        self.definitely_incompatible(source, target, self.decided_read(index, id))
            || self.possibly_undefined_return(index, id, source, target)
    }

    /// The possibly-undefined return: the read's type carries
    /// `undefined` and the written return annotation does not admit it.
    ///
    /// The narrow union guard above refuses *every* union source that straddles
    /// its target, because an unmodelled flow fact may have narrowed the read to
    /// one member that fits. A source that still carries `undefined` is the one
    /// case where that ambiguity cannot hide the failure this rule is about:
    /// `undefined` is not assignable to the target, so the reference's relation
    /// fails on the union **as it stands** — whatever the other members are —
    /// and the read's `undefined` member is the value's own declared
    /// optionality, not a narrowing artifact.
    ///
    /// The optionality is inference's fact, not this stage's: `v?: number` is
    /// typed `number | undefined` because that *is* the reference's declared
    /// type for an optional parameter ([`crate::analysis::infer`]'s
    /// `optional_param_ty`), and a written `v: number | undefined` arrives the
    /// same way. The message comes from the shared
    /// [`Context::not_assignable_message`], whose union clause names the failing
    /// `undefined` member when it is the only one.
    ///
    /// Every clause is fail-closed, each with its measured reference answer:
    ///
    /// * a [`TyData::Reference`] target is opaque — a written `: Maybe` may
    ///   itself admit `undefined` (`type Maybe = string | undefined`), so the
    ///   relation is never definite against it (the same guard
    ///   [`Context::definitely_incompatible`] makes);
    /// * a recovery sentinel on either side is never reported on
    ///   ([`Context::contains_recovery`]);
    /// * the read must be one the flow model **never engaged**
    ///   ([`Context::declared_only_read`]): once any condition mentions the
    ///   binding — a user-defined type predicate, a nested block whose fact the
    ///   model drops at the block boundary, `switch (v) { case null: … }` — the
    ///   reference may hold a narrower type than this model can name, and the
    ///   declaration must not be read through it. The measured reference
    ///   answers this deliberately gives up are registered in
    ///   `tests/analysis/flow_narrowing.rs`;
    /// * a read of a binding a prior assignment wrote
    ///   ([`Context::reassigned_read`]) is refused: the reference's type there is
    ///   the *assigned* type, which tracks only for the provable
    ///   write shapes this rule does not consume, so
    ///   `function f(v?: number): number { v = 1; return v; }` — silent in the
    ///   reference — must not be accused from the declared `| undefined`.
    /// * the value must be a **read** ([`Context::is_read_value`]): a compound
    ///   expression's modelled type is an operand union, not the reference's
    ///   operator semantics, so its `undefined` says nothing about the read;
    /// * the relation must actually fail ([`is_assignable`]) with `undefined` in
    ///   the source ([`Context::ty_includes_undefined`]). A target that admits
    ///   `undefined` (`… | undefined`, `unknown`, `any`) accepts the source and
    ///   never reaches here, while `void` admits `undefined` yet still fails on
    ///   the other members — `function f(v?: number): void { return v; }` is
    ///   reported with the reference's own `Type 'number' is not assignable to
    ///   type 'void'.` clause, and the reference agrees.
    pub(super) fn possibly_undefined_return(
        &self,
        index: usize,
        id: ExprId,
        source: TyId,
        target: TyId,
    ) -> bool {
        if self
            .types
            .with_data(target, |data| matches!(data, TyData::Reference(_)))
        {
            return false;
        }
        if self.contains_recovery(source) || self.contains_recovery(target) {
            return false;
        }
        if self.reassigned_read(index, id) {
            return false;
        }
        if !self.declared_only_read(index, id) {
            return false;
        }
        if !self.is_read_value(index, id) {
            return false;
        }
        if !self.ty_includes_undefined(source) {
            return false;
        }
        is_assignable(self.types, source, target) == Verdict::NotAssignable
    }

    /// Whether the value at `id` is the **read itself**: an unparenthesized
    /// binding name, or an unparenthesized optional access (`?.` / `?[…]`)
    /// whose `undefined` member that access contributes.
    ///
    /// Every other shape is refused, and that refusal is what keeps the rule
    /// from accusing a value whose *modelled* type is a compound-expression
    /// approximation: [`crate::analysis::infer`]'s `binary_ty` types `a ?? b`,
    /// `a || b` and `a && b` as the plain union of both operands, while the
    /// reference's operator semantics consume the left operand's nullish (or
    /// falsy) part. `function f(v: string | undefined): string { return v ??
    /// 'd'; }` is accepted by the reference, and the modelled compound type
    /// still carries `undefined`, so reading it as the read's optionality would
    /// fabricate exactly the 2322 the batch's `flow-nullish-coalesce` row pins.
    ///
    /// Parentheses are refused because the HIR cannot see through them: `v!`
    /// lowers to `Expr::Paren(v)` exactly like `(v)` (`analysis::body` erases
    /// the non-null assertion), and the reference accepts `v!` while reporting
    /// `(v)`, so a parenthesized read is a registered false negative rather than
    /// a guess. `function f(v?: number): number { return (v); }` records the
    /// reference's TS 2322@33..44 in `tests/analysis/flow_narrowing.rs`.
    fn is_read_value(&self, index: usize, id: ExprId) -> bool {
        matches!(
            self.expr(index, id),
            Some(Expr::Name(_))
                | Some(Expr::Member { optional: true, .. })
                | Some(Expr::Element { optional: true, .. })
        )
    }

    /// True when `ty` is, or structurally contains, a *sentinel*: an
    /// inference recovery type ([`TyData::Unknown`]/[`TyData::Error`]) or an
    /// un-substituted type parameter (P4.5a). Both mean "this stage cannot
    /// name the type", and a diagnostic may never rest on either.
    ///
    /// `Unknown` is both the TS top type and the sentinel inference returns
    /// for anything it cannot resolve, and compound construction propagates it
    /// inward: a spread element (`Expr::Spread`) infers the sentinel, so
    /// `const merged = [...parts, ...extra];` is `unknown[]` and the relation
    /// then *proves* `unknown[]` is not `number[]`. That proof is sound only
    /// for a genuine `unknown` annotation, so a source derived from a sentinel
    /// must stay silent — the same containment rule the interner applies when
    /// it makes `Error` sticky (module docs, "Recovery types never
    /// diagnose"). The walk is iterative with a visited set, so shared
    /// subterms are visited once and no input can recurse without bound.
    pub(super) fn contains_recovery(&self, ty: TyId) -> bool {
        let mut visited: HashSet<TyId> = HashSet::new();
        let mut stack = vec![ty];
        while let Some(current) = stack.pop() {
            if !visited.insert(current) {
                continue;
            }
            let sentinel = self.types.with_data(current, |data| match data {
                TyData::Error | TyData::Unknown => true,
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
                // An un-substituted type parameter is inference's other
                // recovery sentinel (P4.5a): it marks a generic signature
                // whose instantiation this stage could not resolve, so a
                // relation that rests on it proves nothing. Treating it like
                // the `unknown`/`error` sentinels is what keeps
                // `const n: string = id(1);` (inference still to come) from
                // being reported as `T` against `string`.
                TyData::TypeParameter(_) => true,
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
            if sentinel {
                return true;
            }
        }
        false
    }

    /// True when `ty` is, or structurally contains, an un-substituted type
    /// parameter (P4.5a).
    ///
    /// The clause renderers that print a target from its *annotation* (an
    /// object literal's excess/missing report) cannot see that the annotation
    /// spells a name this stage could not instantiate, so they ask first: a
    /// message carrying `T` where the reference prints the instantiated type
    /// is worse than the missing report.
    pub(super) fn contains_type_parameter(&self, ty: TyId) -> bool {
        let mut visited: HashSet<TyId> = HashSet::new();
        let mut stack = vec![ty];
        while let Some(current) = stack.pop() {
            if !visited.insert(current) {
                continue;
            }
            let parameter = self.types.with_data(current, |data| match data {
                TyData::TypeParameter(_) => true,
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
            if parameter {
                return true;
            }
        }
        false
    }

    pub(super) fn function_signature(&self, index: usize, id: ExprId) -> Option<FunctionSig> {
        let ty = self.expr_ty(index, id)?;
        self.function_signature_of(ty)
    }

    pub(super) fn function_signature_of(&self, ty: TyId) -> Option<FunctionSig> {
        self.types.with_data(ty, |data| match data {
            TyData::Function(signature) => Some(signature.clone()),
            _ => None,
        })
    }

    /// The `position`-th argument's target: the parameter's type plus, for a
    /// file-level callee, its annotation.
    ///
    /// A parameter has no expression carrying its annotation, and the
    /// interned type is canonicalized (union members sorted, object
    /// properties by name), so only the callee's own [`TypeRef`] renders the
    /// way the reference prints it — `string | number`, not `number |
    /// string`. A callee reached through a member expression has no def to
    /// look up, so its target falls back to the canonical rendering.
    pub(super) fn parameter_target(
        &self,
        index: usize,
        callee: ExprId,
        position: usize,
        ty: TyId,
        substituted: bool,
        substituted_annotation: Option<Annotation>,
    ) -> Expected {
        let annotation = if substituted {
            substituted_annotation
        } else {
            self.parameter_annotation(index, callee, position)
        };
        Expected {
            ty,
            annotation,
            missing_anchor: None,
        }
    }

    /// The call's own type argument as the annotation a substituted parameter
    /// renders from, when that argument was bound to exactly this parameter
    /// type (`id<number | string>` for `x: T`, `r<number | string>` for
    /// `...xs: T[]`).
    ///
    /// `None` for every other shape: a parameter type that merely *contains*
    /// the type parameter has no argument spelling of its own, and an argument
    /// whose interned type is not the substituted target (a rest parameter
    /// declared `T[]` but instantiated with `string[]`, whose element type is
    /// `string`) would print the wrong thing.
    pub(super) fn type_argument_annotation(
        &self,
        index: usize,
        call_id: ExprId,
        declared_param_ty: TyId,
        rest_element: bool,
        target: TyId,
    ) -> Option<Annotation> {
        let element = if rest_element {
            self.rest_element_ty(declared_param_ty)?
        } else {
            declared_param_ty
        };
        let parameter_name = self.types.with_data(element, |data| match data {
            TyData::TypeParameter(parameter) => Some(parameter.name.clone()),
            _ => None,
        })?;
        let Some(Expr::Call { type_args, .. }) = self.expr(index, call_id) else {
            return None;
        };
        let meta = self.call_type_args(index, call_id)?;
        let declared = meta.declared.as_deref()?;
        let position = declared
            .iter()
            .position(|(declared, _)| *declared == parameter_name)?;
        if meta.args.get(position).copied() != Some(target) {
            return None;
        }
        Some(Annotation {
            owner: index,
            type_ref: *type_args.get(position)?,
        })
    }

    pub(super) fn parameter_annotation(
        &self,
        index: usize,
        callee: ExprId,
        position: usize,
    ) -> Option<Annotation> {
        let Expr::Name(name) = self.expr(index, callee)? else {
            return None;
        };
        let owner = self
            .map
            .def_index_of(*self.map.def_map().lookup(Space::Value, name)?.first()?)?;
        let param = *self.map.defs().get(owner)?.body.params.get(position)?;
        let Some(Pat::Bind {
            ty: Some(type_ref), ..
        }) = self.map.defs()[owner].body.patterns.get(param.pat.index())
        else {
            return None;
        };
        Some(Annotation {
            owner,
            type_ref: *type_ref,
        })
    }

    /// The call site's type-argument facts inference resolved (P4.5a).
    pub(super) fn call_type_args(&self, index: usize, call_id: ExprId) -> Option<&CallTypeArgs> {
        self.results.get(index)?.call_type_args(call_id)
    }

    /// The overload group the shared query resolved for the call at `id`
    /// every candidate and the selected position, or `None` when
    /// the call named no group. The selected candidate's `signature` is the one
    /// instantiated signature the call relates its arguments to.
    pub(super) fn call_overload(&self, index: usize, call_id: ExprId) -> Option<&CallOverload> {
        self.results.get(index)?.call_overload(call_id)
    }

    /// The constructor signature the shared query selected for the `new` site
    /// at `id`.
    ///
    /// The selection is the shared one (`CallOverload::selected`, or the single
    /// candidate of a one-member group); this stage never re-ranks candidates.
    /// `None` means no constructor signature was decided — an overload group
    /// whose selection refused every candidate, a generic constructor whose
    /// parameters the class scope does not bind here, or a `new` site whose
    /// class is not a declaration this file lowered — and the argument relation
    /// then fails closed.
    pub(super) fn constructor_signature(&self, index: usize, id: ExprId) -> Option<FunctionSig> {
        let group = self.call_overload(index, id)?;
        let position = group
            .selected
            .or_else(|| (group.candidates.len() == 1).then_some(0))?;
        group
            .candidates
            .get(position)
            .map(|candidate| candidate.signature.clone())
    }

    /// The call-target verdict the shared inference query recorded for the call
    /// or `new` site at `id`. `None` when the query recorded no
    /// site — a shape that never lowered to a call, which stays silent.
    pub(super) fn call_target(&self, index: usize, call_id: ExprId) -> Option<&CallTarget> {
        self.results.get(index)?.call_target(call_id)
    }

    /// Report the reference's TS 2769 for a call or `new` site whose
    /// multi-candidate overload group selected nothing.
    ///
    /// The report is the shared selection record's own answer — this stage
    /// neither re-ranks the group nor re-reads its declarations: the group's
    /// `outcome` must already be `no-match`, and the message is built from the
    /// recorded candidates (instantiated signatures plus the declared parameter
    /// names). `false` means no faithful message exists and the caller keeps
    /// its previous outcome.
    pub(super) fn check_overload_no_match(
        &self,
        index: usize,
        site: ExprId,
        args: &[ExprId],
        construct: bool,
        out: &mut Vec<Diagnostic>,
    ) -> bool {
        let Some(group) = self.call_overload(index, site) else {
            return false;
        };
        let Some((range, message)) = self.overload_no_match(index, site, args, group, construct)
        else {
            return false;
        };
        out.push(Diagnostic::new(
            DiagnosticCode::TypeNoOverloadMatches,
            Severity::Error,
            range,
            message,
        ));
        true
    }

    /// The declared range of a type reference in one def's arena.
    pub(super) fn type_ref_range(&self, index: usize, id: TypeRefId) -> Option<TextRange> {
        self.def(index).source_map.type_ref_range(id)
    }

    /// The source ranges of a **call's or `new` site's** explicit type
    /// arguments, in order.
    ///
    /// Both sites carry their list as lowered [`TypeRefId`]s in the HIR
    /// ([`Expr::Call::type_args`], [`Expr::New::type_args`]), so the 2558
    /// anchor is read from the syntax the site wrote — never from a text scan
    /// between the callee and the call ( removed that heuristic for
    /// `new`).
    pub(super) fn call_type_arg_ranges(&self, index: usize, call_id: ExprId) -> Vec<TextRange> {
        let type_args = match self.expr(index, call_id) {
            Some(Expr::Call { type_args, .. } | Expr::New { type_args, .. }) => type_args,
            _ => return Vec::new(),
        };
        type_args
            .iter()
            .filter_map(|type_ref| self.type_ref_range(index, *type_ref))
            .collect()
    }

    /// The call's explicit type-argument *count* against the callee's declared
    /// type parameters (TS 2558). Returns whether it failed, which suppresses
    /// both the call's arity and its argument relations.
    ///
    /// Only a *reachable* declaration may report: [`CallTypeArgs::declared`]
    /// is `None` whenever the callee's type-parameter list was not lowered —
    /// an imported callee, a class member, a value typed by a function-type
    /// annotation, an object-literal method — and a count report there would
    /// be invented rather than observed.
    ///
    /// The accepted count is a *range*: a `= Default` clause lets a trailing
    /// parameter be omitted, so `<T, U = string>` accepts 1 or 2 arguments and
    /// the reference words its report `Expected 1-2 type arguments` (probed).
    /// A call with *no* written list never reports — the reference infers
    /// there, defaults included (`f()` against `<T, U = string>` is the
    /// reference's own type-argument-count silence).
    pub(super) fn check_type_argument_count(
        &self,
        index: usize,
        call_id: ExprId,
        out: &mut Vec<Diagnostic>,
    ) -> bool {
        let Some(type_args) = self.call_type_args(index, call_id) else {
            return false;
        };
        let Some(declared) = type_args.declared.as_deref() else {
            return false;
        };
        let (minimum, maximum) = (type_args.min_args, declared.len());
        // No explicit list: the reference infers, and this stage does not
        // infer yet, so there is no list to relate.
        if type_args.args.is_empty()
            || (type_args.args.len() >= minimum && type_args.args.len() <= maximum)
        {
            return false;
        }
        // The reference anchors the count on the type-argument *list*, from
        // the first argument's start to the last one's end
        // (`plain<number>(1)` reports at `number`).
        let ranges = self.call_type_arg_ranges(index, call_id);
        let Some(list) = type_argument_list_range(&ranges) else {
            return false;
        };
        out.push(Diagnostic::new(
            DiagnosticCode::TypeTypeArgumentCount,
            Severity::Error,
            list,
            format!(
                "Expected {} type arguments, but got {}.",
                arity_text(minimum, maximum),
                type_args.args.len()
            ),
        ));
        true
    }

    /// The call's explicit type arguments against the declared `extends`
    /// clauses of the parameters they bind (TS 2344). Returns whether one
    /// failed, which suppresses the call's argument relations.
    ///
    /// Every *bound* position is checked, not only a complete list: a
    /// defaulted tail leaves the written prefix bound
    /// (`f<string>(1)` against `<T extends number, U = string>` is the
    /// reference's 2344 on `string`), while a wrong count has already been
    /// reported and returned by [`Self::check_type_argument_count`].
    pub(super) fn check_type_argument_constraints(
        &self,
        index: usize,
        call_id: ExprId,
        out: &mut Vec<Diagnostic>,
    ) -> bool {
        let Some(type_args) = self.call_type_args(index, call_id) else {
            return false;
        };
        let Some(declared) = type_args.declared.as_deref() else {
            return false;
        };
        if type_args.args.is_empty() {
            return false;
        }
        let ranges = self.call_type_arg_ranges(index, call_id);
        // Only the first violated constraint is reported (probed against
        // DevEco 26.0.0.821 / TS 4.9.5 strict: `f<A extends number, B extends
        // string>(a: A, b: B)` called `f<string, number>(…)` is one 2344, on
        // the first argument).
        for (position, (_, constraint)) in declared.iter().enumerate() {
            let Some(constraint) = *constraint else {
                continue;
            };
            let Some(argument) = type_args.args.get(position).copied() else {
                continue;
            };
            if !self.definitely_incompatible(argument, constraint, false) {
                continue;
            }
            let Some(range) = ranges.get(position).copied() else {
                return false;
            };
            let target = Expected {
                ty: constraint,
                annotation: None,
                missing_anchor: None,
            };
            let Some(source) = self.render_ty(argument, self.widens_towards(target)) else {
                continue;
            };
            let Some(constraint_text) = self.render_target(target) else {
                continue;
            };
            out.push(Diagnostic::new(
                DiagnosticCode::TypeArgumentConstraint,
                Severity::Error,
                range,
                format!("Type '{source}' does not satisfy the constraint '{constraint_text}'."),
            ));
            return true;
        }
        false
    }

    /// The element type a trailing rest parameter's arguments are related
    /// to: `...xs: T[]` and `...xs: Array<T>` take `T`s. A rest parameter
    /// whose declared type is not a modelled array — a tuple rest
    /// (`...xs: [number, string]`, which the reference assigns
    /// positionally) or a non-array type it rejects with 2370 — has no
    /// element type here, which leaves its arguments unchecked rather than
    /// guessing.
    pub(super) fn rest_element_ty(&self, ty: TyId) -> Option<TyId> {
        self.types.with_data(ty, |data| match data {
            TyData::Array(element) => Some(*element),
            TyData::Reference(reference) => match reference.args.as_slice() {
                [element] if matches!(reference.path.as_ref(), "Array" | "ReadonlyArray") => {
                    Some(*element)
                }
                _ => None,
            },
            _ => None,
        })
    }

    /// The span of the arguments a call has beyond its parameter list: the
    /// reference anchors the "too many" 2554 on them as one range, from the
    /// first excess argument to the last (`f(1, 2, 3)` against one parameter
    /// is reported at `2, 3`). A recovered argument without a range falls
    /// back to the whole call.
    pub(super) fn excess_range(
        &self,
        index: usize,
        args: &[ExprId],
        maximum: usize,
    ) -> Option<TextRange> {
        let first = args.get(maximum).and_then(|id| self.expr_range(index, *id));
        let last = args.last().and_then(|id| self.expr_range(index, *id));
        match (first, last) {
            (Some(first), Some(last)) => Some(TextRange::new(first.start(), last.end())),
            _ => self.expr_range(index, args[maximum.min(args.len().saturating_sub(1))]),
        }
    }

    /// The `position`-th argument's target for a trailing rest parameter.
    ///
    /// The parameter's declared type is the array type of the arguments it
    /// absorbs, so the value related to an argument is the *element* type,
    /// and the reference prints it as written: `f(1, 'a')` against
    /// `(...xs: number[])` is 2345 with `parameter of type 'number'`.
    /// Narrowing the declared annotation keeps that spelling (and a union
    /// element's source order), exactly like [`Self::check_array`]'s
    /// contextual element.
    pub(super) fn rest_element_target(
        &self,
        index: usize,
        callee: ExprId,
        position: usize,
        ty: TyId,
        substituted: bool,
        substituted_annotation: Option<Annotation>,
    ) -> Expected {
        let annotation = if substituted {
            substituted_annotation
        } else {
            self.parameter_annotation(index, callee, position)
                .and_then(|annotation| {
                    self.narrow(annotation, |this, type_ref| {
                        this.array_element_ref(annotation.owner, type_ref)
                    })
                })
        };
        Expected {
            ty,
            annotation,
            missing_anchor: None,
        }
    }

    // --- messages --------------------------------------------------------

    /// `Unknown` is both the TS `unknown` type and inference's recovery
    /// sentinel for anything it could not resolve (the POD façade reports
    /// exactly these two as `is_recovery`). A diagnostic may never rest on a
    /// sentinel, so an unknown-typed source stays silent. That is the
    /// conservative direction: it loses `const u: unknown = 1; const n:
    /// number = u;` until inference carries provenance, and it prevents a
    /// false 2322 on every unresolved name.
    pub(super) fn is_recovery(&self, ty: TyId) -> bool {
        self.types
            .with_data(ty, |data| matches!(data, TyData::Unknown | TyData::Error))
    }

    /// TS widens a fresh literal in the message unless the target keeps
    /// literal types (module docs).
    ///
    /// The decision reads the *interned* target, not its annotation: `true`
    /// lowers to a `TypeReference` whose type is the literal `true`, so the
    /// spelling and the type disagree and only the type has the answer.
    pub(super) fn widens_towards(&self, target: Expected) -> bool {
        !self.type_keeps_literals(target.ty)
    }

    pub(super) fn type_keeps_literals(&self, ty: TyId) -> bool {
        self.types.with_data(ty, |data| match data {
            TyData::BoolLiteral(_)
            | TyData::NumberLiteral(_)
            | TyData::StringLiteral(_)
            | TyData::BigIntLiteral(_) => true,
            TyData::Union(members) | TyData::Intersection(members) => members
                .iter()
                .any(|member| self.type_keeps_literals(*member)),
            _ => false,
        })
    }

    /// True when a union already carries `undefined`, so TS's optional
    /// rendering does not append it twice.
    pub(super) fn ty_includes_undefined(&self, ty: TyId) -> bool {
        crate::analysis::ty::includes_undefined(self.types, ty)
    }

    pub(super) fn type_ref_includes_undefined(&self, owner: usize, type_ref: TypeRefId) -> bool {
        match self.type_ref(owner, type_ref) {
            Some(TypeRef::Name(name)) => name.as_ref() == "undefined",
            Some(TypeRef::Union(members)) => members
                .iter()
                .any(|member| self.type_ref_includes_undefined(owner, *member)),
            _ => false,
        }
    }

    /// The same annotation narrowed to a nested one (an array element, tuple
    /// field, object property, or function return) through `lookup`.
    pub(super) fn narrow(
        &self,
        annotation: Annotation,
        lookup: impl Fn(&Self, TypeRefId) -> Option<TypeRefId>,
    ) -> Option<Annotation> {
        let type_ref = lookup(self, annotation.type_ref)?;
        Some(Annotation {
            owner: annotation.owner,
            type_ref,
        })
    }

    // --- annotation lookups ----------------------------------------------

    /// `T[]` / `Array<T>` annotation → the element annotation.
    pub(super) fn array_element_ref(&self, owner: usize, type_ref: TypeRefId) -> Option<TypeRefId> {
        match self.type_ref(owner, type_ref)? {
            TypeRef::Array(inner) => Some(*inner),
            TypeRef::Generic { base, args }
                if matches!(base.as_ref(), "Array" | "ReadonlyArray") =>
            {
                args.first().copied()
            }
            _ => None,
        }
    }

    /// The `position`-th tuple field annotation of a `[...]` annotation.
    pub(super) fn tuple_field_ref(
        &self,
        owner: usize,
        type_ref: TypeRefId,
        position: usize,
    ) -> Option<TypeRefId> {
        match self.type_ref(owner, type_ref)? {
            TypeRef::Tuple { fields } => fields.get(position).map(|(ty, _)| *ty),
            _ => None,
        }
    }

    /// The return annotation of a `() => T` annotation.
    pub(super) fn function_return_ref(
        &self,
        owner: usize,
        type_ref: TypeRefId,
    ) -> Option<TypeRefId> {
        match self.type_ref(owner, type_ref)? {
            TypeRef::Function { ret, .. } => Some(*ret),
            _ => None,
        }
    }

    /// The annotation of a named property in an object type annotation.
    pub(super) fn object_property_ref(
        &self,
        owner: usize,
        type_ref: TypeRefId,
        name: &str,
    ) -> Option<TypeRefId> {
        match self.type_ref(owner, type_ref)? {
            TypeRef::Object { props, .. } => props
                .iter()
                .find(|(prop, _, _)| prop.as_deref() == Some(name))
                .map(|(_, ty, _)| *ty),
            _ => None,
        }
    }
}

/// The span of a type-argument *list* as the reference anchors TS 2558:
/// from the first type argument's start to the last one's end, excluding the
/// angle brackets that bound it (`id<number, string>(1)` reports at
/// `number, string`). `None` when the list has no anchored argument, which
/// suppresses the report instead of guessing a span.
pub(super) fn type_argument_list_range(ranges: &[TextRange]) -> Option<TextRange> {
    let first = ranges.first()?;
    let last = ranges.last()?;
    Some(TextRange::new(first.start(), last.end()))
}

/// The reference's fixed message for TS 2364 (probe evidence in
/// [`Context::check_assignment`]).
pub(super) const INVALID_ASSIGNMENT_TARGET_MESSAGE: &str =
    "The left-hand side of an assignment expression must be a variable or a property access.";

/// What [`Context::classify_assignment_target`] decided about one assignment
/// target expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AssignmentTarget {
    /// Something the reference can write through: a reference, or a
    /// non-optional property/element access. The 2322 relation applies.
    Writable,
    /// A shape the reference rejects unconditionally with 2364.
    Invalid,
    /// The reference's own 2779 rule (`?.` target), which this stage does not
    /// implement: silent.
    OptionalAccess,
    /// A shape neither rule is proven for (a destructuring pattern, a
    /// recovery expression, anything else): silent.
    Unsupported,
}

/// The first byte of `text` that is not trivia (whitespace, a `//` line
/// comment, or a `/* … */` block comment), or `None` when the text is all
/// trivia. Used only on the gap between an assignment's two operands, which
/// holds exactly one operator token and its trivia.
fn first_significant_byte(text: &str) -> Option<u8> {
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            byte if byte.is_ascii_whitespace() => index += 1,
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                index = bytes[index..]
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .map_or(bytes.len(), |offset| index + offset + 1);
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                let mut cursor = index + 2;
                while cursor < bytes.len() {
                    if bytes[cursor] == b'*' && bytes.get(cursor + 1) == Some(&b'/') {
                        cursor += 2;
                        break;
                    }
                    cursor += 1;
                }
                index = cursor;
            }
            byte => return Some(byte),
        }
    }
    None
}
