//! Shared resolution helpers for the navigation features (design §10.1, gap
//! plan §P5).
//!
//! This module is a thin façade over the feature layer's two shared pieces:
//!
//! * the **caret** questions — [`word_at`], [`identifier_at`], the
//!   [`Identifier`] they answer with, and the reserved-word policy
//!   ([`is_reserved_word`]) — are [`super::caret`]'s. That module is the single
//!   entry that turns an LSP position into an offset and the single place that
//!   lexes (see its module doc for the contract and the residuals); the
//!   wrappers here exist for the callers that hold a document and a position
//!   and want nothing else — `rename`'s reserved-word check and `navigation`'s
//!   anchor, neither of which is writable in this batch.
//! * the **binder inputs** — [`bound_scope`] (the module scope the snapshot's
//!   semantic facade answers), [`symbols`] (that scope's symbol tree in source
//!   order), and [`visible_symbols`] (what the scope chain offers at a
//!   position) — stay here: they project a scope for the navigation features,
//!   which is not caret work. The binder itself is the facade's.
//!
//! `definition`, `references`, `hover`, and `completion` all start from these
//! inputs, so the features stay thin and the next consumers reuse the exact
//! same resolution core.

use std::collections::HashSet;
use std::sync::Arc;

use crate::analysis::scope::{Scope, scope_chain};
use crate::analysis::semantics::Semantics;
use crate::analysis::symbol::{Symbol, SymbolKind};
use crate::syntax::{Token, TokenKind};
use crate::text::{TextPosition, document::Document};

pub(crate) use super::caret::{Identifier, is_reserved_word};

/// Shared binder inputs for the navigation features: the module scope of the
/// document at `uri`, through the **request's** semantic facade. `None` when
/// the document or its inputs are missing.
///
/// The facade session reaches the snapshot's parse entry and the host binder
/// bundle, so every document query of one request — completion's scope list,
/// definition, references, rename, hover, highlight — shares one parse and one
/// binder. The request owns the facade (and its graph/memo); this helper never
/// opens an owned facade of its own.
pub(crate) fn bound_scope(semantics: &Semantics<'_, '_>, uri: &str) -> Option<Arc<Scope>> {
    let path = crate::text::uri_to_path(uri)?;
    let file_id = semantics.snapshot.file_id_for_path(&path)?;
    semantics.scope_of(file_id)
}

/// Every symbol in the scope tree (including import symbols), in source
/// order (depth-first, parents before children). Shared by definition,
/// references, and hover.
pub(crate) fn symbols(scope: &Scope) -> Vec<&Symbol> {
    let mut out = Vec::new();
    collect(&scope.symbols, &mut out);
    out
}

fn collect<'a>(symbols: &'a [Symbol], out: &mut Vec<&'a Symbol>) {
    for symbol in symbols {
        out.push(symbol);
        collect(&symbol.children, out);
    }
}

/// Every symbol visible from `position` in the bound module scope: the
/// declarations of the cursor's lexical scope and of its enclosing scopes
/// ([`scope_chain`]), innermost scope first. Declaration children are the
/// document-symbol projection, not lexical bindings — with one allowance:
/// an enum's members are value-level names TypeScript offers unqualified,
/// so they flatten into the list, while class/struct/interface members and
/// namespace children are offered only through member completion.
///
/// Each scope contributes the symbols it offers at `position`
/// ([`Scope::symbols_at`]), so a completion inside a function's signature —
/// a default value or a type annotation — sees the parameters and type
/// parameters, never the declarations of the body the caret precedes.
///
/// Shadowing deduplicates the list by name — the innermost binding wins —
/// and the kept symbols are then returned in source order (by name range),
/// so the item order is deterministic.
pub(crate) fn visible_symbols(scope: &Scope, position: TextPosition) -> Vec<&Symbol> {
    let mut out: Vec<&Symbol> = Vec::new();
    for scope in scope_chain(scope, position) {
        for symbol in scope.symbols_at(position) {
            out.push(symbol);
            if symbol.kind == SymbolKind::Enum {
                out.extend(symbol.children.iter());
            }
        }
    }
    let mut seen = HashSet::new();
    out.retain(|symbol| seen.insert(symbol.name.as_str()));
    out.sort_by_key(|symbol| symbol.name_range.start());
    out
}

/// The identifier-classified token at `position`, including reserved words
/// (unlike [`identifier_at`], which rejects them): [`super::caret`]'s rule for
/// a single caller that has no request context to share a lexer with.
pub(crate) fn word_at(doc: &Document, position: lsp_types::Position) -> Option<Identifier> {
    super::caret::Lexer::new().caret(doc, position).word()
}

