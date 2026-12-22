//! Shared read-only walks over the lossless CST.
//!
//! Task `R1-SYNTAX-TRAVERSAL-SINGLE-SOURCE`: one implementation per traversal
//! shape. Before this module the same four shapes were hand-written in four
//! places each (`analysis/body.rs`, `analysis/item_tree.rs`,
//! `analysis/module_graph.rs`, `analysis/arkui.rs`, `syntax/typed_ast.rs`), and
//! every one of them carried its own copy of the same two hazards:
//!
//! * the Pratt parser builds `a.b.c…`, `f()()()…` and `1+1+…` chains with
//!   loops, so a CST nests thousands of nodes deep without any parser
//!   recursion budget being involved. A recursive walk here overflowed a
//!   2 MiB worker stack (measured: ~4100 chained members) and aborted the
//!   server. Every walk below therefore runs on the heap stack
//!   [`GreenNode::tokens`] owns, not on the call stack.
//! * the green tree carries no node pointers, so absolute ranges come from a
//!   running cursor over the subtree's text. A walk that descends into a child
//!   *node* without advancing the cursor leaves every later sibling token
//!   addressed as if the nested node's text were absent.
//!
//! The descent itself lives once, in [`GreenNode::tokens`] (document order,
//! heap stack); everything here is a cursor/projection over that stream.
//!
//! # Deliberate divergences (never silently unified)
//!
//! Three families in this crate look like the walks below but have a
//! *different* contract, so they keep their own code and are registered for the
//! follow-up task `R1-SYNTAX-TRAVERSAL-SINGLE-SOURCE-FOLLOWUP` instead of being
//! folded in:
//!
//! * **the three string-token contracts are now all here, side by side, and
//!   still differ** — [`unquote_string`] (matching quote pair, escapes
//!   decoded), [`strip_quotes`] (matching quote pair, escapes left as written:
//!   the imports-only clause readers' contract) and
//!   [`strip_quotes_unconditional`] (the parser outline's contract: the first
//!   and last byte removed whatever they are). The follow-up folded the copies
//!   in, and each contract's own documentation says why it is not the other
//!   two; the divergence itself is deliberate, not accidental.
//! * `syntax/parser/item.rs`'s `parse_import`/`parse_export` walk the parser's
//!   own cursor: they consume tokens, decide malformed-ness and push
//!   [`SyntaxError`](super::error::SyntaxError)s, which no token-slice reader
//!   can express. Only their *shape predicates* (`import_type_modifier`,
//!   `can_start_binding`) are shared, and they are.
//! * `features/navigation.rs`'s `matching_group_end`/`matching_group_start`
//!   return `Option<usize>` and reject a closer with no opener, where
//!   [`group_span`] is the tolerant span contract (`(open + 1, len)` for an
//!   unclosed group). The caret side is owned by the in-flight feature stream;
//!   registered under the same follow-up task ID.
//! * `syntax/parser.rs::skip_balanced` is not a group matcher but a parser
//!   recovery scanner: it bails out mid-scan on parser state (a strong
//!   declaration after a completed brace group at depth 1), which no
//!   token-slice helper can express. Registered, not migrated.

use super::green::{GreenElement, GreenNode, GreenToken};
use super::lexer::TokenKind;
use crate::text::{TextPosition, TextRange};

/// One significant (non-trivia) token of a subtree with its absolute range.
pub type SigToken<'t> = (&'t GreenToken, TextRange);

/// A node's direct children with absolute ranges, via a running cursor.
///
/// Every child — token or node — occupies source text, so the cursor advances
/// over all of them; the caller sees the element and the span it covers.
pub fn children_with_ranges(
    node: &GreenNode,
    start: TextPosition,
) -> Vec<(GreenElement<'_>, TextRange)> {
    let mut offset = start;
    node.children()
        .into_iter()
        .map(|child| {
            let range = TextRange::new(offset, offset + child.text_len());
            offset = range.end();
            (child, range)
        })
        .collect()
}

/// The child *nodes* of a [`children_with_ranges`] list, with their start
/// position and range.
///
/// Tokens are dropped: callers that need both walk the ranged list directly.
pub fn child_nodes(
    children: &[(GreenElement<'_>, TextRange)],
) -> Vec<(GreenNode, TextPosition, TextRange)> {
    children
        .iter()
        .filter_map(|(child, range)| match child {
            GreenElement::Node(node) => Some((node.clone(), range.start(), *range)),
            GreenElement::Token(_) => None,
        })
        .collect()
}

/// A node's direct child nodes, in document order, without ranges.
///
/// The shallow companion of [`child_nodes`]: callers that only want the
/// structure (`contains_node`, typed-view casting) skip the cursor work.
pub fn direct_child_nodes(node: &GreenNode) -> impl Iterator<Item = GreenNode> + '_ {
    node.children().into_iter().filter_map(|child| match child {
        GreenElement::Node(node) => Some(node),
        GreenElement::Token(_) => None,
    })
}

/// The subtree's **every** token, trivia included, in document order, with
/// absolute ranges computed from the subtree's start offset.
///
/// The one cursor walk: [`significant_tokens_mapped`] is this list with the
/// trivia filtered out, so a consumer that has to *see* trivia — the
/// incremental-reparse safety rule, which must see a comment the way it sees
/// a brace — reads the same arithmetic rather than a second copy of it.
/// Iterative on the same heap stack as the rest of this module's walks.
pub fn tokens_with_ranges<'t>(node: &'t GreenNode, start: TextPosition) -> Vec<SigToken<'t>> {
    let mut offset = start;
    let mut tokens = Vec::new();
    for token in node.tokens() {
        let range = TextRange::new(offset, offset + token.text_len());
        tokens.push((token, range));
        offset = range.end();
    }
    tokens
}

/// The subtree's significant tokens, in document order, with absolute ranges
/// computed from the subtree's start offset.
///
/// Iterative on purpose (see the module docs). Trivia — whitespace, line and
/// block comments, shebang — is skipped in the output but still advances the
/// cursor, and string/template tokens are ordinary tokens here: nothing about
/// their interior is special to this walk.
pub fn significant_tokens<'t>(node: &'t GreenNode, start: TextPosition) -> Vec<SigToken<'t>> {
    significant_tokens_mapped(node, start, |token| token)
}

