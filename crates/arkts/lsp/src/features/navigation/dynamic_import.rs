//! The **dynamic-import** axis: an expression-position `import('…')` and the
//! module it names.
//!
//! A caret inside the specifier literal of `import('./lib')` names that
//! module, so `textDocument/definition` has to answer the target file. The
//! question is not the caret's lexical question — the token under the caret is
//! a string, and [`caret_identifier`](crate::features::resolver::caret_identifier)
//! reads identifier tokens only — so it is asked **beside** the caret rules
//! rather than inside them ([`Navigation::dynamic_import_anchor`]), and the
//! answer is an ordinary [`AnchorTarget`], which means the occurrence scan,
//! `definition_locations` and the rename gate all treat it as the local anchor
//! it is. Nothing here is a second navigation rule: this module only *locates*
//! the edge and hands its target to the one anchor vocabulary.
//!
//! The caret's answer is the resolved **module**, not the specifier string:
//! `definition` selects the target module's complete top-level source span,
//! and the anchor's identifier is the literal token itself — so a caret on the
//! specifier never answers a range in the importing file.
//!
//! # Why the caret is read as an offset
//!
//! The edge is found by span containment — the caret's byte offset inside the
//! specifier literal's own range — so no token has to be an identifier and the
//! UTF-16 conversion is the document's, exactly as for every other caret.
//! The module's edges come from the **shared extractor**
//! ([`ModuleGraph::dynamic_imports_of`]) over the **same** request graph, so
//! the caret and the occurrence scan cannot disagree about which module a
//! dynamic import names.
//!
//! # Fail closed
//!
//! Only an edge the resolver *established*
//! ([`DynamicImportResolution::Resolved`]) answers an anchor. A non-literal
//! argument, an established absence and a resolution the ladder could not
//! finish all answer `None` — the caret then falls through to the historical
//! rules, which is what keeps the answer honest: no target is ever guessed.
//!
//! Depends on: [`model`](super::model), [`tokens`](super::tokens).

use super::{Anchor, AnchorTarget, DefinitionCardinality, Navigation};
use crate::analysis::module_graph::{DynamicImportEdge, DynamicImportResolution, LoadedModule};
use crate::syntax::tree::strip_quotes_unconditional;
use crate::text::{TextPosition, TextRange};
use std::path::PathBuf;
use std::sync::Arc;

/// What a caret names when it is inside a module specifier.
///
/// The three answers stay distinct so a specifier the resolver cannot establish
/// never falls through to a same-named identifier.
pub(crate) enum ModuleSpecifierTarget {
    /// The caret is not inside an import, export-from, or dynamic-import
    /// specifier.
    NotASpecifier,
    /// The specifier resolved to this loaded module.
    Resolved {
        module: Arc<LoadedModule>,
        range: TextRange,
    },
    /// The caret is inside a specifier, but its target was not established.
    Unresolved,
}

