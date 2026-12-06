//! Lossless XML lexing, structural validation and the token model.
//!
//! The lexer never builds a DOM and never decodes text: every token keeps the
//! exact byte range of its source spelling. Validation is a single iterative
//! pass, so a deeply nested document fails on the renderer's depth budget
//! instead of exhausting this module's stack.
//!
//! # Accepted subset
//!
//! The scanner accepts well-formed UTF-8 XML 1.0 documents with:
//!
//! * an optional UTF-8 BOM and an optional `<?xml ...?>` declaration whose
//!   pseudo-attributes are parsed strictly: `version="1.0"` is required,
//!   `encoding` must be a quoted UTF-8 name, `standalone` must be `yes` or
//!   `no`, and unknown, duplicated or out-of-order attributes are rejected;
//! * at most one doctype before the root element; no `<!ENTITY>`, `SYSTEM` or
//!   `PUBLIC` declaration is accepted, because the backend never resolves an
//!   external or declared entity ('s XXE guard);
//! * comments, processing instructions, CDATA sections, elements with quoted
//!   attributes and text with the five predefined entities or strictly scanned
//!   numeric character references (`&#[0-9]+;` or `&#x[0-9a-fA-F]+;`).
//!
//! Everything else fails closed with an [`XmlParseError`] and no candidate.

use std::fmt;
use std::ops::Range;

use crate::LineEnding;

use super::XmlDocument;

/// The kind of one lossless XML token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum XmlTokenKind {
    /// `<?xml ...?>`, only legal as the first token.
    Declaration,
    /// `<!DOCTYPE ...>`, including an internal subset.
    Doctype,
    /// A processing instruction other than the XML declaration.
    ProcessingInstruction,
    /// `<!-- ... -->`.
    Comment,
    /// `<![CDATA[ ... ]]>`.
    Cdata,
    /// A start tag, including a self-closing one.
    StartTag,
    /// An end tag.
    EndTag,
    /// Character data between markup tokens.
    Text,
    /// One entity or character reference, spelling preserved.
    Entity,
}

impl XmlTokenKind {
    /// The stable lower-case name used in diagnostics and tests.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Declaration => "declaration",
            Self::Doctype => "doctype",
            Self::ProcessingInstruction => "processing-instruction",
            Self::Comment => "comment",
            Self::Cdata => "cdata",
            Self::StartTag => "start-tag",
            Self::EndTag => "end-tag",
            Self::Text => "text",
            Self::Entity => "entity",
        }
    }

    fn fingerprint_tag(self) -> u8 {
        match self {
            Self::Declaration => 1,
            Self::Doctype => 2,
            Self::ProcessingInstruction => 3,
            Self::Comment => 4,
            Self::Cdata => 5,
            Self::StartTag => 6,
            Self::EndTag => 7,
            Self::Text => 8,
            Self::Entity => 9,
        }
    }
}

impl fmt::Display for XmlTokenKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One token of the lossless XML event model.
///
/// The token owns only offsets; [`XmlToken::raw`] returns the exact source
/// spelling. No token is ever synthesized by decoding or re-escaping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XmlToken {
    kind: XmlTokenKind,
    start: usize,
    end: usize,
    depth: usize,
    parent: Option<usize>,
    ignorable: bool,
    start_tag: Option<StartTag>,
    end_name: Option<Range<usize>>,
}

impl XmlToken {
    /// What this token is.
    #[must_use]
    pub fn kind(&self) -> XmlTokenKind {
        self.kind
    }

    /// Byte offset of the token's first byte.
    #[must_use]
    pub fn start(&self) -> usize {
        self.start
    }

    /// Byte offset one past the token's last byte.
    #[must_use]
    pub fn end(&self) -> usize {
        self.end
    }

    /// Element nesting depth: `0` for a prolog token or the root start tag.
    #[must_use]
    pub fn depth(&self) -> usize {
        self.depth
    }

    /// The exact source spelling of this token.
    #[must_use]
    pub fn raw<'a>(&self, document: &'a XmlDocument) -> &'a str {
        &document.source()[self.start..self.end]
    }

    pub(crate) fn parent(&self) -> Option<usize> {
        self.parent
    }

    pub(crate) fn ignorable(&self) -> bool {
        self.ignorable
    }

    pub(crate) fn fingerprint_tag(&self) -> u8 {
        self.kind.fingerprint_tag()
    }
}

/// One attribute of a start tag, with the source ranges that preserve its
/// spelling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Attribute {
    pub(crate) name: Range<usize>,
    /// The value between the quotes, entity spellings included.
    pub(crate) value: Range<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StartTag {
    pub(crate) name: Range<usize>,
    pub(crate) attributes: Vec<Attribute>,
    pub(crate) self_closing: bool,
}

