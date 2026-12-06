//! The configuration layout walk: shared CST to shared [`Doc`].
//!
//! The walk reads the lossless tree and never re-serialises a value. For each
//! token it emits the source spelling, so key order, string quotes/escapes,
//! number spelling, comments and trailing-comma presence survive untouched.
//! Only trivia whitespace is replaced by the corpus-fixed layout:
//!
//! * two spaces per nesting level;
//! * every object member and every non-empty array element on its own line;
//! * `key: value`, a comma at the end of the item it follows, an inline `{}` /
//!   `[]` for empty containers;
//! * a comment that ends a line stays on that line after one space; a leading
//!   comment becomes its own line at the item's indentation; a comment inside
//!   a member stays in source order around its colon, inline when it cannot
//!   swallow following syntax and on a fresh line when it can.
//!
//! The walk is bounded by the caller's CST limits (which the shared parser
//! enforces before this code runs) and by [`crate::ConfigFormatBudget`]'s
//! document depth; it never recurses on untrusted depth without that check.

use hapx_format::Doc;

use crate::format::{ConfigFormatBudget, ConfigFormatError};
use crate::syntax::{Cst, CstElement, CstKind, JsonToken, JsonTokenKind, NodeId};

/// The two container shapes the layout walk distinguishes.
#[derive(Clone, Copy)]
enum Container {
    Object,
    Array,
}

impl Container {
    fn open(self) -> JsonTokenKind {
        match self {
            Container::Object => JsonTokenKind::LBrace,
            Container::Array => JsonTokenKind::LBracket,
        }
    }

    fn close(self) -> JsonTokenKind {
        match self {
            Container::Object => JsonTokenKind::RBrace,
            Container::Array => JsonTokenKind::RBracket,
        }
    }

    fn empty(self) -> &'static str {
        match self {
            Container::Object => "{}",
            Container::Array => "[]",
        }
    }
}

/// One object member or array element together with the comments around it.
struct ItemPlan {
    node: NodeId,
    leading: Vec<usize>,
    /// Comments that appeared before this item's separator. They are emitted
    /// before the comma so the significant-token order is unchanged.
    before_comma: Vec<usize>,
    /// Comments that appeared after the separator (or after the item when it
    /// has none): the item's own end-of-line comments.
    after_comma: Vec<usize>,
    comma: bool,
}

/// The CST walk that produces the shared document algebra.
pub(crate) struct Layout<'a> {
    text: &'a str,
    cst: &'a Cst,
    line_starts: Vec<usize>,
    /// For every token, the index of the previous non-trivia token.
    prev_significant: Vec<Option<usize>>,
    /// For every token, the index of the next token that is not whitespace.
    /// Comments count: they are what decides whether a block comment ends a
    /// line, and unlike a fully significant token they are still layout input.
    next_non_whitespace: Vec<Option<usize>>,
    budget: ConfigFormatBudget,
}

impl<'a> Layout<'a> {
    pub(crate) fn new(text: &'a str, cst: &'a Cst, budget: ConfigFormatBudget) -> Layout<'a> {
        let mut line_starts = Vec::with_capacity(text.len() / 32 + 1);
        line_starts.push(0);
        for (offset, byte) in text.bytes().enumerate() {
            if byte == b'\n' {
                line_starts.push(offset + 1);
            }
        }

        let tokens = cst.tokens();
        let mut prev_significant = Vec::with_capacity(tokens.len());
        let mut last = None;
        for (index, token) in tokens.iter().enumerate() {
            prev_significant.push(last);
            if !token.kind.is_trivia() {
                last = Some(index);
            }
        }
        let mut next_non_whitespace = vec![None; tokens.len()];
        let mut next = None;
        for (index, token) in tokens.iter().enumerate().rev() {
            next_non_whitespace[index] = next;
            if token.kind != JsonTokenKind::Whitespace {
                next = Some(index);
            }
        }

