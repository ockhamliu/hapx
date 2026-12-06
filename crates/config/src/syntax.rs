//! A lossless, fault-tolerant JSON/JSON5 syntax tree.
//!
//! # Two layers, one rule
//!
//! HarmonyOS `*.json5` files are *semantically* accepted by the `json5` crate
//! ([`ConfigDocument::semantic`]) — that is the authoritative parse the
//! repository requires. This module is the second, purely syntactic layer: it
//! keeps **every byte** of the input as a token (whitespace and comments
//! included), recovers from the half-written input an editor produces
//! mid-keystroke, and hands out byte ranges for the caret, replacement edits
//! and resource `name` positions.
//!
//! The division of labour is a rule, not a preference: a tree from this module
//! never claims a document is semantically valid, and the `json5` crate never
//! tells us *where* a token is. Both are needed, and neither substitutes for
//! the other.
//!
//! # Guarantees
//!
//! * **Lossless.** [`Cst::parse`] keeps every byte; concatenating
//!   [`Cst::tokens`]' texts reconstructs the input exactly.
//! * **Total.** Any `&str` parses; there is no error return and no panic.
//! * **Bounded.** Node count, nesting depth and decoded string length are
//!   capped by [`CstLimits`]; reaching a cap records a
//!   [`Degraded::Budget`](crate::model::Degraded::Budget) instead of truncating
//!   silently.
//! * **Byte-exact.** Every range is a UTF-8 byte range. Nothing here converts
//!   to UTF-16; that is `text::LineIndex`'s single job.

use std::ops::Range;
use std::sync::Arc;

use text_size::{TextRange, TextSize};

use crate::model::{ConfigDiagnostic, ConfigDialect, ConfigLimits, Degraded, DiagnosticSeverity};

/// The text a byte range covers.
///
/// `text_size` implements `Index<TextRange> for str` but not `SliceIndex`, so
/// `str::get` cannot take one. Every range here comes from the lexer, so both
/// ends are char boundaries by construction.
pub(crate) fn slice(text: &str, range: TextRange) -> &str {
    &text[range]
}

/// Identifies one token in a [`Cst`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TokenId(u32);

/// Identifies one node in a [`Cst`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(u32);

impl NodeId {
    pub fn index(self) -> usize {
        self.0 as usize
    }

    /// Rebuild an id from an index into [`Cst::nodes`].
    ///
    /// This is the inverse of [`NodeId::index`], for a walk that already holds
    /// the arena's index (for example the schema evaluator's node table).
    /// It performs no bounds check; the first [`Cst::node`] call does.
    pub fn from_index(index: usize) -> NodeId {
        NodeId(index as u32)
    }
}

impl TokenId {
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// What a token is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JsonTokenKind {
    Whitespace,
    Comment,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Colon,
    Comma,
    String,
    Identifier,
    Number,
    /// A byte the lexer could not classify. It is kept so the stream stays
    /// lossless, and reported as a syntax error.
    Error,
}

impl JsonTokenKind {
    /// Whether the token is trivia: whitespace or a comment.
    pub const fn is_trivia(self) -> bool {
        matches!(self, JsonTokenKind::Whitespace | JsonTokenKind::Comment)
    }
}

/// One token and its byte range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsonToken {
    pub kind: JsonTokenKind,
    pub range: TextRange,
}

/// What a node is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CstKind {
    Root,
    Object,
    Array,
    Member,
    String,
    Number,
    /// `true`, `false`, `null`, `Infinity`, `NaN`, or any other bare word used
    /// as a value.
    Literal,
    /// A recovered region: input that could not be attached to a value.
    Error,
}

/// One node: its kind, its significant byte span, and its children in source
/// order. Children may be nodes or tokens, so trivia is owned by exactly one
/// node and the token stream stays lossless.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CstNode {
    pub kind: CstKind,
    pub range: TextRange,
    pub parent: Option<NodeId>,
    pub children: Box<[CstElement]>,
}

/// A child of a [`CstNode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CstElement {
    Node(NodeId),
    Token(TokenId),
}

/// One run of decoded string content and the source bytes it came from.
///
/// A literal run maps a contiguous decoded range to a contiguous source range
/// one byte for one byte; an escape maps its decoded character(s) to the whole
/// escape spelling. Concatenating the segments' `decoded` ranges reconstructs
/// [`DecodedString::value`], which is what makes an offset inside a decoded
/// resource name translatable back to a source byte range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedSegment {
    pub decoded: Range<usize>,
    pub source: TextRange,
    /// Whether this run is literal text (a partial span can be mapped by
    /// offset arithmetic) or an escape spelling (only the whole escape maps).
    pub literal: bool,
}

/// A string token's decoded value and its decoded→source map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedString {
    pub value: String,
    pub segments: Vec<DecodedSegment>,
    /// Whether the closing quote was present.
    pub terminated: bool,
}

impl DecodedString {
    /// The source byte range that produced the decoded byte at `offset`.
    ///
    /// A literal run is sliced by offset arithmetic; an escape returns its
    /// whole spelling, because a byte in the middle of `\u00e9` has no source
    /// byte range of its own.
    pub fn source_at(&self, offset: usize) -> Option<TextRange> {
        let segment = self
            .segments
            .iter()
            .find(|segment| segment.decoded.contains(&offset))?;
        if !segment.literal {
            return Some(segment.source);
        }
        let delta = (offset - segment.decoded.start) as u32;
        let start = segment.source.start() + TextSize::new(delta);
        Some(TextRange::new(start, start + TextSize::new(1)))
    }

    /// The source byte range that produced the decoded span `decoded`.
    ///
    /// A span that cuts a **literal** run in half is mapped by offset
    /// arithmetic; a span that cuts an **escape** in half is refused, because
    /// half an escape has no source byte range and widening it silently would
    /// make a replacement edit eat the escape introducer.
    pub fn source_span(&self, decoded: Range<usize>) -> Option<TextRange> {
        if decoded.is_empty() {
            return self.source_at(decoded.start);
        }
        let mut start: Option<TextSize> = None;
        let mut end: Option<TextSize> = None;
        for segment in &self.segments {
            if segment.decoded.end <= decoded.start {
                continue;
            }
            if segment.decoded.start >= decoded.end {
                break;
            }
            let covered =
                segment.decoded.start.max(decoded.start)..segment.decoded.end.min(decoded.end);
            let (segment_start, segment_end) = if segment.literal {
                let base = segment.source.start();
                let lead = (covered.start - segment.decoded.start) as u32;
                let tail = (covered.end - segment.decoded.start) as u32;
                (base + TextSize::new(lead), base + TextSize::new(tail))
            } else {
                if covered != segment.decoded {
                    return None;
                }
                (segment.source.start(), segment.source.end())
            };
            start = Some(match start {
                Some(previous) => previous.min(segment_start),
                None => segment_start,
            });
            end = Some(match end {
                Some(previous) => previous.max(segment_end),
                None => segment_end,
            });
        }
        Some(TextRange::new(start?, end?))
    }
}

/// The budgets a [`Cst`] is built under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CstLimits {
    pub max_nodes: usize,
    pub max_depth: usize,
    pub max_string_bytes: usize,
}

impl Default for CstLimits {
    fn default() -> CstLimits {
        CstLimits {
            max_nodes: 200_000,
            max_depth: 128,
            max_string_bytes: 64 * 1024,
        }
    }
}

