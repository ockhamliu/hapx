//! The single caret entry for the feature layer (`R2-CARET-SINGLE-ENTRY`).
//!
//! **Contract.** Inside `src/features/`, this module is the only place that
//!
//! * turns an LSP [`lsp_types::Position`] into an internal byte offset — always
//!   through [`crate::text::LineIndex`], which clamps an out-of-range position
//!   to the text's ends instead of panicking and owns the UTF-16 character
//!   counting — and
//! * lexes a document: one lex per document per request, through [`Lexer`].
//!
//! `tests/architecture/layer_guard.rs` pins both halves. The only other module of
//! `features/` that converts positions is [`super::lsp_projection`], which is
//! the *other* direction (byte offset → LSP range, the adapter edge);
//! `navigation.rs` still carries its own offset conversion and token memo and
//! is recorded there with a task ID (see the residuals below).
//!
//! The caret answers the position/token questions each feature would otherwise
//! answer for itself (`hover`, `code_action`, `completion` and
//! `signature_help` all read this entry):
//!
//! * [`Caret::offset`] — the clamped byte offset of the position.
//! * [`Caret::token`] — the token the caret sits in or **directly after**: a
//!   caret at the end of a word (before punctuation, the shape editors report)
//!   still belongs to that word. The lexer's zero-width end-of-file token *is*
//!   at the caret, so at the very end of a file ending in an identifier the
//!   caret sits on `Eof`, not on that identifier.
//! * [`Caret::prefix_token`] — the token the caret is *extending*: the one it
//!   sits strictly inside, else the one ending exactly at it, else the one it
//!   **starts**. The token starting at the caret answers only when it is text
//!   the caret appends to — a name or a literal — so at `window.|)` the `.`
//!   ending there is extended rather than the `)` starting there. That
//!   is the prefix completion filters by, and the receiver of a member request
//!   typed at the end of a file (`foo.bar|`) or just before punctuation. The
//!   zero-width end-of-file token never answers it.
//! * [`Caret::token_before`] — the token the caret *follows* when it extends
//!   none: the last non-zero-width token ending at or before it, trivia
//!   skipped. That is what a member request in whitespace reads
//!   (`window. |)`).
//! * [`Caret::word`] — the identifier-classified token at the caret, reserved
//!   words included; [`Caret::identifier`] — the same token with the
//!   reserved-word policy applied ([`is_reserved_word`]), which is what
//!   navigation resolves.
//! * [`byte_range`] — the byte range an LSP range covers, the one
//!   position → offset conversion a feature needs for a span rather than a
//!   caret (document highlight maps occurrence ranges back through it).
//!
//! # Residuals
//!
//! * `navigation.rs` still carries its own copy of the offset conversion and its
//!   own token memo; folding it onto this entry is `R2-FEATURE-NAV-SPLIT`.
//! * the **string-key** rule (`b['run']`) stays in `navigation.rs` beside its
//!   only consumer, the anchor: no writable consumer reads a string key
//!   (completion, hover, signature help and the code action all answer `None`
//!   inside string text), so a copy here would be dead code.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::syntax::{Lexed, Token, TokenKind, lex};
use crate::text::{LineIndex, TextPosition, TextRange, document::Document};

/// The identifier token under a caret: the source text it spells and the byte
/// range it covers.
pub(crate) struct Identifier {
    pub(crate) text: String,
    pub(crate) range: TextRange,
}

/// The token a caret sits on: its index in the caret's token stream, and
/// whether the caret is *inside* it (`false` when the token ends exactly at the
/// caret).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TokenAt {
    pub(crate) index: usize,
    pub(crate) contains: bool,
}

/// The per-request lexer memo: every document is lexed at most once per
/// request, whatever the number of questions asked about its tokens.
///
/// A request holds one [`super::request::RequestContext`], which owns one
/// `Lexer`; the memo never outlives the request, and the request's snapshot is
/// frozen, so one document URI names one text for the memo's whole lifetime.
#[derive(Default)]
pub(crate) struct Lexer {
    cache: RefCell<HashMap<String, Rc<Lexed>>>,
}

impl Lexer {
    pub(crate) fn new() -> Lexer {
        Lexer::default()
    }

