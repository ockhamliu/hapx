//! Declaration identity: which declaration a receiver names, keyed the way
//! navigation keys symbols.
//!
//! The `*_type_body_identity` readers take a receiver (a value, a chain, a
//! declaration, a call result, a ternary, an aliased or returned value) and
//! answer `(path, identity, side)` — the declaring file and the declaration
//! token the binder keys the type body by. [`resolved_declaration_token`],
//! [`resolved_type_body_identity`], [`access_member_identity`],
//! [`inherited_member_identity`] and [`resolved_type_name`] are the same
//! question asked of a resolved declaration or an access.
//!
//! The three matching methods [`Navigation::identity`],
//! [`Navigation::matches_identity`], [`Navigation::target_matches`] live here
//! too: they are the anchor ↔ identity comparison, and this module owns the
//! identity vocabulary.
//!
//! Depends on: [`model`](super::model), [`tokens`](super::tokens),
//! [`type_syntax`](super::type_syntax),
//! [`syntax_regions`](super::syntax_regions),
//! [`declaration_lookup`](super::declaration_lookup).

use super::{
    Navigation, Side,
    containers::class_expression_body,
    containers::type_bodies,
    syntax_regions::type_body_body_brace,
    tokens::{
        call_callee_end, conditional_branch_ends, identifier_chain, is_property_access,
        matching_group_end, member_side_is, new_callee_end, new_callee_group, receiver_end,
        receiver_is_construction, receiver_value_end, token_text,
    },
    type_syntax::heritage_chain,
};
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::symbol::Symbol;
use crate::syntax::{Token, TokenKind};
use crate::text::TextRange;
use std::path::PathBuf;
use std::sync::Arc;

/// A type body a receiver expression produces: its declaring file, the
/// declaration token the binder keys it by, and the side the expression reads.
pub(super) type TypeBody = (PathBuf, TextRange, Side);

/// One clause of the **type-body axis**: the shape it claims, and the reader
/// that decides it ([`TypeBodyClause::reader`]).
///
/// The axis is the entry [`Navigation::value_type_body_identity`] plus the
/// ordered registry [`TYPE_BODY_CLAUSES`], and the entry **walks that array**:
/// a clause's position in it is the order the entry asks it in, and nothing
/// else. [`TypeBodyClause::reader`] is an exhaustive match naming the reader
/// each variant runs, so "which shape is decided by which reader" is one table.
/// `tests/architecture/layer_guard.rs` pins the registry's length, so adding a shape is
/// an explicit edit of that literal.
///
/// The clauses are **not** merged into one predicate: each claims a different
/// token shape, and the two construction arms a single caller can hand it
/// (`new C` with the callee, `new C()` with the closing parenthesis) are the one
/// place this axis *does* subsume two code paths — they are provably disjoint by
/// token kind and pass the same callee to the same reader, so one clause with
/// [`construction_callee`] replaces both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TypeBodyClause {
    /// `new C(…)` / `new ns.C(…)` — a construction, read on the **instance**
    /// side whether the caller hands the callee token or the `)` that closes its
    /// argument list (`R0-MEMBER-THIS-STATIC-SCOPE`).
    Construction,
    /// `new (c ? A : B)(…)` — a conditional callee whose branches are the same
    /// class (`R0-MEMBER-NAMESPACE-FACTORY-AND-TERNARY-NEW`). The **only** clause
    /// that falls through: its reader declines every call that is no conditional
    /// construction, and the call-result clause then owns the shape.
    TernaryConstruction,
    /// A call result: `make()`, `h.get()`, `NS.make()`.
    CallResult,
    /// The **written result annotation** of the called declaration, read as a
    /// type rather than through one dotted chain: a union, an intersection, or a
    /// **conditional type** (`function make(): boolean extends true ? A : B`)
    /// whose constituents the type readers name
    /// (`R0-MEMBER-FACTORY-EXPRESSION`); the conditional type yields its else
    /// arm's body. The clause falls through to the single-body readers of
    /// [`TypeBodyClause::CallResult`] and the walk's later clauses, which own
    /// the shapes it does not model.
    AnnotatedType,
    /// A class expression: `const C = class { … }`, read on the static side.
    ClassExpression,
    /// `this` inside a type body of this file, decided by the innermost
    /// enclosing `this`-binding body.
    This,
    /// `h.box` / `this.held` / `makeHolder().box` — a member read of a value
    /// whose own type body the layer can name
    /// (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`), the member's own body in **every**
    /// constituent when that value is a union
    /// (`R0-MEMBER-RECEIVER-UNION-CARET`). A dotted receiver is read as its
    /// **prefix's** value (`a.box.run`'s `a.box`), so a chain of any length
    /// composes one step at a time instead of stopping at the head's own type.
    MemberRead,
    /// A bare name whose own declaration proves its type: an annotation, a
    /// construction initializer, a class expression, or an import binding.
    Declaration,
}

