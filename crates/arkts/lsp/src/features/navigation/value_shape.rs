//! What a receiver's **shape** is: an object value, a declaration that holds a
//! class expression, a namespace member.
//!
//! These readers answer a shape question rather than a member question, which
//! is why they are separate from the receiver verdicts: an object value's
//! readers ([`expression_is_object_value`], [`chain_is_object_value`],
//! [`name_is_object_value`], [`this_is_object_value`]), a class expression is a
//! body ([`declaration_holds_class_expression`],
//! [`declaration_class_expression_body`]), and a namespace member is looked up
//! in the namespace's own index ([`namespace_member_type_body`],
//! [`resolved_namespace_member_type_body`],
//! [`resolved_namespace_member_declaration`],
//! [`resolved_declaration_is_namespace`], [`declaration_is_type_body`]).
//!
//! The object-literal half of the same question — the literal's own receiver
//! readers, the lexical property read and the object-property symbol's shape
//! readers — lives in [`object_literal`](super::object_literal).
//!
//! Depends on: [`model`](super::model), [`tokens`](super::tokens),
//! [`type_syntax`](super::type_syntax),
//! [`syntax_regions`](super::syntax_regions),
//! [`declaration_lookup`](super::declaration_lookup),
//! [`spelling`](super::spelling).

use super::{
    AnchorTarget, Navigation,
    containers::{
        class_expression_body, is_scope_container, is_type_body, type_body_at, type_body_heritage,
    },
    syntax_regions::declaration_initializer,
    tokens::{
        GROUP_DEPTH, enclosing_group, identifier_chain, new_callee_end, receiver_value_end,
        token_text,
    },
    type_annotation::declaration_annotation,
    type_syntax::{ThisGroup, this_group},
};
use crate::analysis::module_graph::{LoadedModule, ResolvedDeclaration};
use crate::analysis::symbol::{Symbol, SymbolKind};
use crate::features::resolver::symbols;
use crate::syntax::{Token, TokenKind};
use crate::text::TextRange;
use std::path::PathBuf;
use std::sync::Arc;

