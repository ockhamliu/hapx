//! `$r(...)` occurrences over the real ArkTS syntax tree.
//!
//! This module finds the **syntactically certain** global `$r('app.type.name')`
//! (and `$rawfile('name')`) calls in a green tree. It never searches text: a
//! call is recognized only as a [`SyntaxKind::CallExpression`] whose first
//! child is the plain identifier `$r`/`$rawfile`, and the reference is only
//! read from the call's first string-literal argument.
//!
//! # Failing closed
//!
//! A shape the reader cannot prove contributes **no** resource identity:
//!
//! * a local, parameter or import binding named `$r` sets
//!   [`RCall::shadowed`], and every query skips shadowed calls;
//! * a template literal (interpolated or not) is [`ResourceRefParse::Dynamic`];
//! * a non-literal argument, an unknown kind, or an argument with fewer or more
//!   than three segments is [`ResourceRefParse::NotResource`], and
//!   [`RCall::string_literal`] is `false` for any argument that is not exactly
//!   one string-literal token (`'app.string.' + suffix`, `'x'.toString()`,
//!   `'x' as string`): its run-time value is not a syntactic fact, so the
//!   reference layer must treat it as opaque rather than as a literal;
//! * `sys.<kind>.<name>` is [`ResourceRefParse::Sys`] with a distinct
//!   [`SysResourceRefParse`](super::sys_raw::SysResourceRefParse) — a **system**
//!   identity, never an app [`ResourceId`];
//! * `$rawfile(...)` is [`ResourceRefParse::Rawfile`] with [`RCall::is_rawfile`]
//!   set; resolution lives in [`super::sys_raw`], and its path is deliberately
//!   **not** an app resource id.
//!
//! `sys.*` and `$rawfile` are resolved by [`super::sys_raw`] against the SDK's
//! trusted table and the project's published `rawfile` listing; this reader only
//! classifies the syntactic shape so each family reaches its own query.
//!
//! # Shadowing, honestly
//!
//! The green tree carries no parent pointers, so the walk maintains its own
//! scope stack: every function-like node and block is a scope, and a `$r`
//! binding is attached to the innermost open scope when the binding node is
//! visited. A call is shadowed when any scope enclosing it declares `$r`. This
//! is a real lexical walk, not a whole-file text search — a local named `$r` in
//! a different function does **not** shadow a call here.
//!
//! Two honest limits: a `var $r` declared in a block is attached to that block
//! rather than hoisted to the function (so a call after the block would not be
//! marked shadowed), and [`r_calls_in`] only sees the subtree it is given (a
//! binding outside that subtree is invisible). Both keep the reader from
//! *inventing* a reference; neither can make a shadowed call look resolved.

use std::ops::Range;

use crate::syntax::tree::{children_with_ranges, significant_tokens};
use crate::syntax::typed_ast::declarations::NodeRef;
use crate::syntax::typed_ast::import_export::ImportDeclaration;
use crate::syntax::{GreenElement, GreenNode, SyntaxKind, TokenKind};
use crate::text::{TextPosition, TextRange};
use text_size::TextSize;

use super::model::{ResourceId, ResourceKind};
use super::sys_raw::{SysResourceRefParse, parse_sys_reference};

/// The parsed meaning of a `$r`/`$rawfile` first argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceRefParse {
    /// `app.<kind>.<name>` with a known kind.
    Static(ResourceId),
    /// `sys.<kind>.<name>` (or an in-progress `sys.` segment): a distinct
    /// **system** identity resolved by [`super::sys_raw`], never an app id.
    Sys(SysResourceRefParse),
    /// `$rawfile('name')`: recognized; resolution lives in [`super::sys_raw`]
    /// and deliberately produces no app resource id.
    Rawfile(String),
    /// A template literal (interpolated or not): the value is not a static
    /// string this reader will trust.
    Dynamic,
    /// A shape this reader refuses: an unknown kind, too few/many segments, or
    /// a non-literal argument.
    NotResource,
    /// `$r('')` / `$rawfile('')`.
    Empty,
}