/// [`significant_tokens`] with the caller's own projection applied to each
/// token.
///
/// The per-module token structs (`analysis::body::Tok`,
/// `analysis::arkui::Tok`) differ in which kind they store, so the walk is
/// shared and the projection stays local: a caller passes its constructor and
/// gets its own vector back, with no second copy of the cursor arithmetic.
pub fn significant_tokens_mapped<'t, T>(
    node: &'t GreenNode,
    start: TextPosition,
    mut map: impl FnMut(SigToken<'t>) -> T,
) -> Vec<T> {
    tokens_with_ranges(node, start)
        .into_iter()
        .filter(|(token, _)| !token.kind().is_trivia())
        .map(|(token, range)| map((token, range)))
        .collect()
}

/// The subtree's first significant token, with its absolute range.
///
/// The early-exit form of [`significant_tokens`], for callers that only need
/// the head (a member name, a callee, a declaration keyword). It stops at the
/// first non-trivia token instead of materialising every token first, so a
/// caller that asks for the head of a large body does not pay for the whole
/// walk; the cursor arithmetic is the one [`tokens_with_ranges`] documents.
pub fn first_significant_token(node: &GreenNode, start: TextPosition) -> Option<SigToken<'_>> {
    let mut offset = start;
    for token in node.tokens() {
        let range = TextRange::new(offset, offset + token.text_len());
        if !token.kind().is_trivia() {
            return Some((token, range));
        }
        offset = range.end();
    }
    None
}

/// The node's direct significant (non-trivia) token children, with absolute
/// ranges, projected through `map`.
///
/// The shallow companion of [`significant_tokens_mapped`]: the walk does not
/// descend into child nodes, so a property name, a declaration keyword or an
/// operator written at the top level of a node is read from the node's own
/// token children. A node child still advances the cursor — its text occupies
/// source like a token's does — so later siblings stay addressed correctly.
pub fn direct_significant_tokens_mapped<'t, T>(
    node: &'t GreenNode,
    start: TextPosition,
    mut map: impl FnMut(SigToken<'t>) -> T,
) -> Vec<T> {
    children_with_ranges(node, start)
        .into_iter()
        .filter_map(|(child, range)| match child {
            GreenElement::Token(token) if !token.kind().is_trivia() => Some(map((token, range))),
            GreenElement::Token(_) | GreenElement::Node(_) => None,
        })
        .collect()
}

/// Whether the token after an import clause's `type` makes that `type` the
/// clause's **modifier** rather than a binding name.
///
/// `type` is part of the clause header exactly when the clause continues after
/// it — a `{`, a `*`, or an identifier that is neither `from` nor a word that
/// cannot begin a binding. So `import type X from …`, `import type { A } from …`
/// and `import type * as ns from …` carry the modifier, while
/// `import type from './x'` (a default named `type`) and `import type, { a }
/// from './x'` do not — the reference's own disambiguation.
///
/// `after` is the token that follows `type`, as `(kind, text)`; `None` when
/// `type` ends the clause. `can_start_binding` is the reserved-word policy,
/// passed by the caller so each call site names the table it applies: every
/// caller in this crate passes [`super::keyword::can_start_binding`].
///
/// # Why this is one function
///
/// The parser, `analysis/item_tree.rs` and `analysis/module_graph.rs` each used
/// to decide this for themselves. The parser's copy also rejected a reserved
/// word after `type`; the two analysis copies only rejected `from`, which is
/// the same answer on every *parser-delineated* import node — because the
/// parser would not have produced that node had a reserved word followed — but
/// is a weaker predicate that nothing pinned. The three copies were therefore
/// free to drift, and nothing would have gone red. One implementation removes
/// the possibility rather than documenting it.
pub fn import_type_modifier(
    after: Option<(TokenKind, &str)>,
    can_start_binding: fn(&str) -> bool,
) -> bool {
    match after {
        Some((TokenKind::LBrace | TokenKind::Star, _)) => true,
        Some((TokenKind::Ident, word)) => word != "from" && can_start_binding(word),
        _ => false,
    }
}

/// Whether the `lazy` word after `import` is the ArkTS lazy-import modifier
/// rather than the clause's default binding name.
///
/// It uses the same continuation test as `type`: the modifier is present
/// exactly when the clause continues with a named list, a namespace form, or a
/// binding identifier that is not `from`. A comma, a string or the word `from`
/// therefore keeps `lazy` in the default-binding slot (`import lazy from
/// './m'`, `import lazy, { x } from './m'`), while `import lazy { x } from
/// './m'`, `import lazy * as ns from './m'` and `import lazy x from './m'`
/// consume it as a modifier. The namespace continuation is recognised here so
/// the import parser can report that form and recover without binding a name.
///
/// The decision is the shared [`import_type_modifier`] table, so the parser
/// and the typed views cannot drift on which continuation words can start a
/// binding.
pub fn import_lazy_modifier(
    after: Option<(TokenKind, &str)>,
    can_start_binding: fn(&str) -> bool,
) -> bool {
    import_type_modifier(after, can_start_binding)
}

/// Whether the clause after a parser-marked `lazy` modifier has a shape HAPX
/// rejects: a namespace binding, or mixing the lazy modifier with the clause's
/// `type` modifier.
///
/// `after` yields the clause's significant tokens following `lazy`, in order.
/// A namespace binding is rejected whether it is the whole group (`* as ns`)
/// or follows a default binding (`default, * as ns`). A default binding named
/// `type` is not the `type` modifier, but a namespace after it is still
/// rejected. The parser uses this single shape decision to consume a rejected
/// group for recovery, and the typed clause reader uses it to publish no
/// bindings for that group.
pub fn import_lazy_clause_rejected<'a>(
    mut after: impl FnMut(usize) -> Option<(TokenKind, &'a str)>,
    can_start_binding: fn(&str) -> bool,
) -> bool {
    match after(0) {
        Some((TokenKind::Star, _)) => true,
        Some((TokenKind::Ident, word)) => {
            if word == "type" && import_type_modifier(after(1), can_start_binding) {
                return true;
            }
            matches!(after(1), Some((TokenKind::Comma, _)))
                && matches!(after(2), Some((TokenKind::Star, _)))
        }
        _ => false,
    }
}