impl<'a> Navigation<'a> {
    /// Whether the expression ending at `end` provably produces an object
    /// value (see [`Self::access_is_property_read`]); `depth` bounds the
    /// declarator chain exactly as [`Self::receiver_type_body`]'s does.
    pub(super) fn expression_is_object_value(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> bool {
        let text = file.document.text();
        // The **value-flow** family (`make().m`, `(new Box()).m`, `h.box.m`): a
        // value whose own type body the layer can name, so the property the
        // access reads is that body's member and never a lexical binding of the
        // same name (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`). The arms below keep
        // answering the shapes they answered before, so an expression this axis
        // cannot read is not newly excluded.
        let value_flow = matches!(
            tokens.get(end).map(|token| token.kind),
            Some(TokenKind::RParen | TokenKind::RBrace)
        ) || receiver_value_end(tokens, end) != end
            || matches!(
                identifier_chain(tokens, end),
                Some((start, last)) if (last - start) / 2 + 1 == 2
            );
        if value_flow
            && self
                .value_type_body_identity(file, tokens, end, depth)
                .is_some()
        {
            return true;
        }
        match tokens.get(end).map(|token| token.kind) {
            Some(TokenKind::RBrace) => true,
            Some(TokenKind::RParen) => new_callee_end(text, tokens, end)
                .is_some_and(|callee| self.chain_is_object_value(file, tokens, callee, depth)),
            Some(TokenKind::Ident) => {
                let written = token_text(text, tokens[end].range);
                match crate::analysis::arkui::is_this_receiver(written) {
                    true => self.this_is_object_value(file, tokens, end),
                    false => self.name_is_object_value(file, tokens, end, written, depth),
                }
            }
            _ => false,
        }
    }

    /// Whether the dotted chain ending at `end` names an object value.
    fn chain_is_object_value(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> bool {
        let Some((start, last)) = identifier_chain(tokens, end) else {
            return false;
        };
        match (last - start) / 2 + 1 {
            // `ns.Box`: an in-file namespace's own member that is a type body.
            // A namespace-qualified *value* (`ns.v`) keeps the historical
            // lexical merge — that reading is `R0-QUALIFIED-MEMBER-RESOLUTION`.
            2 => self
                .resolved_namespace_member_type_body(file, tokens, start, last)
                .is_some(),
            1 => {
                let written = token_text(file.document.text(), tokens[start].range);
                self.name_is_object_value(file, tokens, start, written, depth)
            }
            _ => false,
        }
    }

    /// Whether the name at `index` binds an object value: a type body (the
    /// class's static side), or a declaration whose annotation or initializer
    /// proves one.
    fn name_is_object_value(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        written: &str,
        depth: usize,
    ) -> bool {
        match self.anchor_target(file, written, tokens[index].range.start()) {
            Some(AnchorTarget::Local { path, name_range }) if path == file.path => {
                if type_body_at(file, name_range).is_some() {
                    return true;
                }
                if depth >= Self::EXPRESSION_DEPTH {
                    return false;
                }
                let Some(declaration) = tokens.iter().position(|token| token.range == name_range)
                else {
                    return false;
                };
                if let Some((_, annotation_end)) =
                    declaration_annotation(tokens, file.document.text(), declaration)
                {
                    return self.chain_is_object_value(file, tokens, annotation_end, depth + 1);
                }
                declaration_initializer(tokens, file.document.text(), declaration).is_some_and(
                    |end| self.expression_is_object_value(file, tokens, end, depth + 1),
                )
            }
            // A name from another file: the resolved declaration's own type
            // body (`import { Box } from './lib'; new Box().run()`).
            Some(AnchorTarget::Imported {
                resolved: Some(resolved),
                ..
            }) => self.declaration_is_type_body(&resolved),
            _ => false,
        }
    }

    /// Whether the `this` at `index` binds an object value: the innermost
    /// enclosing body is a type body (an instance or static member's `this`) or
    /// an object literal's member.
    fn this_is_object_value(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
    ) -> bool {
        let text = file.document.text();
        let mut at = index;
        for _ in 0..GROUP_DEPTH {
            let Some(open) = enclosing_group(tokens, at) else {
                return false;
            };
            match this_group(tokens, text, open, &file.braces) {
                ThisGroup::Transparent => at = open,
                ThisGroup::TypeBody { .. } | ThisGroup::ObjectLiteral => return true,
                // An unplaced brace proves no object value.
                ThisGroup::Unknown => return false,
                ThisGroup::FunctionLike => {
                    return matches!(
                        enclosing_group(tokens, open).map(|owner| this_group(
                            tokens,
                            text,
                            owner,
                            &file.braces
                        )),
                        Some(ThisGroup::TypeBody { .. } | ThisGroup::ObjectLiteral)
                    );
                }
            }
        }
        false
    }

    /// Whether the type body `body` of this file **may inherit** a member
    /// rather than declaring one: its header spells an `extends`/`implements`
    /// clause, which this model does not follow. The caller only asks after the
    /// body's own member list turned out to carry no member of the name.
    pub(super) fn body_may_inherit(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        body: &Symbol,
    ) -> bool {
        let text = file.document.text();
        matches!(
            type_body_heritage(file, tokens, text, body.name_range),
            Some(true)
        )
    }

    /// Whether a resolved declaration is the **declarator holding a class
    /// expression**: `export const C = class { … }`, where `class` is that
    /// expression's body. A page's `import { C } from './lib'` then binds the
    /// expression's own type body, so `new C().m()` is a use of the member and
    /// has to join its occurrence set.
    pub(super) fn declaration_holds_class_expression(
        &self,
        declaring: &LoadedModule,
        resolved: &ResolvedDeclaration,
        class: &Symbol,
    ) -> bool {
        let tokens = self.tokens(declaring);
        self.declaration_class_expression_body(declaring, &tokens, resolved.name_range)
            .is_some_and(|body| body.identity == class.identity)
    }

    /// The **class-expression body** a name token binds: the declarator's
    /// initializer *is* the expression (`const C = class { … }`), read without
    /// following the declaration further, so the receiver analysis cannot
    /// recurse through an initializer cycle.
    pub(super) fn declaration_class_expression_body<'c>(
        &self,
        file: &'c LoadedModule,
        tokens: &[Token],
        name_range: TextRange,
    ) -> Option<&'c Symbol> {
        let declaration = tokens.iter().position(|token| token.range == name_range)?;
        let end = declaration_initializer(tokens, file.document.text(), declaration)?;
        if tokens.get(end)?.kind != TokenKind::RBrace {
            return None;
        }
        class_expression_body(file, tokens[end].range.end())
    }

