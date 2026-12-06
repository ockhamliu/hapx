//! Body walking for [`super::type_diagnostics`].

use super::*;

impl Context<'_> {
    /// Walk one expression. The returned [`Outcome`] describes the
    /// expression's own relation to `expected`, which is what tells a caller
    /// whether a whole-expression fallback is still warranted.
    pub(super) fn walk(
        &self,
        index: usize,
        id: ExprId,
        targets: Targets,
        depth: usize,
        out: &mut Vec<Diagnostic>,
    ) -> Outcome {
        if depth > MAX_WALK_DEPTH {
            return Outcome::Unchecked;
        }
        let Some(expr) = self.expr(index, id) else {
            return Outcome::Unchecked;
        };
        match expr {
            Expr::Decl { declarators, .. } => {
                for declarator in declarators {
                    self.check_declarator(index, declarator, depth, out);
                }
                Outcome::Unchecked
            }
            Expr::Return(value) => {
                let mut outcome = Outcome::Unchecked;
                if let Some(value) = value {
                    // Contextual relations first (elements, properties, nested
                    // callables), the whole-statement report only when they all
                    // stayed silent — the same order `check_declarator` uses,
                    // because the reference reports the innermost failing
                    // expression and never both. A tuple/array literal return
                    // is where the order is observable: `return ['a', 1]`
                    // against `[string, number]` is accepted element-wise,
                    // while its inferred `(number | string)[]` type is not the
                    // tuple (TS 4.9.5 strict accepts it).
                    let statement = self.expr_range(index, id);
                    let expected = targets.ret.map(|ret| Expected {
                        missing_anchor: statement,
                        ..ret
                    });
                    outcome = self.walk(
                        index,
                        *value,
                        Targets {
                            expected,
                            ret: None,
                        },
                        depth + 1,
                        out,
                    );
                    if outcome == Outcome::Unchecked
                        && let Some(ret) = targets.ret
                        && let Some(source) = self.expr_ty(index, *value)
                        && self.return_relation_is_definite(index, *value, source, ret.ty)
                        && let Some(message) = self.relation_message(
                            index,
                            *value,
                            source,
                            ret,
                            self.read_declaration(index, *value, source),
                        )
                        && let Some(range) = statement
                    {
                        out.push(Diagnostic::new(
                            DiagnosticCode::TypeNotAssignable,
                            Severity::Error,
                            range,
                            message,
                        ));
                        outcome = Outcome::Reported;
                    }
                }
                outcome
            }
            Expr::Arrow(callable) | Expr::Function(callable) => {
                self.check_callable(index, id, callable, targets.expected, depth, out)
            }
            Expr::Call { callee, args, .. } => {
                let outcome = self.check_call(index, id, *callee, args, depth, out);
                self.walk(
                    index,
                    *callee,
                    Targets {
                        expected: None,
                        ret: targets.ret,
                    },
                    depth + 1,
                    out,
                );
                outcome
            }
            // The construct-side call target: the shared
            // verdict says whether the callee's type provably carries no
            // construct signature. Only that definite answer reports; a
            // function-typed callee stays silent (the reference's TS 7009 lives
            // outside this batch) and so does every undecided shape. The
            // arguments are walked either way, and the `new` expression's own
            // type relation to an enclosing context is left to the caller
            // (`Outcome::Unchecked`), exactly like the assertion and assignment
            // arms — the reference would still relate the *instance* type it
            // could not produce, and this stage relates what it inferred.
            Expr::New {
                callee,
                args,
                type_args: _,
            } => {
                let mut reported = false;
                if let Some(target) = self.call_target(index, id) {
                    if target.verdict.is_definitely_not_constructable()
                        && let Some(callee_ty) = self.expr_ty(index, *callee)
                        && let (Some(range), Some(message)) = (
                            self.expr_range(index, *callee),
                            self.no_construct_signature_message(callee_ty),
                        )
                    {
                        out.push(Diagnostic::new(
                            DiagnosticCode::TypeNotConstructable,
                            Severity::Error,
                            range,
                            message,
                        ));
                        reported = true;
                    } else if matches!(
                        target.verdict,
                        CallTargetVerdict::Indeterminate(Indeterminate::Overload)
                    ) {
                        // A construct group that selected nothing is the
                        // reference's TS 2769 family on the construct side
                        // The shared selection record
                        // carries the candidates, so this stage only renders
                        // the reference's message; a shape the renderer cannot
                        // prove stays silent.
                        if self.check_overload_no_match(index, id, args, true, out) {
                            reported = true;
                        }
                    } else if !matches!(target.verdict, CallTargetVerdict::Indeterminate(_))
                        && let Some(signature) = self.constructor_signature(index, id)
                    {
                        // The constructor's arguments are the same relation a
                        // call's are, and its
                        // type-argument list is related to the class's declared
                        // parameters by the same 2558/2344 rule a call's is
                        // the query recorded the declared list on
                        // the site, so `new A<number>('x')` over a non-generic
                        // class reports `Expected 0 type arguments, but got 1.`
                        // Only a selected (or single-candidate) group reaches
                        // this relation; the multi-candidate refusal above is
                        // the reference's TS 2769 instead.
                        self.check_call_relation(
                            index,
                            super::check::RelationSite {
                                site: id,
                                callee: *callee,
                                declared: None,
                                type_args: Some(id),
                            },
                            args,
                            &signature,
                            depth,
                            out,
                        );
                    }
                }
                for child in crate::analysis::body::child_exprs(expr) {
                    self.walk(
                        index,
                        child,
                        Targets {
                            expected: None,
                            ret: targets.ret,
                        },
                        depth + 1,
                        out,
                    );
                }
                if reported {
                    // The site's own verdict is the report; an enclosing
                    // relation must not add a second diagnostic for the value
                    // this `new` could not produce.
                    Outcome::Reported
                } else {
                    Outcome::Unchecked
                }
            }
            Expr::Array(elements) => self.check_array(index, elements, targets, depth, out),
            Expr::Object(members) => self.check_object(index, id, members, targets, depth, out),
            Expr::Block(statements) => {
                for statement in statements {
                    self.walk(
                        index,
                        *statement,
                        Targets {
                            expected: None,
                            ret: targets.ret,
                        },
                        depth + 1,
                        out,
                    );
                }
                Outcome::Unchecked
            }
            Expr::Paren(inner) => self.walk(index, *inner, targets, depth + 1, out),
            // The `as` assertion relation.
            // `analysis::body` lowers both assertion spellings to
            // `Expr::Assert`, with `ty = None` for `satisfies` and `as const`
            // (neither runs the reference's assertion comparison, so neither
            // has anything to relate) — the arm reports on the written target
            // only, and the operand still walks so every nested rule applies.
            // The outcome stays `Unchecked`, exactly like the `other` arm:
            // the assertion's own relation is between its two operands and
            // never covers the *expression's* relation to an enclosing
            // context, so `check_declarator`/`Return` must still run their
            // whole-expression fallback (`const x: boolean = v as number;`
            // is the reference's 2322 at `x` **and** this 2846 at the
            // assertion).
            Expr::Assert { inner, ty } => {
                if ty.is_some() {
                    self.check_assertion_relation(index, id, *inner, out);
                }
                self.walk(
                    index,
                    *inner,
                    Targets {
                        expected: None,
                        ret: targets.ret,
                    },
                    depth + 1,
                    out,
                );
                Outcome::Unchecked
            }
            // A bare name in an expression is always a **value** occurrence: a
            // type occurrence lowers to a `TypeRef`, never an `Expr`, so the
            // names this arm sees are exactly the positions the reference
            // rejects for a type-only import binding (TS 2693 for a
            // default/named binding, TS 1361 for a namespace).
            Expr::Name(name) => {
                self.check_type_only_value_use(index, id, name, out);
                Outcome::Unchecked
            }
            // The assignment family. The HIR carries a distinct
            // `BinOp` variant per spelling; this arm matches the plain `Assign`
            // only, so the relation is decided here and a compound operation
            // falls through to the generic child walk (its result type is a
            // different rule this stage does not implement). The outcome stays
            // `Unchecked`: the assignment's own relation is
            // between its two operands, so it never covers the *expression's*
            // relation to an enclosing context. The reference reports both
            // (`const y: number = (x = 'a');` is its 2322 at `y` and at `x`),
            // and `check_declarator`/`Return` must still run their
            // whole-expression fallback.
            Expr::Binary {
                op: BinOp::Assign,
                lhs,
                rhs,
            } => {
                if self.is_simple_assignment(index, *lhs, *rhs) {
                    self.check_assignment(index, *lhs, *rhs, out);
                }
                for child in [*lhs, *rhs] {
                    self.walk(
                        index,
                        child,
                        Targets {
                            expected: None,
                            ret: targets.ret,
                        },
                        depth + 1,
                        out,
                    );
                }
                Outcome::Unchecked
            }
            // The member-access family. The question is the shared
            // verdict's, never this walk's: `check_member_exists` asks
            // `analysis::member_lookup` whether the receiver's member set is
            // provably complete and lacks the name, and reports TS 2339 only on
            // that answer. The outcome stays `Unchecked` — a member access has
            // no relation of its own to the enclosing context, and the access's
            // interned type is already the recovery marker this report produced.
            Expr::Member {
                object,
                name,
                optional,
            } => {
                self.check_member_exists(index, id, *object, name.as_deref(), out);
                self.check_member_nullish(index, id, *object, name.as_deref(), *optional, out);
                self.walk(
                    index,
                    *object,
                    Targets {
                        expected: None,
                        ret: targets.ret,
                    },
                    depth + 1,
                    out,
                );
                Outcome::Unchecked
            }
            // The HIR's dedicated plain-assignment variant. Nothing in
            // `analysis::body` produces it today (every assignment lowers to
            // `Binary` above), but it is checked the same way rather than left
            // as a silent hole if a lowering ever chooses it.
            Expr::Assign { target, value } => {
                self.check_assignment(index, *target, *value, out);
                for child in [*target, *value] {
                    self.walk(
                        index,
                        child,
                        Targets {
                            expected: None,
                            ret: targets.ret,
                        },
                        depth + 1,
                        out,
                    );
                }
                Outcome::Unchecked
            }
            other => {
                for child in crate::analysis::body::child_exprs(other) {
                    self.walk(
                        index,
                        child,
                        Targets {
                            expected: None,
                            ret: targets.ret,
                        },
                        depth + 1,
                        out,
                    );
                }
                Outcome::Unchecked
            }
        }
    }

    /// Walk a call's arguments without relating them to a parameter: the
    /// argument expressions still lower (a nested call's own report is not a
    /// relation this call owns), but a failing type-argument list means the
    /// reference pairs none of them.
    pub(super) fn walk_arguments_without_target(
        &self,
        index: usize,
        args: &[ExprId],
        depth: usize,
        out: &mut Vec<Diagnostic>,
    ) {
        for argument in args {
            self.walk(index, *argument, Targets::default(), depth + 1, out);
        }
    }

    /// Report the reference's rejection of a **value** occurrence of a name an
    /// import clause bound as type-only.
    ///
    /// The rule is read from the binding itself
    /// ([`ImportBinding::introduces_value`]) — the same field the value half of
    /// inference consults — so this stage and inference cannot disagree about
    /// which bindings are value-space. The occurrence must also actually
    /// *resolve* to that binding: a same-named parameter, local or function
    /// shadows the import, and the reference reports nothing for a use of the
    /// shadowing value. That question is the scope layer's
    /// ([`crate::analysis::scope::lookup_symbol`], the crate's one
    /// position-aware resolver), and a binding the file itself declares in a
    /// value space is a duplicate the binder reports rather than a value use.
    /// The reference's code splits by the binding's imported kind: 1361
    /// (`Cannot use namespace 'X' as a value.`) for a namespace, 2693
    /// (`'X' only refers to a type, but is being used as a value here.`) for a
    /// default or named binding.
    fn check_type_only_value_use(
        &self,
        index: usize,
        id: ExprId,
        name: &str,
        out: &mut Vec<Diagnostic>,
    ) {
        let Some(binding) = self.map.tree().import_binding(name) else {
            return;
        };
        if binding.introduces_value() {
            return;
        }
        let Some(range) = self.expr_range(index, id) else {
            return;
        };
        // The occurrence's own binding decides. The scope answers the import
        // symbol when nothing inner shadows it; anything else — a parameter, a
        // local, a nested function — is a real value and the import is not
        // what this use names.
        if let Some(symbol) =
            crate::analysis::scope::lookup_symbol(self.scope, range.start(), name, Namespace::Value)
            && symbol.kind != SymbolKind::Import
        {
            return;
        }
        let (code, message) = match binding.imported {
            ImportedName::Namespace => (
                DiagnosticCode::TypeOnlyNamespaceValueUse,
                format!("Cannot use namespace '{name}' as a value."),
            ),
            ImportedName::Default | ImportedName::Named { .. } => (
                DiagnosticCode::TypeOnlyValueUse,
                format!("'{name}' only refers to a type, but is being used as a value here."),
            ),
        };
        out.push(Diagnostic::new(code, Severity::Error, range, message));
    }
}
