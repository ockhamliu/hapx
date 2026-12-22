//! The caret: the anchor an LSP position resolves to, and the property rules
//! that decide it.
//!
//! [`Navigation::anchor`] reads the position, resolves the identifier under it
//! ([`Navigation::resolve_bare`], [`Navigation::member_candidates`],
//! [`Navigation::enclosing_member_side`], [`Navigation::qualified_namespace`],
//! [`Navigation::path_container`]) and lets the **property** rules decide first
//! ([`Navigation::property_anchor`]): a property this layer can name answers its
//! member, a property it provably cannot name answers nothing, an undecidable
//! receiver keeps the historical lexical resolution. The anchor's declaration
//! locations are that same occurrence set projected at the adapter edge
//! ([`crate::features::lsp_projection::Navigation::definition_locations`]).
//!
//! The caret is the only entry point into the member axis, and it is the one
//! place the family's genuine cycle lives: the property rules ask the receiver
//! proofs ([`proof`](super::proof)) and the proofs ask
//! [`Navigation::anchor_target`] back. The cycle is the model's, not an
//! accident: an anchor is a receiver, and a receiver is only provable against
//! the anchor it came from.
//!
//! Depends on: [`model`](super::model), [`tokens`](super::tokens),
//! [`type_syntax`](super::type_syntax),
//! [`syntax_regions`](super::syntax_regions),
//! [`declaration_lookup`](super::declaration_lookup),
//! [`identity`](super::identity), [`spelling`](super::spelling),
//! [`value_shape`](super::value_shape), [`proof`](super::proof),
//! [`re_export`](super::re_export), [`scan`](super::scan).

mod path;

use super::{
    Anchor, AnchorTarget, DefinitionCardinality, Navigation, PropertyAnchor, Qualified, Side,
    containers::type_bodies,
    containers::{
        container_child_at_token, container_member_at, is_scope_container, namespace_member_visible,
    },
    contextual::contextual_string_key_identifier,
    declaration_lookup::{
        import_binding_answers, member_body, member_token_at, visible_declaration,
    },
    qualified::QualifiedCaret,
    re_export::ReExportCaret,
    spelling::{object_literal_property_name, string_key_identifier, string_key_range},
    syntax_regions::type_body_body_brace,
    tokens::{
        caret_offset, class_element_head, element_head_side, identifier_chain_at,
        in_package_header, is_property_access, matching_group_end, member_fallback_places,
        member_side, member_side_is, receiver_end, token_index_at, token_text,
    },
};
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::scope::{binding_at, scope_chain};
use crate::analysis::semantics::Semantics;
use crate::analysis::symbol::{Namespace, Symbol, SymbolKind};
use crate::features::resolver::{caret_identifier, member_keyword_identifier, symbols, word_at};
use crate::syntax::{Token, TokenKind};
use crate::text::{TextPosition, TextRange};
use std::path::PathBuf;
use std::sync::Arc;

type CaretTarget = (
    AnchorTarget,
    Vec<(PathBuf, TextRange)>,
    DefinitionCardinality,
);

