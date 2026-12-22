//! Fault-tolerant lexer.
//!
//! Tokenizes ArkTS/TypeScript source including ArkUI-specific syntax.
//! Template interpolation is emitted as template head/middle/tail tokens and
//! ordinary expression tokens, so `${...}` is available to later parsers.

use crate::config::LanguageMode;
use crate::text::TextRange;
use text_size::TextSize;

use super::error::SyntaxError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Ident,
    /// ECMAScript private identifier, including the leading `#`.
    PrivateIdent,
    /// Reserved words are kept as `Ident`; callers compare `source[range]`.
    Number,
    /// `123n` bigint literal.
    BigInt,
    /// Single- or double-quoted string.
    String,
    /// Static ETS character literal: a lowercase `c` immediately followed by a
    /// single-quoted string, e.g. `c'a'`, `c'\n'`, `c'\u0041'`.
    ///
    /// Only the explicit [`LanguageMode::EtsStatic`] lexes this form. In every
    /// other mode the `c` is an identifier and the quoted text a string, which
    /// is exactly what ArkTS 1.1, TypeScript and JavaScript already read.
    Char,
    /// ECMAScript regular-expression literal, including flags.
    Regex,
    /// A template without interpolation.
    Template,
    /// Starts an interpolated template; includes the opening backtick and `${`.
    TemplateHead,
    /// Continues an interpolated template; includes both `}` and `${`.
    TemplateMiddle,
    /// Ends an interpolated template; includes `}` and the closing backtick.
    TemplateTail,

    // Punctuation.
    At,
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Comma,
    Dot,
    QuestionDot,
    Semi,
    Colon,
    Question,
    QuestionQuestion,
    QuestionQuestionEq,
    Ellipsis,
    Arrow,
    Exclamation,
    Tilde,
    Amp,
    Pipe,
    Caret,
    Percent,
    Star,
    StarStar,
    Slash,
    Plus,
    Minus,
    Lt,
    Gt,
    LtLt,
    GtGt,
    GtGtGt,
    Eq,
    EqEq,
    EqEqEq,
    BangEq,
    BangEqEq,
    LtEq,
    GtEq,
    AmpAmp,
    PipePipe,
    AmpAmpEq,
    PipePipeEq,
    PlusPlus,
    MinusMinus,
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,
    PercentEq,
    StarStarEq,
    AmpEq,
    PipeEq,
    CaretEq,
    LtLtEq,
    GtGtEq,
    GtGtGtEq,

    /// An illegal character that could not be classified.
    Unknown,
    Eof,
}

/// A token spans `[range.start, range.end)`; use `&source[range]` for text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub range: TextRange,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lexed {
    pub tokens: Vec<Token>,
    pub errors: Vec<SyntaxError>,
}

/// Lex `source` in the ordinary ArkTS 1.1 grammar; never panics on arbitrary
/// input. Errors are reported for illegal characters and unterminated
/// strings/templates/comments.
pub fn lex(source: &str) -> Lexed {
    lex_with_mode(source, LanguageMode::ArkTs)
}

