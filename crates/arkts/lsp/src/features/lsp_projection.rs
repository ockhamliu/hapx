//! The protocol projection edge (`R2-FEATURES-LSP-PROJECTION`): the internal
//! model → `lsp_types` conversions the feature layer answers with.
//!
//! The architecture keeps protocol types at the adapter edge (design §10.1;
//! RA §2.5: no `lsp_types` value outside the IDE boundary), so the conversions
//! the analysis layer used to own live here instead:
//!
//! * [`to_lsp_range`] — byte range → UTF-16 LSP range through the document's
//!   line index (moved from `analysis::diagnostics`);
//! * [`From<Severity>`](lsp_types::DiagnosticSeverity) — the diagnostic
//!   severity of a check-pipeline diagnostic (moved from
//!   `analysis::diagnostics`);
//! * [`From<SymbolKind>`](lsp_types::SymbolKind) — the outline kind of a
//!   binder symbol (moved from `analysis::symbol`).
//!
//! `tests/architecture/layer_guard.rs` pins the boundary: no module of
//! `analysis`/`syntax`/`resolution`/`base_db`/`project` may name `lsp_types`
//! (with one recorded exemption, `analysis/host.rs`). This module is the one
//! place in `features/` that converts a byte offset into a position —
//! [`super::caret`] owns the opposite direction — and that split is what the
//! caret guard records.
//!
//! # The navigation projection (`R2-FEATURE-NAV-SPLIT`, task N3)
//!
//! The navigation family answers in the crate's own coordinates: one
//! [`Occurrence`] is a document URI plus a byte [`TextRange`], and
//! `src/features/navigation/**` names no protocol type at all — it neither
//! builds a `Location` nor stores one (`tests/architecture/layer_guard.rs` pins that).
//! The whole protocol projection of that family is the [`Navigation`] `impl`
//! below:
//!
//! * [`to_lsp_location`] — one occurrence's coordinates as a `Location`;
//! * [`Navigation::occurrence_location`] / [`Navigation::occurrence_locations`]
//!   — one, or a whole set, through the document's own line index;
//! * [`Navigation::definition_locations`] — the anchor's declaration set, the
//!   answer `textDocument/definition` gives (this method used to live in
//!   `navigation/anchor.rs`, where it was the family's only `Location`).
//!
//! The `impl` block sits here rather than in the family because the inherent
//! methods of `Navigation` are the *type's*, not a module's (see the family's
//! module map): what makes this edge the right address is that the block is
//! exactly the projection, and nothing in it decides anything.

use std::path::PathBuf;

use super::navigation::{
    Anchor, DefinitionCardinality, Navigation, Occurrence, module_target_range,
};
use crate::analysis::diagnostics::Severity;
use crate::analysis::symbol::SymbolKind;
use crate::text::{LineIndex, TextRange, document::Document, path_to_uri, uri_to_path};

/// One byte offset as an LSP position through a document's line index.
///
/// The opposite direction from [`super::caret`]; call hierarchy needs it to ask
/// the navigation core about a call-site token it found by scanning a body.
pub(crate) fn to_lsp_position(
    doc: &Document,
    offset: crate::text::TextPosition,
) -> lsp_types::Position {
    doc.line_index().position(doc.text(), offset)
}

/// Byte range to UTF-16 LSP range using a document's line index.
pub fn to_lsp_range(doc: &Document, range: TextRange) -> lsp_types::Range {
    to_lsp_range_in(doc.text(), doc.line_index(), range)
}

/// Byte range to UTF-16 LSP range over a text and its line index.
///
/// This is the projection for a document the caller holds as text plus an
/// index rather than as a [`Document`]: a configuration document (whose text
/// comes from the published inputs and which has no ArkTS document type) and a
/// resource target file (which may be a binary media file with no text at all —
/// an empty text and an empty index project the zero range `(0,0)-(0,0)` a
/// file-name declaration anchors at). Both ends are clamped by
/// [`LineIndex::position`], so no range can panic.
pub(crate) fn to_lsp_range_in(
    text: &str,
    line_index: &LineIndex,
    range: TextRange,
) -> lsp_types::Range {
    lsp_types::Range {
        start: line_index.position(text, range.start()),
        end: line_index.position(text, range.end()),
    }
}

/// One document link before protocol projection: a byte range in a document,
/// and the file the range names.
///
/// This is the shared answer shape of the document-link readers (the source
/// importer, the configuration path/resource reader and the `$r` reader), so
/// each owner decides *what* a link is and this edge only decides how it is
/// spelled on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LinkTarget {
    pub range: TextRange,
    pub target: PathBuf,
}

