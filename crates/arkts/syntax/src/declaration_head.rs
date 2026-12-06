//! The declaration-start lookahead: one table for "can this token open a
//! declaration?", and the semicolon-less declaration end that table implies.
//!
//! The parser asks the question while it finishes a **bodyless** declaration —
//! an `import`/`export` clause, a type alias, an ambient (`declare`) function or
//! field signature. Such a declaration may end at a `;`, at a closer, at end of
//! file, or at the line break before the next declaration head
//! (`parser/item.rs::parse_function`'s `parseFunctionBlockOrSemicolon` arm and
//! `parser/statement.rs::finish_statement`); the last arm is what makes
//! `export declare function expect(…): Assert` followed by a newline and
//! `export declare function describe(…)` two declarations instead of one.
//!
//! A **reader** above the parser asks the same question of the same token when
//! it delimits a declaration's type region: is the written type complete here
//! because the declaration ended? `features/navigation::type_annotation`'s
//! `written_type_ends_before` is that caller. The table lives here so the two
//! answers cannot drift: `@ohos/hypium` 1.0.25 ships exactly that semicolon-less
//! shape (`index.ets`:93 and `index.d.ts`:97, the lines the server's hover
//! reports), and the read side did not accept the declaration-ending line break
//! as the end of the result type, so every member reached through `expect(…)`
//! answered nothing.
//!
//! The table is the reference's declaration-start set, not a new grammar: the
//! words the parser already treats as a declaration head plus the `name:`,
//! `name=`, `name(`, `name<`, `name?`/`name!` and `name;` shapes a member or a
//! declaration head can spell.

use crate::lexer::{Token, TokenKind};

/// The token's source text; empty when the range is not on a character boundary
/// (which the lexer never produces), so a damaged run names no declaration.
fn token_text<'t>(source: &'t str, token: &Token) -> &'t str {
    let start = usize::from(token.range.start());
    let end = usize::from(token.range.end());
    source.get(start..end).unwrap_or_default()
}

/// Whether the token at `index` can open a **declaration**: a decorator or a
/// generator star, one of the declaration keywords, or a name followed by the
/// punctuation a declaration or member head puts after it.
///
/// `false` for a token that cannot start one — including every token that
/// continues a written type (`|`, `&`, `<`, `[`, `.`, `?`, `=>`) — so a caller
/// that stops a type region here never cuts a type in half.
pub fn starts_declaration(tokens: &[Token], source: &str, index: usize) -> bool {
    let Some(token) = tokens.get(index) else {
        return false;
    };
    if matches!(token.kind, TokenKind::At | TokenKind::Star) {
        return true;
    }
    if matches!(
        token_text(source, token),
        "import"
            | "export"
            | "const"
            | "let"
            | "var"
            | "function"
            | "class"
            | "struct"
            | "interface"
            | "enum"
            | "namespace"
            | "module"
            | "type"
            | "declare"
            | "abstract"
            | "async"
            | "public"
            | "private"
            | "protected"
            | "static"
            | "readonly"
            | "override"
            | "accessor"
            | "get"
            | "set"
    ) {
        return true;
    }
    matches!(token.kind, TokenKind::Ident | TokenKind::PrivateIdent)
        && matches!(
            tokens.get(index + 1).map(|next| next.kind),
            Some(
                TokenKind::Colon
                    | TokenKind::Eq
                    | TokenKind::Semi
                    | TokenKind::LParen
                    | TokenKind::Lt
                    | TokenKind::Question
                    | TokenKind::Exclamation
            )
        )
}