impl Navigation<'_> {
    /// The module selected by the specifier under `position`.
    ///
    /// Static import/re-export clauses and expression-position dynamic imports
    /// use the same tri-state answer. A syntactically recognized specifier with
    /// no loadable target is [`ModuleSpecifierTarget::Unresolved`], so callers
    /// cannot reinterpret its spelling as a symbol.
    pub(crate) fn module_specifier_target(
        &self,
        uri: &str,
        position: lsp_types::Position,
    ) -> ModuleSpecifierTarget {
        let Some(file) = self.graph().load_uri(uri) else {
            return ModuleSpecifierTarget::NotASpecifier;
        };
        let offset = super::tokens::caret_offset(&file.document, position);
        if self
            .graph()
            .dynamic_imports_of(&file.path)
            .is_some_and(|edges| edges.iter().any(|edge| inside(edge, offset)))
        {
            return self
                .dynamic_import_target(&file, offset)
                .and_then(|path| self.graph().load(&path))
                .map_or(ModuleSpecifierTarget::Unresolved, |module| {
                    ModuleSpecifierTarget::Resolved {
                        range: module_target_range(&module),
                        module,
                    }
                });
        }
        let Some((specifier, at)) = module_specifier(&file, offset) else {
            return ModuleSpecifierTarget::NotASpecifier;
        };
        self.graph()
            .static_package_folder(&file, specifier)
            .and_then(|children| children.first().cloned())
            .or_else(|| self.graph().resolve_specifier(&file, specifier, at))
            .and_then(|path| self.graph().load(&path))
            .map_or(ModuleSpecifierTarget::Unresolved, |module| {
                ModuleSpecifierTarget::Resolved {
                    range: module_target_range(&module),
                    module,
                }
            })
    }

    /// The [`Anchor`] a caret **inside the specifier literal** of an
    /// expression-position dynamic import names, or `None` for every other
    /// position.
    ///
    /// The edge whose literal range contains the caret wins; it answers an
    /// anchor on the resolved target when the resolver established one, and
    /// `None` otherwise (fail closed). The literal is found from the edge
    /// record's own span, so a position in the `import` keyword, in the
    /// parentheses, or on a non-literal argument answers `None` and keeps the
    /// historical rules.
    ///
    /// The anchor's **identifier** is the literal token itself — a span plus
    /// the source text it spells, which is the crate's identifier vocabulary
    /// and not a second one — so the rename gate, the protocol projection and
    /// the occurrence roles all read the same shape they read everywhere else.
    /// Its **target** is the target module's first top-level declaration, so
    /// `definition` lands inside the module the specifier names.
    pub(super) fn dynamic_import_anchor(
        &self,
        file: &Arc<crate::analysis::module_graph::LoadedModule>,
        offset: TextPosition,
    ) -> Option<Anchor> {
        // The target reader is the one place the edge is located and its
        // verdict read, so the caret and the rename gate cannot disagree about
        // which position is a dynamic-import specifier.
        let path = self.dynamic_import_target(file, offset)?;
        let literal = self.dynamic_import_literal(file, offset)?;
        Some(Anchor {
            file: file.clone(),
            identifier: crate::features::resolver::Identifier {
                text: strip_quotes_unconditional(super::tokens::token_text(
                    file.document.text(),
                    literal,
                ))
                .to_string(),
                range: literal,
            },
            target: AnchorTarget::Local {
                name_range: module_declaration_range(self, &path)?,
                path,
            },
            definition_cardinality: DefinitionCardinality::Group,
            union_members: Vec::new(),
        })
    }

    /// The specifier literal's own span for the caret at `offset`, when the
    /// caret sits inside a dynamic import's literal (right boundary included).
    fn dynamic_import_literal(
        &self,
        file: &Arc<crate::analysis::module_graph::LoadedModule>,
        offset: TextPosition,
    ) -> Option<TextRange> {
        let edges = self.graph().dynamic_imports_of(&file.path)?;
        edges
            .iter()
            .find(|edge| inside(edge, offset))
            .and_then(|edge| edge.specifier_range)
    }

    /// The target module a caret inside a dynamic-import specifier literal
    /// names, when the resolver **established** one.
    ///
    /// This is the one reader behind both the caret's anchor and the rename
    /// gate's refusal ([`Self::dynamic_import_is_no_rename_target`]), so a
    /// caret and the rename answer cannot disagree about which position is a
    /// dynamic-import specifier.
    pub(super) fn dynamic_import_target(
        &self,
        file: &Arc<crate::analysis::module_graph::LoadedModule>,
        offset: TextPosition,
    ) -> Option<PathBuf> {
        let edges = self.graph().dynamic_imports_of(&file.path)?;
        let edge = edges.iter().find(|edge| inside(edge, offset))?;
        match edge.resolution {
            DynamicImportResolution::Resolved(ref path) => Some(path.clone()),
            // A non-literal argument, an established absence, and every
            // resolution the ladder could not finish answer nothing: the caret
            // must not guess a target, and the historical rules decide.
            DynamicImportResolution::NonLiteral
            | DynamicImportResolution::NotFound
            | DynamicImportResolution::Unestablished => None,
        }
    }

    /// Whether the caret sits inside **any** dynamic-import specifier literal,
    /// resolved or not — the predicate the rename gate refuses on.
    ///
    /// The caret names a *module*, and this model has no module symbol to
    /// rename: the answer is a no-op edit on the literal's own range, which
    /// would leave the specifier spelling the old name. Refusing in every
    /// table state (`prepareRename` answers `null`, `rename` answers no edit)
    /// is what keeps the client from advertising a rename that changes
    /// nothing.
    ///
    /// Asked from the **position**, like the qualified-chain refusal beside it
    /// in the rename gate: the question is about the caret, not about an
    /// anchor, so a specifier whose resolution the snapshot cannot establish is
    /// refused exactly like a resolved one.
    pub(crate) fn dynamic_import_refusal_at(
        &self,
        uri: &str,
        position: lsp_types::Position,
    ) -> bool {
        let Some(file) = self.graph().load_uri(uri) else {
            return false;
        };
        let offset = super::tokens::caret_offset(&file.document, position);
        self.dynamic_import_is_no_rename_target(&file, offset)
    }

    /// [`Self::dynamic_import_refusal_at`] for a caller that already holds the
    /// file and the caret's byte offset (the caret entry).
    pub(super) fn dynamic_import_is_no_rename_target(
        &self,
        file: &Arc<crate::analysis::module_graph::LoadedModule>,
        offset: TextPosition,
    ) -> bool {
        self.graph()
            .dynamic_imports_of(&file.path)
            .is_some_and(|edges| edges.iter().any(|edge| inside(edge, offset)))
    }
}

