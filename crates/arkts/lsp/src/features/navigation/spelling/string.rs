use crate::features::navigation::tokens::token_text;
use crate::features::resolver::{Identifier, is_reserved_word};
use crate::syntax::{Token, TokenKind};
use crate::text::TextRange;

/// The identifier a caret inside a **string key** names (`b['run']`): the
/// string's content, when it is a plain identifier and not a reserved word. The
/// range is the content between the quotes — what the rename rewrites — so
/// `prepareRename` answers a range the client can replace with the new name.
/// `None` for every other string token (an array element, an argument, an
/// empty or escaped key, a reserved word).
pub(crate) fn string_key_identifier(
    text: &str,
    tokens: &[Token],
    index: usize,
) -> Option<Identifier> {
    if tokens.get(index)?.kind != TokenKind::String {
        return None;
    }
    let range = string_key_range(text, tokens, index, string_content(text, tokens, index)?)?;
    let content = token_text(text, range);
    if is_reserved_word(content) {
        return None;
    }
    Some(Identifier {
        text: content.to_string(),
        range,
    })
}

/// The content of the string token at `index`, without its quotes.
fn string_content<'t>(text: &'t str, tokens: &[Token], index: usize) -> Option<&'t str> {
    let raw = token_text(text, tokens.get(index)?.range);
    raw.get(1..raw.len().checked_sub(1)?)
}

/// The **string-key access** spelling of `name` at `index`: `receiver['m']` /
/// `receiver["m"]`, whose edit range is the string's content — the reference
/// rewrites the text between the quotes, not the token. `None` for any other
/// string token (an array element, an argument, a longer or escaped key).
///
/// Both brackets are required and the token before the `[` must be able to end
/// a receiver (`x`, or a call's `)`), so a string in any other position is not
/// a candidate at all: a candidate that cannot be proven is refused, and only a
/// real access may raise that refusal.
pub(crate) fn string_key_range(
    text: &str,
    tokens: &[Token],
    index: usize,
    name: &str,
) -> Option<TextRange> {
    if tokens.get(index)?.kind != TokenKind::String {
        return None;
    }
    if tokens.get(index + 1)?.kind != TokenKind::RBracket {
        return None;
    }
    if tokens.get(index.checked_sub(1)?)?.kind != TokenKind::LBracket {
        return None;
    }
    let receiver = index.checked_sub(2)?;
    if !matches!(tokens[receiver].kind, TokenKind::Ident | TokenKind::RParen) {
        return None;
    }
    let raw = token_text(text, tokens[index].range);
    let inner = raw.get(1..raw.len().checked_sub(1)?)?;
    if inner != name {
        return None;
    }
    let start = u32::from(tokens[index].range.start()) + 1;
    let end = u32::from(tokens[index].range.end()).checked_sub(1)?;
    Some(TextRange::new(start.into(), end.into()))
}