    /// The lexed tokens and errors of `doc`, memoized for the request.
    pub(crate) fn lexed(&self, doc: &Document) -> Rc<Lexed> {
        if let Some(cached) = self.cache.borrow().get(doc.uri()) {
            return Rc::clone(cached);
        }
        let lexed = Rc::new(lex(doc.text()));
        self.cache
            .borrow_mut()
            .insert(doc.uri().to_string(), Rc::clone(&lexed));
        lexed
    }

    /// The caret at `position` in `doc`.
    pub(crate) fn caret<'d>(&self, doc: &'d Document, position: lsp_types::Position) -> Caret<'d> {
        Caret {
            document: doc,
            offset: offset(doc, position),
            lexed: self.lexed(doc),
        }
    }
}

/// The clamped byte offset of an LSP `position` in `doc`.
///
/// The conversion half of [`Lexer::caret`], for a caller that needs the offset
/// alone and would not read the token stream that method pays to lex — the
/// definition feature's module-specifier reader, which asks the item tree's
/// recorded clause spans. Keeping the conversion here is what preserves the
/// single-entry invariant `tests/architecture/layer_guard.rs` pins: this module still owns
/// every position → offset conversion of the feature layer.
pub(crate) fn offset(doc: &Document, position: lsp_types::Position) -> TextPosition {
    doc.line_index().offset(doc.text(), position)
}

/// Where a request's position landed: the document, the clamped byte offset,
/// and the request's memoized token stream.
pub(crate) struct Caret<'d> {
    document: &'d Document,
    offset: TextPosition,
    lexed: Rc<Lexed>,
}

impl Caret<'_> {
    /// The document's text.
    pub(crate) fn text(&self) -> &str {
        self.document.text()
    }

    /// The clamped byte offset of the position ([`crate::text::LineIndex`]
    /// clamps an out-of-range line or character, so no position can panic).
    pub(crate) fn offset(&self) -> TextPosition {
        self.offset
    }

    /// The document's tokens, in source order (including the zero-width
    /// end-of-file token).
    pub(crate) fn tokens(&self) -> &[Token] {
        &self.lexed.tokens
    }

    /// The token the caret sits in, else the last token ending exactly at it —
    /// zero-width tokens included. See the module doc for why the zero-width
    /// end-of-file token wins that fallback here, and [`Self::prefix_token`] for
    /// the boundary question completion asks instead.
    pub(crate) fn token(&self) -> Option<TokenAt> {
        token_at(self.tokens(), self.offset)
    }

    /// The token the caret is *extending*: the token it sits strictly inside,
    /// else the last token ending exactly at it, else the token starting at it.
    /// `None` in a gap between tokens with nothing ending before it.
    ///
    /// **Not [`Self::token`]'s boundary rule, and the two must not be merged.**
    /// `token` answers the token a caret sits **at the start of** —
    /// `pick|(2)` names `(`, which is what hover and navigation resolve, and the
    /// right-boundary question has its own answer in
    /// [`Self::identifier_ending_here`]. Completion asks the opposite question:
    /// the token the caret appends to. A caret at `window.|` sits at the start
    /// of `)` and at the end of the `.` alike, and what it extends is the `.`;
    /// reading `)` there turned the member request into a scope request and
    /// offered the keyword list instead of the receiver's members. At
    /// `window.x` the two questions agree, because the `x` starting at the caret
    /// is a name the caret appends to rather than punctuation it merely follows
    /// ([`carries_text`]). The zero-width end-of-file token never answers either
    /// question here, so a file ending in an identifier still answers that
    /// identifier.
    pub(crate) fn prefix_token(&self) -> Option<TokenAt> {
        extending_token(self.tokens(), self.offset)
    }

    /// The last non-zero-width token ending at or before the caret, trivia
    /// skipped: the token the caret *follows* when it extends none — a caret in
    /// whitespace or at the start of a line. `None` before the first token.
    ///
    /// This is the companion question of [`Self::prefix_token`] for a caret in a
    /// gap: `window. |)` extends no token at all, and the member access it sits
    /// in is the `.` this answers.
    pub(crate) fn token_before(&self) -> Option<TokenAt> {
        token_before(self.tokens(), self.offset)
    }

    /// The identifier-classified token at the caret, reserved words included.
    /// `None` for any other token kind (a string or comment is not an
    /// identifier to the lexer) and for a caret in a gap between tokens.
    pub(crate) fn word(&self) -> Option<Identifier> {
        let at = self.token()?;
        let token = &self.tokens()[at.index];
        if token.kind != TokenKind::Ident {
            return None;
        }
        let start = u32::from(token.range.start()) as usize;
        let end = u32::from(token.range.end()) as usize;
        let word = self.text().get(start..end)?;
        Some(Identifier {
            text: word.to_string(),
            range: token.range,
        })
    }

    /// The non-reserved identifier token at the caret, if any: [`Self::word`]
    /// with the reserved-word policy applied.
    pub(crate) fn identifier(&self) -> Option<Identifier> {
        let identifier = self.word()?;
        if is_reserved_word(&identifier.text) {
            return None;
        }
        Some(identifier)
    }

    /// The identifier token the caret sits **directly after**: the non-reserved
    /// identifier whose range ends exactly at the caret.
    ///
    /// [`Self::identifier`] answers the token the caret *contains*, else the one
    /// it directly follows — but a token that **starts** at the caret wins that
    /// read (`pick|(2)` names `(`, not `pick`), so an identifier's right
    /// boundary is a question of its own. The navigation anchor asks this beside
    /// [`Self::identifier`], which is what makes the right-boundary caret
    /// and the start caret resolve the same token. The zero-width end-of-file
    /// token never answers, so a file ending in an identifier still names that
    /// identifier at its very end.
    pub(crate) fn identifier_ending_here(&self) -> Option<Identifier> {
        let index = self.tokens().iter().rposition(|token| {
            token.kind == TokenKind::Ident
                && token.range.end() == self.offset
                && token.range.start() < token.range.end()
        })?;
        let token = &self.tokens()[index];
        let start = u32::from(token.range.start()) as usize;
        let end = u32::from(token.range.end()) as usize;
        let text = self.text().get(start..end)?.to_string();
        (!is_reserved_word(&text)).then_some(Identifier {
            text,
            range: token.range,
        })
    }
}

