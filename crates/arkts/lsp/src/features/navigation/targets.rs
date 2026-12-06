//! The shared semantic-target query for `declaration`, `typeDefinition` and
//! `implementation`.
//!
//! One query, three projections: every answer starts from the same caret
//! anchor and the same [`Semantics`] session, and delegates the semantic half
//! to [`crate::analysis::navigation`]. This module owns only the syntax-shape
//! work — which token the caret names, which declaration identity the anchor
//! proved, which export clause spelling sits under the caret — and returns the
//! crate's own [`NavigationTarget`] coordinates. The protocol projection lives
//! in [`crate::features::navigation_targets`], outside the family, because the
//! family never names a protocol type.
//!
//! # The three questions
//!
//! * [`Navigation::declaration_targets`] — an import/export alias spelling is
//!   the declaration the use site means; a local symbol keeps the shared
//!   declaration set `definition` answers.
//! * [`Navigation::type_definition_targets`] — the inference stage's nominal
//!   projection, with the surface's written type as the fallback for positions
//!   inference cannot reach.
//! * [`Navigation::implementation_targets`] — a heritage/member/overload proof
//!   from the snapshot's reverse index.
//!
//! No branch re-reads a module graph or a type fact: the anchor's graph is the
//! request's, and every semantic answer is the analysis query's.
use std::sync::Arc;

use super::model::AnchorTarget;
use super::{Anchor, Navigation};
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::navigation::{self as semantic, NavigationTarget, NavigationTargetKind};
use crate::analysis::semantics::Semantics;
use crate::text::TextRange;

/// One answer from the shared target query: the use-site range the client shows
/// as `originSelectionRange` (with the document it belongs to) and the target
/// set.
pub(crate) struct TargetAnswer {
    pub(crate) origin: Option<(Arc<LoadedModule>, TextRange)>,
    pub(crate) targets: Vec<NavigationTarget>,
    /// A refusal reason: the answer could not be proven complete and the
    /// handler must fail the request instead of returning a short set.
    pub(crate) unavailable: Option<String>,
}

impl TargetAnswer {
    fn empty() -> TargetAnswer {
        TargetAnswer {
            origin: None,
            targets: Vec::new(),
            unavailable: None,
        }
    }

    fn from_anchor(anchor: &Anchor, targets: Vec<NavigationTarget>) -> TargetAnswer {
        TargetAnswer {
            origin: Some((Arc::clone(&anchor.file), anchor.identifier.range)),
            targets,
            unavailable: None,
        }
    }

    fn unavailable(reason: String) -> TargetAnswer {
        TargetAnswer {
            origin: None,
            targets: Vec::new(),
            unavailable: Some(reason),
        }
    }
}

impl<'a> Navigation<'a> {
    /// The shared semantic-target entry: one question, one anchor, one
    /// semantic session. The three protocol handlers differ only in the kind
    /// they name; no handler re-implements a target rule.
    pub(crate) fn navigation_targets(
        &self,
        kind: NavigationTargetKind,
        uri: &str,
        position: lsp_types::Position,
    ) -> TargetAnswer {
        // A cancelled request answers nothing before it reads: the session's
        // cancellation is the request's, and every query below is a read.
        if self.snapshot.cancelled() {
            return TargetAnswer::empty();
        }
        match kind {
            NavigationTargetKind::Declaration => self.declaration_targets(uri, position),
            NavigationTargetKind::TypeDefinition => self.type_definition_targets(uri, position),
            NavigationTargetKind::Implementation => self.implementation_targets(uri, position),
            // `definition` keeps the navigation core's historical answer; the
            // enum variant names the family, not a second implementation.
            NavigationTargetKind::Definition => TargetAnswer::empty(),
        }
    }

    /// `textDocument/declaration`'s target query.
    ///
    /// A caret on a use site of an import binding names the binding's own
    /// declaration spelling — the local alias token, not the publication target
    /// `definition` follows. A named re-export clause is the same shape in
    /// export syntax. Every other caret keeps the navigation core's declaration
    /// set, which is also `definition`'s answer.
    fn declaration_targets(&self, uri: &str, position: lsp_types::Position) -> TargetAnswer {
        let Some(anchor) = self.anchor(uri, position) else {
            return TargetAnswer::empty();
        };
        if let Some(answer) = self.alias_declaration_target(&anchor) {
            return answer;
        }
        let sites = self
            .declarations(&anchor)
            .into_iter()
            .filter_map(|occurrence| {
                let module = self.graph().load_uri(&occurrence.uri)?;
                Some((module.path.clone(), occurrence.range))
            })
            .collect::<Vec<_>>();
        let targets =
            semantic::targets_for_sites(&self.semantics(), sites, Some(anchor.identifier.range))
                .unwrap_or_default();
        TargetAnswer::from_anchor(&anchor, targets)
    }

