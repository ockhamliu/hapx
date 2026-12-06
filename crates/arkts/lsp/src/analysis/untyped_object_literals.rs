//! `arkts-no-untyped-obj-literals`.
//!
//! ArkTS rejects an object literal that does not correspond to a class or
//! interface type that the source explicitly declares. The restriction is
//! checked here, in the analysis layer, so the LSP publication edge and
//! `hapx check` consume the same diagnostics. The rule is deliberately
//! **fail-closed**: a contextual type the file's own lowering cannot prove is
//! a class/interface keeps the literal silent, and so does a context the
//! lowerer never modelled (imports, inherited/generic member surfaces, calls
//! to an unresolved callee, `satisfies`/`as const`).
//!
//! # What counts as a proven context
//!
//! The walk reads the file's one [`BodyMap`] (the shared lowering the type
//! stage already uses) and follows the same expression shape the checker
//! walks. A literal is silent when its context is a written annotation that
//! resolves to a locally declared class/interface, an alias of one, an array
//! element / tuple field / function parameter / return / object member of
//! one, or a union whose members include one. The polarity is measured against
//! DevEco Studio 26.0.0.851 / API 26:
//!
//! | source | real compiler | this rule |
//! | --- | --- | --- |
//! | `const x: I = { a: 1 };` | accepted | silent |
//! | `const x: C = { a: 1 };` (data-only class) | accepted | silent |
//! | `const x: Alias = { a: 1 };` (`type Alias = I`) | accepted | silent |
//! | `const x: I[] = [{ a: 1 }];` | accepted | silent |
//! | `const x: I = { inner: { a: 1 } };` | accepted | silent |
//! | `const x = { a: 1 };` | rejected | reported |
//! | `const x = { inner: { a: 1 } };` | rejected at both literals | both reported |
//! | `const x: Object = { a: 1 };` | rejected | reported |
//! | `const x: unknown = { a: 1 };` | rejected | reported |
//! | `const x: Record<string, number> = { a: 1 };` | rejected | silent (boundary) |
//!
//! # Deliberate boundaries
//!
//! Every refusal is a silence, never a fabricated diagnostic:
//!
//! * a named type that is imported or otherwise unresolved is not treated as
//!   a class/interface (`const x: ImportedI = { … }` stays silent);
//! * a generic base the file does not declare (`Record`, `Partial`, `Map`, …)
//!   is silent — the real compiler accepts `Partial<I>`/`Readonly<I>` and
//!   rejects `Record<string, number>`, and this layer cannot tell the
//!   utility-type families apart from the declaration surface available here;
//! * an interface/class member surface only carries **own annotated
//!   properties** (the existing `BodyMap::type_member_ref` fact); an inherited
//!   member, a call signature, a method-only shape, and a generic member are not
//!   expanded. A locally declared class/interface that writes an index
//!   signature is a proven negative context and reports, including when it is
//!   the only non-nullish member of a union;
//! * an untyped parameter is the language's implicit `any`, and the compiler
//!   accepts a literal argument there, so a missing parameter annotation is
//!   `unknown` context (silent), not "no context";
//! * `satisfies` and `as const` are lowered with no type, so their operand is
//!   silent; `as T` uses `T` as the context. The **ArkTS parser currently
//!   rejects `satisfies` before lowering** (a separate parser-language
//!   boundary, measured against the real compiler in the module's tests); the
//!   walker's fail-closed behavior is what applies when another language mode
//!   lowers it;
//! * a spread/computed member's value has no extractable contextual member
//!   type and is silent; the enclosing literal is still judged by its own
//!   context (`const x: I = { ...base }` silent, `const x = { ...base }`
//!   reported). The compiler additionally reports `arkts-no-spread` for these
//!   shapes; that separate restriction is not part of this rule;
//! * a class field initializer is not lowered as a body by this stage, so it
//!   is outside the walk (typed or untyped). Callable bodies, declarator
//!   initializers and module statements are covered;
//! * an ArkUI attribute chain (`.padding({ … }).width(…)`) is not a shape the
//!   lowerer models — the receiver is implied by the decorator — so only the
//!   chain's first argument survives as the statement's expression. A bare
//!   `{ … }` statement is a block in the source's grammar, never a value, so an
//!   object literal in a lowered block's statement position is that residue and
//!   is silent; the reference compiler accepts these attributes. A struct's
//!   `@Styles` member body stays outside the walk entirely (like a class field
//!   initializer); a global `@Styles` function is covered;
//! * a parenthesized chain argument (`.padding(({ … }))`) still reports: it
//!   lowers to the same `Paren(Object)` statement shape as the value-position
//!   statement `({ … });`, which must report, so this layer cannot tell them
//!   apart.

use std::collections::HashSet;

use crate::analysis::body::{
    Body, BodyMap, BodyOwner, Expr, ExprId, ObjectMember, Pat, PatId, TypeRef, TypeRefId,
};
use crate::analysis::def_map::Space;
use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::syntax::ast::ItemKind;

/// The reference's message; the issue asks for an English message that names
/// the required explicit class/interface type.
pub const MESSAGE: &str = "Object literal must correspond to some explicitly declared class or interface (arkts-no-untyped-obj-literals)";

/// Run the rule over one file's lowered bodies.
///
/// Prefer the shared pipeline's snapshot body map
/// ([`AnalysisSnapshot::body_map_of`](crate::analysis::snapshot::AnalysisSnapshot::body_map_of)):
/// the type stage lowered the same map, so the rule adds no parse and no
/// lowering on the `hapx check`/LSP path.
pub fn diagnostics(map: &BodyMap) -> Vec<Diagnostic> {
    let Some(module) = map.def_index_for(&BodyOwner::Module) else {
        return Vec::new();
    };
    let imports: HashSet<&str> = map
        .tree()
        .imports
        .iter()
        .map(|binding| binding.binding.as_str())
        .collect();
    let rule = Rule {
        map,
        module,
        imports,
    };
    let mut out = Vec::new();
    for index in 0..map.def_count() {
        rule.walk_def(index, &mut out);
    }
    out
}