/// One `$r(...)` / `$rawfile(...)` occurrence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RCall {
    /// The whole call expression: `$r('app.string.name')`.
    pub call_range: TextRange,
    /// The first argument's source range: the string literal token when there
    /// is one, the argument node otherwise, or an empty range just after `(`
    /// for a call with no argument.
    pub argument_range: TextRange,
    /// The literal's quote character (`'`, `"`, or `` ` ``). A non-literal
    /// argument reports `"`.
    pub quote: char,
    /// The literal's source text, quotes included; the non-literal argument's
    /// source text otherwise.
    pub raw: String,
    /// Whether the first argument is **exactly one string-literal token**.
    ///
    /// A non-literal expression (`'app.string.' + suffix`, `'x'.toString()`,
    /// `'x' as string`) is [`ResourceRefParse::NotResource`] with this `false`:
    /// its run-time value is not a syntactic fact, so the reference layer must
    /// treat it as an opaque dynamic call rather than as a literal that names
    /// no resource.
    pub string_literal: bool,
    pub parsed: ResourceRefParse,
    /// A local/parameter/import binding named `$r` (or `$rawfile`) is in scope.
    /// Every query must skip a shadowed call; it is never a resolved reference.
    pub shadowed: bool,
    /// Whether the callee was the `$rawfile` global rather than `$r`. Carried
    /// separately because a `$rawfile('')` empty argument parses to
    /// [`ResourceRefParse::Empty`] yet still belongs to the rawfile family.
    pub is_rawfile: bool,
}

impl RCall {
    /// Whether this call is a static resource reference the index can resolve
    /// with no further guessing.
    pub fn is_resolved_reference(&self) -> bool {
        !self.shadowed && matches!(self.parsed, ResourceRefParse::Static(_))
    }

    /// The identity this call names, when it names one statically and is not
    /// shadowed.
    pub fn id(&self) -> Option<&ResourceId> {
        match &self.parsed {
            ResourceRefParse::Static(id) if !self.shadowed => Some(id),
            _ => None,
        }
    }

    /// Whether the first argument is a quote-terminated string literal.
    ///
    /// Completion is an editing operation over an unfinished spelling. A
    /// closed `$r('app.kind.key')` already names its resource, so suggesting
    /// another namespace, kind or key changes the meaning the user wrote.
    pub fn literal_is_closed(&self) -> bool {
        self.string_literal
            && matches!(self.quote, '\'' | '"')
            && self.raw.len() >= 2
            && self.raw.starts_with(self.quote)
            && self.raw.ends_with(self.quote)
    }
}

/// Every `$r`/`$rawfile` occurrence in `root`, in document order.
///
/// `base` is the absolute position `root` starts at; the ranges returned are
/// absolute (`base + offset`), matching the crate's byte-offset contract.
pub fn r_calls_in(root: &GreenNode, base: TextPosition) -> Vec<RCall> {
    let mut frames: Vec<Frame> = Vec::new();
    let mut active: Vec<usize> = Vec::new();
    let mut candidates: Vec<Candidate> = Vec::new();
    let mut stack: Vec<Work> = vec![Work::Node(root.clone(), base, false)];

    while let Some(work) = stack.pop() {
        match work {
            Work::Exit(index) => {
                if active.last() == Some(&index) {
                    active.pop();
                }
            }
            Work::Node(node, start, var_context) => {
                let kind = node.kind();
                if kind == SyntaxKind::ImportDeclaration {
                    register_import(&node, &mut frames, &active);
                } else if kind == SyntaxKind::BindingIdentifier {
                    register_binding(&node, var_context, &mut frames, &active);
                }
                let children = children_with_ranges(&node, start);
                if kind == SyntaxKind::CallExpression
                    && let Some(candidate) = candidate(&node, start, &active)
                {
                    candidates.push(candidate);
                }
                if introduces_scope(kind) {
                    let index = frames.len();
                    frames.push(Frame {
                        local_r: false,
                        local_rawfile: false,
                        function_like: is_function_like(kind),
                    });
                    // The exit marker must be popped after the children, so it
                    // is pushed before them.
                    stack.push(Work::Exit(index));
                    active.push(index);
                }
                let child_var = if kind == SyntaxKind::VariableDeclaration {
                    is_var_declaration(&node)
                } else if is_function_like(kind) {
                    false
                } else {
                    var_context
                };
                for (child, range) in children.into_iter().rev() {
                    if let GreenElement::Node(child) = child {
                        stack.push(Work::Node(child, range.start(), child_var));
                    }
                }
            }
        }
    }

    candidates
        .into_iter()
        .map(|candidate| {
            let shadowed = candidate.frames.iter().any(|index| match candidate.global {
                Global::R => frames[*index].local_r,
                Global::Rawfile => frames[*index].local_rawfile,
            });
            RCall {
                call_range: candidate.call_range,
                argument_range: candidate.argument_range,
                quote: candidate.quote,
                raw: candidate.raw,
                string_literal: candidate.string_literal,
                parsed: candidate.parsed,
                shadowed,
                is_rawfile: candidate.global == Global::Rawfile,
            }
        })
        .collect()
}