/// Lex `source` for an explicit language mode.
///
/// The mode reaches the scanner because two static ETS forms are lexical:
/// the `c'…'` character literal and the `f` numeric suffix. Both are read only
/// under [`LanguageMode::EtsStatic`]; the ordinary ArkTS 1.1 path keeps the
/// default reading of the same bytes.
pub fn lex_with_mode(source: &str, mode: LanguageMode) -> Lexed {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut errors = Vec::new();
    // A file-leading BOM is file trivia, not source text (see
    // [`leading_byte_order_mark`]): the walk starts after it, so the mark is
    // never a token and never a diagnostic, while every later offset stays an
    // offset into the text the caller handed us.
    let bom = leading_byte_order_mark(bytes);
    let mut offset = bom;
    // Brace depth of each open `${...}` interpolation, innermost last.
    let mut template_interpolations = Vec::<usize>::new();

    while offset < bytes.len() {
        let byte = bytes[offset];

        if offset == bom && bytes[offset..].starts_with(b"#!") {
            offset += 2;
            while offset < bytes.len() && bytes[offset] != b'\n' {
                offset += 1;
            }
            continue;
        }
        if byte.is_ascii_whitespace() {
            offset += 1;
            continue;
        }

        if byte == b'/' && bytes.get(offset + 1) == Some(&b'/') {
            offset += 2;
            while offset < bytes.len() && bytes[offset] != b'\n' {
                offset += 1;
            }
            continue;
        }
        if byte == b'/' && bytes.get(offset + 1) == Some(&b'*') {
            offset += 2;
            let mut terminated = false;
            while offset + 1 < bytes.len() {
                if bytes[offset] == b'*' && bytes[offset + 1] == b'/' {
                    offset += 2;
                    terminated = true;
                    break;
                }
                offset += 1;
            }
            if !terminated {
                offset = bytes.len();
                // TS 1010 anchors zero-width at EOF where `'*/'` was
                // expected.
                errors.push(SyntaxError::with_kind(
                    range(offset, offset),
                    super::error::SyntaxErrorKind::LexUnterminatedComment,
                    "'*/' expected.",
                ));
            }
            continue;
        }

        // `c'…'` is a static ETS character literal, not an identifier followed
        // by a string. The lookahead is exactly the two-byte prefix the static
        // grammar requires; `C'A'`, `c "A"` and `c` on its own stay
        // identifiers.
        if mode == LanguageMode::EtsStatic && byte == b'c' && bytes.get(offset + 1) == Some(&b'\'')
        {
            let start = offset;
            let (end, terminated, mut literal_errors) = scan_quoted_string(source, offset + 1);
            let clean = literal_errors.is_empty();
            errors.append(&mut literal_errors);
            tokens.push(token(TokenKind::Char, start, end));
            if terminated
                && clean
                && char_literal_code_units(source, offset + 2, end.saturating_sub(1)) != Some(1)
            {
                // The diagnostic covers the whole literal and is the same for
                // a two-code-unit scalar value and for an escaped sequence
                // that decodes to more than one unit.
                errors.push(SyntaxError::with_kind(
                    range(start, end),
                    super::error::SyntaxErrorKind::EtsCharLiteralLength,
                    "A static ETS character literal must contain exactly one UTF-16 code unit",
                ));
            }
            offset = end;
            continue;
        }

        if is_identifier_start(source, offset) || identifier_escape(source, offset, true).is_some()
        {
            let start = offset;
            offset = identifier_part_end(source, offset, true);
            while offset < bytes.len()
                && (is_identifier_continue(source, offset)
                    || identifier_escape(source, offset, false).is_some())
            {
                offset = identifier_part_end(source, offset, false);
            }
            tokens.push(token(TokenKind::Ident, start, offset));
            continue;
        }

        if byte == b'#'
            && bytes.get(offset + 1).is_some_and(|_| {
                is_identifier_start(source, offset + 1)
                    || identifier_escape(source, offset + 1, true).is_some()
            })
        {
            let start = offset;
            offset += 1;
            offset = identifier_part_end(source, offset, true);
            while offset < bytes.len()
                && (is_identifier_continue(source, offset)
                    || identifier_escape(source, offset, false).is_some())
            {
                offset = identifier_part_end(source, offset, false);
            }
            tokens.push(token(TokenKind::PrivateIdent, start, offset));
            continue;
        }

        if byte.is_ascii_digit()
            || byte == b'.' && bytes.get(offset + 1).is_some_and(u8::is_ascii_digit)
        {
            let (end, kind, number_errors) = scan_number(source, offset, mode);
            tokens.push(token(kind, offset, end));
            errors.extend(number_errors);
            offset = end;
            continue;
        }

        if matches!(byte, b'\'' | b'"') {
            let start = offset;
            let (end, _, mut literal_errors) = scan_quoted_string(source, offset);
            errors.append(&mut literal_errors);
            tokens.push(token(TokenKind::String, start, end));
            offset = end;
            continue;
        }

        if byte == b'`' {
            let start = offset;
            let segment = scan_template_segment(source, start, true);
            offset = segment.end;
            tokens.push(token(segment.kind, start, offset));
            if segment.opens_interpolation {
                template_interpolations.push(0);
            } else if !segment.terminated {
                // TS 1160 anchors zero-width at the end of the scanned
                // segment (EOF here).
                errors.push(unterminated_template(offset));
            }
            continue;
        }

        if byte == b'/'
            && can_start_regex(source, &tokens)
            && let Some(end) = scan_regex(source, offset)
        {
            tokens.push(token(TokenKind::Regex, offset, end));
            offset = end;
            continue;
        }

        if byte == b'{' {
            if let Some(interpolation) = template_interpolations.last_mut() {
                *interpolation += 1;
            }
        } else if byte == b'}'
            && let Some(interpolation) = template_interpolations.last_mut()
        {
            if *interpolation == 0 {
                let start = offset;
                let segment = scan_template_segment(source, start, false);
                offset = segment.end;
                tokens.push(token(segment.kind, start, offset));
                if !segment.opens_interpolation {
                    template_interpolations.pop();
                    if !segment.terminated {
                        // TS 1160 anchors zero-width at the end of the
                        // scanned segment (EOF here).
                        errors.push(unterminated_template(offset));
                    }
                }
                continue;
            }
            *interpolation -= 1;
        }

        if let Some((kind, width)) = punctuation(&bytes[offset..]) {
            tokens.push(token(kind, offset, offset + width));
            offset += width;
            continue;
        }

        let start = offset;
        if byte == b'\\' {
            // TS 1127 anchors "Invalid character." zero-width at the backslash
            // of a malformed identifier Unicode escape (baseline
            // `lex-unicode-escape-*`, gap plan §7.3). DevEco's scanner drops
            // the backslash alone and re-lexes from the next character, so
            // `\uD800x` yields the identifier `uD800x` and `\u{110000}x`
            // yields `u` followed by the brace tokens (committed baseline
            // trees lex-unicode-escape-lone-surrogate/-short/-out-of-range).
            offset += 1;
            errors.push(SyntaxError::with_kind(
                range(start, start),
                super::error::SyntaxErrorKind::LexUnicodeEscapeInvalid,
                "Invalid character.",
            ));
            continue;
        }

        offset += char_len(source, offset);
        tokens.push(token(TokenKind::Unknown, start, offset));
        // TS 1127 anchors "Invalid character." on the offending character
        // itself, one character wide (baseline `lex-unicode-escape-*` and
        // the §7.8 probes with `#`/`£`/`¥`); the range below is the full
        // scanned character, so a four-byte emoji covers both of its
        // UTF-16 code units.
        errors.push(SyntaxError::with_kind(
            range(start, offset),
            super::error::SyntaxErrorKind::LexInvalidCharacter,
            "Invalid character.",
        ));
    }

    for _ in template_interpolations {
        errors.push(unterminated_template(bytes.len()));
    }

    tokens.push(token(TokenKind::Eof, source.len(), source.len()));
    Lexed { tokens, errors }
}

#[derive(Debug, Clone, Copy)]
struct TemplateSegment {
    end: usize,
    kind: TokenKind,
    opens_interpolation: bool,
    terminated: bool,
}

