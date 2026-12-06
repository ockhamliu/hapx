//! `textDocument/formatting` and `textDocument/rangeFormatting`.
//!
//! This module is the protocol edge over the shared formatters:
//!
//! * source (`.ets`/`.d.ets`/`.ts`/`.d.ts`/`.js`) goes to
//!   [`arkts_format`](arkts_format) — the backend, built on the one
//!   lossless CST and the shared document algebra;
//! * `.json`/`.json5` goes to [`hapx_config::format_config`] — the
//!   backend over the same document algebra.
//!
//! A `.jsonc` document is the editor's own JSONC support, not a HarmonyOS
//! configuration document, so the server returns no edits for it;
//! the `hapx fmt` CLI still formats `.jsonc` through the same backend
//! (`docs/commands.md#formatting`).
//!
//! The server owns no formatting rule. It maps [`FormattingOptions`] to the
//! shared backend options, converts byte ranges through the document's
//! [`LineIndex`](crate::text::LineIndex), and validates every edit before
//! returning it.
//!
//! # Snapshot, not disk
//!
//! A request only reads `snapshot.document(uri)` — the editor's open overlay;
//! a URI with no overlay answers no edits. The request runs on the session's
//! task pool, whose snapshot carries the revision and cancellation token: a
//! `didChange` after the snapshot makes the stale guard answer
//! `ContentModified`, and `$/cancelRequest` suppresses the response, so a stale
//! candidate is never published.
//!
//! # Whole file
//!
//! The shared backend formats the snapshot and validates its own candidate
//! (re-parse/fingerprint for source; semantic revalidation for configuration).
//! An unchanged candidate answers `[]`; otherwise one edit replaces the whole
//! document. A malformed, unsupported or over-budget document returns `[]` with
//! a bounded `window/logMessage` notice.
//!
//! # Range
//!
//! The range is expanded to the smallest independently formattable CST node
//! that intersects it, and only edits **inside that node's significant token
//! span** are returned. Source units are declarations/statements/members and
//! object-literal members; configuration units are object members and array
//! items. A selection covering several sibling units gets one edit per unit,
//! never a whole-file replacement disguised as a range edit. Edits are sorted,
//! non-overlapping, expressed in UTF-16 positions and trimmed to their common
//! literal prefix/suffix; the edited text is re-parsed (source: fingerprint;
//! configuration: dialect semantic value) before it is returned.
//!
//! # Formatting options
//!
//! * `tabSize`/`insertSpaces` choose the shared backend's indentation: a
//!   `tabSize` of zero (the absent/incomplete option shape) keeps the corpus
//!   default (two spaces); otherwise the width is clamped to `1..=16` and
//!   `insertSpaces=false` selects tabs.
//! * line width stays the backend default (120 source, 80 configuration) and
//!   is not part of the LSP formatting options.
//! * `trimTrailingWhitespace` is effectively always true: the renderer never
//!   emits trailing whitespace. `insertFinalNewline`/`trimFinalNewlines` are
//!   ignored because both backends preserve the source's final-newline presence
//!   (changing it would change the document image).
//! * No style file is discovered or read.

use arkts_format::{FormatBudget, FormatOptions, IndentStyle, LineEnding};
use hapx_config::{
    ConfigFormatOptions, FormatDialect,
    syntax::{Cst, CstKind, JsonTokenKind},
};
use lsp_types::{
    DocumentFormattingParams, DocumentRangeFormattingParams, FormattingOptions, Position, Range,
    TextEdit,
};

use crate::analysis::snapshot::AnalysisSnapshot;
use crate::features::lsp_projection::to_lsp_range;
use crate::syntax::{GreenElement, GreenNode, SyntaxKind, tree};
use crate::text::{Document, DocumentKind, TextPosition, TextRange, uri_to_path};

/// The bounded answer of one formatting request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FormatOutcome {
    /// Edits to apply, sorted by `range.start` and non-overlapping.
    pub edits: Vec<TextEdit>,
    /// A bounded notice for `window/logMessage`; `None` on success/empty.
    pub notice: Option<String>,
}

impl FormatOutcome {
    fn empty() -> Self {
        Self::default()
    }