/// The context a statement's expression carries.
///
/// An object literal in a lowered block's statement position is an attribute
/// chain's first argument (a bare `{ … }` statement is a block, never a value),
/// so it has no context and stays silent.
fn statement_context(body: &Body, statement: ExprId) -> Context {
    match body.exprs.get(statement.index()) {
        Some(Expr::Object(_)) => Context::Unknown,
        _ => Context::None,
    }
}

/// One written type annotation, together with the body arena that owns it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WrittenType {
    /// Extended def index whose `body.type_refs` arena owns `type_ref`.
    owner: usize,
    type_ref: TypeRefId,
}

/// The contextual type of one expression.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Context {
    /// No contextual type at all: an object literal here is untyped.
    None,
    /// A type the source wrote.
    Written(WrittenType),
    /// A context the walk cannot prove (import, unresolved member, unmodelled
    /// shape). A literal here is not reported.
    Unknown,
}

/// What a written context proves about the literal's correspondence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Truth {
    /// A class/interface (or an alias/union that includes one).
    Proven,
    /// Explicitly not a class/interface: a type literal, tuple, function,
    /// primitive, `Object`, `any`/`unknown`, intersection, and the like.
    NotProven,
    /// The file's own surface cannot decide.
    Unknown,
}

/// The parsed shape of a function type annotation.
struct FunctionShape {
    /// One entry per parameter; `None` is the language's implicit `any` and
    /// therefore [`Context::Unknown`] for an argument.
    params: Vec<Option<WrittenType>>,
    /// The returned type annotation, when written.
    ret: Option<WrittenType>,
    /// A trailing rest parameter's absorbed element type.
    rest: Option<WrittenType>,
}

/// The signature a call/new site relates its arguments to.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CallSignature {
    params: Vec<Option<WrittenType>>,
    rest: Option<WrittenType>,
}

struct Rule<'a> {
    map: &'a BodyMap,
    module: usize,
    imports: HashSet<&'a str>,
}

impl<'a> Rule<'a> {
    // ---------------------------------------------------------------- defs

    fn walk_def(&self, index: usize, out: &mut Vec<Diagnostic>) {
        let Some(def) = self.map.def_at(index) else {
            return;
        };
        if let Some(declarator) = def.body.declarator.clone() {
            let context = declarator
                .type_ref
                .map(|type_ref| {
                    Context::Written(WrittenType {
                        owner: index,
                        type_ref,
                    })
                })
                .unwrap_or(Context::None);
            if let Some(initializer) = declarator.initializer {
                self.walk_expr(index, initializer, context, Context::None, out);
            }
            return;
        }
        let return_context = def
            .body
            .ret
            .map(|type_ref| {
                Context::Written(WrittenType {
                    owner: index,
                    type_ref,
                })
            })
            .unwrap_or(Context::None);
        // Parameter defaults are not part of the body root; walk them with the
        // parameter's own annotation, or with the implicit-any context when it
        // wrote none.
        for parameter in &def.body.params {
            let Some(initializer) = parameter.initializer else {
                continue;
            };
            let context = self
                .parameter_written(index, &def.body, parameter.pat)
                .map(Context::Written)
                .unwrap_or(Context::Unknown);
            self.walk_expr(index, initializer, context, Context::None, out);
        }
        if let Some(root) = def.body.root_expr {
            self.walk_expr(index, root, Context::None, return_context, out);
        }
    }

    // ----------------------------------------------------------- expressions

