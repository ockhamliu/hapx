//! Document highlight (`textDocument/documentHighlight`, LSP 3.17) over the
//! shared navigation core (design §15 M3).
//!
//! The identifier under the caret resolves through [`Navigation`] — the same
//! anchor and occurrence set `definition`, `references`, and `rename`
//! consume — and the answer is that occurrence set restricted to the anchor's
//! own document. Cross-file occurrences are dropped, so the feature keeps the
//! same in-file boundary the other navigation features document.
//!
//! Kinds have two sources. The occurrence's role decides the positions
//! navigation already knows to be declarations — the declaration itself, the
//! binding (and imported-name) tokens of an import clause, re-export
//! specifiers — and those are `Write`. Every other occurrence (`Role::Use`)
//! takes its kind from the **crate's one syntax-role classifier**,
//! [`crate::analysis::syntax_role`]: a declaration or a write is
//! `Write`, a read or a member access is `Read`, and a position the classifier
//! cannot decide is `Text`, never a guessed `Read`.
//!
//! This module owns no declaration-versus-read rule of its own any more. The
//! classifier used to live here as `classify_path`, and converged its flat-run
//! readers with the unused-import rule's: an ArkUI leading-dot tolerance
//! argument (`{ .width(T) }`), an ArkUI component attribute argument
//! (`.width(T)`) and an enum member's initializer (`enum E { A = T }`) are
//! reads the diagnostic already proved and this feature used to answer `Text`
//! for because it had no arm; they are `Read` now. The `Text` kind is the
//! feature's own policy for [`SyntaxRole::Undecidable`] — a label reference, an
//! export alias, a keyword, a token the CST does not carry — and it stays.
//!
//! An object literal's member roles come from its member nodes: a
//! `PropertyAssignment`'s key is a declaration (and is not in any lexical
//! occurrence set at all — see below), its value is a child expression node
//! classified on its own; a `ShorthandPropertyAssignment`'s key is a read,
//! because the same token is both the property name and a use of the binding it
//! names; a method is a `FunctionDeclaration` whose name is a declaration and
//! whose body is real statements; and a computed key or a bodyless child
//! component is an ordinary expression node, classified like any other.
//!
//! An object literal's **property name** (`{ key: … }`) is not in the set at
//! all, so it never becomes a `Text` highlight of a same-named binding: the name
//! reads nothing — the reference gives it a property symbol of its own — and the
//! property-name rule excludes it from every lexical occurrence set
//! (`R0-MEMBER-OCCURRENCE-SCOPE`).
//!
//! The query is pure (design §10.1): it parses the snapshot's document text,
//! never reads a file, never sends a message, and holds no LSP state. A
//! caret on trivia, a keyword, a literal, or any other non-binding position,
//! a closed document, an out-of-range position, an unresolvable identifier,
//! and damaged text all answer an empty array (or bounded, deterministic
//! highlights) without panicking.

use super::caret::byte_range;
use super::lsp_projection::to_lsp_range;
use super::navigation::{OccurrenceScope, Role};
use super::request::RequestContext;
use crate::analysis::namespace::NamespaceIndex;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::syntax_role::{SyntaxRole, role_at};
use crate::syntax::green::GreenNode;
use crate::text::{TextPosition, TextRange};

/// The three LSP highlight kinds, aliased to the protocol constants.
type HighlightKind = lsp_types::DocumentHighlightKind;

/// `textDocument/documentHighlight` for `uri`: every occurrence of the
/// symbol at `position` inside `uri` only, in ascending range order, each
/// tagged with its use/definition kind. Empty when the position does not
/// resolve, the document is not open, or nothing highlights.
pub fn document_highlight(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> Vec<lsp_types::DocumentHighlight> {
    // One request context: the anchor and the occurrence set come from the same
    // navigation core, whose single module graph this request owns.
    let context = RequestContext::new(snapshot);
    let navigation = context.navigation();
    let Some(anchor) = navigation.anchor(uri, position) else {
        return Vec::new();
    };
    let Some(document) = snapshot.document(uri) else {
        return Vec::new();
    };
    let index = document.line_index();
    // The snapshot's parse entry point: the same parse the other document
    // queries of this file use, shared across requests by the host's cache.
    // A file with no parse config or no text refuses here, exactly where the
    // per-file config lookup used to.
    let Some(parsed) = snapshot.parse_uri(uri) else {
        return Vec::new();
    };

    // The classifier's own type/value input, over the very tree the
    // occurrences are classified in: one linear pass per request, no provider
    // read (the tree is the snapshot's query parse).
    let namespaces = NamespaceIndex::build(&parsed.output.green);
    let mut highlights: Vec<(TextPosition, lsp_types::DocumentHighlight)> = Vec::new();
    // The occurrence query is scoped **before** it collects anything: its
    // only candidate document is this one, so no other document's occurrences are
    // ever enumerated, loaded or dropped here. The anchor's identity is still
    // resolved across files inside the core — an import binding, a re-export
    // chain, an SDK ambient declaration — because a use in this document is only
    // an occurrence once the two are one symbol.
    for occurrence in
        navigation.occurrences_in(&anchor, true, OccurrenceScope::Document(&anchor.file.path))
    {
        // The occurrence is in the navigation core's own coordinates and the
        // core proved it belongs to this document, so the round trip through the
        // line index is the identity — it is kept because `caret::byte_range` is
        // the layer's span rule for a request range, and it is what rejects an
        // occurrence without a token span (the declaration side of an anonymous
        // `export default`, a whole-module target): those name no identifier
        // position to highlight.
        let projected = to_lsp_range(document, occurrence.range);
        let Some(range) = byte_range(index, document.text(), projected) else {
            continue;
        };
        let kind = match occurrence.role {
            Role::Declaration | Role::ImportSpecifier => HighlightKind::WRITE,
            Role::Use => highlight_kind(classify(&parsed.output.green, &namespaces, range)),
        };
        highlights.push((
            range.start(),
            lsp_types::DocumentHighlight {
                range: to_lsp_range(document, range),
                kind: Some(kind),
            },
        ));
    }
    // Deterministic, ascending order; the occurrence set is already unique,
    // and the dedup keeps that guarantee when two roles name one token.
    highlights.sort_by_key(|(start, _)| *start);
    highlights.dedup_by(|(start, _), (previous, _)| start == previous);
    highlights.into_iter().map(|(_, item)| item).collect()
}

/// The syntax role of the use token at `target`, read from the crate's one
/// classifier.
///
/// The highlight owns no declaration-versus-read rule of its own: it maps the
/// shared answer ([`highlight_kind`]), and its only policy is the `Text` kind
/// for a position the classifier cannot decide — never a guessed `Read`. The
/// semantic-token classifier (`features::semantic_tokens`) asks the same fact
/// directly, so neither feature can disagree about which tokens read a binding.
fn classify(root: &GreenNode, namespaces: &NamespaceIndex, target: TextRange) -> SyntaxRole {
    role_at(root, namespaces, target)
}

/// The protocol kind of a syntax role.
///
/// A declaration and a write are both *writes* to the document highlight (the
/// declaration writes the name into its scope, an assignment writes the
/// binding); a read and a member access are both *reads* (a member access reads
/// the qualifier's surface); an undecided position is `Text`.
fn highlight_kind(role: SyntaxRole) -> HighlightKind {
    match role {
        SyntaxRole::Declaration | SyntaxRole::Write => HighlightKind::WRITE,
        SyntaxRole::Reference | SyntaxRole::Member => HighlightKind::READ,
        SyntaxRole::Undecidable => HighlightKind::TEXT,
    }
}