    fn notice(message: impl Into<String>) -> Self {
        Self {
            edits: Vec::new(),
            notice: Some(message.into()),
        }
    }

    fn edits(edits: Vec<TextEdit>) -> Self {
        Self {
            edits,
            notice: None,
        }
    }
}

/// Format the editor's snapshot of one document.
#[must_use]
pub fn format_document(
    snapshot: &AnalysisSnapshot,
    params: &DocumentFormattingParams,
) -> FormatOutcome {
    let uri = params.text_document.uri.to_string();
    let Some(document) = snapshot.document(&uri) else {
        return FormatOutcome::empty();
    };
    match super::config::document_kind(&uri) {
        DocumentKind::Source(language) => {
            let config = source_config(snapshot, &uri, language);
            let options = source_options(&params.options);
            match arkts_format::format(document.text(), config, &options, FormatBudget::default()) {
                Ok(rendered) if rendered.text == document.text() => FormatOutcome::empty(),
                Ok(rendered) => FormatOutcome::edits(vec![full_edit(document, &rendered.text)]),
                Err(error) => FormatOutcome::notice(format!("formatting {uri} refused: {error}")),
            }
        }
        DocumentKind::Json | DocumentKind::Json5 => {
            let Some(dialect) = config_dialect(&uri) else {
                return FormatOutcome::empty();
            };
            let options = config_options(&params.options);
            match hapx_config::format_config(document.text(), dialect, &options) {
                Ok(output) if output.text == document.text() => FormatOutcome::empty(),
                Ok(output) => FormatOutcome::edits(vec![full_edit(document, &output.text)]),
                Err(error) => FormatOutcome::notice(format!("formatting {uri} refused: {error}")),
            }
        }
        DocumentKind::Other => FormatOutcome::empty(),
    }
}

/// Format the smallest independently formattable nodes intersecting a range.
#[must_use]
pub fn format_range(
    snapshot: &AnalysisSnapshot,
    params: &DocumentRangeFormattingParams,
) -> FormatOutcome {
    let uri = params.text_document.uri.to_string();
    let Some(document) = snapshot.document(&uri) else {
        return FormatOutcome::empty();
    };
    let text = document.text();
    let start = usize::from(crate::features::caret::offset(document, params.range.start));
    let end = usize::from(crate::features::caret::offset(document, params.range.end));
    if start > end {
        return FormatOutcome::notice(format!(
            "range formatting {uri} refused: the range is inverted"
        ));
    }
    if text.is_empty() {
        return FormatOutcome::empty();
    }

    match super::config::document_kind(&uri) {
        DocumentKind::Source(language) => {
            let config = source_config(snapshot, &uri, language);
            let options = source_options(&params.options);
            let rendered =
                match arkts_format::format(text, config, &options, FormatBudget::default()) {
                    Ok(rendered) => rendered,
                    Err(error) => {
                        return FormatOutcome::notice(format!(
                            "range formatting {uri} refused: {error}"
                        ));
                    }
                };
            if rendered.text == text {
                return FormatOutcome::empty();
            }
            range_source(document, config, &rendered.text, start, end, &uri)
        }
        DocumentKind::Json | DocumentKind::Json5 => {
            let Some(dialect) = config_dialect(&uri) else {
                return FormatOutcome::empty();
            };
            let options = config_options(&params.options);
            let output = match hapx_config::format_config(text, dialect, &options) {
                Ok(output) => output,
                Err(error) => {
                    return FormatOutcome::notice(format!(
                        "range formatting {uri} refused: {error}"
                    ));
                }
            };
            if output.text == text {
                return FormatOutcome::empty();
            }
            range_config(document, dialect, &output.text, start, end, &uri)
        }
        DocumentKind::Other => FormatOutcome::empty(),
    }
}

/// The source backend options for one LSP request.
#[must_use]
pub fn source_options(formatting: &FormattingOptions) -> FormatOptions {
    let mut options = arkts_format::default_options();
    let (style, width) = indentation(formatting, IndentStyle::Spaces, options.indent_width);
    options.indent_style = style;
    options.indent_width = width;
    // Both fields are document-image facts, not style: the source backend
    // takes them from the source and the caller cannot override them here.
    options.line_ending = LineEnding::Lf;
    options.final_newline = true;
    options
}