/// A member of a type body: the body that declares it, the member's name, and
/// the side (`instance`/`static`) the access reads.
///
/// The three always travel together — a body identity without its path cannot
/// be loaded, and a name without its side may name the wrong member — so
/// [`Identity::member_type_body_identity`] takes them as one value.
pub(super) struct MemberRef<'a> {
    pub(super) path: &'a std::path::Path,
    pub(super) identity: TextRange,
    pub(super) name: &'a str,
    pub(super) side: Side,
}

impl TypeBodyClause {
    /// The reader that decides this clause — the axis's "which shape is decided
    /// by which reader", as one exhaustive match over the registry's variants.
    pub(super) const fn reader(self) -> &'static str {
        match self {
            TypeBodyClause::Construction => "chain_type_body_identity (instance side)",
            TypeBodyClause::TernaryConstruction => "ternary_construction_type_body_identity",
            TypeBodyClause::CallResult => "call_result_type_body_identity",
            TypeBodyClause::AnnotatedType => "annotated_result_type_bodies",
            TypeBodyClause::ClassExpression => "class_expression_body",
            TypeBodyClause::This => "this_type_body",
            TypeBodyClause::MemberRead => "member_read_type_bodies",
            TypeBodyClause::Declaration => "declaration_type_body_identity",
        }
    }
}

/// The type-body axis's registry: every clause
/// [`Navigation::value_type_body_identity`] walks, **in the order it walks
/// them**.
///
/// This array is the axis's enumerable form (task N4). `tests/architecture/layer_guard.rs`
/// pins its length, so a new shape is a new variant, a new
/// [`TypeBodyClause::reader`] arm, a new walk arm and an explicit edit of that
/// literal.
pub(super) const TYPE_BODY_CLAUSES: &[TypeBodyClause] = &[
    TypeBodyClause::Construction,
    TypeBodyClause::TernaryConstruction,
    // The written-annotation clause is asked **before** the single-chain call
    // result, because that reader answers `Unreadable` — which ends the walk —
    // for exactly the composites this one models.
    TypeBodyClause::AnnotatedType,
    TypeBodyClause::CallResult,
    TypeBodyClause::ClassExpression,
    TypeBodyClause::This,
    TypeBodyClause::MemberRead,
    TypeBodyClause::Declaration,
];

/// What one clause answered about a receiver.
enum TypeBodyAnswer {
    /// The clause does not claim this shape; the walk asks the next clause.
    NotThisShape,
    /// The clause claims the shape, reads nothing, and **the next clause may
    /// still decide it** — the deliberate fall-throughs of this axis, owned by
    /// [`TypeBodyClause::TernaryConstruction`] and
    /// [`TypeBodyClause::AnnotatedType`].
    FallThrough,
    /// The clause claims the shape and names this body.
    Read(TypeBody),
    /// The clause claims the shape and names **several** bodies — a union
    /// result the written-annotation reader reads constituent by constituent
    /// (`function make(): Box | Other`), or the member of every constituent a
    /// union **member read** produced ([`Navigation::member_read_type_bodies`]).
    /// The axis has to carry them all: a caller that collapsed the union to one
    /// branch would place the caret on a body the access does not belong to and
    /// drop the token from the other constituents' sets
    /// (`R0-MEMBER-RECEIVER-UNION-CARET`). Every caller whose answer cannot
    /// express a multi-value result reads
    /// [`Navigation::value_type_body_identity`], which refuses this answer
    /// rather than picking a branch.
    ReadMany(Vec<TypeBody>),
    /// The clause claims the shape and reads nothing; no later clause claims a
    /// token shape it could still answer, so the axis answers `None`.
    Unreadable,
}