/// The byte range an LSP range covers in `text`; `None` for an empty span or a
/// range the line index cannot map (a recovery-produced span). Both ends are
/// clamped, so no range can panic.
pub(crate) fn byte_range(
    index: &LineIndex,
    text: &str,
    range: lsp_types::Range,
) -> Option<TextRange> {
    let start = index.offset(text, range.start);
    let end = index.offset(text, range.end);
    (start < end).then(|| TextRange::new(start, end))
}

/// The byte range an LSP range covers, mapped **strictly**: only a range whose
/// endpoints the text actually contains is answered. Unlike [`byte_range`], a
/// line past the last one and a character inside a surrogate pair are refused
/// rather than clamped onto the nearest text, because a span that guessed would
/// make a query colour or resolve text the client did not name. The one clamp
/// the specification defines — a `character` past the end of a line resolves to
/// the line's length — is still accepted, exactly as
/// [`LineIndex::offset_exact`] defines it.
pub(crate) fn strict_byte_range(
    index: &LineIndex,
    text: &str,
    range: lsp_types::Range,
) -> Option<TextRange> {
    let start = index.offset_exact(text, range.start)?.offset();
    let end = index.offset_exact(text, range.end)?.offset();
    (start < end).then(|| TextRange::new(start, end))
}

/// The token the caret sits in, else the last token ending exactly at it —
/// zero-width tokens included, the boundary rule of [`Caret::token`].
fn token_at(tokens: &[Token], offset: TextPosition) -> Option<TokenAt> {
    let offset = u32::from(offset) as usize;
    let mut ending = None;
    for (index, token) in tokens.iter().enumerate() {
        let start = u32::from(token.range.start()) as usize;
        let end = u32::from(token.range.end()) as usize;
        if start <= offset && offset < end {
            return Some(TokenAt {
                index,
                contains: true,
            });
        }
        if end == offset {
            ending = Some(index);
        }
        if start > offset {
            break;
        }
    }
    ending.map(|index| TokenAt {
        index,
        contains: false,
    })
}