/// The configuration backend options for one LSP request.
#[must_use]
pub fn config_options(formatting: &FormattingOptions) -> ConfigFormatOptions {
    let mut options = ConfigFormatOptions::deveco();
    let (style, width) = indentation(
        formatting,
        options.format.indent_style,
        options.format.indent_width,
    );
    options.format.indent_style = style;
    options.format.indent_width = width;
    options
}

fn indentation(
    formatting: &FormattingOptions,
    default_style: IndentStyle,
    default_width: usize,
) -> (IndentStyle, usize) {
    if formatting.tab_size == 0 {
        return (default_style, default_width);
    }
    let width = usize::try_from(formatting.tab_size)
        .unwrap_or(default_width)
        .clamp(1, 16);
    let style = if formatting.insert_spaces {
        IndentStyle::Spaces
    } else {
        IndentStyle::Tabs
    };
    (style, width)
}

fn source_config(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    language: crate::text::LanguageKind,
) -> crate::syntax::ParseConfig {
    snapshot
        .parse_config_for_uri(uri)
        .unwrap_or_else(|| crate::base_db::parse_config_for(language, None))
}

fn config_dialect(uri: &str) -> Option<FormatDialect> {
    uri_to_path(uri)
        .as_deref()
        .and_then(FormatDialect::from_path)
        .or_else(|| match crate::features::config::document_kind(uri) {
            DocumentKind::Json => Some(FormatDialect::Json),
            DocumentKind::Json5 => Some(FormatDialect::Json5),
            DocumentKind::Source(_) | DocumentKind::Other => None,
        })
}

fn full_edit(document: &Document, candidate: &str) -> TextEdit {
    let end = position(document, document.text().len());
    TextEdit {
        range: Range {
            start: Position {
                line: 0,
                character: 0,
            },
            end,
        },
        new_text: candidate.to_owned(),
    }
}

fn position(document: &Document, offset: usize) -> Position {
    let at = TextPosition::new(u32_offset(offset));
    to_lsp_range(document, TextRange::new(at, at)).start
}

fn u32_offset(offset: usize) -> u32 {
    u32::try_from(offset).unwrap_or(u32::MAX)
}

/// One candidate edit in byte coordinates, before projection to UTF-16.
struct PendingEdit {
    start: usize,
    end: usize,
    new_text: String,
}

impl PendingEdit {
    fn to_text_edit(&self, document: &Document) -> TextEdit {
        TextEdit {
            range: Range {
                start: position(document, self.start),
                end: position(document, self.end),
            },
            new_text: self.new_text.clone(),
        }
    }
}

// --------------------------------------------------------------- source range

fn range_source(
    document: &Document,
    config: crate::syntax::ParseConfig,
    candidate: &str,
    start: usize,
    end: usize,
    uri: &str,
) -> FormatOutcome {
    let original = crate::syntax::parse_with_config(document.text(), config);
    if !original.errors.is_empty() {
        return FormatOutcome::notice(format!(
            "range formatting {uri} refused: the source does not parse cleanly"
        ));
    }
    let candidate_parsed = crate::syntax::parse_with_config(candidate, config);
    if !candidate_parsed.errors.is_empty() {
        return FormatOutcome::notice(format!(
            "range formatting {uri} refused: the formatted candidate does not parse"
        ));
    }
    let original_tokens = source_token_spans(&original.green);
    let candidate_tokens = source_token_spans(&candidate_parsed.green);
    if original_tokens.len() != candidate_tokens.len() {
        return FormatOutcome::notice(format!(
            "range formatting {uri} refused: the candidate changed the significant token count"
        ));
    }
    let (units, roots) = source_units(&original.green);
    let selected = select_units(&units, &roots, start, end);
    let mut pending = Vec::new();
    for index in selected {
        let Some((first, last)) = token_bounds(&units[index], &original_tokens) else {
            continue;
        };
        let original_span = (original_tokens[first].start, original_tokens[last].end);
        let candidate_span = (candidate_tokens[first].start, candidate_tokens[last].end);
        if let Some(edit) = minimal_edit(document.text(), candidate, original_span, candidate_span)
        {
            pending.push(edit);
        }
    }
    finish_range_edits(document, config, pending, uri)
}