/// The callee of the construction whose receiver end is `end`, whichever end the
/// caller holds: the callee token itself (`new Box`, `receiver_is_construction`'s
/// question) or the `)` that closes the argument list (`new Box()`,
/// [`new_callee_end`]'s). The two are disjoint by token kind, which is what lets
/// one registry clause own both.
fn construction_callee(tokens: &[Token], text: &str, end: usize) -> Option<usize> {
    match tokens.get(end)?.kind {
        TokenKind::Ident if receiver_is_construction(tokens, text, end) => Some(end),
        TokenKind::RParen => new_callee_end(text, tokens, end),
        _ => None,
    }
}

impl<'a> Navigation<'a> {
    /// The member a **heritage chain** from `body` declares: the member `name`
    /// of the ancestor body that declares it on `side`, when every link of the
    /// chain is readable ([`Self::chain_type_body_identity`]). `None` for a body
    /// with no heritage clause, for a chain this layer cannot read, and for one
    /// that declares nothing of the name — the caller then keeps its historical
    /// answer rather than guessing a member.
    ///
    /// The walk models inheritance only as far as the declarations spell it: an
    /// `extends` naming the member's body (in this file or through this file's
    /// import bindings, and transitively), never a mixin call, a generic base or
    /// an inferred structural type.
    pub(super) fn inherited_member_identity(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        body: &Symbol,
        name: &str,
        side: Side,
        depth: usize,
    ) -> Option<(PathBuf, TextRange)> {
        if depth > Self::EXPRESSION_DEPTH {
            return None;
        }
        let open = type_body_body_brace(tokens, body)?;
        let (path, identity) =
            if let Some((_, end)) = heritage_chain(tokens, file.document.text(), open) {
                let (path, identity, _) =
                    self.chain_type_body_identity(file, tokens, end, depth + 1)?;
                (path, identity)
            } else if side == Side::Instance {
                self.component_instance_base(file, body.name_range)?
            } else {
                return None;
            };
        let module = match path == file.path {
            true => Arc::clone(file),
            false => self.graph.load(&path)?,
        };
        let base = type_bodies(&module)
            .into_iter()
            .find(|candidate| candidate.identity == identity)?;
        let base_tokens = self.tokens(&module);
        let base_text = module.document.text();
        if let Some(member) = base.children.iter().find(|child| {
            child.name == name && member_side_is(&base_tokens, base_text, child, side)
        }) {
            return Some((path, self.member_key(&module, base, member)));
        }
        self.inherited_member_identity(&module, &base_tokens, base, name, side, depth + 1)
    }

    /// The member an access `receiver.name` names when the receiver's type body
    /// lives in **another file** of the table: the body's path and the member's
    /// declaration identity (`import { Box } from './lib'; new Box().run()`, or
    /// a declarator holding an imported class expression).
    ///
    /// `None` for every receiver this layer cannot resolve, and for one proving
    /// the member's own body in this file (the caller answered that first), so
    /// the caret never silently anchors a token it did not prove. The **side**
    /// the receiver reads decides which member of that body the access names
    /// (`R0-MEMBER-THIS-STATIC-SCOPE`).
    pub(super) fn access_member_identity(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        name: &str,
    ) -> Option<(PathBuf, TextRange)> {
        let end = receiver_end(index)?;
        let (body_path, body_identity, side) =
            self.value_type_body_identity(file, tokens, end, 0)?;
        if body_path == file.path {
            return None;
        }
        let declaring = self.graph.load(&body_path)?;
        let text = declaring.document.text();
        let declaring_tokens = self.tokens(&declaring);
        let body = type_bodies(&declaring)
            .into_iter()
            .find(|candidate| candidate.identity == body_identity)?;
        body.children
            .iter()
            .find(|child| {
                child.name == name && member_side_is(&declaring_tokens, text, child, side)
            })
            .map(|member| (body_path, self.member_key(&declaring, body, member)))
    }