enum Work {
    Node(GreenNode, TextPosition, bool),
    Exit(usize),
}

struct Frame {
    local_r: bool,
    local_rawfile: bool,
    function_like: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Global {
    R,
    Rawfile,
}

struct Candidate {
    call_range: TextRange,
    argument_range: TextRange,
    quote: char,
    raw: String,
    string_literal: bool,
    parsed: ResourceRefParse,
    global: Global,
    frames: Vec<usize>,
}

/// Whether `kind` opens a lexical scope this walk tracks.
fn introduces_scope(kind: SyntaxKind) -> bool {
    is_function_like(kind)
        || matches!(
            kind,
            SyntaxKind::BlockStatement
                | SyntaxKind::CatchClause
                | SyntaxKind::SwitchStatement
                | SyntaxKind::ForStatement
                | SyntaxKind::ForInStatement
                | SyntaxKind::ForOfStatement
        )
}

/// Whether `kind` is a function-like scope: `var` and imports attach here.
fn is_function_like(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::SourceFile
            | SyntaxKind::FunctionDeclaration
            | SyntaxKind::FunctionExpression
            | SyntaxKind::ArrowFunctionExpression
            | SyntaxKind::ClassDeclaration
            | SyntaxKind::ClassExpression
            | SyntaxKind::StructDeclaration
    )
}

/// Attach a `$r`/`$rawfile` binding to the scope a `var` hoists to, or to the
/// innermost scope for a lexical binding.
fn register_binding(node: &GreenNode, var_context: bool, frames: &mut [Frame], active: &[usize]) {
    let rawfile = match node.text().as_str() {
        "$r" => false,
        "$rawfile" => true,
        _ => return,
    };
    let target = if var_context {
        active
            .iter()
            .rev()
            .find(|index| frames[**index].function_like)
            .copied()
            .or_else(|| active.last().copied())
    } else {
        active.last().copied()
    };
    let Some(target) = target else {
        return;
    };
    if rawfile {
        frames[target].local_rawfile = true;
    } else {
        frames[target].local_r = true;
    }
}

/// An import clause binds every `$r`/`$rawfile` identifier it names.
///
/// `import { $r as other }` imports the name but binds `other`, so the clause
/// does **not** shadow the global: only the binding's **local** name is the
/// name this file introduces. The bindings are the typed import clause's
/// ([`ImportDeclaration`]), not a scan of the clause's spellings, so the
/// imported-name side of an alias is never mistaken for a local binding.
fn register_import(node: &GreenNode, frames: &mut [Frame], active: &[usize]) {
    let Some(target) = active.last().copied() else {
        return;
    };
    let Some(view) = ImportDeclaration::cast(NodeRef::new(node, TextPosition::new(0))) else {
        return;
    };
    for binding in view.bindings() {
        match binding.binding().text() {
            "$r" => frames[target].local_r = true,
            "$rawfile" => frames[target].local_rawfile = true,
            _ => {}
        }
    }
}

/// Whether a `VariableDeclaration` is spelled with `var`.
fn is_var_declaration(node: &GreenNode) -> bool {
    crate::syntax::tree::first_significant_token(node, TextPosition::new(0))
        .is_some_and(|(token, _)| token.text() == "var")
}