    fn walk_expr(
        &self,
        index: usize,
        id: ExprId,
        context: Context,
        return_context: Context,
        out: &mut Vec<Diagnostic>,
    ) {
        let Some(body) = self.map.def_at(index).map(|def| &def.body) else {
            return;
        };
        let Some(expr) = body.exprs.get(id.index()).cloned() else {
            return;
        };
        match expr {
            Expr::Object(members) => {
                self.walk_object(index, id, &members, context, return_context, out);
            }
            Expr::Array(elements) => {
                self.walk_array(index, &elements, context, return_context, out);
            }
            Expr::Block(statements) => {
                for statement in statements {
                    let context = statement_context(body, statement);
                    self.walk_expr(index, statement, context, return_context, out);
                }
            }
            Expr::Decl { declarators, .. } => {
                for declarator in declarators {
                    let context = declarator
                        .type_ref
                        .map(|type_ref| {
                            Context::Written(WrittenType {
                                owner: index,
                                type_ref,
                            })
                        })
                        .unwrap_or(Context::None);
                    if let Some(initializer) = declarator.initializer {
                        self.walk_expr(index, initializer, context, Context::None, out);
                    }
                }
            }
            Expr::Return(value) => {
                self.walk_optional(index, value, return_context, Context::None, out);
            }
            Expr::Arrow(callable) | Expr::Function(callable) => {
                self.walk_callable(index, body, &callable, context, return_context, out);
            }
            Expr::Call { callee, args, .. } => {
                self.walk_expr(index, callee, Context::None, return_context, out);
                let signature = self.call_signature(body, callee);
                self.walk_arguments(index, &args, signature.as_ref(), return_context, out);
            }
            Expr::New { callee, args, .. } => {
                self.walk_expr(index, callee, Context::None, return_context, out);
                let signature = self.constructor_signature(body, callee);
                self.walk_arguments(index, &args, signature.as_ref(), return_context, out);
            }
            Expr::Assert { inner, ty } => {
                // `satisfies` and `as const` are lowered with `ty: None`; their
                // operand is a boundary and stays silent. `as T` carries the
                // written type and uses it as the context.
                let inner_context = ty
                    .map(|type_ref| {
                        Context::Written(WrittenType {
                            owner: index,
                            type_ref,
                        })
                    })
                    .unwrap_or(Context::Unknown);
                self.walk_expr(index, inner, inner_context, return_context, out);
            }
            Expr::Paren(inner) => {
                self.walk_expr(index, inner, context, return_context, out);
            }
            Expr::Cond { cond, then, els } => {
                self.walk_expr(index, cond, Context::None, return_context, out);
                self.walk_expr(index, then, context, return_context, out);
                self.walk_expr(index, els, context, return_context, out);
            }
            Expr::Seq(items) => {
                let Some((last, earlier)) = items.split_last() else {
                    return;
                };
                for item in earlier {
                    self.walk_expr(index, *item, Context::None, return_context, out);
                }
                self.walk_expr(index, *last, context, return_context, out);
            }
            Expr::Binary { op, lhs, rhs } => {
                if matches!(op, crate::analysis::body::BinOp::Assign) {
                    self.walk_expr(index, lhs, Context::None, return_context, out);
                    let value_context = self
                        .assignment_target_written(index, lhs)
                        .map(Context::Written)
                        .unwrap_or(Context::Unknown);
                    self.walk_expr(index, rhs, value_context, return_context, out);
                } else if matches!(
                    op,
                    crate::analysis::body::BinOp::And
                        | crate::analysis::body::BinOp::Or
                        | crate::analysis::body::BinOp::Nullish
                ) {
                    self.walk_expr(index, lhs, Context::None, return_context, out);
                    self.walk_expr(index, rhs, context, return_context, out);
                } else {
                    self.walk_expr(index, lhs, Context::None, return_context, out);
                    self.walk_expr(index, rhs, Context::None, return_context, out);
                }
            }
            Expr::Member { object, .. } => {
                self.walk_expr(index, object, Context::None, return_context, out);
            }
            Expr::Element {
                object,
                index: element,
                ..
            } => {
                self.walk_expr(index, object, Context::None, return_context, out);
                self.walk_expr(index, element, Context::None, return_context, out);
            }
            Expr::Unary { operand, .. } => {
                self.walk_expr(index, operand, Context::None, return_context, out);
            }
            Expr::Template(items) => {
                for item in items {
                    self.walk_expr(index, item, Context::None, return_context, out);
                }
            }
            Expr::TaggedTemplate(tag) => {
                self.walk_optional(index, tag, Context::None, return_context, out);
            }
            Expr::Spread(operand) => {
                // A spread operand may be an arbitrary object; the reference
                // also rejects its shape with a different restriction, so this
                // rule stays silent on it.
                self.walk_optional(index, operand, Context::Unknown, return_context, out);
            }
            Expr::Yield(operand) => {
                self.walk_optional(index, operand, Context::Unknown, return_context, out);
            }
            Expr::If { cond, branches } => {
                self.walk_expr(index, cond, Context::None, return_context, out);
                for branch in branches {
                    self.walk_expr(index, branch, Context::None, return_context, out);
                }
            }
            Expr::While { cond, body } | Expr::DoWhile { cond, body } => {
                self.walk_optional(index, cond, Context::None, return_context, out);
                self.walk_optional(index, body, Context::None, return_context, out);
            }
            Expr::For {
                init,
                cond,
                update,
                body,
            } => {
                for part in [init, cond, update].into_iter().flatten() {
                    self.walk_expr(index, part, Context::None, return_context, out);
                }
                self.walk_optional(index, body, Context::None, return_context, out);
            }
            Expr::ForIn {
                head,
                iterable,
                body,
            } => {
                for part in [head, iterable].into_iter().flatten() {
                    self.walk_expr(index, part, Context::None, return_context, out);
                }
                self.walk_optional(index, body, Context::None, return_context, out);
            }
            Expr::Try {
                block,
                catch_binding: _,
                catch_block,
                finally_block,
            } => {
                for part in [block, catch_block, finally_block].into_iter().flatten() {
                    self.walk_expr(index, part, Context::None, return_context, out);
                }
            }
            Expr::Switch {
                discriminant,
                cases,
            } => {
                self.walk_optional(index, discriminant, Context::None, return_context, out);
                for case in cases {
                    self.walk_optional(index, case.expr, Context::None, return_context, out);
                    for statement in case.body {
                        self.walk_expr(index, statement, Context::None, return_context, out);
                    }
                }
            }
            Expr::Throw(value) => {
                self.walk_optional(index, value, Context::None, return_context, out);
            }
            Expr::With { cond, body } => {
                self.walk_optional(index, cond, Context::None, return_context, out);
                self.walk_optional(index, body, Context::None, return_context, out);
            }
            Expr::Labeled(body) => {
                self.walk_optional(index, body, Context::None, return_context, out);
            }
            // Value leaves and statement placeholders carry no child.
            Expr::Error
            | Expr::Lit(_)
            | Expr::Name(_)
            | Expr::This
            | Expr::Empty
            | Expr::Component { .. } => {}
            // Any shape this walk does not model fails closed: a context it
            // cannot follow must not turn into an "untyped" report.
            _ => {}
        }
    }

    /// Walk an optional child with one context; the `None` case is the
    /// language's "no child here" and does nothing.
    fn walk_optional(
        &self,
        index: usize,
        id: Option<ExprId>,
        context: Context,
        return_context: Context,
        out: &mut Vec<Diagnostic>,
    ) {
        if let Some(id) = id {
            self.walk_expr(index, id, context, return_context, out);
        }
    }