/// Scan one quoted string literal starting at its opening quote.
///
/// Returns the byte offset just past the closing quote (or the stop position
/// for an unterminated literal), whether the closing quote was reached, and
/// the escape diagnostics. The caller decides the token kind, so the single
/// scan serves both ordinary strings and static ETS character literals.
fn scan_quoted_string(source: &str, start: usize) -> (usize, bool, Vec<SyntaxError>) {
    let bytes = source.as_bytes();
    let mut errors = Vec::new();
    let Some(&quote) = bytes.get(start) else {
        return (start, false, errors);
    };
    let mut offset = start + 1;
    let mut terminated = false;
    while offset < bytes.len() {
        match bytes[offset] {
            b'\\' => {
                let (end, mut escape_errors) = string_escape(source, offset);
                errors.append(&mut escape_errors);
                offset = end;
            }
            current if current == quote => {
                offset += 1;
                terminated = true;
                break;
            }
            b'\n' | b'\r' => break,
            _ => offset += char_len(source, offset),
        }
    }
    if !terminated {
        // TS 1002 anchors zero-width where the literal stopped: the newline or
        // EOF that ended the scan (token end).
        errors.push(SyntaxError::with_kind(
            range(offset, offset),
            super::error::SyntaxErrorKind::LexUnterminatedString,
            "Unterminated string literal.",
        ));
    }
    (offset, terminated, errors)
}

/// The number of UTF-16 code units a static ETS character literal's content
/// decodes to, or `None` when an escape is malformed.
///
/// The scanner already reports malformed escapes; this walk only answers the
/// static grammar's "exactly one code unit" question for a literal whose
/// escapes are well formed. It follows ECMAScript string-escape semantics for
/// the forms that can appear in the literal: a literal character contributes
/// its own UTF-16 width, `\xHH`/`\uHHHH`/`\u{…}` contribute one or two units,
/// line continuations contribute none and an ordinary escape contributes the
/// escaped character's width.
fn char_literal_code_units(
    source: &str,
    content_start: usize,
    content_end: usize,
) -> Option<usize> {
    let bytes = source.as_bytes();
    if content_start > content_end || content_end > bytes.len() {
        return None;
    }
    let mut offset = content_start;
    let mut units = 0usize;
    while offset < content_end {
        if bytes[offset] != b'\\' {
            let character = source[offset..content_end].chars().next()?;
            units = units.checked_add(character.len_utf16())?;
            offset += character.len_utf8();
            continue;
        }
        let escape = offset + 1;
        match *bytes.get(escape)? {
            b'u' if bytes.get(escape + 1) == Some(&b'{') => {
                let mut cursor = escape + 2;
                let mut value = 0u32;
                let mut digits = 0usize;
                while cursor < content_end {
                    let Some(digit) = byte_to_hex(bytes[cursor]) else {
                        break;
                    };
                    value = value.checked_mul(16)?.checked_add(digit)?;
                    cursor += 1;
                    digits += 1;
                }
                if digits == 0
                    || cursor >= content_end
                    || bytes[cursor] != b'}'
                    || value > 0x10_FFFF
                {
                    return None;
                }
                units = units.checked_add(if value > 0xFFFF { 2 } else { 1 })?;
                offset = cursor + 1;
            }
            b'u' => {
                let mut cursor = escape + 1;
                let mut digits = 0usize;
                while digits < 4 && cursor < content_end && bytes[cursor].is_ascii_hexdigit() {
                    cursor += 1;
                    digits += 1;
                }
                if digits < 4 {
                    return None;
                }
                units = units.checked_add(1)?;
                offset = cursor;
            }
            b'x' => {
                if escape + 2 >= content_end
                    || !bytes[escape + 1].is_ascii_hexdigit()
                    || !bytes[escape + 2].is_ascii_hexdigit()
                {
                    return None;
                }
                units = units.checked_add(1)?;
                offset = escape + 3;
            }
            b'\r' => {
                offset = escape + 1;
                if bytes.get(offset) == Some(&b'\n') {
                    offset += 1;
                }
            }
            b'\n' => offset = escape + 1,
            _ => {
                let character = source[escape..content_end].chars().next()?;
                units = units.checked_add(character.len_utf16())?;
                offset = escape + character.len_utf8();
            }
        }
    }
    Some(units)
}

/// TS 1160 anchors "Unterminated template literal." zero-width at the end
/// of the scanned template segment (EOF for every unterminated case).
fn unterminated_template(at: usize) -> SyntaxError {
    SyntaxError::with_kind(
        range(at, at),
        super::error::SyntaxErrorKind::LexUnterminatedTemplate,
        "Unterminated template literal.",
    )
}

fn scan_template_segment(source: &str, start: usize, initial: bool) -> TemplateSegment {
    let bytes = source.as_bytes();
    let mut offset = start + 1;
    while offset < bytes.len() {
        match bytes[offset] {
            b'\\' => {
                // A backslash escapes one whole character, whatever its
                // UTF-8 width: skipping a fixed two bytes would land inside
                // a multi-byte character and hand the walk below a position
                // that is not a character boundary. A backslash that ends
                // the source stops there, and the segment is reported
                // unterminated.
                let escaped = offset + 1;
                offset = if escaped < bytes.len() {
                    escaped + char_len(source, escaped)
                } else {
                    escaped
                };
            }
            b'`' => {
                return TemplateSegment {
                    end: offset + 1,
                    kind: if initial {
                        TokenKind::Template
                    } else {
                        TokenKind::TemplateTail
                    },
                    opens_interpolation: false,
                    terminated: true,
                };
            }
            b'$' if bytes.get(offset + 1) == Some(&b'{') => {
                return TemplateSegment {
                    end: offset + 2,
                    kind: if initial {
                        TokenKind::TemplateHead
                    } else {
                        TokenKind::TemplateMiddle
                    },
                    opens_interpolation: true,
                    terminated: false,
                };
            }
            _ => offset += char_len(source, offset),
        }
    }
    TemplateSegment {
        end: bytes.len(),
        kind: if initial {
            TokenKind::Template
        } else {
            TokenKind::TemplateTail
        },
        opens_interpolation: false,
        terminated: false,
    }
}