/// Read a call's callee and first argument.
fn candidate(call: &GreenNode, start: TextPosition, active: &[usize]) -> Option<Candidate> {
    let children = children_with_ranges(call, start);
    let mut callee: Option<&GreenNode> = None;
    let mut seen_lparen = false;
    let mut lparen_end: Option<TextSize> = None;
    let mut argument: Option<(&GreenNode, TextRange)> = None;
    for (child, range) in &children {
        match child {
            GreenElement::Node(node) => {
                if !seen_lparen {
                    if callee.is_none() {
                        callee = Some(node);
                    }
                } else if argument.is_none() {
                    argument = Some((node, *range));
                }
            }
            GreenElement::Token(token) => {
                if token.kind() == SyntaxKind::Token(TokenKind::LParen) {
                    seen_lparen = true;
                    lparen_end = Some(range.end());
                }
            }
        }
    }
    let global = callee_name(callee?)?;
    let call_range = TextRange::new(start, start + call.text_len());
    let (argument_range, quote, raw, string_literal, parsed) = match argument {
        Some((node, range)) => read_argument(node, range, global),
        None => (
            TextRange::empty(lparen_end.unwrap_or(call_range.end())),
            '"',
            String::new(),
            false,
            ResourceRefParse::NotResource,
        ),
    };
    Some(Candidate {
        call_range,
        argument_range,
        quote,
        raw,
        string_literal,
        parsed,
        global,
        frames: active.to_vec(),
    })
}

/// The global a callee node names, when it is the plain identifier `$r` or
/// `$rawfile`.
fn callee_name(callee: &GreenNode) -> Option<Global> {
    if callee.kind() != SyntaxKind::IdentifierExpression {
        return None;
    }
    match callee.text().as_str() {
        "$r" => Some(Global::R),
        "$rawfile" => Some(Global::Rawfile),
        _ => None,
    }
}

/// The literal/argument reading of one call argument.
fn read_argument(
    node: &GreenNode,
    range: TextRange,
    global: Global,
) -> (TextRange, char, String, bool, ResourceRefParse) {
    if node.kind() == SyntaxKind::TemplateExpression {
        return (range, '`', node.text(), false, ResourceRefParse::Dynamic);
    }
    let tokens = significant_tokens(node, range.start());
    if let Some((token, token_range)) = tokens.first().copied() {
        match token.kind() {
            SyntaxKind::Token(TokenKind::String) if tokens.len() == 1 => {
                let raw = token.text().to_string();
                let quote = raw.chars().next().unwrap_or('"');
                let decoded = decode_literal(&raw);
                let parsed = if decoded.value.is_empty() {
                    ResourceRefParse::Empty
                } else {
                    match global {
                        Global::Rawfile => ResourceRefParse::Rawfile(decoded.value),
                        Global::R => parse_r_reference(&decoded.value),
                    }
                };
                return (token_range, quote, raw, true, parsed);
            }
            SyntaxKind::Token(TokenKind::Template) if tokens.len() == 1 => {
                return (
                    token_range,
                    '`',
                    token.text().to_string(),
                    false,
                    ResourceRefParse::Dynamic,
                );
            }
            _ => {}
        }
    }
    // A non-literal expression: its value is not a syntactic fact. Callers must
    // treat it as opaque (`string_literal: false`), not as a literal that names
    // no app resource.
    (
        range,
        '"',
        node.text(),
        false,
        ResourceRefParse::NotResource,
    )
}

/// Route a decoded `$r(...)` argument to the app or system identity family.
///
/// A `sys`-namespaced spelling (`sys` itself, or anything beginning `sys.`) is
/// classified by [`parse_sys_reference`](super::sys_raw::parse_sys_reference) so
/// it carries a distinct [`SysResourceRefParse`](super::sys_raw::SysResourceRefParse);
/// every other value keeps the `app.*` rule unchanged. An unknown `sys` kind or
/// segment count degrades to [`ResourceRefParse::NotResource`] but still starts
/// with `sys`, so completion and dispatch reach the system family by segment.
fn parse_r_reference(value: &str) -> ResourceRefParse {
    if value == "sys" || value.starts_with("sys.") {
        return match parse_sys_reference(value) {
            SysResourceRefParse::NotSystemResource => ResourceRefParse::NotResource,
            other => ResourceRefParse::Sys(other),
        };
    }
    parse_reference(value)
}