    /// Walk an object literal and its members.
    fn walk_object(
        &self,
        index: usize,
        id: ExprId,
        members: &[ObjectMember],
        context: Context,
        return_context: Context,
        out: &mut Vec<Diagnostic>,
    ) {
        match context {
            Context::Unknown => {
                for member in members {
                    self.walk_expr(index, member.value, Context::Unknown, return_context, out);
                }
            }
            Context::None => {
                self.report(index, id, out);
                for member in members {
                    self.walk_expr(index, member.value, Context::None, return_context, out);
                }
            }
            Context::Written(written) => {
                if self.classify(written, 0) == Truth::NotProven {
                    self.report(index, id, out);
                }
                for member in members {
                    let member_context = member
                        .name
                        .as_deref()
                        .and_then(|name| self.member_written(written, name, 0))
                        .map(Context::Written)
                        .unwrap_or(Context::Unknown);
                    self.walk_expr(index, member.value, member_context, return_context, out);
                }
            }
        }
    }

    /// Walk an array literal against its contextual array/tuple type.
    fn walk_array(
        &self,
        index: usize,
        elements: &[ExprId],
        context: Context,
        return_context: Context,
        out: &mut Vec<Diagnostic>,
    ) {
        for (position, element) in elements.iter().enumerate() {
            let element_context = self.element_context(context, position);
            self.walk_expr(index, *element, element_context, return_context, out);
        }
    }

    /// Walk call/new arguments against parameter contexts.
    fn walk_arguments(
        &self,
        index: usize,
        args: &[ExprId],
        signature: Option<&CallSignature>,
        return_context: Context,
        out: &mut Vec<Diagnostic>,
    ) {
        let Some(signature) = signature else {
            for arg in args {
                self.walk_expr(index, *arg, Context::Unknown, return_context, out);
            }
            return;
        };
        let rest_index = signature
            .rest
            .map(|_| signature.params.len().saturating_sub(1));
        for (position, arg) in args.iter().enumerate() {
            let context = if rest_index.is_some_and(|rest| position >= rest) {
                signature
                    .rest
                    .map(Context::Written)
                    .unwrap_or(Context::Unknown)
            } else if let Some(parameter) = signature.params.get(position) {
                parameter.map(Context::Written).unwrap_or(Context::Unknown)
            } else {
                // Too many arguments is another relation; this rule does not
                // invent a context for the excess position.
                Context::Unknown
            };
            self.walk_expr(index, *arg, context, return_context, out);
        }
    }

    /// A contextual function's shape, used for an arrow/function expression.
    fn walk_callable(
        &self,
        index: usize,
        body: &Body,
        callable: &crate::analysis::body::Callable,
        context: Context,
        _return_context: Context,
        out: &mut Vec<Diagnostic>,
    ) {
        let shape = match context {
            Context::Written(written) => self.function_shape(written, 0),
            Context::Unknown => None,
            Context::None => None,
        };
        let return_context = match callable.ret {
            Some(type_ref) => Context::Written(WrittenType {
                owner: index,
                type_ref,
            }),
            None => match shape.as_ref() {
                Some(shape) => shape.ret.map(Context::Written).unwrap_or(Context::Unknown),
                None if context == Context::Unknown => Context::Unknown,
                None => Context::None,
            },
        };
        for (position, parameter) in callable.params.iter().enumerate() {
            let own = self.parameter_written(index, body, parameter.pat);
            let context = own
                .or_else(|| {
                    shape
                        .as_ref()
                        .and_then(|shape| shape.params.get(position).copied().flatten())
                })
                .map(Context::Written)
                .unwrap_or(Context::Unknown);
            if let Some(initializer) = parameter.initializer {
                self.walk_expr(index, initializer, context, Context::None, out);
            }
        }
        if let Some(body_expr) = callable.body {
            self.walk_expr(index, body_expr, return_context, Context::None, out);
        }
    }

    // -------------------------------------------------------------- context

    /// The written type of a parameter's binding pattern.
    fn parameter_written(&self, index: usize, body: &Body, pat: PatId) -> Option<WrittenType> {
        match body.patterns.get(pat.index())? {
            Pat::Bind {
                ty: Some(type_ref), ..
            } => Some(WrittenType {
                owner: index,
                type_ref: *type_ref,
            }),
            _ => None,
        }
    }

    /// The declared type of a simple assignment target, when the file's own
    /// surface proves it.
    fn assignment_target_written(&self, index: usize, target: ExprId) -> Option<WrittenType> {
        // Only a simple name is resolved: member/element targets and shadowed
        // or merged bindings stay unknown.
        let body = self.map.def_at(index)?.body.clone();
        let Expr::Name(name) = body.exprs.get(target.index())? else {
            return None;
        };
        let ids = self.map.def_map().lookup(Space::Value, name.as_ref())?;
        if ids.len() != 1 {
            return None;
        }
        let owner = BodyOwner::Declaration(ids[0]);
        let def_index = self.map.def_index_for(&owner)?;
        let declarator = self.map.def_at(def_index)?.body.declarator.as_ref()?;
        declarator.type_ref.map(|type_ref| WrittenType {
            owner: def_index,
            type_ref,
        })
    }