    /// The **type body** an in-file namespace's member names: `NS` of
    /// `new NS.Box()`, resolved against the namespace symbol's own children —
    /// the member walker reaches a class nested in a namespace this way
    /// (`R0-MEMBER-NESTED-TYPEBODY`). `None` for a name that is no in-file
    /// namespace, and for the namespace's member when it is no type body.
    pub(super) fn namespace_member_type_body<'c>(
        &self,
        file: &'c LoadedModule,
        tokens: &[Token],
        namespace_index: usize,
        member_index: usize,
    ) -> Option<&'c Symbol> {
        let written = token_text(file.document.text(), tokens[namespace_index].range);
        let Some(AnchorTarget::Local { path, name_range }) =
            self.anchor_target(file, written, tokens[namespace_index].range.start())
        else {
            return None;
        };
        if path != file.path {
            return None;
        }
        let namespace = symbols(&file.scope)
            .into_iter()
            .find(|symbol| symbol.identity == name_range && symbol.kind == SymbolKind::Namespace)?;
        let member = token_text(file.document.text(), tokens[member_index].range);
        namespace
            .children
            .iter()
            .find(|child| child.name == member && is_type_body(child))
    }

    /// The **type body** a namespace's member names, in this file or in the file
    /// the namespace was imported from: the resolved pair is the declaring
    /// file's path and the member's identity, so the caller can compare it with
    /// a member identity from anywhere in the table without borrowing the loaded
    /// module (`R0-MEMBER-NESTED-TYPEBODY`'s cross-file half).
    pub(super) fn resolved_namespace_member_type_body(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        namespace_index: usize,
        member_index: usize,
    ) -> Option<(PathBuf, TextRange)> {
        let text = file.document.text();
        let written = token_text(text, tokens[namespace_index].range);
        let member = token_text(text, tokens[member_index].range);
        let member_body = |namespace: &Symbol| {
            namespace
                .children
                .iter()
                .find(|child| child.name == member && is_type_body(child))
                .map(|child| child.identity)
        };
        match self.anchor_target(file, written, tokens[namespace_index].range.start()) {
            // The file's own namespace (`namespace NS { export class Box {} }`).
            Some(AnchorTarget::Local { path, name_range }) if path == file.path => {
                let namespace = symbols(&file.scope).into_iter().find(|symbol| {
                    symbol.identity == name_range && symbol.kind == SymbolKind::Namespace
                })?;
                Some((path, member_body(namespace)?))
            }
            // Another file's namespace, bound here (`import { NS } from './lib'`).
            Some(AnchorTarget::Imported {
                resolved: Some(resolved),
                ..
            }) => {
                // A **whole-module** alias (`import * as ns from './lib'`) names
                // the module's own namespace, so its member is a **module
                // export** rather than a declaration nested in a namespace
                // (`new ns.Box().run()`).
                if resolved.module_target {
                    let exported = self.graph.resolve_export(&resolved.path, member)?;
                    return (!exported.module_target)
                        .then_some((exported.path, exported.name_range));
                }
                let declaring = self.graph.load(&resolved.path)?;
                let namespace = symbols(&declaring.scope).into_iter().find(|symbol| {
                    symbol.identity == resolved.name_range && symbol.kind == SymbolKind::Namespace
                })?;
                Some((resolved.path.clone(), member_body(namespace)?))
            }
            _ => None,
        }
    }

    /// The **declaration** a namespace member name binds, in this file or in the
    /// file the namespace was imported from, as the module it is declared in,
    /// that module's tokens and the member name token's index there.
    ///
    /// The member counterpart of [`Self::resolved_namespace_member_type_body`]:
    /// `NS.make()` names the function `make` the namespace declares, so the
    /// caller can read *its* declared result exactly as it reads a bare callee's
    /// (`R0-MEMBER-NAMESPACE-FACTORY-AND-TERNARY-NEW`). `None` for a qualifier
    /// that is no namespace/enum container (an object literal's method stays the
    /// identity axis's question), for a member the container does not declare,
    /// and for a whole-module target the table cannot resolve.
    pub(super) fn resolved_namespace_member_declaration(
        &self,
        file: &LoadedModule,
        tokens: &[Token],
        namespace_index: usize,
        member_index: usize,
    ) -> Option<(Arc<LoadedModule>, Arc<[Token]>, usize)> {
        let text = file.document.text();
        let written = token_text(text, tokens[namespace_index].range);
        let member = token_text(text, tokens[member_index].range);
        let child_of = |namespace: &Symbol| {
            namespace
                .children
                .iter()
                .find(|child| child.name == member)
                .map(|child| child.name_range)
        };
        let (declaring, name_range) =
            match self.anchor_target(file, written, tokens[namespace_index].range.start()) {
                // The file's own namespace (`namespace NS { export function make() {} }`).
                Some(AnchorTarget::Local { path, name_range }) if path == file.path => {
                    let namespace = symbols(&file.scope).into_iter().find(|symbol| {
                        symbol.identity == name_range && is_scope_container(symbol)
                    })?;
                    (self.graph.load(&file.path)?, child_of(namespace)?)
                }
                // Another file's namespace, bound here (`import { NS } from './lib'`).
                Some(AnchorTarget::Imported {
                    resolved: Some(resolved),
                    ..
                }) => {
                    // A **whole-module** alias (`import * as ns from './lib'`)
                    // names the module's own namespace, so its member is a module
                    // export.
                    if resolved.module_target {
                        let exported = self.graph.resolve_export(&resolved.path, member)?;
                        if exported.module_target {
                            return None;
                        }
                        let declaring = self.graph.load(&exported.path)?;
                        (declaring, exported.name_range)
                    } else {
                        let declaring = self.graph.load(&resolved.path)?;
                        let namespace = symbols(&declaring.scope).into_iter().find(|symbol| {
                            symbol.identity == resolved.name_range && is_scope_container(symbol)
                        })?;
                        let name_range = child_of(namespace)?;
                        (declaring, name_range)
                    }
                }
                _ => return None,
            };
        let declaring_tokens = self.tokens(&declaring);
        let declaration = declaring_tokens
            .iter()
            .position(|token| token.range == name_range)?;
        Some((declaring, declaring_tokens, declaration))
    }

    /// file it was resolved in: the shape `import { NS } from './lib'` binds
    /// when `lib` declares `export namespace NS { … }`.
    pub(super) fn resolved_declaration_is_namespace(
        &self,
        resolved: &ResolvedDeclaration,
        declaring: &LoadedModule,
    ) -> bool {
        symbols(&declaring.scope).into_iter().any(|symbol| {
            symbol.identity == resolved.name_range && symbol.kind == SymbolKind::Namespace
        })
    }

    /// Whether the resolved declaration is a type body in its own file.
    fn declaration_is_type_body(&self, resolved: &ResolvedDeclaration) -> bool {
        let Some(file) = self.graph.load(&resolved.path) else {
            return false;
        };
        type_body_at(&file, resolved.name_range).is_some()
    }

    /// Whether the **receiver expression** ending at `end` is a dotted chain
    /// whose head is the keyword `this` — `this.m`, `this.held.m`,
    /// `this.constructor.m`. The chain's head is read by walking back over the
    /// object-literal and wrapping shapes the head can sit in
    /// (`{ f: this.m() }`, `(this.m)`, `this.m!`), so a `this` inside an object
    /// literal's arrow still heads the chain.
    ///
    /// `false` for every chain with another head (`h.box.m`, `ns.Ctor.m`) and
    /// for a call result, which no chain spells: those are the receiver proofs'
    /// question, not this reader's.
    pub(super) fn receiver_chain_head_is_this(
        file: &LoadedModule,
        tokens: &[Token],
        end: usize,
    ) -> bool {
        let text = file.document.text();
        let Some((start, _)) = identifier_chain(tokens, receiver_value_end(tokens, end)) else {
            return false;
        };
        crate::analysis::arkui::is_this_receiver(token_text(text, tokens[start].range))
    }
}