impl<'a> Navigation<'a> {
    /// The anchor at an LSP position: the resolved symbol under the caret.
    /// `None` when the position is not on a resolvable identifier.
    ///
    /// A property spelling is decided by [`Self::property_anchor`] first: a
    /// nameable property answers its member, an unnameable one answers nothing,
    /// and an undecidable receiver keeps the historical lexical resolution.
    ///
    /// A **`type`-only import binding** the caret reads as a value answers
    /// nothing: the clause binds the name in the type space alone, so a
    /// value occurrence has no meaning to answer with and the caret fails
    /// closed. The refusal is the caret's, asked at this entry — the occurrence
    /// scan still counts the same token as a spelling of the symbol, which is
    /// what keeps a declaration rename from leaving it stale.
    ///
    /// The caret reads the **published module** ([`ModuleGraph::load_uri`]),
    /// never the provider: a closed file answers from its frozen input, and an
    /// unpublished path answers `None` (fail closed) rather than turning a
    /// caret query into an unbudgeted read.
    pub(crate) fn anchor(&self, uri: &str, position: lsp_types::Position) -> Option<Anchor> {
        let file = self.graph.load_uri(uri)?;
        let document = &file.document;
        let offset = caret_offset(document, position);
        if in_package_header(&file, TextRange::empty(offset)) {
            return None;
        }
        let text = document.text();
        let tokens = self.tokens(&file);
        let at = tokens
            .iter()
            .position(|token| token.range.start() <= offset && offset < token.range.end());
        // A caret inside a **string key** (`b['run']`) names the member the
        // string spells: the same member spelling the occurrence scan rewrites,
        // so the caret has to answer it too. `caret_identifier` reads only
        // identifier tokens, so the string case is read here — and the token the
        // property question is asked about is the **string**, whose range holds
        // the identifier's content, not the content's own span.
        // The other string question, answered first.
        if let Some(anchor) = self.dynamic_import_anchor(&file, offset) {
            return Some(anchor);
        }
        if let Some(identifier) = word_at(document, position)
            && identifier.text == "this"
            && let Some(index) = token_index_at(&tokens, identifier.range.start())
            && tokens[index].range == identifier.range
            && let Some((body, _)) = self.this_type_body(&file, &tokens, index)
        {
            let path = file.path.clone();
            let name_range = body.identity;
            return Some(Anchor {
                file,
                identifier,
                target: AnchorTarget::Local { path, name_range },
                definition_cardinality: DefinitionCardinality::Group,
                union_members: Vec::new(),
            });
        }
        let (identifier, index) = match caret_identifier(document, position)
            .or_else(|| member_keyword_identifier(document, position, &tokens))
        {
            Some(identifier) => {
                let index = token_index_at(&tokens, identifier.range.start())
                    .filter(|index| tokens[*index].range == identifier.range);
                (identifier, index)
            }
            None => {
                let index = at?;
                if let Some(identifier) = string_key_identifier(text, &tokens, index) {
                    (identifier, at)
                } else {
                    let identifier = contextual_string_key_identifier(&tokens, text, index)?;
                    let (path, name_range) =
                        self.contextual_object_key_member(&file, &tokens, index, &identifier.text)?;
                    return Some(Anchor {
                        file,
                        identifier,
                        target: AnchorTarget::Local { path, name_range },
                        definition_cardinality: DefinitionCardinality::Group,
                        union_members: Vec::new(),
                    });
                }
            }
        };
        // Every caret that names an identifier — its start, or the right boundary
        // `caret_identifier` answers — drives the readers from the token's own
        // start, the coordinate `qualified_member_refusal_at` reads; the string
        // key keeps its string token and the miss keeps the raw caret offset.
        let offset = index.map_or(offset, |_| identifier.range.start());
        let (target, union_members, definition_cardinality) = match index {
            Some(index) => self.caret_target(&file, &tokens, index, &identifier.text, offset)?,
            None => (
                self.anchor_target_in(&file, &identifier.text, offset)?,
                Vec::new(),
                DefinitionCardinality::Group,
            ),
        };
        // A `type`-only import binding is not a value at a **value** occurrence
        // so the caret answers nothing there — and every feature that
        // starts from the anchor (definition, references, documentHighlight,
        // rename, the navigation half of hover) inherits the refusal.
        //
        // The question is the clause's own space
        // ([`import_binding_answers`], the one predicate over
        // [`ImportBinding::introduces_value`] and the syntax's space index), and
        // it is asked **here**, at the caret entry, rather than inside the
        // bare-name resolution the occurrence scan also reads. The two are not
        // the same question: the scan asks which tokens **spell** the symbol,
        // and a `type`-only alias read as a value does spell it — dropping that
        // token from a rename of the declaration would be exactly the silent
        // partial edit the R0 closure rule forbids
        // (`a_value_and_a_type_only_re_export_rename_their_alias_alike` in
        // `tests/features/rename_closure.rs`), while a *caret* on the same
        // spelling has no value meaning to answer with.
        //
        // The binding's own tokens never reach this refusal
        // ([`import_binding_answers`] accepts them), and a shadowing local never
        // produces an [`AnchorTarget::Imported`] at all: the lexical rules
        // answer it before the binding lookup runs.
        //
        // [`ImportBinding::introduces_value`]:
        //     crate::analysis::item_tree::ImportBinding::introduces_value
        if let AnchorTarget::Imported { binding, .. } = &target
            && !import_binding_answers(binding, &file.namespaces, offset)
        {
            return None;
        }
        Some(Anchor {
            file,
            identifier,
            target,
            definition_cardinality,
            union_members,
        })
    }

    /// The member a `@Watch('name')` argument names in the enclosing type
    /// body. This is a definition-only string reference: the argument has no
    /// identifier token for the general caret and occurrence paths to use.
    pub(crate) fn watcher_method_target(
        &self,
        file: &Arc<LoadedModule>,
        offset: TextPosition,
    ) -> Option<(PathBuf, TextRange)> {
        let tokens = self.tokens(file);
        let index = token_index_at(&tokens, offset)?;
        if tokens.get(index)?.kind != TokenKind::String
            || tokens.get(index.checked_sub(1)?)?.kind != TokenKind::LParen
            || tokens.get(index.checked_sub(2)?)?.kind != TokenKind::Ident
            || tokens.get(index.checked_sub(3)?)?.kind != TokenKind::At
            || tokens.get(index + 1)?.kind != TokenKind::RParen
        {
            return None;
        }
        let text = file.document.text();
        if token_text(text, tokens[index - 2].range) != "Watch" {
            return None;
        }
        let literal = token_text(text, tokens[index].range);
        let quote = literal.chars().next()?;
        if !matches!(quote, '\'' | '"') || literal.len() < 2 || !literal.ends_with(quote) {
            return None;
        }
        let watcher = literal.get(1..literal.len() - 1)?;
        type_bodies(file)
            .into_iter()
            .filter_map(|body| {
                let open = type_body_body_brace(&tokens, body)?;
                let close = matching_group_end(&tokens, open)?;
                (open < index && index < close).then_some((body, open))
            })
            .max_by_key(|(_, open)| *open)
            .and_then(|(body, _)| {
                body.children
                    .iter()
                    .find(|child| child.name == watcher)
                    .map(|child| (file.path.clone(), child.name_range))
            })
    }