    /// `textDocument/typeDefinition`'s target query.
    ///
    /// The anchor supplies the declaration under the caret (a type body is its
    /// own type; a value/member is the declaration whose type is asked for),
    /// the offset supplies the inference position, and the analysis query
    /// decides whether the answer is definite. A position with no anchor still
    /// reaches inference: a literal or a call expression has a type even when it
    /// names no symbol.
    fn type_definition_targets(&self, uri: &str, position: lsp_types::Position) -> TargetAnswer {
        // The caret file is published for every answerable source document; no
        // second lookup path is invented.
        let Some(file) = self.graph().load_uri(uri) else {
            return TargetAnswer::empty();
        };
        let offset = super::tokens::caret_offset(&file.document, position);
        let semantics = self.semantics();
        let anchor = self.anchor(uri, position);
        let declared = anchor
            .as_ref()
            .and_then(|anchor| self.anchor_declaration(&semantics, anchor));
        let origin = anchor
            .as_ref()
            .map(|anchor| (Arc::clone(&anchor.file), anchor.identifier.range));
        let targets = semantic::type_definition_targets(
            self.snapshot,
            &semantics,
            &file,
            offset,
            declared.as_ref(),
            origin.as_ref().map(|(_, range)| *range),
        );
        TargetAnswer {
            origin,
            targets,
            unavailable: None,
        }
    }

    /// `textDocument/implementation`'s target query.
    fn implementation_targets(&self, uri: &str, position: lsp_types::Position) -> TargetAnswer {
        let Some(anchor) = self.anchor(uri, position) else {
            return TargetAnswer::empty();
        };
        let semantics = self.semantics();
        let Some(declared) = self.anchor_declaration(&semantics, &anchor) else {
            return TargetAnswer::empty();
        };
        let targets = semantic::implementation_targets(
            self.snapshot,
            &semantics,
            Some(&declared),
            Some(anchor.identifier.range),
        );
        match targets {
            semantic::ImplementationOutcome::Targets(targets) => {
                TargetAnswer::from_anchor(&anchor, targets)
            }
            semantic::ImplementationOutcome::Incomplete(reason) => {
                TargetAnswer::unavailable(reason)
            }
        }
    }

    /// The declaration the anchor proved, resolved through the facade.
    fn anchor_declaration(
        &self,
        semantics: &Semantics<'_, '_>,
        anchor: &Anchor,
    ) -> Option<crate::analysis::sdk_surface::SurfaceDecl> {
        match &anchor.target {
            AnchorTarget::Local { path, name_range } => {
                let module = match path == &anchor.file.path {
                    true => Arc::clone(&anchor.file),
                    false => self.graph().load(path)?,
                };
                semantic::declaration_at(semantics, &module, *name_range)
            }
            AnchorTarget::Imported {
                resolved: Some(resolved),
                ..
            } => semantic::declaration_of(semantics, resolved),
            AnchorTarget::Imported { resolved: None, .. } => None,
        }
    }

    /// The alias spelling that declares the anchored name, when the caret is on
    /// an import binding or a named re-export clause.
    fn alias_declaration_target(&self, anchor: &Anchor) -> Option<TargetAnswer> {
        match &anchor.target {
            AnchorTarget::Imported {
                binding,
                on_imported_name,
                ..
            } => {
                let range = match on_imported_name {
                    true => binding.imported_name_range(),
                    false => binding.binding_range,
                };
                Some(TargetAnswer::from_anchor(
                    anchor,
                    semantic::targets_for_sites(
                        &self.semantics(),
                        [(anchor.file.path.clone(), range)],
                        Some(anchor.identifier.range),
                    )
                    .unwrap_or_default(),
                ))
            }
            AnchorTarget::Local { .. } => {
                let clause = self.export_clause_token(&anchor.file, anchor.identifier.range)?;
                Some(TargetAnswer::from_anchor(
                    anchor,
                    semantic::targets_for_sites(
                        &self.semantics(),
                        [(anchor.file.path.clone(), clause)],
                        Some(anchor.identifier.range),
                    )
                    .unwrap_or_default(),
                ))
            }
        }
    }

    /// The named re-export clause token at `range`, when the caret sits on one.
    fn export_clause_token(&self, file: &Arc<LoadedModule>, range: TextRange) -> Option<TextRange> {
        for clause in &file.tree.export_clauses {
            for name in &clause.names {
                if name.alias_range == Some(range) {
                    return Some(range);
                }
                if name.name_range == range {
                    return Some(range);
                }
            }
            if let Some(alias) = &clause.star_alias
                && (alias.name_range == range || alias.alias_range == Some(range))
            {
                return Some(range);
            }
        }
        None
    }
}
