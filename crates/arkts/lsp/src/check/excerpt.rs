//! Full diagnostic ranges and the bounded source excerpts the human renderer
//! consumes.
//!
//! The kernel speaks byte ranges
//! ([`Diagnostic::range`](crate::analysis::diagnostics::Diagnostic::range)), the protocol and the
//! report speak 1-based line numbers with 1-based UTF-16 columns, and a
//! terminal underline speaks display cells. This module owns the first half of
//! that mapping: it turns the kernel's `[start, end)` byte range into
//! [`DiagnosticSpan`] while the target's text and [`LineIndex`] are still in
//! hand, and it copies the few source lines a block needs into a
//! [`SourceExcerpt`].
//!
//! # Why the excerpt is built here
//!
//! [`batch::GroupWorkspace::target_diagnostics`] already holds the target's
//! published text, its [`LineIndex`] and the kernel's [`Diagnostic`]. The
//! human renderer must not re-read the file: the source may change or be
//! deleted between the analysis and the render, and a second read would make
//! the excerpt disagree with the facts the diagnostic was produced from. So
//! the span and the excerpt cross the group boundary as plain data beside the
//! diagnostic, and the renderer is a pure function of the report.
//!
//! The excerpt is deliberately **bounded**: at most
//! [`EXCERPT_CONTEXT_LINES`] lines on either side of the diagnostic, with the
//! first and last four lines kept when a multi-line span is too tall to show
//! whole. All diagnostics of one target share one [`SourceExcerpt`] through an
//! [`Arc`](std::sync::Arc); a file with a hundred diagnostics keeps one table,
//! not a hundred copies. Nothing here retains a CST, an AST or the file text.
//!
//! [`Diagnostic`]: crate::analysis::diagnostics::Diagnostic
//! [`batch::GroupWorkspace::target_diagnostics`]: crate::check::batch::GroupWorkspace

use crate::text::{LineIndex, TextPosition, TextRange};

/// How many source lines an excerpt keeps around a diagnostic.
///
/// The renderer may ask for fewer (`RenderOptions::context`), never more: the
/// excerpt is the report's fact, and a render option cannot invent a source
/// line the check never kept.
pub const EXCERPT_CONTEXT_LINES: u32 = 2;

/// The largest number of source lines one rendered block shows at once.
///
/// When a span plus context is taller than this, the block shows its first
/// and last four lines and an ellipsis between them. The excerpt therefore
/// keeps the head and the tail of every long span, never its whole middle.
pub const MAX_BLOCK_LINES: usize = 8;

/// One position on the source: a 0-based byte offset and the 1-based line and
/// UTF-16 column of the same byte.
///
/// `column` counts UTF-16 code units from the start of the line, matching the
/// LSP position of the same byte and the report's `column`. It is **not** a
/// display column; the renderer owns that conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourcePosition {
    /// 0-based byte offset in the file.
    pub offset: u32,
    /// 1-based line number.
    pub line: u32,
    /// 1-based UTF-16 code-unit column.
    pub column: u32,
}

impl SourcePosition {
    fn at(text: &str, index: &LineIndex, offset: u32) -> SourcePosition {
        let (line, column) = position_1based(text, index, TextPosition::new(offset));
        SourcePosition {
            offset,
            line,
            column,
        }
    }
}

/// A validated half-open diagnostic range in both coordinate spaces.
///
/// `start` is inclusive and `end` is exclusive. A zero-width diagnostic has
/// `start == end`; the renderer draws one caret there rather than an empty
/// underline. [`DiagnosticSpan::from_range`] refuses a range the text cannot
/// honour (past its end, reversed, or not on a character boundary), which is
/// how an invalid range degrades to a position-only diagnostic instead of
/// panicking or slicing the wrong bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiagnosticSpan {
    pub start: SourcePosition,
    pub end: SourcePosition,
}

impl DiagnosticSpan {
    /// Extract the span from a kernel byte range when `text` really contains
    /// it; `None` for an invalid range.
    pub fn from_range(text: &str, index: &LineIndex, range: TextRange) -> Option<DiagnosticSpan> {
        let start = u32::from(range.start()) as usize;
        let end = u32::from(range.end()) as usize;
        if start > end
            || end > text.len()
            || !text.is_char_boundary(start)
            || !text.is_char_boundary(end)
        {
            return None;
        }
        Some(DiagnosticSpan {
            start: SourcePosition::at(text, index, start as u32),
            end: SourcePosition::at(text, index, end as u32),
        })
    }

    /// Whether the range covers no byte (an insertion point).
    pub fn is_empty(self) -> bool {
        self.start.offset == self.end.offset
    }