/// Project link targets into complete `DocumentLink`s over `document`'s text.
///
/// Ranges become UTF-16 through the document's own line index and targets
/// become `file:` URIs, so both coordinates are the document's and no link can
/// borrow another file's index. One occurrence yields one link: exact
/// duplicates collapse and, in source order, a link whose range starts inside
/// the previous kept range is dropped, so two readers that model the same value
/// cannot emit stacked links. A target the URI encoder cannot name is dropped
/// rather than emitting a broken URI.
pub(crate) fn to_document_links(
    document: &Document,
    targets: Vec<LinkTarget>,
) -> Vec<lsp_types::DocumentLink> {
    let mut targets = targets;
    targets.sort_by(|left, right| {
        left.range
            .start()
            .cmp(&right.range.start())
            .then(left.range.end().cmp(&right.range.end()))
            .then_with(|| left.target.cmp(&right.target))
    });
    targets.dedup_by(|left, right| left.range == right.range && left.target == right.target);
    let mut links = Vec::with_capacity(targets.len());
    let mut previous_end = None;
    for target in targets {
        if previous_end.is_some_and(|end| target.range.start() < end) {
            continue;
        }
        let Ok(uri) = path_to_uri(&target.target).parse() else {
            continue;
        };
        links.push(lsp_types::DocumentLink {
            range: to_lsp_range(document, target.range),
            target: Some(uri),
            tooltip: None,
            data: None,
        });
        previous_end = Some(target.range.end());
    }
    links
}

/// One internal occurrence coordinate as the protocol's location: the
/// document's URI and the byte range the navigation family answers in become
/// the `Location` a request answers with.
///
/// The range is projected through `doc`'s own line index, so the document must
/// be the occurrence's own — the one
/// [`Navigation::occurrence_location`] loads by the occurrence's URI.
pub(crate) fn to_lsp_location(doc: &Document, uri: &str, range: TextRange) -> lsp_types::Location {
    lsp_types::Location {
        uri: uri.parse().expect("snapshot URIs are valid"),
        range: to_lsp_range(doc, range),
    }
}

impl<'a> Navigation<'a> {
    /// One navigation occurrence as a protocol location.
    ///
    /// The document is loaded from the same module graph the occurrence was
    /// collected over, so the load is a memo hit for every occurrence the scan
    /// produced (it produced them by reading that file's tokens) and the line
    /// index that projects the range is the one the range was measured in.
    pub(crate) fn occurrence_location(&self, occurrence: &Occurrence) -> lsp_types::Location {
        let file = self
            .graph()
            .load_uri(&occurrence.uri)
            .expect("occurrence documents stay loaded");
        to_lsp_location(&file.document, &occurrence.uri, occurrence.range)
    }

    /// A whole navigation occurrence set as protocol locations, in the order
    /// the set was collected in.
    pub(crate) fn occurrence_locations(
        &self,
        occurrences: &[Occurrence],
    ) -> Vec<lsp_types::Location> {
        occurrences
            .iter()
            .map(|occurrence| self.occurrence_location(occurrence))
            .collect()
    }

    /// Every declaration location of an anchor's symbol, in declaration
    /// order: one location per declaration of a merged declaration group (a
    /// same-scope `function` overload group's signatures and implementation),
    /// and exactly one for a symbol that stands alone. The first location is
    /// the declaration the pre-`R0` single-location `definition` answered.
    ///
    /// The set comes from [`Navigation::declarations`] — the declaration role of
    /// the same occurrence collection `references` and `rename` consume, walked
    /// by the same group rule — so it can never disagree with them. An
    /// unresolvable import binding contributes its binding token (the in-file
    /// declaration anchor), and a position with no identity contributes nothing.
    ///
    /// It is answered by the **declaration-set query** rather than by collecting
    /// every occurrence and filtering the declaration role out of it: the
    /// answer is the same set, and a declaration-only jump no longer pays for a
    /// project-wide use-site scan whose result this line would discard.
    pub(crate) fn definition_locations(&self, anchor: &Anchor) -> Vec<lsp_types::Location> {
        if let Some(module) = self.definition_module_target(anchor) {
            return vec![to_lsp_location(
                &module.document,
                &module.uri,
                module_target_range(&module),
            )];
        }
        if anchor.definition_cardinality == DefinitionCardinality::Identity
            && let super::navigation::AnchorTarget::Local { path, name_range } = &anchor.target
            && let Some(file) = self.graph().load(path.as_path())
        {
            return vec![to_lsp_location(&file.document, &file.uri, *name_range)];
        }
        let mut declarations: Vec<Occurrence> = self.definition_declarations(anchor);
        // A function-valued member answers the anonymous function rather than
        // the property name (see [`Navigation::member_function_value_span`]);
        // the occurrence keeps the name range for references and rename.
        for occurrence in &mut declarations {
            let Some(path) = uri_to_path(&occurrence.uri) else {
                continue;
            };
            if let Some(range) = self.member_function_value_span(&path, occurrence.range) {
                occurrence.range = range;
            }
        }
        self.occurrence_locations(&declarations)
    }
}