fn can_start_regex(source: &str, tokens: &[Token]) -> bool {
    let Some(previous) = tokens.last() else {
        return true;
    };
    match previous.kind {
        TokenKind::Ident => matches!(
            &source[usize::from(previous.range.start())..usize::from(previous.range.end())],
            "case"
                | "delete"
                | "do"
                | "else"
                | "in"
                | "instanceof"
                | "new"
                | "return"
                | "throw"
                | "typeof"
                | "void"
                | "yield"
        ),
        TokenKind::Number
        | TokenKind::BigInt
        | TokenKind::String
        | TokenKind::Char
        | TokenKind::Regex
        | TokenKind::Template
        | TokenKind::TemplateTail
        | TokenKind::PrivateIdent
        | TokenKind::RParen
        | TokenKind::RBracket
        | TokenKind::PlusPlus
        | TokenKind::MinusMinus => false,
        _ => true,
    }
}

fn scan_regex(source: &str, start: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut offset = start + 1;
    let mut in_character_class = false;
    while let Some(&byte) = bytes.get(offset) {
        match byte {
            b'\\' => {
                offset += 1;
                if offset >= bytes.len() || matches!(bytes[offset], b'\n' | b'\r') {
                    return None;
                }
                offset += char_len(source, offset);
            }
            b'[' => {
                in_character_class = true;
                offset += 1;
            }
            b']' => {
                in_character_class = false;
                offset += 1;
            }
            b'/' if !in_character_class => {
                offset += 1;
                while offset < bytes.len() && is_identifier_continue(source, offset) {
                    offset += char_len(source, offset);
                }
                return Some(offset);
            }
            b'\n' | b'\r' => return None,
            _ => offset += char_len(source, offset),
        }
    }
    None
}

fn token(kind: TokenKind, start: usize, end: usize) -> Token {
    Token {
        kind,
        range: range(start, end),
    }
}

fn range(start: usize, end: usize) -> TextRange {
    TextRange::new(size(start), size(end))
}

/// One byte offset or length of the source, as a [`TextSize`].
///
/// The `min` **saturates** rather than wraps, and for every text this crate
/// lexes it never fires: a source is read through the loader seam or held as an
/// editor overlay, and both are bounded by
/// the caller's input cap (the language server's `MAX_INPUT_FILE_BYTES`,
/// 64 MiB), so every offset this lexer computes is far inside `u32::MAX` and
/// the conversion is exact.
///
/// A caller that hands this layer longer text anyway (no route the server owns
/// does) gets a saturated, in-range range instead of a wrapped one — a
/// wrong-but-safe answer, which is what this fallback is for. It is not a claim
/// that such text is refused here.
fn size(value: usize) -> TextSize {
    TextSize::new(value.min(u32::MAX as usize) as u32)
}

/// Byte length of a file-leading UTF-8 byte-order mark, or zero when the
/// source does not open with one.
///
/// U+FEFF at the very start of a file is an encoding marker rather than source
/// text, so a file that opens with one must lex exactly like the same file
/// without it. is the measurement: hvigor's own `assembleHap` for
/// the module succeeds (exit 0), while the checker reported TS 1127 "Invalid
/// character." at 1:1 for each of the three `.ets` files that open with the
/// mark — the mark was the whole diagnostic, and it hid whatever else the file
/// had to say.
///
/// The mark is skipped **in place**: `lex` begins its walk after it instead of
/// cutting it out of the source, so every token and error range below stays an
/// offset into the text the caller handed us and the UTF-16 projection of a
/// later position — the language server projects it through its line index
/// over that same text — is the one the original
/// text has. Removing the bytes would shift every following offset and every
/// reported line/column by one code unit.
///
/// Only the leading mark is trivia — the fix is scoped to the file's encoding
/// marker, not to U+FEFF in general. A mark anywhere else keeps exactly the
/// report it has today, so this change cannot mask a real illegal character.
fn leading_byte_order_mark(bytes: &[u8]) -> usize {
    // The UTF-8 encoding of U+FEFF: `EF BB BF`.
    const MARK: &[u8] = "\u{FEFF}".as_bytes();
    if bytes.starts_with(MARK) {
        MARK.len()
    } else {
        0
    }
}

/// Byte length of the character at `offset`, total for every input position.
///
/// Walks in this lexer compute offsets with byte-level arithmetic — escape
/// skips, punctuation widths, scanner anchors — so a caller may hand this a
/// position that is not a character boundary, or one at or past the end of
/// the source. Both are resolved instead of slicing blindly: an interior
/// position resumes at the boundary of the character that contains it, and a
/// position at or past the end reports one byte, so a `while offset <
/// bytes.len()` loop still advances. Every span the lexer emits therefore
/// starts and ends on a character boundary, which callers rely on when they
/// slice the source with a token range.
fn char_len(source: &str, offset: usize) -> usize {
    let offset = offset.min(source.len());
    let offset = if source.is_char_boundary(offset) {
        offset
    } else {
        source.ceil_char_boundary(offset)
    };
    source[offset..].chars().next().map_or(1, char::len_utf8)
}

fn is_identifier_start(source: &str, offset: usize) -> bool {
    source[offset..]
        .chars()
        .next()
        .is_some_and(is_identifier_start_char)
}