/// Whether the token at `index` is a place a **semicolon-less declaration may
/// end**: end of file, or a line break before the next declaration head — the
/// automatic-semicolon-insertion boundary the parser accepts when it finishes a
/// declaration (`parser/statement.rs::finish_statement` and the
/// `parseFunctionBlockOrSemicolon` arm of
/// [`parse_function`](crate::parser)).
///
/// The line-break arm is the one a reader needs: a `;` / `}` / `)` / `,` / `=`
/// terminator is already a token a type region stops at, while the end of an
/// ambient declaration is only visible as "the next declaration starts on a new
/// line".
pub fn ends_declaration(tokens: &[Token], source: &str, index: usize) -> bool {
    let Some(token) = tokens.get(index) else {
        return true;
    };
    if token.kind == TokenKind::Eof {
        return true;
    }
    has_line_break_before(tokens, source, index) && starts_declaration(tokens, source, index)
}

/// Whether a line break separates the token before `index` from the token at
/// `index` — the reference's `hasLineBreakBefore`, read off the trivia between
/// two token ranges. A leading token has no previous token and no line break.
fn has_line_break_before(tokens: &[Token], source: &str, index: usize) -> bool {
    let Some(token) = tokens.get(index) else {
        return false;
    };
    let start = usize::from(token.range.start());
    let previous_end = index
        .checked_sub(1)
        .and_then(|previous| tokens.get(previous))
        .map_or(start, |previous| usize::from(previous.range.end()));
    source
        .get(previous_end.min(start)..start)
        .is_some_and(|trivia| trivia.contains(['\n', '\r']))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::lex;

    /// The `(starts_declaration, ends_declaration)` answer for the first token
    /// spelling `needle`.
    fn answers(source: &str, needle: &str) -> (bool, bool) {
        let tokens = lex(source).tokens;
        let index = tokens
            .iter()
            .position(|token| token.kind != TokenKind::Eof && token_text(source, token) == needle)
            .unwrap_or_else(|| panic!("{needle:?} is not in {source:?}"));
        (
            starts_declaration(&tokens, source, index),
            ends_declaration(&tokens, source, index),
        )
    }

    /// Every declaration keyword and every member/declaration head shape opens
    /// a declaration; a type-continuation token never does.
    #[test]
    fn the_table_reads_declaration_heads_and_refuses_type_continuations() {
        for word in [
            "import",
            "export",
            "const",
            "let",
            "var",
            "function",
            "class",
            "struct",
            "interface",
            "enum",
            "namespace",
            "module",
            "type",
            "declare",
            "abstract",
            "async",
            "public",
            "private",
            "protected",
            "static",
            "readonly",
            "override",
            "accessor",
            "get",
            "set",
        ] {
            assert!(
                answers(&format!("x {} y", word), word).0,
                "`{word}` opens a declaration"
            );
        }
        for shape in ["m(x: T)", "x: number", "x = 1", "x;", "f<T>()", "x?", "x!"] {
            let needle = shape
                .split(['(', ':', '=', ';', '<', '?', '!'])
                .next()
                .unwrap_or(shape)
                .trim();
            let source = format!("a\n{shape}");
            assert!(
                answers(&source, needle).0,
                "`{shape}` has a declaration head"
            );
        }
        for continuation in ["|", "&"] {
            let source = format!("type A = B\n{continuation} C");
            assert!(
                !answers(&source, continuation).0,
                "`{continuation}` continues a type"
            );
        }
        // A name followed by `(` is a declaration head (`foo()`); the same
        // name followed by a name is not.
        assert!(answers("a\nfoo()", "foo").0);
        assert!(!answers("a\nfoo bar", "foo").0);
    }

    /// Only end of file and a line break before a declaration head end a
    /// declaration; a same-line token does not.
    #[test]
    fn only_end_of_file_or_a_line_break_ends_a_declaration() {
        let source = "declare function f(): T";
        let tokens = lex(source).tokens;
        assert!(ends_declaration(&tokens, source, tokens.len() - 1));

        let source = "declare function f(): T\nexport declare function g(): U";
        assert!(answers(source, "export").1);
        assert!(!answers(source, "declare").1);
        assert!(!answers(source, "function").1);

        let source = "declare function f(): T const x = 1;";
        assert!(!answers(source, "const").1);
    }
}