/// The token the caret is *extending*, the boundary rule of
/// [`Caret::prefix_token`]: strictly inside wins outright, then the last token
/// ending exactly at the caret, and the token starting at it — which is the
/// answer only when nothing ends there, or when what starts there is the text
/// itself rather than the punctuation after it ([`carries_text`]).
fn extending_token(tokens: &[Token], offset: TextPosition) -> Option<TokenAt> {
    let offset = u32::from(offset) as usize;
    let mut ending = None;
    for (index, token) in tokens.iter().enumerate() {
        let start = u32::from(token.range.start()) as usize;
        let end = u32::from(token.range.end()) as usize;
        if end == offset && start < end {
            ending = Some(index);
        }
        if start <= offset && offset < end {
            // At the caret's own start a token merely *begins*. Whether it is
            // the token being extended depends on what it carries: a name or a
            // literal is the text the caret appends to, while punctuation is
            // only *followed* — and then the token ending exactly at the offset
            // is the one being extended past it. The break at a later start
            // means no such token can follow.
            if start == offset
                && let Some(ending) = ending
                && !carries_text(token.kind)
            {
                return Some(TokenAt {
                    index: ending,
                    contains: false,
                });
            }
            return Some(TokenAt {
                index,
                contains: true,
            });
        }
        if start > offset {
            break;
        }
    }
    ending.map(|index| TokenAt {
        index,
        contains: false,
    })
}

/// Whether a token carries the text a caret at its start is *extending*: a name
/// or a literal, which the caret appends to. Punctuation carries none.
///
/// This is the one classification [`extending_token`] needs, and it is what
/// keeps the two boundary carets apart: at `window.|)` the `)` starts where the
/// `.` ends and the `.` wins, while at `window.x` the `x` starts there
/// and wins — the name is the prefix a client replaces, the punctuation is not
/// text at all.
fn carries_text(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Ident
            | TokenKind::PrivateIdent
            | TokenKind::Number
            | TokenKind::BigInt
            | TokenKind::String
            | TokenKind::Regex
            | TokenKind::Template
            | TokenKind::TemplateHead
            | TokenKind::TemplateMiddle
            | TokenKind::TemplateTail
    )
}

/// The last non-zero-width token ending at or before the caret, the question of
/// [`Caret::token_before`].
fn token_before(tokens: &[Token], offset: TextPosition) -> Option<TokenAt> {
    let offset = u32::from(offset) as usize;
    let mut before = None;
    for (index, token) in tokens.iter().enumerate() {
        let start = u32::from(token.range.start()) as usize;
        let end = u32::from(token.range.end()) as usize;
        if start > offset {
            break;
        }
        if end <= offset && start < end {
            before = Some(index);
        }
    }
    before.map(|index| TokenAt {
        index,
        contains: false,
    })
}

