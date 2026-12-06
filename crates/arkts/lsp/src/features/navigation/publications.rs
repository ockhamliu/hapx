//! The **publication** axis: which export rows of a file forward to a
//! declaration, and which of those rows publish one particular import binding
//! (`R0-EXPORT-ALIAS-LOCAL-NAME`, ).
//!
//! Two enumerations of the occurrence scan have to stay paired: the export loop
//! of [`Navigation::declaration_occurrences`] owns the spans an export row
//! publishes for the declaration being renamed, and [`Navigation::binding_uses`]
//! must not enumerate one of those very spans as a private local use.
//! [`Navigation::publications`] is the one projection of `forward_target` both
//! read, so a row one of them skips is a row the other skips too, and
//! [`Navigation::publications_of_binding`] narrows it to the rows publishing one
//! binding for one declaration — by identity on both sides, never by spelling.
//!
//! Extracted from `scan.rs` when 's enumeration pushed that module over the
//! family ceiling: a module, not a raised limit, is what `R2-FEATURE-NAV-SPLIT`
//! mandates, as it did for 's `qualified.rs` and 's `factory.rs`.

use std::sync::Arc;

use super::Navigation;
use crate::analysis::item_tree::{ExportEntry, ExportSource, ImportBinding};
use crate::analysis::module_graph::{LoadedModule, ResolvedDeclaration};

impl<'a> Navigation<'a> {
    /// The export entries of `file` that forward to a declaration: every entry
    /// whose [`forward_target`](crate::analysis::module_graph::ModuleGraph::forward_target)
    /// resolves, paired with that target.
    ///
    /// This is **the** definition of the spans the publication loop of
    /// [`Self::declaration_occurrences`] owns, extracted so the loop and every
    /// reader that has to know which spans it owns can only agree. A row with
    /// no forwarding target — a whole-module namespace binding
    /// (`import * as ns from './lib'; export { ns };`), an unresolvable
    /// specifier — contributes no span to that loop, and a reader that skipped
    /// one would make it vanish from the occurrence set with nobody to add it
    /// back.
    pub(super) fn publications<'f>(
        &self,
        file: &'f Arc<LoadedModule>,
    ) -> Vec<(&'f ExportEntry, ResolvedDeclaration)> {
        file.tree
            .exports
            .iter()
            .filter_map(|entry| {
                self.graph
                    .forward_target(file, entry)
                    .map(|target| (entry, target))
            })
            .collect()
    }

    /// The entries of [`Self::publications`] that publish **this binding** for
    /// **this declaration**: the subset the publication loop reaches for
    /// `binding`, by identity on both sides.
    ///
    /// The target filter is the loop's own (`target.path`/`target.name_range`
    /// against the declaration being renamed) and the source filter is
    /// `ExportSource::Import(id)` naming exactly this binding, so a
    /// neighbouring binding of the same file and a same-named declaration of a
    /// sibling module are both out — identity, not spelling.
    ///
    /// Reading the target back here is what keeps the exclusion in
    /// [`Self::binding_uses`] and the inclusion in
    /// [`Self::declaration_occurrences`] structurally paired: a span this
    /// function drops is a span the export loop never adds, and a span it keeps
    /// is a span the loop rewrites exactly once. That pairing is a repair, not
    /// an optimisation — a projection built from the export table **alone**
    /// skips a row the loop skips too (`import * as ns from './lib';
    /// export { ns };` forwards no declaration), and the token then vanishes
    /// from the occurrence set with no second reader to add it back.
    pub(super) fn publications_of_binding<'f>(
        &self,
        file: &'f Arc<LoadedModule>,
        binding: &ImportBinding,
        resolved: &ResolvedDeclaration,
    ) -> Vec<&'f ExportEntry> {
        self.publications(file)
            .into_iter()
            .filter(|(_, target)| {
                target.path == resolved.path && target.name_range == resolved.name_range
            })
            .filter(|(entry, _)| {
                let ExportSource::Import(id) = entry.source else {
                    return false;
                };
                file.tree.import(id) == Some(binding)
            })
            .map(|(entry, _)| entry)
            .collect()
    }
}
