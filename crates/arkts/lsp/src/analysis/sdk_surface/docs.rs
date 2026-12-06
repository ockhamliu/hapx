//! The **declaration-bound JSDoc model**: the leading documentation attached
//! to a declaration, extracted from the declaration file's own text and bound
//! to the declaration's identity by the caller.
//!
//! # Why a model, not a string scan
//!
//! Plan §4.2 requires the documentation to be part of the declaration surface,
//! not a feature-layer text scan: completion resolve, signature help and hover
//! all read the same [`Doc`], and the binding rule is the declaration's own
//! span ([`extract_doc`] takes the declaration text plus its
//! [`TextRange`]). Nothing here reads a snapshot, a module graph or the
//! provider.
//!
//! # What is kept, deduplicated and dropped
//!
//! A real `.d.ts` repeats one API's comment block once per version: the same
//! description under `@since 7`, `@since 9` and `@since 11`, with the later
//! blocks adding noise tags (`@syscap`, `@crossplatform`, `@form`, …). The
//! extractor reads **every** `/** … */` block contiguous with the declaration,
//! merges them into one [`Doc`], keeps one copy of each distinct description,
//! one entry per `@param` name, the first `@returns`/`@deprecated`, and every
//! distinct `@since` value. Noise tags are dropped by construction: only the
//! five reader-facing groups are modelled.
//!
//! # One parse, two projections
//!
//! The block text is read **once**, by
//! [`super::annotations`](crate::analysis::sdk_surface::annotations), which is
//! the owner of the SDK's structured annotation facts. This module is the
//! reader-facing projection of those facts: [`Doc`] carries the description and
//! the semantic tags a reader needs and nothing that decides availability
//! (`@syscap`, `@atomicservice`, `@stagemodelonly`, `@systemapi`, … are
//! projection noise here, and structured facts there). A consumer that needs
//! applicability asks [`DeclAnnotations`] — never `Doc`, and never the comment
//! text again. A value past the annotation parser's bound
//! ([`MAX_ANNOTATION_VALUE_BYTES`](crate::analysis::sdk_surface::MAX_ANNOTATION_VALUE_BYTES))
//! is reported there as malformed and reaches neither projection: a truncated
//! value is not displayed as if it were the author's text.
//!
//! # Rendering
//!
//! [`render_docs`] renders **every** absorbed line in the form [`DocMarkup`]
//! asks for: a Markdown client gets backticks escaped (so a documentation fence
//! or inline code can never escape the hover's own Markdown), a plain-text
//! client gets the author's bytes unchanged (a backslash is a control character
//! there too, so escaping would *add* one). There is deliberately no character
//! or line budget here: the reader's client owns scrolling, and an answer the
//! server already parsed in full is not re-cut on the way out. The only bound on
//! what one hover carries is the one the input already has — the declaration
//! file's own byte limit ([`crate::base_db::MAX_INPUT_FILE_BYTES`]), enforced
//! when the file is loaded — plus this extractor's own span rule (a
//! declaration's *leading* blocks only, and each distinct description, `@param`
//! name and `@since` value once). A declaration with no documentation renders
//! `None`: the signature is still shown, because the caller never depends on the
//! documentation existing.

use crate::text::TextRange;

use super::annotations::{AnnotationBlock, DeclAnnotations, leading_annotations};

/// How a rendered documentation block is consumed, and therefore which
/// characters it may carry.
///
/// The choice is the **client's**, negotiated once from its `initialize`
/// capabilities (`textDocument.hover.contentFormat`, see
/// [`crate::server::capabilities::negotiate_hover_markup`]) and carried here as
/// a plain enum so this layer stays protocol-free (see the layer guard).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocMarkup {
    /// Markdown: an inline link renders as `[label](target)` (a `linkcode`
    /// label as a code span), and every author backtick is escaped so the
    /// documentation cannot open a fence of its own inside the hover.
    Markdown,
    /// Plain text: a client that asked for no Markdown. A link renders as its
    /// readable label and nothing is escaped — the characters Markdown would
    /// need protected are literal text here, and a backslash would be a visible
    /// control character of its own.
    PlainText,
}

/// Tags that describe the SDK packaging rather than the API. They are dropped
/// so the reader sees the description and the semantic tags only.
const NOISE_TAGS: &[&str] = &[
    "syscap",
    "crossplatform",
    "form",
    "atomicservice",
    "stagemodelonly",
    "systemapi",
    "interface",
    "extends",
];

