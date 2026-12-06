//! The **named re-export clause** axis: what a caret on the clause's own
//! tokens names.
//!
//! `export { X as ns } from './lib'` republishes `lib`'s declaration `X` under
//! the name `ns`, so the clause's imported-name token (`X`) and its
//! exported-alias token (`ns`) are both spellings of that declaration. The
//! declaration side already rewrites both, together with every importer of the
//! alias (, [`Navigation::declaration_occurrences`]); this module is the
//! **caret** half. It classifies a position as one of those tokens, resolves the
//! declaration the clause forwards to through
//! [`ModuleGraph::forward_target`](crate::analysis::module_graph::ModuleGraph::forward_target)
//! — the same reader the occurrence enumeration uses, so the caret's rename set
//! is by construction the declaration's — and, when the forward is not one the
//! declaration-side enumeration can faithfully cover, answers the shape-level
//! refusal the rename reports instead of the silent `None` the caret used to
//! give (or, worse, an edit set short of the tree it claims to rename).
//!
//! # Why a forward must be **enumerable**, not merely resolvable
//!
//! A clause token may only anchor when the declaration it forwards to is one the
//! declaration-side occurrence set covers in full. Two forwards resolve but are
//! not faithfully enumerable, and anchoring them would be the silent partial
//! edit the fail-closed rename rule forbids — a `WorkspaceEdit` that looks successful while
//! leaving the tree inconsistent:
//!
//! * **a whole module** ([`ReExportRefusal::WholeModule`]) — `mid` publishes
//!   `export * as ns from './other'` and `barrel` re-exports that name. The
//!   forward resolves to the module itself (an empty `name_range`), but the
//!   module-target identity's occurrence set cannot see the `export * as ns`
//!   alias publication: [`ModuleGraph::forward_target`] answers `None` for
//!   [`ExportSource::Star`], so the declaration-side publication loop never
//!   reaches `mid`'s alias token. Rewriting `barrel` and its importers while
//!   `mid` keeps publishing `ns` breaks the tree.
//!
//! The refusal is deliberate and confined to the shape, not of the file table: no preload makes
//! the enumeration faithful, exactly as the unresolvable forward is refused.
//!
//! # The boundary is the fixed conclusion, not a missing enumeration
//!
//! The other candidate was to anchor the clause token on the module-target
//! identity and enumerate the publishing `export * as ns` row beside it. That
//! identity cannot carry the set, because it is **the module** and not the
//! published name: `import * as ns` and `import * as other_ns` in two files —
//! and every module's own `export * as <name> from './other'` — all resolve to
//! the same `{ path: other, name_range: empty }`, while those are distinct
//! symbols, which is exactly why [`Navigation::rename_mode`] confines the
//! module-target rename to the caret file's own local alias. A cross-file set
//! built on that identity would rewrite unrelated aliases of the same module;
//! giving the publishing row an identity of its own would need a second reader
//! beside [`ModuleGraph::forward_target`] — which must keep answering the
//! module for 's member reads — plus a name-keyed importer walk. The shape
//! therefore keeps the readable refusal, the published star alias is not a
//! rename anchor either, and the boundary is declared as a product capability
//! boundary (`docs/arkts-lsp.md`). Its pins live beside 's in
//! `tests/features/rename_closure.rs`.
//!
//! The classification is deliberately confined to [`ExportSource::ReExport`]:
//!
//! * the module-target clause (`export * as ns from './lib'`, ) publishes a
//!   whole module rather than a declaration and keeps its own semantics;
//! * the local clause (`export { x as y }`) names this file's own declaration,
//!   which the lexical rules already own;
//! * the import-forwarded clause (`import { X } from './lib'; export { X as ns
//!   };`) is left out: its alias token overlaps the local-alias refusal
//!   ([`Navigation::rename_refuses_exported_local_alias`]'s territory), and the
//!   issue scope is the named `ReExport` clause.
//!
//! Depends on: [`tokens`](super::tokens).

use super::{
    Navigation,
    tokens::{rendered_location, token_index_at},
};
use crate::analysis::item_tree::ExportSource;
use crate::analysis::module_graph::LoadedModule;
use crate::features::resolver::caret_identifier;
use crate::text::{TextPosition, TextRange};
use std::path::PathBuf;

/// What a caret on a token of a **named re-export clause**
/// (`export { X as ns } from './lib'`) names.
pub(super) enum ReExportCaret {
    /// The declaration the clause forwards to: the caret's target, and the very
    /// declaration the declaration-side rename anchors.
    Forwarded {
        path: PathBuf,
        name_range: TextRange,
    },
    /// The clause forwards a whole module (`export * as ns from './lib'` in a
    /// middle barrel). Definition reports that module's complete source span;
    /// rename keeps its existing whole-module refusal.
    Module { path: PathBuf },
    /// The `export * as ns` publication token itself. Definition names the
    /// module, while rename keeps its historical no-op boundary because the
    /// token is not a spelling of a renameable symbol.
    StarAlias { path: PathBuf },
    /// The clause's own token, whose forward is not one the declaration-side
    /// enumeration can faithfully cover. The anchor stays unresolved and the
    /// refusal is read from the position
    /// ([`Navigation::re_export_clause_refusal_at`]), so the rename reports the
    /// shape instead of answering a silent `None` or a partial edit.
    Refused(ReExportRefusal),
    /// The caret is on a token this reader does not own.
    NotClause,
}