    /// A call site's parameter signature from a local function or a local
    /// callable-typed binding. Anything else (member call, import, overload
    /// ambiguity) is unknown.
    fn call_signature(&self, body: &Body, callee: ExprId) -> Option<CallSignature> {
        let Expr::Name(name) = body.exprs.get(callee.index())? else {
            return None;
        };
        let ids = self.map.def_map().lookup(Space::Value, name.as_ref())?;
        let mut bodies = Vec::new();
        let mut declarations = Vec::new();
        for id in ids {
            let Some(entry) = self.map.tree().get(*id) else {
                continue;
            };
            match entry.kind {
                ItemKind::Function => {
                    if let Some(def_index) = self.map.def_index_for(&BodyOwner::Declaration(*id))
                        && self.map.def_at(def_index).is_some()
                    {
                        bodies.push(def_index);
                    }
                }
                ItemKind::Const | ItemKind::Let | ItemKind::Var => {
                    declarations.push(*id);
                }
                _ => {}
            }
        }
        if bodies.len() == 1 {
            let def = self.map.def_at(bodies[0])?;
            return Some(CallSignature {
                params: def
                    .body
                    .params
                    .iter()
                    .map(|parameter| self.parameter_written(bodies[0], &def.body, parameter.pat))
                    .collect(),
                rest: def
                    .body
                    .params
                    .iter()
                    .rev()
                    .find(|parameter| parameter.rest)
                    .and_then(|parameter| {
                        self.parameter_written(bodies[0], &def.body, parameter.pat)
                    })
                    .and_then(|written| self.array_element(written, 0)),
            });
        }
        if !bodies.is_empty() {
            // Overload group with several bodies: do not pick one.
            return None;
        }
        if declarations.len() != 1 {
            return None;
        }
        let def_index = self
            .map
            .def_index_for(&BodyOwner::Declaration(declarations[0]))?;
        let def = self.map.def_at(def_index)?;
        let declarator = def.body.declarator.clone()?;
        if let Some(type_ref) = declarator.type_ref {
            return self
                .function_shape(
                    WrittenType {
                        owner: def_index,
                        type_ref,
                    },
                    0,
                )
                .map(|shape| CallSignature {
                    params: shape.params,
                    rest: shape.rest,
                });
        }
        let initializer = declarator.initializer?;
        let expr = def.body.exprs.get(initializer.index())?.clone();
        match expr {
            Expr::Arrow(callable) | Expr::Function(callable) => Some(CallSignature {
                params: callable
                    .params
                    .iter()
                    .map(|parameter| self.parameter_written(def_index, &def.body, parameter.pat))
                    .collect(),
                rest: callable
                    .params
                    .iter()
                    .rev()
                    .find(|parameter| parameter.rest)
                    .and_then(|parameter| {
                        self.parameter_written(def_index, &def.body, parameter.pat)
                    })
                    .and_then(|written| self.array_element(written, 0)),
            }),
            _ => None,
        }
    }

    /// A `new` site's constructor parameter signature for a locally declared
    /// class. A class with no constructor is the implicit zero-argument one.
    fn constructor_signature(&self, body: &Body, callee: ExprId) -> Option<CallSignature> {
        let Expr::Name(name) = body.exprs.get(callee.index())? else {
            return None;
        };
        let entry = self.map.tree().find_by_name(name.as_ref())?;
        if !matches!(entry.kind, ItemKind::Class | ItemKind::Struct) {
            return None;
        }
        let constructors = self.map.class_constructors(name.as_ref())?;
        let type_ref = match (
            constructors.implementations.as_slice(),
            constructors.signatures.as_slice(),
        ) {
            ([implementation], _) => implementation.signature,
            ([], [signature]) => signature.signature,
            ([], []) => return None,
            _ => return None,
        };
        let shape = self.function_shape(
            WrittenType {
                owner: self.module,
                type_ref,
            },
            0,
        )?;
        Some(CallSignature {
            params: shape.params,
            rest: shape.rest,
        })
    }

    /// The context of one array element position.
    fn element_context(&self, context: Context, position: usize) -> Context {
        let Context::Written(written) = context else {
            return context;
        };
        let Some(type_ref) = self.type_ref(written) else {
            return Context::Unknown;
        };
        match type_ref {
            TypeRef::Array(element) => Context::Written(WrittenType {
                owner: written.owner,
                type_ref: *element,
            }),
            TypeRef::Generic { base, args }
                if matches!(base.as_ref(), "Array" | "ReadonlyArray") =>
            {
                args.first()
                    .map(|type_ref| {
                        Context::Written(WrittenType {
                            owner: written.owner,
                            type_ref: *type_ref,
                        })
                    })
                    .unwrap_or(Context::Unknown)
            }
            TypeRef::Tuple { fields } => fields
                .get(position)
                .map(|(type_ref, _)| {
                    Context::Written(WrittenType {
                        owner: written.owner,
                        type_ref: *type_ref,
                    })
                })
                .unwrap_or(Context::Unknown),
            TypeRef::Name(name) => {
                if let Some(alias) = self.resolve_alias(written, name.as_ref(), 0) {
                    self.element_context(Context::Written(alias), position)
                } else {
                    Context::Unknown
                }
            }
            _ => Context::Unknown,
        }
    }

    /// The element type of an array-typed annotation, for a rest parameter.
    fn array_element(&self, written: WrittenType, depth: usize) -> Option<WrittenType> {
        if depth > 16 {
            return None;
        }
        match self.type_ref(written)? {
            TypeRef::Array(element) => Some(WrittenType {
                owner: written.owner,
                type_ref: *element,
            }),
            TypeRef::Generic { base, args }
                if matches!(base.as_ref(), "Array" | "ReadonlyArray") =>
            {
                args.first().map(|type_ref| WrittenType {
                    owner: written.owner,
                    type_ref: *type_ref,
                })
            }
            TypeRef::Name(name) => {
                let alias = self.resolve_alias(written, name.as_ref(), depth + 1)?;
                self.array_element(alias, depth + 1)
            }
            _ => None,
        }
    }