fn is_identifier_continue(source: &str, offset: usize) -> bool {
    source[offset..]
        .chars()
        .next()
        .is_some_and(is_identifier_continue_char)
}

fn is_identifier_start_char(character: char) -> bool {
    matches!(character, '_' | '$') || unicode_ident::is_xid_start(character)
}

fn is_identifier_continue_char(character: char) -> bool {
    matches!(character, '_' | '$' | '\u{200c}' | '\u{200d}')
        || unicode_ident::is_xid_continue(character)
}

fn identifier_part_end(source: &str, offset: usize, start: bool) -> usize {
    identifier_escape(source, offset, start).unwrap_or_else(|| offset + char_len(source, offset))
}

/// Return the byte after a valid ECMAScript Unicode escape when its decoded
/// scalar is legal in the requested identifier position.
fn identifier_escape(source: &str, offset: usize, start: bool) -> Option<usize> {
    let bytes = source.as_bytes();
    if bytes.get(offset..offset + 2)? != b"\\u" {
        return None;
    }
    let (value, end) = if bytes.get(offset + 2) == Some(&b'{') {
        let mut cursor = offset + 3;
        let digits_start = cursor;
        let mut value = 0u32;
        while let Some(&byte) = bytes.get(cursor) {
            if byte == b'}' {
                if cursor == digits_start {
                    return None;
                }
                break;
            }
            value = value.checked_mul(16)?.checked_add(byte_to_hex(byte)?)?;
            cursor += 1;
        }
        if bytes.get(cursor) != Some(&b'}') {
            return None;
        }
        (value, cursor + 1)
    } else {
        let digits = bytes.get(offset + 2..offset + 6)?;
        let mut value = 0u32;
        for &byte in digits {
            value = value * 16 + byte_to_hex(byte)?;
        }
        (value, offset + 6)
    };
    let character = char::from_u32(value)?;
    let valid = if start {
        is_identifier_start_char(character)
    } else {
        is_identifier_continue_char(character)
    };
    valid.then_some(end)
}

fn byte_to_hex(byte: u8) -> Option<u32> {
    match byte {
        b'0'..=b'9' => Some(u32::from(byte - b'0')),
        b'a'..=b'f' => Some(u32::from(byte - b'a' + 10)),
        b'A'..=b'F' => Some(u32::from(byte - b'A' + 10)),
        _ => None,
    }
}

/// Scan the escape sequence starting at a `\` inside a quoted string
/// literal. Returns the offset where ordinary literal scanning resumes and
/// the diagnostics to report. Ordinary (non-`\u`) escapes advance past the
/// escaped character; malformed `\u` escapes stay inside the single String
/// token — scanning resumes at the reported position, so the offending
/// character is re-read as an ordinary literal character and the closing
/// quote still ends the token.
///
/// Malformed `\u` escapes carry the codes captured in the committed
/// baseline (`lex-string-unicode-escape-*`, gap plan §7.2), anchored
/// zero-width exactly where the reference anchors them:
///
/// * `\uXXXX` without four hex digits → 1125 "Hexadecimal digit
///   expected." at the first position where a hex digit was required (the
///   first invalid character, which may be the closing quote);
/// * `\u{…}` decoding above 0x10FFFF → 1198 "An extended Unicode escape
///   value must be between 0x0 and 0x10FFFF inclusive." at the closing
///   `}`;
/// * `\u{…}` meeting a non-hex character (or the literal's terminator)
///   before its `}` → 1199 "Unterminated Unicode escape sequence." at
///   that stop position;
/// * `\u{}` with no digits → 1125 at the closing `}`.
///
/// The last two forms were verified against the installed DevEco
/// reference scanner (they live outside the committed manifest).
fn string_escape(source: &str, backslash: usize) -> (usize, Vec<SyntaxError>) {
    let bytes = source.as_bytes();
    if bytes.get(backslash + 1) != Some(&b'u') {
        // Ordinary escape: skip the backslash and the escaped character.
        let end = source[backslash + 1..]
            .chars()
            .next()
            .map_or(backslash + 1, |character| {
                backslash + 1 + character.len_utf8()
            });
        return (end, Vec::new());
    }
    let mut errors = Vec::new();
    if bytes.get(backslash + 2) == Some(&b'{') {
        let mut cursor = backslash + 3;
        let mut value = 0u32;
        let mut digits = 0usize;
        while let Some(&byte) = bytes.get(cursor) {
            let Some(digit) = byte_to_hex(byte) else {
                break;
            };
            value = value.saturating_mul(16).saturating_add(digit);
            cursor += 1;
            digits += 1;
        }
        if bytes.get(cursor) == Some(&b'}') {
            if digits == 0 {
                errors.push(SyntaxError::with_kind(
                    range(cursor, cursor),
                    super::error::SyntaxErrorKind::LexHexDigitExpected,
                    "Hexadecimal digit expected.",
                ));
            } else if value > 0x10_FFFF {
                errors.push(SyntaxError::with_kind(
                    range(cursor, cursor),
                    super::error::SyntaxErrorKind::LexUnicodeEscapeValueOutOfRange,
                    "An extended Unicode escape value must be between 0x0 and 0x10FFFF inclusive.",
                ));
            } else {
                cursor += 1;
            }
        } else {
            errors.push(SyntaxError::with_kind(
                range(cursor, cursor),
                super::error::SyntaxErrorKind::LexUnterminatedUnicodeEscape,
                "Unterminated Unicode escape sequence.",
            ));
        }
        return (cursor, errors);
    }
    let mut cursor = backslash + 2;
    let mut digits = 0usize;
    while digits < 4
        && bytes
            .get(cursor)
            .is_some_and(|byte| byte.is_ascii_hexdigit())
    {
        cursor += 1;
        digits += 1;
    }
    if digits < 4 {
        errors.push(SyntaxError::with_kind(
            range(cursor, cursor),
            super::error::SyntaxErrorKind::LexHexDigitExpected,
            "Hexadecimal digit expected.",
        ));
    }
    (cursor, errors)
}