/// One element of the structural tree.
#[derive(Clone, Debug)]
pub(crate) struct Element {
    pub(crate) start_token: usize,
    pub(crate) end_token: Option<usize>,
    /// End of the complete element spelling, end tag included.
    pub(crate) end_offset: usize,
    pub(crate) children: Vec<Child>,
    pub(crate) name: Range<usize>,
    pub(crate) preserve: bool,
    pub(crate) element_only: bool,
    pub(crate) has_structured: bool,
    pub(crate) has_non_ws_text: bool,
    pub(crate) has_entity: bool,
    pub(crate) has_cdata: bool,
    pub(crate) self_closing: bool,
    pub(crate) text_only: bool,
}

/// One ordered child of an element or of the document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Child {
    Element(usize),
    Token(usize),
}

/// The result of a successful parse: the lossless tokens plus the structural
/// facts the renderer and fingerprint need.
#[derive(Clone, Debug)]
pub(crate) struct ParsedDocument {
    pub(crate) tokens: Vec<XmlToken>,
    pub(crate) elements: Vec<Element>,
    pub(crate) document_children: Vec<Child>,
    pub(crate) bom: bool,
    pub(crate) line_ending: Option<LineEnding>,
    pub(crate) max_depth: usize,
    pub(crate) empty: bool,
}

/// Why a document could not be parsed as the supported XML subset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum XmlParseErrorKind {
    /// A character outside XML's `Char` production.
    InvalidCharacter,
    /// The source ended inside a token.
    UnexpectedEndOfInput,
    /// Markup the lossless model does not understand.
    UnexpectedCharacter,
    /// A comment contains `--` or is not terminated by `-->`.
    MalformedComment,
    /// A CDATA section is not terminated by `]]>`.
    MalformedCdata,
    /// A doctype is malformed or appears in the wrong place.
    MalformedDoctype,
    /// A doctype declares or references an external entity.
    ExternalEntity,
    /// A processing instruction is malformed.
    MalformedProcessingInstruction,
    /// An XML declaration's pseudo-attributes are malformed, duplicated,
    /// out of order or unknown.
    MalformedDeclaration,
    /// An XML declaration is not the first token.
    MisplacedDeclaration,
    /// The declaration names an encoding other than UTF-8.
    UnsupportedEncoding,
    /// A start tag is malformed.
    MalformedStartTag,
    /// An end tag is malformed.
    MalformedEndTag,
    /// An attribute is malformed.
    MalformedAttribute,
    /// An element repeats an attribute name.
    DuplicateAttribute,
    /// An entity or character reference is malformed.
    MalformedEntity,
    /// An entity is not predefined and would require a DTD.
    UnknownEntity,
    /// An end tag does not match the open element.
    MismatchedEndTag,
    /// An element has no end tag.
    UnclosedElement,
    /// A second root element was found.
    MultipleRoots,
    /// A document has no root element.
    NoRootElement,
    /// A doctype appears after the root element or inside one.
    MisplacedDoctype,
    /// A second doctype was found.
    DuplicateDoctype,
    /// Non-whitespace character data appears outside the root element.
    TextOutsideRoot,
    /// A carriage return is not part of a CRLF pair.
    LoneCarriageReturn,
    /// CRLF and LF line endings are mixed in one document.
    MixedLineEndings,
}

impl XmlParseErrorKind {
    fn message(self) -> &'static str {
        match self {
            Self::InvalidCharacter => "invalid XML character",
            Self::UnexpectedEndOfInput => "unexpected end of input",
            Self::UnexpectedCharacter => "unexpected character",
            Self::MalformedComment => "malformed comment",
            Self::MalformedCdata => "malformed CDATA section",
            Self::MalformedDoctype => "malformed doctype",
            Self::ExternalEntity => "external or declared entity is not accepted",
            Self::MalformedProcessingInstruction => "malformed processing instruction",
            Self::MalformedDeclaration => "malformed XML declaration",
            Self::MisplacedDeclaration => "the XML declaration must be the first token",
            Self::UnsupportedEncoding => "only UTF-8 XML declarations are accepted",
            Self::MalformedStartTag => "malformed start tag",
            Self::MalformedEndTag => "malformed end tag",
            Self::MalformedAttribute => "malformed attribute",
            Self::DuplicateAttribute => "duplicate attribute",
            Self::MalformedEntity => "malformed entity reference",
            Self::UnknownEntity => "unknown entity reference",
            Self::MismatchedEndTag => "mismatched end tag",
            Self::UnclosedElement => "unclosed element",
            Self::MultipleRoots => "multiple root elements",
            Self::NoRootElement => "no root element",
            Self::MisplacedDoctype => "misplaced doctype",
            Self::DuplicateDoctype => "duplicate doctype",
            Self::TextOutsideRoot => "character data outside the root element",
            Self::LoneCarriageReturn => "carriage return is not part of a CRLF pair",
            Self::MixedLineEndings => "mixed CRLF and LF line endings",
        }
    }
}

impl fmt::Display for XmlParseErrorKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

/// A structured parse failure with the byte offset where it was detected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct XmlParseError {
    offset: usize,
    kind: XmlParseErrorKind,
}

impl XmlParseError {
    pub(crate) fn new(offset: usize, kind: XmlParseErrorKind) -> Self {
        Self { offset, kind }
    }

