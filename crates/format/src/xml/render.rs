//! Pure construction of the `hapx-format` document for a parsed XML tree.
//!
//! The renderer emits exact source slices and only inserts line breaks and
//! indentation between tokens of a provably element-only parent; everything
//! spelling-sensitive is emitted byte-for-byte.

use crate::{Doc, FormatOptions, IndentStyle};

use super::syntax::{Child, ParsedDocument, XmlTokenKind};

/// Builds the layout document for `document`.
///
/// The walk uses an explicit stack: the input's nesting depth is bounded by the
/// renderer's budget, never by the call stack.
pub(crate) fn build(document: &ParsedDocument, source: &str, options: &FormatOptions) -> Doc {
    if document.empty {
        return Doc::empty();
    }

    let mut stack = vec![Frame::document(document)];
    loop {
        let Some(frame) = stack.last_mut() else {
            return Doc::empty();
        };
        let action = match frame.pending.pop() {
            Some(child) => Action::Child(child),
            None => Action::Finalize,
        };

        match action {
            Action::Child(Child::Element(index)) => {
                let element = &document.elements[index];
                if element.self_closing || element.preserve {
                    start_child(&mut stack);
                    let raw = &source[element_start(document, index)..element.end_offset];
                    push_part(
                        &mut stack,
                        indented_raw_doc(raw, element_depth(document, index), options),
                    );
                } else if !element.element_only {
                    start_child(&mut stack);
                    if let Some(content) = breakable_text(document, index, source, options) {
                        let depth = element_depth(document, index);
                        let start = indented_raw_doc(
                            &source[element_start(document, index)
                                ..document.tokens[element.start_token].end()],
                            depth,
                            options,
                        );
                        let end_token = element
                            .end_token
                            .expect("a non-self-closing element has an end tag");
                        let end = indented_raw_doc(
                            &source[document.tokens[end_token].start()
                                ..document.tokens[end_token].end()],
                            depth,
                            options,
                        );
                        let completed = Doc::concat([
                            start,
                            Doc::indent(Doc::concat([Doc::hard_line(), raw_doc(content)])),
                            Doc::hard_line(),
                            end,
                        ]);
                        push_part(&mut stack, completed);
                    } else {
                        let raw = &source[element_start(document, index)..element.end_offset];
                        push_part(
                            &mut stack,
                            indented_raw_doc(raw, element_depth(document, index), options),
                        );
                    }
                } else {
                    start_child(&mut stack);
                    stack.push(Frame::element(index, document));
                }
            }
            Action::Child(Child::Token(index)) => {
                let token = &document.tokens[index];
                match token.kind() {
                    XmlTokenKind::Comment | XmlTokenKind::ProcessingInstruction => {
                        push_inline(&mut stack, raw_doc(&source[token.start()..token.end()]));
                    }
                    XmlTokenKind::Text => {
                        if !token.ignorable() {
                            push_inline(&mut stack, raw_doc(&source[token.start()..token.end()]));
                        }
                    }
                    _ => {
                        push_inline(&mut stack, raw_doc(&source[token.start()..token.end()]));
                    }
                }
            }
            Action::Finalize => {
                let Some(frame) = stack.pop() else {
                    return Doc::empty();
                };
                match frame.element {
                    None => {
                        let body = Doc::concat(frame.parts);
                        return if document.bom {
                            Doc::concat([Doc::text("\u{feff}"), body])
                        } else {
                            body
                        };
                    }
                    Some(index) => {
                        let element = &document.elements[index];
                        let depth = element_depth(document, index);
                        let start = indented_raw_doc(
                            &source[document.tokens[element.start_token].start()
                                ..document.tokens[element.start_token].end()],
                            depth,
                            options,
                        );
                        let end = match element.end_token {
                            Some(token) => indented_raw_doc(
                                &source
                                    [document.tokens[token].start()..document.tokens[token].end()],
                                depth,
                                options,
                            ),
                            None => indented_raw_doc(
                                &source[element_start(document, index)..element.end_offset],
                                depth,
                                options,
                            ),
                        };
                        let body = Doc::concat(frame.parts);
                        let completed =
                            Doc::concat([start, Doc::indent(body), Doc::hard_line(), end]);
                        push_part(&mut stack, completed);
                    }
                }
            }
        }
    }
}

enum Action {
    Child(Child),
    Finalize,
}

struct Frame {
    element: Option<usize>,
    pending: Vec<Child>,
    parts: Vec<Doc>,
    has_content: bool,
}

impl Frame {
    fn document(document: &ParsedDocument) -> Self {
        let mut pending = document.document_children.clone();
        pending.reverse();
        Self {
            element: None,
            pending,
            parts: Vec::new(),
            has_content: false,
        }
    }