    /// The caret's own target **and** the union members it names, when the
    /// receiver is a **union** of type bodies.
    ///
    /// [`Self::token_target`] collapses a union to its first constituent for the
    /// occurrence scan's ambient enumeration, which only needs one target to
    /// compare an identity against. The caret needs the whole list: a rename must
    /// rewrite every constituent, and the anchor is where that fact travels
    /// (`R0-MEMBER-RECEIVER-UNION-CARET`). The returned list is empty for every
    /// anchor that is no union member.
    fn caret_target(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        name: &str,
        offset: TextPosition,
    ) -> Option<CaretTarget> {
        if in_package_header(file, TextRange::empty(offset)) {
            return None;
        }
        if name == "this"
            && let Some((body, _)) = self.this_type_body(file, tokens, index)
        {
            return Some((
                AnchorTarget::Local {
                    path: file.path.clone(),
                    name_range: body.identity,
                },
                Vec::new(),
                DefinitionCardinality::Group,
            ));
        }
        if let Some((path, name_range)) = self.construction_identity(file, tokens, index, name) {
            return Some((
                AnchorTarget::Local { path, name_range },
                Vec::new(),
                DefinitionCardinality::Identity,
            ));
        }
        if let Some((path, name_range)) = self.arrow_value_call_target(file, tokens, index, name) {
            return Some((
                AnchorTarget::Local { path, name_range },
                Vec::new(),
                DefinitionCardinality::Identity,
            ));
        }
        match self.property_anchor(file, tokens, index, name) {
            PropertyAnchor::Member(path, name_range) => Some((
                AnchorTarget::Local { path, name_range },
                Vec::new(),
                DefinitionCardinality::Group,
            )),
            PropertyAnchor::ProjectedMember(path, name_range) => Some((
                AnchorTarget::Local { path, name_range },
                Vec::new(),
                DefinitionCardinality::Identity,
            )),
            // The first constituent is the anchor's `target`; the whole list
            // travels beside it so the rename can answer every constituent
            // without re-reading the axis.
            PropertyAnchor::Members(members) => {
                let (path, name_range) = members.first()?.clone();
                Some((
                    AnchorTarget::Local { path, name_range },
                    members,
                    DefinitionCardinality::Group,
                ))
            }
            PropertyAnchor::Unnamed => None,
            PropertyAnchor::Lexical => self
                .anchor_target(file, name, offset)
                .map(|target| (target, Vec::new(), DefinitionCardinality::Group)),
        }
    }

    /// The target of the identifier token at `index` under `name`: the caret's
    /// own two-step classification — the property/member question
    /// ([`Self::property_anchor`]) first, the bare-name resolution
    /// ([`Self::anchor_target`]) for the tokens that survive it.
    ///
    /// [`Self::anchor`] and the occurrence scan's ambient enumeration
    /// ([`super::scan`]) both ask **this**, so a token the caret answers and a
    /// token the scan counts are the same set by construction: an object
    /// literal's property key or a provable property read answers `None` for
    /// both, and the ambient component callee shape
    /// (`Column() { Text('x') }`), which [`Self::property_anchor`] alone would
    /// call an object literal's method, reaches the ambient index for both.
    /// The one deliberate exception is the **value/type space** of a `type`-only
    /// import binding, and it is not asked here but at [`Self::anchor`]:
    /// the caret refuses a value occurrence the scan still counts as a spelling
    /// of the alias.
    ///
    /// A **union member** is collapsed to its first constituent here on purpose:
    /// the ambient/property scans only need one target to compare an identity
    /// against, and a union member access is never an ambient name. The caret
    /// reads the whole list through [`Self::caret_target`].
    pub(super) fn token_target(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        name: &str,
        offset: TextPosition,
    ) -> Option<AnchorTarget> {
        if in_package_header(file, TextRange::empty(offset)) {
            return None;
        }
        if let Some((path, name_range)) = self.construction_identity(file, tokens, index, name) {
            return Some(AnchorTarget::Local { path, name_range });
        }
        if let Some((path, name_range)) = self.arrow_value_call_target(file, tokens, index, name) {
            return Some(AnchorTarget::Local { path, name_range });
        }
        match self.property_anchor(file, tokens, index, name) {
            PropertyAnchor::Member(path, name_range)
            | PropertyAnchor::ProjectedMember(path, name_range) => {
                Some(AnchorTarget::Local { path, name_range })
            }
            PropertyAnchor::Members(members) => members
                .into_iter()
                .next()
                .map(|(path, name_range)| AnchorTarget::Local { path, name_range }),
            PropertyAnchor::Unnamed => None,
            PropertyAnchor::Lexical => self.anchor_target(file, name, offset),
        }
    }

    /// The symbol identity of an anchor: the token under `offset`.
    ///
    /// The historical entry, for every caller that holds a [`LoadedModule`]
    /// rather than the shared one the caret came from. [`Self::anchor`] takes
    /// [`Self::anchor_target_in`] directly, so the qualified-chain reader —
    /// which walks sibling modules — is asked with the very
    /// `Arc<LoadedModule>` the caret resolved in.
    pub(super) fn anchor_target(
        &self,
        file: &LoadedModule,
        name: &str,
        offset: TextPosition,
    ) -> Option<AnchorTarget> {
        let shared = self.shared_module(file)?;
        self.anchor_target_in(&shared, name, offset)
    }

    /// [`Self::anchor_target`] with the caret's own shared module in hand.
    ///
    /// A token that is part of a dotted **namespace path** is resolved through
    /// its qualifier first: `route.unit` names the member of the namespace
    /// `route` — never a same-named declaration of another scope — and the
    /// qualifier `route` itself names that namespace even when a same-named
    /// declaration (a function group) would win the bare-name lookup
    /// (`R0-QUALIFIED-MEMBER-RESOLUTION`). A **cross-file qualified chain** is
    /// read next, through the one reader the declaration side uses, at any
    /// depth: a chain this layer proves anchors the member's own declaration in
    /// the file that declares it, and a chain it cannot prove keeps the
    /// historical bare-name resolution here while the refusal is read where the
    /// rename gate asks for it ([`Self::qualified_member_refusal_at`]) — so the use
    /// side answers the declaration side's set or a readable refusal, never a
    /// silent nothing.
    fn anchor_target_in(
        &self,
        file: &Arc<LoadedModule>,
        name: &str,
        offset: TextPosition,
    ) -> Option<AnchorTarget> {
        if in_package_header(file, TextRange::empty(offset)) {
            return None;
        }
        let namespace = file.namespaces.namespace_at(offset);
        match self.qualified_namespace(file, offset, namespace) {
            Qualified::No => match self.imported_qualified_member(file, offset, namespace) {
                QualifiedCaret::Member { path, name_range } => {
                    Some(AnchorTarget::Local { path, name_range })
                }
                QualifiedCaret::Undecided | QualifiedCaret::Unproven => {
                    self.resolve_bare(file, name, offset)
                }
                QualifiedCaret::HiddenValue => None,
            },
            Qualified::Container { identity } | Qualified::Member { identity } => {
                Some(AnchorTarget::Local {
                    path: file.path.clone(),
                    name_range: identity,
                })
            }
            // A proven namespace declares no member of this name: answering a
            // same-named declaration of another scope would be the merge this
            // rule exists to remove, so the token stays unresolved (fail
            // closed) instead of receiving a partial edit.
            Qualified::Unresolved => None,
        }
    }

