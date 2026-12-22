//! The **object-property symbol** axis: the occurrence scan of an object
//! literal's property, its shape-level refusal and its value-export route.
//!
//! [`Navigation::object_property_occurrences`] collects the spellings of one
//! property in its declaring file (the key token, a dotted access, a string-key
//! access, an object binding pattern key);
//! [`Navigation::first_unprovable_object_property_use`] is the fail-closed
//! probe for a same-named spelling this layer cannot place, and
//! [`Navigation::object_property_export_route`] is the every-table-state
//! refusal for a literal whose value another file can bind
//! (`R0-OBJECT-PROPERTY-SYMBOL`).
//!
//! The shape readers themselves live in [`value_shape`](super::value_shape):
//! this module only turns them into occurrences and refusals.
//!
//! Depends on: [`model`](super::model), [`tokens`](super::tokens),
//! [`declaration_lookup`](super::declaration_lookup),
//! [`value_shape`](super::value_shape), [`anchor`](super::anchor).

use super::{
    Anchor, EditShape, Navigation, Occurrence, PatternSource, Role, SymbolIdentity,
    UnprovableMemberUse, ValueExportRoute,
    declaration_lookup::declaring_name,
    spelling::{destructured_key, object_literal_property_name, string_key_range},
    tokens::{in_package_header, is_property_access, rendered_location, token_text},
};
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::symbol::Namespace;
use crate::syntax::{Token, TokenKind};
use crate::text::TextRange;
use std::sync::Arc;

impl<'a> Navigation<'a> {
    /// The use sites of an **object-literal property** in its declaring file:
    /// the key token (already pushed as the declaration occurrence) plus every
    /// spelling this layer proves reads the same literal's property — a dotted
    /// access, a string-key access and an object binding pattern key
    /// (`R0-OBJECT-PROPERTY-SYMBOL`).
    ///
    /// A same-named token that resolves to another property, to a lexical
    /// binding or to a member is simply not this property's; a candidate this
    /// layer cannot resolve is refused by
    /// [`Self::first_unprovable_object_property_use`] rather than dropped.
    pub(super) fn object_property_occurrences(
        &self,
        declaring: &Arc<LoadedModule>,
        name: &str,
        identity: TextRange,
    ) -> Vec<Occurrence> {
        let tokens = self.tokens(declaring);
        let mut out = Vec::new();
        for (index, _) in tokens.iter().enumerate() {
            if in_package_header(declaring, tokens[index].range) {
                continue;
            }
            let Some(spelling) = self.object_property_spelling(declaring, &tokens, index, name)
            else {
                continue;
            };
            if spelling.identity != identity || spelling.range == identity {
                continue;
            }
            out.push(Occurrence {
                uri: declaring.uri.clone(),
                range: spelling.range,
                role: Role::Use,
                renamable: true,
                text: name.to_string(),
                edit: EditShape::of_key(spelling.preserve_local),
            });
        }
        out
    }

    /// The first same-named spelling of the declaring file that could read the
    /// **object-literal property** at `name_range` but cannot be proven to:
    /// the property rename's shape-level refusal
    /// (`R0-OBJECT-PROPERTY-SYMBOL`).
    ///
    /// A property's uses are read through the case's own value ([`Self`]'s
    /// [`Navigation::object_property_spelling`]), so a parameter's `x.pick`, a
    /// call result's `make().pick`, a pattern key over an unreadable source and
    /// a string key into an unresolved receiver are all genuine candidates this
    /// layer cannot place. Answering the literal's own tokens alone would be the
    /// silent partial edit the R0 rule forbids, so the caller refuses.
    pub(super) fn first_unprovable_object_property_use(
        &self,
        declaring: &Arc<LoadedModule>,
        name_range: TextRange,
    ) -> Option<UnprovableMemberUse> {
        let text = declaring.document.text();
        let name = token_text(text, name_range).to_string();
        self.object_literal_declaration_property(declaring, name_range, &name)?;
        let tokens = self.tokens(declaring);
        for (index, token) in tokens.iter().enumerate() {
            if token.range == name_range {
                continue;
            }
            if in_package_header(declaring, token.range) {
                continue;
            }
            // A proven spelling of some property — this one or another
            // literal's — is never an undecided candidate.
            if self
                .object_property_spelling(declaring, &tokens, index, &name)
                .is_some()
            {
                continue;
            }
            if !self.object_property_candidate(declaring, &tokens, index, &name) {
                continue;
            }
            // A destructured key whose source is a **type body** reads that
            // body's member, a different symbol.
            if self.destructured_key_reads_type_body(declaring, &tokens, index, &name) {
                continue;
            }
            // Any other target the token resolves to is provably a different
            // symbol (a same-named local, a class member, an import).
            if self
                .token_target(declaring, &tokens, index, &name, token.range.start())
                .is_some()
            {
                continue;
            }
            return Some(UnprovableMemberUse {
                location: rendered_location(declaring, token.range),
            });
        }
        None
    }