    /// Byte offset in the source, always at a character boundary.
    #[must_use]
    pub fn offset(&self) -> usize {
        self.offset
    }

    /// What went wrong.
    #[must_use]
    pub fn kind(&self) -> XmlParseErrorKind {
        self.kind
    }
}

impl fmt::Display for XmlParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} at byte {}", self.kind, self.offset)
    }
}

impl std::error::Error for XmlParseError {}

/// Parses `source` into the lossless token model.
pub(crate) fn parse(source: &str) -> Result<ParsedDocument, XmlParseError> {
    if source.is_empty() {
        return Ok(ParsedDocument {
            tokens: Vec::new(),
            elements: Vec::new(),
            document_children: Vec::new(),
            bom: false,
            line_ending: None,
            max_depth: 0,
            empty: true,
        });
    }

    validate_characters(source)?;
    let line_ending = detect_line_ending(source)?;

    let (bom, body_start) = if source.starts_with('\u{feff}') {
        (true, '\u{feff}'.len_utf8())
    } else {
        (false, 0)
    };
    if body_start == source.len() {
        return Err(XmlParseError::new(
            body_start,
            XmlParseErrorKind::NoRootElement,
        ));
    }

    let tokens = lex(source, body_start)?;
    validate(source, tokens, bom, line_ending)
}

fn validate_characters(source: &str) -> Result<(), XmlParseError> {
    let mut offset = 0;
    for character in source.chars() {
        if !is_xml_char(character) {
            return Err(XmlParseError::new(
                offset,
                XmlParseErrorKind::InvalidCharacter,
            ));
        }
        offset += character.len_utf8();
    }
    Ok(())
}

fn is_xml_char(character: char) -> bool {
    matches!(
        character,
        '\u{9}' | '\u{A}' | '\u{D}' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}'
            | '\u{10000}'..='\u{10FFFF}'
    )
}

fn detect_line_ending(source: &str) -> Result<Option<LineEnding>, XmlParseError> {
    let bytes = source.as_bytes();
    let mut ending = None;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\r' => {
                if bytes.get(index + 1) != Some(&b'\n') {
                    return Err(XmlParseError::new(
                        index,
                        XmlParseErrorKind::LoneCarriageReturn,
                    ));
                }
                if ending == Some(LineEnding::Lf) {
                    return Err(XmlParseError::new(
                        index,
                        XmlParseErrorKind::MixedLineEndings,
                    ));
                }
                ending = Some(LineEnding::Crlf);
                index += 2;
            }
            b'\n' => {
                if ending == Some(LineEnding::Crlf) {
                    return Err(XmlParseError::new(
                        index,
                        XmlParseErrorKind::MixedLineEndings,
                    ));
                }
                ending = Some(LineEnding::Lf);
                index += 1;
            }
            _ => index += 1,
        }
    }
    Ok(ending)
}

fn lex(source: &str, body_start: usize) -> Result<Vec<XmlToken>, XmlParseError> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut position = body_start;
    while position < bytes.len() {
        if bytes[position] == b'<' {
            position = lex_markup(source, position, &mut tokens)?;
        } else {
            let end = source[position..]
                .find('<')
                .map_or(bytes.len(), |offset| position + offset);
            lex_text(source, position, end, &mut tokens)?;
            position = end;
        }
    }
    Ok(tokens)
}

fn lex_markup(
    source: &str,
    position: usize,
    tokens: &mut Vec<XmlToken>,
) -> Result<usize, XmlParseError> {
    let rest = &source[position..];
    if rest.starts_with("<!--") {
        let content_start = position + "<!--".len();
        let close = source[content_start..]
            .find("-->")
            .ok_or_else(|| XmlParseError::new(position, XmlParseErrorKind::MalformedComment))?;
        let content_end = content_start + close;
        if source[content_start..content_end].contains("--") {
            return Err(XmlParseError::new(
                content_start,
                XmlParseErrorKind::MalformedComment,
            ));
        }
        let end = content_end + "-->".len();
        tokens.push(token(XmlTokenKind::Comment, position, end));
        Ok(end)
    } else if rest.starts_with("<![CDATA[") {
        let content_start = position + "<![CDATA[".len();
        let close = source[content_start..]
            .find("]]>")
            .ok_or_else(|| XmlParseError::new(position, XmlParseErrorKind::MalformedCdata))?;
        let end = content_start + close + "]]>".len();
        tokens.push(token(XmlTokenKind::Cdata, position, end));
        Ok(end)
    } else if rest.starts_with("<!DOCTYPE") {
        let end = lex_doctype(source, position)?;
        tokens.push(token(XmlTokenKind::Doctype, position, end));
        Ok(end)
    } else if rest.starts_with("<?") {
        let (kind, end) = lex_processing_instruction(source, position)?;
        tokens.push(token(kind, position, end));
        Ok(end)
    } else if rest.starts_with("</") {
        let (end_name, end) = lex_end_tag(source, position)?;
        let mut token = token(XmlTokenKind::EndTag, position, end);
        token.end_name = Some(end_name);
        tokens.push(token);
        Ok(end)
    } else if rest.starts_with("<!") {
        Err(XmlParseError::new(
            position,
            XmlParseErrorKind::UnexpectedCharacter,
        ))
    } else {
        let (start_tag, end) = lex_start_tag(source, position)?;
        let mut token = token(XmlTokenKind::StartTag, position, end);
        token.start_tag = Some(start_tag);
        tokens.push(token);
        Ok(end)
    }
}