    /// The **module a borrow came from**: the graph's own load of the same path,
    /// which hands back the `Arc` it published, so no second parse happens and
    /// the file's token memo stays warm. `None` when the graph no longer knows
    /// the path, which leaves the caller its historical answer.
    fn shared_module(&self, file: &LoadedModule) -> Option<Arc<LoadedModule>> {
        self.graph.load(&file.path)
    }

    /// The historical resolution of a token, by bare name: labels, import
    /// binding tokens, the lexical scope chain, a container's own member
    /// declaration, the document-symbol fallback, and — last — the SDK's
    /// ambient/global surface ([`Self::ambient_target`]). It never consults a
    /// **qualifier**, which is what makes it safe to call while resolving one
    /// ([`Self::qualified_namespace`]'s head).
    pub(super) fn resolve_bare(
        &self,
        file: &LoadedModule,
        name: &str,
        offset: TextPosition,
    ) -> Option<AnchorTarget> {
        if in_package_header(file, TextRange::empty(offset)) {
            return None;
        }
        let semantics = Semantics::with_graph(self.snapshot, &self.graph);
        // A **named re-export clause's** own token (`X` or `ns` of
        // `export { X as ns } from './lib'`) is a spelling of the declaration
        // the clause forwards, decided before every lexical rule: the clause
        // stands at module scope, where a same-named local declaration would
        // otherwise steal the token, and a refused forward must stay unresolved
        // rather than fall through to the ambient surface. The readable refusal
        // for the refused half — an unresolvable forward, a whole-module target,
        // the fixed `default` imported name — is
        // [`Self::re_export_clause_refusal_at`].
        match self.re_export_caret(file, offset) {
            ReExportCaret::Forwarded { path, name_range } => {
                return Some(AnchorTarget::Local { path, name_range });
            }
            ReExportCaret::Module { .. }
            | ReExportCaret::StarAlias { .. }
            | ReExportCaret::Refused(_) => return None,
            ReExportCaret::NotClause => {}
        }
        // A label is a symbol of its own: `outer: for (…) { break outer; }`
        // next to a top-level `function outer()` names two different things,
        // and the label declaration and its jump targets resolve the label
        // before any same-named declaration of the surrounding scopes.
        // The loaded module's label index is the cheap precheck; only a real
        // label asks the facade, whose host bundle read would otherwise run for
        // every lexical caret.
        if let Some(label) = file.labels.label_at(offset)
            && label.name == name
            && let Some(file_id) = self.snapshot.file_id_for_path(&file.path)
            && let Some(site) = semantics.label_at(file_id, offset)
        {
            return Some(AnchorTarget::Local {
                path: file.path.clone(),
                name_range: site.name_range,
            });
        }
        // On the binding tokens — the alias token, or for an aliased binding
        // also the imported-name token — the import binding wins even when a
        // local declaration shares the name: a use of the shadowing local
        // resolves to the local, but the binding tokens navigate to the
        // import.
        if let Some(binding) = file.tree.imports.iter().find(|binding| {
            binding.binding_range.contains(offset) || binding.imported_name_range().contains(offset)
        }) {
            let resolved = semantics.import_binding_answer(file, binding).resolved;
            // Distinct imported-name token: an aliased named binding only.
            let on_imported_name = !binding.binding_range.contains(offset);
            return Some(AnchorTarget::Imported {
                binding: binding.clone(),
                resolved,
                on_imported_name,
            });
        }
        // Lexical lookup, innermost scope first, preferring local
        // declarations over import bindings at the same scope level. Three
        // scope-model rules apply: the caret sitting on a declaration's own
        // name token binds that declaration; a position inside a function
        // body's signature region sees only the signature's bindings
        // (`Scope::symbols_at`), never the body's; and only declarations of
        // the occurrence's namespace are visible, so a type parameter and a
        // same-named value local never merge.
        let namespace = file.namespaces.namespace_at(offset);
        let scopes = scope_chain(&file.scope, offset);
        for scope in &scopes {
            if let Some(symbol) = scope.symbols_at(offset).find(|symbol| {
                symbol.name == name
                    && symbol.kind != SymbolKind::Import
                    && symbol.name_range.contains(offset)
            }) {
                let name_range = self
                    .ordinary_lexical_site(file, symbol, offset)
                    .unwrap_or(symbol.identity);
                return Some(AnchorTarget::Local {
                    path: file.path.clone(),
                    name_range,
                });
            }
        }
        // A type body's member is no lexical binding, so a same-named
        // module-scope declaration stays visible where the member is declared:
        // without this step the `size` token of `size() {}` inside
        // `export class Box` would bind a module-scope `const size`, and one
        // rename would rewrite the other declaration's tokens too. **A member's
        // own name token binds that member** — the one whose body declares it,
        // whatever else is visible there and whichever entry point asks
        // ([`member_at_token`]). The caret and the occurrence scan answer the
        // same question, which is what keeps a module-level rename from pulling
        // a same-named member token into its set and a member rename from
        // pulling a same-named module binding in
        // (`R0-MEMBER-OCCURRENCE-SCOPE`). Reads inside member bodies keep the
        // reference's rule (their offset is not on a member's own name token),
        // so a method name still never shadows a same-named outer binding for a
        // use in its body. Namespace bodies are declaration containers here,
        // not type bodies: a namespace-nested *class* is a type body (its
        // members are members), a namespace's own `function`/`const` children
        // are not.
        if let Some((body, member)) = member_token_at(file, offset, name) {
            return Some(AnchorTarget::Local {
                path: file.path.clone(),
                name_range: self.member_key(file, body, member),
            });
        }
        if let Some(symbol) = container_child_at_token(file, offset, name) {
            return Some(AnchorTarget::Local {
                path: file.path.clone(),
                name_range: symbol.identity,
            });
        }
        // A use binds the scope's own declarations in the reference's
        // precedence order (see [`visible_declaration`]): a parameter (and the
        // `var` merged into it) owns the name, then a function declaration,
        // then the first declaration in source order. A **namespace/enum
        // body** puts its members in scope for the occurrences inside its own
        // body, ahead of the module scope: the `unit` of
        // `namespace route { const unit = 1; const other = unit; }` is route's
        // own member even when the module declares a same-named `unit`
        // (`R0-QUALIFIED-MEMBER-RESOLUTION`). Only the *root* scope's answer
        // yields to it — a function-local binding still wins, so an inner
        // `const unit` keeps its own uses.
        let container_member = container_member_at(file, offset, name, namespace);
        for scope in &scopes {
            let Some(symbol) = visible_declaration(scope, offset, name, namespace) else {
                continue;
            };
            let name_range = if std::ptr::eq(*scope, &*file.scope)
                && let Some(member) = container_member
            {
                member.identity
            } else {
                self.ordinary_lexical_site(file, symbol, offset)
                    .unwrap_or(symbol.identity)
            };
            return Some(AnchorTarget::Local {
                path: file.path.clone(),
                name_range,
            });
        }
        if let Some(member) = container_member {
            return Some(AnchorTarget::Local {
                path: file.path.clone(),
                name_range: member.identity,
            });
        }
        // The declaration token of a binding whose scope does not cover it:
        // a parameter's name sits in the signature, a destructured target
        // inside the pattern. The token belongs to that binding — never to an
        // import of the same name that the enclosing scope offers.
        if let Some(symbol) = binding_at(&file.scope, offset) {
            return Some(AnchorTarget::Local {
                path: file.path.clone(),
                name_range: symbol.identity,
            });
        }
        // Import binding by local alias: a use of the alias, whose token
        // lies outside both binding-token spans. The binding table's own name
        // lookup answers which clause binds it
        // ([`crate::analysis::item_tree::ItemTree::import_binding`], the one
        // name → binding lookup); the clause's **space** is decided at the
        // caret entry ([`Self::anchor`]), because the occurrence scan reads this
        // same resolution to collect the tokens that spell the symbol.
        if let Some(binding) = file.tree.import_binding(name) {
            let resolved = semantics.import_binding_answer(file, binding).resolved;
            return Some(AnchorTarget::Imported {
                binding: binding.clone(),
                resolved,
                on_imported_name: false,
            });
        }
        // A declaration of a sibling module of the same static ETS package is
        // a module-scope binding, visible by bare name without an import.
        match self.package_caret(file, name, namespace) {
            super::packages::PackageCaret::Target(target) => return Some(target),
            super::packages::PackageCaret::Ambiguous => return None,
            super::packages::PackageCaret::None => {}
        }
        // Document-symbol fallback: class/struct/interface members and
        // nested symbols are not lexical bindings, but they navigate. The
        // occurrence's namespace still decides, so a *value* use of a
        // type-only declaration (`type A = number; let x = A;`) stays
        // unresolved rather than binding the type — while a declaration's own
        // token always binds itself, whatever space its body sits in (an
        // interface member name is type syntax, its symbol a value-space
        // field). A **namespace/enum member** is visible only inside its own
        // container's body: a bare read of it elsewhere names nothing this
        // file can spell (it is reached as `N.member`), and answering it would
        // be the merge with an unrelated scope this rule removes.
        //
        // A **type-body member** among those symbols is reached by name alone,
        // and a `static` member and an instance member of one name are two
        // symbols (`R0-MEMBER-THIS-STATIC-SCOPE`): the token's own position has
        // to place the side before either may answer, or the fallback would
        // hand every same-named token of the file to whichever member the
        // document happens to declare first — the merge this rule removes.
        let members = self.member_candidates(file, name);
        let enclosing = self.enclosing_member_side(file, offset);
        if let Some(symbol) = symbols(&file.scope).into_iter().find(|symbol| {
            if symbol.name != name {
                return false;
            }
            // The declaration's own token binds that declaration, whatever
            // else is visible and in whatever space its syntax sits.
            if symbol.name_range.contains(offset) {
                return true;
            }
            if !(symbol.kind.accepts(namespace) && namespace_member_visible(file, symbol, offset)) {
                return false;
            }
            // The candidate is matched by its **own declaration token**: a
            // group that mixes the two sides gives both members one identity,
            // so the identity alone cannot tell them apart
            // (`R0-MEMBER-THIS-STATIC-SCOPE`).
            match members
                .iter()
                .find(|(_, member, _)| member.name_range == symbol.name_range)
            {
                Some((body, _, side)) => {
                    member_fallback_places(body.identity, *side, &enclosing, &members)
                }
                None => true,
            }
        }) {
            // A member of a **mixed** group is keyed by its own token, exactly
            // as the declaration-token branch above keys it.
            let name_range = match member_body(file, symbol) {
                Some(body) => self.member_key(file, body, symbol),
                None => symbol.identity,
            };
            return Some(AnchorTarget::Local {
                path: file.path.clone(),
                name_range,
            });
        }
        // The SDK's **ambient/global** surface last: a name the SDK declares
        // without an import (`Text`, `Column`, `Resource`) navigates into the
        // declaring SDK file. It is the final resort, after every in-file
        // binding and the document-symbol fallback, and it never answers a
        // property spelling — `fontSize` in `Text('x').fontSize(12)` is the
        // attribute spelling [`Self::property_anchor`] resolves, not a global.
        // No published ambient declaration of the name answers `None`, exactly
        // as before this step existed.
        self.ambient_target(file, name, offset, namespace)
    }

