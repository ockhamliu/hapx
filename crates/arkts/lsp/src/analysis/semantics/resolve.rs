//! Cursor to declaration: the facade's one resolution rule.
//!
//! The chain is the existing owners, in one order:
//!
//! ```text
//! FileId → snapshot parse entry → identifier token (the parser's own token)
//!        → outline declaration tree (a declaration's own name token)
//!        → binder (signature slots the declaration tree does not hold)
//!        → scope lookup at the position (a use) → declaration group
//! ```
//!
//! There is deliberately no text search, no second lexer and no "closest
//! candidate" fallback. A position off an identifier answers
//! [`Absent::NotAnIdentifier`], a name nothing binds answers
//! [`Absent::NoBinding`], and a binding this slice cannot path answers
//! [`Absent::Partial`] with a reason code.

use crate::analysis::item_tree::ImportBinding;
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::scope::binding_at;
use crate::analysis::scope::lookup_symbol;
use crate::base_db::FileId;
use crate::text::TextPosition;

use super::Semantics;
use super::def::{
    Absent, DeclarationSet, DefSite, PARTIAL_IMPORT_BINDING, PARTIAL_PARSE_UNAVAILABLE,
    PARTIAL_SIGNATURE_SLOT,
};
use super::source::{def_for_name_range, defs_for_identity, identifier_at};

impl Semantics<'_, '_> {
    /// The declaration(s) the identifier at `at` in `file` names.
    ///
    /// The position is the crate's byte coordinate and must fall inside the
    /// identifier token (its start inclusive, its end exclusive), exactly like
    /// [`binding_at`](crate::analysis::scope::binding_at).
    ///
    /// The answer is one declaration, a declaration group (an overload group or
    /// a merged `var` group — `Merged`, in source order), or a reason the model
    /// cannot answer. A same-named declaration in another scope is never merged:
    /// only the binder's `Symbol::identity` group merges.
    /// The declaration an `import` binding resolves to, as a facade handle.
    ///
    /// The module graph's export/binding ladder chooses the target; the facade
    /// maps the target's own name token back through the document tree, so the
    /// answer is the same `DefSite` identity `def_at` uses. An unresolved
    /// binding is [`Absent::NoBinding`]; a target this generation cannot path
    /// is [`Absent::Partial`] with [`PARTIAL_IMPORT_BINDING`].
    pub fn import_binding_def(
        &self,
        module: &LoadedModule,
        binding: &ImportBinding,
    ) -> DeclarationSet {
        let Some(resolved) = self.graph().resolve_binding(module, binding) else {
            return DeclarationSet::Absent(Absent::NoBinding);
        };
        let Some(file) = self.snapshot.file_id_for_path(&resolved.path) else {
            return DeclarationSet::Absent(Absent::Partial(PARTIAL_IMPORT_BINDING));
        };
        let site = DefSite {
            file,
            name_range: resolved.name_range,
        };
        match self.def_at_name(site) {
            Some(def) => DeclarationSet::One(def),
            None => DeclarationSet::Absent(Absent::Partial(PARTIAL_IMPORT_BINDING)),
        }
    }

    pub fn def_at(&self, file: FileId, at: TextPosition) -> DeclarationSet {
        let Some(parsed) = self.snapshot.parse_id(file) else {
            return DeclarationSet::Absent(Absent::Partial(PARTIAL_PARSE_UNAVAILABLE));
        };
        let module = &parsed.output.module;
        let Some((name, name_range)) = identifier_at(&parsed.output.green, at) else {
            return DeclarationSet::Absent(Absent::NotAnIdentifier);
        };
        // A declaration's own name token is the declaration, whatever the scope
        // chain would otherwise prefer.
        if let Some(def) =
            def_for_name_range(module, super::DefSite { file, name_range }, self.version)
        {
            return DeclarationSet::One(def);
        }
        // One host-owned binder bundle serves the scope, the declaration-token
        // proof and the occurrence's namespace: its `NamespaceIndex` was built
        // with the parse's summary, so repeated `def_at` calls hit the bundle
        // instead of rebuilding the index per ask (closing
        // `R-429-S1-DEF-AT-INDEX`).
        let bundle = self.snapshot.binder_bundle_of(&parsed);
        let scope = bundle.scope.clone();
        // A declaration token the outline tree does not hold: a parameter, a
        // type parameter, or a named import binding. The binder proves the token
        // is a declaration; this slice cannot path it.
        if let Some(symbol) = binding_at(&scope, at)
            && symbol.name_range == name_range
        {
            return DeclarationSet::Absent(Absent::Partial(
                if symbol.kind == crate::analysis::symbol::SymbolKind::Import {
                    PARTIAL_IMPORT_BINDING
                } else {
                    PARTIAL_SIGNATURE_SLOT
                },
            ));
        }
        let namespace = bundle.namespaces.namespace_at(at);
        let Some(symbol) = lookup_symbol(&scope, at, &name, namespace) else {
            return DeclarationSet::Absent(Absent::NoBinding);
        };
        defs_for_identity(module, &scope, file, symbol.identity, self.version)
    }
}
