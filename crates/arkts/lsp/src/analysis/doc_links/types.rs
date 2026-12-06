//! Grammar-limited JSDoc type-expression references.
//!
//! A documentation tag parses identifiers only inside its type expression. This
//! parser accepts the small JSDoc/TypeScript grammar the server can resolve
//! losslessly: named and qualified types, generics, unions, intersections,
//! arrays, nullable/optional markers, and function types. Consumers decide
//! whether a parsed tag belongs in their projection. A malformed or unsupported
//! expression contributes no identifiers, which keeps prose, URLs, strings,
//! examples, and object-literal syntax from becoming accidental symbol uses.

use crate::text::TextRange;

/// Hard bound on type identifiers parsed from one documentation block.
pub const MAX_JSDOC_TYPE_IDENTIFIERS_PER_COMMENT: usize = 2048;

const MAX_TYPE_DEPTH: usize = 48;

/// The JSDoc tags whose type expression can contain references.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocTypeTag {
    Param,
    Returns,
    Return,
    Type,
    Template,
    Typedef,
    Throws,
}

impl DocTypeTag {
    fn from_name(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("param") {
            Some(Self::Param)
        } else if name.eq_ignore_ascii_case("returns") {
            Some(Self::Returns)
        } else if name.eq_ignore_ascii_case("return") {
            Some(Self::Return)
        } else if name.eq_ignore_ascii_case("type") {
            Some(Self::Type)
        } else if name.eq_ignore_ascii_case("template") {
            Some(Self::Template)
        } else if name.eq_ignore_ascii_case("typedef") {
            Some(Self::Typedef)
        } else if name.eq_ignore_ascii_case("throws") {
            Some(Self::Throws)
        } else {
            None
        }
    }

    /// Whether a type expression from this tag contributes to the default
    /// `textDocument/references` projection.
    ///
    /// `@throws` remains parsed and resolved for documentation consumers. The
    /// official references ledger does not project SDK `@throws` expressions,
    /// so exposing them globally would turn thousands of real source spans into
    /// false-positive symbol references.
    pub(crate) const fn projects_references(self) -> bool {
        !matches!(self, Self::Throws)
    }
}

/// A TypeScript `import("module").Type` qualifier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocTypeImport {
    /// The decoded module specifier.
    pub specifier: String,
    /// The bounds between the literal's quotes.
    pub range: TextRange,
}

/// One identifier segment of a type expression.
///
/// `path` is the qualified prefix ending at this segment. For `ArkUI.Navigation`
/// the two entries are `ArkUI` and `ArkUI.Navigation`, so each range can resolve
/// through the shared dotted-name resolver while retaining its exact source
/// span. Imported types retain their module specifier so resolution stays
/// scoped to that module rather than falling back to a same-named declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocTypeIdentifier {
    pub range: TextRange,
    pub path: String,
    pub import: Option<DocTypeImport>,
}

/// One recognized tag's type expression and its identifier segments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocTypeReference {
    pub tag: DocTypeTag,
    /// The braced expression or template constraint that bounded the parse.
    pub range: TextRange,
    pub identifiers: Vec<DocTypeIdentifier>,
}

/// The parser's deterministic prefix and whether the bound was reached.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DocTypeParse {
    pub references: Vec<DocTypeReference>,
    pub complete: bool,
}

#[derive(Debug)]
struct ParsedExpression {
    identifiers: Vec<DocTypeIdentifier>,
    complete: bool,
    over_budget: bool,
}