/// One `@param name - description` entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocParam {
    /// The parameter name the tag names.
    pub name: String,
    /// The tag's description; empty when the declaration wrote none.
    pub description: String,
}

/// The documentation attached to one declaration: the merged, deduplicated
/// reader-facing content of every `/** … */` block the declaration leads with.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Doc {
    /// Distinct description paragraphs, in first-seen order.
    pub description: Vec<String>,
    /// One entry per parameter name, in first-seen order.
    pub params: Vec<DocParam>,
    /// The `@returns` text, when the declaration wrote one.
    pub returns: Option<String>,
    /// The `@deprecated` text, when the declaration is deprecated.
    pub deprecated: Option<String>,
    /// Every distinct `@since` value, in first-seen order.
    pub since: Vec<String>,
}

impl Doc {
    /// Whether the documentation carries nothing a reader should see.
    pub fn is_empty(&self) -> bool {
        self.description.is_empty()
            && self.params.is_empty()
            && self.returns.is_none()
            && self.deprecated.is_none()
            && self.since.is_empty()
    }

    /// Whether a tag is noise the extractor drops.
    fn is_noise(tag: &str) -> bool {
        NOISE_TAGS.contains(&tag)
    }

    /// Merge one block into this documentation, deduplicating descriptions,
    /// parameter names and `@since` values.
    fn absorb(&mut self, other: Doc) {
        for description in other.description {
            if !description.is_empty() && !self.description.contains(&description) {
                self.description.push(description);
            }
        }
        for param in other.params {
            if let Some(existing) = self.params.iter_mut().find(|p| p.name == param.name) {
                if !param.description.is_empty() {
                    existing.description = param.description;
                }
            } else {
                self.params.push(param);
            }
        }
        if self.returns.is_none() {
            self.returns = other.returns;
        }
        if self.deprecated.is_none() {
            self.deprecated = other.deprecated;
        }
        for since in other.since {
            if !self.since.contains(&since) {
                self.since.push(since);
            }
        }
    }

    /// One `@param` tag. Versioned parameter alternatives repeat one name in
    /// source order, so the later, current description replaces the earlier
    /// compatibility description.
    fn push_param(&mut self, param: DocParam) {
        if let Some(existing) = self.params.iter_mut().find(|p| p.name == param.name) {
            if !param.description.is_empty() {
                existing.description = param.description;
            }
            return;
        }
        self.params.push(param);
    }

    /// The display projection of one declaration's parsed annotation blocks.
    pub(super) fn from_blocks(blocks: &[AnnotationBlock]) -> Option<Doc> {
        let mut doc = Doc::default();
        let last_with_entries = blocks.iter().rposition(|block| !block.entries.is_empty());
        for (index, block) in blocks.iter().enumerate() {
            // The SDK files separate a file/prologue comment from the
            // declaration's own comment with nothing but whitespace. A block
            // before the first tagged block that shares no description with a
            // later block is that prologue, not this declaration's docs.
            if let Some(last) = last_with_entries
                && index < last
                && block.entries.is_empty()
                && !blocks[index + 1..=last].iter().any(|later| {
                    !later.entries.is_empty()
                        && !block.description.is_empty()
                        && later.description == block.description
                })
            {
                continue;
            }
            doc.absorb(block_doc(block));
        }
        (!doc.is_empty()).then_some(doc)
    }

    /// The rendered Markdown lines of this documentation, before escaping and
    /// the budget.
    fn markdown_lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        for description in &self.description {
            if !lines.is_empty() {
                lines.push(String::new());
            }
            lines.extend(description.lines().map(str::to_string));
        }
        let mut tags: Vec<String> = Vec::new();
        for param in &self.params {
            if param.description.is_empty() {
                tags.push(format!("@param {}", param.name));
            } else {
                tags.push(format!("@param {} - {}", param.name, param.description));
            }
        }
        if let Some(returns) = &self.returns {
            tags.push(format!("@returns {returns}"));
        }
        if let Some(deprecated) = &self.deprecated {
            tags.push(format!("@deprecated {deprecated}"));
        }
        for since in &self.since {
            tags.push(format!("@since {since}"));
        }
        if !tags.is_empty() {
            if !lines.is_empty() {
                lines.push(String::new());
            }
            lines.extend(tags);
        }
        lines
    }
}