    /// A written member's declared type from the file's own member surface.
    fn member_written(
        &self,
        written: WrittenType,
        member: &str,
        depth: usize,
    ) -> Option<WrittenType> {
        if depth > 16 {
            return None;
        }
        match self.type_ref(written)? {
            TypeRef::Name(name) => self.named_member(written, name.as_ref(), member, depth + 1),
            TypeRef::Generic { base, .. } => {
                self.named_member(written, base.as_ref(), member, depth + 1)
            }
            TypeRef::Object { props, .. } => props.iter().find_map(|(name, type_ref, _)| {
                (name.as_deref() == Some(member)).then_some(WrittenType {
                    owner: written.owner,
                    type_ref: *type_ref,
                })
            }),
            TypeRef::Union(members) => {
                let mut carriers = Vec::new();
                for type_ref in members {
                    let candidate = WrittenType {
                        owner: written.owner,
                        type_ref: *type_ref,
                    };
                    if self.member_written(candidate, member, depth + 1).is_some() {
                        carriers.push(candidate);
                    }
                }
                if carriers.len() == 1 {
                    self.member_written(carriers[0], member, depth + 1)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// A member of a locally declared class/interface, from
    /// [`BodyMap::type_member_ref`].
    fn named_member(
        &self,
        written: WrittenType,
        name: &str,
        member: &str,
        depth: usize,
    ) -> Option<WrittenType> {
        if matches!(self.resolve_name(written, name, depth + 1), Truth::Proven) {
            return self
                .map
                .type_member_ref(name, member)
                .map(|member| WrittenType {
                    owner: self.module,
                    type_ref: member.type_ref,
                });
        }
        if let Some(alias) = self.resolve_alias(written, name, depth + 1) {
            return self.member_written(alias, member, depth + 1);
        }
        None
    }

    // ------------------------------------------------------------ classifier

    fn type_ref(&self, written: WrittenType) -> Option<&TypeRef> {
        self.map
            .def_at(written.owner)?
            .body
            .type_refs
            .get(written.type_ref.index())
    }

    /// Classify a written annotation. `depth` guards alias cycles.
    fn classify(&self, written: WrittenType, depth: usize) -> Truth {
        if depth > 16 {
            return Truth::Unknown;
        }
        let Some(type_ref) = self.type_ref(written) else {
            return Truth::Unknown;
        };
        match type_ref {
            TypeRef::Name(name) => self.resolve_name(written, name, depth + 1),
            TypeRef::Generic { base, .. } => {
                if matches!(base.as_ref(), "Array" | "ReadonlyArray") {
                    return Truth::NotProven;
                }
                match self.resolve_name(written, base, depth + 1) {
                    Truth::Proven => Truth::Proven,
                    // A generic reference this file does not declare is a
                    // built-in/utility/boundary surface. The same spelling may
                    // be accepted (`Partial<I>`) or rejected (`Record<…>`);
                    // silence is the only safe answer.
                    _ => Truth::Unknown,
                }
            }
            TypeRef::Array(_) => Truth::NotProven,
            TypeRef::Tuple { .. } => Truth::NotProven,
            TypeRef::Union(members) => {
                let mut unknown = false;
                for type_ref in members {
                    let candidate = WrittenType {
                        owner: written.owner,
                        type_ref: *type_ref,
                    };
                    match self.classify(candidate, depth + 1) {
                        Truth::Proven => return Truth::Proven,
                        Truth::Unknown => unknown = true,
                        Truth::NotProven => {}
                    }
                }
                if unknown {
                    Truth::Unknown
                } else {
                    Truth::NotProven
                }
            }
            TypeRef::Intersection(_) => Truth::NotProven,
            TypeRef::Function { .. } => Truth::NotProven,
            TypeRef::Literal(_) => Truth::NotProven,
            TypeRef::Object { .. } => Truth::NotProven,
            TypeRef::Unknown => Truth::NotProven,
        }
    }

    /// Resolve a written name against the file's declarations and imports.
    fn resolve_name(&self, written: WrittenType, name: &str, depth: usize) -> Truth {
        if depth > 16 {
            return Truth::Unknown;
        }
        if let Some(ids) = self.map.def_map().lookup(Space::Type, name) {
            let mut alias = None;
            for id in ids {
                let Some(entry) = self.map.tree().get(*id) else {
                    continue;
                };
                match entry.kind {
                    ItemKind::Class | ItemKind::Struct | ItemKind::Interface => {
                        return if self.map.type_has_index_signature(name) {
                            Truth::NotProven
                        } else {
                            Truth::Proven
                        };
                    }
                    ItemKind::TypeAlias => alias = Some(*id),
                    _ => {}
                }
            }
            if alias.is_some() {
                let Some(at) = self
                    .map
                    .def_at(written.owner)
                    .and_then(|def| def.source_map.type_ref_range(written.type_ref))
                    .map(|range| range.start())
                else {
                    return Truth::Unknown;
                };
                if let Some(target) = self.map.alias_type_ref(name, written.owner, Some(at)) {
                    return self.classify(
                        WrittenType {
                            owner: self.module,
                            type_ref: target,
                        },
                        depth + 1,
                    );
                }
                // A generic or shadowed alias is not a proven class/interface.
                return Truth::Unknown;
            }
        }
        // A built-in surface the file does not declare: primitives and the
        // `Object` wrapper cannot be an explicit class/interface context. A
        // **local** declaration of the same name was handled above, so a
        // project's `interface Object` augmentation is not flattened into this
        // branch.
        if matches!(
            name,
            "number"
                | "string"
                | "boolean"
                | "bigint"
                | "symbol"
                | "object"
                | "void"
                | "null"
                | "undefined"
                | "never"
                | "any"
                | "unknown"
                | "Object"
        ) {
            return Truth::NotProven;
        }
        if self.imports.contains(name) {
            return Truth::Unknown;
        }
        if self.map.def_at(written.owner).is_some_and(|def| {
            def.body
                .type_params
                .iter()
                .any(|param| param.name.as_ref() == name)
        }) {
            return Truth::Unknown;
        }
        // A name the file neither declares nor imports. `Object`/primitives
        // are handled above; every other unresolved name is a global/SDK
        // surface this stage has no evidence for, so it fails closed.
        Truth::Unknown
    }

    /// Resolve a `type` alias to its target, by name, in module scope.
    fn resolve_alias(&self, written: WrittenType, name: &str, depth: usize) -> Option<WrittenType> {
        if depth > 16 {
            return None;
        }
        let at = self
            .map
            .def_at(written.owner)
            .and_then(|def| def.source_map.type_ref_range(written.type_ref))
            .map(|range| range.start());
        let target = self.map.alias_type_ref(name, written.owner, at)?;
        Some(WrittenType {
            owner: self.module,
            type_ref: target,
        })
    }

    /// The function shape of a written annotation, when it is exactly a
    /// function type (through aliases).
    fn function_shape(&self, written: WrittenType, depth: usize) -> Option<FunctionShape> {
        if depth > 16 {
            return None;
        }
        match self.type_ref(written)? {
            TypeRef::Function { params, ret, .. } => Some(FunctionShape {
                params: params
                    .iter()
                    .map(|parameter| {
                        Some(WrittenType {
                            owner: written.owner,
                            type_ref: parameter.ty,
                        })
                    })
                    .collect(),
                ret: Some(WrittenType {
                    owner: written.owner,
                    type_ref: *ret,
                }),
                rest: params
                    .iter()
                    .rev()
                    .find(|parameter| parameter.rest)
                    .and_then(|parameter| {
                        self.array_element(
                            WrittenType {
                                owner: written.owner,
                                type_ref: parameter.ty,
                            },
                            depth + 1,
                        )
                    }),
            }),
            TypeRef::Name(name) => {
                let alias = self.resolve_alias(written, name.as_ref(), depth + 1)?;
                self.function_shape(alias, depth + 1)
            }
            _ => None,
        }
    }

    // -------------------------------------------------------------- reports

    fn report(&self, index: usize, id: ExprId, out: &mut Vec<Diagnostic>) {
        let Some(range) = self
            .map
            .def_at(index)
            .and_then(|def| def.source_map.expr_range(id))
        else {
            return;
        };
        out.push(Diagnostic::new(
            DiagnosticCode::RestrictionUntypedObjectLiteral,
            Severity::Error,
            range,
            MESSAGE,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lower one source through the same parse/body entry the pipeline uses
    /// and run the rule. The fixtures are parser-clean; a recovery error would
    /// make the polarity meaningless, so the helper asserts it.
    fn diagnostics_for(source: &str) -> Vec<Diagnostic> {
        let parsed = crate::syntax::parse(source);
        assert!(
            parsed.errors.is_empty(),
            "fixture must parse cleanly: {:?}",
            parsed.errors
        );
        let body_map = BodyMap::lower(&parsed);
        diagnostics(&body_map)
    }

    fn starts(source: &str, needle: &str) -> usize {
        source
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not in source"))
    }

    const INTERFACE: &str = "interface I { a: number; }\n";

    #[test]
    fn an_untyped_literal_is_reported_at_its_start() {
        let source = "const value = { a: 1 };\n";
        let diagnostics = diagnostics_for(source);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(
            diagnostics[0].code,
            DiagnosticCode::RestrictionUntypedObjectLiteral
        );
        assert_eq!(diagnostics[0].severity, Severity::Error);
        assert_eq!(
            u32::from(diagnostics[0].range.start()) as usize,
            starts(source, "{ a: 1 }")
        );
        assert_eq!(diagnostics[0].message, MESSAGE);
    }

    #[test]
    fn explicit_class_and_interface_contexts_stay_silent() {
        for source in [
            format!("{INTERFACE}const value: I = {{ a: 1 }};\n"),
            "class C { a: number = 1; }\nconst value: C = { a: 1 };\n".to_string(),
            "type Alias = I;\nconst value: Alias = { a: 1 };\n".to_string(),
            "const value: I | undefined = { a: 1 };\n".to_string(),
        ] {
            assert!(
                diagnostics_for(&source).is_empty(),
                "typed context must stay silent: {source}"
            );
        }
    }

    #[test]
    fn a_locally_declared_generic_interface_is_a_proven_context() {
        let source = "\
interface Box<T> { value: T; }
const box: Box<number> = { value: 1 };
";
        assert!(diagnostics_for(source).is_empty());
    }

    #[test]
    fn typed_function_parameter_and_return_contexts_stay_silent() {
        let source = "\
function takes(value: I): I {
  return { a: 1 };
}
takes({ a: 1 });
const factory: () => I = () => ({ a: 1 });
";
        assert!(diagnostics_for(source).is_empty());
    }

    #[test]
    fn typed_array_and_tuple_elements_stay_silent() {
        for source in [
            "const values: I[] = [{ a: 1 }];\n".to_string(),
            "const values: Array<I> = [{ a: 1 }];\n".to_string(),
            "const pair: [I, number] = [{ a: 1 }, 2];\n".to_string(),
        ] {
            assert!(
                diagnostics_for(&source).is_empty(),
                "array/tuple element context must stay silent: {source}"
            );
        }
    }

    #[test]
    fn as_and_nested_typed_literals_stay_silent() {
        let source = "\
const asserted = { a: 1 } as I;
const nested: N = { inner: { a: 1 } };
";
        assert!(diagnostics_for(source).is_empty());
    }

    #[test]
    fn satisfies_operand_is_fail_closed_when_the_language_lowers_it() {
        // The ArkTS parser reports `satisfies` as unavailable before this
        // stage (a separate parser-language boundary, recorded in the module
        // docs). When the TypeScript grammar does lower it, `body.rs` records
        // the assertion with no target type; the rule must stay silent rather
        // than guess the asserted type.
        let source = "interface I { a: number; }\nconst value = { a: 1 } satisfies I;\n";
        let parsed =
            crate::syntax::parse_with_config(source, crate::syntax::ParseConfig::typescript());
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let body_map = BodyMap::lower(&parsed);
        assert!(diagnostics(&body_map).is_empty());
    }

    #[test]
    fn nested_untyped_chain_reports_every_literal() {
        let source = "const value = { inner: { a: 1 } };\n";
        let diagnostics = diagnostics_for(source);
        assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
        let offsets: Vec<u32> = diagnostics
            .iter()
            .map(|diagnostic| u32::from(diagnostic.range.start()))
            .collect();
        assert!(offsets.contains(&(starts(source, "{ inner:") as u32)));
        assert!(offsets.contains(&(starts(source, "{ a: 1 }") as u32)));
    }

    #[test]
    fn untyped_array_elements_and_arrow_returns_are_reported() {
        let source = "\
const values = [{ a: 1 }];
const factory = () => ({ a: 1 });
";
        let diagnostics = diagnostics_for(source);
        assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
    }

    #[test]
    fn untyped_parameter_and_unresolved_callee_fail_closed() {
        // An unannotated parameter is implicit `any`; the compiler accepts a
        // literal argument there and reports the parameter's own restriction
        // instead. An imported/unresolved callee's signature is not proven.
        let source = "\
import { external } from './other';
function untyped(value) {}
untyped({ a: 1 });
external({ a: 1 });
";
        assert!(diagnostics_for(source).is_empty());
    }

    #[test]
    fn imported_named_type_context_fails_closed() {
        let source = "import { Imported } from './other';\nconst value: Imported = { a: 1 };\n";
        assert!(diagnostics_for(source).is_empty());
    }

    #[test]
    fn object_unknown_and_inline_object_contexts_are_reported() {
        for source in [
            "const value: Object = { a: 1 };\n".to_string(),
            "const value: unknown = { a: 1 };\n".to_string(),
            "const value: { a: number } = { a: 1 };\n".to_string(),
            "const value: I & { b: number } = { a: 1, b: 2 };\n".to_string(),
        ] {
            assert_eq!(
                diagnostics_for(&source).len(),
                1,
                "context must be rejected: {source}"
            );
        }
    }

    #[test]
    fn index_signature_contexts_report_direct_and_union_members() {
        let sources = [
            "\
interface Indexed { [key: string]: number; }
const direct: Indexed = { a: 1 };
",
            "\
interface Indexed { [key: string]: number; }
const union: Indexed | undefined = { a: 1 };
",
        ];
        for source in sources {
            let diagnostics = diagnostics_for(source);
            assert_eq!(diagnostics.len(), 1, "{source}\n{diagnostics:?}");
            let literal = source.find("{ a: 1 }").expect("literal") as u32;
            assert_eq!(u32::from(diagnostics[0].range.start()), literal);
        }
    }

    #[test]
    fn a_union_with_a_plain_interface_is_still_a_proven_context() {
        let source = "\
interface Plain { a: number; }
const value: Plain | undefined = { a: 1 };
";
        assert!(diagnostics_for(source).is_empty());
    }

    #[test]
    fn nested_inline_union_literals_report_each_unproven_literal() {
        let source = "\
const value: { outer: { a: number } } | undefined = { outer: { a: 1 } };
";
        let diagnostics = diagnostics_for(source);
        assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
        let offsets: Vec<u32> = diagnostics
            .iter()
            .map(|diagnostic| u32::from(diagnostic.range.start()))
            .collect();
        assert!(offsets.contains(&(source.rfind("{ outer:").expect("outer literal") as u32)));
        assert!(offsets.contains(&(starts(source, "{ a: 1 }") as u32)));
    }

    #[test]
    fn nested_typed_interface_members_remain_proven() {
        let source = "\
interface Inner { a: number; }
interface Outer { outer: Inner; }
const value: Outer = { outer: { a: 1 } };
";
        assert!(diagnostics_for(source).is_empty());
    }

    #[test]
    fn generic_utility_context_fails_closed() {
        // The real compiler accepts Partial<I>/Readonly<I> and rejects
        // Record<string, number>; without a declaration surface this stage
        // cannot tell the utility families apart, so every generic base it
        // does not declare stays silent (documented boundary).
        for source in [
            "const value: Partial<I> = { a: 1 };\n".to_string(),
            "const value: Record<string, number> = { a: 1 };\n".to_string(),
        ] {
            assert!(
                diagnostics_for(&source).is_empty(),
                "generic context must fail closed: {source}"
            );
        }
    }

    #[test]
    fn assignment_to_a_declared_interface_is_silent() {
        let source = "let value: I;\nvalue = { a: 1 };\n";
        assert!(diagnostics_for(source).is_empty());
    }

    #[test]
    fn parameter_defaults_use_their_annotation_or_implicit_any() {
        let source = "\
function typed(value: I = { a: 1 }): void {}
function untyped(value = { a: 1 }): void {}
";
        assert!(diagnostics_for(source).is_empty());
    }

    #[test]
    fn nested_typed_alias_and_class_fields_are_outside_the_walk() {
        // A field initializer is not lowered as a body; the rule must not
        // invent a report from the class declaration's text.
        let source = "\
class Holder {
  value = { a: 1 };
  typed: I = { a: 1 };
}
";
        assert!(diagnostics_for(source).is_empty());
    }
}