/// The module specifier under `offset`: its quotes-stripped text and the
/// string token's own span (quotes included).
///
/// Recognition comes from the item tree's import and export-from clause
/// records. A string in any other syntax position is not a module specifier.
pub(crate) fn module_specifier(
    file: &LoadedModule,
    offset: TextPosition,
) -> Option<(&str, TextRange)> {
    let imports = file.tree.import_clauses.iter().filter_map(|clause| {
        clause
            .specifier_range
            .map(|range| (clause.specifier.as_str(), range))
    });
    let exports = file.tree.export_clauses.iter().filter_map(|clause| {
        clause
            .specifier_range
            .map(|range| (clause.specifier.as_str(), range))
    });
    imports
        .chain(exports)
        .find(|(_, range)| range.contains(offset))
}

/// The full source span a module target reports.
///
/// The span starts at the first top-level item, skipping file headers and
/// license comments, and runs through the target document's end. This is the
/// DevEco shape the frozen Definition ledger records for module queries.
pub(crate) fn module_target_range(module: &LoadedModule) -> TextRange {
    let text = module.document.text();
    let has_source_items = !module.tree.items.is_empty()
        || !module.tree.import_clauses.is_empty()
        || !module.tree.export_clauses.is_empty();
    let start = if has_source_items {
        first_source_offset(text)
    } else {
        0
    };
    let end = u32::try_from(text.len())
        .map(TextPosition::new)
        .unwrap_or(TextPosition::new(u32::MAX));
    let start = TextPosition::new(
        u32::try_from(start).unwrap_or(u32::try_from(text.len()).unwrap_or(u32::MAX)),
    );
    TextRange::new(start, end.max(start))
}

/// The first byte after the file's leading whitespace and comments.
fn first_source_offset(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut at = usize::from(bytes.starts_with(&[0xef, 0xbb, 0xbf])) * 3;
    while at < bytes.len() {
        if bytes[at].is_ascii_whitespace() {
            at += 1;
            continue;
        }
        if bytes[at..].starts_with(b"//") {
            at = bytes[at..]
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(bytes.len(), |line| at + line + 1);
            continue;
        }
        if bytes[at..].starts_with(b"/*") {
            at = bytes[at + 2..]
                .windows(2)
                .position(|pair| pair == b"*/")
                .map_or(bytes.len(), |close| at + 2 + close + 2);
            continue;
        }
        break;
    }
    at
}

/// Whether `offset` is inside the edge's specifier literal, or exactly at its
/// right boundary (the position a caret takes after typing the closing quote).
///
/// The comparison is a plain range test over the record's own span, so it
/// cannot disagree with the parser about where the literal is.
fn inside(edge: &DynamicImportEdge, offset: TextPosition) -> bool {
    let Some(range) = edge.specifier_range else {
        return false;
    };
    range.start() <= offset && offset <= range.end()
}

/// The declaration range a dynamic import's target anchors on: the target
/// module's **first top-level declaration name token**, so the caret answers a
/// location inside the module the specifier names rather than the module's
/// file-level zero range.
///
/// The range is the declaration's **group identity**
/// ([`crate::analysis::scope::canonical_identity`]), the same coordinate every
/// other cross-file answer uses, so `definition` lands on a declaration token
/// and an occurrence comparison cannot key a different span. A target module
/// with no top-level declaration has no such token: it answers `None` rather
/// than a fabricated range, and the caret keeps the historical rules.
fn module_declaration_range(
    navigation: &Navigation<'_>,
    path: &std::path::Path,
) -> Option<TextRange> {
    let module = navigation.graph().load(path)?;
    let item = module.tree.items.first()?;
    Some(crate::analysis::scope::canonical_identity(
        &module.scope,
        item.name_range,
    ))
}