    /// The facade's source-map site for an **ordinary lexical leaf**, or `None`
    /// when the shape is outside the proven narrow set.
    ///
    /// Only a single, non-signature declaration qualifies: a merged group
    /// (`identity != name_range`) keeps navigation's group identity, and a
    /// parameter/type parameter is a signature slot the facade answers
    /// `Partial`. The facade answer is accepted only when it names the very
    /// declaration the feature resolved, so the shape check and the answer are
    /// one fact. Every other shape falls back to the historical readers below.
    fn ordinary_lexical_site(
        &self,
        file: &LoadedModule,
        symbol: &Symbol,
        offset: TextPosition,
    ) -> Option<TextRange> {
        if matches!(
            symbol.kind,
            SymbolKind::Parameter | SymbolKind::TypeParameter
        ) || symbol.identity != symbol.name_range
        {
            return None;
        }
        let file_id = self.snapshot.file_id_for_path(&file.path)?;
        let semantics = self.semantics();
        let crate::analysis::semantics::DeclarationSet::One(def) =
            semantics.def_at(file_id, offset)
        else {
            return None;
        };
        let site = semantics.site_of(&def)?;
        (site.file == file_id && site.name_range == symbol.identity).then_some(site.name_range)
    }

    /// The SDK's ambient/global declaration of a **bare** `name`, as the
    /// last-resort bare-name answer ([`Self::resolve_bare`]).
    ///
    /// Only a plain identifier token that is not a property spelling may reach
    /// the ambient index. A `receiver.name` token is a member, not a global,
    /// and a string key (`b['Text']`) is a member spelling too; both stay with
    /// the property rules ([`Self::property_anchor`]), so a global can never
    /// claim a member token whose receiver this layer cannot prove.
    fn ambient_target(
        &self,
        file: &LoadedModule,
        name: &str,
        offset: TextPosition,
        namespace: crate::analysis::symbol::Namespace,
    ) -> Option<AnchorTarget> {
        let tokens = self.tokens(file);
        let index = token_index_at(&tokens, offset)?;
        if tokens[index].kind != TokenKind::Ident || is_property_access(&tokens, index) {
            return None;
        }
        self.graph
            .resolve_ambient_group(name)
            .into_iter()
            .find_map(|resolved| {
                let declaring = self.graph.load(&resolved.path)?;
                let kind = declaring.tree.item_at_name(resolved.name_range)?.kind;
                super::declaration_has_space(kind, namespace).then(|| AnchorTarget::Local {
                    path: resolved.path,
                    name_range: resolved.name_range,
                })
            })
    }