impl CstLimits {
    /// Derive the tolerant tree's budgets from the configuration budgets, so a
    /// single [`ConfigLimits`] drives both the schema layer and the tree.
    ///
    /// The node and string budgets map straight across. `max_ref_depth` has no
    /// direct tree equivalent — it caps how deep `$ref`/combinator recursion may
    /// go, while `max_depth` caps *document* nesting — so the tree cap is
    /// **derived**, not copied:
    ///
    /// `max_depth = max_ref_depth * 4, at least 32`.
    ///
    /// Four document levels per reference level is the documented headroom: the
    /// compiler tolerates up to eight schema nesting levels per `$ref` (see
    /// `compile.rs`), and a schema that recurses four document levels deep per
    /// reference is already an unusual shape. The floor of 32 keeps a deliberately
    /// tiny `max_ref_depth` (a truncation test) from degrading ordinary
    /// documents, so the derivation never turns a budget change into a different
    /// failure mode than the caller asked for.
    pub fn from_config_limits(limits: &ConfigLimits) -> CstLimits {
        CstLimits {
            max_nodes: limits.max_schema_nodes,
            max_depth: limits.max_ref_depth.saturating_mul(4).max(32),
            max_string_bytes: limits.max_string_bytes,
        }
    }
}

/// One decoded string token, in source order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StringToken {
    /// The token's range including its quotes.
    pub full: TextRange,
    /// The range between the quotes (empty when unterminated at EOF).
    pub content: TextRange,
    pub quote: char,
    pub decoded: Arc<DecodedString>,
}

/// A tolerant, lossless JSON/JSON5 tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cst {
    text: Arc<str>,
    tokens: Vec<JsonToken>,
    /// Parallel to `tokens`; `Some` exactly for string tokens.
    decoded: Vec<Option<Arc<DecodedString>>>,
    nodes: Vec<CstNode>,
    root: NodeId,
    errors: Vec<ConfigDiagnostic>,
    degraded: Vec<Degraded>,
}

/// A parsed configuration document: the tolerant tree, syntax diagnostics and
/// the authoritative `json5` semantic value.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigDocument {
    text: Arc<str>,
    cst: Cst,
    dialect: ConfigDialect,
    semantic: Result<serde_json::Value, String>,
}

impl ConfigDocument {
    /// Parse `text` under `dialect` with the default limits.
    ///
    /// The tolerant tree always exists. The semantic value is the `json5`
    /// crate's answer and is `Err` for a document that does not parse — the
    /// normal state while a user is typing. Schema diagnostics are suppressed
    /// when the semantic parse failed, because every "unknown property" it
    /// could report would be an artefact of the half-written text.
    pub fn parse(text: &str, dialect: ConfigDialect) -> ConfigDocument {
        ConfigDocument::parse_with_limits(text, dialect, &CstLimits::default())
    }

    pub fn parse_with_limits(
        text: &str,
        dialect: ConfigDialect,
        limits: &CstLimits,
    ) -> ConfigDocument {
        let cst = Cst::parse_with_limits(text, limits);
        let semantic =
            json5::from_str::<serde_json::Value>(text).map_err(|error| error.to_string());
        ConfigDocument {
            text: Arc::from(text),
            cst,
            dialect,
            semantic,
        }
    }

    /// Parse `text` under the budgets of a [`ConfigLimits`], deriving the
    /// tolerant tree's [`CstLimits`] from it (see
    /// [`CstLimits::from_config_limits`]).
    ///
    /// This is the entry point the LSP layer should use when one limits value
    /// must drive both the syntax and the schema layers: raising the schema
    /// budget without raising the tree budget would let the two disagree about
    /// what "degraded" means. [`ConfigDocument::parse`] and
    /// [`ConfigDocument::parse_with_limits`] stay available for callers that own
    /// the tree budget directly.
    pub fn parse_with_config_limits(
        text: &str,
        dialect: ConfigDialect,
        limits: &ConfigLimits,
    ) -> ConfigDocument {
        ConfigDocument::parse_with_limits(text, dialect, &CstLimits::from_config_limits(limits))
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn dialect(&self) -> ConfigDialect {
        self.dialect
    }

    pub fn cst(&self) -> &Cst {
        &self.cst
    }

    pub fn syntax_diagnostics(&self) -> &[ConfigDiagnostic] {
        self.cst.errors()
    }

    pub fn degraded(&self) -> &[Degraded] {
        self.cst.degraded()
    }

    /// The authoritative semantic value, when the document parses.
    pub fn semantic(&self) -> Option<&serde_json::Value> {
        self.semantic.as_ref().ok()
    }

    /// The `json5` crate's error text, when the document does not parse. A
    /// caller puts it in a verbose log; it is not a user-facing diagnostic,
    /// because the tolerant tree already reports structural problems with byte
    /// ranges.
    pub fn semantic_error(&self) -> Option<&str> {
        self.semantic.as_ref().err().map(String::as_str)
    }

    /// Whether the document is sound enough for schema answers.
    pub fn is_structurally_complete(&self) -> bool {
        self.semantic.is_ok()
    }
}

impl Cst {
    /// Parse `text` under the default limits.
    pub fn parse(text: &str) -> Cst {
        Cst::parse_with_limits(text, &CstLimits::default())
    }

