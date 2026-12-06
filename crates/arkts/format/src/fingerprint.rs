//! The significant-token fingerprint used to accept a formatted candidate.
//!
//! A fingerprint is the ordered sequence of non-whitespace token kinds and
//! spellings. Comments and the shebang are part of it: the formatter may move a
//! comment between lines, but it may never drop one, duplicate one, or change
//! its bytes. Whitespace is deliberately absent — that is the only thing the
//! formatter is allowed to change.
//!
//! # Maximal-munch canonicalisation
//!
//! One narrow equivalence is applied to both sides: a punctuator that starts
//! with `>` and was glued to following punctuation is split into its atomic
//! tokens. The parser only accepts a generic type-parameter list when the
//! closing `>` is followed by whitespace, but the lexer's maximal-munch rule
//! reads `>=` as one token. The formatter therefore inserts the space the
//! grammar requires (`<T,U>=…` -> `<T, U> = …`). Splitting `>=` into `>` and
//! `=` does not change the significant text; it only exposes the two tokens the
//! grammar always meant. The canonical form makes that one documented recovery
//! comparable while every other token kind and spelling must still match
//! exactly.

use arkts_syntax::tree::tokens_with_ranges;
use arkts_syntax::{GreenNode, SyntaxKind, TextPosition, TokenKind};

/// One significant token in canonical form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FingerprintToken {
    /// Token kind, after the documented `>`-punctuator canonicalisation.
    pub kind: SyntaxKind,
    /// Exact source spelling of the token.
    pub text: String,
}

/// The ordered significant token sequence of a lossless tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fingerprint {
    tokens: Vec<FingerprintToken>,
}

impl Fingerprint {
    /// Builds the fingerprint of `tree`, whose text starts at byte zero.
    #[must_use]
    pub fn from_tree(tree: &GreenNode) -> Self {
        let mut tokens = Vec::new();
        for (token, _) in tokens_with_ranges(tree, TextPosition::new(0)) {
            let kind = token.kind();
            if matches!(kind, SyntaxKind::Whitespace) {
                continue;
            }
            push_canonical(&mut tokens, kind, token.text());
        }
        Self { tokens }
    }

    /// The canonical token sequence.
    #[must_use]
    pub fn tokens(&self) -> &[FingerprintToken] {
        &self.tokens
    }

    /// Number of significant tokens.
    #[must_use]
    pub fn len(&self) -> usize {
        self.tokens.len()
    }

    /// Whether the tree has no significant token at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    /// The concatenation of every significant token's bytes.
    ///
    /// This is the byte-level companion of the `(kind, text)` sequence: two
    /// fingerprints can only be accepted together when neither the token order
    /// nor a single spelling byte changed.
    #[must_use]
    pub fn concatenated_text(&self) -> String {
        let mut text = String::new();
        for token in &self.tokens {
            text.push_str(&token.text);
        }
        text
    }
}

/// The atomic decomposition of one maximal-munch punctuator, when the
/// canonical form splits it. Shared with candidate validation so the two
/// sides cannot disagree about what a `>`-prefixed token means.
pub(crate) fn canonical_parts(
    kind: SyntaxKind,
    text: &str,
) -> Option<&'static [(&'static str, TokenKind)]> {
    match (kind, text) {
        (SyntaxKind::Token(TokenKind::GtEq), ">=") => {
            Some(&[(">", TokenKind::Gt), ("=", TokenKind::Eq)][..])
        }
        (SyntaxKind::Token(TokenKind::GtGt), ">>") => {
            Some(&[(">", TokenKind::Gt), (">", TokenKind::Gt)][..])
        }
        (SyntaxKind::Token(TokenKind::GtGtGt), ">>>") => Some(
            &[
                (">", TokenKind::Gt),
                (">", TokenKind::Gt),
                (">", TokenKind::Gt),
            ][..],
        ),
        (SyntaxKind::Token(TokenKind::GtGtEq), ">>=") => Some(
            &[
                (">", TokenKind::Gt),
                (">", TokenKind::Gt),
                ("=", TokenKind::Eq),
            ][..],
        ),
        (SyntaxKind::Token(TokenKind::GtGtGtEq), ">>>=") => Some(
            &[
                (">", TokenKind::Gt),
                (">", TokenKind::Gt),
                (">", TokenKind::Gt),
                ("=", TokenKind::Eq),
            ][..],
        ),
        // A glued `>=` is the only case the formatter intentionally rewrites,
        // but the canonical form also normalises the nested-generic closers
        // the parser splits internally (`>>`), so a token spelling that the
        // grammar never treats as one operator cannot make two equal trees
        // compare unequal.
        _ => None,
    }
}

fn push_canonical(tokens: &mut Vec<FingerprintToken>, kind: SyntaxKind, text: &str) {
    match canonical_parts(kind, text) {
        Some(parts) => {
            for (part, part_kind) in parts {
                tokens.push(FingerprintToken {
                    kind: SyntaxKind::Token(*part_kind),
                    text: (*part).to_owned(),
                });
            }
        }
        None => tokens.push(FingerprintToken {
            kind,
            text: text.to_owned(),
        }),
    }
}