// ------------------------------------------------------- configuration range

fn range_config(
    document: &Document,
    dialect: FormatDialect,
    candidate: &str,
    start: usize,
    end: usize,
    uri: &str,
) -> FormatOutcome {
    let original = Cst::parse(document.text());
    if !original.errors().is_empty() || original.is_degraded() {
        return FormatOutcome::notice(format!(
            "range formatting {uri} refused: the configuration CST is not clean"
        ));
    }
    let candidate_cst = Cst::parse(candidate);
    if !candidate_cst.errors().is_empty() || candidate_cst.is_degraded() {
        return FormatOutcome::notice(format!(
            "range formatting {uri} refused: the formatted configuration CST is not clean"
        ));
    }
    let original_tokens = config_token_spans(&original);
    let candidate_tokens = config_token_spans(&candidate_cst);
    if original_tokens.len() != candidate_tokens.len() {
        return FormatOutcome::notice(format!(
            "range formatting {uri} refused: the candidate changed the significant token count"
        ));
    }
    let (units, roots) = config_units(&original);
    let selected = select_units(&units, &roots, start, end);
    let mut pending = Vec::new();
    for index in selected {
        let Some((first, last)) = token_bounds(&units[index], &original_tokens) else {
            continue;
        };
        let original_span = (original_tokens[first].start, original_tokens[last].end);
        let candidate_span = (candidate_tokens[first].start, candidate_tokens[last].end);
        if let Some(edit) = minimal_edit(document.text(), candidate, original_span, candidate_span)
        {
            pending.push(edit);
        }
    }
    finish_config_range(document, dialect, pending, uri)
}

// ------------------------------------------------------------ shared helpers

#[derive(Clone, Copy)]
struct Span {
    start: usize,
    end: usize,
}

struct Unit {
    start: usize,
    end: usize,
    children: Vec<usize>,
}

fn source_token_spans(tree: &GreenNode) -> Vec<Span> {
    tree::tokens_with_ranges(tree, TextPosition::new(0))
        .into_iter()
        .filter(|(token, _)| token.kind() != SyntaxKind::Whitespace)
        .map(|(_, range)| Span {
            start: usize::from(range.start()),
            end: usize::from(range.end()),
        })
        .collect()
}

fn config_token_spans(cst: &Cst) -> Vec<Span> {
    cst.tokens()
        .iter()
        .filter(|token| token.kind != JsonTokenKind::Whitespace)
        .map(|token| Span {
            start: usize::from(token.range.start()),
            end: usize::from(token.range.end()),
        })
        .collect()
}

fn token_bounds(unit: &Unit, tokens: &[Span]) -> Option<(usize, usize)> {
    let first = tokens.partition_point(|token| token.end <= unit.start);
    if first >= tokens.len() || tokens[first].start >= unit.end {
        return None;
    }
    let after = tokens.partition_point(|token| token.start < unit.end);
    if after == 0 {
        return None;
    }
    let last = after - 1;
    (first <= last).then_some((first, last))
}

fn minimal_edit(
    original_text: &str,
    candidate_text: &str,
    original_span: (usize, usize),
    candidate_span: (usize, usize),
) -> Option<PendingEdit> {
    let original = original_text.get(original_span.0..original_span.1)?;
    let candidate = candidate_text.get(candidate_span.0..candidate_span.1)?;
    if original == candidate {
        return None;
    }
    let mut prefix = 0usize;
    let limit = original.len().min(candidate.len());
    while prefix < limit && original.as_bytes()[prefix] == candidate.as_bytes()[prefix] {
        prefix += 1;
    }
    while prefix > 0 && (!original.is_char_boundary(prefix) || !candidate.is_char_boundary(prefix))
    {
        prefix -= 1;
    }
    let mut suffix = 0usize;
    while suffix < limit - prefix
        && original.as_bytes()[original.len() - 1 - suffix]
            == candidate.as_bytes()[candidate.len() - 1 - suffix]
    {
        suffix += 1;
    }
    while suffix > 0
        && (!original.is_char_boundary(original.len() - suffix)
            || !candidate.is_char_boundary(candidate.len() - suffix))
    {
        suffix -= 1;
    }
    Some(PendingEdit {
        start: original_span.0 + prefix,
        end: original_span.1 - suffix,
        new_text: candidate[prefix..candidate.len() - suffix].to_owned(),
    })
}