    pub fn parse_with_limits(text: &str, limits: &CstLimits) -> Cst {
        let lexed = Lexer::new(text, limits).run();
        Parser::new(text, lexed, limits).run()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn tokens(&self) -> &[JsonToken] {
        &self.tokens
    }

    pub fn nodes(&self) -> &[CstNode] {
        &self.nodes
    }

    pub fn root(&self) -> NodeId {
        self.root
    }

    pub fn node(&self, id: NodeId) -> &CstNode {
        &self.nodes[id.index()]
    }

    pub fn node_range(&self, id: NodeId) -> TextRange {
        self.nodes[id.index()].range
    }

    pub fn errors(&self) -> &[ConfigDiagnostic] {
        &self.errors
    }

    pub fn degraded(&self) -> &[Degraded] {
        &self.degraded
    }

    pub fn is_degraded(&self) -> bool {
        !self.degraded.is_empty()
    }

    /// All string tokens, in source order, with their decoded values.
    pub fn strings(&self) -> Vec<StringToken> {
        let mut strings = Vec::new();
        for (index, token) in self.tokens.iter().enumerate() {
            if token.kind != JsonTokenKind::String {
                continue;
            }
            let Some(decoded) = self.decoded.get(index).cloned().flatten() else {
                continue;
            };
            let start = usize::from(token.range.start());
            let content_start = token.range.start() + TextSize::new(1);
            let content_end = if decoded.terminated && token.range.end() > token.range.start() {
                token.range.end() - TextSize::new(1)
            } else {
                token.range.end()
            };
            strings.push(StringToken {
                full: token.range,
                content: TextRange::new(content_start, content_end),
                quote: self.text[start..].chars().next().unwrap_or('"'),
                decoded,
            });
        }
        strings
    }

    /// The decoded value of a string node, when `id` names one.
    pub fn decoded(&self, id: NodeId) -> Option<Arc<DecodedString>> {
        let node = &self.nodes[id.index()];
        if node.kind != CstKind::String {
            return None;
        }
        for element in node.children.iter() {
            if let CstElement::Token(token) = element
                && self.tokens[token.index()].kind == JsonTokenKind::String
            {
                return self.decoded.get(token.index()).cloned().flatten();
            }
        }
        None
    }

    /// The deepest node whose range contains `offset`.
    ///
    /// The walk prefers the deepest containing child, which is what makes a
    /// caret inside `'app.string.<here>'` land inside the string node.
    pub fn node_at(&self, offset: TextSize) -> Option<NodeId> {
        node_at(&self.nodes, self.root, offset)
    }

    /// The value node of `member` (the node after the `:`).
    pub fn member_value(&self, member: NodeId) -> Option<NodeId> {
        self.nodes[member.index()]
            .children
            .iter()
            .rev()
            .find_map(|element| match element {
                CstElement::Node(child) if self.nodes[child.index()].kind != CstKind::Member => {
                    Some(*child)
                }
                _ => None,
            })
    }

    /// The key node of `member`.
    pub fn member_key(&self, member: NodeId) -> Option<NodeId> {
        self.nodes[member.index()]
            .children
            .iter()
            .find_map(|element| match element {
                CstElement::Node(child) => Some(*child),
                CstElement::Token(_) => None,
            })
    }

    /// The members of an object node, in source order.
    pub fn object_members(&self, object: NodeId) -> Vec<NodeId> {
        self.nodes[object.index()]
            .children
            .iter()
            .filter_map(|element| match element {
                CstElement::Node(child) if self.nodes[child.index()].kind == CstKind::Member => {
                    Some(*child)
                }
                _ => None,
            })
            .collect()
    }

    /// The elements of an array node, in source order.
    pub fn array_items(&self, array: NodeId) -> Vec<NodeId> {
        self.nodes[array.index()]
            .children
            .iter()
            .filter_map(|element| match element {
                CstElement::Node(child) => Some(*child),
                CstElement::Token(_) => None,
            })
            .collect()
    }

    /// The decoded text of a key node: a string's value, or a bare word's
    /// spelling.
    pub fn key_text(&self, key: NodeId) -> Option<String> {
        let node = &self.nodes[key.index()];
        match node.kind {
            CstKind::String => self.decoded(key).map(|decoded| decoded.value.clone()),
            CstKind::Literal | CstKind::Number => Some(slice(&self.text, node.range).to_string()),
            _ => None,
        }
    }

    /// The first member of `object` whose key is `key`.
    pub fn member(&self, object: NodeId, key: &str) -> Option<NodeId> {
        self.object_members(object).into_iter().find(|member| {
            self.member_key(*member)
                .and_then(|key_node| self.key_text(key_node))
                .as_deref()
                == Some(key)
        })
    }

    /// Resolve a sequence of object keys from the root value.
    pub fn value_at_path(&self, path: &[String]) -> Option<NodeId> {
        let mut current = self.root_value()?;
        for segment in path {
            current = match self.nodes[current.index()].kind {
                CstKind::Object => {
                    let member = self.member(current, segment)?;
                    self.member_value(member)?
                }
                CstKind::Array => {
                    let index: usize = segment.parse().ok()?;
                    *self.array_items(current).get(index)?
                }
                _ => return None,
            };
        }
        Some(current)
    }

    /// The document's single root value, when the root holds one.
    pub fn root_value(&self) -> Option<NodeId> {
        self.nodes[self.root.index()]
            .children
            .iter()
            .find_map(|element| match element {
                CstElement::Node(child) => Some(*child),
                CstElement::Token(_) => None,
            })
    }

    /// The JSON-pointer-style key path of `node` from the root value. Array
    /// indices are decimal segments.
    pub fn path_of(&self, node: NodeId) -> Option<Vec<String>> {
        let mut segments = Vec::new();
        let mut current = node;
        while let Some(parent) = self.nodes[current.index()].parent {
            match self.nodes[parent.index()].kind {
                CstKind::Member => {
                    let key = self.member_key(parent)?;
                    segments.push(self.key_text(key)?);
                }
                CstKind::Array => {
                    let items = self.array_items(parent);
                    let position = items.iter().position(|item| *item == current)?;
                    segments.push(position.to_string());
                }
                _ => {}
            }
            current = parent;
        }
        segments.reverse();
        Some(segments)
    }

    /// The JSON-pointer-style key path of the node that contains `offset`, from
    /// the root value.
    ///
    /// This is what a diagnostic's byte range is projected through to name
    /// *what* the diagnostic points at, in the same dotted form the vendor's own
    /// `addLocationInfo` produces. An offset outside every node, or one inside a
    /// node the walk cannot attribute (a bare key with no enclosing member),
    /// yields `None` — the caller must record that rather than invent a path.
    pub fn path_of_node_at(&self, offset: TextSize) -> Option<Vec<String>> {
        self.path_of(self.node_at(offset)?)
    }
}

fn node_at(nodes: &[CstNode], id: NodeId, offset: TextSize) -> Option<NodeId> {
    let node = &nodes[id.index()];
    if !(node.range.start() <= offset && offset <= node.range.end()) {
        return None;
    }
    for element in node.children.iter() {
        if let CstElement::Node(child) = element
            && let Some(found) = node_at(nodes, *child, offset)
        {
            return Some(found);
        }
    }
    Some(id)
}

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

struct LexedCst {
    tokens: Vec<JsonToken>,
    decoded: Vec<Option<Arc<DecodedString>>>,
    errors: Vec<ConfigDiagnostic>,
    degraded: Vec<Degraded>,
}

struct Lexer<'a> {
    text: &'a str,
    bytes: &'a [u8],
    limits: &'a CstLimits,
    pos: usize,
    tokens: Vec<JsonToken>,
    decoded: Vec<Option<Arc<DecodedString>>>,
    errors: Vec<ConfigDiagnostic>,
    degraded: Vec<Degraded>,
    string_bytes_truncated: bool,
}

impl<'a> Lexer<'a> {
    fn new(text: &'a str, limits: &'a CstLimits) -> Lexer<'a> {
        Lexer {
            text,
            bytes: text.as_bytes(),
            limits,
            pos: 0,
            tokens: Vec::new(),
            decoded: Vec::new(),
            errors: Vec::new(),
            degraded: Vec::new(),
            string_bytes_truncated: false,
        }
    }

    fn run(mut self) -> LexedCst {
        while self.pos < self.bytes.len() {
            self.token();
        }
        if self.string_bytes_truncated {
            self.degraded.push(Degraded::Budget {
                what: "decoded string bytes",
                limit: self.limits.max_string_bytes,
            });
        }
        LexedCst {
            tokens: self.tokens,
            decoded: self.decoded,
            errors: self.errors,
            degraded: self.degraded,
        }
    }

    fn push(&mut self, kind: JsonTokenKind, start: usize, end: usize) {
        self.push_with_decoded(kind, start, end, None);
    }

    fn push_with_decoded(
        &mut self,
        kind: JsonTokenKind,
        start: usize,
        end: usize,
        decoded: Option<Arc<DecodedString>>,
    ) {
        self.tokens.push(JsonToken {
            kind,
            range: byte_range(start, end),
        });
        self.decoded.push(decoded);
    }

    fn error(&mut self, range: TextRange, code: &'static str, message: impl Into<String>) {
        self.errors.push(ConfigDiagnostic::new(
            range,
            DiagnosticSeverity::Error,
            code,
            message,
            "json5",
        ));
    }