/// Parse a decoded `$r` argument into a resource identity.
///
/// Exactly `app.<kind>.<name>` is accepted. `sys.*`, an unknown kind and a
/// segment count other than three are refused. An empty name after a known
/// kind (`app.string.`) is kept as a static identity with an empty name: it is
/// the normal mid-typing state, and the queries treat an empty name as "still
/// typing" rather than as a missing resource.
pub fn parse_reference(value: &str) -> ResourceRefParse {
    if value.is_empty() {
        return ResourceRefParse::Empty;
    }
    let mut segments = value.split('.');
    if segments.next() != Some("app") {
        return ResourceRefParse::NotResource;
    }
    let Some(kind) = segments.next().and_then(ResourceKind::from_element_key) else {
        return ResourceRefParse::NotResource;
    };
    let Some(name) = segments.next() else {
        return ResourceRefParse::NotResource;
    };
    if segments.next().is_some() {
        return ResourceRefParse::NotResource;
    }
    ResourceRefParse::Static(ResourceId::new(kind, name))
}

/// One run of a decoded string literal and the source bytes it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiteralSegment {
    pub decoded: Range<usize>,
    pub source: Range<usize>,
    pub literal: bool,
}

/// A string literal decoded once, with a decoded→source map.
///
/// Source offsets are relative to the literal's first byte, so a caller adds
/// the literal token's start to get an absolute range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedLiteral {
    pub value: String,
    /// The content range inside the source literal, quotes excluded.
    pub content: Range<usize>,
    pub segments: Vec<LiteralSegment>,
}

impl DecodedLiteral {
    /// The source span that produced the decoded span `decoded`, or `None` when
    /// the span cuts an escape (see
    /// [`DecodedString::source_span`](crate::config_lang::syntax::DecodedString::source_span)
    /// for the same contract).
    pub fn source_span(&self, decoded: Range<usize>) -> Option<Range<usize>> {
        if decoded.is_empty() {
            return self
                .segments
                .iter()
                .find(|segment| segment.decoded.contains(&decoded.start))
                .map(|segment| {
                    if segment.literal {
                        segment.source.start + (decoded.start - segment.decoded.start)
                            ..segment.source.start + (decoded.start - segment.decoded.start)
                    } else {
                        segment.source.clone()
                    }
                })
                .or(Some(self.content.end..self.content.end));
        }
        let mut start: Option<usize> = None;
        let mut end: Option<usize> = None;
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
                let base = segment.source.start;
                (
                    base + (covered.start - segment.decoded.start),
                    base + (covered.end - segment.decoded.start),
                )
            } else {
                if covered != segment.decoded {
                    return None;
                }
                (segment.source.start, segment.source.end)
            };
            start =
                Some(start.map_or(segment_start, |previous: usize| previous.min(segment_start)));
            end = Some(end.map_or(segment_end, |previous: usize| previous.max(segment_end)));
        }
        Some(start?..end?)
    }
}

/// Decode a quoted string literal and keep the decoded→source map.
///
/// A token that is not quoted at both ends is returned as literal content, and
/// an unterminated literal decodes to its remaining content — the same tolerant
/// contract as [`unquote_string`](crate::syntax::tree::unquote_string).
pub fn decode_literal(raw: &str) -> DecodedLiteral {
    let mut chars = raw.char_indices();
    let Some((_, first)) = chars.next() else {
        return DecodedLiteral {
            value: String::new(),
            content: 0..0,
            segments: Vec::new(),
        };
    };
    let quote = match first {
        '\'' | '"' => first,
        _ => {
            let content = 0..raw.len();
            return DecodedLiteral {
                value: raw.to_string(),
                content: content.clone(),
                segments: vec![LiteralSegment {
                    decoded: 0..raw.len(),
                    source: content,
                    literal: true,
                }],
            };
        }
    };
    let quote_len = quote.len_utf8();
    let terminated = raw.len() > quote_len && raw.ends_with(quote);
    let content_end = if terminated {
        raw.len() - quote_len
    } else {
        raw.len()
    };
    let content = quote_len..content_end;
    let mut value = String::new();
    let mut segments: Vec<LiteralSegment> = Vec::new();
    let mut run = quote_len;
    let mut position = quote_len;
    while position < content_end {
        let character = raw[position..].chars().next().expect("a char boundary");
        if character != '\\' {
            position += character.len_utf8();
            continue;
        }
        let escape_start = position;
        let Some((decoded, escape_end)) = decode_escape(raw, position) else {
            position += character.len_utf8();
            continue;
        };
        if position > run {
            push_run(&mut segments, &mut value, run, position, raw);
        }
        let decoded_start = value.len();
        value.push_str(&decoded);
        if !decoded.is_empty() {
            segments.push(LiteralSegment {
                decoded: decoded_start..value.len(),
                source: escape_start..escape_end,
                literal: false,
            });
        }
        position = escape_end;
        run = position;
    }
    if content_end > run {
        push_run(&mut segments, &mut value, run, content_end, raw);
    }
    DecodedLiteral {
        value,
        content,
        segments,
    }
}