        Layout {
            text,
            cst,
            line_starts,
            prev_significant,
            next_non_whitespace,
            budget,
        }
    }

    /// Build the whole document.
    pub(crate) fn document(&self) -> Result<Doc, ConfigFormatError> {
        self.root(self.cst.root())
    }

    fn token(&self, index: usize) -> &'a JsonToken {
        &self.cst.tokens()[index]
    }

    fn spelling(&self, index: usize) -> &'a str {
        &self.text[self.token(index).range]
    }

    fn line_of(&self, offset: usize) -> usize {
        let offset = offset.min(self.text.len());
        self.line_starts
            .partition_point(|start| *start <= offset)
            .saturating_sub(1)
    }

    fn last_offset(&self, index: usize) -> usize {
        let range = self.token(index).range;
        usize::from(range.end())
            .saturating_sub(1)
            .max(usize::from(range.start()))
    }

    fn is_line_comment(&self, index: usize) -> bool {
        self.spelling(index).starts_with("//")
    }

    /// Whether the comment starts on the same source line as the previous
    /// significant token. Such a comment stays inline after that token; one on
    /// its own line keeps its own line in the output.
    fn shares_line_with_previous(&self, index: usize) -> bool {
        let Some(previous) = self.prev_significant[index] else {
            return false;
        };
        let token = self.token(index);
        self.line_of(usize::from(token.range.start())) == self.line_of(self.last_offset(previous))
    }

    /// Whether a comment ends the line it starts on, so it belongs after the
    /// preceding item rather than before the next one.
    fn is_trailing_comment(&self, index: usize) -> bool {
        let Some(previous) = self.prev_significant[index] else {
            return false;
        };
        let token = self.token(index);
        let comment_line = self.line_of(usize::from(token.range.start()));
        let previous_line = self.line_of(self.last_offset(previous));
        if previous_line != comment_line {
            return false;
        }
        if self.is_line_comment(index) {
            return true;
        }
        let last_line = self.line_of(self.last_offset(index));
        let Some(next) = self.next_non_whitespace[index] else {
            return true;
        };
        let next_token = self.token(next);
        let next_line = self.line_of(usize::from(next_token.range.start()));
        if matches!(
            next_token.kind,
            JsonTokenKind::Comma | JsonTokenKind::RBrace | JsonTokenKind::RBracket
        ) {
            // A block comment that shares the item's line and precedes that
            // item's separator or the container's close is the item's own
            // end-of-line comment, even when the separator is on a later line.
            true
        } else {
            // Otherwise the comment ends its line only when the next syntax
            // starts on a later line; a same-line next item makes it a leading
            // comment (the corpus's ``/* inline */`` before a member).
            next_line > last_line
        }
    }

    fn comment_doc(&self, index: usize) -> Doc {
        let mut spelling = self.spelling(index);
        if self.is_line_comment(index) {
            spelling = spelling.strip_suffix('\r').unwrap_or(spelling);
        }
        if spelling.contains('\n') || spelling.contains('\r') {
            Doc::verbatim(spelling)
        } else {
            Doc::text(spelling)
        }
    }

    /// Whether placing any token after this comment on the same line would
    /// change meaning or merge with the comment: a line comment runs to the
    /// line end, and a multi-line block comment already ends on another line.
    fn comment_forces_break(&self, index: usize) -> bool {
        self.is_line_comment(index)
            || self.spelling(index).contains('\n')
            || self.spelling(index).contains('\r')
    }

    fn root(&self, root: NodeId) -> Result<Doc, ConfigFormatError> {
        let mut leading = Vec::new();
        let mut trailing = Vec::new();
        let mut value = None;
        for element in self.cst.node(root).children.iter() {
            match element {
                CstElement::Token(token) => match self.token(token.index()).kind {
                    JsonTokenKind::Whitespace => {}
                    JsonTokenKind::Comment => {
                        if value.is_none() {
                            leading.push(token.index());
                        } else {
                            trailing.push(token.index());
                        }
                    }
                    _ => {
                        return Err(ConfigFormatError::Structure {
                            reason: "a document must contain exactly one root value".to_owned(),
                        });
                    }
                },
                CstElement::Node(node) => {
                    if value.is_some() {
                        return Err(ConfigFormatError::Structure {
                            reason: "a document must contain exactly one root value".to_owned(),
                        });
                    }
                    if !matches!(
                        self.cst.node(*node).kind,
                        CstKind::Object
                            | CstKind::Array
                            | CstKind::String
                            | CstKind::Number
                            | CstKind::Literal
                    ) {
                        return Err(ConfigFormatError::Structure {
                            reason: "the root value has an unsupported shape".to_owned(),
                        });
                    }
                    value = Some(*node);
                }
            }
        }
        let value = value.ok_or_else(|| ConfigFormatError::Structure {
            reason: "the document has no root value".to_owned(),
        })?;

        let mut last_line = self.value(value, 0)?;
        let mut trailing_lines = Vec::new();
        for index in trailing {
            if self.is_trailing_comment(index) {
                last_line = Doc::concat([last_line, Doc::text(" "), self.comment_doc(index)]);
            } else {
                trailing_lines.push(self.comment_doc(index));
            }
        }

        let mut lines = Vec::new();
        for index in leading {
            lines.push(self.comment_doc(index));
        }
        lines.push(last_line);
        lines.extend(trailing_lines);
        Ok(join_lines(lines))
    }

    fn value(&self, node: NodeId, depth: usize) -> Result<Doc, ConfigFormatError> {
        if depth > self.budget.max_doc_depth {
            return Err(ConfigFormatError::Degraded {
                what: "document depth",
                limit: self.budget.max_doc_depth,
            });
        }
        match self.cst.node(node).kind {
            CstKind::Object => self.container(node, Container::Object, depth),
            CstKind::Array => self.container(node, Container::Array, depth),
            CstKind::String | CstKind::Number | CstKind::Literal => self.leaf(node),
            CstKind::Member | CstKind::Root | CstKind::Error => Err(ConfigFormatError::Structure {
                reason: "a value node holds a non-value shape".to_owned(),
            }),
        }
    }

    fn leaf(&self, node: NodeId) -> Result<Doc, ConfigFormatError> {
        let mut spelling = None;
        for element in self.cst.node(node).children.iter() {
            match element {
                CstElement::Token(token) => {
                    let kind = self.token(token.index()).kind;
                    if kind.is_trivia() {
                        continue;
                    }
                    if spelling.replace(self.spelling(token.index())).is_some() {
                        return Err(ConfigFormatError::Structure {
                            reason: "a leaf holds more than one token".to_owned(),
                        });
                    }
                }
                CstElement::Node(_) => {
                    return Err(ConfigFormatError::Structure {
                        reason: "a leaf holds a child node".to_owned(),
                    });
                }
            }
        }
        let spelling = spelling.ok_or_else(|| ConfigFormatError::Structure {
            reason: "a leaf holds no token".to_owned(),
        })?;
        // A JSON5 string may contain a backslash-newline line continuation, so
        // the *token* can span lines even though the decoded value does not.
        // Verbatim keeps that spelling byte-for-byte; every other token is a
        // single-line text leaf.
        if spelling.contains('\n') || spelling.contains('\r') {
            Ok(Doc::verbatim(spelling))
        } else {
            Ok(Doc::text(spelling))
        }
    }

    fn container(
        &self,
        node: NodeId,
        container: Container,
        depth: usize,
    ) -> Result<Doc, ConfigFormatError> {
        let (items, closing) = self.plan(node, container)?;
        if items.is_empty() && closing.is_empty() {
            return Ok(Doc::text(container.empty()));
        }

        let mut lines = Vec::new();
        for item in items {
            for index in item.leading {
                lines.push(self.comment_doc(index));
            }
            let mut parts = vec![match container {
                Container::Object => self.member(item.node, depth + 1)?,
                Container::Array => self.value(item.node, depth + 1)?,
            }];
            for index in item.before_comma {
                // A comment that started on the item's line stays inline; one
                // that had its own source line keeps one. Its token stays
                // before the comma either way, so the fingerprint is exact.
                if self.shares_line_with_previous(index) {
                    parts.push(Doc::text(" "));
                } else {
                    parts.push(Doc::hard_line());
                }
                parts.push(self.comment_doc(index));
                // The comma (the only syntax that may still follow on this
                // line) moves to the next line after a line/multi-line
                // comment. Without a comma the item line ends here anyway, so
                // no extra break is emitted.
                if item.comma && self.comment_forces_break(index) {
                    parts.push(Doc::hard_line());
                }
            }
            if item.comma {
                parts.push(Doc::text(","));
            }
            for index in item.after_comma {
                parts.push(Doc::text(" "));
                parts.push(self.comment_doc(index));
            }
            lines.push(Doc::concat(parts));
        }
        for index in closing {
            lines.push(self.comment_doc(index));
        }

        let open = match container {
            Container::Object => "{",
            Container::Array => "[",
        };
        let close = match container {
            Container::Object => "}",
            Container::Array => "]",
        };
        Ok(Doc::concat([
            Doc::text(open),
            Doc::concat([Doc::hard_line(), join_lines(lines)]).indent(),
            Doc::hard_line(),
            Doc::text(close),
        ]))
    }

    fn plan(
        &self,
        node: NodeId,
        container: Container,
    ) -> Result<(Vec<ItemPlan>, Vec<usize>), ConfigFormatError> {
        let children = &self.cst.node(node).children;
        let Some(CstElement::Token(open)) = children.first() else {
            return Err(ConfigFormatError::Structure {
                reason: "a container does not open with a token".to_owned(),
            });
        };
        if self.token(open.index()).kind != container.open() {
            return Err(ConfigFormatError::Structure {
                reason: "a container opens with the wrong token".to_owned(),
            });
        }
        let Some(CstElement::Token(close)) = children.last() else {
            return Err(ConfigFormatError::Structure {
                reason: "a container does not close with a token".to_owned(),
            });
        };
        if self.token(close.index()).kind != container.close() {
            return Err(ConfigFormatError::Structure {
                reason: "a container closes with the wrong token".to_owned(),
            });
        }

        let mut items: Vec<ItemPlan> = Vec::new();
        let mut pending: Vec<usize> = Vec::new();
        for element in &children[1..children.len() - 1] {
            match element {
                CstElement::Token(token) => {
                    let index = token.index();
                    match self.token(index).kind {
                        JsonTokenKind::Whitespace => {}
                        JsonTokenKind::Comment => {
                            let Some(item) = items.last_mut() else {
                                pending.push(index);
                                continue;
                            };
                            if item.comma {
                                if self.is_trailing_comment(index) {
                                    // Earlier same-line comments are part of
                                    // this item's ending too.
                                    item.after_comma.append(&mut pending);
                                    item.after_comma.push(index);
                                } else {
                                    pending.push(index);
                                }
                            } else if self.is_trailing_comment(index) {
                                // An inline comment before the item's own
                                // separator: earlier own-line comments still
                                // precede it, so they are flushed first.
                                item.before_comma.append(&mut pending);
                                item.before_comma.push(index);
                            } else {
                                pending.push(index);
                            }
                        }
                        JsonTokenKind::Comma => {
                            let Some(item) = items.last_mut() else {
                                return Err(ConfigFormatError::Structure {
                                    reason: "a separator has no preceding item".to_owned(),
                                });
                            };
                            if item.comma {
                                return Err(ConfigFormatError::Structure {
                                    reason: "an item has two separators".to_owned(),
                                });
                            }
                            // Comments between the item and its own separator
                            // belong before that separator even when they sit
                            // on their own line; emitting them after the comma
                            // would reorder significant tokens and trip the
                            // fingerprint (fail closed on a valid document).
                            item.before_comma.append(&mut pending);
                            item.comma = true;
                        }
                        _ => {
                            return Err(ConfigFormatError::Structure {
                                reason: "a container holds an unexpected token".to_owned(),
                            });
                        }
                    }
                }
                CstElement::Node(node) => {
                    let kind = self.cst.node(*node).kind;
                    let accepted = match container {
                        Container::Object => kind == CstKind::Member,
                        Container::Array => matches!(
                            kind,
                            CstKind::Object
                                | CstKind::Array
                                | CstKind::String
                                | CstKind::Number
                                | CstKind::Literal
                        ),
                    };
                    if !accepted {
                        return Err(ConfigFormatError::Structure {
                            reason: "a container holds an unexpected node".to_owned(),
                        });
                    }
                    items.push(ItemPlan {
                        node: *node,
                        leading: std::mem::take(&mut pending),
                        before_comma: Vec::new(),
                        after_comma: Vec::new(),
                        comma: false,
                    });
                }
            }
        }

        for (position, item) in items.iter().enumerate() {
            if !item.comma && position + 1 != items.len() {
                return Err(ConfigFormatError::Structure {
                    reason: "two items are not separated by a comma".to_owned(),
                });
            }
        }

        Ok((items, pending))
    }

    fn member(&self, node: NodeId, depth: usize) -> Result<Doc, ConfigFormatError> {
        if depth > self.budget.max_doc_depth {
            return Err(ConfigFormatError::Degraded {
                what: "document depth",
                limit: self.budget.max_doc_depth,
            });
        }
        let mut key = None;
        let mut value = None;
        let mut colon = false;
        let mut before_colon = Vec::new();
        let mut after_colon = Vec::new();
        for element in self.cst.node(node).children.iter() {
            match element {
                CstElement::Node(child) => {
                    if !matches!(
                        self.cst.node(*child).kind,
                        CstKind::Object
                            | CstKind::Array
                            | CstKind::String
                            | CstKind::Number
                            | CstKind::Literal
                    ) {
                        return Err(ConfigFormatError::Structure {
                            reason: "a member holds a non-value node".to_owned(),
                        });
                    }
                    if key.is_none() {
                        key = Some(*child);
                    } else if value.is_none() {
                        value = Some(*child);
                    } else {
                        return Err(ConfigFormatError::Structure {
                            reason: "a member holds more than one value".to_owned(),
                        });
                    }
                }
                CstElement::Token(token) => match self.token(token.index()).kind {
                    JsonTokenKind::Whitespace => {}
                    JsonTokenKind::Comment => {
                        if colon {
                            after_colon.push(token.index());
                        } else {
                            before_colon.push(token.index());
                        }
                    }
                    JsonTokenKind::Colon => {
                        if colon {
                            return Err(ConfigFormatError::Structure {
                                reason: "a member holds two colons".to_owned(),
                            });
                        }
                        colon = true;
                    }
                    _ => {
                        return Err(ConfigFormatError::Structure {
                            reason: "a member holds an unexpected token".to_owned(),
                        });
                    }
                },
            }
        }
        let key = key.ok_or_else(|| ConfigFormatError::Structure {
            reason: "a member has no key".to_owned(),
        })?;
        let value = value.ok_or_else(|| ConfigFormatError::Structure {
            reason: "a member has no value".to_owned(),
        })?;
        if !colon {
            return Err(ConfigFormatError::Structure {
                reason: "a member has no colon".to_owned(),
            });
        }

        let key = self.leaf(key)?;
        let value = self.value(value, depth)?;
        // Comments stay in their source order around the colon so the
        // significant-token fingerprint is unchanged. A block comment that
        // does not span lines stays inline; a line comment (or a multi-line
        // block comment) forces the following syntax onto a fresh line, where
        // a value can still legally follow the colon in JSON5.
        let mut parts = vec![key];
        for index in before_colon {
            parts.push(Doc::text(" "));
            parts.push(self.comment_doc(index));
            let broke = self.comment_forces_break(index);
            if broke {
                parts.push(Doc::hard_line());
            }
        }
        parts.push(Doc::text(":"));
        let mut value_on_new_line = false;
        for index in after_colon {
            parts.push(Doc::text(" "));
            parts.push(self.comment_doc(index));
            value_on_new_line = self.comment_forces_break(index);
            if value_on_new_line {
                parts.push(Doc::hard_line());
            }
        }
        if !value_on_new_line {
            parts.push(Doc::text(" "));
        }
        parts.push(value);
        Ok(Doc::concat(parts))
    }
}

fn join_lines(lines: Vec<Doc>) -> Doc {
    let mut parts = Vec::with_capacity(lines.len().saturating_mul(2));
    for (index, line) in lines.into_iter().enumerate() {
        if index > 0 {
            parts.push(Doc::hard_line());
        }
        parts.push(line);
    }
    Doc::concat(parts)
}