/// Why a named re-export clause's own token carries no anchor.
///
/// Each variant is a distinct shape with its own honest message: the point of
/// the refusal is that a reader of the error learns *which* forward could not be
/// covered, not merely that one could not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReExportRefusal {
    /// The forward itself does not resolve: the specifier names no module, or
    /// the imported name is not published by the target.
    Unresolved,
    /// The forward resolves to a **whole module** (`export * as ns from …`
    /// re-exported under a name): the module-target identity's occurrence set
    /// cannot see the `export * as …` alias publication, so anchoring it would
    /// rewrite the clause and its importers while the module that publishes the
    /// alias keeps the old spelling. Widening the enumeration was arbitrated
    /// against — that identity is the module, not the published name (see the
    /// module docs) — so the shape stays a bounded refusal.
    WholeModule,
}

impl<'a> Navigation<'a> {
    /// What the token at `offset` names, when it is one of a **named re-export
    /// clause**'s own tokens: the imported name (`X`), or the exported alias
    /// (`ns`) the clause publishes it under.
    ///
    /// Both tokens name the declaration `forward_target` resolves, so a caret on
    /// either anchors the declaration the rename would rewrite and its rename
    /// set is the declaration's own. A forward the declaration-side enumeration
    /// cannot faithfully cover is [`ReExportCaret::Refused`] rather than a
    /// target (see the module docs); the fixed publication name `default` on the
    /// **exported** side is no symbol spelling and is not classified at all,
    /// because the occurrence scan skips that publication.
    pub(super) fn re_export_caret(
        &self,
        file: &LoadedModule,
        offset: TextPosition,
    ) -> ReExportCaret {
        let entry = file.tree.exports.iter().find(|entry| match &entry.source {
            ExportSource::ReExport { imported_range, .. } => {
                imported_range.contains(offset)
                    || (entry.exported != "default" && entry.exported_range.contains(offset))
            }
            ExportSource::Star { alias_range, .. } => alias_range.contains(offset),
            ExportSource::Local(_)
            | ExportSource::DefaultReference(_)
            | ExportSource::Import(_) => false,
        });
        let Some(entry) = entry else {
            return ReExportCaret::NotClause;
        };
        if let ExportSource::Star { specifier, .. } = &entry.source {
            return self
                .graph
                .resolve_specifier(file, specifier, TextRange::empty(0u32.into()))
                .map_or(
                    ReExportCaret::Refused(ReExportRefusal::Unresolved),
                    |path| ReExportCaret::StarAlias { path },
                );
        }
        match self.graph.forward_target(file, entry) {
            // A whole-module forward (`export * as ns from './other'`
            // re-exported under a name) is not enumerable: the module-target
            // identity has no name token and the `export *` publication is no
            // `ReExport` row, so anchoring it would leave the publishing module
            // behind.
            Some(target) if target.module_target => ReExportCaret::Module { path: target.path },
            Some(target) => ReExportCaret::Forwarded {
                path: target.path,
                name_range: target.name_range,
            },
            None => ReExportCaret::Refused(ReExportRefusal::Unresolved),
        }
    }

    /// The **refusal** a caret on a named re-export clause token carries: the
    /// clause's own token location and the reason, for the message the rename
    /// answers with. `None` for a clause token this reader resolves, and for
    /// every position that is not a clause token.
    ///
    /// Asked from the **position**, like 's qualified-chain refusal, because
    /// the refused token is exactly the one whose anchor answers `None`: the
    /// rename entry points consult this before the caret's `None` could turn the
    /// shape into a silent "nothing to rename here" — or, for the two forwards
    /// that resolve but are not enumerable, before a partial edit could be
    /// advertised as complete.
    pub(crate) fn re_export_clause_refusal_at(
        &self,
        uri: &str,
        position: lsp_types::Position,
    ) -> Option<ReExportClauseRefusal> {
        let file = self.graph.load_uri(uri)?;
        let offset = caret_identifier(&file.document, position)?.range.start();
        let reason = match self.re_export_caret(&file, offset) {
            ReExportCaret::Refused(reason) => reason,
            ReExportCaret::Module { .. } => ReExportRefusal::WholeModule,
            ReExportCaret::Forwarded { .. }
            | ReExportCaret::StarAlias { .. }
            | ReExportCaret::NotClause => return None,
        };
        let tokens = self.tokens(&file);
        let index = token_index_at(&tokens, offset)?;
        Some(ReExportClauseRefusal {
            reason,
            location: rendered_location(&file, tokens[index].range),
        })
    }

    /// The module a named re-export token describes, when the clause publishes
    /// a namespace (`export * as ns ...`) rather than a declaration token.
    pub(crate) fn re_export_module_target_at(
        &self,
        uri: &str,
        position: lsp_types::Position,
    ) -> Option<std::sync::Arc<LoadedModule>> {
        let file = self.graph.load_uri(uri)?;
        let offset = caret_identifier(&file.document, position)?.range.start();
        let path = match self.re_export_caret(&file, offset) {
            ReExportCaret::Module { path } | ReExportCaret::StarAlias { path } => path,
            ReExportCaret::Forwarded { .. }
            | ReExportCaret::Refused(_)
            | ReExportCaret::NotClause => return None,
        };
        self.graph.load(&path)
    }
}

/// A refused named-re-export-clause token: **which** shape was refused, and
/// where the clause token sits. The rename reads both, so its message can name
/// the actual reason and the reader's own position.
pub(crate) struct ReExportClauseRefusal {
    pub(crate) reason: ReExportRefusal,
    /// `uri:line+character` of the clause token (0-based), the rendering the
    /// refusal message quotes.
    pub(crate) location: String,
}

impl ReExportClauseRefusal {
    /// The reason this clause token was refused, for the rename's message.
    pub(crate) fn reason(&self) -> ReExportRefusal {
        self.reason
    }

    /// `uri:line+character` of the clause token, for the rename's message.
    pub(crate) fn location(&self) -> &str {
        &self.location
    }
}
