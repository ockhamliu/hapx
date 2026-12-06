//! The **member read of a union value**: `head.member` where the head value is
//! a union of type bodies, so the member the outer access names is declared by
//! **every** constituent (`R0-MEMBER-RECEIVER-UNION-CARET`).
//!
//! `function makeHolder(): Holder | OtherHolder; makeHolder().box.run()` reads
//! `box` off each constituent — the head's several bodies — and `run` off the
//! type body each `box` declares. taught the **type-body axis**
//! ([`identity`](super::identity)) to carry a union's several bodies
//! ([`TypeBodyAnswer::ReadMany`](super::identity),
//! [`Navigation::value_type_body_candidates`]) and the caret to answer every
//! constituent ([`PropertyAnchor::Members`](super::PropertyAnchor),
//! [`Anchor::union_members`](super::Anchor)). This module is the **member read**
//! half of that same path: the head's bodies are composed with the member's own
//! type body *per constituent*, so the shape carries all of them or refuses —
//! it never falls back to the first same-named declaration.
//!
//! Both halves of one request read it from here:
//!
//! * [`Navigation::member_read_type_bodies`] is the reader the type-body axis's
//!   `MemberRead` clause calls — the **caret's** half, whose several bodies the
//!   caret turns into one member per constituent;
//! * [`Navigation::union_member_read_receiver_proof`] is the receiver axis's
//!   verdict for the same expression — the **occurrence scan's** half, so a
//!   constituent's own declaration set keeps the access the union shares.
//!
//! The caret's half of that same union is anchored here too: a property spelling
//! whose receiver produces **several** bodies asks
//! [`Navigation::union_receiver_bodies`] for them and
//! [`Navigation::union_member_anchor`] for the member each one declares, so the
//! anchor and the proof can never disagree about which constituents the access
//! belongs to. A constituent may live in **another file** — the reference
//! answers every constituent across files, and each body is read in the file
//! that declares it — so neither reader filters by the requesting file.
//!
//! A member read whose head bodies cannot all be read, and one whose member a
//! constituent does not declare, answer `None`/refuse: the caller refuses rather
//! than answering the readable constituents alone — the partial edit this rule
//! exists to stop.
//!
//! Depends on: [`model`](super::model), [`tokens`](super::tokens),
//! [`identity`](super::identity), [`declaration_lookup`](super::declaration_lookup),
//! [`verdict`](super::verdict).

use super::{
    MemberProof, Navigation, PropertyAnchor, Receiver, Side,
    containers::type_bodies,
    identity::{MemberRef, TypeBody},
    tokens::{identifier_chain, member_side_is, receiver_end, token_text},
};
use crate::analysis::module_graph::LoadedModule;
use crate::syntax::{Token, TokenKind};
use std::sync::Arc;

impl<'a> Navigation<'a> {
    /// Every type body a **member read** `head.member` produces: the member's
    /// own declared type body in **each** body the head value produces, in
    /// receiver order.
    ///
    /// [`Self::value_type_body_candidates`] answers the head's bodies the way
    /// the axis answers any expression — one body for a provable value, each
    /// constituent's body for a **union** result
    /// (`function makeHolder(): Holder | OtherHolder`), and `None` for one the
    /// axis cannot read. The member read composes them: the member's own
    /// declaration in every head body. A union head therefore answers the
    /// member's body in each constituent, and the caret turns those into one
    /// member per constituent.
    ///
    /// `None` — the whole read refuses — when the head is unreadable, when the
    /// head is a **union** with a constituent this reader cannot resolve, and
    /// when any constituent does not declare `member` on the side the head
    /// reads. A constituent that lacks the member makes the union's property
    /// non-existent, exactly as the reference reports `TS2339`: answering the
    /// other constituents' members would place the caret on a branch the access
    /// does not belong to and rename a partial set.
    pub(super) fn member_read_type_bodies(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        head: usize,
        tail: usize,
        depth: usize,
    ) -> Option<Vec<TypeBody>> {
        let name = token_text(file.document.text(), tokens[tail].range);
        let heads = self.value_type_body_candidates(file, tokens, head, depth + 1)?;
        let mut bodies = Vec::with_capacity(heads.len());
        for (path, identity, side) in heads {
            bodies.push(self.member_type_body_identity(
                file,
                MemberRef {
                    path: &path,
                    identity,
                    name,
                    side,
                },
                false,
                depth,
            )?);
        }
        (!bodies.is_empty()).then_some(bodies)
    }