fn token(kind: XmlTokenKind, start: usize, end: usize) -> XmlToken {
    XmlToken {
        kind,
        start,
        end,
        depth: 0,
        parent: None,
        ignorable: false,
        start_tag: None,
        end_name: None,
    }
}

fn lex_doctype(source: &str, position: usize) -> Result<usize, XmlParseError> {
    let bytes = source.as_bytes();
    let mut index = position + "<!DOCTYPE".len();
    if index >= bytes.len() || !is_whitespace_byte(bytes[index]) {
        return Err(XmlParseError::new(
            position,
            XmlParseErrorKind::MalformedDoctype,
        ));
    }
    let name_start = skip_whitespace(bytes, index);
    let name_end = parse_name(source, name_start, bytes.len())
        .ok_or_else(|| XmlParseError::new(name_start, XmlParseErrorKind::MalformedDoctype))?;

    let mut quote = None;
    let mut brackets = 0usize;
    index = name_end;
    let mut end = None;
    while index < bytes.len() {
        let character = source[index..].chars().next().unwrap_or('\0');
        match (quote, character) {
            (Some(open), current) if current == open => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(character),
            (None, '[') => brackets += 1,
            (None, ']') => {
                if brackets == 0 {
                    return Err(XmlParseError::new(
                        index,
                        XmlParseErrorKind::MalformedDoctype,
                    ));
                }
                brackets -= 1;
            }
            (None, '>') if brackets == 0 => {
                end = Some(index + 1);
                break;
            }
            _ => {}
        }
        index += character.len_utf8();
    }
    let end =
        end.ok_or_else(|| XmlParseError::new(position, XmlParseErrorKind::UnexpectedEndOfInput))?;
    let raw = &source[position..end];
    if raw.contains("<!ENTITY") || raw.contains("SYSTEM") || raw.contains("PUBLIC") {
        return Err(XmlParseError::new(
            position,
            XmlParseErrorKind::ExternalEntity,
        ));
    }
    Ok(end)
}

fn lex_processing_instruction(
    source: &str,
    position: usize,
) -> Result<(XmlTokenKind, usize), XmlParseError> {
    let bytes = source.as_bytes();
    let target_start = position + 2;
    let target_end = parse_name(source, target_start, bytes.len()).ok_or_else(|| {
        XmlParseError::new(position, XmlParseErrorKind::MalformedProcessingInstruction)
    })?;
    let target = &source[target_start..target_end];
    let is_declaration = target.eq_ignore_ascii_case("xml");
    if is_declaration && target != "xml" {
        return Err(XmlParseError::new(
            position,
            XmlParseErrorKind::MalformedProcessingInstruction,
        ));
    }
    if target_end < bytes.len()
        && !is_whitespace_byte(bytes[target_end])
        && !source[target_end..].starts_with("?>")
    {
        return Err(XmlParseError::new(
            target_end,
            XmlParseErrorKind::MalformedProcessingInstruction,
        ));
    }
    let close = source[target_end..]
        .find("?>")
        .ok_or_else(|| XmlParseError::new(position, XmlParseErrorKind::UnexpectedEndOfInput))?;
    let end = target_end + close + "?>".len();
    if is_declaration {
        validate_declaration(source, position, end)?;
        Ok((XmlTokenKind::Declaration, end))
    } else {
        Ok((XmlTokenKind::ProcessingInstruction, end))
    }
}

