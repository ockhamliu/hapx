//! The **heritage** half of the receiver proofs: whether a type body reaches
//! the member's own body through readable `extends` clauses, and whether a
//! written type/value name is that body.
//!
//! [`Navigation::heritage_verdict`] decides a `this` that sits in a body other
//! than the member's own: no heritage clause and a body declaring its own
//! same-named member are [`Receiver::Different`], a readable chain to the
//! member's body is [`Receiver::Same`] on the side the element reads, and an
//! unreadable chain keeps failing closed
//! (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`).
//! [`Navigation::heritage_reaches_class`] walks that chain, and
//! [`Navigation::type_chain_is_type_body`] is the restricted proof a written
//! chain names the body — unlike [`proof`](super::proof)'s declared receiver
//! proof, it never follows a second declaration, so the analysis terminates.
//!
//! Depends on: [`model`](super::model), [`tokens`](super::tokens),
//! [`type_syntax`](super::type_syntax),
//! [`syntax_regions`](super::syntax_regions),
//! [`declaration_lookup`](super::declaration_lookup),
//! [`containers`](super::containers), [`anchor`](super::anchor).
use super::{
    AnchorTarget, MemberProof, Navigation, Receiver, Side,
    containers::type_bodies,
    containers::{other_type_body_proof, type_body_at_body_brace, type_body_heritage},
    syntax_regions::type_body_body_brace,
    tokens::{identifier_chain, token_text},
    type_syntax::{ThisGroup, heritage_chain, this_group},
};
use crate::analysis::module_graph::LoadedModule;
use crate::syntax::Token;
use std::sync::Arc;

impl<'a> Navigation<'a> {
    /// How a type body that is **not** the member's own relates to it when the
    /// `this` under analysis sits in one of its members: a body with no heritage
    /// clause, and one that declares its own same-named member, are
    /// [`Receiver::Different`]; a heritage clause this layer can follow to the
    /// member's own body is [`Receiver::Same`] on the side the element reads
    /// (`class Sub extends Base { … this.run() … }`, in the declaring file and
    /// in an importing file alike — `R0-MEMBER-RECEIVER-TYPE-INFERENCE`); one it
    /// cannot follow keeps failing closed.
    pub(super) fn heritage_verdict(
        &self,
        proof: &MemberProof<'_>,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        open: usize,
        side: Side,
    ) -> Receiver {
        let text = file.document.text();
        let ThisGroup::TypeBody { heritage } = this_group(tokens, text, open, &file.braces) else {
            return Receiver::Different;
        };
        if !heritage {
            return Receiver::Different;
        }
        // A body that declares its own member of the name shadows any inherited
        // one, whatever its heritage chain reaches.
        if let Some(enclosing) = type_body_at_body_brace(file, tokens, open)
            && enclosing
                .children
                .iter()
                .any(|child| child.name == proof.member.name)
        {
            return Receiver::Different;
        }
        match self.heritage_reaches_class(proof, file, tokens, open, 0) {
            Some(true) => Receiver::Same(side),
            Some(false) => Receiver::Different,
            None => Receiver::Unprovable,
        }
    }

    /// Whether the type body whose body brace is `open` (of `file`) **extends**
    /// its way to the member's own type body along readable heritage clauses.
    /// `Some(true)` is that proof; `Some(false)` is a fully read chain ending in
    /// a body that is not the member's; `None` is a chain this layer cannot read
    /// — no `extends` at all, a heritage that is no plain dotted chain
    /// (`extends mixin(Base)`, `extends Base<T>`), an unresolved name, or a
    /// chain longer than [`Self::EXPRESSION_DEPTH`].
    pub(super) fn heritage_reaches_class(
        &self,
        proof: &MemberProof<'_>,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        open: usize,
        depth: usize,
    ) -> Option<bool> {
        if depth > Self::EXPRESSION_DEPTH {
            return None;
        }
        let (_, end) = heritage_chain(tokens, file.document.text(), open)?;
        match self.chain_type_body_identity(file, tokens, end, depth + 1) {
            Some((path, identity, _))
                if path == proof.declaring.path && identity == proof.class.identity =>
            {
                Some(true)
            }
            // The base is another type body: its own heritage decides, so
            // `class Mid extends Base` + `class Sub extends Mid` reaches the
            // member through two readable clauses.
            Some((path, identity, _)) => {
                let module = match path == file.path {
                    true => Arc::clone(file),
                    false => self.graph.load(&path)?,
                };
                let base = type_bodies(&module)
                    .into_iter()
                    .find(|candidate| candidate.identity == identity)?;
                let base_tokens = self.tokens(&module);
                match type_body_heritage(
                    &module,
                    &base_tokens,
                    module.document.text(),
                    base.name_range,
                ) {
                    Some(true) => {
                        let brace = type_body_body_brace(&base_tokens, base)?;
                        self.heritage_reaches_class(proof, &module, &base_tokens, brace, depth + 1)
                    }
                    Some(false) => Some(false),
                    None => None,
                }
            }
            None => None,
        }
    }