/// Whether a `type` word at the head of one **named** import/export element is
/// that element's inline type-only modifier (`import { type X }`,
/// `export { type X as Y }`) rather than the imported name `type`.
///
/// `after` yields the element's own tokens *after* the `type` word, in order
/// and significant-only, up to the element's boundary (the `,` or `}` that ends
/// it); it answers `None` there and once the element is exhausted. The
/// reference's disambiguation (customized TypeScript 4.9.5 in DevEco
/// 26.0.0.821, probed 2026-09-30): `type` is the modifier unless the *whole*
/// element is `type` or `type as <name>` — the two readings that consume `type`
/// as the imported name itself. So `{ type X }`, `{ type X as Y }`,
/// `{ type as }` and `{ type as as as }` carry it, while `{ type }`,
/// `{ type as Y }` and `{ type as as }` bind a name `type`.
///
/// # Why this is one function
///
/// The parser's outline and `analysis/item_tree.rs`'s clause walk both read the
/// same named list, and the two used to decide nothing here at all: each read
/// the inline `type` as an imported name and the outline additionally reported
/// `MalformedImport` (2006) where the reference reports no syntax error. One
/// implementation keeps the two readers from drifting about which element a
/// `type` token belongs to, exactly as [`import_type_modifier`] does for the
/// clause header.
pub fn inline_type_modifier<'a>(
    mut after: impl FnMut(usize) -> Option<(TokenKind, &'a str)>,
) -> bool {
    match after(0) {
        None => false,
        Some((TokenKind::Ident, "as")) => match (after(1), after(2)) {
            // Exactly `as` then one name (and nothing more) spells the imported
            // name `type`: `type as Y` and `type as as` both bind `type`.
            // `type as` alone (no name) and `type as <name>` with anything
            // further are the modifier reading, whose own name then starts at
            // the `as` token (`type as` → name `as`; `type as as as` →
            // imported `as`, alias `as`).
            (Some((TokenKind::Ident, _)), None) => false,
            _ => true,
        },
        Some(_) => true,
    }
}

/// Decode a string token: strip one quote character from each end, decode the
/// common escapes.
///
/// A token that does not carry a quote at both ends is returned unchanged
/// (escapes included): the caller asked for a string *token*'s value, and an
/// unquoted token is already its own value. The two quotes need not match
/// (`"abc'` loses both), which is the historical contract of the copy this
/// replaces. An unterminated `"abc` therefore stays `"abc` rather than losing
/// the opening quote — the parser side's unconditional strip is a different
/// contract ([`strip_quotes_unconditional`]), and so is the imports-only
/// readers' escape-preserving one ([`strip_quotes`]).
///
/// This is the *body* contract: `analysis/body.rs` reads expression literals
/// and type-literal members with it, where the value the source spells is the
/// value the program means.
pub fn unquote_string(token: &str) -> Box<str> {
    let bytes = token.as_bytes();
    let inner = if bytes.len() >= 2
        && matches!(bytes[0], b'"' | b'\'')
        && matches!(bytes[bytes.len() - 1], b'"' | b'\'')
    {
        // The outer bytes are checked to be ASCII quotes first, so both cut
        // points are char boundaries by construction; the `get` keeps that
        // boundary-safety explicit instead of relying on it, and a token that
        // somehow cannot be split falls back to the same "returned unchanged"
        // contract as every other malformed input here ( family
        // hardening).
        match token.get(1..token.len() - 1) {
            Some(inner) => inner,
            None => return token.into(),
        }
    } else {
        return token.into();
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('b') => out.push('\u{8}'),
                Some('f') => out.push('\u{c}'),
                Some('v') => out.push('\u{b}'),
                Some('0') => out.push('\0'),
                Some('x') => {
                    let hex = chars.by_ref().take(2).collect::<String>();
                    match u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                        Some(decoded) => out.push(decoded),
                        None => {
                            out.push('x');
                            out.push_str(&hex);
                        }
                    }
                }
                Some('u') => {
                    let hex = chars.by_ref().take(4).collect::<String>();
                    match u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                        Some(decoded) => out.push(decoded),
                        None => {
                            out.push('u');
                            out.push_str(&hex);
                        }
                    }
                }
                Some(escaped) => out.push(escaped),
                None => out.push('\\'),
            },
            other => out.push(other),
        }
    }
    out.into()
}

/// A string token's value with **one matching quote pair** removed, escapes
/// left exactly as written.
///
/// This is the imports-only clause readers' contract (`item_tree`'s import and
/// export clauses, and the imports-only read built on the same reader): a
/// module specifier is compared and resolved as the source spells it, so
/// `'./a\u0062'` stays the seven characters `./a\u0062` and resolves against
/// the directory listing the same way the loader's outline probe does.
///
/// Deliberately **not** [`unquote_string`], which decodes escapes: the two
/// disagree on every escaped specifier, and folding them would change what a
/// specifier resolves to. Also deliberately not
/// [`strip_quotes_unconditional`]: a token with no matching pair
/// (`"abc` unterminated, a bare `value`) is returned **unchanged** rather than
/// losing a byte.
///
/// The follow-up task `R1-SYNTAX-TRAVERSAL-SINGLE-SOURCE-FOLLOWUP` folded the
/// two identical copies of this contract (`item_tree::string_value`,
/// `module_graph::string_value`) into this one function; the divergent contract
/// they shared is preserved verbatim.
pub fn strip_quotes(token: &str) -> Box<str> {
    let bytes = token.as_bytes();
    if bytes.len() >= 2
        && matches!(bytes[0], b'"' | b'\'')
        && matches!(bytes[bytes.len() - 1], b'"' | b'\'')
    {
        // Same boundary reasoning as [`unquote_string`]: the end bytes are
        // ASCII quotes, so the cut points are char boundaries; `get` states
        // it instead of assuming it, and the fallback keeps the documented
        // "no matching pair, token unchanged" contract for any split that
        // would not land on a boundary.
        match token.get(1..token.len() - 1) {
            Some(inner) => inner.into(),
            None => token.into(),
        }
    } else {
        token.into()
    }
}