/// A reserved word used as a property name (`.catch(...)`) is a member
/// spelling in that position, not keyword syntax. The caret identifier table
/// rejects reserved words globally, so admit one only when the request's token
/// stream places it directly after a property-access operator.
pub(crate) fn member_keyword_identifier(
    doc: &Document,
    position: lsp_types::Position,
    tokens: &[Token],
) -> Option<Identifier> {
    let identifier = word_at(doc, position)?;
    let index = tokens
        .iter()
        .position(|token| token.range == identifier.range)?;
    matches!(
        index
            .checked_sub(1)
            .and_then(|previous| tokens.get(previous))
            .map(|token| token.kind),
        Some(TokenKind::Dot | TokenKind::QuestionDot)
    )
    .then_some(identifier)
}

/// The non-reserved identifier token at `position`, if any.
///
/// [`word_at`] with one extra rule: reserved words never navigate. Private
/// identifiers (`#name`) are a distinct token kind, so they are not
/// identifiers to the lexer and never reach this question.
pub(crate) fn identifier_at(doc: &Document, position: lsp_types::Position) -> Option<Identifier> {
    super::caret::Lexer::new().caret(doc, position).identifier()
}

/// [`identifier_at`] with the identifier the caret sits **directly after** as
/// its fallback: the non-reserved identifier whose token ends exactly at the
/// caret.
///
/// A token that **starts** at the caret wins [`identifier_at`]'s read
/// (`pick|(2)` names `(`, not `pick`), so the right boundary of an identifier
/// before punctuation — and the very end of a file ending in an identifier —
/// has no answer there, while the caret at the identifier's start has one. The
/// navigation caret entry asks this pair, so the two boundaries answer one
/// symbol instead of a start-caret answer beside a silent nothing.
pub(crate) fn caret_identifier(
    doc: &Document,
    position: lsp_types::Position,
) -> Option<Identifier> {
    identifier_at(doc, position).or_else(|| {
        super::caret::Lexer::new()
            .caret(doc, position)
            .identifier_ending_here()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifier_at_finds_token_at_start_middle_and_end() {
        let doc = Document::new("file:///workspace/a.ets", 1, "const alpha = beta;");
        for character in [6u32, 8, 10] {
            let hit = identifier_at(&doc, lsp_types::Position { line: 0, character })
                .expect("identifier under caret");
            assert_eq!(hit.text, "alpha");
            assert_eq!(u32::from(hit.range.start()), 6);
            assert_eq!(u32::from(hit.range.end()), 11);
        }
        // Caret directly after `alpha` (before the space) still resolves.
        let after = identifier_at(
            &doc,
            lsp_types::Position {
                line: 0,
                character: 11,
            },
        )
        .expect("caret directly after identifier");
        assert_eq!(after.text, "alpha");
    }

    #[test]
    fn caret_identifier_answers_the_right_boundary_identifier_at_rejects() {
        // `pick(2)`: the caret at `pick`'s right boundary is the `(` token, so
        // `identifier_at` answers nothing while `caret_identifier` answers the
        // identifier the caret directly follows.
        let doc = Document::new("file:///workspace/a.ets", 1, "pick(2);");
        let boundary = lsp_types::Position {
            line: 0,
            character: 4,
        };
        assert!(identifier_at(&doc, boundary).is_none());
        let hit = caret_identifier(&doc, boundary).expect("the identifier before `(`");
        assert_eq!(hit.text, "pick");
        assert_eq!(u32::from(hit.range.start()), 0);
        assert_eq!(u32::from(hit.range.end()), 4);
        // The identifier's own start caret is unchanged, and reserved words stay
        // unnamed at both boundaries.
        assert_eq!(
            caret_identifier(
                &doc,
                lsp_types::Position {
                    line: 0,
                    character: 1,
                },
            )
            .expect("start caret")
            .text,
            "pick"
        );
        let keyword = Document::new("file:///workspace/b.ets", 1, "return(2);");
        assert!(
            caret_identifier(
                &keyword,
                lsp_types::Position {
                    line: 0,
                    character: 6,
                },
            )
            .is_none(),
            "a reserved word is not an identifier at either boundary"
        );
    }

    #[test]
    fn identifier_at_rejects_keywords_strings_and_offsets() {
        let doc = Document::new("file:///workspace/a.ets", 1, "const value = 'const';");
        let keyword = identifier_at(
            &doc,
            lsp_types::Position {
                line: 0,
                character: 2,
            },
        );
        assert!(keyword.is_none(), "reserved word does not navigate");
        let string = identifier_at(
            &doc,
            lsp_types::Position {
                line: 0,
                character: 16,
            },
        );
        assert!(string.is_none(), "string content is not an identifier");
        let eof = identifier_at(
            &doc,
            lsp_types::Position {
                line: 0,
                character: 22,
            },
        );
        assert!(eof.is_none(), "end of file has no identifier");
        let out_of_range = identifier_at(
            &doc,
            lsp_types::Position {
                line: 9,
                character: 99,
            },
        );
        assert!(out_of_range.is_none(), "clamped offset has no identifier");
    }
}