/// Extract the leading documentation of the declaration whose span starts at
/// `declaration`, from the declaration file's own text.
///
/// `declaration` is the declaration's full span (the parser's item range, whose
/// start is the first token of the declaration): the contiguous `/** … */`
/// blocks immediately before it are the declaration's leading documentation.
/// `None` when the declaration leads with no JSDoc, or the JSDoc carries no
/// reader-facing content.
pub fn extract_doc(text: &str, declaration: TextRange) -> Option<Doc> {
    let facts: DeclAnnotations = leading_annotations(text, declaration);
    Doc::from_blocks(&facts.blocks)
}

/// The **spans** of the `/** … */` blocks contiguous with `at`, in source
/// order — the one leading-documentation rule, shared by the annotation scan
/// ([`super::annotations`]) and by the doc-link renderer (which rewrites the
/// tags inside them, ).
///
/// A block is contiguous when only whitespace separates it from the next block
/// (or from the declaration, for the last one); the walk stops at the first
/// non-block byte, so a comment above another declaration is never absorbed.
pub fn leading_block_ranges(text: &str, at: usize) -> Vec<TextRange> {
    let mut ranges = Vec::new();
    let mut cursor = at.min(text.len());
    while cursor > 0 {
        let prefix = text[..cursor].trim_end();
        let end = prefix.len();
        if !prefix.ends_with("*/") {
            break;
        }
        let Some(open) = block_opener(prefix, end - 2) else {
            break;
        };
        ranges.push(TextRange::new((open as u32).into(), (end as u32).into()));
        if open == 0 {
            break;
        }
        cursor = open;
    }
    ranges.reverse();
    ranges
}

/// The opener of the `/** … */` block that ends at `end`, in `text[..end]`.
///
/// A comment's own prose can spell `/**` — a URL such as `file://** prefix.`
/// contains the two bytes — and taking the last `/**` would truncate the block
/// to that tail. A real opener is neither the second slash of a `//` sequence
/// nor inside a comment that is still open at that offset, so those candidates
/// are skipped and the search continues before them.
fn block_opener(text: &str, end: usize) -> Option<usize> {
    let mut search_end = end;
    loop {
        let open = text[..search_end].rfind("/**")?;
        let preceded_by_slash = open > 0 && text.as_bytes().get(open - 1) == Some(&b'/');
        let inside = match (text[..open].rfind("/*"), text[..open].rfind("*/")) {
            (Some(opened), Some(closed)) => opened > closed,
            (Some(_), None) => true,
            _ => false,
        };
        if !preceded_by_slash && !inside {
            return Some(open);
        }
        if open == 0 {
            return None;
        }
        search_end = open;
    }
}

/// The reader-facing documentation of one parsed block, before merging.
///
/// This is the display projection of the facts
/// [`super::annotations`](crate::analysis::sdk_surface::annotations) parsed:
/// the description lines, the parameter/return/deprecation tags and the
/// `@since` values. Every other tag is dropped here **and only here**.
fn block_doc(block: &AnnotationBlock) -> Doc {
    let mut doc = Doc::default();
    let mut version_only_params = Vec::new();
    let description = trim_blank(block.description.clone()).join("\n");
    if !description.is_empty() {
        doc.description.push(description);
    }
    for entry in &block.entries {
        let name = entry.name.to_ascii_lowercase();
        if Doc::is_noise(&name) {
            continue;
        }
        let value = entry.display_value();
        match name.as_str() {
            "param" | "arg" | "argument" => {
                let Some(param) = parse_param(&value) else {
                    continue;
                };
                if entry.qualifier.is_some() && param.description.is_empty() {
                    version_only_params.push(param.name.clone());
                }
                doc.push_param(param);
            }
            "returns" | "return" => {
                let text = strip_type_braces(&value);
                if doc.returns.is_none() && !text.is_empty() {
                    doc.returns = Some(text);
                }
            }
            "deprecated" => {
                let text = strip_type_braces(&value);
                if doc.deprecated.is_none() && !text.is_empty() {
                    doc.deprecated = Some(text);
                }
            }
            "since" if !value.is_empty() && !doc.since.contains(&value) => {
                doc.since.push(value);
            }
            _ => {}
        }
    }
    let has_documented_param = doc.params.iter().any(|param| {
        !param.description.trim().is_empty() && !only_since_ranges(&param.description)
    });
    if has_documented_param {
        doc.params.retain(|param| {
            !(only_since_ranges(&param.description)
                || param.description.is_empty() && version_only_params.contains(&param.name))
        });
    }
    doc
}

