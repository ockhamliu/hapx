//! The **importer-binding** axis: the occurrence set one import binding of one
//! file contributes — its imported-name token, its alias token and its use
//! sites — plus the publication rows of that very binding the export loop owns
//! instead (`R0-EXPORT-ALIAS-LOCAL-NAME`, ).
//!
//! The declaration-side enumeration of `scan.rs` walks the file table and hands
//! every resolving binding to [`Navigation::importer_occurrences`]; this module
//! owns what that site contributes, and the reasons the clause token keeps one
//! role per span ([`Navigation::binding_uses`]).
//!
//! Extracted from `scan.rs` when 's module-alias carve pushed that module
//! over the family ceiling (`R2-FEATURE-NAV-SPLIT`): a module, not a raised
//! limit, as for 's `qualified.rs`, 's `factory.rs` and 's
//! `publications.rs`.

use super::{
    EditShape, Navigation, Occurrence, Role,
    declaration_lookup::{imported_name_text, is_span_aliased},
    tokens::token_text,
};
use crate::analysis::item_tree::{ExportEntry, ImportBinding};
use crate::analysis::module_graph::{LoadedModule, ResolvedDeclaration};
use crate::syntax::TokenKind;
use crate::text::TextRange;
use std::sync::Arc;

impl<'a> Navigation<'a> {
    /// The occurrences one importer binding contributes: the imported-name
    /// token (always renamable), the alias token of an aliased binding (a
    /// local spelling whose text stays — unless this file **publishes it under
    /// its own name**, see below), and the binding's use sites.
    ///
    /// The publications this binding contributes are read **once** here
    /// ([`Self::publications_of_binding`]) and handed down, so the span the
    /// alias token is, the span the use sites skip and the sentence "the local
    /// name follows the declaration" are three readings of one list and can
    /// never disagree.
    pub(super) fn importer_occurrences(
        &self,
        file: &Arc<LoadedModule>,
        binding: &ImportBinding,
        resolved: &ResolvedDeclaration,
    ) -> Vec<Occurrence> {
        let published = self.publications_of_binding(file, binding, resolved);
        // **The local alias is not private when this file publishes it under
        // its own spelling** (`R0-EXPORT-ALIAS-LOCAL-NAME`, ). The clause
        // spells the published name with the very token that names the binding,
        // so the local name *is* the exported name: a whole-chain rename that
        // left it behind would produce `import { zz as b }; export { zz };`,
        // whose `export { zz }` binds nothing (TS2305) and publishes no name at
        // all. Renaming it to `zz` as well is the only consistent product:
        // `import { zz as zz }; export { zz };`. A clause that wrote an `as`
        // token — the self-alias `export { b as b }` and the container alias
        // `export { b as ns }` — gives the published name a span of its own and
        // keeps `b` private, so those two keep today's answer untouched.
        let follows_declaration = published.iter().any(|entry| entry.publishes_local_name());
        let mut raw = vec![Occurrence {
            uri: file.uri.clone(),
            range: binding.imported_name_range(),
            role: Role::ImportSpecifier,
            renamable: true,
            text: imported_name_text(&file.document, binding),
            edit: EditShape::Plain,
        }];
        if is_span_aliased(binding) {
            raw.push(Occurrence {
                uri: file.uri.clone(),
                range: binding.binding_range,
                role: Role::Use,
                renamable: follows_declaration,
                text: binding.binding.clone(),
                edit: EditShape::Plain,
            });
        }
        raw.extend(self.binding_uses(file, binding, resolved, &published));
        raw
    }

    /// The use sites of one import binding in its file: identifier tokens
    /// spelling the local alias whose binding resolves to the queried
    /// symbol (scope-correct, so shadowing locals are excluded).
    ///
    /// A token the file **publishes for this very binding** is not a use of
    /// the local alias — it is the name the module hands to another file, and
    /// the alias closure of [`Self::declaration_occurrences`] owns it
    /// (`R0-EXPORT-ALIAS-LOCAL-NAME`, ). Excluding it here is what keeps
    /// the two enumerations **disjoint by construction**: the clause token is
    /// one span carrying both readings at once, and [`Self::occurrences`]'
    /// `(uri, range)` dedup keeps only the first occurrence it meets, so
    /// whichever reader ran first would silently win. Leaving the publication
    /// to its own reader is the difference between one role per span and an
    /// order-dependent tie — 's `export { X as ns }` never collided because
    /// its alias is a span the alias scan cannot see, while `export { b }`
    /// spells the alias and does.
    ///
    /// `published` is the same list [`Self::importer_occurrences`] read for the
    /// alias token, so the span skipped here is exactly a span that reader
    /// re-adds — see [`Self::publications_of_binding`] for why that is the same
    /// set the export loop owns rather than a re-derivation of it.
    ///
    /// Whether a use site **renames** follows the alias token: a use of a
    /// private alias keeps its spelling, a use of a name the file publishes
    /// under its own spelling moves with the declaration, because both spell
    /// the same published name.
    fn binding_uses(
        &self,
        file: &Arc<LoadedModule>,
        binding: &ImportBinding,
        resolved: &ResolvedDeclaration,
        published: &[&ExportEntry],
    ) -> Vec<Occurrence> {
        let text = file.document.text();
        let tokens = self.tokens(file);
        let published_spans: Vec<TextRange> =
            published.iter().map(|entry| entry.exported_range).collect();
        let follows_declaration = published.iter().any(|entry| entry.publishes_local_name());
        let mut out = Vec::new();
        for token in tokens.iter() {
            if token.kind != TokenKind::Ident || token_text(text, token.range) != binding.binding {
                continue;
            }
            // The binding token itself is not a use site.
            if binding.binding_range.contains_range(token.range) {
                continue;
            }
            // …and neither is the token an export clause publishes **under**:
            // the clause names the module's public spelling of this binding, not
            // a local read of the alias.
            if published_spans.contains(&token.range) {
                continue;
            }
            let Some(index) = tokens.iter().position(|found| found.range == token.range) else {
                continue;
            };
            if self.lexical_token_is_property(&tokens, index, file, binding.binding.as_str()) {
                continue;
            }
            let Some(target) =
                self.anchor_target(file, binding.binding.as_str(), token.range.start())
            else {
                continue;
            };
            if !self.target_matches(&target, resolved) {
                continue;
            }
            out.push(Occurrence {
                uri: file.uri.clone(),
                range: token.range,
                role: Role::Use,
                renamable: !is_span_aliased(binding) || follows_declaration,
                text: binding.binding.clone(),
                // A shorthand token spells its own key beside the local this
                // rename rewrites: `export const o = { b };` renamed to `zz`
                // must become `{ b: zz }`, not `{ zz }`. Fixing the use site as a
                // plain replacement would silently rename the **property** — the
                // object's public shape — which no closure test can see, because
                // `{ zz }` is legal syntax bound to a legal local. This is the
                // same conclusion the ordinary lexical occurrence path reaches at
                // `Self::declaration_occurrences`'s shorthand branch, reached
                // through the one owning helper rather than a second rule.
                edit: EditShape::of_local(self.local_shorthand(
                    file,
                    &tokens,
                    index,
                    binding.binding.as_str(),
                )),
            });
        }
        out
    }
}