/// Scan a numeric literal; returns the token end, its token kind, and the
/// diagnostics to report (empty for a valid literal). The token always spans
/// the whole malformed literal so recovery keeps a single token.
///
/// Numeric separators are validated the way DevEco's TypeScript scanner
/// validates them (`scanner.ts` `scanNumberFragment`,
/// `scanBinaryOrOctalDigits`, `scanHexDigits`; see the [`DiagnosticCode`]
/// table in `analysis::diagnostics`). Every violating separator carries its
/// own report anchored on the separator character (baseline
/// `lex-numeric-*` cases, gap plan §7.3):
///
/// * a separator directly after a valid digit is fine;
/// * a separator directly after another separator → 6189 "Multiple
///   consecutive numeric separators are not permitted." anchored on the
///   second separator character;
/// * a separator at a digit-fragment start (after `.`, `e`, `e+`/`e-`, or a
///   radix prefix) or as the literal's final character → 6188 "Numeric
///   separators are not allowed here." anchored on the separator character.
///
/// Radix-prefixed literals (`0x`, `0b`, `0o`) additionally classify:
///
/// * zero radix digits → "<Radix> digit expected." anchored zero-width at
///   the position where the digit walk stopped (after any leading
///   separators), exactly where the TypeScript scanner fires it;
/// * valid radix digits followed by a decimal digit run → the radix literal
///   ends before the run and "',' expected." (TS 1005) spans the run, since
///   DevEco's parser reports the stray number where a separator belongs;
/// * bigint suffix misuse (`1.5n` → TS 1353, `1e2n` → TS 1352) and an empty
///   exponent (`1e`, `1e+` → TS 1124 "Digit expected.", anchored zero-width
///   at the scan stop) report the codes captured in the committed baseline
///   (`lex-bigint-*`, `lex-empty-exponent`, gap plan §7.8); a fraction
///   suppresses the exponent report on `X.YeZn`, matching the reference.
fn scan_number(
    source: &str,
    start: usize,
    mode: LanguageMode,
) -> (usize, TokenKind, Vec<SyntaxError>) {
    let bytes = source.as_bytes();
    let mut errors = Vec::new();
    let mut offset = start;
    if bytes.get(start) == Some(&b'0')
        && let Some(&prefix @ (b'x' | b'X' | b'b' | b'B' | b'o' | b'O')) = bytes.get(start + 1)
    {
        offset += 2;
        let is_digit = |byte: u8| match prefix {
            b'x' | b'X' => byte.is_ascii_hexdigit(),
            b'b' | b'B' => matches!(byte, b'0' | b'1'),
            _ => matches!(byte, b'0'..=b'7'),
        };
        let mut had_digit = false;
        let mut separators = SeparatorScan::default();
        while let Some(&byte) = bytes.get(offset) {
            if byte == b'_' {
                separators.separator(&mut errors, offset);
                offset += 1;
                continue;
            }
            if is_digit(byte) {
                had_digit = true;
                separators.digit();
                offset += 1;
                continue;
            }
            break;
        }
        let digits_stop = offset;
        separators.trailing(&mut errors, bytes, offset);
        // A decimal digit run continues where the radix digits stopped:
        // DevEco lexes it as a stray number and its parser reports
        // "',' expected." over the run. Without a single valid radix digit
        // the "<Radix> digit expected." report takes over instead (the
        // committed baseline shows exactly one diagnostic for `0o89`), while
        // the stray digits still join the single recovery token.
        if bytes.get(offset).is_some_and(u8::is_ascii_digit) {
            let stray_end = decimal_run_end(bytes, offset);
            if had_digit {
                errors.push(SyntaxError::with_kind(
                    range(offset, stray_end),
                    super::error::SyntaxErrorKind::LexCommaExpected,
                    "',' expected.",
                ));
            }
            offset = stray_end;
        }
        if !had_digit {
            errors.push(radix_digit_expected(prefix, digits_stop));
        }
        let (end, kind) = if bytes.get(offset) == Some(&b'n') {
            (offset + 1, TokenKind::BigInt)
        } else {
            (offset, TokenKind::Number)
        };
        let end = apply_float_suffix(source, start, end, kind, mode, &mut errors);
        return (end, kind, errors);
    }

    if bytes.get(offset) != Some(&b'.') {
        offset = scan_decimal_fragment(bytes, offset, &mut errors);
    }
    let mut has_fraction = false;
    if bytes.get(offset) == Some(&b'.') {
        has_fraction = true;
        offset += 1;
        offset = scan_decimal_fragment(bytes, offset, &mut errors);
    }
    let mut has_exponent = false;
    if matches!(bytes.get(offset), Some(b'e' | b'E')) {
        has_exponent = true;
        offset += 1;
        if matches!(bytes.get(offset), Some(b'+' | b'-')) {
            offset += 1;
        }
        let exponent_start = offset;
        offset = scan_decimal_fragment(bytes, offset, &mut errors);
        // An empty exponent (`1e`, `1e+`) reports TS 1124 "Digit expected."
        // zero-width where the digit walk stopped (after the optional sign),
        // exactly where DevEco's scanner anchors it (baseline
        // `lex-empty-exponent`, gap plan §7.8).
        if offset == exponent_start {
            errors.push(SyntaxError::with_kind(
                range(offset, offset),
                super::error::SyntaxErrorKind::LexDigitExpected,
                "Digit expected.",
            ));
        }
    }
    if bytes.get(offset) == Some(&b'n') {
        if has_fraction {
            // TS 1353 spans the whole literal (baseline
            // `lex-bigint-fraction`). A fraction also suppresses TS 1352:
            // the reference stops after the first bigint defect (`1.5e2n`
            // reports only 1353).
            errors.push(SyntaxError::with_kind(
                range(start, offset + 1),
                super::error::SyntaxErrorKind::LexBigIntMustBeInteger,
                "A bigint literal must be an integer.",
            ));
        } else if has_exponent {
            // TS 1352 spans the whole literal (baseline
            // `lex-bigint-exponent`).
            errors.push(SyntaxError::with_kind(
                range(start, offset + 1),
                super::error::SyntaxErrorKind::LexBigIntExponentialNotation,
                "A bigint literal cannot use exponential notation.",
            ));
        }
        return (offset + 1, TokenKind::BigInt, errors);
    }
    let offset = apply_float_suffix(source, start, offset, TokenKind::Number, mode, &mut errors);
    (offset, TokenKind::Number, errors)
}