/// A string token's value as the **parser's outline** reads it: the first and
/// last byte removed unconditionally, `""` for a token shorter than two
/// bytes, and a cut that would split a multi-byte character kept whole.
///
/// This is the third string contract in this module, and it is a parser
/// contract rather than a reader's: the parser has already decided the token
/// *is* the string literal of an import/export clause (it checked the kind
/// before calling), so it strips the delimiters it knows are there without
/// asking whether they are quotes or whether the token is terminated. An
/// unterminated `"abc` therefore becomes `ab` here — both outer bytes go, the
/// second of them content — where [`strip_quotes`] would leave the token alone
/// and [`unquote_string`] would keep the opening quote. A one-byte token (`"`)
/// becomes `""`, not `"`.
///
/// an **unterminated** literal can end inside no byte at all but
/// inside a multi-byte character (`from '🚀`), and the historical
/// `token[1..len - 1]` panicked on such a token (`end byte index … is not a
/// char boundary`). The fix keeps whole characters: a byte the contract would
/// drop is only dropped when it is a full one-byte tail/head; a cut landing
/// inside a character leaves that character in the result. Every token whose
/// old cuts landed on char boundaries — all closed literals, and the ASCII
/// unterminated cases pinned above — still yields byte-identical output, so
/// the import/module-specifier oracles are untouched.
///
/// The follow-up task `R1-SYNTAX-TRAVERSAL-SINGLE-SOURCE-FOLLOWUP` moved the
/// parser's `string_value` body here, so the three contracts sit side by side
/// with their differences named; the behaviour is byte-identical to the
/// parser's own copy it replaces (which is why this is not [`strip_quotes`]).
pub fn strip_quotes_unconditional(token: &str) -> String {
    if token.len() < 2 {
        return String::new();
    }
    // Each end loses one byte *when that byte is a char boundary on its own*;
    // cutting inside a multi-byte character would panic, so that end keeps the
    // whole character instead.
    let start = usize::from(token.is_char_boundary(1));
    let end = if token.is_char_boundary(token.len() - 1) {
        token.len() - 1
    } else {
        token.len()
    };
    token[start..end].to_string()
}