fn push_run(
    segments: &mut Vec<LiteralSegment>,
    value: &mut String,
    start: usize,
    end: usize,
    raw: &str,
) {
    let decoded_start = value.len();
    value.push_str(&raw[start..end]);
    segments.push(LiteralSegment {
        decoded: decoded_start..value.len(),
        source: start..end,
        literal: true,
    });
}

/// Decode one escape at `start` (the backslash): `(decoded, source_end)`.
fn decode_escape(raw: &str, start: usize) -> Option<(String, usize)> {
    let after = start + 1;
    let character = raw[after..].chars().next()?;
    let simple = |text: &str| Some((text.to_string(), after + character.len_utf8()));
    match character {
        '\'' => simple("'"),
        '"' => simple("\""),
        '\\' => simple("\\"),
        '/' => simple("/"),
        'b' => simple("\u{8}"),
        'f' => simple("\u{c}"),
        'n' => simple("\n"),
        'r' => simple("\r"),
        't' => simple("\t"),
        'v' => simple("\u{b}"),
        '0' if raw
            .get(after + 1..)
            .is_none_or(|tail| !tail.starts_with(|c: char| c.is_ascii_digit())) =>
        {
            simple("\0")
        }
        '\n' => Some((String::new(), after + 1)),
        '\r' => {
            let mut end = after + 1;
            if raw[end..].starts_with('\n') {
                end += 1;
            }
            Some((String::new(), end))
        }
        'x' => {
            let digits = raw.get(after + 1..after + 3)?;
            let value = u32::from_str_radix(digits, 16).ok()?;
            Some((char::from_u32(value)?.to_string(), after + 3))
        }
        'u' => decode_unicode_escape(raw, after),
        other => Some((other.to_string(), after + other.len_utf8())),
    }
}