/// Consume the static ETS `f` float suffix and validate the literal's value.
///
/// The suffix is part of the token spelling, so the parser and formatter
/// preserve it. It is consumed on the `Number` token forms this lexer produces
/// and the text before it is parsed as an `f32`; a form that does not parse (a
/// radix literal such as `0b1f`, or an out-of-range float such as `1e999f`) is
/// reported as an invalid number rather than silently accepted. `0x1f` never
/// reaches here because its `f` is a hex digit of the literal, and a bigint
/// followed by `f` keeps its ordinary bigint reading.
fn apply_float_suffix(
    source: &str,
    start: usize,
    end: usize,
    kind: TokenKind,
    mode: LanguageMode,
    errors: &mut Vec<SyntaxError>,
) -> usize {
    if mode != LanguageMode::EtsStatic
        || kind != TokenKind::Number
        || source.as_bytes().get(end) != Some(&b'f')
    {
        return end;
    }
    let suffix_end = end + 1;
    let number = source.get(start..end).unwrap_or_default();
    let normalized = number.replace('_', "");
    let invalid = match normalized.parse::<f32>() {
        Ok(value) => !value.is_finite(),
        Err(_) => true,
    };
    if invalid {
        errors.push(SyntaxError::with_kind(
            range(start, suffix_end),
            super::error::SyntaxErrorKind::LexInvalidNumber,
            format!("Invalid Number {}", &source[start..suffix_end]),
        ));
    }
    suffix_end
}

/// Separator validation state for one numeric digit run, mirroring the
/// TypeScript scanner checks that produce 6188/6189.
#[derive(Default)]
struct SeparatorScan {
    /// A valid digit was consumed immediately before the current position.
    allow_separator: bool,
    /// The previous consumed character was itself a `_`.
    previous_was_separator: bool,
    /// The last separator was classified as a leading-position 6188; if it is
    /// also the fragment's final character, the TypeScript scanner fires the
    /// trailing check on the same character and the duplicate collapses.
    previous_error_collapsed: bool,
}

impl SeparatorScan {
    fn separator(&mut self, errors: &mut Vec<SyntaxError>, at: usize) {
        if self.allow_separator {
            self.allow_separator = false;
            self.previous_was_separator = true;
            self.previous_error_collapsed = false;
        } else if self.previous_was_separator {
            self.previous_error_collapsed = false;
            errors.push(SyntaxError::with_kind(
                range(at, at + 1),
                super::error::SyntaxErrorKind::LexConsecutiveNumericSeparators,
                "Multiple consecutive numeric separators are not permitted.",
            ));
        } else {
            self.previous_error_collapsed = true;
            errors.push(SyntaxError::with_kind(
                range(at, at + 1),
                super::error::SyntaxErrorKind::LexNumericSeparatorNotAllowed,
                "Numeric separators are not allowed here.",
            ));
        }
    }

    fn digit(&mut self) {
        self.allow_separator = true;
        self.previous_was_separator = false;
        self.previous_error_collapsed = false;
    }

    /// The TypeScript scanner fires "Numeric separators are not allowed
    /// here." on every digit run that ends with `_`; when that run *starts*
    /// with the same `_`, its leading-position check already reported the
    /// identical error, so the duplicate collapses here too.
    fn trailing(&self, errors: &mut Vec<SyntaxError>, bytes: &[u8], offset: usize) {
        if offset > 0 && bytes[offset - 1] == b'_' && !self.previous_error_collapsed {
            errors.push(SyntaxError::with_kind(
                range(offset - 1, offset),
                super::error::SyntaxErrorKind::LexNumericSeparatorNotAllowed,
                "Numeric separators are not allowed here.",
            ));
        }
    }
}

/// Scan a run of ASCII decimal digits and `_` separators (one numeric
/// fragment), pushing 6188/6189 for separators in forbidden positions.
fn scan_decimal_fragment(bytes: &[u8], start: usize, errors: &mut Vec<SyntaxError>) -> usize {
    let mut separators = SeparatorScan::default();
    let mut offset = start;
    while let Some(&byte) = bytes.get(offset) {
        if byte == b'_' {
            separators.separator(errors, offset);
            offset += 1;
            continue;
        }
        if byte.is_ascii_digit() {
            separators.digit();
            offset += 1;
            continue;
        }
        break;
    }
    separators.trailing(errors, bytes, offset);
    offset
}