fn validate_declaration(source: &str, start: usize, end: usize) -> Result<(), XmlParseError> {
    let bytes = source.as_bytes();
    let mut index = start + "<?xml".len();
    if index >= end || !is_whitespace_byte(bytes[index]) {
        return Err(XmlParseError::new(
            start,
            XmlParseErrorKind::MalformedDeclaration,
        ));
    }

    let mut seen_version = false;
    let mut seen_encoding = false;
    let mut seen_standalone = false;
    loop {
        index = skip_whitespace(bytes, index);
        if index >= end {
            return Err(XmlParseError::new(
                start,
                XmlParseErrorKind::UnexpectedEndOfInput,
            ));
        }
        if source[index..].starts_with("?>") {
            index += "?>".len();
            break;
        }

        let name_start = index;
        let name_end = parse_name(source, name_start, end).ok_or_else(|| {
            XmlParseError::new(name_start, XmlParseErrorKind::MalformedDeclaration)
        })?;
        let name = &source[name_start..name_end];
        index = skip_whitespace(bytes, name_end);
        if bytes.get(index) != Some(&b'=') {
            return Err(XmlParseError::new(
                index,
                XmlParseErrorKind::MalformedDeclaration,
            ));
        }
        index += 1;
        index = skip_whitespace(bytes, index);
        let quote = match bytes.get(index) {
            Some(b'"') => b'"',
            Some(b'\'') => b'\'',
            _ => {
                return Err(XmlParseError::new(
                    index,
                    XmlParseErrorKind::MalformedDeclaration,
                ));
            }
        };
        let value_start = index + 1;
        index = value_start;
        while index < end && bytes[index] != quote {
            if matches!(bytes[index], b'<' | b'&') {
                return Err(XmlParseError::new(
                    index,
                    XmlParseErrorKind::MalformedDeclaration,
                ));
            }
            index += 1;
        }
        if index >= end {
            return Err(XmlParseError::new(
                start,
                XmlParseErrorKind::UnexpectedEndOfInput,
            ));
        }
        let value_end = index;
        index += 1;
        let value = &source[value_start..value_end];

        if !seen_version {
            if name != "version" || value != "1.0" {
                return Err(XmlParseError::new(
                    name_start,
                    XmlParseErrorKind::MalformedDeclaration,
                ));
            }
            seen_version = true;
        } else if seen_standalone {
            return Err(XmlParseError::new(
                name_start,
                XmlParseErrorKind::MalformedDeclaration,
            ));
        } else if !seen_encoding && name == "encoding" {
            if !value.eq_ignore_ascii_case("utf-8") {
                return Err(XmlParseError::new(
                    value_start,
                    XmlParseErrorKind::UnsupportedEncoding,
                ));
            }
            seen_encoding = true;
        } else if name == "standalone" {
            if value != "yes" && value != "no" {
                return Err(XmlParseError::new(
                    value_start,
                    XmlParseErrorKind::MalformedDeclaration,
                ));
            }
            seen_standalone = true;
        } else {
            return Err(XmlParseError::new(
                name_start,
                XmlParseErrorKind::MalformedDeclaration,
            ));
        }

        if index < end && !is_whitespace_byte(bytes[index]) && !source[index..].starts_with("?>") {
            return Err(XmlParseError::new(
                index,
                XmlParseErrorKind::MalformedDeclaration,
            ));
        }
    }

    if !seen_version || index != end {
        return Err(XmlParseError::new(
            start,
            XmlParseErrorKind::MalformedDeclaration,
        ));
    }
    Ok(())
}

fn lex_end_tag(source: &str, position: usize) -> Result<(Range<usize>, usize), XmlParseError> {
    let bytes = source.as_bytes();
    let name_start = position + 2;
    let name_end = parse_name(source, name_start, bytes.len())
        .ok_or_else(|| XmlParseError::new(position, XmlParseErrorKind::MalformedEndTag))?;
    let mut index = skip_whitespace(bytes, name_end);
    if bytes.get(index) != Some(&b'>') {
        return Err(XmlParseError::new(
            if index >= bytes.len() {
                position
            } else {
                index
            },
            if index >= bytes.len() {
                XmlParseErrorKind::UnexpectedEndOfInput
            } else {
                XmlParseErrorKind::MalformedEndTag
            },
        ));
    }
    index += 1;
    Ok((name_start..name_end, index))
}

fn lex_start_tag(source: &str, position: usize) -> Result<(StartTag, usize), XmlParseError> {
    let bytes = source.as_bytes();
    let name_start = position + 1;
    let name_end = parse_name(source, name_start, bytes.len())
        .ok_or_else(|| XmlParseError::new(position, XmlParseErrorKind::MalformedStartTag))?;
    let name = name_start..name_end;
    let mut attributes: Vec<Attribute> = Vec::new();
    let mut index = name_end;
    loop {
        let whitespace_start = index;
        index = skip_whitespace(bytes, index);
        let had_whitespace = index > whitespace_start;
        if index >= bytes.len() {
            return Err(XmlParseError::new(
                position,
                XmlParseErrorKind::UnexpectedEndOfInput,
            ));
        }
        match bytes[index] {
            b'>' => {
                return Ok((
                    StartTag {
                        name,
                        attributes,
                        self_closing: false,
                    },
                    index + 1,
                ));
            }
            b'/' => {
                if bytes.get(index + 1) == Some(&b'>') {
                    return Ok((
                        StartTag {
                            name,
                            attributes,
                            self_closing: true,
                        },
                        index + 2,
                    ));
                }
                return Err(XmlParseError::new(
                    index,
                    XmlParseErrorKind::MalformedStartTag,
                ));
            }
            _ => {
                if !had_whitespace {
                    return Err(XmlParseError::new(
                        index,
                        XmlParseErrorKind::MalformedAttribute,
                    ));
                }
                let attribute_name_start = index;
                let attribute_name_end = parse_name(source, attribute_name_start, bytes.len())
                    .ok_or_else(|| {
                        XmlParseError::new(
                            attribute_name_start,
                            XmlParseErrorKind::MalformedAttribute,
                        )
                    })?;
                let attribute_name = &source[attribute_name_start..attribute_name_end];
                if attributes
                    .iter()
                    .any(|attribute| &source[attribute.name.clone()] == attribute_name)
                {
                    return Err(XmlParseError::new(
                        attribute_name_start,
                        XmlParseErrorKind::DuplicateAttribute,
                    ));
                }
                index = skip_whitespace(bytes, attribute_name_end);
                if bytes.get(index) != Some(&b'=') {
                    return Err(XmlParseError::new(
                        index,
                        XmlParseErrorKind::MalformedAttribute,
                    ));
                }
                index += 1;
                index = skip_whitespace(bytes, index);
                let quote = match bytes.get(index) {
                    Some(b'"') => b'"',
                    Some(b'\'') => b'\'',
                    Some(_) => {
                        return Err(XmlParseError::new(
                            index,
                            XmlParseErrorKind::MalformedAttribute,
                        ));
                    }
                    None => {
                        return Err(XmlParseError::new(
                            position,
                            XmlParseErrorKind::UnexpectedEndOfInput,
                        ));
                    }
                };
                let value_start = index + 1;
                index = value_start;
                while index < bytes.len() && bytes[index] != quote {
                    if bytes[index] == b'<' {
                        return Err(XmlParseError::new(
                            index,
                            XmlParseErrorKind::MalformedAttribute,
                        ));
                    }
                    index += 1;
                }
                if index >= bytes.len() {
                    return Err(XmlParseError::new(
                        position,
                        XmlParseErrorKind::UnexpectedEndOfInput,
                    ));
                }
                let value_end = index;
                index += 1;
                validate_attribute_value(source, value_start, value_end)?;
                attributes.push(Attribute {
                    name: attribute_name_start..attribute_name_end,
                    value: value_start..value_end,
                });
            }
        }
    }
}