    /// The receiver verdict for a **member read whose head value is a union**,
    /// or `None` for every receiver that is no such read (the single-body
    /// member read and every other receiver keep the axis's own readers).
    ///
    /// The shape is a property spelling whose head the file's scopes cannot
    /// bind — `makeHolder().box`, where `identifier_chain` cannot span the
    /// call, so the receiver's own head is the token before the dot. Its
    /// verdict is the union rule: a constituent that is the member's own body
    /// proves [`Receiver::Same`], one that provably lacks the member
    /// ([`Self::constituent_carries_member`]) takes the whole access out of the
    /// set ([`Receiver::Different`]), and one that may inherit it keeps failing
    /// closed ([`Receiver::Unprovable`]).
    pub(super) fn union_member_read_receiver_proof(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> Option<Receiver> {
        if depth > Self::EXPRESSION_DEPTH {
            return None;
        }
        if tokens.get(end).map(|token| token.kind) != Some(TokenKind::Ident) {
            return None;
        }
        let (start, last) = identifier_chain(tokens, end)?;
        // Only the value-flow head reaches here: a name chain of two or more
        // (`h.box`) is the `NamespaceMemberTypeBody` clause's shape, and a
        // token that is no property spelling is a bare name, not a member read.
        if start != last {
            return None;
        }
        let head = receiver_end(end)?;
        let bodies = self.member_read_type_bodies(proof.file, tokens, head, last, depth)?;
        (bodies.len() > 1).then(|| self.union_member_read_verdict(proof, &bodies))
    }

    /// The verdict of the several bodies a union member read produced: the
    /// union rule of [`Self::union_receiver_verdict`], read over the bodies the
    /// member's own declarations name rather than over a result annotation's
    /// constituents.
    ///
    /// The matched constituent's own **side** is the receiver's: a body the
    /// member's declaring class owns on the side the head read is the member's
    /// own, while every other constituent has to declare the name on the
    /// instance side or provably not carry it at all.
    fn union_member_read_verdict(&self, proof: &MemberProof<'_>, bodies: &[TypeBody]) -> Receiver {
        let mut own: Option<Side> = None;
        for (path, identity, side) in bodies {
            if path == &proof.declaring.path && identity == &proof.class.identity {
                own = Some(*side);
                continue;
            }
            match self.constituent_carries_member(proof, path, *identity) {
                Some(true) => {}
                Some(false) => return Receiver::Different,
                None => return Receiver::Unprovable,
            }
        }
        match own {
            Some(side) => Receiver::Same(side),
            None => Receiver::Different,
        }
    }

    /// Every type body the **union receiver** of a property spelling produces,
    /// when it produces more than one: the plural read the caret's member
    /// question needs (`function makeHolder(): Holder | OtherHolder;
    /// makeHolder().box`).
    ///
    /// This is [`Self::value_type_body_candidates`]' plural answer, and it is
    /// deliberately **not** [`Self::receiver_type_bodies_in_file`]: that reader
    /// answers only a set whose bodies all live in the requesting file, so a
    /// union whose constituents are declared in other files reaches it as no
    /// bodies at all, and the caret refused the whole access. The
    /// constituents' declaring **paths** travel with their identities here, so
    /// [`Self::union_member_anchor`] reads each member in the file that declares
    /// it — the reference answers every constituent across files, and a caret
    /// that answered only the in-file ones would be a partial edit.
    ///
    /// `None` for a receiver that produces no body, for one that produces
    /// **one** (the caret keeps its historical single-body rules), and for one
    /// whose closure this axis cannot prove — an unreadable constituent, a
    /// cyclic alias, or a declarator chain past
    /// [`Self::EXPRESSION_DEPTH`]. A refusal here is all-or-nothing by
    /// construction: the axis never answers the readable part.
    pub(super) fn union_receiver_bodies(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        end: usize,
    ) -> Option<Vec<TypeBody>> {
        let bodies = self.value_type_body_candidates(file, tokens, end, 0)?;
        (bodies.len() > 1).then_some(bodies)
    }

    /// The member anchor of a **union** receiver: the member `name` of **every**
    /// constituent body, in receiver order, as the pair the rename rewrites the
    /// union of (`R0-MEMBER-RECEIVER-UNION-CARET`).
    ///
    /// The union's property only exists when **every** constituent carries a
    /// member of the name on the side the access reads — the reference reports
    /// `TS2339` and answers nothing when one constituent lacks it. So a
    /// constituent that declares the member directly (or reaches a declaring
    /// ancestor through its heritage chain) contributes its member, and one that
    /// shows no such member — or whose declaring file this layer cannot load —
    /// makes the whole access [`PropertyAnchor::Unnamed`]: the caret refuses
    /// rather than answering the constituents that do declare it and silently
    /// dropping the one that does not.
    ///
    /// Each body is read in **its own file**, so a union whose constituents are
    /// declared in different files answers every one of them.
    pub(super) fn union_member_anchor(
        &self,
        file: &Arc<LoadedModule>,
        name: &str,
        bodies: &[TypeBody],
    ) -> PropertyAnchor {
        let mut members = Vec::with_capacity(bodies.len());
        for (path, identity, side) in bodies {
            let module = match path == &file.path {
                true => Arc::clone(file),
                false => match self.graph.load(path) {
                    Some(module) => module,
                    // The constituent's file is not in the table: the closure is
                    // not provable, so the whole access refuses rather than
                    // answering the readable constituents alone.
                    None => return PropertyAnchor::Unnamed,
                },
            };
            let Some(body) = type_bodies(&module)
                .into_iter()
                .find(|candidate| candidate.identity == *identity)
            else {
                return PropertyAnchor::Unnamed;
            };
            let tokens = self.tokens(&module);
            let text = module.document.text();
            let direct = body
                .children
                .iter()
                .find(|child| child.name == name && member_side_is(&tokens, text, child, *side))
                .map(|member| (path.clone(), self.member_key(&module, body, member)));
            let Some(member) = direct
                .or_else(|| self.inherited_member_identity(&module, &tokens, body, name, *side, 0))
            else {
                return PropertyAnchor::Unnamed;
            };
            members.push(member);
        }
        match members.len() {
            0 => PropertyAnchor::Unnamed,
            1 => {
                let (path, name_range) = members.pop().expect("one member");
                PropertyAnchor::Member(path, name_range)
            }
            _ => PropertyAnchor::Members(members),
        }
    }
}
