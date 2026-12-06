//! The **written result annotation** of a called declaration, read as a type
//! rather than through one dotted chain.
//!
//! [`annotated_result_type_bodies`] answers **which type bodies** a function's
//! declared result produces when that result is a **composite**: a union
//! (`function make(): Box | Other` — one body per constituent), an intersection
//! (`Box & Other` — one body, or none when the constituents disagree or absorb),
//! or a **conditional type** (`boolean extends true ? A : B` — its else arm's
//! body). [`value_producing_type_start`] and the alias walk under it are the one
//! entry this module and the occurrence scan's verdict twin share, so the body a
//! caret is placed on and the verdict the scan applies can never be read off two
//! different types.
//!
//! These readers exist because the *access caret* of a composite-result factory
//! was unanswered while the member's own rename already decided the shape
//! (`R0-MEMBER-FACTORY-EXPRESSION`,
//! `R0-MEMBER-RECEIVER-UNION-CARET`). The **nested conditional construction**
//! is no longer part of that gap: the arrow decision no longer reads a `:`
//! after a parenthesized group as a return-type annotation, so the caret
//! answers it from the same written type the rename reads. The **conditional
//! type** is separate — the union/multi-body axis reads its else arm from the
//! written annotation, and no arrow decision is involved.
//!
//! Depends on: [`model`](super::model), [`tokens`](super::tokens),
//! [`type_syntax`](super::type_syntax),
//! [`declaration_lookup`](super::declaration_lookup), [`identity`](super::identity).

use super::{
    AliasWalk, Navigation, Side,
    identity::TypeBody,
    tokens::{
        call_callee_end, identifier_chain, identifier_chain_at, receiver_value_end, token_text,
    },
    type_annotation::{CompositeKind, neutral_intersection_constituent, written_type_constituents},
    type_annotation::{type_region_boundary, written_type_ends_before},
    type_syntax::ResolvedTypeName,
};
use crate::analysis::module_graph::LoadedModule;
use crate::syntax::{Token, TokenKind};
use crate::text::TextRange;
use std::path::PathBuf;
use std::sync::Arc;

/// Whether the intersection constituent whose chain ends at `end` is an
/// **absorbing** type: a bare name the reference's intersection collapses to
/// (`any`, `never`, `null`, `undefined`, or a name the program does not
/// resolve), so the whole intersection has no member of the name.
///
/// The list is the shape reader's ([`neutral_intersection_constituent`] is its
/// complement), read here off the **written annotation** rather than off a
/// receiver: `function make(): Box & any { ... }` hands out `any`, so the access
/// belongs to no member of `Box`.
fn absorbing_intersection_constituent(
    module: &Arc<LoadedModule>,
    tokens: &[Token],
    end: usize,
) -> bool {
    let (start, last) = identifier_chain_at(tokens, end);
    if start != last {
        return false;
    }
    let written = token_text(module.document.text(), tokens[last].range);
    !neutral_intersection_constituent(written)
}