fn lex_text(
    source: &str,
    start: usize,
    end: usize,
    tokens: &mut Vec<XmlToken>,
) -> Result<(), XmlParseError> {
    let bytes = source.as_bytes();
    let mut segment_start = start;
    let mut index = start;
    while index < end {
        if bytes[index] == b'&' {
            if index > segment_start {
                tokens.push(token(XmlTokenKind::Text, segment_start, index));
            }
            let semicolon = source[index..end]
                .find(';')
                .ok_or_else(|| XmlParseError::new(index, XmlParseErrorKind::MalformedEntity))?
                + index;
            validate_entity(&source[index..=semicolon], index)?;
            tokens.push(token(XmlTokenKind::Entity, index, semicolon + 1));
            index = semicolon + 1;
            segment_start = index;
        } else {
            index += 1;
        }
    }
    if segment_start < end {
        tokens.push(token(XmlTokenKind::Text, segment_start, end));
    }
    Ok(())
}

fn validate_attribute_value(source: &str, start: usize, end: usize) -> Result<(), XmlParseError> {
    let bytes = source.as_bytes();
    let mut index = start;
    while index < end {
        match bytes[index] {
            b'<' => {
                return Err(XmlParseError::new(
                    index,
                    XmlParseErrorKind::MalformedAttribute,
                ));
            }
            b'&' => {
                let semicolon = source[index..end]
                    .find(';')
                    .ok_or_else(|| XmlParseError::new(index, XmlParseErrorKind::MalformedEntity))?
                    + index;
                validate_entity(&source[index..=semicolon], index)?;
                index = semicolon + 1;
            }
            _ => index += 1,
        }
    }
    Ok(())
}

fn validate_entity(raw: &str, offset: usize) -> Result<(), XmlParseError> {
    let body = &raw[1..raw.len() - 1];
    if let Some(reference) = body.strip_prefix('#') {
        // XML 1.0 CharRef is exactly `&#[0-9]+;` or `&#x[0-9a-fA-F]+;`.
        // `from_str_radix` alone would accept a leading `+`, and accepting
        // uppercase `X` would be more permissive than the grammar, so both the
        // digits and the prefix are checked before conversion.
        let (digits, radix) = if let Some(hex) = reference.strip_prefix('x') {
            if hex.is_empty() || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(XmlParseError::new(
                    offset,
                    XmlParseErrorKind::MalformedEntity,
                ));
            }
            (hex, 16)
        } else {
            if reference.is_empty() || !reference.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(XmlParseError::new(
                    offset,
                    XmlParseErrorKind::MalformedEntity,
                ));
            }
            (reference, 10)
        };
        let value = u32::from_str_radix(digits, radix)
            .map_err(|_| XmlParseError::new(offset, XmlParseErrorKind::MalformedEntity))?;
        let character = char::from_u32(value)
            .ok_or_else(|| XmlParseError::new(offset, XmlParseErrorKind::MalformedEntity))?;
        if !is_xml_char(character) {
            return Err(XmlParseError::new(
                offset,
                XmlParseErrorKind::MalformedEntity,
            ));
        }
        Ok(())
    } else if matches!(body, "amp" | "lt" | "gt" | "apos" | "quot") {
        Ok(())
    } else {
        Err(XmlParseError::new(offset, XmlParseErrorKind::UnknownEntity))
    }
}