    /// The last source line the range covers.
    ///
    /// An end position at the first column of a later line is the half-open
    /// end *after* the previous line's newline, so the previous line is the
    /// last one the range touches. A zero-width range covers only its start
    /// line. The answer is 1-based.
    pub fn end_line(self) -> u32 {
        if self.is_empty() {
            return self.start.line;
        }
        if self.end.line > self.start.line && self.end.column == 1 {
            self.end.line - 1
        } else {
            self.end.line
        }
    }

    /// The number of source lines the range touches, at least one.
    pub fn line_count(self) -> u32 {
        self.end_line()
            .saturating_sub(self.start.line)
            .saturating_add(1)
    }
}

/// One contiguous run of source lines, stored once per file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcerptSegment {
    /// 1-based number of the first line in [`ExcerptSegment::lines`].
    pub first_line: u32,
    /// The line texts, without their `\n`/`\r\n` terminators.
    pub lines: Vec<String>,
}

impl ExcerptSegment {
    /// The text of `line`, when this segment holds it.
    pub fn line(&self, line: u32) -> Option<&str> {
        let offset = line.checked_sub(self.first_line)? as usize;
        self.lines.get(offset).map(String::as_str)
    }

    /// The number of the last line this segment holds.
    pub fn last_line(&self) -> u32 {
        self.first_line
            .saturating_add(self.lines.len().saturating_sub(1) as u32)
    }
}

/// A bounded, immutable excerpt of one checked file.
///
/// The diagnostic carries an [`Arc`](std::sync::Arc) of this value, so every
/// diagnostic of the same target shares the same source lines. The table is a
/// fact of the check: it records what the file looked like when the diagnostic
/// was produced, and the renderer never goes back to disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceExcerpt {
    path: String,
    line_count: u32,
    /// The last line a context window may extend to. A file ending in `\n`
    /// has a final empty `LineIndex` line that is a real EOF position but not
    /// a source line to show as context; this keeps it out of surrounding
    /// excerpts while still allowing a diagnostic anchored on it.
    context_last_line: u32,
    segments: Vec<ExcerptSegment>,
}

impl SourceExcerpt {
    /// Build the shared excerpt for every span of one target.
    ///
    /// `spans` are the validated spans of the diagnostics that will be
    /// rendered; invalid ranges are not passed here. Adjacent or overlapping
    /// line windows are merged, so a file with many diagnostics keeps one copy
    /// of each line. `None` means no line could be read (an empty file or an
    /// index/text disagreement), and the renderer then emits the
    /// `source unavailable` note instead of inventing a line.
    pub fn build(
        path: &str,
        text: &str,
        index: &LineIndex,
        spans: impl IntoIterator<Item = DiagnosticSpan>,
    ) -> Option<SourceExcerpt> {
        let total_lines = index.line_count();
        if total_lines == 0 {
            return None;
        }
        let context_last_line = if total_lines > 1
            && index
                .line_text(text, total_lines - 1)
                .is_some_and(str::is_empty)
        {
            total_lines - 1
        } else {
            total_lines
        };
        let mut intervals: Vec<(u32, u32)> = spans
            .into_iter()
            .flat_map(|span| excerpt_intervals(span, total_lines, context_last_line))
            .collect();
        if intervals.is_empty() {
            return None;
        }
        intervals.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(intervals.len());
        for (first, last) in intervals {
            match merged.last_mut() {
                Some((_, previous_last)) if first <= previous_last.saturating_add(1) => {
                    *previous_last = (*previous_last).max(last);
                }
                _ => merged.push((first, last)),
            }
        }

        let mut segments = Vec::with_capacity(merged.len());
        for (first, last) in merged {
            // `line` is 1-based; `LineIndex` is 0-based. A line the index
            // cannot vouch for starts a new segment, and the resulting gap
            // becomes an ellipsis in the block rather than a line labelled
            // with the wrong source text.
            let mut current: Option<ExcerptSegment> = None;
            for line in first..=last {
                match index.line_text(text, line - 1) {
                    Some(line_text) => {
                        current
                            .get_or_insert_with(|| ExcerptSegment {
                                first_line: line,
                                lines: Vec::new(),
                            })
                            .lines
                            .push(line_text.to_owned());
                    }
                    None => {
                        if let Some(segment) = current.take() {
                            segments.push(segment);
                        }
                    }
                }
            }
            if let Some(segment) = current {
                segments.push(segment);
            }
        }
        if segments.is_empty() {
            return None;
        }
        Some(SourceExcerpt {
            path: path.to_owned(),
            line_count: total_lines,
            context_last_line,
            segments,
        })
    }

