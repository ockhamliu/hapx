//! Static ETS package scope in navigation.
//!
//! A static ETS package gives its modules one package-level scope
//! (`analysis::static_ets`). This module is the navigation half:
//!
//! * [`Navigation::package_caret`] answers a bare name a package sibling
//!   declares, after the file's own lexical and import rules have declined it;
//! * [`Navigation::package_uses_in_other_files`] enumerates the bare-name uses
//!   in the other modules of the package, which no import/export clause can
//!   reach.
//!
//! Both are gated on the file's own package header. Ordinary ArkTS 1.1,
//! TypeScript and JavaScript files never carry one, so their resolution is
//! byte-for-byte the existing path.

use std::sync::Arc;

use super::{
    AnchorTarget, Navigation, Occurrence, OccurrenceScope, Role, SymbolIdentity,
    tokens::{in_package_header, token_text},
};
use crate::analysis::item_tree::SymbolSpaces;
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::static_ets::PackageMemberLookup;
use crate::analysis::symbol::Namespace;
use crate::base_db::path_key;
use crate::syntax::TokenKind;
use crate::text::TextRange;

/// The package-scope answer to one bare name.
pub(super) enum PackageCaret {
    /// A package sibling declares the name in the occurrence's space.
    Target(AnchorTarget),
    /// The package declares the name more than once; navigation refuses to pick
    /// one declaration.
    Ambiguous,
    /// The file has no package header, or the package declares no such name.
    None,
}

impl<'a> Navigation<'a> {
    /// Resolve a bare occurrence through its module's package scope.
    ///
    /// Called after the lexical and import rules: a local declaration or an
    /// import binding of the same name shadows the package scope, exactly as
    /// it shadows any other module binding.
    pub(super) fn package_caret(
        &self,
        file: &LoadedModule,
        name: &str,
        namespace: Namespace,
    ) -> PackageCaret {
        if file.tree.package.is_none() {
            return PackageCaret::None;
        }
        let spaces = match namespace {
            Namespace::Value => SymbolSpaces::VALUE,
            Namespace::Type => SymbolSpaces::TYPE,
        };
        match self
            .graph
            .static_packages()
            .member(&file.path, name, spaces)
        {
            PackageMemberLookup::Found { path, name_range } => {
                PackageCaret::Target(AnchorTarget::Local { path, name_range })
            }
            PackageMemberLookup::Ambiguous => PackageCaret::Ambiguous,
            PackageMemberLookup::NotFound => PackageCaret::None,
        }
    }

    /// The bare-name uses of a package-scope declaration in the other modules
    /// of its package.
    ///
    /// The ordinary cross-file enumeration reads import bindings and
    /// publications; a package sibling spells the declaration with neither.
    /// Each candidate token is classified by the **same** caret reader
    /// ([`Self::token_target`]) so the occurrence set and a definition request
    /// cannot disagree about what a token names. An import-owned spelling is
    /// left to the import-binding enumeration (it carries the specifier role),
    /// and a token inside an import/export clause is skipped for the same
    /// reason.
    pub(super) fn package_uses_in_other_files(
        &self,
        declaring: &Arc<LoadedModule>,
        identity: &SymbolIdentity,
        scope: OccurrenceScope<'_>,
    ) -> Vec<Occurrence> {
        let SymbolIdentity::Declaration { path, name_range } = identity else {
            return Vec::new();
        };
        if declaring.tree.package.is_none() {
            return Vec::new();
        }
        let name = token_text(declaring.document.text(), *name_range).to_string();
        let files = self.graph.static_packages().files_of(&declaring.path);
        if files.len() < 2 {
            return Vec::new();
        }
        let mut out = Vec::new();
        for candidate in files {
            if path_key(&candidate) == path_key(path) || !Self::scope_admits(scope, &candidate) {
                continue;
            }
            let Some(text) = self.snapshot.text_for_path(&candidate) else {
                continue;
            };
            if !text.contains(name.as_str()) {
                continue;
            }
            let Some(file) = self.graph.load(&candidate) else {
                continue;
            };
            let tokens = self.tokens(&file);
            for (index, token) in tokens.iter().enumerate() {
                if token.kind != TokenKind::Ident
                    || token_text(file.document.text(), token.range) != name
                    || in_package_header(&file, token.range)
                    || clause_owns_token(&file, token.range)
                {
                    continue;
                }
                let Some(target) =
                    self.token_target(&file, &tokens, index, &name, token.range.start())
                else {
                    continue;
                };
                if matches!(target, AnchorTarget::Imported { .. })
                    || !self.matches_identity(&target, identity)
                {
                    continue;
                }
                out.push(Occurrence {
                    uri: file.uri.clone(),
                    range: token.range,
                    role: Role::Use,
                    renamable: true,
                    text: name.clone(),
                    edit: super::EditShape::Plain,
                });
            }
        }
        out
    }
}

/// Whether an import or export clause owns `range`: those tokens are spelled
/// by the clause tables, which carry their own roles, so the bare-name package
/// scan must not classify them a second time.
fn clause_owns_token(file: &LoadedModule, range: TextRange) -> bool {
    file.tree.imports.iter().any(|binding| {
        binding.binding_range.contains_range(range)
            || binding.imported_name_range().contains_range(range)
    }) || file.tree.exports.iter().any(|entry| {
        entry.exported_range.contains_range(range)
            || entry
                .local_name_range
                .is_some_and(|local| local.contains_range(range))
    })
}