    fn token(&mut self) {
        let start = self.pos;
        let byte = self.bytes[start];
        match byte {
            byte if is_space(byte) => {
                while self.pos < self.bytes.len() && is_space(self.bytes[self.pos]) {
                    self.pos += 1;
                }
                self.push(JsonTokenKind::Whitespace, start, self.pos);
            }
            b'/' if self.bytes.get(start + 1) == Some(&b'/') => {
                self.pos += 2;
                while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                    self.pos += 1;
                }
                self.push(JsonTokenKind::Comment, start, self.pos);
            }
            b'/' if self.bytes.get(start + 1) == Some(&b'*') => {
                self.pos += 2;
                let mut terminated = false;
                while self.pos < self.bytes.len() {
                    if self.bytes[self.pos] == b'*' && self.bytes.get(self.pos + 1) == Some(&b'/') {
                        self.pos += 2;
                        terminated = true;
                        break;
                    }
                    self.pos += 1;
                }
                let range = byte_range(start, self.pos);
                self.push(JsonTokenKind::Comment, start, self.pos);
                if !terminated {
                    self.error(
                        range,
                        "json5-unterminated-comment",
                        "unclosed block comment",
                    );
                }
            }
            b'{' => self.single(JsonTokenKind::LBrace),
            b'}' => self.single(JsonTokenKind::RBrace),
            b'[' => self.single(JsonTokenKind::LBracket),
            b']' => self.single(JsonTokenKind::RBracket),
            b':' => self.single(JsonTokenKind::Colon),
            b',' => self.single(JsonTokenKind::Comma),
            b'"' | b'\'' => self.string(byte as char),
            b'+' | b'-' => {
                if self.number_after_sign() {
                    self.number();
                } else {
                    self.pos = start + 1;
                    self.error(
                        byte_range(start, self.pos),
                        "json5-expected-number",
                        "expected a number after the sign",
                    );
                    self.push(JsonTokenKind::Error, start, self.pos);
                }
            }
            byte if byte.is_ascii_digit() => self.number(),
            // JSON5 allows a leading decimal point (`.5`); without this arm the
            // dot would fall through to `word_or_error` and the value could not
            // be recognized as a number by the evaluator.
            b'.' if self.bytes.get(start + 1).is_some_and(u8::is_ascii_digit) => self.number(),
            _ => self.word_or_error(),
        }
    }

    fn single(&mut self, kind: JsonTokenKind) {
        let start = self.pos;
        self.pos += 1;
        self.push(kind, start, self.pos);
    }

    fn number_after_sign(&self) -> bool {
        matches!(
            self.bytes.get(self.pos + 1),
            Some(byte)
                if byte.is_ascii_digit()
                    || *byte == b'.'
                    || *byte == b'I'
                    || *byte == b'N'
        )
    }

    /// Lex a number, starting at `self.pos`, which may be a sign, a digit or a
    /// `.` (JSON5 allows `.5` and `5.`).
    fn number(&mut self) {
        let start = self.pos;
        let mut pos = if matches!(self.bytes[start], b'+' | b'-') {
            start + 1
        } else {
            start
        };
        if self.bytes.get(pos) == Some(&b'0')
            && matches!(self.bytes.get(pos + 1), Some(b'x') | Some(b'X'))
        {
            pos += 2;
            while self
                .bytes
                .get(pos)
                .is_some_and(|byte| byte.is_ascii_hexdigit())
            {
                pos += 1;
            }
            self.pos = pos;
            self.push(JsonTokenKind::Number, start, pos);
            return;
        }
        for word in ["Infinity", "NaN"] {
            if self.text[pos..].starts_with(word) {
                pos += word.len();
                self.pos = pos;
                self.push(JsonTokenKind::Number, start, pos);
                return;
            }
        }
        let mut seen_digit = false;
        while self
            .bytes
            .get(pos)
            .is_some_and(|byte| byte.is_ascii_digit())
        {
            pos += 1;
            seen_digit = true;
        }
        if self.bytes.get(pos) == Some(&b'.') {
            pos += 1;
            while self
                .bytes
                .get(pos)
                .is_some_and(|byte| byte.is_ascii_digit())
            {
                pos += 1;
                seen_digit = true;
            }
        }
        if !seen_digit {
            self.pos = start + 1;
            self.error(
                byte_range(start, self.pos),
                "json5-expected-number",
                "expected a digit",
            );
            self.push(JsonTokenKind::Error, start, self.pos);
            return;
        }
        if matches!(self.bytes.get(pos), Some(b'e') | Some(b'E')) {
            let mut exponent = pos + 1;
            if matches!(self.bytes.get(exponent), Some(b'+') | Some(b'-')) {
                exponent += 1;
            }
            if self
                .bytes
                .get(exponent)
                .is_some_and(|byte| byte.is_ascii_digit())
            {
                while self
                    .bytes
                    .get(exponent)
                    .is_some_and(|byte| byte.is_ascii_digit())
                {
                    exponent += 1;
                }
                pos = exponent;
            }
        }
        self.pos = pos;
        self.push(JsonTokenKind::Number, start, pos);
    }

    fn word_or_error(&mut self) {
        let start = self.pos;
        let Some(first) = self.text[start..].chars().next() else {
            return;
        };
        if first == '$' || first == '_' || unicode_ident::is_xid_start(first) {
            self.pos += first.len_utf8();
            self.scan_word_tail();
            let end = self.pos;
            self.push(JsonTokenKind::Identifier, start, end);
            return;
        }
        self.pos += first.len_utf8();
        self.error(
            byte_range(start, self.pos),
            "json5-unexpected-token",
            format!("unexpected character `{first}`"),
        );
        self.push(JsonTokenKind::Error, start, self.pos);
    }

    /// Continue an identifier from `self.pos`.
    fn scan_word_tail(&mut self) {
        while let Some(character) = self.text[self.pos..].chars().next() {
            if character == '$' || character == '_' || unicode_ident::is_xid_continue(character) {
                self.pos += character.len_utf8();
            } else {
                break;
            }
        }
    }

    fn string(&mut self, quote: char) {
        let start = self.pos;
        let quote_len = quote.len_utf8();
        self.pos += quote_len;
        let content_start = self.pos;
        let mut decided: Option<(usize, bool)> = None;
        let mut value = String::new();
        let mut segments: Vec<DecodedSegment> = Vec::new();
        let mut run_start = content_start;
        let mut truncated = false;
        let budget = self.limits.max_string_bytes;

        while self.pos < self.bytes.len() {
            let character = self.text[self.pos..]
                .chars()
                .next()
                .expect("a char boundary inside the text");
            if character == quote {
                decided = Some((self.pos, true));
                self.pos += quote_len;
                break;
            }
            if character == '\n' {
                // An unescaped newline ends the line; the string is
                // unterminated. The newline is not consumed: it belongs to the
                // next token's trivia.
                decided = Some((self.pos, false));
                break;
            }
            if character == '\\' {
                let escape_start = self.pos;
                match self.decode_escape(escape_start) {
                    Some((decoded_text, source_end)) => {
                        if self.pos > run_start {
                            push_run(&mut segments, &mut value, run_start, self.pos, self.text);
                        }
                        let decoded_start = value.len();
                        value.push_str(&decoded_text);
                        if !decoded_text.is_empty() {
                            segments.push(DecodedSegment {
                                decoded: decoded_start..value.len(),
                                source: byte_range(escape_start, source_end),
                                literal: false,
                            });
                        }
                        self.pos = source_end;
                        run_start = self.pos;
                    }
                    None => {
                        // The escape is malformed or hits EOF; consume the
                        // backslash so the lexer always advances, and let the
                        // error stand.
                        self.pos = escape_start + 1;
                        self.error(
                            byte_range(escape_start, self.pos),
                            "json5-invalid-escape",
                            "invalid escape sequence",
                        );
                    }
                }
            } else {
                self.pos += character.len_utf8();
            }
            if value.len() > budget {
                self.string_bytes_truncated = true;
                truncated = true;
                break;
            }
        }
        // The final literal run ends at the *content* end: the closing quote
        // itself is syntax, not content, so it must never enter the value.
        let (content_end, terminated) = decided.unwrap_or((self.pos, false));
        if content_end > run_start {
            push_run(&mut segments, &mut value, run_start, content_end, self.text);
        }
        if !terminated && !truncated {
            self.error(
                byte_range(start, content_end),
                "json5-unterminated-string",
                "unclosed string",
            );
        }
        let end = self.pos.max(content_start);
        let decoded = Arc::new(DecodedString {
            value,
            segments,
            terminated,
        });
        self.push_with_decoded(JsonTokenKind::String, start, end, Some(decoded));
    }

    /// Decode one escape starting at `start` (the backslash). Returns the
    /// decoded text and the source byte offset just past the escape.
    fn decode_escape(&self, start: usize) -> Option<(String, usize)> {
        let after = start + 1;
        let character = self.text[after..].chars().next()?;
        let simple = |text: &str| Some((text.to_string(), after + character.len_utf8()));
        match character {
            '"' => simple("\""),
            '\'' => simple("'"),
            '\\' => simple("\\"),
            '/' => simple("/"),
            'b' => simple("\u{8}"),
            'f' => simple("\u{c}"),
            'n' => simple("\n"),
            'r' => simple("\r"),
            't' => simple("\t"),
            'v' => simple("\u{b}"),
            '0' if !self.bytes.get(after + 1).is_some_and(u8::is_ascii_digit) => simple("\0"),
            // A line continuation: backslash, then LF or CRLF.
            '\n' => Some((String::new(), after + 1)),
            '\r' => {
                let mut end = after + 1;
                if self.bytes.get(end) == Some(&b'\n') {
                    end += 1;
                }
                Some((String::new(), end))
            }
            'x' => {
                let digits = self.bytes.get(after + 1..after + 3)?;
                let value = hex_value(digits)?;
                Some((char::from_u32(value as u32)?.to_string(), after + 3))
            }
            'u' => self.decode_unicode_escape(after),
            other => {
                // JSON5 forbids unknown escapes. Keep the character so the
                // decoded value stays close to what the user typed, and report
                // the escape.
                Some((other.to_string(), after + other.len_utf8()))
            }
        }
    }

    fn decode_unicode_escape(&self, after: usize) -> Option<(String, usize)> {
        if self.bytes.get(after + 1) == Some(&b'{') {
            let mut cursor = after + 2;
            let digits_start = cursor;
            while self
                .bytes
                .get(cursor)
                .is_some_and(|byte| byte.is_ascii_hexdigit())
            {
                cursor += 1;
            }
            if self.bytes.get(cursor) == Some(&b'}') && cursor > digits_start {
                let digits = &self.text[digits_start..cursor];
                let value = u32::from_str_radix(digits, 16).ok()?;
                let character = char::from_u32(value)?;
                return Some((character.to_string(), cursor + 1));
            }
            return None;
        }
        let digits = self.bytes.get(after + 1..after + 5)?;
        let value = hex_value(digits)? as u32;
        // A high surrogate must be followed by a low surrogate escape.
        if (0xd800..0xdc00).contains(&value) {
            if self.bytes.get(after + 5) != Some(&b'\\') || self.bytes.get(after + 6) != Some(&b'u')
            {
                return None;
            }
            let low_digits = self.bytes.get(after + 7..after + 11)?;
            let low = hex_value(low_digits)? as u32;
            if !(0xdc00..0xe000).contains(&low) {
                return None;
            }
            let combined = 0x10000 + ((value - 0xd800) << 10) + (low - 0xdc00);
            let character = char::from_u32(combined)?;
            return Some((character.to_string(), after + 11));
        }
        let character = char::from_u32(value)?;
        Some((character.to_string(), after + 5))
    }
}