fn decode_unicode_escape(raw: &str, after: usize) -> Option<(String, usize)> {
    if raw[after + 1..].starts_with('{') {
        let digits_start = after + 2;
        let digits_end = raw[digits_start..].find('}')? + digits_start;
        let digits = &raw[digits_start..digits_end];
        if digits.is_empty() {
            return None;
        }
        let value = u32::from_str_radix(digits, 16).ok()?;
        return Some((char::from_u32(value)?.to_string(), digits_end + 1));
    }
    let digits = raw.get(after + 1..after + 5)?;
    let value = u32::from_str_radix(digits, 16).ok()?;
    if (0xd800..0xdc00).contains(&value) {
        if !raw[after + 5..].starts_with("\\u") {
            return None;
        }
        let low_digits = raw.get(after + 7..after + 11)?;
        let low = u32::from_str_radix(low_digits, 16).ok()?;
        if !(0xdc00..0xe000).contains(&low) {
            return None;
        }
        let combined = 0x10000 + ((value - 0xd800) << 10) + (low - 0xdc00);
        return Some((char::from_u32(combined)?.to_string(), after + 11));
    }
    Some((char::from_u32(value)?.to_string(), after + 5))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::parse;

    fn calls(source: &str) -> Vec<RCall> {
        r_calls_in(&parse(source).green, TextPosition::new(0))
    }

    #[test]
    fn a_single_quoted_static_call_has_exact_ranges() {
        let source = "const x = $r('app.string.app_name');";
        let found = calls(source);
        assert_eq!(found.len(), 1);
        let call = &found[0];
        assert_eq!(&source[call.call_range], "$r('app.string.app_name')");
        assert_eq!(&source[call.argument_range], "'app.string.app_name'");
        assert_eq!(call.quote, '\'');
        assert_eq!(
            call.parsed,
            ResourceRefParse::Static(ResourceId::new(ResourceKind::String, "app_name"))
        );
        assert!(!call.shadowed);
    }

    #[test]
    fn an_escaped_name_is_decoded_but_the_range_is_the_source() {
        let source = "const x = $r('app.string.a\\u0062c');";
        let found = calls(source);
        assert_eq!(
            found[0].parsed,
            ResourceRefParse::Static(ResourceId::new(ResourceKind::String, "abc"))
        );
        assert_eq!(&source[found[0].argument_range], "'app.string.a\\u0062c'");
    }

    #[test]
    fn extra_arguments_do_not_break_the_reference() {
        let found = calls("const x = $r('app.string.a', [1, 2]);");
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].parsed,
            ResourceRefParse::Static(ResourceId::new(ResourceKind::String, "a"))
        );
    }

    #[test]
    fn non_static_shapes_fail_closed() {
        assert_eq!(
            calls("const x = $r(`app.string.a`);")[0].parsed,
            ResourceRefParse::Dynamic
        );
        assert_eq!(
            calls("const x = $r(`app.string.${n}`);")[0].parsed,
            ResourceRefParse::Dynamic
        );
        assert_eq!(
            calls("const n = 'app.string.a';\nconst x = $r(n);")[0].parsed,
            ResourceRefParse::NotResource
        );
        assert_eq!(
            calls("const x = $r('sys.string.a');")[0].parsed,
            ResourceRefParse::Sys(SysResourceRefParse::Static(
                super::super::sys_raw::SysResourceId::new(
                    super::super::sys_raw::SysResourceKind::String,
                    "a"
                )
            ))
        );
        assert_eq!(
            calls("const x = $r('sys.frobnicate.a');")[0].parsed,
            ResourceRefParse::NotResource,
            "an unknown sys kind degrades to not-a-resource"
        );
        assert_eq!(
            calls("const x = $r('app.string.a.b');")[0].parsed,
            ResourceRefParse::NotResource
        );
        assert_eq!(
            calls("const x = $r('app.frobnicate.a');")[0].parsed,
            ResourceRefParse::NotResource
        );
        assert_eq!(
            calls("const x = $r('');")[0].parsed,
            ResourceRefParse::Empty
        );
        assert_eq!(
            calls("const x = $rawfile('data.txt');")[0].parsed,
            ResourceRefParse::Rawfile("data.txt".to_string())
        );
        assert!(
            calls("const x = $rawfile('data.txt');")[0].is_rawfile,
            "the rawfile global is carried separately from the parse"
        );
        assert!(
            !calls("const x = $r('app.string.a');")[0].is_rawfile,
            "a `$r` call is not a rawfile call"
        );
    }

    #[test]
    fn a_local_binding_marks_its_call_shadowed() {
        let source = "function f() { const $r = (s: string) => s; return $r('app.string.a'); }";
        let found = calls(source);
        assert_eq!(found.len(), 1);
        assert!(found[0].shadowed);
        assert!(found[0].id().is_none());
        assert!(!found[0].is_resolved_reference());
    }

    #[test]
    fn a_binding_in_another_function_does_not_shadow() {
        let source = "function a() { const $r = 1; }\nfunction b() { return $r('app.string.a'); }";
        let found = calls(source);
        let call = found
            .iter()
            .find(|call| call.raw.contains("app.string.a"))
            .expect("call");
        assert!(!call.shadowed);
    }

    #[test]
    fn an_import_marks_calls_shadowed() {
        let source = "import { $r } from './x';\nconst x = $r('app.string.a');";
        assert!(calls(source)[0].shadowed);
    }

    #[test]
    fn a_parameter_marks_calls_shadowed() {
        let source = "function f($r: (s: string) => void) { $r('app.string.a'); }";
        assert!(calls(source)[0].shadowed);
    }
}