    /// The **one type body** the expression ending at `end` produces, as its
    /// declaring path, identity and the side the expression reads — the answer
    /// of every caller whose question is "is this the member's body" and whose
    /// answer cannot express a union. `None` for a value that is a **union** of
    /// bodies: see [`Self::value_type_body_candidates`].
    ///
    /// This is the **entry of the type-body axis**, and the axis is enumerable:
    /// the entry walks [`TYPE_BODY_CLAUSES`] in order and answers the first
    /// clause that claims the receiver's token shape, so which shape is asked
    /// when — and which reader decides it ([`TypeBodyClause::reader`]) — is one
    /// table rather than a `match` on the token kind with the readers inlined.
    ///
    /// The shapes the layer reads, in the order it asks them: a construction's
    /// callee on the **instance** side; a conditional construction whose
    /// branches are the same class; a call result; a class expression; `this`
    /// inside a type body of this file; a member read of a provable value; and a
    /// bare name whose own declaration proves its type — an annotation
    /// (`b: Box`, `b?: Box`, `b!: Box`, `b: Box | null`), a construction
    /// initializer (`const b = new Box()`), a class expression
    /// (`const C = class { … }`), or an import binding of the body. Any of those
    /// may arrive under **redundant parentheses** (`(new Box())`), which
    /// [`receiver_value_end`] strips before the walk.
    ///
    /// `None` for every expression whose value this layer cannot read — a
    /// deeper chain, a generic result, a heritage-only proof, a damaged token
    /// run. The caller decides whether that is a refusal or a miss; nothing here
    /// ever guesses a body.
    pub(super) fn value_type_body_identity(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> Option<(PathBuf, TextRange, Side)> {
        let mut bodies = self.value_type_body_candidates(file, tokens, end, depth)?;
        // Exactly one body: the value is that body, and the caller may compare
        // it against the member's own. A **union** of bodies names no single
        // one of them, and a caller whose answer cannot express the union fails
        // closed here rather than picking a branch.
        (bodies.len() == 1).then(|| bodies.remove(0))
    }

    /// Every type body the expression ending at `end` may produce, in source
    /// order: one body for every shape that names exactly one, and **each**
    /// constituent's body for a value that is a union of them
    /// (`function make(): Box | Other`). A union's member read composes its
    /// head's several bodies the same way
    /// ([`Navigation::member_read_type_bodies`]).
    ///
    /// The distinction matters because a union's access belongs to whichever
    /// constituent declares the member (`R0-MEMBER-RECEIVER-UNION-CARET`): a
    /// caller that collapsed the union to one branch would place the caret on a
    /// body the access does not belong to and drop the token from the other
    /// constituents' sets. The caret and the receiver proof read the whole list;
    /// the callers that need one body read
    /// [`Self::value_type_body_identity`], which refuses a union.
    pub(super) fn value_type_body_candidates(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> Option<Vec<(PathBuf, TextRange, Side)>> {
        if depth > Self::EXPRESSION_DEPTH {
            return None;
        }
        // `(new Box())`, `((x))`, `x!`: the wrappers pass the value through,
        // they are no part of it.
        let end = receiver_value_end(tokens, end);
        let text = file.document.text();
        for clause in TYPE_BODY_CLAUSES {
            match self.type_body_clause(*clause, file, tokens, end, depth, text) {
                TypeBodyAnswer::NotThisShape => {}
                TypeBodyAnswer::FallThrough => {
                    // Exactly one clause may fall through, and it is the
                    // conditional construction, whose reader declines every call
                    // that is no conditional. A second fall-through would mean
                    // two clauses claim one shape, which is what this assertion
                    // is here to catch.
                    debug_assert!(
                        matches!(
                            *clause,
                            TypeBodyClause::TernaryConstruction | TypeBodyClause::AnnotatedType
                        ),
                        "only the ternary-construction and written-annotation clauses may fall \
                         through; {} fell through",
                        clause.reader()
                    );
                }
                TypeBodyAnswer::Read(body) => return Some(vec![body]),
                TypeBodyAnswer::ReadMany(bodies) => return Some(bodies),
                TypeBodyAnswer::Unreadable => return None,
            }
        }
        // No clause claims this receiver's end token: the expression ends in a
        // token that is no value this layer reads. The axis answers `None`.
        None
    }

    /// One clause of the type-body axis: whether it claims this receiver's token
    /// shape, and what it read. The arms mirror the clause docs of
    /// [`TypeBodyClause`]; nothing here decides anything a clause does not name.
    fn type_body_clause(
        &self,
        clause: TypeBodyClause,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        end: usize,
        depth: usize,
        text: &str,
    ) -> TypeBodyAnswer {
        match clause {
            TypeBodyClause::Construction => {
                // A construction's callee is a **type name**, so the result is
                // that body's instance whatever else the call is
                // (`R0-MEMBER-THIS-STATIC-SCOPE`).
                let Some(callee) = construction_callee(tokens, text, end) else {
                    return TypeBodyAnswer::NotThisShape;
                };
                match self.chain_type_body_identity(file, tokens, callee, depth) {
                    Some((path, identity, _)) => {
                        TypeBodyAnswer::Read((path, identity, Side::Instance))
                    }
                    None => TypeBodyAnswer::Unreadable,
                }
            }
            TypeBodyClause::TernaryConstruction => {
                if tokens.get(end).map(|token| token.kind) != Some(TokenKind::RParen) {
                    return TypeBodyAnswer::NotThisShape;
                }
                match self.ternary_construction_type_body_identity(file, tokens, end, depth) {
                    Some(body) => TypeBodyAnswer::Read(body),
                    None => TypeBodyAnswer::FallThrough,
                }
            }
            TypeBodyClause::CallResult => {
                if tokens.get(end).map(|token| token.kind) != Some(TokenKind::RParen) {
                    return TypeBodyAnswer::NotThisShape;
                }
                match call_callee_end(tokens, end) {
                    Some(callee) => {
                        match self.call_result_type_body_identity(file, tokens, callee, depth) {
                            Some(body) => TypeBodyAnswer::Read(body),
                            None => TypeBodyAnswer::Unreadable,
                        }
                    }
                    None => TypeBodyAnswer::Unreadable,
                }
            }
            TypeBodyClause::AnnotatedType => {
                if tokens.get(end).map(|token| token.kind) != Some(TokenKind::RParen) {
                    return TypeBodyAnswer::NotThisShape;
                }
                match self.annotated_result_type_bodies(file, tokens, end, depth) {
                    // One body is the common case; a union's several bodies are
                    // carried as they are, so no caller has to re-read the axis
                    // or guess a branch (`R0-MEMBER-RECEIVER-UNION-CARET`).
                    Some(mut bodies) if bodies.len() == 1 => TypeBodyAnswer::Read(bodies.remove(0)),
                    Some(bodies) => TypeBodyAnswer::ReadMany(bodies),
                    None => TypeBodyAnswer::FallThrough,
                }
            }
            TypeBodyClause::ClassExpression => {
                if tokens.get(end).map(|token| token.kind) != Some(TokenKind::RBrace) {
                    return TypeBodyAnswer::NotThisShape;
                }
                match class_expression_body(file, tokens[end].range.end()) {
                    Some(body) => {
                        TypeBodyAnswer::Read((file.path.clone(), body.identity, Side::Static))
                    }
                    None => TypeBodyAnswer::Unreadable,
                }
            }
            TypeBodyClause::This => {
                if tokens.get(end).map(|token| token.kind) != Some(TokenKind::Ident)
                    || !crate::analysis::arkui::is_this_receiver(token_text(
                        text,
                        tokens[end].range,
                    ))
                {
                    return TypeBodyAnswer::NotThisShape;
                }
                match self.this_type_body(file, tokens, end) {
                    Some((body, side)) => {
                        TypeBodyAnswer::Read((file.path.clone(), body.identity, side))
                    }
                    None => TypeBodyAnswer::Unreadable,
                }
            }
            TypeBodyClause::MemberRead => {
                if tokens.get(end).map(|token| token.kind) != Some(TokenKind::Ident) {
                    return TypeBodyAnswer::NotThisShape;
                }
                // `identifier_chain` answers the token itself for a lone
                // identifier, so a chain is always available here.
                let Some((start, last)) = identifier_chain(tokens, end) else {
                    return TypeBodyAnswer::NotThisShape;
                };
                // `h.box` / `this.held`: a member read of a value whose own type
                // body the layer can name. A **namespace** path is not this
                // shape (`ns.Box` names a type, and
                // [`Self::chain_type_body_identity`] answers it). The read's
                // head is the token the receiver **ends at**, whichever shape
                // the receiver has: the token before the last `.` for a dotted
                // chain (`h.box`, and `a.box.run`'s `a.box` — the prefix is the
                // axis's own question, answered by the same clause one hop
                // down), and the token the receiver expression ends at for a
                // **call-result head** (`makeHolder().box`), where
                // `identifier_chain` cannot span the call. Every other token
                // shape stays with the clauses that own it.
                let head = match (last - start) / 2 + 1 {
                    names if names >= 2 => last - 2,
                    1 if is_property_access(tokens, end) => match receiver_end(end) {
                        Some(head) => head,
                        None => return TypeBodyAnswer::NotThisShape,
                    },
                    _ => return TypeBodyAnswer::NotThisShape,
                };
                // The union's several bodies are carried as they are
                // (`R0-MEMBER-RECEIVER-UNION-CARET`), and a member read the
                // reader cannot complete refuses here rather than falling back
                // to the first same-named declaration.
                match self.member_read_type_bodies(file, tokens, head, last, depth) {
                    Some(mut bodies) if bodies.len() == 1 => TypeBodyAnswer::Read(bodies.remove(0)),
                    Some(bodies) => TypeBodyAnswer::ReadMany(bodies),
                    None => TypeBodyAnswer::Unreadable,
                }
            }
            TypeBodyClause::Declaration => {
                if tokens.get(end).map(|token| token.kind) != Some(TokenKind::Ident) {
                    return TypeBodyAnswer::NotThisShape;
                }
                let Some((start, _)) = identifier_chain(tokens, end) else {
                    return TypeBodyAnswer::NotThisShape;
                };
                let written = token_text(text, tokens[start].range);
                match self.declaration_type_body_identity(file, tokens, start, written, depth) {
                    Some(body) => TypeBodyAnswer::Read(body),
                    None => TypeBodyAnswer::Unreadable,
                }
            }
        }
    }

    /// The type body the **result** of the call whose callee ends at `callee`
    /// produces: `make()` through the callee's own declaration
    /// ([`Self::declaration_result_type_body_identity`]), and `h.get()` /
    /// `this.get()` / `Ctor.make()` through a member of a provable head value.
    ///
    /// The **side** the head reads is the side whose member the call names:
    /// `h.get()` reads the instance member, `Ctor.make()` and `this.make()` in
    /// a static element read the static one, so a nested class's static factory
    /// chain (`Box.make().run()`) reaches the member it really calls
    /// (`R0-MEMBER-NESTED-STATIC-FACTORY`).
    fn call_result_type_body_identity(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        callee: usize,
        depth: usize,
    ) -> Option<(PathBuf, TextRange, Side)> {
        let text = file.document.text();
        let (start, last) = identifier_chain(tokens, callee)?;
        if start == last
            && is_property_access(tokens, start)
            && let Some(receiver) = receiver_end(start)
            && let Some((path, identity, side)) =
                self.value_type_body_identity(file, tokens, receiver, depth + 1)
            && self.is_sdk_declaration(&path)
            && let Some(result) = self.member_type_body_identity(
                file,
                MemberRef {
                    path: &path,
                    identity,
                    name: token_text(text, tokens[last].range),
                    side,
                },
                true,
                depth,
            )
        {
            return Some(result);
        }
        match (last - start) / 2 + 1 {
            1 => {
                let written = token_text(text, tokens[start].range);
                let (module, module_tokens, declaration) = self.resolved_declaration_token(
                    file,
                    tokens,
                    written,
                    tokens[start].range.start(),
                )?;
                self.declaration_result_type_body_identity(
                    &module,
                    &module_tokens,
                    declaration,
                    depth,
                )
            }
            _ => {
                let name = token_text(text, tokens[last].range);
                if crate::analysis::arkui::is_this_receiver(token_text(text, tokens[start].range)) {
                    let (body, side) = self.this_type_body(file, tokens, start)?;
                    let identity = body.identity;
                    return self.member_type_body_identity(
                        file,
                        MemberRef {
                            path: &file.path,
                            identity,
                            name,
                            side,
                        },
                        true,
                        depth,
                    );
                }
                // `h.get()`: a called member of a provable head value.
                if let Some((path, identity, side)) =
                    self.value_type_body_identity(file, tokens, start, depth + 1)
                {
                    return self.member_type_body_identity(
                        file,
                        MemberRef {
                            path: &path,
                            identity,
                            name,
                            side,
                        },
                        true,
                        depth,
                    );
                }
                // `NS.make()`: the head is no value whose own declaration
                // proves its type, but a **namespace** whose member `make` is a
                // function-like declaration — the result is the one that
                // declaration spells, exactly as a single-name callee's is
                // (`R0-MEMBER-NAMESPACE-FACTORY-AND-TERNARY-NEW`). The
                // declaration is read at `depth`, not `depth + 1`: the
                // namespace member is one hop of the caller's value, the same
                // hop `member_type_body_identity` charges for a class method.
                // Charging one more spent the [`Self::EXPRESSION_DEPTH`] budget
                // a level early, so a local whose initializer calls a
                // **namespace** factory
                // (`const area = window.getWindowAvoidArea(…); area.topRect`)
                // failed closed while the identical imported-class factory
                // resolved.
                if let Some((module, module_tokens, declaration)) =
                    self.resolved_namespace_member_declaration(file, tokens, start, last)
                {
                    return self.declaration_result_type_body_identity(
                        &module,
                        &module_tokens,
                        declaration,
                        depth,
                    );
                }
                // A multi-name chain whose earlier hops the readers above did
                // not resolve: `o.make()` (a called member of an object literal
                // the head proves) and `f.a.make()` (3+ names walking through
                // nested object literals). The shared callee reader handles
                // both shapes and resolves the final key to its declaration.
                //
                // The declaration is read at `depth`, not `depth + 1`: the
                // literal's key is a **member** of the value the head proves,
                // which is the same hop `member_type_body_identity` charges for a
                // class method (`const f = new Factory(); f.make()`), and it is
                // no expression hop of its own. Charging one more spent the
                // [`Self::EXPRESSION_DEPTH`] budget a level early, so an
                // object-literal method whose result is **inferred** from its
                // body's `return` (`{ make() { return new Box(); } }`) failed
                // closed while the identical class method resolved — the
                // annotation spelling was unaffected, because the
                // [`TypeBodyClause::AnnotatedType`] clause answers it first
                // Recursion stays bounded: the reader that
                // `return`s through this branch still charges `+ 1` per level.
                let (module, module_tokens, declaration) =
                    self.called_result_declaration_token(file, tokens, last, depth)?;
                self.declaration_result_type_body_identity(
                    &module,
                    &module_tokens,
                    declaration,
                    depth,
                )
            }
        }
    }

    /// The type body a construction of a **conditional expression** produces:
    /// `new (c ? A : B)(…)`
    /// (`R0-MEMBER-NAMESPACE-FACTORY-AND-TERNARY-NEW`).
    ///
    /// The reference answers the first constituent when the branches are
    /// **structurally the same class** — measured on r551 and r578 (the same
    /// `typescript.js` verdict, character for character): `new (c ? A : B)()`
    /// with two classes whose member headers are identical answers `A.run` from
    /// every caret, and `B.run`'s own caret answers `B`'s declaration alone —
    /// while two classes whose member headers differ keep the union, so the
    /// access belongs to both members. This reader therefore decides **only**
    /// when every branch is a readable type body of this file and every one has
    /// the same declaration shape ([`Self::declaration_shape`]); the caller's
    /// union verdict owns the differing case and the caller fails closed for
    /// everything else. A conditional this reader mis-read would prove a body
    /// the declaration denies, so nothing here guesses.
    fn ternary_construction_type_body_identity(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> Option<(PathBuf, TextRange, Side)> {
        if depth > Self::EXPRESSION_DEPTH {
            return None;
        }
        let open = new_callee_group(file.document.text(), tokens, end)?;
        let close = matching_group_end(tokens, open)?;
        let branches = conditional_branch_ends(tokens, open, close)?;
        let mut first: Option<(PathBuf, TextRange)> = None;
        let mut shape: Option<Vec<String>> = None;
        for branch in branches {
            let (path, identity, _) =
                self.chain_type_body_identity(file, tokens, branch, depth + 1)?;
            let body = type_bodies(file)
                .into_iter()
                .find(|candidate| candidate.identity == identity)?;
            let branch_shape = self.declaration_shape(file, tokens, body)?;
            match &shape {
                Some(previous) if *previous != branch_shape => return None,
                None => shape = Some(branch_shape),
                _ => {}
            }
            if first.is_none() {
                first = Some((path, identity));
            }
        }
        // A construction reads the **instance** side, whatever side the callee's
        // own name reads (`new A()` is `A`'s instance, `A.m` its static side).
        first.map(|(path, identity)| (path, identity, Side::Instance))
    }
}