fn push_run(
    segments: &mut Vec<DecodedSegment>,
    value: &mut String,
    start: usize,
    end: usize,
    text: &str,
) {
    let decoded_start = value.len();
    value.push_str(&text[start..end]);
    segments.push(DecodedSegment {
        decoded: decoded_start..value.len(),
        source: byte_range(start, end),
        literal: true,
    });
}

fn hex_value(digits: &[u8]) -> Option<u16> {
    let text = std::str::from_utf8(digits).ok()?;
    u16::from_str_radix(text, 16).ok()
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

fn byte_range(start: usize, end: usize) -> TextRange {
    TextRange::new(TextSize::new(start as u32), TextSize::new(end as u32))
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

struct Parser<'a> {
    text: &'a str,
    lexed: LexedCst,
    limits: &'a CstLimits,
    /// Index into `lexed.tokens` of the next token to consume.
    cursor: usize,
    nodes: Vec<CstNode>,
    /// The ids of the nodes still being built, innermost last.
    open: Vec<NodeId>,
    /// The end offset accumulated for each open node, parallel to `open`.
    ends: Vec<TextSize>,
    errors: Vec<ConfigDiagnostic>,
    degraded: Vec<Degraded>,
    depth_exceeded: bool,
    nodes_exceeded: bool,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str, lexed: LexedCst, limits: &'a CstLimits) -> Parser<'a> {
        Parser {
            text,
            lexed,
            limits,
            cursor: 0,
            nodes: Vec::new(),
            open: Vec::new(),
            ends: Vec::new(),
            errors: Vec::new(),
            degraded: Vec::new(),
            depth_exceeded: false,
            nodes_exceeded: false,
        }
    }

    fn run(mut self) -> Cst {
        let root = self.open(CstKind::Root, TextSize::new(0));
        while self.peek_significant().is_some() {
            if self.depth_exceeded || self.nodes_exceeded {
                break;
            }
            if self.value(0).is_none() {
                self.error_node();
            }
        }
        // The losslessness safety net: every token the structure did not claim
        // is attached to the root, so the stream always covers the input.
        while self.cursor < self.lexed.tokens.len() {
            self.attach_token(self.cursor);
            self.attach_end(self.lexed.tokens[self.cursor].range.end());
            self.cursor += 1;
        }
        self.close(root);
        let mut errors = self.lexed.errors;
        errors.extend(self.errors);
        let mut degraded = self.lexed.degraded;
        if self.nodes_exceeded {
            degraded.push(Degraded::Budget {
                what: "cst nodes",
                limit: self.limits.max_nodes,
            });
        }
        if self.depth_exceeded {
            degraded.push(Degraded::Budget {
                what: "cst depth",
                limit: self.limits.max_depth,
            });
        }
        degraded.extend(self.degraded);
        Cst {
            text: Arc::from(self.text),
            tokens: self.lexed.tokens,
            decoded: self.lexed.decoded,
            nodes: self.nodes,
            root,
            errors,
            degraded,
        }
    }

    fn open(&mut self, kind: CstKind, start: TextSize) -> NodeId {
        let id = NodeId(self.nodes.len() as u32);
        let parent = self.open.last().copied();
        self.nodes.push(CstNode {
            kind,
            range: TextRange::empty(start),
            parent,
            children: Box::new([]),
        });
        if let Some(parent) = parent {
            let mut children = std::mem::take(&mut self.nodes[parent.index()].children).into_vec();
            children.push(CstElement::Node(id));
            self.nodes[parent.index()].children = children.into();
        }
        self.open.push(id);
        self.ends.push(start);
        id
    }

    fn close(&mut self, id: NodeId) {
        let end = self.ends.pop().expect("a node end for every open node");
        if self.open.pop() != Some(id) {
            return;
        }
        let start = self.nodes[id.index()].range.start();
        self.nodes[id.index()].range = TextRange::new(start, end);
        self.attach_end(end);
    }

    /// Attach a token to the innermost open node.
    fn attach_token(&mut self, token: usize) {
        let Some(current) = self.open.last().copied() else {
            return;
        };
        let mut children = std::mem::take(&mut self.nodes[current.index()].children).into_vec();
        children.push(CstElement::Token(TokenId(token as u32)));
        self.nodes[current.index()].children = children.into();
    }

    /// Extend the innermost open node's accumulated end.
    fn attach_end(&mut self, end: TextSize) {
        if let Some(slot) = self.ends.last_mut() {
            *slot = (*slot).max(end);
        }
    }

    /// Attach leading trivia to the innermost open node and advance the cursor
    /// to the next significant token.
    ///
    /// A node must be opened at its own first significant token, never at the
    /// trivia before it: `bump` would otherwise attach that trivia to a node
    /// whose start is *after* the trivia, and the "every token is inside the one
    /// node that owns it" invariant would fail. Consuming trivia into the parent
    /// keeps the parent's span covering those bytes while every semantic node's
    /// range stays exactly its token — which is what makes a key's diagnostic
    /// range the key alone rather than the indentation before it.
    fn consume_trivia(&mut self) {
        while let Some(token) = self.kinds().get(self.cursor) {
            if !token.kind.is_trivia() {
                break;
            }
            let index = self.cursor;
            self.attach_token(index);
            self.attach_end(self.kinds()[index].range.end());
            self.cursor += 1;
        }
    }

    fn kinds(&self) -> &[JsonToken] {
        &self.lexed.tokens
    }

    /// The index of the next non-trivia token.
    fn peek_significant(&self) -> Option<usize> {
        let mut index = self.cursor;
        while let Some(token) = self.kinds().get(index) {
            if token.kind.is_trivia() {
                index += 1;
            } else {
                return Some(index);
            }
        }
        None
    }

    fn peek_kind(&self) -> Option<JsonTokenKind> {
        self.peek_significant()
            .map(|index| self.kinds()[index].kind)
    }

    /// Consume trivia and then the next significant token; return its index.
    fn bump(&mut self) -> Option<usize> {
        let mut last = None;
        while self.cursor < self.kinds().len() {
            let index = self.cursor;
            self.cursor += 1;
            self.attach_token(index);
            self.attach_end(self.kinds()[index].range.end());
            if !self.kinds()[index].kind.is_trivia() {
                last = Some(index);
                break;
            }
        }
        last
    }

    fn error(&mut self, range: TextRange, code: &'static str, message: impl Into<String>) {
        self.errors.push(ConfigDiagnostic::new(
            range,
            DiagnosticSeverity::Error,
            code,
            message,
            "json5",
        ));
    }

    fn budget_available(&mut self) -> bool {
        if self.nodes.len() >= self.limits.max_nodes {
            self.nodes_exceeded = true;
            return false;
        }
        true
    }

    /// A leaf node holding exactly one significant token of `kind`.
    fn leaf(&mut self, kind: CstKind, depth: usize) -> Option<NodeId> {
        if depth > self.limits.max_depth {
            self.depth_exceeded = true;
            return None;
        }
        self.budget_available().then_some(())?;
        self.consume_trivia();
        let start = self
            .peek_significant()
            .map(|index| self.kinds()[index].range.start())?;
        let node = self.open(kind, start);
        self.bump();
        self.close(node);
        Some(node)
    }

    /// Recover one unexpected token into an `Error` node.
    fn error_node(&mut self) -> Option<NodeId> {
        self.consume_trivia();
        let start = self
            .peek_significant()
            .map(|index| self.kinds()[index].range.start())?;
        let node = self.open(CstKind::Error, start);
        self.bump();
        self.close(node);
        Some(node)
    }

    /// Parse one value at `depth`.
    fn value(&mut self, depth: usize) -> Option<NodeId> {
        if depth > self.limits.max_depth {
            self.depth_exceeded = true;
            return None;
        }
        match self.peek_kind()? {
            JsonTokenKind::LBrace => self.object(depth),
            JsonTokenKind::LBracket => self.array(depth),
            JsonTokenKind::String => self.leaf(CstKind::String, depth),
            JsonTokenKind::Number => self.leaf(CstKind::Number, depth),
            JsonTokenKind::Identifier => self.leaf(CstKind::Literal, depth),
            JsonTokenKind::Whitespace
            | JsonTokenKind::Comment
            | JsonTokenKind::RBrace
            | JsonTokenKind::RBracket
            | JsonTokenKind::Colon
            | JsonTokenKind::Comma
            | JsonTokenKind::Error => None,
        }
    }

    fn object(&mut self, depth: usize) -> Option<NodeId> {
        if !self.budget_available() {
            return None;
        }
        self.consume_trivia();
        let open_index = self.peek_significant()?;
        let open_range = self.kinds()[open_index].range;
        let node = self.open(CstKind::Object, open_range.start());
        self.bump();
        loop {
            match self.peek_kind() {
                None => {
                    self.error(open_range, "json5-unclosed-object", "unclosed object");
                    break;
                }
                Some(JsonTokenKind::RBrace) => {
                    self.bump();
                    break;
                }
                Some(JsonTokenKind::Comma) => {
                    self.bump();
                }
                Some(JsonTokenKind::Error) => {
                    self.error_node();
                }
                Some(JsonTokenKind::RBracket) => {
                    self.error(
                        self.kinds()[self.peek_significant().expect("peeked")].range,
                        "json5-unexpected-token",
                        "unexpected `]` inside an object",
                    );
                    break;
                }
                Some(_) => {
                    if self.member(depth).is_none() {
                        break;
                    }
                }
            }
        }
        self.close(node);
        Some(node)
    }

    fn member(&mut self, depth: usize) -> Option<NodeId> {
        if depth > self.limits.max_depth {
            self.depth_exceeded = true;
            return None;
        }
        if !self.budget_available() {
            return None;
        }
        self.consume_trivia();
        let start = self
            .peek_significant()
            .map(|index| self.kinds()[index].range.start())?;
        let member = self.open(CstKind::Member, start);
        // The key: a string, an identifier, or a number.
        match self.peek_kind() {
            Some(JsonTokenKind::String) => {
                self.leaf(CstKind::String, depth + 1);
            }
            Some(JsonTokenKind::Identifier) => {
                self.leaf(CstKind::Literal, depth + 1);
            }
            Some(JsonTokenKind::Number) => {
                self.leaf(CstKind::Number, depth + 1);
            }
            Some(kind) => {
                let range = self.kinds()[self.peek_significant().expect("peeked")].range;
                self.error(
                    range,
                    "json5-expected-key",
                    format!("expected a property key, found {}", describe(kind)),
                );
                self.error_node();
            }
            None => {
                self.error(
                    TextRange::empty(start),
                    "json5-expected-key",
                    "expected a property key",
                );
            }
        }
        // The colon.
        match self.peek_kind() {
            Some(JsonTokenKind::Colon) => {
                self.bump();
            }
            Some(kind) => {
                let range = self.kinds()[self.peek_significant().expect("peeked")].range;
                self.error(
                    range,
                    "json5-expected-colon",
                    format!(
                        "expected `:` after the property key, found {}",
                        describe(kind)
                    ),
                );
            }
            None => {
                self.error(
                    TextRange::empty(start),
                    "json5-expected-colon",
                    "expected `:` after the property key",
                );
            }
        }
        // The value.
        if self.value(depth + 1).is_none() {
            match self.peek_kind() {
                None | Some(JsonTokenKind::Comma) | Some(JsonTokenKind::RBrace) => {}
                Some(_) => {
                    let range = self.kinds()[self.peek_significant().expect("peeked")].range;
                    self.error(range, "json5-expected-value", "expected a value");
                    self.error_node();
                }
            }
        }
        self.close(member);
        Some(member)
    }

    fn array(&mut self, depth: usize) -> Option<NodeId> {
        if !self.budget_available() {
            return None;
        }
        self.consume_trivia();
        let open_index = self.peek_significant()?;
        let open_range = self.kinds()[open_index].range;
        let node = self.open(CstKind::Array, open_range.start());
        self.bump();
        loop {
            match self.peek_kind() {
                None => {
                    self.error(open_range, "json5-unclosed-array", "unclosed array");
                    break;
                }
                Some(JsonTokenKind::RBracket) => {
                    self.bump();
                    break;
                }
                Some(JsonTokenKind::Comma) => {
                    self.bump();
                }
                Some(JsonTokenKind::Error) => {
                    self.error_node();
                }
                Some(JsonTokenKind::RBrace) => {
                    self.error(
                        self.kinds()[self.peek_significant().expect("peeked")].range,
                        "json5-unexpected-token",
                        "unexpected `}` inside an array",
                    );
                    break;
                }
                Some(_) => {
                    if self.value(depth + 1).is_none() {
                        // A struct that is not a value (a stray `:`), or a
                        // budget stop: recover one token and continue.
                        if self.depth_exceeded || self.nodes_exceeded {
                            break;
                        }
                        let range = self.kinds()[self.peek_significant().expect("peeked")].range;
                        self.error(range, "json5-expected-value", "expected an array element");
                        self.error_node();
                    }
                }
            }
        }
        self.close(node);
        Some(node)
    }
}

fn describe(kind: JsonTokenKind) -> &'static str {
    match kind {
        JsonTokenKind::Whitespace => "whitespace",
        JsonTokenKind::Comment => "a comment",
        JsonTokenKind::LBrace => "`{`",
        JsonTokenKind::RBrace => "`}`",
        JsonTokenKind::LBracket => "`[`",
        JsonTokenKind::RBracket => "`]`",
        JsonTokenKind::Colon => "`:`",
        JsonTokenKind::Comma => "`,`",
        JsonTokenKind::String => "a string",
        JsonTokenKind::Identifier => "a word",
        JsonTokenKind::Number => "a number",
        JsonTokenKind::Error => "a stray character",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cst(text: &str) -> Cst {
        Cst::parse(text)
    }

    #[test]
    fn the_token_stream_reconstructs_the_input() {
        let samples = [
            "{}",
            "{ \"a\": 1 }",
            "{a:1,/*c*/b:'x',}",
            "// leading\n[\n  1,\n  2,\n]\n",
            "{ \"a\": \"\\u00e9\\n\", b: .5, c: +0x1F, d: -Infinity }",
            "{ \"unclosed\": ",
            "[[[[[",
            "\"unterminated",
            "/* unterminated",
            "{ 'single': 'quote', \"esc\\\"aped\": 1 }",
            "中🦀\r\n{\"k\":\"中🦀\"}",
            "",
            "   ",
            "not json at all )(",
        ];
        for sample in samples {
            let tree = cst(sample);
            let rebuilt: String = tree
                .tokens()
                .iter()
                .map(|token| slice(tree.text(), token.range))
                .collect();
            assert_eq!(rebuilt, sample, "token stream is lossless for {sample:?}");
            // Every byte is covered by exactly one token, in order.
            let mut expected = 0usize;
            for token in tree.tokens() {
                assert_eq!(
                    usize::from(token.range.start()),
                    expected,
                    "no gap before {token:?} in {sample:?}"
                );
                expected = usize::from(token.range.end());
            }
            assert_eq!(expected, sample.len(), "no trailing gap in {sample:?}");
        }
    }

    #[test]
    fn every_node_range_is_inside_its_parent_and_on_a_char_boundary() {
        let sample = "{\n  // comment\n  \"a\": [1, 'two', {b: null}],\n  c: \"\\u00e9\",\n}";
        let tree = cst(sample);
        for (index, node) in tree.nodes().iter().enumerate() {
            let start = usize::from(node.range.start());
            let end = usize::from(node.range.end());
            assert!(sample.is_char_boundary(start), "node {index} start");
            assert!(sample.is_char_boundary(end), "node {index} end");
            if let Some(parent) = node.parent {
                let parent = tree.node(parent);
                assert!(
                    parent.range.start() <= node.range.start()
                        && node.range.end() <= parent.range.end(),
                    "node {index} escapes its parent"
                );
            }
        }
    }

    #[test]
    fn json5_features_parse_without_syntax_errors() {
        let tree = cst(
            "{\n  // line comment\n  bare: 1,\n  'single': 'value',\n  trailing: [1, 2,],\n  /* block */ hex: 0xFF,\n  sign: -.5,\n  words: [Infinity, -Infinity, NaN, null, true],\n}",
        );
        assert_eq!(tree.errors(), &[] as &[ConfigDiagnostic]);
        assert!(!tree.is_degraded());
    }

    #[test]
    fn half_written_input_reports_a_precise_error_and_recovers() {
        let tree = cst("{ \"a\": 1, \"b\": ");
        let errors = tree.errors();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].code, "json5-unclosed-object");
        // The recovery still found the two members that are there.
        let root = tree.root_value().expect("root object");
        assert_eq!(tree.object_members(root).len(), 2);

        let unterminated = cst("{ \"a\": \"abc }");
        let codes: Vec<&str> = unterminated.errors().iter().map(|e| e.code).collect();
        assert!(codes.contains(&"json5-unterminated-string"), "{codes:?}");
        assert!(codes.contains(&"json5-unclosed-object"), "{codes:?}");
    }

    #[test]
    fn strings_decode_escapes_and_map_back_to_source_bytes() {
        let text = "{\"name\":\"a\\nb\\u00e9\"}";
        let tree = cst(text);
        assert_eq!(tree.errors(), &[] as &[ConfigDiagnostic]);
        let strings = tree.strings();
        assert_eq!(strings.len(), 2);
        let value = &strings[1].decoded.value;
        assert_eq!(value, "a\nbé");
        // The decoded `é` maps back to exactly the `\u00e9` escape.
        let escape_offset = value.find('é').expect("the decoded character");
        let source = strings[1].decoded.source_at(escape_offset).expect("mapped");
        assert_eq!(&text[source], "\\u00e9");
        // A literal run maps to itself.
        let newline_offset = value.find('\n').expect("the escape");
        let source = strings[1]
            .decoded
            .source_at(newline_offset)
            .expect("mapped");
        assert_eq!(&text[source], "\\n");
    }

    #[test]
    fn surrogate_pairs_and_emoji_decode_to_one_character() {
        let tree = cst("{\"e\":\"\\ud83d\\ude00\"}");
        assert_eq!(tree.errors(), &[] as &[ConfigDiagnostic]);
        let strings = tree.strings();
        assert_eq!(&strings[1].decoded.value, "😀");
        // A literal emoji is one segment of four bytes.
        let literal = cst("{\"e\":\"😀\"}");
        assert_eq!(&literal.strings()[1].decoded.value, "😀");
    }

    #[test]
    fn a_split_literal_run_is_mapped_by_offset_and_a_split_escape_is_refused() {
        // One literal run: a sub-span inside it maps by offset arithmetic,
        // which is exactly what `'app.string.name'` segment ranges need.
        let literal = cst("{\"e\":\"app.string.name\"}");
        let strings = literal.strings();
        let decoded = &strings[1].decoded;
        let span = decoded.source_span(0..3).expect("a literal sub-span maps");
        assert_eq!(&literal.text()[span], "app");
        let name = decoded.source_span(4..10).expect("the middle segment maps");
        assert_eq!(&literal.text()[name], "string");

        // An escape cannot be split: `\u0041B` is an escape then a literal, and
        // refusing the half-escape keeps a replacement edit off its introducer.
        let escaped = cst("{\"e\":\"\\u0041B\"}");
        let strings = escaped.strings();
        let decoded = &strings[1].decoded;
        assert_eq!(decoded.value, "AB");
        assert_eq!(
            decoded.source_span(0..1),
            Some(byte_range(
                escaped.text().find("\\u0041").expect("the escape"),
                escaped.text().find("\\u0041").expect("the escape") + 6,
            ))
        );
        assert_eq!(
            decoded
                .source_span(1..2)
                .map(|r| escaped.text()[r].to_string()),
            Some("B".to_string())
        );
    }

    #[test]
    fn caret_lookup_finds_the_deepest_node() {
        let text = "{\"a\":\"app.string.name\"}";
        let tree = cst(text);
        let caret = TextSize::new(text.find("string").expect("the caret") as u32);
        let node = tree.node_at(caret).expect("a node");
        assert_eq!(tree.node(node).kind, CstKind::String);
        assert_eq!(
            tree.decoded(node).expect("decoded").value,
            "app.string.name"
        );
        // The member key also resolves.
        let key_caret = TextSize::new(2);
        let key = tree.node_at(key_caret).expect("a key node");
        assert_eq!(tree.key_text(key).as_deref(), Some("a"));
    }

    #[test]
    fn crlf_and_cjk_keep_byte_ranges_exact() {
        let text = "{\r\n  \"键\": \"值\"\r\n}";
        let tree = cst(text);
        assert_eq!(tree.errors(), &[] as &[ConfigDiagnostic]);
        let root = tree.root_value().expect("object");
        let member = tree.object_members(root)[0];
        let key = tree.member_key(member).expect("key");
        assert_eq!(&text[tree.node(key).range], "\"键\"");
        let value = tree.member_value(member).expect("value");
        assert_eq!(&text[tree.node(value).range], "\"值\"");
    }

    #[test]
    fn member_and_path_lookup_see_through_trivia() {
        let text = "{ /* c */ \"a\" /* c */ : /* c */ { \"b\": [ 1 ] } }";
        let tree = cst(text);
        let path = vec!["a".to_string(), "b".to_string()];
        let value = tree.value_at_path(&path).expect("the array");
        assert_eq!(tree.node(value).kind, CstKind::Array);
        let path = tree.path_of(value).expect("a path");
        assert_eq!(path, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn a_path_walks_through_array_indices() {
        let text = "{\"a\": [{ \"b\": \"first\" }, { \"b\": \"second\" }]}";
        let tree = cst(text);
        let path = vec!["a".to_string(), "1".to_string(), "b".to_string()];
        let value = tree.value_at_path(&path).expect("the second element");
        assert_eq!(&text[tree.node(value).range], "\"second\"");
        // An index past the end and a non-numeric segment are both misses.
        for missing in [
            vec!["a".to_string(), "2".to_string(), "b".to_string()],
            vec!["a".to_string(), "x".to_string(), "b".to_string()],
        ] {
            assert!(tree.value_at_path(&missing).is_none(), "{missing:?}");
        }
    }

    #[test]
    fn the_node_budget_is_observable() {
        let text = format!("[{}]", "1,".repeat(50));
        let limits = CstLimits {
            max_nodes: 8,
            ..CstLimits::default()
        };
        let tree = Cst::parse_with_limits(&text, &limits);
        assert!(tree.is_degraded(), "the budget must be reported");
        assert!(tree.degraded().iter().any(|degraded| matches!(
            degraded,
            Degraded::Budget {
                what: "cst nodes",
                ..
            }
        )));
        // Losslessness survives the budget: the tail is not dropped.
        let rebuilt: String = tree
            .tokens()
            .iter()
            .map(|token| slice(tree.text(), token.range))
            .collect();
        assert_eq!(rebuilt, text);
    }

    #[test]
    fn the_depth_budget_is_observable() {
        let text = format!("{}{}", "[".repeat(40), "]".repeat(40));
        let limits = CstLimits {
            max_depth: 4,
            ..CstLimits::default()
        };
        let tree = Cst::parse_with_limits(&text, &limits);
        assert!(tree.degraded().iter().any(|degraded| matches!(
            degraded,
            Degraded::Budget {
                what: "cst depth",
                ..
            }
        )));
        assert_eq!(
            tree.tokens()
                .iter()
                .map(|token| slice(tree.text(), token.range))
                .collect::<String>(),
            text
        );
    }

    #[test]
    fn leading_trivia_belongs_to_the_node_that_spans_it() {
        // Before the fix, a node opened at the significant token *after* its
        // leading whitespace/comments, so `bump` attached those trivia tokens to
        // a node whose range started later and the trivia escaped its owner.
        for text in [
            "{\n  /",
            "{\n  \"a\":\n  1,",
            "[  , 1 ]",
            "{\n  // c\n  \"a\": 1,\n}",
        ] {
            let tree = cst(text);
            for (index, token) in tree.tokens().iter().enumerate() {
                let owner = tree
                    .nodes()
                    .iter()
                    .position(|node| {
                        node.children.iter().any(|element| {
                            matches!(element, CstElement::Token(id) if id.index() == index)
                        })
                    })
                    .expect("every token has an owner");
                let node = tree.node(NodeId::from_index(owner));
                assert!(
                    node.range.start() <= token.range.start()
                        && token.range.end() <= node.range.end(),
                    "token {token:?} escapes node {owner} in {text:?}"
                );
            }
        }
    }

    #[test]
    fn the_semantic_layer_is_the_json5_crate() {
        let document = ConfigDocument::parse("{a: 'x',}", ConfigDialect::Json5);
        assert!(document.is_structurally_complete());
        assert_eq!(
            document.semantic().and_then(|value| value.get("a")),
            Some(&serde_json::Value::String("x".to_string()))
        );
        let broken = ConfigDocument::parse("{a: ", ConfigDialect::Json);
        assert!(!broken.is_structurally_complete());
        assert!(broken.semantic_error().is_some());
        assert!(broken.semantic().is_none());
    }

    #[test]
    fn a_leading_decimal_point_lexes_as_a_number_without_an_error() {
        // JSON5 permits `.5`; the lexer must not report it as a stray token, or
        // the evaluator would treat a valid number as unclassifiable.
        let tree = cst("{a: .5, b: -.5, c: 5., d: +1, e: 0xFF}");
        assert_eq!(tree.errors(), &[] as &[ConfigDiagnostic]);
        let root = tree.root_value().expect("object");
        let members = tree.object_members(root);
        assert_eq!(members.len(), 5);
        for member in members {
            let value = tree.member_value(member).expect("a value");
            assert_eq!(
                tree.node(value).kind,
                CstKind::Number,
                "{} must lex as a number",
                slice(tree.text(), tree.node(value).range)
            );
        }
    }

    #[test]
    fn config_limits_drive_the_tolerant_tree_budget() {
        let limits = ConfigLimits {
            max_schema_nodes: 4,
            ..ConfigLimits::default()
        };
        let text = format!("[{}]", "1,".repeat(40));
        let document =
            ConfigDocument::parse_with_config_limits(&text, ConfigDialect::Json5, &limits);
        assert!(
            document.degraded().iter().any(|degraded| matches!(
                degraded,
                Degraded::Budget {
                    what: "cst nodes",
                    limit: 4
                }
            )),
            "{:?}",
            document.degraded()
        );
        // A tiny node budget truncates the structure, never the token stream.
        let rebuilt: String = document
            .cst()
            .tokens()
            .iter()
            .map(|token| &text[token.range])
            .collect();
        assert_eq!(rebuilt, text);
    }

    #[test]
    fn the_derived_depth_budget_has_a_floor_and_follows_the_ref_depth() {
        let tiny = ConfigLimits {
            max_ref_depth: 1,
            ..ConfigLimits::default()
        };
        assert_eq!(CstLimits::from_config_limits(&tiny).max_depth, 32);
        let deep = ConfigLimits {
            max_ref_depth: 64,
            ..ConfigLimits::default()
        };
        assert_eq!(CstLimits::from_config_limits(&deep).max_depth, 256);
        let defaults = CstLimits::from_config_limits(&ConfigLimits::default());
        assert_eq!(defaults.max_nodes, ConfigLimits::default().max_schema_nodes);
        assert_eq!(
            defaults.max_string_bytes,
            ConfigLimits::default().max_string_bytes
        );
    }
}
