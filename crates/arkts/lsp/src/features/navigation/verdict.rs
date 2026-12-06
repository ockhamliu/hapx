//! The **shape verdicts** of the receiver axis: given a declared or written
//! type, is this receiver the member's owning body?
//!
//! [`declaration_shape`] (what a declaration's own tokens say it is),
//! [`call_result_shape_verdict`], [`declared_type_receiver_verdict`],
//! [`type_reference_receiver_verdict`], [`type_name_receiver_verdict`],
//! [`intersection_receiver_verdict`], [`union_receiver_verdict`],
//! [`union_call_receiver_proof`], [`constituent_carries_member`],
//! [`ternary_construction_receiver_proof`].
//!
//! These are the readers that turn "the written type mentions the body" into a
//! `Receiver` verdict, and they are deliberately separate from
//! [`proof`](super::proof)'s `*_receiver_proof` readers: a verdict here is
//! reached through a **written type**, a proof there through a **receiver
//! expression**.
//!
//! Depends on: [`model`](super::model), [`tokens`](super::tokens),
//! [`type_syntax`](super::type_syntax),
//! [`syntax_regions`](super::syntax_regions),
//! [`declaration_lookup`](super::declaration_lookup),
//! [`identity`](super::identity).

use super::{
    MemberProof, Navigation, Receiver, Side,
    containers::type_bodies,
    containers::type_body_heritage,
    syntax_regions::{member_body_brace, type_body_body_brace},
    tokens::{
        call_callee_end, conditional_branch_ends, identifier_chain, identifier_chain_at,
        matching_group_end, member_side, new_callee_group, receiver_value_end, token_text,
    },
    type_annotation::{
        CompositeKind, FunctionResult, TypeAnnotation, function_result_annotation,
        function_result_type_start, neutral_intersection_constituent, written_type_constituents,
    },
    type_annotation::{type_region_boundary, written_type_ends_before},
    type_syntax::ResolvedTypeName,
};
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::symbol::Symbol;
use crate::syntax::{Token, TokenKind};
use crate::text::TextRange;
use std::sync::Arc;