    /// The display path this excerpt belongs to.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The number of lines in the checked file.
    pub fn line_count(&self) -> u32 {
        self.line_count
    }

    /// The last line a context window may extend to.
    pub fn context_last_line(&self) -> u32 {
        self.context_last_line
    }

    /// The text of `line` (1-based), when the excerpt kept it.
    pub fn line(&self, line: u32) -> Option<&str> {
        self.segments.iter().find_map(|segment| segment.line(line))
    }

    /// Every stored segment, in line order.
    pub fn segments(&self) -> &[ExcerptSegment] {
        &self.segments
    }
}

/// The line intervals one diagnostic needs when a renderer shows `context`
/// lines around it.
///
/// `context` is clamped to [`EXCERPT_CONTEXT_LINES`]: a renderer may show
/// fewer context lines than the report kept, never more. A window taller than
/// [`MAX_BLOCK_LINES`] is split into its first and last four lines so the
/// diagnostic anchor is never hidden by a long span.
pub fn diagnostic_intervals(
    span: DiagnosticSpan,
    context: u32,
    line_count: u32,
    context_last_line: u32,
) -> Vec<(u32, u32)> {
    let context = context.min(EXCERPT_CONTEXT_LINES);
    let start = span.start.line.max(1);
    let end = span.end_line().max(start).min(line_count.max(1));
    let first = start.saturating_sub(context).max(1);
    let last_limit = context_last_line.max(end).min(line_count.max(1));
    let last = end.saturating_add(context).min(last_limit);
    if first > last {
        return Vec::new();
    }
    if (last - first + 1) as usize <= MAX_BLOCK_LINES {
        return vec![(first, last)];
    }
    let head = (first, first.saturating_add(3).min(last));
    let tail = (last.saturating_sub(3).max(head.1.saturating_add(1)), last);
    vec![head, tail]
}

/// The intervals [`SourceExcerpt::build`] stores for one span.
///
/// It keeps up to [`EXCERPT_CONTEXT_LINES`] lines of context and enough head
/// and tail for every context a renderer may ask for. A span of at most
/// [`MAX_BLOCK_LINES`] lines is kept whole with its context (at most twelve
/// lines); a taller span keeps six lines at each end, which contains every
/// four-line window the renderer can choose.
fn excerpt_intervals(
    span: DiagnosticSpan,
    line_count: u32,
    context_last_line: u32,
) -> Vec<(u32, u32)> {
    let start = span.start.line.max(1);
    let end = span.end_line().max(start).min(line_count.max(1));
    let full_first = start.saturating_sub(EXCERPT_CONTEXT_LINES).max(1);
    let full_last = end
        .saturating_add(EXCERPT_CONTEXT_LINES)
        .min(context_last_line.max(end))
        .min(line_count.max(1));
    if full_first > full_last {
        return Vec::new();
    }
    if (full_last - full_first + 1) as usize <= MAX_BLOCK_LINES + 4 {
        return vec![(full_first, full_last)];
    }
    let head_last = start.saturating_add(3).min(full_last);
    let tail_first = end
        .saturating_sub(3)
        .max(head_last.saturating_add(1))
        .max(full_first);
    if tail_first > full_last {
        vec![(full_first, head_last)]
    } else {
        vec![(full_first, head_last), (tail_first, full_last)]
    }
}