impl<'a> Navigation<'a> {
    /// The type bodies a **written result annotation** proves, in source order:
    /// one body for a single type, **each constituent's body** for a union the
    /// reference answers constituent by constituent, one body for an
    /// intersection whose constituents all name the same body, and the **else**
    /// arm's body for a conditional type (`boolean extends true ? A : B`
    /// produces `B`).
    ///
    /// This reader is **plural** on purpose: a union naturally names several
    /// bodies, and the axis has to carry them all so a caller can answer every
    /// constituent. A caller whose answer cannot express several bodies reads
    /// the axis's singular entry (`value_type_body_identity`), which refuses a
    /// multi-body answer rather than picking one branch; nothing here drops the
    /// extra bodies.
    ///
    /// This is the write-side twin of the receiver verdicts
    /// ([`Self::written_type_receiver_verdict`]): the verdicts answer "does the
    /// member's own body answer", and this reader answers "which bodies does the
    /// value **produce**", so the *access caret* can be placed for the same
    /// shapes the member's own rename already decides
    /// (`R0-MEMBER-FACTORY-EXPRESSION`,
    /// `R0-MEMBER-RECEIVER-UNION-CARET`). A nested conditional construction is
    /// decided here too: the arrow misclassification that used to hide its
    /// constituents is gone, so caret and verdict read the same written type. A
    /// conditional type's else arm is read here as well, from the written
    /// annotation alone.
    ///
    /// `None` for every shape the written-type reader does not model and for
    /// every constituent the identity axis cannot name: the caller falls through
    /// to the single-body readers rather than guessing a body. An intersection
    /// with two different bodies is `None` (this reader cannot pick between
    /// them) and an absorbing constituent (`Box & any`) is `None` (the whole
    /// intersection has no member of the name). An **`async`** declaration is
    /// `None` as well: the shared reader resolves the annotation through
    /// [`Self::declaration_result_annotation_start`], which refuses the
    /// declaration's written type via
    /// [`function_result_type_start`](super::type_syntax::function_result_type_start),
    /// so the promise's inner body is never read as the call's result
    /// (`R0-MEMBER-ASYNC-DECLARATION-RESULT`).
    pub(super) fn annotated_result_type_bodies(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> Option<Vec<TypeBody>> {
        if depth > Self::EXPRESSION_DEPTH {
            return None;
        }
        let callee = call_callee_end(tokens, receiver_value_end(tokens, end))?;
        // The callee's declaration is resolved through the one shared reader, so
        // a bare name, an imported name and an **object literal's member**
        // (`o.make()` — `R0-MEMBER-OBJECT-LITERAL-METHOD-RESULT`) all reach the
        // same written annotation.
        let (module, module_tokens, declaration) =
            self.called_result_declaration_token(file, tokens, callee, depth)?;
        self.declaration_result_type_bodies(&module, &module_tokens, declaration, depth)
    }

    /// The written result annotation of the **declaration at `declaration`**
    /// read constituent by constituent — [`Self::annotated_result_type_bodies`]
    /// with the callee resolution taken out, so a caller that already holds the
    /// declaration reads the same walk rather than a second one.
    ///
    /// The value-export route's **call-result** half is that caller: whether an
    /// importer's `make().member` spelling is one the occurrence scan can
    /// enumerate is exactly whether this reader names the body from the
    /// exported declaration, and the far file's own proof reaches it through
    /// [`Self::called_result_declaration_token`]'s import resolution to the same
    /// declaration ([`member_value_export_route`](super::Navigation::member_value_export_route)).
    ///
    /// [`member_value_export_route`]: super::Navigation::member_value_export_route
    pub(super) fn declaration_result_type_bodies(
        &self,
        module: &Arc<LoadedModule>,
        module_tokens: &[Token],
        declaration: usize,
        depth: usize,
    ) -> Option<Vec<TypeBody>> {
        if depth > Self::EXPRESSION_DEPTH {
            return None;
        }
        let annotation_start =
            self.declaration_result_annotation_start(module, module_tokens, declaration)?;
        // A conditional type is read by its **else** arm, which is the branch a
        // `boolean extends true` test falls to; a `type R = …` alias of the same
        // file is the type it stands for ([`Self::value_producing_type_start`]),
        // and every other type is read constituent by constituent.
        let start = self.value_producing_type_start(module, module_tokens, annotation_start)?;
        let Some((kind, ends)) = written_type_constituents(module_tokens, start) else {
            // The written type is **one** body rather than a composite: a
            // conditional type's else arm (`boolean extends true ? A : B` with
            // `B`) and an alias to a single name both name one body. The chain
            // must be the **whole** written type — a region that continues past
            // it (`Box[]`, `Array<Box>`, `keyof Box`) names something this
            // reader does not model, and answering the name it starts with
            // would prove an instance the declaration denies
            // (`R0-MEMBER-UNREADABLE-ANNOTATION-OVER-REJECT`).
            // The chain must be the **whole** written type — a region that
            // continues past it names a shape this reader does not model.
            let (_, chain_end) = identifier_chain_at(module_tokens, start);
            if !written_type_ends_before(module_tokens, module.document.text(), chain_end + 1) {
                return None;
            }
            let (path, identity, _) =
                self.chain_type_body_identity(module, module_tokens, start, depth + 1)?;
            return Some(vec![(path, identity, Side::Instance)]);
        };
        let mut bodies: Vec<TypeBody> = Vec::with_capacity(ends.len());
        let mut absorbing = false;
        for constituent in ends {
            let Some((path, identity, _)) =
                self.chain_type_body_identity(module, module_tokens, constituent, depth + 1)
            else {
                // A constituent no body of the table answers. In an
                // intersection that is the **absorbing** case the reference
                // decides (`Box & any` has no such property), and anywhere else
                // it is a shape this reader does not model: fail closed.
                if kind == CompositeKind::Intersection
                    && absorbing_intersection_constituent(module, module_tokens, constituent)
                {
                    absorbing = true;
                    continue;
                }
                return None;
            };
            let body = (path, identity, Side::Instance);
            if kind == CompositeKind::Intersection
                && let Some(previous) = bodies.first()
                && *previous != body
            {
                // Two different bodies intersect: `Box & Other` carries the
                // member of whichever declares it, and this reader cannot pick
                // between them.
                return None;
            }
            // A union may name the same body twice (`Box | Box`): the value is
            // that one body, so the reader answers it once rather than making a
            // caller refuse a union of one.
            if !bodies.contains(&body) {
                bodies.push(body);
            }
        }
        if absorbing {
            return None;
        }
        (!bodies.is_empty()).then_some(bodies)
    }

    /// The first token of the **value-producing written type** the type at
    /// `start` stands for: the type's own start for a plain type, the else arm's
    /// start for a **conditional type** (`boolean extends true ? A : B`
    /// produces `B`), and — through a `type R = …` **alias** of the same file —
    /// the aliased type's own start, read the same way.
    ///
    /// This is the one entry both readers of a written result annotation share
    /// ([`Self::annotated_result_type_bodies`] and the occurrence scan's
    /// [`Self::written_type_receiver_verdict`]), so the body the caret places
    /// and the verdict the scan applies are never read off two different types.
    ///
    /// The alias chain is walked **iteratively** under [`AliasWalk`], keyed on
    /// each alias declaration's own site: a chain that meets a declaration
    /// already on its path (`type A = A`, `type A = B; type B = A`) is a cycle,
    /// not a deeper chain, and it fails closed rather than recursing to the
    /// process stack. A legal chain still reads to its end under
    /// the same budget the SDK member surface spends.
    ///
    /// `None` for a type this reader cannot follow — a conditional whose arms it
    /// cannot pair, an alias whose target it cannot reach, a cycle — so a
    /// half-read type is no proof.
    pub(super) fn value_producing_type_start(
        &self,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        start: usize,
    ) -> Option<usize> {
        let mut walk = AliasWalk::default();
        let mut start = self.conditional_arm_start(module, tokens, start)?;
        loop {
            let Some(step) = self.composite_alias_step(module, tokens, start)? else {
                return Some(start);
            };
            let (declaration, aliased) = step;
            if !walk.enter((module.path.clone(), declaration)) {
                return None;
            }
            start = self.conditional_arm_start(module, tokens, aliased)?;
        }
    }

    /// The next `type X = …` alias step among the written type at `start`, when
    /// that type is exactly one alias name: `Some(Some((declaration, start)))`
    /// is the alias's declaration site and the first token of the aliased type,
    /// `Some(None)` is a name that is no alias of this file (the caller reads it
    /// as written), and `None` is a name this layer cannot classify at all.
    ///
    /// The alias is followed to its end by [`Self::value_producing_type_start`],
    /// and every step reads the **value producing** start of the aliased type,
    /// so `type R = boolean extends true ? A : B` followed from a `make(): R`
    /// produces `B`.
    fn composite_alias_step(
        &self,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        start: usize,
    ) -> Option<Option<(TextRange, usize)>> {
        let (chain_start, chain_end) = identifier_chain_at(tokens, start);
        if chain_start != start || tokens.get(start)?.kind != TokenKind::Ident {
            return Some(None);
        }
        if !written_type_ends_before(tokens, module.document.text(), chain_end + 1) {
            return Some(None);
        }
        match self.resolved_type_name(module, tokens, start)? {
            ResolvedTypeName::Alias { declaration, start } => Some(Some((declaration, start))),
            ResolvedTypeName::TypeParameter | ResolvedTypeName::Other => Some(None),
        }
    }

    /// The first token of the **value-producing arm** of the written type that
    /// starts at `start`: the type's own start for every type that is no
    /// conditional, and the `else` arm's start for a conditional type
    /// (`boolean extends true ? A : B` answers `B`).
    ///
    /// `None` for a conditional whose arms this reader cannot pair, so a
    /// half-read conditional is no proof.
    pub(super) fn conditional_arm_start(
        &self,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        start: usize,
    ) -> Option<usize> {
        let text = module.document.text();
        // The head of a conditional type is a chain followed by `extends`.
        let (chain_start, chain_end) = identifier_chain_at(tokens, start);
        if chain_start != start || tokens.get(start)?.kind != TokenKind::Ident {
            return Some(start);
        }
        let extends = tokens.get(chain_end + 1)?;
        if extends.kind != TokenKind::Ident || token_text(text, extends.range) != "extends" {
            return Some(start);
        }
        // ... which makes this a conditional type: its value is the arm after
        // the `:` that pairs the `?`. The `?` is searched at type-argument depth
        // zero so a `Foo<A ? B : C>` inside the check type cannot pair this
        // conditional's colon.
        let mut angles = 0usize;
        let mut at = chain_end + 2;
        loop {
            match tokens.get(at)?.kind {
                TokenKind::Question if angles == 0 => break,
                TokenKind::Lt => angles += 1,
                TokenKind::Gt => angles = angles.saturating_sub(1),
                TokenKind::GtGt => angles = angles.saturating_sub(2),
                TokenKind::GtGtGt => angles = angles.saturating_sub(3),
                kind if type_region_boundary(kind) && angles == 0 => return None,
                _ => {}
            }
            at += 1;
        }
        // ... and the `:` at bracket depth zero, so a nested tuple or object
        // type in the `then` arm cannot be mistaken for the pairing colon. An
        // `infer X extends Y` in either arm is a conditional of its own, so a
        // second `?` at depth zero abandons the read rather than pairing the
        // wrong `:`.
        let mut brackets = 0usize;
        at += 1;
        loop {
            match tokens.get(at)?.kind {
                TokenKind::Colon if brackets == 0 => return Some(at + 1),
                TokenKind::Question if brackets == 0 => return None,
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => brackets += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    if brackets == 0 {
                        return None;
                    }
                    brackets -= 1;
                }
                kind if type_region_boundary(kind) && brackets == 0 => return None,
                _ => {}
            }
            at += 1;
        }
    }

    /// The type body a **written result annotation** chain at `end` proves
    /// ([`Self::declaration_result_type_body_identity`]'s single-chain half).
    pub(super) fn annotated_chain_result_type_body_identity(
        &self,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> Option<(PathBuf, TextRange, Side)> {
        if let Some(found) = self.chain_type_body_identity(module, tokens, end, depth + 1) {
            return Some((found.0, found.1, Side::Instance));
        }
        // A name that is no body but a `type X = …` **alias** of this
        // file: the aliased type is the result
        // (`R0-MEMBER-UNREADABLE-ANNOTATION-OVER-REJECT`). One step is
        // enough for the reference's shape; the helper recurses only
        // through further aliases, so an aliased composite is still no
        // single body.
        let (chain_start, _) = identifier_chain(tokens, end)?;
        if let Some(ResolvedTypeName::Alias { start, .. }) =
            self.resolved_type_name(module, tokens, chain_start)
        {
            return self.aliased_type_body_identity(module, tokens, start, depth + 1);
        }
        None
    }
}