fn validate_pending(text: &str, pending: &[PendingEdit]) -> Result<(), String> {
    let mut previous_end = 0usize;
    for edit in pending {
        if edit.start > edit.end {
            return Err("an edit range is inverted".to_owned());
        }
        if edit.end > text.len() {
            return Err("an edit range is past the document".to_owned());
        }
        if !text.is_char_boundary(edit.start) || !text.is_char_boundary(edit.end) {
            return Err("an edit range splits a UTF-8 character".to_owned());
        }
        if edit.start < previous_end {
            return Err("range edits overlap".to_owned());
        }
        previous_end = edit.end;
    }
    Ok(())
}

fn apply_pending(text: &str, pending: &[PendingEdit]) -> Option<String> {
    let mut edited = text.to_owned();
    for edit in pending.iter().rev() {
        if edit.start > edit.end || edit.end > edited.len() {
            return None;
        }
        edited.replace_range(edit.start..edit.end, &edit.new_text);
    }
    Some(edited)
}

fn finish_range_edits(
    document: &Document,
    config: crate::syntax::ParseConfig,
    mut pending: Vec<PendingEdit>,
    uri: &str,
) -> FormatOutcome {
    pending.sort_by_key(|edit| (edit.start, edit.end));
    if let Err(reason) = validate_pending(document.text(), &pending) {
        return FormatOutcome::notice(format!("range formatting {uri} refused: {reason}"));
    }
    let Some(edited) = apply_pending(document.text(), &pending) else {
        return FormatOutcome::notice(format!(
            "range formatting {uri} refused: the edits could not be applied"
        ));
    };
    let Ok(original_document) = arkts_format::ArktsDocument::parse(document.text(), config) else {
        return FormatOutcome::notice(format!(
            "range formatting {uri} refused: the original source no longer parses"
        ));
    };
    let Ok(edited_document) = arkts_format::ArktsDocument::parse(&edited, config) else {
        return FormatOutcome::notice(format!(
            "range formatting {uri} refused: the edited source does not parse"
        ));
    };
    if original_document.fingerprint() != edited_document.fingerprint() {
        return FormatOutcome::notice(format!(
            "range formatting {uri} refused: the edits changed significant source tokens"
        ));
    }
    FormatOutcome::edits(
        pending
            .iter()
            .map(|edit| edit.to_text_edit(document))
            .collect(),
    )
}

fn finish_config_range(
    document: &Document,
    dialect: FormatDialect,
    mut pending: Vec<PendingEdit>,
    uri: &str,
) -> FormatOutcome {
    pending.sort_by_key(|edit| (edit.start, edit.end));
    if let Err(reason) = validate_pending(document.text(), &pending) {
        return FormatOutcome::notice(format!("range formatting {uri} refused: {reason}"));
    }
    let Some(edited) = apply_pending(document.text(), &pending) else {
        return FormatOutcome::notice(format!(
            "range formatting {uri} refused: the edits could not be applied"
        ));
    };
    let edited_cst = Cst::parse(&edited);
    if !edited_cst.errors().is_empty() || edited_cst.is_degraded() {
        return FormatOutcome::notice(format!(
            "range formatting {uri} refused: the edited configuration CST is not clean"
        ));
    }
    let original_value = match dialect.semantic_value(document.text()) {
        Ok(value) => value,
        Err(error) => {
            return FormatOutcome::notice(format!(
                "range formatting {uri} refused: the original configuration is invalid: {error}"
            ));
        }
    };
    let edited_value = match dialect.semantic_value(&edited) {
        Ok(value) => value,
        Err(error) => {
            return FormatOutcome::notice(format!(
                "range formatting {uri} refused: the edited configuration is invalid: {error}"
            ));
        }
    };
    if original_value != edited_value {
        return FormatOutcome::notice(format!(
            "range formatting {uri} refused: the edits changed the configuration value"
        ));
    }
    FormatOutcome::edits(
        pending
            .iter()
            .map(|edit| edit.to_text_edit(document))
            .collect(),
    )
}