    /// Every **type-body member** of `file` named `name`, with the body that
    /// declares it and the side it is declared on: the candidates the
    /// document-symbol fallback may answer ([`Self::resolve_bare`]). A member
    /// whose head the tokens do not carry is left out — it can never be a
    /// proven answer.
    pub(super) fn member_candidates<'f>(
        &self,
        file: &'f LoadedModule,
        name: &str,
    ) -> Vec<(&'f Symbol, &'f Symbol, Side)> {
        let text = file.document.text();
        let tokens = self.tokens(file);
        type_bodies(file)
            .into_iter()
            .flat_map(|body| body.children.iter().map(move |child| (body, child)))
            .filter(|(_, child)| child.name == name)
            .filter_map(|(body, child)| {
                member_side(&tokens, text, child).map(|side| (body, child, side))
            })
            .collect()
    }

    /// The type body that encloses `offset` and the side of the class element
    /// the offset sits in: the **position proof** the document-symbol fallback
    /// reads for a same-named member (`R0-MEMBER-THIS-STATIC-SCOPE`). `None`
    /// when the offset is in no single type body's element — outside every
    /// body, or in a position whose element head the tokens do not carry.
    pub(super) fn enclosing_member_side(
        &self,
        file: &LoadedModule,
        offset: TextPosition,
    ) -> Option<(TextRange, Side)> {
        let text = file.document.text();
        let tokens = self.tokens(file);
        let at = token_index_at(&tokens, offset)?;
        type_bodies(file)
            .into_iter()
            .filter_map(|body| {
                let open = type_body_body_brace(&tokens, body)?;
                let close = matching_group_end(&tokens, open)?;
                (open < at && at < close).then_some((body, open))
            })
            // The innermost body: nested bodies open after the ones that
            // contain them, so the latest opener wins.
            .max_by_key(|(_, open)| *open)
            .and_then(|(body, open)| {
                let head = class_element_head(&tokens, open, at)?;
                let side = element_head_side(&tokens, text, head, at)?;
                Some((body.identity, side))
            })
    }

    /// What a token that is part of a dotted **namespace path** names: the
    /// namespace/enum declaration the token stands for, the member at the
    /// path's end, or nothing when the path proves a container that declares no
    /// member of that name (`R0-QUALIFIED-MEMBER-RESOLUTION`).
    ///
    /// The path is proven from its head down, so a qualifier is resolved
    /// **before** the member it qualifies:
    ///
    /// * the head (`route` of `route.unit`) must be a namespace/enum
    ///   declaration of this file that is *visible here*
    ///   ([`Self::path_container`]) — a function-local binding that shadows the
    ///   name is no namespace, so the historical resolution stands;
    /// * every segment before the last must be that container's own child of a
    ///   container kind (so `outer.route.unit` resolves through the nested
    ///   namespace);
    /// * the last segment must be a child of the innermost container, in the
    ///   occurrence's own space (`ns.T` in type position answers the type
    ///   alias, a *value* read of the same name answers nothing rather than a
    ///   same-named value elsewhere).
    ///
    /// Every qualifier token of a proven path answers the container it heads,
    /// which is what keeps a namespace's declaration and the qualifiers that
    /// bind to it one symbol — also when a same-named function group would win
    /// the bare-name lookup.
    pub(super) fn qualified_namespace(
        &self,
        file: &LoadedModule,
        offset: TextPosition,
        namespace: Namespace,
    ) -> Qualified {
        if in_package_header(file, TextRange::empty(offset)) {
            return Qualified::No;
        }
        let tokens = self.tokens(file);
        let Some(index) = token_index_at(&tokens, offset) else {
            return Qualified::No;
        };
        if tokens[index].kind != TokenKind::Ident {
            return Qualified::No;
        }
        let (start, last) = identifier_chain_at(&tokens, index);
        if last == start {
            // A bare name is no qualified spelling; the lexical rules decide.
            return Qualified::No;
        }
        let text = file.document.text();
        let head = token_text(text, tokens[start].range);
        let Some(head_container) = self.path_container(file, head, tokens[start].range.start())
        else {
            if index == last
                && symbols(&file.scope)
                    .into_iter()
                    .any(|symbol| symbol.name == head && is_scope_container(symbol))
            {
                return Qualified::Unresolved;
            }
            return Qualified::No;
        };
        let head_identity = head_container.identity;
        let mut current = head_container;
        let mut own = head_identity;
        for at in (start + 2..=last).step_by(2) {
            let segment = token_text(text, tokens[at].range);
            let Some(child) = current.children.iter().find(|child| child.name == segment) else {
                return match at == last && index == last {
                    // The member the token spells does not exist: refuse
                    // instead of binding a same-named declaration of another
                    // scope.
                    true => Qualified::Unresolved,
                    // A qualifier of an unresolvable path keeps the historical
                    // resolution.
                    false => Qualified::No,
                };
            };
            if at == index {
                own = child.identity;
            }
            if at == last {
                if index != last {
                    // The token is a qualifier of the fully resolved path: it
                    // names the container at its own position.
                    return Qualified::Container { identity: own };
                }
                return match child.kind.accepts(namespace) {
                    true => Qualified::Member {
                        identity: child.identity,
                    },
                    false => Qualified::Unresolved,
                };
            }
            if !is_scope_container(child) {
                // A member that is no container cannot be qualified further
                // (`ns.obj.foo`): the depth this rule reaches ends here, and
                // the receiver rules of [`Self::property_anchor`] own the rest.
                return Qualified::No;
            }
            current = child;
        }
        // The whole path resolved and the token is one of its qualifiers: it
        // names the container at its own position.
        Qualified::Container { identity: own }
    }

    /// What a caret on a **property spelling** resolves to: `receiver.name`, or
    /// an object literal's property name.
    ///
    /// `Lexical` keeps the historical resolution for every token that is not a
    /// property spelling and for a `receiver.name` whose receiver this layer
    /// cannot decide (a call result, a namespace alias, a deeper chain). The two
    /// decided outcomes are what make the caret agree with the occurrence scan:
    /// a property whose member the layer can name answers that member — a
    /// type-body member through the receiver proofs, an **object literal's
    /// property** through [`Self::object_property_spelling`]
    /// (`R0-OBJECT-PROPERTY-SYMBOL`) — and a property it can prove is not a
    /// lexical reference (an object *type*'s member, a read of a provably other
    /// value) answers nothing instead of a same-named binding that would not be
    /// rewritten by the same rename. An **SDK member of a projected receiver**
    /// the SDK declares answers its declaration
    /// ([`Self::expression_member_identity`]) after the receiver member proofs
    /// and before the undecided-receiver fallback.
    fn property_anchor(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        name: &str,
    ) -> PropertyAnchor {
        let text = file.document.text();
        // `b['run']` is the same property spelling as `b.run`: the string's
        // content is the name and the edit range, and the receiver proof
        // decides exactly as it does for a dotted access.
        if is_property_access(tokens, index)
            || (tokens[index].kind == TokenKind::String
                && string_key_range(text, tokens, index, name).is_some())
        {
            if let Some(end) = receiver_end(index) {
                if self.receiver_initializer_is_callable(file, tokens, end) {
                    return PropertyAnchor::Unnamed;
                }
                if tokens.get(end).map(|token| token.kind) == Some(TokenKind::RParen)
                    && self
                        .receiver_type_bodies_in_file(file, tokens, end, 0)
                        .is_none()
                    && let Some(anchor) = self.expression_member_identity(file, tokens, index, name)
                {
                    return PropertyAnchor::ProjectedMember(anchor.0, anchor.1);
                }
                // A **union** receiver: the token names the member of every
                // constituent, so the caret anchors them all and a rename
                // rewrites the union of their occurrence sets
                // (`R0-MEMBER-RECEIVER-UNION-CARET`). The constituents may be
                // declared in **other files**, and the reference answers every
                // one of them, so this question is asked before the in-file
                // reader — whose all-or-nothing `path == file.path` guard would
                // turn a union spanning files into no bodies at all and refuse
                // the whole access. A single-body receiver keeps the
                // historical one-member answer below.
                if let Some(bodies) = self.union_receiver_bodies(file, tokens, end) {
                    return self.union_member_anchor(file, name, &bodies);
                }
                if let Some(bodies) = self.receiver_type_bodies_in_file(file, tokens, end, 0) {
                    // The plural read above owns every multi-body answer, so
                    // this is exactly one body. Anything else refuses rather
                    // than answering one constituent: the partial edit
                    // (`R0-MEMBER-RECEIVER-UNION-CARET`) is the one outcome this
                    // rule must never produce.
                    let [(body, side)] = bodies[..] else {
                        return PropertyAnchor::Unnamed;
                    };
                    // The member the access names is the one on the **side** the
                    // receiver reads: `this.m` in a static method and `C.m` name
                    // the static member, `new C().m` and `c.m` the instance one —
                    // a same-named member of the other side is a different symbol
                    // (`R0-MEMBER-THIS-STATIC-SCOPE`).
                    return match body.children.iter().find(|child| {
                        child.name == name && member_side_is(tokens, text, child, side)
                    }) {
                        Some(member) => PropertyAnchor::Member(
                            file.path.clone(),
                            self.member_key(file, body, member),
                        ),
                        // The body declares no member of the name on that side: a
                        // **heritage chain** may reach the body that does, and the
                        // caret then anchors the *member's own* declaration
                        // (`class Sub extends Base { go() { this.run(); } }` —
                        // `R0-MEMBER-RECEIVER-TYPE-INFERENCE`); without a heritage
                        // clause the access names a property this model cannot name.
                        None => {
                            match self.inherited_member_identity(file, tokens, body, name, side, 0)
                            {
                                Some((path, key)) => PropertyAnchor::Member(path, key),
                                None if !self.body_may_inherit(file, tokens, body) => {
                                    PropertyAnchor::Unnamed
                                }
                                None => PropertyAnchor::Lexical,
                            }
                        }
                    };
                }
            }
            // The receiver's body lives in **another file** (`import { Box }
            // from './lib'; new Box().run()`, or the declarator holding an
            // imported class expression): the member the access names is that
            // file's member, so the caret anchors it there
            // (`R0-CLASSEXPR-MEMBER-USE-CARET`).
            if let Some(anchor) = self.access_member_identity(file, tokens, index, name) {
                return PropertyAnchor::Member(anchor.0, anchor.1);
            }
            // A **member of a projected receiver type** the SDK declares: the
            // access's receiver expression is projected step by step
            // (`Text('x')` -> the declared call signature's `TextAttribute`,
            // `.id` -> the member inherited from `CommonMethod<TextAttribute>`
            // with `T` substituted, `.fontSize` -> `TextAttribute`'s own
            // member), and the member is the declaration that projection names.
            // This is the single member projection; the in-project and
            // cross-file proofs above still win, and a member the SDK does not
            // own fails closed.
            if let Some(anchor) = self.expression_member_identity(file, tokens, index, name) {
                return PropertyAnchor::ProjectedMember(anchor.0, anchor.1);
            }
            // The **object literal's own property**: the access reads a key the
            // receiver's literal value declares (`o.pick`, `this.pick` inside
            // the literal's method, `o['pick']`), so the caret anchors that key
            // and the access joins the key's occurrence set
            // (`R0-OBJECT-PROPERTY-SYMBOL`).
            if let Some(spelling) = self.object_property_spelling(file, tokens, index, name) {
                return PropertyAnchor::Member(file.path.clone(), spelling.identity);
            }
            return match self.access_is_property_read(file, tokens, index) {
                true => PropertyAnchor::Unnamed,
                false => PropertyAnchor::Lexical,
            };
        }
        // A **contextual object literal's key** is a spelling of the class
        // member its literal's written type names, not a property of the
        // literal's inferred shape: the caret answers that member, and the
        // occurrence scan classifies the token the same way. A
        // shorthand key is not answered here — the token also reads the local
        // it spells (`contextual_object_key_member`).
        if let Some((path, name_range)) =
            self.contextual_object_key_member(file, tokens, index, name)
        {
            return PropertyAnchor::Member(path, name_range);
        }
        // A value object literal's key **is** a symbol of its own — the
        // non-shorthand `{ pick: 1 }` / `{ pick() {} }` / `{ get pick() {} }`
        // and the **shorthand** `{ pick }` alike, and an object binding
        // pattern key over such a literal (`R0-OBJECT-PROPERTY-SYMBOL`). The
        // spelling reader owns the shape question; here it only decides the
        // caret's own token.
        if let Some(spelling) = self.object_property_spelling(file, tokens, index, name)
            && spelling.range == tokens[index].range
        {
            return PropertyAnchor::Member(file.path.clone(), spelling.identity);
        }
        match object_literal_property_name(file, tokens, index, name) {
            // An ArkUI **component callee** the SDK declares ambiently shares
            // the token shape of an object literal's method: in
            // `Column() { Text('x') }` the enclosing brace precedes `Text` and
            // a `(` follows it, exactly as in `{ Text() {} }`. When the name is
            // an ambient component, the call is the component, so the token
            // goes to the ambient resolution (`resolve_bare`'s last resort)
            // instead of being refused. An object literal's method is followed
            // by its body block, which is what keeps that shape a property
            // name ([`Self::arkui_ambient_component_callee`]).
            true if self.arkui_ambient_component_callee(file, tokens, index, name) => {
                PropertyAnchor::Lexical
            }
            // An object *type*'s member, or a pattern key over a source this
            // layer cannot read: no property symbol, and no lexical binding
            // either.
            true => PropertyAnchor::Unnamed,
            false => PropertyAnchor::Lexical,
        }
    }
}