fn parse_name(source: &str, start: usize, limit: usize) -> Option<usize> {
    let mut index = start;
    let mut first = true;
    while index < limit {
        let character = source[index..].chars().next()?;
        let valid = if first {
            is_name_start_char(character)
        } else {
            is_name_char(character)
        };
        if !valid {
            break;
        }
        first = false;
        index += character.len_utf8();
    }
    if index == start { None } else { Some(index) }
}

fn is_name_start_char(character: char) -> bool {
    matches!(
        character,
        ':' | '_'
            | 'A'..='Z'
            | 'a'..='z'
            | '\u{C0}'..='\u{D6}'
            | '\u{D8}'..='\u{F6}'
            | '\u{F8}'..='\u{2FF}'
            | '\u{370}'..='\u{37D}'
            | '\u{37F}'..='\u{1FFF}'
            | '\u{200C}'..='\u{200D}'
            | '\u{2070}'..='\u{218F}'
            | '\u{2C00}'..='\u{2FEF}'
            | '\u{3001}'..='\u{D7FF}'
            | '\u{F900}'..='\u{FDCF}'
            | '\u{FDF0}'..='\u{FFFD}'
            | '\u{10000}'..='\u{EFFFF}'
    )
}

fn is_name_char(character: char) -> bool {
    is_name_start_char(character)
        || matches!(
            character,
            '-' | '.' | '0'..='9' | '\u{B7}' | '\u{300}'..='\u{36F}' | '\u{203F}'..='\u{2040}'
        )
}