fn select_units(units: &[Unit], roots: &[usize], start: usize, end: usize) -> Vec<usize> {
    let mut selected = Vec::new();
    for root in roots {
        visit_unit(units, *root, start, end, &mut selected);
    }
    selected
}

fn visit_unit(units: &[Unit], index: usize, start: usize, end: usize, selected: &mut Vec<usize>) {
    if !intersects(units[index].start, units[index].end, start, end) {
        return;
    }
    // A selection that covers the whole unit expands to that unit: this is
    // what makes a whole-file range format each top-level declaration (rather
    // than only the statements nested inside it) while still returning
    // per-node edits instead of one fake full-document replacement.
    if start < end && start <= units[index].start && end >= units[index].end {
        selected.push(index);
        return;
    }
    let mut visited_child = false;
    for child in &units[index].children {
        if intersects(units[*child].start, units[*child].end, start, end) {
            visited_child = true;
            visit_unit(units, *child, start, end, selected);
        }
    }
    if !visited_child {
        selected.push(index);
    }
}

fn intersects(unit_start: usize, unit_end: usize, start: usize, end: usize) -> bool {
    if start == end {
        unit_start <= start && start <= unit_end
    } else {
        unit_start < end && unit_end > start
    }
}

fn build_units(mut ranges: Vec<(usize, usize)>) -> (Vec<Unit>, Vec<usize>) {
    ranges.sort_by_key(|(start, end)| (*start, std::cmp::Reverse(*end)));
    ranges.dedup();
    let mut units: Vec<Unit> = ranges
        .into_iter()
        .map(|(start, end)| Unit {
            start,
            end,
            children: Vec::new(),
        })
        .collect();
    let mut roots = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    for index in 0..units.len() {
        while let Some(&top) = stack.last() {
            if units[top].end <= units[index].start {
                stack.pop();
            } else {
                break;
            }
        }
        if let Some(&parent) = stack.last() {
            units[parent].children.push(index);
        } else {
            roots.push(index);
        }
        stack.push(index);
    }
    (units, roots)
}

// ------------------------------------------------------------ source units

fn source_units(root: &GreenNode) -> (Vec<Unit>, Vec<usize>) {
    let mut ranges = Vec::new();
    let mut stack = vec![(root.clone(), 0usize)];
    while let Some((node, start)) = stack.pop() {
        let children = tree::children_with_ranges(&node, TextPosition::new(u32_offset(start)));
        for (child_start, child_end) in source_child_units(node.kind(), &children) {
            if child_end > child_start {
                ranges.push((child_start, child_end));
            }
        }
        for (child, range) in &children {
            if let GreenElement::Node(node) = child {
                stack.push((node.clone(), usize::from(range.start())));
            }
        }
    }
    build_units(ranges)
}