impl From<Severity> for lsp_types::DiagnosticSeverity {
    fn from(severity: Severity) -> Self {
        match severity {
            Severity::Error => lsp_types::DiagnosticSeverity::ERROR,
            Severity::Warning => lsp_types::DiagnosticSeverity::WARNING,
            Severity::Information => lsp_types::DiagnosticSeverity::INFORMATION,
            Severity::Hint => lsp_types::DiagnosticSeverity::HINT,
        }
    }
}

/// The protocol kind of a resolved surface declaration.
///
/// The item-kind → symbol-kind table is the binder's one mapping
/// ([`crate::analysis::scope::symbol_kind_for_item`]); this helper only lifts
/// it to the protocol type, so type-hierarchy items, outline symbols and
/// completion kinds cannot disagree about what a declaration is.
pub(crate) fn symbol_kind_for_surface_decl(
    declaration: &crate::analysis::sdk_surface::SurfaceDecl,
) -> Option<lsp_types::SymbolKind> {
    crate::analysis::scope::symbol_kind_for_item(&declaration.kind).map(lsp_types::SymbolKind::from)
}

impl From<SymbolKind> for lsp_types::SymbolKind {
    fn from(kind: SymbolKind) -> Self {
        match kind {
            SymbolKind::Function => lsp_types::SymbolKind::FUNCTION,
            SymbolKind::Class => lsp_types::SymbolKind::CLASS,
            SymbolKind::Struct => lsp_types::SymbolKind::CLASS,
            SymbolKind::Interface => lsp_types::SymbolKind::INTERFACE,
            SymbolKind::Annotation => lsp_types::SymbolKind::INTERFACE,
            SymbolKind::Enum => lsp_types::SymbolKind::ENUM,
            SymbolKind::EnumMember => lsp_types::SymbolKind::ENUM_MEMBER,
            SymbolKind::Field => lsp_types::SymbolKind::FIELD,
            SymbolKind::Const => lsp_types::SymbolKind::CONSTANT,
            SymbolKind::Let | SymbolKind::Var => lsp_types::SymbolKind::VARIABLE,
            SymbolKind::TypeAlias => lsp_types::SymbolKind::TYPE_PARAMETER,
            SymbolKind::Namespace | SymbolKind::Module => lsp_types::SymbolKind::NAMESPACE,
            SymbolKind::Import => lsp_types::SymbolKind::NAMESPACE,
            SymbolKind::Parameter => lsp_types::SymbolKind::VARIABLE,
            SymbolKind::TypeParameter => lsp_types::SymbolKind::TYPE_PARAMETER,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The projection is the one place a byte offset becomes a position, and it
    /// counts UTF-16 code units, not bytes.
    #[test]
    fn a_byte_range_projects_to_utf16_positions() {
        let doc = Document::new(
            "file:///workspace/a.ets",
            1,
            "let \u{1f980} = 1;\nlet b = 2;",
        );
        let emoji = byte_range_of(&doc, "\u{1f980}");
        let range = to_lsp_range(&doc, emoji);
        assert_eq!((range.start.line, range.start.character), (0, 4));
        assert_eq!(
            (range.end.line, range.end.character),
            (0, 6),
            "the crab is two UTF-16 code units wide"
        );
        let second = to_lsp_range(
            &doc,
            crate::text::TextRange::new(18u32.into(), 19u32.into()),
        );
        assert_eq!((second.start.line, second.start.character), (1, 4));
        assert_eq!((second.end.line, second.end.character), (1, 5));
    }

    /// The kind projection keeps every internal kind on the protocol kind the
    /// document-symbol outline has always reported.
    #[test]
    fn symbol_kinds_project_to_the_recorded_protocol_kinds() {
        let projected = [
            (SymbolKind::Function, lsp_types::SymbolKind::FUNCTION),
            (SymbolKind::Class, lsp_types::SymbolKind::CLASS),
            (SymbolKind::Struct, lsp_types::SymbolKind::CLASS),
            (SymbolKind::Interface, lsp_types::SymbolKind::INTERFACE),
            (SymbolKind::Annotation, lsp_types::SymbolKind::INTERFACE),
            (SymbolKind::Enum, lsp_types::SymbolKind::ENUM),
            (SymbolKind::EnumMember, lsp_types::SymbolKind::ENUM_MEMBER),
            (SymbolKind::Field, lsp_types::SymbolKind::FIELD),
            (SymbolKind::Const, lsp_types::SymbolKind::CONSTANT),
            (SymbolKind::Let, lsp_types::SymbolKind::VARIABLE),
            (SymbolKind::Var, lsp_types::SymbolKind::VARIABLE),
            (SymbolKind::TypeAlias, lsp_types::SymbolKind::TYPE_PARAMETER),
            (SymbolKind::Namespace, lsp_types::SymbolKind::NAMESPACE),
            (SymbolKind::Module, lsp_types::SymbolKind::NAMESPACE),
            (SymbolKind::Import, lsp_types::SymbolKind::NAMESPACE),
            (SymbolKind::Parameter, lsp_types::SymbolKind::VARIABLE),
            (
                SymbolKind::TypeParameter,
                lsp_types::SymbolKind::TYPE_PARAMETER,
            ),
        ];
        for (internal, protocol) in projected {
            assert_eq!(lsp_types::SymbolKind::from(internal), protocol);
        }
    }

    /// The severity projection keeps every pipeline severity on its protocol
    /// severity.
    #[test]
    fn severities_project_to_the_recorded_protocol_severities() {
        assert_eq!(
            lsp_types::DiagnosticSeverity::from(Severity::Error),
            lsp_types::DiagnosticSeverity::ERROR
        );
        assert_eq!(
            lsp_types::DiagnosticSeverity::from(Severity::Warning),
            lsp_types::DiagnosticSeverity::WARNING
        );
        assert_eq!(
            lsp_types::DiagnosticSeverity::from(Severity::Information),
            lsp_types::DiagnosticSeverity::INFORMATION
        );
        assert_eq!(
            lsp_types::DiagnosticSeverity::from(Severity::Hint),
            lsp_types::DiagnosticSeverity::HINT
        );
    }

    /// One occurrence yields one link: exact duplicates collapse, a link that
    /// starts inside the previous kept range is dropped in source order, and
    /// adjacent ranges are both kept. Ranges are UTF-16 through the document's
    /// own line index.
    #[test]
    fn document_links_are_deduplicated_and_project_utf16_ranges() {
        let doc = Document::from_lsp(
            "file:///p/a.ets".to_string(),
            "ets",
            1,
            "// ünïcode import { x } from './x';\n",
        );
        let path = |name: &str| std::path::PathBuf::from(name);
        let duplicate = LinkTarget {
            range: byte_range_of(&doc, "./x"),
            target: path("/p/x.ets"),
        };
        let links = to_document_links(
            &doc,
            vec![
                duplicate.clone(),
                duplicate,
                // Overlaps the kept `./x` range and must be dropped.
                LinkTarget {
                    range: byte_range_of(&doc, "x'"),
                    target: path("/p/other.ets"),
                },
                // Adjacent to no other kept range: kept.
                LinkTarget {
                    range: byte_range_of(&doc, "import"),
                    target: path("/p/import.ets"),
                },
            ],
        );
        assert_eq!(links.len(), 2, "{links:?}");
        assert_eq!(links[0].range.start.line, 0);
        assert_eq!(
            links[0].range.start.character as usize,
            "// ünïcode ".encode_utf16().count(),
            "the range is the document's UTF-16 coordinate, not its byte offset"
        );
        assert_eq!(
            links[0].target.as_ref().map(|uri| uri.as_str()),
            Some("file:///p/import.ets")
        );
        assert_eq!(
            links[1].target.as_ref().map(|uri| uri.as_str()),
            Some("file:///p/x.ets")
        );
    }

    fn byte_range_of(doc: &Document, needle: &str) -> TextRange {
        let start = doc.text().find(needle).expect("needle in text") as u32;
        TextRange::new(start.into(), (start + needle.len() as u32).into())
    }
}