impl<'a> Navigation<'a> {
    /// The receiver verdict of a **conditional construction**, using the union
    /// machinery when the branches do not collapse to one type
    /// ([`Self::ternary_construction_type_body_identity`]).
    ///
    /// `None` when the expression is no conditional construction and when a
    /// branch cannot be resolved to a type body of this file: the caller keeps
    /// failing closed rather than decide a body from a branch it could not read.
    pub(super) fn ternary_construction_receiver_proof(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> Option<Receiver> {
        if depth > Self::EXPRESSION_DEPTH {
            return None;
        }
        let open = new_callee_group(proof.file.document.text(), tokens, end)?;
        let close = matching_group_end(tokens, open)?;
        let branches = conditional_branch_ends(tokens, open, close)?;
        let mut bodies = Vec::with_capacity(branches.len());
        let mut shapes = Vec::with_capacity(branches.len());
        for branch in &branches {
            let (path, identity, _) =
                self.chain_type_body_identity(proof.file, tokens, *branch, depth + 1)?;
            let body = type_bodies(proof.file)
                .into_iter()
                .find(|candidate| candidate.identity == identity)?;
            shapes.push(self.declaration_shape(proof.file, tokens, body)?);
            bodies.push((path, identity));
        }
        if shapes.windows(2).all(|pair| pair[0] == pair[1]) {
            let (path, identity) = &bodies[0];
            return Some(self.body_verdict(proof, path, *identity, Side::Instance));
        }
        // The branches are distinct types: the conditional's value is their
        // **union**, decided constituent by constituent exactly as a union
        // result's is.
        let constituents: Vec<(usize, usize)> =
            branches.iter().map(|branch| (*branch, *branch)).collect();
        Some(self.union_receiver_verdict(proof, proof.file, tokens, &constituents, depth))
    }

    /// The **declaration shape** of a type body: its header (from its own name
    /// token to the body's `{`) and every member's name, kind and own header —
    /// the bodies left out, so a `return` expression is no part of the shape.
    ///
    /// Two bodies of one file with the same shape denote the same instance type
    /// as far as their declarations go, which is the proof
    /// [`Self::ternary_construction_type_body_identity`] needs before it may
    /// treat a conditional's branches as one type. `None` for a body whose spans
    /// this reader cannot walk: an unreadable shape is never "the same" shape.
    pub(super) fn declaration_shape(
        &self,
        file: &LoadedModule,
        tokens: &[Token],
        body: &Symbol,
    ) -> Option<Vec<String>> {
        let text = file.document.text();
        let open = type_body_body_brace(tokens, body)?;
        let name = tokens
            .iter()
            .position(|token| token.range == body.name_range)?;
        let mut shape = Vec::new();
        // The head the body's own name introduces — its type-parameter list and
        // its `extends`/`implements` clauses — never the name itself, so two
        // same-shaped classes with different names still match.
        for token in &tokens[name + 1..open] {
            shape.push(token_text(text, token.range).to_string());
        }
        for member in &body.children {
            shape.push(member.name.clone());
            shape.push(member.kind.detail().to_string());
            let from = tokens
                .iter()
                .position(|token| token.range.start() >= member.range.start())?;
            let to = tokens
                .iter()
                .rposition(|token| token.range.end() <= member.range.end())?;
            // The member's **header**: up to the brace of its own body. A field
            // with no body brace keeps its whole span, initializer included, so
            // two fields whose initializers differ are not the same shape.
            let header = member_body_brace(tokens, from, to).map_or(to, |(open, _)| open);
            for token in &tokens[from..header] {
                shape.push(token_text(text, token.range).to_string());
            }
        }
        Some(shape)
    }

    /// The receiver verdict of a **call result** whose callee's declaration
    /// spells a result this layer reads by the declared type's *shape* rather
    /// than by one dotted chain: the array, tuple, generic, function-type,
    /// `keyof`, `typeof` and intersection results of
    /// `R0-MEMBER-UNREADABLE-ANNOTATION-OVER-REJECT`.
    ///
    /// `None` for every shape this reader does not own — a callee this layer
    /// cannot place, a **member** call (`h.get()`, `NS.make()`: the identity
    /// axis places those heads), a declaration with no return annotation at all
    /// (the body's own `return`s are the identity axis's question), an
    /// **`async`** declaration whose written type is the promise's inner body
    /// (`R0-MEMBER-ASYNC-DECLARATION-RESULT`), and every type the shape reader
    /// itself does not decide. `None` is the caller's fail-closed answer, never
    /// a guess.
    pub(super) fn call_result_shape_verdict(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> Option<Receiver> {
        if depth > Self::EXPRESSION_DEPTH {
            return None;
        }
        let callee = call_callee_end(tokens, receiver_value_end(tokens, end))?;
        let (start, last) = identifier_chain(tokens, callee)?;
        if (last - start) / 2 + 1 != 1 {
            return None;
        }
        let written = token_text(proof.file.document.text(), tokens[start].range);
        let (module, module_tokens, declaration) = self.resolved_declaration_token(
            proof.file,
            tokens,
            written,
            tokens[start].range.start(),
        )?;
        let start =
            function_result_type_start(&module_tokens, module.document.text(), declaration)?;
        self.declared_type_receiver_verdict(proof, &module, &module_tokens, start, depth)
    }

    /// The verdict a **declared type** produces for the member's receiver, read
    /// from the type's shape rather than from one dotted chain.
    ///
    /// The shapes, and what each proves about the declared value:
    ///
    /// * `Box[]` / `[Box]` — an array or tuple of the body is never the body, so
    ///   the access on it is another property ([`Receiver::Different`]);
    /// * `() => Box` — a function type declares no class member;
    /// * `keyof Box` — a key, never an instance;
    /// * `typeof Box` — the class **object**: the body's static side, decided by
    ///   [`Self::body_verdict`] with [`Side::Static`], so an **instance**
    ///   member's access is excluded while a static one's is the member;
    /// * `Head<…>` — the head's instance ([`Self::type_reference_receiver_verdict`]);
    /// * `Box & Other` — an intersection, read constituent by constituent
    ///   ([`Self::intersection_receiver_verdict`]);
    /// * a bare name — a body, a `type X = …` **alias** of this file whose
    ///   aliased type is read one step on, or a declaration that provably is no
    ///   type body at all
    ///   ([`Self::type_name_receiver_verdict`]).
    ///
    /// `None` for every shape this reader does not decide — an unreadable
    /// syntax, a union (the union machinery's own question), a name or alias
    /// this layer cannot place. `None` is the caller's fail-closed answer: no
    /// annotation this reader mis-reads may make the layer prove a body the
    /// declaration denies.
    fn declared_type_receiver_verdict(
        &self,
        proof: &MemberProof<'_>,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        start: usize,
        depth: usize,
    ) -> Option<Receiver> {
        if depth > Self::EXPRESSION_DEPTH {
            return None;
        }
        let text = module.document.text();
        match tokens.get(start)?.kind {
            // `(a: A) => B`: an arrow (function) type, decided only when the
            // group really is one — a parenthesised type (`(Box)`) is read on
            // its own first token instead.
            TokenKind::LParen => {
                let close = matching_group_end(tokens, start)?;
                return (tokens.get(close + 1)?.kind == TokenKind::Arrow)
                    .then_some(Receiver::Different);
            }
            // `[Box]`: a tuple is never the body.
            TokenKind::LBracket => return Some(Receiver::Different),
            TokenKind::Ident => {}
            _ => return None,
        }
        let written = token_text(text, tokens[start].range);
        // `keyof Box`: the value is a key of the body, never an instance of it.
        if written == "keyof" {
            return Some(Receiver::Different);
        }
        // `typeof Box`: the class **object** — the body's static side.
        if written == "typeof" {
            tokens.get(start + 1)?;
            let (chain_start, chain_end) = identifier_chain_at(tokens, start + 1);
            if chain_start != start + 1 || !written_type_ends_before(tokens, text, chain_end + 1) {
                return None;
            }
            let (path, identity, _) =
                self.chain_type_body_identity(module, tokens, chain_end, depth + 1)?;
            return Some(self.body_verdict(proof, &path, identity, Side::Static));
        }
        let (chain_start, chain_end) = identifier_chain_at(tokens, start);
        if chain_start != start {
            return None;
        }
        match tokens.get(chain_end + 1)?.kind {
            // `Box[]`: an **array of** the body is not the body.
            TokenKind::LBracket => Some(Receiver::Different),
            // `Box & Other`: read constituent by constituent.
            TokenKind::Amp => {
                self.intersection_receiver_verdict(proof, module, tokens, start, depth)
            }
            // `Array<Box>`, `Box<number>`: the value is an instance of the
            // **head** type, whatever the arguments are.
            TokenKind::Lt => {
                self.type_reference_receiver_verdict(proof, module, tokens, chain_end, depth)
            }
            kind if type_region_boundary(kind) => {
                self.type_name_receiver_verdict(proof, module, tokens, start, depth)
            }
            _ => None,
        }
    }

    /// The verdict of a **generic type reference** `Head<…>` whose head chain
    /// ends at `head`: the instance of the head's body, or — for a head this
    /// file's bindings do not name at all — an **ambient** type (`Array`,
    /// `Promise`, `Record`), which is never the project body the member belongs
    /// to. A head the file *does* name but this layer cannot classify to a body
    /// keeps failing closed.
    fn type_reference_receiver_verdict(
        &self,
        proof: &MemberProof<'_>,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        head: usize,
        depth: usize,
    ) -> Option<Receiver> {
        if let Some((path, identity, _)) =
            self.chain_type_body_identity(module, tokens, head, depth + 1)
        {
            return Some(self.body_verdict(proof, &path, identity, Side::Instance));
        }
        let written = token_text(module.document.text(), tokens[head].range);
        match self.anchor_target(module, written, tokens[head].range.start()) {
            None => Some(Receiver::Different),
            Some(_) => None,
        }
    }

    /// The verdict of an **intersection** `A & B & …` whose first constituent
    /// starts at `start`: **every** constituent is read before any verdict is
    /// answered (`R0-MEMBER-INTERSECTION-UNREADABLE-CONSTITUENT`).
    ///
    /// An intersection carries the member only when at least one constituent
    /// **is** the member's own body and no constituent takes it away:
    ///
    /// * a constituent that **is** the member's own body proves the member —
    ///   but only after the rest are read, so a later constituent can never be
    ///   skipped;
    /// * a constituent this reader resolves to a body (whether that body
    ///   declares the name itself or provably cannot) is neutral: an
    ///   intersection does not drop a property one constituent contributes, so
    ///   a readable `Other` without the name leaves `Box`'s member in place,
    ///   and a readable `Other` that declares the name leaves the access in that
    ///   member's set too; so is a **type parameter** (opaque, so it can take
    ///   nothing away) and a `type Alias = …` whose aliased type is read as the
    ///   constituent it stands for;
    /// * a constituent that may **inherit** the name is unprovable, and the
    ///   whole answer fails closed;
    /// * a constituent that is an **absorbing** type — `any`, `never`, `null`,
    ///   `undefined`, or a name the project does not resolve (the reference's
    ///   error type, `any`) — makes the whole intersection that type, which has
    ///   no member of the name: the access is `NO_RENAME_INFO` and is excluded
    ///   ([`Self::neutral_intersection_constituent`] is the narrow identity
    ///   list that survives instead);
    /// * any other unreadable constituent (an object type, a conditional or
    ///   `typeof` type, a generic head this layer cannot place) returns `None`:
    ///   the caller fails closed rather than guess.
    fn intersection_receiver_verdict(
        &self,
        proof: &MemberProof<'_>,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        start: usize,
        depth: usize,
    ) -> Option<Receiver> {
        let mut is_member = false;
        let mut may_inherit = false;
        let mut absorbing = false;
        let mut index = start;
        loop {
            let (chain_start, chain_end) = identifier_chain_at(tokens, index);
            if chain_start != index {
                return None;
            }
            let next = tokens.get(chain_end + 1)?.kind;
            match self.chain_type_body_identity(module, tokens, chain_end, depth + 1) {
                Some((path, identity, _)) => {
                    if path == proof.declaring.path && identity == proof.class.identity {
                        is_member = true;
                    } else if self
                        .constituent_carries_member(proof, &path, identity)
                        .is_none()
                    {
                        may_inherit = true;
                    }
                }
                None => {
                    // A constituent no type body of the project reads. A **bare**
                    // name is the intersection identity (`unknown`, `object`, a
                    // primitive widening), a **type parameter** or a `type
                    // Alias = …` the body reader could not follow, or an
                    // absorbing type; a name with arguments, a `typeof`, an
                    // object type or any other unreadable shape proves nothing
                    // either way.
                    let written = token_text(module.document.text(), tokens[chain_end].range);
                    let bare = chain_end == index
                        && tokens[chain_end].kind == TokenKind::Ident
                        && (next == TokenKind::Amp || type_region_boundary(next));
                    if !bare {
                        return None;
                    }
                    match self.resolved_type_name(module, tokens, chain_end) {
                        // A **type parameter** is opaque: it cannot take away a
                        // member the other constituents contribute, and the
                        // reference keeps it (`Box & T` -> the access is
                        // `Box.run`).
                        Some(ResolvedTypeName::TypeParameter) => {}
                        // `type Alias = …`: read the aliased type as the
                        // constituent the alias stands for, so an alias to an
                        // absorbing type still excludes while an alias to a body
                        // or a neutral type is read on its own.
                        Some(ResolvedTypeName::Alias {
                            start: alias_start, ..
                        }) => {
                            match self.declared_type_receiver_verdict(
                                proof,
                                module,
                                tokens,
                                alias_start,
                                depth + 1,
                            ) {
                                Some(Receiver::Same(_)) => is_member = true,
                                Some(Receiver::Different) => {}
                                Some(Receiver::Unprovable) => may_inherit = true,
                                None => {
                                    // The aliased type is not a shape
                                    // `declared_type_receiver_verdict` reads.
                                    // When it is itself a single bare name it
                                    // decides the way the constituent's own name
                                    // would — neutral (`type Alias = unknown` /
                                    // `number`) or absorbing (`type Alias =
                                    // any`); anything else fails closed.
                                    let (aliased_start, aliased_end) =
                                        identifier_chain_at(tokens, alias_start);
                                    let aliased_next = tokens.get(aliased_end + 1)?.kind;
                                    if aliased_start != alias_start
                                        || tokens[alias_start].kind != TokenKind::Ident
                                        || (aliased_next != TokenKind::Amp
                                            && !type_region_boundary(aliased_next))
                                    {
                                        return None;
                                    }
                                    let aliased = token_text(
                                        module.document.text(),
                                        tokens[alias_start].range,
                                    );
                                    if !neutral_intersection_constituent(aliased) {
                                        absorbing = true;
                                    }
                                }
                            }
                        }
                        _ => {
                            if !neutral_intersection_constituent(written) {
                                absorbing = true;
                            }
                        }
                    }
                }
            }
            match next {
                TokenKind::Amp => index = chain_end + 2,
                kind if type_region_boundary(kind) => break,
                _ => return None,
            }
        }
        if absorbing {
            return Some(Receiver::Different);
        }
        if may_inherit {
            return Some(Receiver::Unprovable);
        }
        match is_member {
            true => Some(Receiver::Same(Side::Instance)),
            false => Some(Receiver::Different),
        }
    }

    /// The verdict of a **bare type name** at `index` — a chain whose next token
    /// is a declaration boundary: the body it names, the alias it stands for, or
    /// a declaration that provably is no type body at all.
    fn type_name_receiver_verdict(
        &self,
        proof: &MemberProof<'_>,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        depth: usize,
    ) -> Option<Receiver> {
        if let Some((path, identity, _)) =
            self.chain_type_body_identity(module, tokens, index, depth + 1)
        {
            return Some(self.body_verdict(proof, &path, identity, Side::Instance));
        }
        match self.resolved_type_name(module, tokens, index)? {
            // `type Alias = Other`: the aliased type, read one step on. A generic
            // alias list belongs to the alias's own head, never to the value, so
            // the reader starts at the aliased type either way.
            ResolvedTypeName::Alias { start, .. } => {
                self.declared_type_receiver_verdict(proof, module, tokens, start, depth + 1)
            }
            // A **type parameter** shadowing the member's class name
            // (`function make<Box>(x: Box): Box`): the argument's type, never the
            // class — the reference reports `TS2339` for the access.
            ResolvedTypeName::TypeParameter => Some(Receiver::Different),
            // A declaration this layer can name but cannot classify to a type
            // body: fail closed.
            ResolvedTypeName::Other => None,
        }
    }

    /// The receiver verdict for a call whose callee's declaration spells a
    /// **written composite result**: a union, an intersection, or a conditional
    /// type (`R0-MEMBER-FACTORY-EXPRESSION`), the conditional type's else arm
    /// included.
    ///
    /// This is the twin of the identity axis's
    /// [`Self::annotated_result_type_bodies`], and the two must agree:
    /// the identity axis decides **which body the value produces** (the access
    /// caret's question), this one decides **whether that body is the member's**
    /// (the occurrence scan's question). Both are asked of the same written
    /// type, so a shape one reads and the other refuses would answer a partial
    /// edit — the caret placed while the occurrence scan drops the token, or the
    /// reverse.
    ///
    /// `None` for every shape neither reader models — including an **`async`**
    /// declaration, whose written type [`function_result_type_start`] refuses
    /// (`R0-MEMBER-ASYNC-DECLARATION-RESULT`) — which is the caller's
    /// fail-closed answer.
    pub(super) fn written_type_receiver_verdict(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> Option<Receiver> {
        if depth > Self::EXPRESSION_DEPTH {
            return None;
        }
        let text = proof.file.document.text();
        let callee = call_callee_end(tokens, receiver_value_end(tokens, end))?;
        let (start, last) = identifier_chain(tokens, callee)?;
        if (last - start) / 2 + 1 != 1 {
            return None;
        }
        let written = token_text(text, tokens[start].range);
        let (module, module_tokens, declaration) = self.resolved_declaration_token(
            proof.file,
            tokens,
            written,
            tokens[start].range.start(),
        )?;
        let annotation_start =
            function_result_type_start(&module_tokens, module.document.text(), declaration)?;
        let start = self.value_producing_type_start(&module, &module_tokens, annotation_start)?;
        let (kind, ends) = written_type_constituents(&module_tokens, start)?;
        match kind {
            CompositeKind::Union => Some(self.written_union_receiver_verdict(
                proof,
                &module,
                &module_tokens,
                &ends,
                depth,
            )),
            CompositeKind::Intersection => Some(self.written_intersection_receiver_verdict(
                proof,
                &module,
                &module_tokens,
                start,
                depth,
            )),
        }
    }

    /// The verdict of a **written union result**: the union machinery read over
    /// the constituents a return annotation spells rather than over a receiver
    /// expression's branches ([`Self::union_receiver_verdict`]).
    fn written_union_receiver_verdict(
        &self,
        proof: &MemberProof<'_>,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        constituents: &[usize],
        depth: usize,
    ) -> Receiver {
        let constituents: Vec<(usize, usize)> = constituents
            .iter()
            .map(|constituent| (*constituent, *constituent))
            .collect();
        self.union_receiver_verdict(proof, module, tokens, &constituents, depth)
    }

    /// The verdict of a **written intersection result**: read constituent by
    /// constituent exactly as [`Self::intersection_receiver_verdict`] reads a
    /// declared one, so `Box & Other`, `Box & unknown` and `Box & any` answer
    /// what the reference answers.
    fn written_intersection_receiver_verdict(
        &self,
        proof: &MemberProof<'_>,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        start: usize,
        depth: usize,
    ) -> Receiver {
        self.intersection_receiver_verdict(proof, module, tokens, start, depth)
            .unwrap_or(Receiver::Unprovable)
    }

    /// The receiver verdict for a call whose callee's declaration spells a
    /// **union** result (`function make(): Box | Other`), or `None` when the
    /// callee is no such call (so the single-body reader decides).
    ///
    /// The union is read constituent by constituent instead of being narrowed by
    /// the body's own `return`: `function make(): Box | Other { return new
    /// Other(); }` still hands out **either** body, and the reference answers the
    /// access from `Box.run`'s rename.
    /// A constituent this layer cannot resolve to a body — and one that may
    /// inherit the member — keeps the whole answer unprovable.
    pub(super) fn union_call_receiver_proof(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> Option<Receiver> {
        if depth > Self::EXPRESSION_DEPTH {
            return None;
        }
        let text = proof.file.document.text();
        let callee = call_callee_end(tokens, receiver_value_end(tokens, end))?;
        let (start, last) = identifier_chain(tokens, callee)?;
        if (last - start) / 2 + 1 != 1 {
            return None;
        }
        let written = token_text(text, tokens[start].range);
        let (module, module_tokens, declaration) = self.resolved_declaration_token(
            proof.file,
            tokens,
            written,
            tokens[start].range.start(),
        )?;
        let FunctionResult::Annotated(TypeAnnotation::Union(constituents)) =
            function_result_annotation(&module_tokens, module.document.text(), declaration)
        else {
            return None;
        };
        Some(self.union_receiver_verdict(proof, &module, &module_tokens, &constituents, depth))
    }

    /// The verdict of a union result: every constituent decides, and
    /// **one** constituent that provably has no member of the name takes the
    /// whole access out of the set — the union has no such property, exactly as
    /// the reference reports `TS2339` and answers the declaration alone
    /// (`Box | Other` with no `Other.run`). A constituent that declares its own
    /// same-named member leaves the property in place, so an access the member's
    /// own body is one of the constituents of stays in the set
    /// (`Box | Other` with `Other.run` → `{Box, access}`).
    fn union_receiver_verdict(
        &self,
        proof: &MemberProof<'_>,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        constituents: &[(usize, usize)],
        depth: usize,
    ) -> Receiver {
        let mut is_member = false;
        for (_, end) in constituents {
            let Some((path, identity, _)) =
                self.chain_type_body_identity(module, tokens, *end, depth + 1)
            else {
                return Receiver::Unprovable;
            };
            if path == proof.declaring.path && identity == proof.class.identity {
                is_member = true;
                continue;
            }
            match self.constituent_carries_member(proof, &path, identity) {
                Some(true) => {}
                Some(false) => return Receiver::Different,
                None => return Receiver::Unprovable,
            }
        }
        match is_member {
            true => Receiver::Same(Side::Instance),
            false => Receiver::Different,
        }
    }

    /// Whether the body at `(path, identity)` carries a member of the name on
    /// the **instance** side: it declares one, or it may inherit one
    /// (`None` — no proof either way). A body with no heritage clause that
    /// declares no such member provably has no such property.
    ///
    /// [`member_read`](super::member_read)'s union member-read verdict reads it
    /// too: a member read whose head value is a union asks the same question of
    /// every constituent the reader resolved to a body.
    pub(super) fn constituent_carries_member(
        &self,
        proof: &MemberProof<'_>,
        path: &std::path::Path,
        identity: TextRange,
    ) -> Option<bool> {
        let module = match path == proof.file.path {
            true => Arc::clone(proof.file),
            false => self.graph.load(path)?,
        };
        let body = type_bodies(&module)
            .into_iter()
            .find(|candidate| candidate.identity == identity)?;
        let tokens = self.tokens(&module);
        let text = module.document.text();
        if body.children.iter().any(|child| {
            child.name == proof.member.name
                && member_side(&tokens, text, child) == Some(Side::Instance)
        }) {
            return Some(true);
        }
        match type_body_heritage(&module, &tokens, text, body.name_range) {
            Some(true) => None,
            Some(false) => Some(false),
            None => None,
        }
    }
}