    /// Whether the **type or value name** written as the dotted chain ending at
    /// `end` is the member's type body: `Box`, `ns.Box`, through the aliases
    /// [`Self::class_bindings`] found for the proof's file — and, in the
    /// declaring file, through its own scope chain, where the body's name
    /// resolves to the body declaration itself.
    ///
    /// This is the restricted proof: unlike [`Self::declared_receiver_proof`]
    /// it never follows a second declaration, so the receiver analysis
    /// terminates. A name that binds **another type body** of the same file
    /// answers [`Receiver::Different`] (no heritage clause) or
    /// [`Receiver::Unprovable`] (a heritage clause it cannot follow).
    pub(super) fn type_chain_is_type_body(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        end: usize,
    ) -> Receiver {
        let text = proof.file.document.text();
        let Some((start, last)) = identifier_chain(tokens, end) else {
            return Receiver::Unprovable;
        };
        let names = (last - start) / 2 + 1;
        if names > 2 {
            return Receiver::Unprovable;
        }
        let written = token_text(text, tokens[start].range);
        if names == 2 {
            // `ns.Box`: the first name is a namespace alias of the declaring
            // module, the second its export of the type body. The chain is read
            // whole here — recursing on `last` would read it again.
            if proof
                .bindings
                .namespaces
                .iter()
                .any(|alias| alias == written)
            {
                match self.exported_type_body(proof, token_text(text, tokens[last].range)) {
                    Receiver::Unprovable => {}
                    proven => return proven,
                }
            }
            // A namespace's own member, in this file or in the file the
            // namespace was imported from (`namespace NS { export class Box {} }`
            // — `R0-MEMBER-NESTED-TYPEBODY`). A member that is another type body
            // answers through the heritage rule, exactly like an unqualified
            // receiver's.
            let Some((body_path, body_identity)) =
                self.resolved_namespace_member_type_body(proof.file, tokens, start, last)
            else {
                return Receiver::Unprovable;
            };
            if body_path == proof.declaring.path && body_identity == proof.class.identity {
                return Receiver::Same(Side::Static);
            }
            return match other_type_body_proof(proof, tokens, text, body_identity) {
                Some(false) => Receiver::Different,
                Some(true) | None => Receiver::Unprovable,
            };
        }
        if proof.bindings.named.iter().any(|alias| alias == written) {
            return Receiver::Same(Side::Static);
        }
        if proof
            .bindings
            .namespaces
            .iter()
            .any(|alias| alias == written)
        {
            return self.exported_type_body(proof, written);
        }
        // The written name as a declaration of the proof's own file: `new Box()`
        // and `Box.m` resolve `Box` in the file's own scope chain, so what the
        // name binds is what decides — the member's own body, another type body
        // of that file (which cannot produce the member's body unless it
        // inherits one, and heritage is not modelled), or nothing readable.
        match self.anchor_target(proof.file, written, tokens[start].range.start()) {
            Some(AnchorTarget::Local { name_range, .. }) => {
                if proof.file.path == proof.declaring.path && name_range == proof.class.identity {
                    return Receiver::Same(Side::Static);
                }
                // A declarator holding a **class expression**
                // (`const C = class { … }`): the value's type is the
                // expression's own body.
                if let Some(body) =
                    self.declaration_class_expression_body(proof.file, tokens, name_range)
                {
                    return match body.identity == proof.class.identity {
                        true => Receiver::Same(Side::Static),
                        false => Receiver::Different,
                    };
                }
                // The name binds a declaration of this file, and it is not the
                // member's own body. A **type body** there is a different
                // symbol whenever its header carries no heritage clause (this
                // model follows none, so an inherited member cannot be ruled
                // out through one) — see [`other_type_body_proof`].
                match other_type_body_proof(proof, tokens, text, name_range) {
                    Some(false) => Receiver::Different,
                    Some(true) | None => Receiver::Unprovable,
                }
            }
            _ => Receiver::Unprovable,
        }
    }
}