/// The `(open_index, close_index)` span of the balanced delimiter group opened
/// at `open`, with the *tolerant* contract: the closer is the opener's own
/// kind, an unclosed group spans to the end of the slice, and an item that is
/// not an opener is matched as if it opened a brace group.
///
/// `kind_of` extracts the token kind from the caller's slice item, so the walk
/// serves both the lexer's [`Token`](super::lexer::Token) slices and the
/// CST-token structs without a copy.
pub fn group_span<T>(
    items: &[T],
    open: usize,
    kind_of: impl Fn(&T) -> TokenKind,
) -> (usize, usize) {
    let opener = items.get(open).map_or(TokenKind::LBrace, &kind_of);
    let closer = match opener {
        TokenKind::LParen => TokenKind::RParen,
        TokenKind::LBracket => TokenKind::RBracket,
        _ => TokenKind::RBrace,
    };
    let mut depth = 0usize;
    let mut index = open;
    while index < items.len() {
        let kind = kind_of(&items[index]);
        if kind == opener {
            depth += 1;
        } else if kind == closer {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return (open + 1, index);
            }
        }
        index += 1;
    }
    (open + 1, items.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kind::SyntaxKind;
    use crate::{ParseConfig, parse, parse_with_config};

    fn green(source: &str) -> GreenNode {
        let parsed = parse(source);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        parsed.green
    }

    fn texts<'a>(tokens: &'a [SigToken<'a>]) -> Vec<&'a str> {
        tokens.iter().map(|(token, _)| token.text()).collect()
    }

    /// The first node of `kind` with the absolute range the cursor walk gives
    /// it — the test-side use of [`children_with_ranges`] itself.
    fn find_ranged(
        node: &GreenNode,
        kind: SyntaxKind,
        start: TextPosition,
    ) -> Option<(GreenNode, TextRange)> {
        if node.kind() == kind {
            return Some((node.clone(), TextRange::new(start, start + node.text_len())));
        }
        for (child, range) in children_with_ranges(node, start) {
            if let GreenElement::Node(child_node) = child
                && let Some(found) = find_ranged(&child_node, kind, range.start())
            {
                return Some(found);
            }
        }
        None
    }

    fn find(node: &GreenNode, kind: SyntaxKind) -> GreenNode {
        find_ranged(node, kind, TextPosition::new(0))
            .map(|(node, _)| node)
            .unwrap_or_else(|| panic!("no {kind:?} in {}", node.text()))
    }

    fn token_kinds(node: &GreenNode) -> Vec<TokenKind> {
        node.tokens()
            .into_iter()
            .filter_map(|token| match token.kind() {
                SyntaxKind::Token(kind) => Some(kind),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn significant_tokens_skip_comments_and_whitespace_but_keep_ranges() {
        let source = "const /* inline */ value = // trailing\n  1;";
        let root = green(source);
        let tokens = significant_tokens(&root, TextPosition::new(0));
        assert_eq!(texts(&tokens), ["const", "value", "=", "1", ";"]);
        for (token, range) in &tokens {
            let start = u32::from(range.start()) as usize;
            let end = u32::from(range.end()) as usize;
            assert_eq!(&source[start..end], token.text(), "range covers the token");
        }
        // Trivia still advances the cursor: `value` sits after the block
        // comment and `1` after the line comment and the newline.
        assert_eq!(u32::from(tokens[1].1.start()) as usize, 19);
        assert_eq!(u32::from(tokens[3].1.start()) as usize, 41);
        assert_eq!(
            tokens.last().expect("last").1.end(),
            TextPosition::new(u32::try_from(source.len()).expect("fits"))
        );
    }

    #[test]
    fn significant_tokens_are_relative_to_the_subtree_start() {
        let source = "const value = first.second.third;";
        let root = green(source);
        let (chain, chain_range) =
            find_ranged(&root, SyntaxKind::MemberExpression, TextPosition::new(0))
                .expect("member chain");
        assert_eq!(chain.text(), "first.second.third");
        let tokens = significant_tokens(&chain, chain_range.start());
        assert_eq!(texts(&tokens), ["first", ".", "second", ".", "third"]);
        assert_eq!(tokens[0].1, TextRange::new(14.into(), 19.into()));
        assert_eq!(tokens.last().expect("last").1.end(), chain_range.end());
        assert_eq!(
            significant_tokens(&chain, TextPosition::new(0))[0]
                .1
                .start(),
            TextPosition::new(0),
            "the same subtree at a different start is addressed differently"
        );
    }

    #[test]
    fn significant_tokens_of_an_empty_and_trivia_only_subtree_are_empty() {
        let root = green("");
        assert!(significant_tokens(&root, TextPosition::new(0)).is_empty());
        assert!(first_significant_token(&root, TextPosition::new(0)).is_none());

        let comments = green("// only a comment\n/* and a block */");
        assert!(
            significant_tokens(&comments, TextPosition::new(0)).is_empty(),
            "comments are trivia"
        );
        assert!(first_significant_token(&comments, TextPosition::new(0)).is_none());
    }

    #[test]
    fn string_and_template_tokens_are_ordinary_tokens_to_the_walk() {
        // A `;` or `}` inside a string never ends a group for this walk: the
        // lexer already folded the literal into one token.
        let root = green("const value = 'a;b}c';");
        let tokens = significant_tokens(&root, TextPosition::new(0));
        assert_eq!(texts(&tokens), ["const", "value", "=", "'a;b}c'", ";"]);
    }

    #[test]
    fn first_significant_token_skips_leading_trivia() {
        let root = green("function build() { /* head */ Column({ space: 8 })\n{} }");
        let (call, call_range) =
            find_ranged(&root, SyntaxKind::CallExpression, TextPosition::new(0)).expect("call");
        let (token, range) =
            first_significant_token(&call, call_range.start()).expect("first token");
        assert_eq!(token.text(), "Column");
        assert_eq!(range.start(), call_range.start());
        assert_eq!(
            first_significant_token(&root, TextPosition::new(0))
                .expect("first")
                .0
                .text(),
            "function"
        );
    }

    #[test]
    fn significant_tokens_mapped_projects_without_changing_the_walk() {
        let root = green("a.b.c;");
        let mapped: Vec<(TokenKind, &str)> =
            significant_tokens_mapped(&root, TextPosition::new(0), |(token, _)| {
                match token.kind() {
                    SyntaxKind::Token(kind) => (kind, token.text()),
                    _ => (TokenKind::Unknown, token.text()),
                }
            });
        let plain = significant_tokens(&root, TextPosition::new(0));
        assert_eq!(mapped.len(), plain.len());
        for ((kind, text), (token, _)) in mapped.iter().zip(&plain) {
            assert_eq!(*text, token.text());
            assert_eq!(
                SyntaxKind::Token(*kind),
                token.kind(),
                "the projection sees the same token"
            );
        }
        assert_eq!(
            mapped.iter().map(|(_, text)| *text).collect::<Vec<_>>(),
            ["a", ".", "b", ".", "c", ";"]
        );
    }

    #[test]
    fn direct_significant_tokens_read_only_the_node_own_tokens() {
        let source = "class A { readonly value: number = 1; }";
        let root = green(source);
        let (field, field_range) =
            find_ranged(&root, SyntaxKind::FieldDeclaration, TextPosition::new(0))
                .expect("field declaration");
        let tokens: Vec<(&str, TextRange)> =
            direct_significant_tokens_mapped(&field, field_range.start(), |(token, range)| {
                (token.text(), range)
            });
        assert_eq!(
            tokens.iter().map(|(text, _)| *text).collect::<Vec<_>>(),
            ["readonly", "value", "=", ";"],
            "the annotation's own `:`/`number` and the initializer are not direct tokens"
        );
        for (text, range) in &tokens {
            assert_eq!(
                &source[u32::from(range.start()) as usize..u32::from(range.end()) as usize],
                *text
            );
        }
        // A child *node* still advances the cursor: `=` is addressed after
        // the `value: number` annotation, not before it.
        assert_eq!(
            tokens[2].1.start(),
            TextPosition::new(
                u32::try_from(source.find(" = ").expect("equals") + 1).expect("fits")
            ),
            "the `=` follows the annotation node's text"
        );
        // The deep walk sees the same tokens plus the annotation's, in order.
        assert_eq!(
            texts(&significant_tokens(&field, field_range.start())),
            ["readonly", "value", ":", "number", "=", "1", ";"]
        );
    }

    #[test]
    fn direct_significant_tokens_of_a_trivia_only_node_are_empty() {
        let root = green("// only a comment\n");
        let comments: Vec<&str> =
            direct_significant_tokens_mapped(&root, TextPosition::new(0), |(token, _)| {
                token.text()
            });
        assert!(comments.is_empty());
        let empty = green("");
        assert!(
            direct_significant_tokens_mapped(&empty, TextPosition::new(0), |(token, _)| {
                token.text()
            })
            .is_empty()
        );
    }

    #[test]
    fn children_with_ranges_cover_the_whole_subtree_in_order() {
        // Two statements, so the root really has more than one child: with a
        // single child every cursor bug that forgets to advance still lands on
        // the right end, and the walk would look correct while being wrong.
        let source = "const value = 1;\nlet other = 2;\n";
        let root = green(source);
        let children = children_with_ranges(&root, TextPosition::new(0));
        assert!(
            children.len() > 1,
            "the fixture must exercise a multi-child cursor: {}",
            children.len()
        );
        assert_eq!(children[0].1.start(), TextPosition::new(0));
        assert_eq!(
            children.last().expect("last").1.end(),
            root.text_len(),
            "the cursor ends where the subtree ends"
        );
        let mut expected = TextPosition::new(0);
        let mut rebuilt = String::new();
        for (child, range) in &children {
            assert_eq!(range.start(), expected, "no gap and no overlap");
            assert_eq!(range.end() - range.start(), child.text_len());
            rebuilt.push_str(
                &source[u32::from(range.start()) as usize..u32::from(range.end()) as usize],
            );
            expected = range.end();
        }
        assert_eq!(rebuilt, source, "the children partition the subtree text");
        // Every later child starts where the previous one ended: the very
        // offset a missing `offset = range.end()` gets wrong.
        assert_ne!(children[1].1.start(), TextPosition::new(0));
        assert_eq!(children[1].1.start(), children[0].1.end());
        assert_eq!(
            children_with_ranges(&root, TextPosition::new(7))[0]
                .1
                .start(),
            TextPosition::new(7),
            "ranges are relative to the start the caller supplies"
        );
    }

    #[test]
    fn child_nodes_drop_tokens_and_keep_their_ranges() {
        let root = green("class A { value: number = 1; }");
        let class = find(&root, SyntaxKind::ClassDeclaration);
        let children = children_with_ranges(&class, TextPosition::new(0));
        let nodes = child_nodes(&children);
        assert!(!nodes.is_empty());
        assert!(nodes.len() < children.len(), "tokens are dropped");
        for (node, start, range) in &nodes {
            assert_eq!(range.start(), *start);
            assert_eq!(
                range.end() - range.start(),
                node.text_len(),
                "the range covers the node's own text"
            );
        }
        let direct: Vec<_> = direct_child_nodes(&class).collect();
        assert_eq!(
            direct.iter().map(|node| node.kind()).collect::<Vec<_>>(),
            nodes
                .iter()
                .map(|(node, _, _)| node.kind())
                .collect::<Vec<_>>(),
            "the ranged and the shallow walk agree on the child sequence"
        );
    }

    #[test]
    fn direct_child_nodes_of_a_leaf_are_empty() {
        let root = green("const value = 1;");
        let literal = find(&root, SyntaxKind::LiteralExpression);
        assert_eq!(literal.text(), "1");
        assert_eq!(direct_child_nodes(&literal).count(), 0);
        assert!(child_nodes(&children_with_ranges(&literal, 0.into())).is_empty());
    }

    #[test]
    fn group_span_matches_each_delimiter_pair() {
        let root = green("call(inner(a, b), [1, 2], { key: value });");
        let groups: Vec<TokenKind> = token_kinds(&root)
            .into_iter()
            .filter(|kind| {
                matches!(
                    kind,
                    TokenKind::LParen
                        | TokenKind::RParen
                        | TokenKind::LBracket
                        | TokenKind::RBracket
                        | TokenKind::LBrace
                        | TokenKind::RBrace
                )
            })
            .collect();
        assert_eq!(
            groups,
            [
                TokenKind::LParen,
                TokenKind::LParen,
                TokenKind::RParen,
                TokenKind::LBracket,
                TokenKind::RBracket,
                TokenKind::LBrace,
                TokenKind::RBrace,
                TokenKind::RParen,
            ]
        );
        let kind_of = |kind: &TokenKind| *kind;
        // The outer call's parens span every nested group.
        assert_eq!(group_span(&groups, 0, kind_of), (1, 7));
        // The inner call's parens are the first pair.
        assert_eq!(group_span(&groups, 1, kind_of), (2, 2));
        // The array and the object literal are their own groups.
        assert_eq!(group_span(&groups, 3, kind_of), (4, 4));
        assert_eq!(group_span(&groups, 5, kind_of), (6, 6));
        // The closing token of the outer group starts a new (empty) span.
        assert_eq!(group_span(&groups, 7, kind_of), (8, 8));
    }

    #[test]
    fn group_span_of_an_unclosed_group_runs_to_the_end() {
        let items = [
            TokenKind::LParen,
            TokenKind::Ident,
            TokenKind::LBracket,
            TokenKind::RBracket,
        ];
        assert_eq!(group_span(&items, 0, |kind| *kind), (1, 4));
        assert_eq!(group_span(&items, 2, |kind| *kind), (3, 3));
        // An opener at the very end has nothing to close.
        assert_eq!(group_span(&items, 3, |kind| *kind), (4, 4));
    }

    #[test]
    fn group_span_of_an_empty_or_out_of_range_open_is_the_empty_span() {
        let items = [TokenKind::Ident, TokenKind::Semi];
        // An item that is not an opener matches as a brace group, so the span
        // starts after it and ends at the end of the slice.
        assert_eq!(group_span(&items, 0, |kind| *kind), (1, 2));
        assert_eq!(group_span(&items, 5, |kind| *kind), (6, 2));
        assert_eq!(group_span::<TokenKind>(&[], 0, |kind| *kind), (1, 0));
    }

    #[test]
    fn group_span_serves_a_non_lexer_slice_through_its_kind_projection() {
        // The CST-token callers (`analysis::body::Tok`) hold a token struct
        // whose kind is not the first field, so the walk takes a projection.
        struct Item {
            text: &'static str,
            kind: TokenKind,
        }
        let items = [
            Item {
                text: "{",
                kind: TokenKind::LBrace,
            },
            Item {
                text: "x",
                kind: TokenKind::Ident,
            },
            Item {
                text: "}",
                kind: TokenKind::RBrace,
            },
            Item {
                text: ";",
                kind: TokenKind::Semi,
            },
        ];
        let (open, close) = group_span(&items, 0, |item| item.kind);
        assert_eq!(open, 1);
        assert_eq!(items[close].text, "}");
    }

    #[test]
    fn unquote_string_strips_one_matching_pair_and_decodes_escapes() {
        assert_eq!(&*unquote_string("'value'"), "value");
        assert_eq!(&*unquote_string("\"value\""), "value");
        assert_eq!(&*unquote_string("'a\\nb'"), "a\nb");
        assert_eq!(&*unquote_string("'\\x41\\x42'"), "AB");
        assert_eq!(&*unquote_string("'\\u0041'"), "A");
        assert_eq!(&*unquote_string("'\\q'"), "q");
        assert_eq!(&*unquote_string("'tail\\'"), "tail\\");
        assert_eq!(&*unquote_string("''"), "");
    }

    #[test]
    fn unquote_string_leaves_unquoted_and_malformed_tokens_alone() {
        assert_eq!(&*unquote_string("value"), "value");
        assert_eq!(
            &*unquote_string("\"abc"),
            "\"abc",
            "unterminated keeps its quote"
        );
        assert_eq!(&*unquote_string("'"), "'");
        assert_eq!(&*unquote_string(""), "");
        assert_eq!(
            &*unquote_string("\"mismatched'"),
            "mismatched",
            "one quote at each end is enough; the two need not match"
        );
        assert_eq!(
            &*unquote_string("a\\nb"),
            "a\\nb",
            "an unquoted token is already its own value"
        );
    }

    #[test]
    fn strip_quotes_keeps_escapes_and_needs_a_matching_pair() {
        assert_eq!(&*strip_quotes("'./lib'"), "./lib");
        assert_eq!(&*strip_quotes("\"./lib\""), "./lib");
        assert_eq!(&*strip_quotes("''"), "");
        // The imports-only contract: an escape is **not** decoded.
        assert_eq!(
            &*strip_quotes("'./a\\u0062'"),
            "./a\\u0062",
            "a specifier is resolved as the source spells it"
        );
        // No matching pair: returned unchanged, byte for byte.
        assert_eq!(&*strip_quotes("\"abc"), "\"abc");
        assert_eq!(&*strip_quotes("value"), "value");
        assert_eq!(&*strip_quotes("'"), "'");
        assert_eq!(&*strip_quotes(""), "");
        assert_eq!(&*strip_quotes("\"mismatched'"), "mismatched");
    }

    #[test]
    fn strip_quotes_unconditional_matches_the_parser_outline() {
        assert_eq!(strip_quotes_unconditional("'./lib'"), "./lib");
        assert_eq!(strip_quotes_unconditional("\"./lib\""), "./lib");
        assert_eq!(strip_quotes_unconditional("''"), "");
        // The parser contract: the first and last byte go whatever they are.
        assert_eq!(
            strip_quotes_unconditional("\"abc"),
            "ab",
            "an unterminated string loses its opening quote here (and its last byte, which is \
             content), unlike strip_quotes"
        );
        assert_eq!(strip_quotes_unconditional("value"), "alu");
        assert_eq!(
            strip_quotes_unconditional("'"),
            "",
            "shorter than two bytes"
        );
        assert_eq!(strip_quotes_unconditional(""), "");
    }

    /// the byte-per-end cut never lands inside a multi-byte
    /// character. A cut that would is replaced by keeping that character
    /// whole, and every token whose old cuts were on boundaries still yields
    /// byte-identical output (closed multi-byte literals included).
    #[test]
    fn strip_quotes_unconditional_cuts_stay_on_char_boundaries() {
        // Unterminated literal ending in an emoji / accented char: these used
        // to panic (`end byte index … is not a char boundary`).
        assert_eq!(strip_quotes_unconditional("'ab🚀"), "ab🚀");
        assert_eq!(strip_quotes_unconditional("'🚀"), "🚀");
        assert_eq!(strip_quotes_unconditional("'é"), "é");
        // Multi-byte at the *front* used to panic too (start index 1).
        assert_eq!(strip_quotes_unconditional("🚀abc"), "🚀ab");
        assert_eq!(strip_quotes_unconditional("é"), "é");
        assert_eq!(strip_quotes_unconditional("🚀"), "🚀");
        // Closed multi-byte literals keep the byte-for-byte old answer — the
        // end bytes are ASCII quotes, so the cuts are boundaries anyway.
        assert_eq!(strip_quotes_unconditional("'é'"), "é");
        assert_eq!(strip_quotes_unconditional("\"🚀\""), "🚀");
    }

    /// The three contracts disagree on the same inputs, and each keeps its own
    /// answer: this is the divergence the module docs name, pinned so a
    /// "cleanup" that silently unifies them reddens here.
    ///
    /// The last three rows are the corpus: unterminated literals
    /// ending in a multi-byte character. The two reader contracts return them
    /// unchanged (the tail byte is not a quote); the parser outline loses the
    /// opening quote but keeps the multi-byte tail whole instead of panicking
    /// mid-character.
    #[test]
    fn the_three_string_contracts_diverge_deliberately() {
        for (token, body, imports_only, parser) in [
            ("'./lib'", "./lib", "./lib", "./lib"),
            ("'a\\nb'", "a\nb", "a\\nb", "a\\nb"),
            ("\"abc", "\"abc", "\"abc", "ab"),
            ("value", "value", "value", "alu"),
            ("'", "'", "'", ""),
            ("'ab🚀", "'ab🚀", "'ab🚀", "ab🚀"),
            ("'🚀", "'🚀", "'🚀", "🚀"),
            ("'é", "'é", "'é", "é"),
        ] {
            assert_eq!(&*unquote_string(token), body, "body contract: {token}");
            assert_eq!(&*strip_quotes(token), imports_only, "imports-only: {token}");
            assert_eq!(
                strip_quotes_unconditional(token),
                parser,
                "parser outline: {token}"
            );
        }
    }

    ///  end to end: the parser's import-clause `string_value` used
    /// to panic inside a plain whole-file parse of an unterminated multi-byte
    /// specifier. The parse must finish and the damaged literal must surface
    /// as the existing lex diagnostic, not an abort.
    #[test]
    fn unterminated_multibyte_import_specifiers_parse_without_panicking() {
        for source in [
            "import { h } from 'ab🚀",
            "import { h } from '🚀",
            "import { h } from 'é",
        ] {
            let parsed = parse_with_config(source, ParseConfig::arkts());
            assert!(
                parsed.errors.iter().any(|error| {
                    error.kind == Some(crate::error::SyntaxErrorKind::LexUnterminatedString)
                }),
                "the unterminated literal must stay a diagnostic, not a panic: {source:?} \
                 (errors: {:?})",
                parsed.errors
            );
        }
    }

    #[test]
    fn walks_stay_iterative_on_a_chain_thousands_of_nodes_deep() {
        // The parser builds `a.b.c…` with a loop, so the tree is deep without
        // any parser recursion. A recursive walk would overflow the stack the
        // test thread runs on; this one must simply finish.
        let members = 6000;
        let source = format!("const value = {}b;", "a.".repeat(members));
        let parsed = parse_with_config(&source, ParseConfig::arkts());
        let tokens = significant_tokens(&parsed.green, TextPosition::new(0));
        assert_eq!(tokens.len(), 5 + members * 2, "const value = a . a . … b ;");
        assert_eq!(tokens[0].0.text(), "const");
        assert_eq!(tokens.last().expect("last").0.text(), ";");
        assert!(first_significant_token(&parsed.green, TextPosition::new(0)).is_some());
        assert!(direct_child_nodes(&parsed.green).count() > 0);
        let chain = find(&parsed.green, SyntaxKind::MemberExpression);
        assert!(
            significant_tokens(&chain, TextPosition::new(0)).len() == members * 2 + 1,
            "the deepest member chain holds every member"
        );
    }

    /// The `(kind, text)` pair the three call sites hand to
    /// [`import_type_modifier`], taken from real parsed source rather than
    /// assembled by hand: the parser's `nth_kind(1).zip(nth_text(1))` and the
    /// two analysis readers' `kind(index + 1).zip(word(index + 1))` all ask the
    /// same adjacency question over the significant-token stream, so one
    /// extraction here speaks for all three.
    fn token_after_type(source: &str) -> Option<(TokenKind, String)> {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let tokens = significant_tokens(&parsed.green, TextPosition::new(0));
        let at = tokens
            .iter()
            .position(|(token, _)| token.text() == "type")
            .unwrap_or_else(|| panic!("no `type` token in {source}"));
        let (token, _) = tokens.get(at + 1)?;
        match token.kind() {
            SyntaxKind::Token(kind) => Some((kind, token.text().to_string())),
            _ => None,
        }
    }

    /// The shared decision over real source, exactly as a call site reaches it.
    fn type_modifier_decision(source: &str) -> bool {
        let after = token_after_type(source);
        import_type_modifier(
            after.as_ref().map(|(kind, text)| (*kind, text.as_str())),
            crate::keyword::can_start_binding,
        )
    }

    #[test]
    fn the_import_type_modifier_decision_covers_its_four_shapes() {
        // `type {` — a named-import clause continues.
        assert_eq!(
            token_after_type("import type { A } from './x';"),
            Some((TokenKind::LBrace, "{".to_string()))
        );
        assert!(type_modifier_decision("import type { A } from './x';"));
        // `type *` — a namespace import continues.
        assert_eq!(
            token_after_type("import type * as ns from './x';"),
            Some((TokenKind::Star, "*".to_string()))
        );
        assert!(type_modifier_decision("import type * as ns from './x';"));
        // `type X` — a binding identifier continues.
        assert_eq!(
            token_after_type("import type X from './x';"),
            Some((TokenKind::Ident, "X".to_string()))
        );
        assert!(type_modifier_decision("import type X from './x';"));
        // `type from '…'` — `type` *is* the default binding.
        assert_eq!(
            token_after_type("import type from './x';"),
            Some((TokenKind::Ident, "from".to_string()))
        );
        assert!(!type_modifier_decision("import type from './x';"));
    }

    #[test]
    fn a_reserved_word_after_type_is_not_a_continuation() {
        // The shape the parser-side guard exists for: `type` at a newline
        // before a declaration keyword is the reference's recovered
        // `ImportEqualsDeclaration` named `type`, not a modifier — the clause
        // ends, and the following statement stays its own item. Accepting it
        // would sweep the whole declaration into the import.
        for keyword in ["export", "const", "enum", "function", "return"] {
            let source = format!("import type\n{keyword} x = 1;\n");
            assert_eq!(
                token_after_type(&source),
                Some((TokenKind::Ident, keyword.to_string())),
                "{keyword} is an identifier-classified token"
            );
            assert!(
                !type_modifier_decision(&source),
                "`type` before `{keyword}` is not a modifier"
            );
            // The guard, not `from`, is what rejects it: were the reserved-word
            // test dropped the keyword would read as the clause's default name.
            assert!(
                import_type_modifier(
                    token_after_type(&source)
                        .as_ref()
                        .map(|(kind, text)| (*kind, text.as_str())),
                    |_| true,
                ),
                "without the table `{keyword}` alone would not reject the modifier"
            );
        }
        // A comma also ends the clause (`import type, { a } from './x'` binds a
        // default named `type`), and so does the end of the clause.
        assert_eq!(
            token_after_type("import type, { a } from './x';"),
            Some((TokenKind::Comma, ",".to_string()))
        );
        assert!(!type_modifier_decision("import type, { a } from './x';"));
        assert_eq!(token_after_type("import type"), None);
        assert!(!import_type_modifier(
            None,
            crate::keyword::can_start_binding
        ));
    }

    /// The element tokens after an inline `type`, as the two call sites hand
    /// them to [`inline_type_modifier`]: the significant tokens up to the
    /// element's boundary, then `None`.
    fn inline_tokens_after_type(element: &[&str]) -> Vec<(TokenKind, String)> {
        element
            .iter()
            .map(|word| {
                let kind = match *word {
                    "," => TokenKind::Comma,
                    "}" => TokenKind::RBrace,
                    _ => TokenKind::Ident,
                };
                (kind, (*word).to_string())
            })
            .collect()
    }

    fn inline_type_modifier_decision(element: &[&str]) -> bool {
        let tokens = inline_tokens_after_type(element);
        inline_type_modifier(|index| tokens.get(index).map(|(kind, text)| (*kind, text.as_str())))
    }

    /// The reference's disambiguation of an inline `type`, over the shapes the
    /// parser's outline and the clause walk must agree on. Each row is the
    /// element's token sequence *after* `type` (so `["X"]` is `{ type X }`).
    #[test]
    fn the_inline_type_modifier_is_the_element_name_only_when_the_element_is_just_type() {
        for (element, want) in [
            (vec!["X"], true),
            (vec!["X", "as", "Y"], true),
            (vec!["type"], true),
            (vec!["as"], true),
            (vec!["as", "as", "as"], true),
            (vec![], false),
            (vec!["as", "Y"], false),
            (vec!["as", "as"], false),
        ] {
            assert_eq!(
                inline_type_modifier_decision(&element),
                want,
                "element after `type`: {element:?}"
            );
        }
    }
}