/// Reserved words that never navigate, even though the lexer classifies them
/// as `TokenKind::Ident`: ECMAScript and strict-mode reserved words plus the
/// ArkTS declaration keywords. Contextual keywords that may name symbols in
/// ArkTS (`type`, `as`, `get`, `set`, `async`, ...) are intentionally absent
/// so ordinary identifiers keep working.
///
/// **Not the same table as `crate::syntax::keyword::reserved_word`**, and the
/// two must not be merged. That one is the scanner's table and answers "can
/// this word *be* a binding identifier?", so it is the smaller set: `let`,
/// `yield`, `interface`, `static`, `namespace`, `await` are all absent because
/// they bind fine. This one answers "may this word be *navigated to*?" and adds
/// exactly those words — a caret on `interface` or `static` must not offer
/// go-to-definition even though the lexer classifies the token as an
/// identifier. Each table is right for its own question; sharing one would
/// change behaviour on one of the two sides (task
/// `R1-IMPORT-TYPE-MODIFIER-SINGLE-SOURCE` records the pair deliberately).
pub(crate) fn is_reserved_word(word: &str) -> bool {
    matches!(
        word,
        "break"
            | "case"
            | "catch"
            | "class"
            | "const"
            | "continue"
            | "debugger"
            | "default"
            | "delete"
            | "do"
            | "else"
            | "enum"
            | "export"
            | "extends"
            | "false"
            | "finally"
            | "for"
            | "function"
            | "if"
            | "import"
            | "implements"
            | "in"
            | "instanceof"
            | "interface"
            | "let"
            | "new"
            | "null"
            | "package"
            | "private"
            | "protected"
            | "public"
            | "return"
            | "static"
            | "struct"
            | "super"
            | "switch"
            | "this"
            | "throw"
            | "true"
            | "try"
            | "typeof"
            | "var"
            | "void"
            | "while"
            | "with"
            | "yield"
            | "await"
            | "namespace"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caret<'d>(doc: &'d Document, character: u32) -> Caret<'d> {
        Lexer::new().caret(doc, lsp_types::Position { line: 0, character })
    }

    #[test]
    fn the_caret_belongs_to_the_token_it_sits_in_or_directly_after() {
        let doc = Document::new("file:///workspace/a.ets", 1, "const alpha = beta;");
        for character in [6u32, 8, 10] {
            let hit = caret(&doc, character).word().expect("word under caret");
            assert_eq!(hit.text, "alpha");
            assert_eq!(u32::from(hit.range.start()), 6);
            assert_eq!(u32::from(hit.range.end()), 11);
        }
        // The caret directly after `alpha` (before the space) still belongs to
        // it: `token` is the word, and it does not *contain* the caret.
        let at = caret(&doc, 11).token().expect("token ending at the caret");
        assert!(!at.contains, "the token ends exactly at the caret");
        assert_eq!(
            caret(&doc, 11).word().expect("word after caret").text,
            "alpha"
        );
    }

    #[test]
    fn the_identifier_ending_at_the_caret_is_the_token_before_punctuation() {
        let doc = Document::new("file:///workspace/a.ets", 1, "pick(1);");
        // The caret directly before `(` is `pick`'s right boundary, where
        // `identifier` answers the punctuation token instead.
        assert!(caret(&doc, 4).identifier().is_none());
        let ending = caret(&doc, 4)
            .identifier_ending_here()
            .expect("pick ends at the caret");
        assert_eq!(ending.text, "pick");
        assert_eq!(
            (
                u32::from(ending.range.start()),
                u32::from(ending.range.end())
            ),
            (0, 4)
        );
        // A caret *inside* the identifier is `identifier`'s question, not this
        // one: no token ends there.
        assert!(caret(&doc, 2).identifier_ending_here().is_none());
        // The very end of a file ending in an identifier names that identifier,
        // never the zero-width `Eof`.
        let eof = Document::new("file:///workspace/b.ets", 1, "M.pick");
        assert_eq!(
            caret(&eof, 6)
                .identifier_ending_here()
                .expect("pick ends at the file's end")
                .text,
            "pick"
        );
        // A reserved word is no navigable identifier here either.
        let keyword = Document::new("file:///workspace/c.ets", 1, "return(1);");
        assert!(caret(&keyword, 6).identifier_ending_here().is_none());
    }

    #[test]
    fn the_zero_width_end_of_file_token_wins_the_after_fallback_but_not_the_prefix() {
        let doc = Document::new("file:///workspace/a.ets", 1, "foo.alp");
        // The caret after the file's last identifier sits on the zero-width
        // `Eof` token — the identifier policy answers no word there ...
        let eof = caret(&doc, 7).token().expect("Eof sits at the caret");
        assert_eq!(caret(&doc, 7).tokens()[eof.index].kind, TokenKind::Eof);
        assert!(caret(&doc, 7).word().is_none());
        // ... while the prefix question answers the identifier being typed.
        let prefix = caret(&doc, 7).prefix_token().expect("identifier extended");
        assert!(!prefix.contains);
        assert_eq!(caret(&doc, 7).tokens()[prefix.index].kind, TokenKind::Ident);
    }

    #[test]
    fn the_prefix_token_extends_the_token_ending_at_the_caret_before_the_punctuation_starting_there()
     {
        let doc = Document::new("file:///workspace/a.ets", 1, "window.)");
        let at = caret(&doc, 7);
        // The shared question names the token the caret starts — `)` — which is
        // what hover and navigation resolve ...
        let token = at.token().expect("the right-hand token");
        assert!(token.contains);
        assert_eq!(at.tokens()[token.index].kind, TokenKind::RParen);
        // ... while the prefix question names the `.` the caret extends, which
        // is what makes `window.|)` a member request.
        let prefix = at.prefix_token().expect("the dot being extended");
        assert!(!prefix.contains);
        assert_eq!(at.tokens()[prefix.index].kind, TokenKind::Dot);
        // The same rule at the punctuation a caret directly precedes, and at the
        // zero-width end of file: the token ending exactly there is extended.
        for (source, offset, expected) in [
            ("window.;", 7usize, TokenKind::Dot),
            ("window.,", 7, TokenKind::Dot),
            ("window.?.x", 7, TokenKind::Dot),
            ("window.", 7, TokenKind::Dot),
            ("whi;", 3, TokenKind::Ident),
            ("pick(1);", 4, TokenKind::Ident),
        ] {
            let doc = Document::new("file:///workspace/b.ets", 1, source);
            let at = caret(&doc, offset as u32);
            let prefix = at
                .prefix_token()
                .unwrap_or_else(|| panic!("a token extended in {source:?}"));
            assert_eq!(
                at.tokens()[prefix.index].kind,
                expected,
                "the token extended at {offset} in {source:?}"
            );
            assert!(!prefix.contains, "the extended token never contains it");
        }
    }

    #[test]
    fn a_name_or_literal_starting_at_the_caret_is_the_token_the_caret_extends() {
        // A name that starts at the caret is text the caret appends to, so the
        // token ending exactly there (the `.`) does *not* take it: the prefix is
        // the written name, which is the prefix a client replaces.
        for (source, offset) in [("window.x", 7usize), ("window?.x", 8), ("point.pan", 6)] {
            let doc = Document::new("file:///workspace/c.ets", 1, source);
            let at = caret(&doc, offset as u32);
            let prefix = at.prefix_token().expect("the name extended");
            assert!(
                prefix.contains,
                "the name starts at the caret in {source:?}"
            );
            assert_eq!(
                at.tokens()[prefix.index].kind,
                TokenKind::Ident,
                "the name extended at {offset} in {source:?}"
            );
        }
        // A literal is text too: even where a token ends exactly at its start
        // (`(` before a string, `[` before a number) the literal is the token
        // the caret extends — the string guard that keeps completion quiet
        // inside string text depends on it.
        for (source, offset, expected) in [
            ("f('abc');", 2usize, TokenKind::String),
            ("[42];", 1, TokenKind::Number),
        ] {
            let doc = Document::new("file:///workspace/d.ets", 1, source);
            let at = caret(&doc, offset as u32);
            let prefix = at.prefix_token().expect("the literal extended");
            assert!(
                prefix.contains,
                "the literal starts at the caret in {source:?}"
            );
            assert_eq!(
                at.tokens()[prefix.index].kind,
                expected,
                "the literal extended at {offset} in {source:?}"
            );
        }
    }

    #[test]
    fn the_token_before_the_caret_is_the_last_token_it_follows() {
        // A caret in a gap extends nothing, and the token it follows is the one
        // before the gap (the `.` of `window. |)`).
        let gap = Document::new("file:///workspace/a.ets", 1, "window.  )");
        let at = caret(&gap, 8);
        assert!(at.prefix_token().is_none(), "the gap extends no token");
        let before = at.token_before().expect("the token before the gap");
        assert!(!before.contains);
        assert_eq!(at.tokens()[before.index].kind, TokenKind::Dot);
        // Trivia between the token and the caret does not change the answer,
        // and a caret before the first token has none.
        let statement = Document::new("file:///workspace/b.ets", 1, "const a = 1;  x");
        let at = caret(&statement, 13);
        assert!(at.prefix_token().is_none());
        assert_eq!(
            at.tokens()[at.token_before().expect("`;` precedes").index].kind,
            TokenKind::Semi
        );
        let start = Document::new("file:///workspace/c.ets", 1, "  x");
        assert!(caret(&start, 1).token_before().is_none());
        // At a token's own start the two questions deliberately differ when
        // what starts there is text: the caret extends the name `x`, while the
        // token it *follows* — the one a member request at that position reads —
        // is the `.` before it.
        let boundary = Document::new("file:///workspace/d.ets", 1, "window.x");
        let at = caret(&boundary, 7);
        let extended = at.prefix_token().expect("the name is extended");
        assert!(extended.contains);
        assert_eq!(at.tokens()[extended.index].kind, TokenKind::Ident);
        assert_eq!(
            at.tokens()[at.token_before().expect("the dot precedes").index].kind,
            TokenKind::Dot
        );
    }

    #[test]
    fn identifier_rejects_reserved_words_strings_and_out_of_range_positions() {
        let doc = Document::new("file:///workspace/a.ets", 1, "const value = 'const';");
        assert!(caret(&doc, 2).identifier().is_none(), "reserved word");
        assert!(caret(&doc, 2).word().is_some(), "but it is still a word");
        assert!(caret(&doc, 16).identifier().is_none(), "string content");
        assert!(caret(&doc, 22).identifier().is_none(), "end of file");
        // An out-of-range position clamps instead of panicking, and the clamped
        // offset has no identifier.
        let clamped = Lexer::new().caret(
            &doc,
            lsp_types::Position {
                line: 9,
                character: 99,
            },
        );
        assert_eq!(u32::from(clamped.offset()), 22);
        assert!(clamped.identifier().is_none());
    }

    #[test]
    fn one_lexer_lexes_each_document_once() {
        let doc = Document::new("file:///workspace/a.ets", 1, "let a = 1;");
        let lexer = Lexer::new();
        let first = lexer.lexed(&doc);
        let second = lexer.lexed(&doc);
        assert!(Rc::ptr_eq(&first, &second), "the second read is a memo hit");
        // A different document is a different entry.
        let other = Document::new("file:///workspace/b.ets", 1, "let b = 2;");
        assert!(!Rc::ptr_eq(&first, &lexer.lexed(&other)));
    }

    #[test]
    fn a_byte_range_clamps_and_rejects_an_empty_span() {
        let doc = Document::new("file:///workspace/a.ets", 1, "const alpha = 1;");
        let index = doc.line_index();
        let range = byte_range(
            index,
            doc.text(),
            lsp_types::Range {
                start: lsp_types::Position {
                    line: 0,
                    character: 6,
                },
                end: lsp_types::Position {
                    line: 0,
                    character: 11,
                },
            },
        )
        .expect("a non-empty range");
        assert_eq!((u32::from(range.start()), u32::from(range.end())), (6, 11));
        assert!(
            byte_range(
                index,
                doc.text(),
                lsp_types::Range {
                    start: lsp_types::Position {
                        line: 0,
                        character: 9,
                    },
                    end: lsp_types::Position {
                        line: 9,
                        character: 99,
                    },
                },
            )
            .is_some(),
            "an out-of-range end clamps into the text instead of panicking"
        );
        assert!(
            byte_range(
                index,
                doc.text(),
                lsp_types::Range {
                    start: lsp_types::Position {
                        line: 0,
                        character: 9,
                    },
                    end: lsp_types::Position {
                        line: 0,
                        character: 9,
                    },
                },
            )
            .is_none(),
            "an empty span names no byte range"
        );
    }

    /// The strict mapper refuses what the clamped one guesses at: a line past
    /// the text, a character inside a surrogate pair and an empty span; the
    /// specification's own clamp (a character past the line's length) is
    /// accepted. The astral character counts as two UTF-16 units, so a column
    /// one unit into it is not a byte boundary.
    #[test]
    fn a_strict_byte_range_refuses_positions_the_text_does_not_contain() {
        let doc = Document::new("file:///workspace/a.ets", 1, "ab\n\u{1F600}c\n");
        let index = doc.line_index();
        let text = doc.text();
        let range = |start: (u32, u32), end: (u32, u32)| lsp_types::Range {
            start: lsp_types::Position {
                line: start.0,
                character: start.1,
            },
            end: lsp_types::Position {
                line: end.0,
                character: end.1,
            },
        };
        assert_eq!(
            strict_byte_range(index, text, range((0, 0), (1, 2)))
                .map(|range| (u32::from(range.start()), u32::from(range.end()))),
            Some((0, 7)),
            "the astral character is two UTF-16 units, four bytes"
        );
        assert_eq!(
            strict_byte_range(index, text, range((0, 0), (0, 99)))
                .map(|range| (u32::from(range.start()), u32::from(range.end()))),
            Some((0, 2)),
            "a character past the line's end is the specification's clamp"
        );
        assert!(
            strict_byte_range(index, text, range((0, 0), (9, 0))).is_none(),
            "a line past the text is refused, not clamped onto the last line"
        );
        assert!(
            strict_byte_range(index, text, range((1, 1), (1, 2))).is_none(),
            "a column inside a surrogate pair is not a byte boundary"
        );
        assert!(
            strict_byte_range(index, text, range((0, 2), (0, 2))).is_none(),
            "an empty span names no byte range"
        );
        assert!(
            strict_byte_range(index, text, range((1, 2), (0, 0))).is_none(),
            "a reversed span names no byte range"
        );
    }
}