/// Drop the `{ … }` type a tag may lead with (`@returns { TextAttribute } …`),
/// keeping the prose.
fn strip_type_braces(value: &str) -> String {
    let value = value.trim();
    if let Some(rest) = value.strip_prefix('{')
        && let Some(close) = matching_brace(rest)
    {
        return rest[close + 1..].trim().to_string();
    }
    value.to_string()
}

/// The offset of the brace matching an already-consumed leading `{`.
fn matching_brace(value: &str) -> Option<usize> {
    let mut depth = 1usize;
    let mut escaped = false;
    for (index, character) in value.char_indices() {
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == '{' {
            depth += 1;
        } else if character == '}' {
            depth -= 1;
            if depth == 0 {
                return Some(index);
            }
        }
    }
    None
}

/// Whether a parameter description carries only one or more version ranges.
fn only_since_ranges(description: &str) -> bool {
    let mut rest = description.trim();
    if rest.is_empty() {
        return false;
    }
    let mut saw_range = false;
    while let Some(after_open) = rest.strip_prefix('[') {
        let Some(close) = after_open.find(']') else {
            return false;
        };
        if !after_open[..close]
            .trim_start()
            .to_ascii_lowercase()
            .starts_with("since ")
        {
            return false;
        }
        saw_range = true;
        rest = after_open[close + 1..].trim_start();
    }
    saw_range && rest.is_empty()
}

/// `name - description` after an optional `{ … }` type: the parameter name and
/// its prose.
fn parse_param(value: &str) -> Option<DocParam> {
    let rest = strip_type_braces(value);
    let rest = rest.trim_start();
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let name = &rest[..end];
    if name.is_empty() {
        return None;
    }
    let description = rest[end..]
        .trim_start()
        .trim_start_matches(['-', '—', ':'])
        .trim()
        .to_string();
    Some(DocParam {
        name: name.to_string(),
        description,
    })
}

/// The description lines with leading and trailing blanks removed.
fn trim_blank(lines: Vec<String>) -> Vec<String> {
    let first = lines.iter().position(|line| !line.is_empty());
    let last = lines.iter().rposition(|line| !line.is_empty());
    match (first, last) {
        (Some(first), Some(last)) => lines[first..=last].to_vec(),
        _ => Vec::new(),
    }
}

/// Render one or more [`Doc`]s as a Markdown block, escaping backticks.
/// `None` when the documents carry nothing.
///
/// Every line of every document is rendered, in source order, with one blank
/// line between two documents. Nothing here cuts a line, a document or the
/// block: what a caller passes is exactly what the reader sees, so a long
/// documentation keeps its tail and a merged pair cannot squeeze the second
/// document out.
///
/// This is [`render_docs`] for the Markdown client; a caller that knows which
/// markup the client asked for passes it through directly.
pub fn render_docs(docs: &[Doc]) -> Option<String> {
    render_docs_as(docs, DocMarkup::Markdown)
}

/// [`render_docs`] in the form `markup` asks for.
///
/// The markup decides **escaping** and nothing else: the lines, their order and
/// their blank separators are identical either way, so the two forms can never
/// disagree about what the documentation says. A plain-text client gets the
/// author's bytes as written — there is no Markdown for it to break out of, and
/// an escape backslash would be a visible character.
pub fn render_docs_as(docs: &[Doc], markup: DocMarkup) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    for doc in docs {
        let doc_lines = doc.markdown_lines();
        if doc_lines.is_empty() {
            continue;
        }
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.extend(doc_lines);
    }
    if lines.is_empty() {
        return None;
    }
    let rendered: Vec<String> = match markup {
        DocMarkup::Markdown => lines.iter().map(|line| escape_markdown(line)).collect(),
        DocMarkup::PlainText => lines,
    };
    Some(rendered.join("\n"))
}

/// Escape the backticks a hover's own Markdown would otherwise read as inline
/// code or a fence: every `` ` `` becomes `` \` ``.
fn escape_markdown(text: &str) -> String {
    text.replace('`', "\\`")
}