fn is_whitespace_byte(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

fn skip_whitespace(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() && is_whitespace_byte(bytes[index]) {
        index += 1;
    }
    index
}

fn is_xml_whitespace(text: &str) -> bool {
    text.bytes().all(is_whitespace_byte)
}

fn validate(
    source: &str,
    mut tokens: Vec<XmlToken>,
    bom: bool,
    line_ending: Option<LineEnding>,
) -> Result<ParsedDocument, XmlParseError> {
    let mut elements: Vec<Element> = Vec::new();
    let mut document_children: Vec<Child> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    let mut root: Option<usize> = None;
    let mut doctype_seen = false;
    let mut max_depth = 0;

    for index in 0..tokens.len() {
        let kind = tokens[index].kind;
        match kind {
            XmlTokenKind::Declaration => {
                if index != 0 {
                    return Err(XmlParseError::new(
                        tokens[index].start,
                        XmlParseErrorKind::MisplacedDeclaration,
                    ));
                }
                document_children.push(Child::Token(index));
            }
            XmlTokenKind::Doctype => {
                if doctype_seen {
                    return Err(XmlParseError::new(
                        tokens[index].start,
                        XmlParseErrorKind::DuplicateDoctype,
                    ));
                }
                if root.is_some() || !stack.is_empty() {
                    return Err(XmlParseError::new(
                        tokens[index].start,
                        XmlParseErrorKind::MisplacedDoctype,
                    ));
                }
                doctype_seen = true;
                document_children.push(Child::Token(index));
            }
            XmlTokenKind::StartTag => {
                let parent = stack.last().copied();
                if parent.is_none() && root.is_some() {
                    return Err(XmlParseError::new(
                        tokens[index].start,
                        XmlParseErrorKind::MultipleRoots,
                    ));
                }
                let start_tag = tokens[index]
                    .start_tag
                    .clone()
                    .expect("a start-tag token owns its start tag");
                let preserve = determine_preserve(source, &start_tag, parent, &elements);
                let depth = stack.len();
                max_depth = max_depth.max(depth + 1);
                tokens[index].depth = depth;
                tokens[index].parent = parent;
                let element_index = elements.len();
                let mut element = Element {
                    start_token: index,
                    end_token: None,
                    end_offset: tokens[index].end,
                    children: Vec::new(),
                    name: start_tag.name.clone(),
                    preserve,
                    element_only: false,
                    has_structured: false,
                    has_non_ws_text: false,
                    has_entity: false,
                    has_cdata: false,
                    self_closing: start_tag.self_closing,
                    text_only: false,
                };
                if start_tag.self_closing {
                    element.end_offset = tokens[index].end;
                }
                elements.push(element);
                match parent {
                    Some(parent) => {
                        elements[parent]
                            .children
                            .push(Child::Element(element_index));
                        elements[parent].has_structured = true;
                    }
                    None => {
                        document_children.push(Child::Element(element_index));
                        root = Some(element_index);
                    }
                }
                if !start_tag.self_closing {
                    stack.push(element_index);
                }
            }
            XmlTokenKind::EndTag => {
                let Some(element_index) = stack.pop() else {
                    return Err(XmlParseError::new(
                        tokens[index].start,
                        XmlParseErrorKind::MismatchedEndTag,
                    ));
                };
                let end_name = tokens[index]
                    .end_name
                    .clone()
                    .expect("an end-tag token owns its name");
                let element_name = elements[element_index].name.clone();
                if source[element_name] != source[end_name] {
                    return Err(XmlParseError::new(
                        tokens[index].start,
                        XmlParseErrorKind::MismatchedEndTag,
                    ));
                }
                elements[element_index].end_token = Some(index);
                elements[element_index].end_offset = tokens[index].end;
                tokens[index].depth = stack.len();
                tokens[index].parent = Some(element_index);
            }
            XmlTokenKind::Comment | XmlTokenKind::ProcessingInstruction => {
                let depth = stack.len();
                tokens[index].depth = depth;
                tokens[index].parent = stack.last().copied();
                match stack.last().copied() {
                    Some(parent) => {
                        elements[parent].children.push(Child::Token(index));
                        elements[parent].has_structured = true;
                    }
                    None => document_children.push(Child::Token(index)),
                }
            }
            XmlTokenKind::Cdata => {
                let depth = stack.len();
                tokens[index].depth = depth;
                let Some(parent) = stack.last().copied() else {
                    return Err(XmlParseError::new(
                        tokens[index].start,
                        XmlParseErrorKind::TextOutsideRoot,
                    ));
                };
                tokens[index].parent = Some(parent);
                elements[parent].children.push(Child::Token(index));
                elements[parent].has_cdata = true;
            }
            XmlTokenKind::Text => {
                let depth = stack.len();
                tokens[index].depth = depth;
                tokens[index].parent = stack.last().copied();
                match stack.last().copied() {
                    Some(parent) => {
                        elements[parent].children.push(Child::Token(index));
                        let raw = &source[tokens[index].start..tokens[index].end];
                        if !is_xml_whitespace(raw) {
                            elements[parent].has_non_ws_text = true;
                        }
                    }
                    None => {
                        let raw = &source[tokens[index].start..tokens[index].end];
                        if !is_xml_whitespace(raw) {
                            return Err(XmlParseError::new(
                                tokens[index].start,
                                XmlParseErrorKind::TextOutsideRoot,
                            ));
                        }
                    }
                }
            }
            XmlTokenKind::Entity => {
                let depth = stack.len();
                tokens[index].depth = depth;
                let Some(parent) = stack.last().copied() else {
                    return Err(XmlParseError::new(
                        tokens[index].start,
                        XmlParseErrorKind::TextOutsideRoot,
                    ));
                };
                tokens[index].parent = Some(parent);
                elements[parent].children.push(Child::Token(index));
                elements[parent].has_entity = true;
            }
        }
    }

    if let Some(open) = stack.last().copied() {
        return Err(XmlParseError::new(
            tokens[elements[open].start_token].start,
            XmlParseErrorKind::UnclosedElement,
        ));
    }
    if root.is_none() {
        let offset = tokens.first().map_or(0, |token| token.start);
        return Err(XmlParseError::new(offset, XmlParseErrorKind::NoRootElement));
    }

    for element in &mut elements {
        element.element_only = element.has_structured
            && !element.has_non_ws_text
            && !element.has_entity
            && !element.has_cdata;
        element.text_only = !element.has_structured && !element.has_entity && !element.has_cdata;
    }
    for token in &mut tokens {
        if token.kind == XmlTokenKind::Text {
            let raw = &source[token.start..token.end];
            if is_xml_whitespace(raw) {
                token.ignorable = match token.parent {
                    Some(parent) => elements[parent].element_only,
                    None => true,
                };
            }
        }
    }

    Ok(ParsedDocument {
        tokens,
        elements,
        document_children,
        bom,
        line_ending,
        max_depth,
        empty: false,
    })
}

fn determine_preserve(
    source: &str,
    start_tag: &StartTag,
    parent: Option<usize>,
    elements: &[Element],
) -> bool {
    if let Some(attribute) = start_tag
        .attributes
        .iter()
        .find(|attribute| &source[attribute.name.clone()] == "xml:space")
    {
        let value = decode_attribute_value(source, &attribute.value);
        return !matches!(value.as_str(), "default");
    }
    parent.is_some_and(|parent| elements[parent].preserve)
}

fn decode_attribute_value(source: &str, value: &Range<usize>) -> String {
    let raw = &source[value.clone()];
    let mut decoded = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(ampersand) = rest.find('&') {
        decoded.push_str(&rest[..ampersand]);
        let after = &rest[ampersand + 1..];
        let Some(semicolon) = after.find(';') else {
            break;
        };
        let entity = &after[..semicolon];
        match entity {
            "amp" => decoded.push('&'),
            "lt" => decoded.push('<'),
            "gt" => decoded.push('>'),
            "apos" => decoded.push('\''),
            "quot" => decoded.push('"'),
            reference => {
                let (digits, radix) = if let Some(hex) = reference.strip_prefix('#') {
                    if let Some(hex) = hex.strip_prefix(['x', 'X']) {
                        (hex, 16)
                    } else {
                        (hex, 10)
                    }
                } else {
                    ("", 10)
                };
                if let Ok(value) = u32::from_str_radix(digits, radix)
                    && let Some(character) = char::from_u32(value)
                {
                    decoded.push(character);
                }
            }
        }
        rest = &after[semicolon + 1..];
    }
    decoded.push_str(rest);
    decoded
}