/// Parse the supported type tags in one `/** ... */` comment.
///
/// Offsets in the result are byte ranges into `text`. A failed expression is
/// omitted as a whole rather than returning the identifiers parsed before the
/// failure.
pub fn parse_type_references(text: &str, comment: TextRange) -> DocTypeParse {
    let start = usize::from(comment.start());
    let end = usize::from(comment.end()).min(text.len());
    let Some(slice) = text.get(start..end) else {
        return DocTypeParse {
            references: Vec::new(),
            complete: true,
        };
    };

    let mut references = Vec::new();
    let mut identifier_count = 0usize;
    let mut complete = true;
    let mut in_fence = false;
    let mut line_start = 0usize;
    for line in slice.split_inclusive('\n') {
        let line_end = line_start + line.len();
        let content_end = line
            .find('\n')
            .map_or(line_end, |offset| line_start + offset);
        let content = &slice[line_start..content_end];
        let logical = strip_comment_gutter(content, line_start == 0);
        if logical.starts_with("```") || logical.starts_with("~~~") {
            in_fence = !in_fence;
            line_start = line_end;
            continue;
        }
        if in_fence {
            line_start = line_end;
            continue;
        }
        if let Some(at) = tag_at_line(content) {
            let Some((tag, after_tag)) = parse_tag_name(slice, line_start + at + 1) else {
                line_start = line_end;
                continue;
            };
            let absolute_after_tag = start + after_tag;
            if tag == DocTypeTag::Template {
                let (found, hit_bound) =
                    parse_template(text, absolute_after_tag, start + content_end);
                for (range, identifiers) in found {
                    if identifier_count.saturating_add(identifiers.len())
                        > MAX_JSDOC_TYPE_IDENTIFIERS_PER_COMMENT
                    {
                        complete = false;
                        break;
                    }
                    identifier_count += identifiers.len();
                    references.push(DocTypeReference {
                        tag,
                        range,
                        identifiers,
                    });
                }
                complete &= !hit_bound;
            } else {
                if let Some(open) = braced_type_start(slice, after_tag, content_end) {
                    let Some(close) = matching_brace(slice, open) else {
                        line_start = line_end;
                        continue;
                    };
                    let parsed = parse_expression(text, start + open + 1, start + close);
                    complete &= !parsed.over_budget;
                    if parsed.complete {
                        if identifier_count.saturating_add(parsed.identifiers.len())
                            > MAX_JSDOC_TYPE_IDENTIFIERS_PER_COMMENT
                        {
                            complete = false;
                            break;
                        }
                        identifier_count += parsed.identifiers.len();
                        references.push(DocTypeReference {
                            tag,
                            range: span(start + open, close + 1 - open),
                            identifiers: parsed.identifiers,
                        });
                    }
                }
            }
        }
        line_start = line_end;
    }
    DocTypeParse {
        references,
        complete,
    }
}

/// The byte offset of an `@` that starts a tag on this comment line.
fn tag_at_line(line: &str) -> Option<usize> {
    let mut cursor = 0usize;
    let bytes = line.as_bytes();
    while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
        cursor += 1;
    }
    if line[cursor..].starts_with("/**") {
        cursor += 3;
    } else {
        cursor = cursor.saturating_add(usize::from(bytes.get(cursor) == Some(&b'*')));
    }
    while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
        cursor += 1;
    }
    (bytes.get(cursor) == Some(&b'@')).then_some(cursor)
}

fn strip_comment_gutter(line: &str, first: bool) -> &str {
    let mut value = line.trim_start();
    if first && let Some(rest) = value.strip_prefix("/**") {
        value = rest.trim_start();
    } else if let Some(rest) = value.strip_prefix('*') {
        value = rest.trim_start();
    }
    value
}

fn parse_tag_name(slice: &str, name_start: usize) -> Option<(DocTypeTag, usize)> {
    let bytes = slice.as_bytes();
    let mut cursor = name_start;
    while bytes.get(cursor).is_some_and(u8::is_ascii_alphabetic) {
        cursor += 1;
    }
    if cursor == name_start
        || bytes
            .get(cursor)
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
    {
        return None;
    }
    DocTypeTag::from_name(&slice[name_start..cursor]).map(|tag| (tag, cursor))
}

fn braced_type_start(slice: &str, from: usize, line_end: usize) -> Option<usize> {
    let bytes = slice.as_bytes();
    let mut cursor = from;
    while cursor < line_end && bytes.get(cursor).is_some_and(u8::is_ascii_whitespace) {
        cursor += 1;
    }
    (bytes.get(cursor) == Some(&b'{')).then_some(cursor)
}

fn matching_brace(slice: &str, open: usize) -> Option<usize> {
    let bytes = slice.as_bytes();
    let mut depth = 0usize;
    let mut cursor = open;
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(cursor);
                }
            }
            _ => {}
        }
        cursor += 1;
    }
    None
}