/// End of the ASCII decimal digit run starting at `from`.
fn decimal_run_end(bytes: &[u8], from: usize) -> usize {
    let mut end = from;
    while bytes.get(end).is_some_and(u8::is_ascii_digit) {
        end += 1;
    }
    end
}

/// TS "<Radix> digit expected." anchors zero-width at the position where the
/// first radix digit was required.
fn radix_digit_expected(prefix: u8, at: usize) -> SyntaxError {
    let (kind, message) = match prefix {
        b'x' | b'X' => (
            super::error::SyntaxErrorKind::LexHexDigitExpected,
            "Hexadecimal digit expected.",
        ),
        b'b' | b'B' => (
            super::error::SyntaxErrorKind::LexBinaryDigitExpected,
            "Binary digit expected.",
        ),
        _ => (
            super::error::SyntaxErrorKind::LexOctalDigitExpected,
            "Octal digit expected.",
        ),
    };
    SyntaxError::with_kind(range(at, at), kind, message)
}

fn punctuation(bytes: &[u8]) -> Option<(TokenKind, usize)> {
    const TOKENS: &[(&[u8], TokenKind)] = &[
        (b">>>=", TokenKind::GtGtGtEq),
        (b"===", TokenKind::EqEqEq),
        (b"!==", TokenKind::BangEqEq),
        (b">>>", TokenKind::GtGtGt),
        (b"**=", TokenKind::StarStarEq),
        (b"<<=", TokenKind::LtLtEq),
        (b">>=", TokenKind::GtGtEq),
        (b"??=", TokenKind::QuestionQuestionEq),
        (b"&&=", TokenKind::AmpAmpEq),
        (b"||=", TokenKind::PipePipeEq),
        (b"...", TokenKind::Ellipsis),
        (b"?.", TokenKind::QuestionDot),
        (b"=>", TokenKind::Arrow),
        (b"==", TokenKind::EqEq),
        (b"!=", TokenKind::BangEq),
        (b"<=", TokenKind::LtEq),
        (b">=", TokenKind::GtEq),
        (b"&&", TokenKind::AmpAmp),
        (b"||", TokenKind::PipePipe),
        (b"??", TokenKind::QuestionQuestion),
        (b"++", TokenKind::PlusPlus),
        (b"--", TokenKind::MinusMinus),
        (b"+=", TokenKind::PlusEq),
        (b"-=", TokenKind::MinusEq),
        (b"*=", TokenKind::StarEq),
        (b"/=", TokenKind::SlashEq),
        (b"%=", TokenKind::PercentEq),
        (b"**", TokenKind::StarStar),
        (b"&=", TokenKind::AmpEq),
        (b"|=", TokenKind::PipeEq),
        (b"^=", TokenKind::CaretEq),
        (b"<<", TokenKind::LtLt),
        (b">>", TokenKind::GtGt),
    ];
    for (spelling, kind) in TOKENS {
        if *kind == TokenKind::QuestionDot
            && bytes.get(spelling.len()).is_some_and(u8::is_ascii_digit)
        {
            continue;
        }
        if bytes.starts_with(spelling) {
            return Some((*kind, spelling.len()));
        }
    }
    let kind = match bytes.first()? {
        b'@' => TokenKind::At,
        b'{' => TokenKind::LBrace,
        b'}' => TokenKind::RBrace,
        b'(' => TokenKind::LParen,
        b')' => TokenKind::RParen,
        b'[' => TokenKind::LBracket,
        b']' => TokenKind::RBracket,
        b',' => TokenKind::Comma,
        b'.' => TokenKind::Dot,
        b';' => TokenKind::Semi,
        b':' => TokenKind::Colon,
        b'?' => TokenKind::Question,
        b'!' => TokenKind::Exclamation,
        b'~' => TokenKind::Tilde,
        b'&' => TokenKind::Amp,
        b'|' => TokenKind::Pipe,
        b'^' => TokenKind::Caret,
        b'%' => TokenKind::Percent,
        b'*' => TokenKind::Star,
        b'/' => TokenKind::Slash,
        b'+' => TokenKind::Plus,
        b'-' => TokenKind::Minus,
        b'<' => TokenKind::Lt,
        b'>' => TokenKind::Gt,
        b'=' => TokenKind::Eq,
        _ => return None,
    };
    Some((kind, 1))
}

#[cfg(test)]
mod tests {
    use super::char_len;

    /// `char_len` answers for every position, not only for character
    /// boundaries: an interior position resumes at the boundary that follows
    /// it, and a position at or past the end reports one byte so a walk still
    /// advances and a `while offset < bytes.len()` loop still ends. Every
    /// caller in this file depends on that — the escape skips, the
    /// punctuation widths and the scanner anchors are byte arithmetic that
    /// can hand it a stale offset — so the totality is pinned here, where a
    /// revert to the slicing form fails immediately instead of waiting for an
    /// input that happens to reach it.
    #[test]
    fn char_len_is_total_for_interior_and_past_the_end_offsets() {
        let source = "a中😀b";
        // Character boundaries: one, three and four bytes, then one again.
        assert_eq!(char_len(source, 0), 1);
        assert_eq!(char_len(source, 1), 3);
        assert_eq!(char_len(source, 4), 4);
        assert_eq!(char_len(source, 8), 1);
        // Interior positions, including the middle of a four-byte character.
        assert_eq!(char_len(source, 2), 4);
        assert_eq!(char_len(source, 3), 4);
        assert_eq!(char_len(source, 5), 1);
        assert_eq!(char_len(source, 6), 1);
        assert_eq!(char_len(source, 7), 1);
        // At and past the end of the source.
        assert_eq!(char_len(source, source.len()), 1);
        assert_eq!(char_len(source, source.len() + 9), 1);
    }
}