    /// Whether the token at `index` is a shape that **could** spell the object
    /// property `name`: a dotted access, a string-key access, an object binding
    /// pattern key, or a value-space object literal key. A type-position key
    /// (`type T = { name: number }`, an annotation) is a type member this
    /// property can never be, so it is not a candidate.
    fn object_property_candidate(
        &self,
        declaring: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        name: &str,
    ) -> bool {
        let text = declaring.document.text();
        if tokens
            .get(index)
            .is_some_and(|token| in_package_header(declaring, token.range))
        {
            return false;
        }
        if tokens.get(index).map(|token| token.kind) == Some(TokenKind::String) {
            return string_key_range(text, tokens, index, name).is_some();
        }
        if tokens.get(index).map(|token| token.kind) != Some(TokenKind::Ident)
            || token_text(text, tokens[index].range) != name
        {
            return false;
        }
        if is_property_access(tokens, index) {
            return true;
        }
        if destructured_key(text, tokens, index, name).is_some() {
            return true;
        }
        object_literal_property_name(declaring, tokens, index, name)
            && declaring
                .namespaces
                .namespace_at(tokens[index].range.start())
                == Namespace::Value
    }

    /// Whether the token at `index` is a **destructured key** whose pattern
    /// source is a type body: the key then spells that body's member, a
    /// different symbol from any object literal's property.
    fn destructured_key_reads_type_body(
        &self,
        declaring: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        name: &str,
    ) -> bool {
        let Some(key) = destructured_key(declaring.document.text(), tokens, index, name) else {
            return false;
        };
        let receiver = match key.source {
            PatternSource::Declarator {
                receiver_end: Some(end),
                ..
            } => end,
            _ => return false,
        };
        self.receiver_type_body(declaring, tokens, receiver, 0)
            .is_some()
    }

    /// The **value-export route** of an object-literal property: the exported
    /// binding whose value is the literal declaring it (`export const o = { … }`,
    /// `const o = { … }; export { o }`), or the module's own published literal
    /// (`export default { … }`, `export = { … }`).
    ///
    /// A file outside the snapshot binds that value by name and reads the
    /// property through it (`import { o } from './lib'; o.pick`), which the
    /// occurrence scan cannot enumerate — the far file never names the literal's
    /// key. The refusal is therefore the shape's, in **every** table state, like
    /// the type-body value route
    /// [`Self::member_value_export_route`] is for a member.
    pub(crate) fn object_property_export_route(&self, anchor: &Anchor) -> Option<ValueExportRoute> {
        let SymbolIdentity::Declaration { path, name_range } = self.identity(anchor) else {
            return None;
        };
        let declaring = self.graph.load(&path)?;
        let text = declaring.document.text();
        let name = token_text(text, name_range).to_string();
        let property = self.object_literal_declaration_property(&declaring, name_range, &name)?;
        let tokens = self.tokens(&declaring);
        let open = property.open;
        // `const o = { … }` / `export const o = { … }`: the literal's declaring
        // binding is the name before the `=`.
        if open >= 2
            && tokens[open - 1].kind == TokenKind::Eq
            && tokens[open - 2].kind == TokenKind::Ident
        {
            let binding = tokens[open - 2].range;
            if self.declaration_reachable_from_another_file(&declaring.path, binding) {
                let exported = declaring_name(&declaring, binding)
                    .unwrap_or_else(|| token_text(text, binding).to_string());
                return Some(ValueExportRoute::Binding(exported));
            }
        }
        // `export default { … }`: the literal is the published value itself.
        if open >= 1
            && tokens[open - 1].kind == TokenKind::Ident
            && token_text(text, tokens[open - 1].range) == "default"
        {
            return Some(ValueExportRoute::Binding("default".to_string()));
        }
        // `export = { … }`: the module publishes the literal as its assignment.
        if open >= 2
            && tokens[open - 1].kind == TokenKind::Eq
            && tokens[open - 2].kind == TokenKind::Ident
            && token_text(text, tokens[open - 2].range) == "export"
        {
            return Some(ValueExportRoute::Assignment("export =".to_string()));
        }
        None
    }
}