fn parse_template(
    slice: &str,
    after_tag: usize,
    line_end: usize,
) -> (Vec<(TextRange, Vec<DocTypeIdentifier>)>, bool) {
    let bytes = slice.as_bytes();
    let mut cursor = after_tag;
    while cursor < line_end && bytes.get(cursor).is_some_and(u8::is_ascii_whitespace) {
        cursor += 1;
    }
    let mut found = Vec::new();
    if bytes.get(cursor) == Some(&b'{') {
        let Some(close) = matching_brace(slice, cursor) else {
            return (found, false);
        };
        if close > line_end {
            return (found, false);
        }
        let parsed = parse_expression(slice, cursor + 1, close);
        if parsed.over_budget {
            return (found, true);
        }
        if !parsed.complete {
            return (found, false);
        }
        found.push((span(cursor, close + 1 - cursor), parsed.identifiers));
        cursor = close + 1;
        while cursor < line_end && bytes.get(cursor).is_some_and(u8::is_ascii_whitespace) {
            cursor += 1;
        }
    }
    let tail = &slice[cursor..line_end];
    let tail = tail
        .split_once(" - ")
        .map_or(tail, |(declaration, _)| declaration)
        .trim();
    if tail.is_empty() {
        return (found, false);
    }
    let tail_start = cursor;
    for declaration in split_template_declarations(tail) {
        let declaration = declaration.trim();
        let declaration_at = tail_start + tail.find(declaration).unwrap_or(0);
        let Some(name_end) = identifier_end(declaration, 0) else {
            return (found, false);
        };
        let name = &declaration[..name_end];
        if is_type_keyword(name) {
            return (found, false);
        }
        let rest = declaration[name_end..].trim_start();
        if rest.is_empty() {
            continue;
        }
        let Some((_operator, expression)) = ["extends ", "= "]
            .into_iter()
            .find_map(|operator| rest.strip_prefix(operator).map(|value| (operator, value)))
        else {
            return (found, false);
        };
        let expression = expression.trim_start();
        if expression.is_empty() {
            return (found, false);
        }
        let expression_at = declaration_at + declaration.len().saturating_sub(expression.len());
        let parsed = parse_expression(slice, expression_at, expression_at + expression.len());
        if parsed.over_budget {
            return (found, true);
        }
        if !parsed.complete {
            return (found, false);
        }
        let range = parsed
            .identifiers
            .first()
            .zip(parsed.identifiers.last())
            .map_or(span(expression_at, expression.len()), |(first, last)| {
                TextRange::new(first.range.start(), last.range.end())
            });
        found.push((range, parsed.identifiers));
    }
    (found, false)
}