fn source_child_units(
    parent: SyntaxKind,
    children: &[(GreenElement<'_>, crate::text::TextRange)],
) -> Vec<(usize, usize)> {
    let node_ranges: Vec<(usize, usize)> = children
        .iter()
        .filter_map(|(child, range)| match child {
            GreenElement::Node(_) => Some((usize::from(range.start()), usize::from(range.end()))),
            GreenElement::Token(_) => None,
        })
        .collect();

    match parent {
        SyntaxKind::SourceFile
        | SyntaxKind::BlockStatement
        | SyntaxKind::ObjectExpression
        | SyntaxKind::ArrayExpression
        | SyntaxKind::TypeLiteral
        | SyntaxKind::EnumDeclaration
        | SyntaxKind::SwitchStatement => node_ranges,
        SyntaxKind::FunctionDeclaration
        | SyntaxKind::FunctionExpression
        | SyntaxKind::ClassDeclaration
        | SyntaxKind::ClassExpression
        | SyntaxKind::StructDeclaration
        | SyntaxKind::InterfaceDeclaration
        | SyntaxKind::AnnotationDeclaration
        | SyntaxKind::NamespaceDeclaration => brace_body(children, &node_ranges),
        SyntaxKind::SwitchCase => colon_body(children, &node_ranges),
        _ => Vec::new(),
    }
}

fn brace_body(
    children: &[(GreenElement<'_>, crate::text::TextRange)],
    nodes: &[(usize, usize)],
) -> Vec<(usize, usize)> {
    let open = children.iter().find_map(|(child, range)| match child {
        GreenElement::Token(token) if token.text() == "{" => Some(usize::from(range.end())),
        _ => None,
    });
    let close = children
        .iter()
        .rev()
        .find_map(|(child, range)| match child {
            GreenElement::Token(token) if token.text() == "}" => Some(usize::from(range.start())),
            _ => None,
        });
    let (Some(open), Some(close)) = (open, close) else {
        return Vec::new();
    };
    nodes
        .iter()
        .copied()
        .filter(|(start, end)| *start >= open && *end <= close)
        .collect()
}

fn colon_body(
    children: &[(GreenElement<'_>, crate::text::TextRange)],
    nodes: &[(usize, usize)],
) -> Vec<(usize, usize)> {
    let Some(colon) = children.iter().find_map(|(child, range)| match child {
        GreenElement::Token(token) if token.text() == ":" => Some(usize::from(range.end())),
        _ => None,
    }) else {
        return Vec::new();
    };
    nodes
        .iter()
        .copied()
        .filter(|(start, _)| *start >= colon)
        .collect()
}

// ------------------------------------------------------ configuration units

fn config_units(cst: &Cst) -> (Vec<Unit>, Vec<usize>) {
    let mut ranges = Vec::new();
    let mut stack = vec![cst.root()];
    while let Some(node) = stack.pop() {
        match cst.node(node).kind {
            CstKind::Root => {
                if let Some(value) = cst.root_value() {
                    stack.push(value);
                }
            }
            CstKind::Object => {
                for member in cst.object_members(node) {
                    push_config_range(cst, member, &mut ranges);
                    stack.push(member);
                }
            }
            CstKind::Array => {
                for item in cst.array_items(node) {
                    push_config_range(cst, item, &mut ranges);
                    stack.push(item);
                }
            }
            CstKind::Member => {
                if let Some(value) = cst.member_value(node) {
                    stack.push(value);
                }
            }
            CstKind::String | CstKind::Number | CstKind::Literal | CstKind::Error => {}
        }
    }
    build_units(ranges)
}

fn push_config_range(
    cst: &Cst,
    node: hapx_config::syntax::NodeId,
    ranges: &mut Vec<(usize, usize)>,
) {
    let range = cst.node_range(node);
    ranges.push((usize::from(range.start()), usize::from(range.end())));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsp_indentation_follows_tab_size_and_insert_spaces() {
        let default = FormattingOptions::default();
        assert_eq!(
            source_options(&default).indent_width,
            2,
            "an absent tabSize keeps the corpus default"
        );
        let spaces = FormattingOptions {
            tab_size: 4,
            insert_spaces: true,
            ..FormattingOptions::default()
        };
        assert_eq!(source_options(&spaces).indent_width, 4);
        assert_eq!(source_options(&spaces).indent_style, IndentStyle::Spaces);
        let tabs = FormattingOptions {
            tab_size: 4,
            insert_spaces: false,
            ..FormattingOptions::default()
        };
        assert_eq!(source_options(&tabs).indent_style, IndentStyle::Tabs);
        assert_eq!(
            source_options(&FormattingOptions {
                tab_size: 100,
                insert_spaces: true,
                ..FormattingOptions::default()
            })
            .indent_width,
            16,
            "a hostile tab size is clamped"
        );
    }

    #[test]
    fn config_options_use_the_same_indentation_rule() {
        let spaces = FormattingOptions {
            tab_size: 4,
            insert_spaces: true,
            ..FormattingOptions::default()
        };
        assert_eq!(config_options(&spaces).format.indent_width, 4);
    }
}