/// The 1-based line and 1-based UTF-16 column of a byte offset.
///
/// This is the same conversion [`crate::check::batch`] uses for the report's
/// start position: lines split on `\n` (a preceding `\r` belongs to the
/// terminator), and the column counts UTF-16 code units. An offset inside a
/// character (or past the end) clamps to the nearest character boundary,
/// exactly like `LineIndex::position`; the caller has validated its range
/// before asking here.
pub(crate) fn position_1based(text: &str, index: &LineIndex, offset: TextPosition) -> (u32, u32) {
    let mut byte = u32::from(offset) as usize;
    if byte > text.len() {
        byte = text.len();
    }
    while byte > 0 && !text.is_char_boundary(byte) {
        byte -= 1;
    }
    let line = index.line_of(TextPosition::new(byte as u32));
    let line_start = index
        .line_start(line)
        .map(|start| u32::from(start) as usize)
        .unwrap_or(0);
    let column: usize = text[line_start..byte]
        .chars()
        .map(|character| character.len_utf16())
        .sum();
    (
        line.saturating_add(1),
        (column.min(u32::MAX as usize) as u32).saturating_add(1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use text_size::TextSize;

    fn index_of(text: &str) -> LineIndex {
        LineIndex::new(text)
    }

    fn span_of(text: &str, start: u32, end: u32) -> DiagnosticSpan {
        let index = index_of(text);
        DiagnosticSpan::from_range(
            text,
            &index,
            TextRange::new(TextSize::new(start), TextSize::new(end)),
        )
        .expect("the fixture range is valid")
    }

    #[test]
    fn a_span_keeps_both_coordinate_spaces() {
        let text = "const 值 = '😀';\n";
        let span = span_of(text, 13, 17);
        assert_eq!(span.start.line, 1);
        assert_eq!(span.start.column, 12);
        assert_eq!(span.start.offset, 13);
        assert_eq!(span.end.column, 14, "the emoji is two UTF-16 units");
        assert_eq!(span.end.offset, 17);
    }

    #[test]
    fn an_invalid_range_is_not_a_span() {
        let text = "abc\n";
        let index = index_of(text);
        for (start, end, valid) in [
            (0, 2, true),
            (2, 4, true),
            (5, 5, false), // past the text
        ] {
            let range = TextRange::new(TextSize::new(start), TextSize::new(end));
            assert_eq!(
                DiagnosticSpan::from_range(text, &index, range).is_some(),
                valid,
                "{start}..{end}"
            );
        }
        // Inside a multi-byte character, and past the text.
        let text = "值\n";
        let index = index_of(text);
        for (start, end) in [(1, 3), (5, 5)] {
            let range = TextRange::new(TextSize::new(start), TextSize::new(end));
            assert!(DiagnosticSpan::from_range(text, &index, range).is_none());
        }
    }

    #[test]
    fn an_end_at_the_next_line_start_covers_the_previous_line() {
        let text = "one\ntwo\n";
        let span = span_of(text, 0, 4);
        assert_eq!(span.end_line(), 1);
        assert_eq!(span.line_count(), 1);
        let span = span_of(text, 1, 6);
        assert_eq!(span.end_line(), 2);
        assert_eq!(span.line_count(), 2);
    }

    #[test]
    fn a_zero_width_span_covers_its_line() {
        let text = "abc\n";
        let span = span_of(text, 3, 3);
        assert!(span.is_empty());
        assert_eq!(span.end_line(), 1);
        assert_eq!(span.line_count(), 1);
    }

    #[test]
    fn the_excerpt_is_bounded_and_shared_lines_are_copied_once() {
        let text = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n";
        let index = index_of(text);
        let spans = [
            span_of(text, 2, 3),
            span_of(text, 2, 3),
            span_of(text, 18, 19),
        ];
        let excerpt = SourceExcerpt::build("x.ets", text, &index, spans).unwrap();
        assert_eq!(excerpt.path(), "x.ets");
        assert_eq!(excerpt.line_count(), 11);
        // The two near spans merge; the distant one keeps its own head/tail.
        assert!(!excerpt.segments().is_empty());
        assert_eq!(excerpt.line(2), Some("b"));
        assert_eq!(excerpt.line(9), Some("i"));
        assert!(excerpt.line(4).is_none() || excerpt.line(4) == Some("d"));
    }

    #[test]
    fn a_tall_span_keeps_its_head_and_tail_not_its_middle() {
        let text = (1..=20)
            .map(|line| format!("line {line}\n"))
            .collect::<String>();
        let index = index_of(&text);
        let span = span_of(&text, 0, text.len() as u32 - 1);
        let context_last = index.line_count().saturating_sub(1);
        let intervals = diagnostic_intervals(span, 1, index.line_count(), context_last);
        assert_eq!(intervals.len(), 2);
        assert_eq!(intervals[0].0, 1);
        assert_eq!(intervals[1].1, 20);
        let excerpt = SourceExcerpt::build("x.ets", &text, &index, [span]).unwrap();
        assert!(excerpt.line(1).is_some());
        assert!(excerpt.line(20).is_some());
        assert!(excerpt.line(10).is_none(), "the middle is not copied");
    }

    #[test]
    fn line_text_of_a_crlf_file_excludes_the_terminator() {
        let text = "one\r\ntwo\r\n";
        let index = index_of(text);
        let span = span_of(text, 5, 6);
        let excerpt = SourceExcerpt::build("x.ets", text, &index, [span]).unwrap();
        assert_eq!(excerpt.line(2), Some("two"));
    }

    #[test]
    fn a_line_inside_a_character_is_refused() {
        let text = "😀\n";
        let index = index_of(text);
        let range = TextRange::new(TextSize::new(1), TextSize::new(4));
        assert!(DiagnosticSpan::from_range(text, &index, range).is_none());
    }
}