fn split_template_declarations(value: &str) -> Vec<&str> {
    let mut declarations = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (index, character) in value.char_indices() {
        match character {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                declarations.push(&value[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    declarations.push(&value[start..]);
    declarations
}

fn parse_expression(slice: &str, start: usize, end: usize) -> ParsedExpression {
    let mut parser = Parser {
        source: slice,
        cursor: start,
        end,
        identifiers: Vec::new(),
        depth: 0,
    };
    let parsed = parser.parse_type();
    let over_budget = parser.identifiers.len() > MAX_JSDOC_TYPE_IDENTIFIERS_PER_COMMENT;
    let complete = parsed && parser.skip_expression_suffix() && !over_budget;
    ParsedExpression {
        identifiers: if complete {
            parser.identifiers
        } else {
            Vec::new()
        },
        complete,
        over_budget,
    }
}

struct Parser<'a> {
    source: &'a str,
    cursor: usize,
    end: usize,
    identifiers: Vec<DocTypeIdentifier>,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn parse_type(&mut self) -> bool {
        if !self.enter() {
            return false;
        }
        self.skip_whitespace();
        self.consume('|');
        let parsed = self.parse_union();
        self.leave();
        parsed
    }

    fn parse_union(&mut self) -> bool {
        if !self.parse_intersection() {
            return false;
        }
        loop {
            self.skip_whitespace();
            if !self.consume('|') {
                return true;
            }
            if !self.parse_intersection() {
                return false;
            }
        }
    }

    fn parse_intersection(&mut self) -> bool {
        if !self.parse_postfix() {
            return false;
        }
        loop {
            self.skip_whitespace();
            if !self.consume('&') {
                return true;
            }
            if !self.parse_postfix() {
                return false;
            }
        }
    }

    fn parse_postfix(&mut self) -> bool {
        self.skip_whitespace();
        while self.consume('?') || self.consume('!') {
            self.skip_whitespace();
        }
        if self.word_at("readonly") || self.word_at("keyof") {
            self.consume_word();
            self.skip_whitespace();
        }
        if !self.parse_atom() {
            return false;
        }
        loop {
            self.skip_whitespace();
            if self.consume('?') || self.consume('!') || self.consume('=') {
                continue;
            }
            if self.starts_with("[]") {
                self.cursor += 2;
                continue;
            }
            if self.consume('[') {
                if !self.parse_type() {
                    return false;
                }
                self.skip_whitespace();
                if !self.consume(']') {
                    return false;
                }
                continue;
            }
            break;
        }
        true
    }

    fn parse_atom(&mut self) -> bool {
        self.skip_whitespace();
        if self.consume('<') {
            return self.parse_generic_call_signature();
        }
        if self.consume('{') {
            return self.parse_object_type();
        }
        if self.consume('[') {
            return self.parse_tuple_type();
        }
        if self.consume_string_literal() || self.consume_numeric_literal() {
            return true;
        }
        if self.word_at("import")
            && self
                .source
                .get(self.cursor + "import".len()..self.end)
                .is_some_and(|rest| rest.trim_start().starts_with('('))
        {
            return self.parse_import_type();
        }
        if self.word_at("function")
            && self
                .source
                .get(self.cursor + "function".len()..self.end)
                .is_some_and(|rest| rest.trim_start().starts_with('('))
        {
            return self.parse_legacy_function();
        }
        if self.consume('(') {
            if self.has_arrow_after_parameters() {
                if !self.parse_parameter_list() {
                    return false;
                }
                self.skip_whitespace();
                if self.starts_with("=>") {
                    self.cursor += 2;
                    return self.parse_type();
                }
                return false;
            }
            if !self.parse_type() {
                return false;
            }
            self.skip_whitespace();
            return self.consume(')');
        }
        self.parse_named()
    }

    fn parse_generic_call_signature(&mut self) -> bool {
        if !self.parse_type_parameters() {
            return false;
        }
        self.skip_whitespace();
        if !self.consume('(') || !self.has_arrow_after_parameters() {
            return false;
        }
        if !self.parse_parameter_list() {
            return false;
        }
        self.skip_whitespace();
        if !self.starts_with("=>") {
            return false;
        }
        self.cursor += 2;
        self.parse_type()
    }

    fn parse_type_parameters(&mut self) -> bool {
        loop {
            self.skip_whitespace();
            if self.consume('>') {
                return true;
            }
            let Some(end) = identifier_end(self.source, self.cursor) else {
                return false;
            };
            self.cursor = end;
            self.skip_whitespace();
            if self.word_at("extends") {
                self.consume_word();
                if !self.parse_type() {
                    return false;
                }
                self.skip_whitespace();
            }
            if self.consume('=') && !self.parse_type() {
                return false;
            }
            self.skip_whitespace();
            if self.consume('>') {
                return true;
            }
            if !self.consume(',') {
                return false;
            }
        }
    }

    fn parse_import_type(&mut self) -> bool {
        self.consume_word();
        self.skip_whitespace();
        if !self.consume('(') {
            return false;
        }
        self.skip_whitespace();
        let Some(import) = self.consume_import_specifier() else {
            return false;
        };
        self.skip_whitespace();
        if !self.consume(')') {
            return false;
        }
        self.skip_whitespace();
        if !self.consume('.') {
            return false;
        }
        self.skip_whitespace();
        let first_identifier = self.identifiers.len();
        if !self.parse_named() {
            return false;
        }
        for identifier in &mut self.identifiers[first_identifier..] {
            identifier.import = Some(import.clone());
        }
        true
    }

    fn consume_import_specifier(&mut self) -> Option<DocTypeImport> {
        let literal_start = self.cursor;
        if !self.consume_string_literal() {
            return None;
        }
        let content_start = literal_start + 1;
        let content_end = self.cursor.checked_sub(1)?;
        let raw = self.source.get(content_start..content_end)?;
        Some(DocTypeImport {
            specifier: decode_import_specifier(raw)?,
            range: span(content_start, content_end - content_start),
        })
    }

    fn parse_object_type(&mut self) -> bool {
        self.skip_whitespace();
        if self.consume('}') {
            return true;
        }
        loop {
            self.skip_whitespace();
            if self.consume('[') {
                if !self.skip_balanced_square() || !self.consume(':') {
                    return false;
                }
            } else {
                if self.word_at("readonly") {
                    self.consume_word();
                }
                self.skip_whitespace();
                if !self.skip_property_name() {
                    return false;
                }
                self.skip_whitespace();
                self.consume('?');
                self.skip_whitespace();
                if !self.consume(':') {
                    return false;
                }
            }
            if !self.parse_type() {
                return false;
            }
            self.skip_whitespace();
            if self.consume('}') {
                return true;
            }
            if !self.consume(';') && !self.consume(',') {
                return false;
            }
        }
    }

    fn parse_tuple_type(&mut self) -> bool {
        self.skip_whitespace();
        if self.consume(']') {
            return true;
        }
        loop {
            if !self.parse_type() {
                return false;
            }
            self.skip_whitespace();
            self.consume('?');
            self.skip_whitespace();
            if self.consume(']') {
                return true;
            }
            if !self.consume(',') {
                return false;
            }
        }
    }

    fn skip_property_name(&mut self) -> bool {
        if self.consume_string_literal() || self.consume_numeric_literal() {
            return true;
        }
        let Some(end) = identifier_end(self.source, self.cursor) else {
            return false;
        };
        self.cursor = end;
        true
    }

    fn skip_balanced_square(&mut self) -> bool {
        let mut depth = 1usize;
        while self.cursor < self.end {
            match self.source.as_bytes()[self.cursor] {
                b'[' => depth += 1,
                b']' => {
                    depth -= 1;
                    self.cursor += 1;
                    if depth == 0 {
                        return true;
                    }
                    continue;
                }
                _ => {}
            }
            self.cursor += 1;
        }
        false
    }

    fn consume_string_literal(&mut self) -> bool {
        let Some(quote @ (b'\'' | b'"')) = self.source.as_bytes().get(self.cursor).copied() else {
            return false;
        };
        self.cursor += 1;
        while self.cursor < self.end {
            match self.source.as_bytes()[self.cursor] {
                b'\\' => self.cursor = (self.cursor + 2).min(self.end),
                byte if byte == quote => {
                    self.cursor += 1;
                    return true;
                }
                _ => self.cursor += 1,
            }
        }
        false
    }

    fn consume_numeric_literal(&mut self) -> bool {
        let start = self.cursor;
        while self
            .source
            .as_bytes()
            .get(self.cursor)
            .is_some_and(|byte| byte.is_ascii_digit())
        {
            self.cursor += 1;
        }
        self.cursor > start
    }

    fn has_arrow_after_parameters(&self) -> bool {
        let mut depth = 1;
        for (offset, byte) in self.source.as_bytes()[self.cursor..self.end]
            .iter()
            .enumerate()
        {
            match byte {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        let mut lookahead = Self {
                            cursor: self.cursor + offset + 1,
                            identifiers: Vec::new(),
                            ..*self
                        };
                        lookahead.skip_whitespace();
                        return lookahead.starts_with("=>");
                    }
                }
                _ => {}
            }
        }
        false
    }

    fn parse_legacy_function(&mut self) -> bool {
        self.consume_word();
        if !self.parse_function_parameters() {
            return false;
        }
        self.skip_whitespace();
        if !self.consume(':') {
            return false;
        }
        self.parse_type()
    }

    fn parse_function_parameters(&mut self) -> bool {
        self.skip_whitespace();
        if !self.consume('(') {
            return false;
        }
        self.parse_parameter_list()
    }

    fn parse_parameter_list(&mut self) -> bool {
        self.skip_whitespace();
        if self.consume(')') {
            return true;
        }
        loop {
            self.skip_whitespace();
            if self.starts_with("...") {
                self.cursor += 3;
            }
            self.skip_parameter_name();
            if !self.parse_type() {
                return false;
            }
            self.skip_whitespace();
            if self.consume(')') {
                return true;
            }
            if !self.consume(',') {
                return false;
            }
        }
    }

    fn skip_parameter_name(&mut self) {
        self.skip_whitespace();
        let start = self.cursor;
        let Some(end) = identifier_end(self.source, self.cursor) else {
            return;
        };
        let name = &self.source[self.cursor..end];
        if is_type_keyword(name) {
            return;
        }
        self.cursor = end;
        self.skip_whitespace();
        self.consume('?');
        self.skip_whitespace();
        if !self.consume(':') {
            self.cursor = start;
        }
    }

    fn parse_named(&mut self) -> bool {
        self.skip_whitespace();
        let Some(first_end) = identifier_end(self.source, self.cursor) else {
            return false;
        };
        let first_start = self.cursor;
        let first = &self.source[first_start..first_end];
        self.cursor = first_end;
        if is_type_keyword(first) || is_type_literal(first) {
            return self.maybe_parse_generic_arguments() == Some(true);
        }
        let mut path = first.to_string();
        self.identifiers.push(DocTypeIdentifier {
            range: span(first_start, first_end - first_start),
            path: path.clone(),
            import: None,
        });
        if self.identifiers.len() > MAX_JSDOC_TYPE_IDENTIFIERS_PER_COMMENT {
            return false;
        }
        loop {
            let separator_at = self.cursor;
            let bytes = self.source.as_bytes();
            if !matches!(bytes.get(self.cursor), Some(b'.' | b'#' | b'~')) {
                break;
            }
            if bytes.get(self.cursor) == Some(&b'.')
                && bytes
                    .get(self.cursor + 1)
                    .is_some_and(|byte| *byte == b'<' || byte.is_ascii_whitespace())
            {
                self.cursor += 1;
                self.skip_whitespace();
                if bytes.get(self.cursor) == Some(&b'<') {
                    break;
                }
                self.cursor = separator_at;
                break;
            }
            self.cursor += 1;
            let Some(segment_end) = identifier_end(self.source, self.cursor) else {
                self.cursor = separator_at;
                break;
            };
            let segment_start = self.cursor;
            let segment = &self.source[segment_start..segment_end];
            path.push('.');
            path.push_str(segment);
            self.identifiers.push(DocTypeIdentifier {
                range: span(segment_start, segment_end - segment_start),
                path: path.clone(),
                import: None,
            });
            if self.identifiers.len() > MAX_JSDOC_TYPE_IDENTIFIERS_PER_COMMENT {
                return false;
            }
            self.cursor = segment_end;
        }
        self.maybe_parse_generic_arguments() == Some(true)
    }

    fn maybe_parse_generic_arguments(&mut self) -> Option<bool> {
        self.skip_whitespace();
        if !self.consume('<') {
            return Some(true);
        }
        loop {
            self.skip_whitespace();
            if !self.parse_type() {
                return None;
            }
            self.skip_whitespace();
            if self.consume('>') {
                return Some(true);
            }
            if !self.consume(',') {
                return None;
            }
        }
    }

    fn skip_expression_suffix(&mut self) -> bool {
        self.skip_whitespace();
        if self.consume(',') {
            self.skip_whitespace();
            if !self.consume('<') {
                return false;
            }
            let mut depth = 1usize;
            while self.cursor < self.end {
                match self.source.as_bytes()[self.cursor] {
                    b'<' => depth += 1,
                    b'>' => {
                        depth -= 1;
                        self.cursor += 1;
                        if depth == 0 {
                            self.skip_whitespace();
                            while self.consume('>') {}
                            return self.cursor == self.end;
                        }
                    }
                    _ => self.cursor += 1,
                }
            }
            return false;
        }
        while self.consume('>') {}
        self.skip_whitespace();
        self.cursor == self.end
    }

    fn skip_whitespace(&mut self) {
        let bytes = self.source.as_bytes();
        let mut line_start = false;
        loop {
            while self.cursor < self.end
                && bytes.get(self.cursor).is_some_and(u8::is_ascii_whitespace)
            {
                if bytes[self.cursor] == b'\n' {
                    line_start = true;
                }
                self.cursor += 1;
            }
            if line_start && self.cursor < self.end && bytes.get(self.cursor) == Some(&b'*') {
                self.cursor += 1;
                line_start = false;
                continue;
            }
            break;
        }
    }

    fn enter(&mut self) -> bool {
        if self.depth >= MAX_TYPE_DEPTH {
            return false;
        }
        self.depth += 1;
        true
    }

    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn starts_with(&self, text: &str) -> bool {
        self.source
            .get(self.cursor..self.end)
            .is_some_and(|rest| rest.starts_with(text))
    }

    fn word_at(&self, value: &str) -> bool {
        self.source.get(self.cursor..self.end).is_some_and(|rest| {
            rest.starts_with(value)
                && rest[value.len()..]
                    .chars()
                    .next()
                    .is_none_or(|next| !is_identifier_continue(next))
        })
    }

    fn consume_word(&mut self) {
        if let Some(end) = identifier_end(self.source, self.cursor) {
            self.cursor = end;
        }
    }

    fn consume(&mut self, value: char) -> bool {
        if self.source[self.cursor..self.end].starts_with(value) {
            self.cursor += value.len_utf8();
            true
        } else {
            false
        }
    }
}

fn decode_import_specifier(raw: &str) -> Option<String> {
    let mut decoded = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(character) = chars.next() {
        if character != '\\' {
            decoded.push(character);
            continue;
        }
        match chars.next()? {
            '\\' => decoded.push('\\'),
            '\'' => decoded.push('\''),
            '"' => decoded.push('"'),
            '/' => decoded.push('/'),
            _ => return None,
        }
    }
    Some(decoded)
}

fn identifier_end(source: &str, start: usize) -> Option<usize> {
    let mut chars = source.get(start..)?.char_indices();
    let (_, first) = chars.next()?;
    if !is_identifier_start(first) {
        return None;
    }
    let mut end = start + first.len_utf8();
    for (offset, character) in chars {
        if !is_identifier_continue(character) {
            break;
        }
        end = start + offset + character.len_utf8();
    }
    Some(end)
}

fn is_identifier_start(character: char) -> bool {
    character == '_' || character == '$' || character.is_alphabetic()
}

fn is_identifier_continue(character: char) -> bool {
    is_identifier_start(character) || character.is_alphanumeric() || character.is_numeric()
}

fn is_type_keyword(value: &str) -> bool {
    matches!(
        value,
        "any"
            | "bigint"
            | "boolean"
            | "never"
            | "number"
            | "object"
            | "string"
            | "symbol"
            | "unknown"
            | "void"
    )
}

fn is_type_literal(value: &str) -> bool {
    matches!(value, "false" | "null" | "true" | "undefined")
}

fn span(at: usize, len: usize) -> TextRange {
    TextRange::new((at as u32).into(), ((at + len) as u32).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> DocTypeParse {
        let end = u32::try_from(text.len()).unwrap_or(u32::MAX);
        parse_type_references(text, TextRange::new(0u32.into(), end.into()))
    }

    fn paths(text: &str) -> Vec<String> {
        parse(text)
            .references
            .into_iter()
            .flat_map(|reference| reference.identifiers)
            .map(|identifier| identifier.path)
            .collect()
    }

    #[test]
    fn supported_tags_and_type_grammar_report_exact_identifier_paths() {
        let text = "\
/**
 * @param {Nullable<Color | number | string>} color
 * @returns {Promise<T>}
 * @return {Array<PageResource>}
 * @type {?ArkUI.Navigation & (source: Source) => Target}
 * @typedef {ErrorInfo[]=} ErrorList
 * @template T extends Base, K = Default
 * @throws {BusinessError | LocalError}
 */
declare function example(): Promise<T>;
";
        assert_eq!(
            paths(text),
            [
                "Nullable",
                "Color",
                "Promise",
                "T",
                "Array",
                "PageResource",
                "ArkUI",
                "ArkUI.Navigation",
                "Source",
                "Target",
                "ErrorInfo",
                "Base",
                "Default",
                "BusinessError",
                "LocalError",
            ]
        );
        let parsed = parse(text);
        assert!(parsed.complete);
        let throws = parsed
            .references
            .iter()
            .find(|reference| reference.tag == DocTypeTag::Throws)
            .expect("the throws tag parses");
        assert_eq!(
            &text[usize::from(throws.range.start())..usize::from(throws.range.end())],
            "{BusinessError | LocalError}"
        );
        assert_eq!(
            throws
                .identifiers
                .first()
                .map(|identifier| identifier.path.as_str()),
            Some("BusinessError")
        );
        for identifier in parsed
            .references
            .iter()
            .flat_map(|reference| reference.identifiers.iter())
        {
            let start = usize::from(identifier.range.start());
            let end = usize::from(identifier.range.end());
            assert_eq!(
                &text[start..end],
                identifier.path.rsplit('.').next().unwrap()
            );
        }
    }

    #[test]
    fn multiline_unicode_ranges_and_legacy_function_types_are_supported() {
        let text = "/**\r\n * 中文 ✨\r\n * @param {\r\n *   Promise<Result<类型>> |\r\n *   function(Source): Target\r\n * } value\r\n */";
        let parsed = parse(text);
        assert!(parsed.complete);
        assert_eq!(
            parsed
                .references
                .iter()
                .flat_map(|reference| reference.identifiers.iter())
                .map(|identifier| identifier.path.as_str())
                .collect::<Vec<_>>(),
            ["Promise", "Result", "类型", "Source", "Target",]
        );
        let unicode = parsed.references[0]
            .identifiers
            .iter()
            .find(|identifier| identifier.path == "类型")
            .expect("the Unicode identifier is present");
        assert_eq!(
            &text[usize::from(unicode.range.start())..usize::from(unicode.range.end())],
            "类型"
        );
    }

    #[test]
    fn object_tuple_and_literal_member_types_keep_their_references() {
        let text = "\
/**
 * @param {{ value: ResourceStr; icon?: ResourceStr; action: () => void }[] | CustomBuilder} content
 * @type { Callback<Array<[ string, number ]>> }
 * @returns { Array<'status' | 'navigation'> }
 */
declare function example(): void;
";
        assert_eq!(
            paths(text),
            [
                "ResourceStr",
                "ResourceStr",
                "CustomBuilder",
                "Callback",
                "Array",
                "Array",
            ]
        );
    }

    #[test]
    fn import_qualified_types_keep_the_imported_type_and_its_arguments() {
        let text = "\
/**
 * @param { import('../api/@ohos.base').Callback<NavDestinationContext> } callback
 */
declare function example(): void;
";
        let parsed = parse(text);
        assert_eq!(paths(text), ["Callback", "NavDestinationContext"]);
        let callback = &parsed.references[0].identifiers[0];
        let import = callback
            .import
            .as_ref()
            .expect("the import qualifier is kept");
        assert_eq!(import.specifier, "../api/@ohos.base");
        assert_eq!(
            &text[usize::from(import.range.start())..usize::from(import.range.end())],
            "../api/@ohos.base"
        );
    }

    #[test]
    fn indexed_access_and_legacy_generic_suffixes_keep_their_type_roots() {
        let text = "\
/**
 * @returns { Promise<T>, <T extends KVStore> }
 * @returns { Promise<void>> }
 * @returns { Promise<ElementAttributeValues[T]> }
 */
declare function example(): Promise<T>;
";
        assert_eq!(
            paths(text),
            [
                "Promise",
                "T",
                "Promise",
                "Promise",
                "ElementAttributeValues",
                "T",
            ]
        );
    }

    #[test]
    fn generic_call_signatures_keep_parameter_and_return_references() {
        let text = "\
/**
 * @type { <T extends Base>(arr: Array<T>, value?: T) => RepeatAttribute<T> }
 */
declare function example(): void;
";
        assert_eq!(
            paths(text),
            ["Base", "Array", "T", "T", "RepeatAttribute", "T",]
        );
        assert!(parse(text).complete);
    }

    #[test]
    fn prose_urls_strings_examples_and_malformed_expressions_fail_closed() {
        let text = "\
/**
 * The prose mentions Promise and https://example.com/Array.
 * @param {https://example.com/Foo} url
 * @returns {\"Quoted\"} value
 * @type {Array<Foo} malformed
 * @throws {Broken<} malformed
 * @typedef {`Code`} Sample
 * @param {{ key: Unknown }} object
 * ```ets
 * @param {Inside<Fence>} sample
 * ```
 * @param {Known} valid
 */
";
        let parsed = parse(text);
        assert!(parsed.complete);
        let identifiers = parsed
            .references
            .iter()
            .flat_map(|reference| reference.identifiers.iter())
            .map(|identifier| identifier.path.as_str())
            .collect::<Vec<_>>();
        assert_eq!(identifiers, ["Unknown", "Known"]);
    }

    #[test]
    fn the_per_comment_bound_is_visible_and_never_returns_a_partial_expression() {
        let union = (0..=MAX_JSDOC_TYPE_IDENTIFIERS_PER_COMMENT)
            .map(|index| format!("Name{index}"))
            .collect::<Vec<_>>()
            .join(" | ");
        let text = format!("/** @type {{{union}}} */");
        let parsed = parse(&text);
        assert!(!parsed.complete);
        assert!(
            parsed.references.is_empty(),
            "an over-budget expression is omitted as a whole"
        );
    }
}