    fn element(index: usize, document: &ParsedDocument) -> Self {
        let mut pending = document.elements[index].children.clone();
        pending.reverse();
        Self {
            element: Some(index),
            pending,
            parts: Vec::new(),
            has_content: false,
        }
    }
}

fn start_child(stack: &mut [Frame]) {
    let Some(frame) = stack.last_mut() else {
        return;
    };
    if frame.element.is_some() {
        frame.parts.push(Doc::hard_line());
    } else {
        if frame.has_content {
            frame.parts.push(Doc::hard_line());
        }
        frame.has_content = true;
    }
}

fn push_inline(stack: &mut [Frame], doc: Doc) {
    let Some(frame) = stack.last_mut() else {
        return;
    };
    if frame.element.is_none() {
        if frame.has_content {
            frame.parts.push(Doc::hard_line());
        }
        frame.has_content = true;
    }
    frame.parts.push(doc);
}

fn push_part(stack: &mut [Frame], doc: Doc) {
    if let Some(frame) = stack.last_mut() {
        frame.parts.push(doc);
    }
}

fn element_start(document: &ParsedDocument, index: usize) -> usize {
    document.tokens[document.elements[index].start_token].start()
}

fn element_depth(document: &ParsedDocument, index: usize) -> usize {
    document.tokens[document.elements[index].start_token].depth()
}

/// The text of a text-only element when the oracle breaks it because the flat
/// spelling would exceed the line width.
///
/// The corpus fixes exactly one shape with `xml/boundary_deep`: a
/// one-column text node at 29 levels of four-space indentation, where
/// `<a>x</a>` would be 124 columns wide. DevEco writes that text on its own
/// indented line. Until records another sample, the backend applies the
/// rewrite only to that tested shape: one column of text, the element's flat
/// spelling fits without indentation, and indentation alone pushes the line
/// over the width. A longer text node is never reflowed — a real
/// `<string>` resource value keeps its bytes and may report a line-width
/// degradation. Mixed content, entity-bearing content and
/// `xml:space="preserve"` are never touched either.
fn breakable_text<'a>(
    document: &ParsedDocument,
    index: usize,
    source: &'a str,
    options: &FormatOptions,
) -> Option<&'a str> {
    let element = &document.elements[index];
    if element.self_closing || element.preserve || !element.text_only {
        return None;
    }
    let end_token = element.end_token?;
    let start_token = &document.tokens[element.start_token];
    let end_token = &document.tokens[end_token];
    let content = &source[start_token.end()..end_token.start()];
    if content.is_empty()
        || content.contains(['\n', '\r'])
        || content.starts_with([' ', '\t'])
        || content.ends_with([' ', '\t'])
    {
        return None;
    }
    let depth = start_token.depth();
    let start_columns = columns(
        &source[start_token.start()..start_token.end()],
        options.indent_width,
    );
    let content_columns = columns(content, options.indent_width);
    if content_columns != 1 {
        return None;
    }
    let end_columns = columns(
        &source[end_token.start()..end_token.end()],
        options.indent_width,
    );
    let flat_columns = start_columns
        .saturating_add(content_columns)
        .saturating_add(end_columns);
    // Only indentation may trigger the reflow. If the element's own flat
    // spelling is already wider than the line width, moving the text would not
    // make it fit and would silently rewrite arbitrary text bytes; leave it
    // inline and let the renderer report a degradation instead.
    if flat_columns > options.line_width {
        return None;
    }
    let inline_columns = depth
        .saturating_mul(options.indent_width)
        .saturating_add(flat_columns);
    if inline_columns > options.line_width {
        Some(content)
    } else {
        None
    }
}

fn columns(text: &str, indent_width: usize) -> usize {
    text.chars()
        .map(|character| if character == '\t' { indent_width } else { 1 })
        .sum()
}

fn raw_doc(raw: &str) -> Doc {
    if raw.contains(['\n', '\r']) {
        Doc::verbatim(raw)
    } else {
        Doc::text(raw)
    }
}

/// A raw token that starts on a fresh line at `depth`.
///
/// The renderer drops a pending indentation before a verbatim region because
/// the region owns its layout. XML tokens keep their internal bytes, so the
/// first line's indentation is supplied here and the region stays byte-exact.
fn indented_raw_doc(raw: &str, depth: usize, options: &FormatOptions) -> Doc {
    if !raw.contains('\n') || depth == 0 {
        return raw_doc(raw);
    }
    let mut prefixed = String::with_capacity(raw.len() + depth * options.indent_width);
    match options.indent_style {
        IndentStyle::Spaces => {
            for _ in 0..depth.saturating_mul(options.indent_width) {
                prefixed.push(' ');
            }
        }
        IndentStyle::Tabs => {
            for _ in 0..depth {
                prefixed.push('\t');
            }
        }
    }
    prefixed.push_str(raw);
    Doc::verbatim(prefixed)
}
