//! Rendering: the stable text formats (`human`, `short`, `json`) and the
//! machine formats built beside them (`sarif`).
//!
//! Every renderer is a pure function of a [`CheckReport`]. There is no clock,
//! no absolute path the user did not type, and no map iteration: the same disk
//! state renders byte-identical bytes on every run (design §17 M1: `重复运行
//! 产生完全相同的诊断顺序和内容`).
//!
//! | Format | Line | Consumer |
//! | --- | --- | --- |
//! | [`Format::Human`] | the Cargo/rustc-style block below | a terminal, a log |
//! | [`Format::Short`] | `path:line:column` | an editor jump list, `xargs` |
//! | [`Format::Json`] | the documented `arkts-check/1` document | CI, a report tool |
//! | [`Format::Sarif`] | the SARIF 2.1.0 log ([`crate::check::sarif`]) | a code-scanning platform |
//!
//! `line` and `column` are **1-based**, and `column` counts **UTF-16 code
//! units** ([`crate::check`] module docs). `[rule]` is the stable
//! machine-readable rule id: an ArkTS numeric code (`1109`, `2304`, ...) or a
//! configuration rule such as `config.json5-syntax`.
//!
//! ## The human block
//!
//! `human` is one English Cargo/rustc-style block per diagnostic:
//!
//! ```text
//! error[1109]: Expression expected.
//!  --> entry/src/main/ets/pages/Index.ets:1:24
//!   |
//! 1 | const broken: number = ;
//!   |                        ^
//!   |
//! ```
//!
//! The block is a pure function of a [`DiagnosticBlock`] and
//! [`RenderOptions`]: the title uses the report's severity spelling and stable
//! rule id, the location is the same 1-based line and UTF-16 column as `short`
//! and JSON, the gutter carries the source line numbers, and the underline is
//! the exact diagnostic range. Location parts are facts, not defaults: a block
//! without a path or without a positive line/column omits exactly those parts
//! (and the note names the omission) instead of printing `:0:0`. A span is shown from the bytes and UTF-16
//! positions captured with the diagnostic; the renderer never re-reads the
//! file, so the excerpt survives a source edit or deletion after the check.
//!
//! Three coordinate spaces meet here and are deliberately not conflated:
//!
//! * **Protocol/report coordinates stay UTF-16.** They are never converted to
//!   display columns for a cursor or a JSON field.
//! * **Excerpt lookup uses source lines and byte ranges.** The line text is a
//!   copy of what the check saw; the range is half-open and may be zero-width.
//! * **Underlines use display cells.** CJK and emoji are two cells, combining
//!   marks and a BOM are zero, a tab expands to the next fixed stop, and a
//!   control character (including ESC) is shown as its `\u{...}` text. The
//!   source's reported column does not change when a tab expands.
//!
//! The line budget is bounded: at most
//! [`MAX_BLOCK_LINES`](crate::check::excerpt::MAX_BLOCK_LINES) source lines per
//! block, an ellipsis marks a gap, and a line wider than `RenderOptions::width`
//! is clipped around the diagnostic span with `...` on either side. The title
//! and location are never clipped, so a narrow terminal cannot hide the
//! anchor. A missing or invalid range degrades to the reported start position
//! with an English note; it never panics, never invents a source line and never
//! turns a failed check into a success.
//!
//! Colour is data: `RenderOptions::color` is resolved by the caller from the
//! stream it will actually write (`--color auto|always|never` plus stdout's
//! terminal state) and this module never probes a terminal. Error is red,
//! warning yellow, information cyan, hint magenta, path/arrow/line numbers
//! blue; with colour off every arrow, gutter, number and caret remains. The
//! machine formats (`short`, `json`, `sarif`) ignore [`RenderOptions`] and
//! never carry ANSI or an excerpt.
//!
//! ## The JSON document
//!
//! ```json
//! {
//!   "schema": "arkts-check/1",
//!   "profile": "syntax",
//!   "targets": 2,
//!   "checked": 2,
//!   "truncated": false,
//!   "loadFailures": 0,
//!   "unreadable": [],
//!   "apiGate": "not-required",
//!   "watcherDegraded": false,
//!   "cancelled": false,
//!   "projectIssues": [],
//!   "diagnostics": [
//!     {
//!       "path": "entry/src/main/ets/pages/Index.ets",
//!       "line": 1,
//!       "column": 24,
//!       "offset": 23,
//!       "severity": "error",
//!       "code": 1109,
//!       "message": "Expression expected."
//!     }
//!   ]
//! }
//! ```
//!
//! The block above is the unmodified stdout of `hapx check --json` on a project
//! with two source files and one syntax error: field set, values and order are
//! exactly what the renderer emits for that run. A change to [`JsonReport`]
//! that this block does not follow is therefore drift, not a stylistic
//! difference. `watcherDegraded` is a resident
//! field — the watched-file policy had degraded, so the report is not a
//! whole-project claim — and always appears between `apiGate` and `cancelled`.
//! `internalFailure` is the one **conditional** field: it appears between
//! `cancelled` and `projectIssues` only on a run that hit an internal shortfall
//! (a worker thread the process could not start), and is omitted otherwise, so
//! a document from a run that never hit it is byte-identical to the schema
//! before the field existed.
//!
//! Field order is the document order above (serde preserves it), `path` is
//! project-root relative with `/` separators, `severity` is one of `error`,
//! `warning`, `information`, `hint`, and `offset` is the 0-based byte offset of
//! the diagnostic start. `apiGate` is the completeness term of
//! [`ApiGate`](crate::check::ApiGate) — `"applied"`, `"not-required"`,
//! `"unavailable"` or `"unknown-level"`, the last of which makes the run
//! incomplete. It is always present, because it is part of what the report
//! claims (or does not claim) about the project. `cancelled` is the same kind
//! of term for [`CheckReport::cancelled`]: a cancelled run's shortfall is a
//! reason the document is printed and a reason the exit code is `3`.
//!
//! **When `json` prints nothing.** A complete run with no diagnostics renders
//! an empty string in every format, so all four formats share one "nothing to
//! report" contract (empty stdout, exit 0). The JSON document is therefore
//! printed exactly when there is something to report: at least one diagnostic,
//! or a run that is **not complete** (truncated, unreadable targets, load
//! failures, cancelled). An incomplete run with zero diagnostics still prints
//! its document — the checker is never silently clean. The project's soft
//! issues (`projectIssues`) travel with the document when it is printed and are
//! always repeated on stderr, so they are not a reason to print one.
//! `sarif` follows the same rule ([`crate::check::sarif`]).

use std::borrow::Cow;

use serde::Serialize;
use unicode_width::UnicodeWidthChar;

use crate::analysis::check::CheckProfile;
use crate::analysis::diagnostics::Severity;
use crate::check::excerpt::{
    DiagnosticSpan, EXCERPT_CONTEXT_LINES, SourceExcerpt, diagnostic_intervals,
};
use crate::check::session::{ApiGate, CheckDiagnostic, CheckReport};

/// The output formats the checker renders.
///
/// `clap::ValueEnum` lets the binary take a `--format` value of this type
/// directly (audit §7.1), so the format list lives here and nowhere else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    /// One Cargo/rustc-style block with source excerpt, range and optional colour.
    Human,
    /// `path:line:column`.
    Short,
    /// The `arkts-check/1` JSON document.
    Json,
    /// The SARIF 2.1.0 log a code-scanning platform uploads.
    Sarif,
}

impl Format {
    /// The CLI spelling of this format.
    pub fn as_str(self) -> &'static str {
        match self {
            Format::Human => "human",
            Format::Short => "short",
            Format::Json => "json",
            Format::Sarif => "sarif",
        }
    }
}

/// The JSON schema identifier every document carries.
pub const JSON_SCHEMA: &str = "arkts-check/1";

/// The pure options one human rendering needs.
///
/// The renderer never probes a terminal: the caller (the CLI, the standalone
/// checker, or 's stream preview) decides `color` from the stream it is
/// actually about to write and passes the resolved value here. `width` is the
/// display-cell budget for a source line, `tab_width` is the fixed tab stop,
/// and `context` is how many surrounding source lines to show (capped by the
/// excerpt the report kept).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderOptions {
    /// Emit ANSI SGR escapes. When `false`, the block keeps every arrow,
    /// gutter, line number and caret but contains no escape byte.
    pub color: bool,
    /// The display-cell budget one source line may use. Long lines are clipped
    /// around the diagnostic and marked with `...`; the title and location are
    /// never clipped, so a narrow terminal cannot hide the anchor.
    pub width: usize,
    /// The fixed tab stop used to expand `\t` in the displayed source line.
    /// The reported line and UTF-16 column are not changed by expansion.
    pub tab_width: usize,
    /// How many source lines to show around the diagnostic. The report keeps at
    /// most [`EXCERPT_CONTEXT_LINES`] on each side; a larger request is capped.
    pub context: u32,
}

impl Default for RenderOptions {
    fn default() -> RenderOptions {
        RenderOptions {
            color: false,
            width: 100,
            tab_width: 4,
            context: 1,
        }
    }
}

impl RenderOptions {
    /// The default geometry with the caller's colour decision.
    pub fn colored(color: bool) -> RenderOptions {
        RenderOptions {
            color,
            ..RenderOptions::default()
        }
    }
}

/// One diagnostic as the shared block formatter sees it.
///
/// This is deliberately a borrowed view rather than a report type: `hapx
/// check`, `hapx lint`, `arkts_check` and 's stream preview all render the
/// same block from different fact owners without copying a template. `span` and
/// `excerpt` come from the check-time facts ([`crate::check::CheckDiagnostic`]);
/// a consumer that has no source keeps them `None` and gets the documented
/// position-only fallback.
///
/// `severity` and `rule` may be empty when the producer's report did not carry
/// one (the Code Linter report is the named case): the title then carries only
/// the facts that exist — `rule: message`, `severity: message`, or the message
/// alone — and the underline makes no severity-colour claim. Nothing is
/// invented to fill the gap.
#[derive(Debug, Clone)]
pub struct DiagnosticBlock<'a> {
    /// `error`, `warning`, `information` or `hint` (the report's spelling).
    pub severity: &'a str,
    /// The stable machine-readable rule id: an ArkTS numeric code (`1109`),
    /// or a configuration rule such as `config.json5-syntax`.
    pub rule: Cow<'a, str>,
    /// The diagnostic message, exactly as the rule produced it.
    pub message: &'a str,
    /// Project-relative display path; empty when the producer reported none.
    pub path: &'a str,
    /// 1-based line of the start position; `0` means the producer reported no
    /// position, and the anchor then omits the line/column rather than printing
    /// a fake `0`.
    pub line: u32,
    /// 1-based UTF-16 column of the start position; `0` means it was not
    /// reported.
    pub column: u32,
    /// The validated range, when the check could express one.
    pub span: Option<&'a DiagnosticSpan>,
    /// The shared source excerpt, when the check kept one.
    pub excerpt: Option<&'a SourceExcerpt>,
    /// An optional real sub-label to place after the underline. The check
    /// leaves it `None` rather than inventing a suggestion; may pass a
    /// genuine one.
    pub label: Option<&'a str>,
}

impl<'a> DiagnosticBlock<'a> {
    /// The block of one check diagnostic, sharing its captured range and
    /// excerpt without copying either.
    ///
    /// This is the adapter 's stream preview uses: obtain a
    /// [`CheckDiagnostic`], build this view and call [`render_diagnostic`]
    /// with the options resolved from the stream the preview writes.
    pub fn from_check(diagnostic: &'a CheckDiagnostic) -> DiagnosticBlock<'a> {
        DiagnosticBlock {
            severity: severity_name(diagnostic.severity),
            rule: Cow::Owned(diagnostic.code_number().to_string()),
            message: &diagnostic.message,
            path: &diagnostic.path,
            line: diagnostic.line,
            column: diagnostic.column,
            span: diagnostic.span.as_ref(),
            excerpt: diagnostic.excerpt.as_deref(),
            label: None,
        }
    }
}

/// Render the report in `format` with the default, colourless options.
///
/// The default has no colour because this entry point cannot know which
/// stream the caller will write to. A caller that resolved colour from its
/// actual stream uses [`render_with_options`].
pub fn render(report: &CheckReport, format: Format) -> String {
    render_with_options(report, format, &RenderOptions::default())
}

/// Render the report in `format` with explicit human-rendering options.
///
/// `Short`, `Json` and `Sarif` ignore the options: they are machine formats
/// and never carry ANSI or source excerpts.
pub fn render_with_options(
    report: &CheckReport,
    format: Format,
    options: &RenderOptions,
) -> String {
    match format {
        Format::Human => render_human(report, options),
        Format::Short => render_short(report),
        Format::Json => render_json(report),
        Format::Sarif => crate::check::sarif::render_sarif(report),
    }
}

fn render_human(report: &CheckReport, options: &RenderOptions) -> String {
    render_blocks(
        report.diagnostics().iter().map(DiagnosticBlock::from_check),
        options,
    )
}

/// Render one block per diagnostic, separated by one blank line.
///
/// This is the single diagnostic-block formatter the CLI, `arkts_check` and
/// 's stream preview reuse. It is a pure function of the blocks and the
/// options: no clock, no filesystem, no terminal query.
pub fn render_blocks<'a>(
    blocks: impl IntoIterator<Item = DiagnosticBlock<'a>>,
    options: &RenderOptions,
) -> String {
    let mut out = String::new();
    for (index, block) in blocks.into_iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        out.push_str(&render_diagnostic(&block, options));
    }
    out
}

/// Render the heading shared by diagnostics and messages without source locations.
pub fn render_diagnostic_title(severity: &str, rule: &str, message: &str, color: bool) -> String {
    let title = match (severity.is_empty(), rule.is_empty()) {
        (false, false) => format!(
            "{}[{}]: {}",
            sanitize(severity),
            sanitize(rule),
            sanitize(message)
        ),
        (false, true) => format!("{}: {}", sanitize(severity), sanitize(message)),
        (true, false) => format!("{}: {}", sanitize(rule), sanitize(message)),
        (true, true) => sanitize(message),
    };
    Painter::new(color).title(severity, &title)
}

/// Render one Cargo/rustc-style diagnostic block.
///
/// ```text
/// error[1109]: Expression expected.
///  --> entry/src/main/ets/pages/Index.ets:1:24
///   |
/// 1 | const broken: number = ;
///   |                        ^
///   |
/// ```
///
/// The block is one anchor, one bounded excerpt, one exact range and an
/// optional real note. A missing or invalid range falls back to the reported
/// start position with an English note; it never panics, never invents source
/// and never turns a failed check into a success.
pub fn render_diagnostic(block: &DiagnosticBlock<'_>, options: &RenderOptions) -> String {
    let painter = Painter::new(options.color);
    let mut out = String::new();
    out.push_str(&render_diagnostic_title(
        block.severity,
        &block.rule,
        block.message,
        options.color,
    ));
    out.push('\n');

    // The gutter is as wide as the largest line the block actually paints,
    // including the trailing context. Using only the span's last line made a
    // `10 |` (or `100 |`) context line shift the bar one column past the
    // `9 |`/`99 |` lines and the closing gutter.
    let last_displayed = match (block.span, block.excerpt) {
        (Some(span), Some(excerpt)) => {
            let context = options.context.min(EXCERPT_CONTEXT_LINES);
            let end = span.end_line();
            end.saturating_add(context)
                .min(excerpt.context_last_line().max(end))
                .max(block.line)
        }
        _ => block.line,
    };
    let gutter = digits(last_displayed).max(1);
    // A producer may know a diagnostic without knowing its file or its
    // position (a degraded Code Linter row). A zero line/column is not a
    // 1-based position, so it is never printed as one: the anchor carries the
    // location parts that exist and the note names the ones that do not.
    let has_path = !block.path.is_empty();
    let has_position = block.line > 0 && block.column > 0;
    let location = match (has_path, has_position) {
        (true, true) => Some(sanitize(&format!(
            "{}:{}:{}",
            block.path, block.line, block.column
        ))),
        (true, false) => Some(sanitize(block.path)),
        (false, true) => Some(format!("{}:{}", block.line, block.column)),
        (false, false) => None,
    };
    if let Some(location) = location {
        out.push_str(&painter.blue(&format!("{}--> {}", " ".repeat(gutter), location)));
        out.push('\n');
    }
    out.push_str(&painter.blank_gutter(gutter));
    out.push('\n');

    let note = match (has_path, has_position) {
        (false, false) => {
            Some("the report carries no file path or position; only the message is shown")
        }
        (false, true) => {
            Some("the report carries no file path; only the reported position is shown")
        }
        (true, false) => Some("the report carries no usable position; only the file is shown"),
        (true, true) => match (block.span, block.excerpt) {
            (Some(span), Some(excerpt)) => {
                if render_excerpt(&mut out, block, span, excerpt, &painter, gutter, options) {
                    None
                } else {
                    Some("source excerpt unavailable")
                }
            }
            (Some(_), None) => Some("source excerpt unavailable"),
            (None, _) => {
                Some("the diagnostic has no usable source range; only its start position is shown")
            }
        },
    };
    if let Some(note) = note {
        out.push_str(&painter.note(gutter, note));
        out.push('\n');
    }
    out.push_str(&painter.blank_gutter(gutter));
    out.push('\n');
    out
}

/// Render the excerpt lines and their underlines; `false` when no stored line
/// could be shown.
fn render_excerpt(
    out: &mut String,
    block: &DiagnosticBlock<'_>,
    span: &DiagnosticSpan,
    excerpt: &SourceExcerpt,
    painter: &Painter,
    gutter: usize,
    options: &RenderOptions,
) -> bool {
    let context = options.context.min(EXCERPT_CONTEXT_LINES);
    let intervals = diagnostic_intervals(
        *span,
        context,
        excerpt.line_count(),
        excerpt.context_last_line(),
    );
    let mut previous: Option<u32> = None;
    let mut rendered = false;
    for (first, last) in intervals {
        for line in first..=last {
            let Some(text) = excerpt.line(line) else {
                continue;
            };
            if let Some(previous) = previous {
                if line > previous.saturating_add(1) {
                    out.push_str(&painter.blank_gutter(gutter));
                    out.push_str(&painter.blue(" ..."));
                    out.push('\n');
                }
            } else if line > first {
                out.push_str(&painter.blank_gutter(gutter));
                out.push_str(&painter.blue(" ..."));
                out.push('\n');
            }
            let role = underline_role(span, line, text, options.tab_width);
            let is_eof = line == excerpt.line_count()
                && role.as_ref().is_some_and(|role| {
                    role.zero_width && role.start_utf16 == line_utf16_len(text) + 1
                });
            render_source_line(
                out,
                block,
                painter,
                gutter,
                options,
                SourceLineToRender {
                    number: line,
                    text,
                    role,
                    is_eof,
                },
            );
            previous = Some(line);
            rendered = true;
        }
    }
    rendered
}

/// One source line selected for rendering, with the underline computed from
/// the exact range.
struct SourceLineToRender<'a> {
    number: u32,
    text: &'a str,
    role: Option<UnderlineRole>,
    is_eof: bool,
}

fn render_source_line(
    out: &mut String,
    block: &DiagnosticBlock<'_>,
    painter: &Painter,
    gutter: usize,
    options: &RenderOptions,
    source: SourceLineToRender<'_>,
) {
    let (span_start, span_end) = source
        .role
        .as_ref()
        .map(|role| (role.start_cell, role.end_cell))
        .unwrap_or((0, 0));
    let available = options.width.saturating_sub(gutter + 3).max(1);
    let display = DisplayLine::new(
        source.text,
        (span_start, span_end),
        available,
        options.tab_width,
    );

    let number = format!("{:>gutter$} | ", source.number);
    out.push_str(&painter.blue(&number));
    out.push_str(&display.text);
    out.push('\n');

    let Some(role) = source.role else {
        return;
    };
    let start = display.out_cell(role.start_cell);
    let end = if role.zero_width {
        start
    } else {
        display.out_cell(role.end_cell)
    };
    let width = end.saturating_sub(start).max(1);
    let label = role
        .label
        .or(block.label)
        .or(if role.zero_width && source.is_eof {
            Some("insertion point")
        } else {
            None
        });
    let mut underline = format!("{} | ", " ".repeat(gutter));
    underline.push_str(&" ".repeat(start));
    let mut carets = "^".repeat(width);
    if let Some(label) = label {
        carets.push(' ');
        carets.push_str(&sanitize(label));
    }
    out.push_str(&painter.blue(&underline));
    out.push_str(&painter.severity(block.severity, &carets));
    out.push('\n');
}

/// One line of source after tab expansion, control escaping and clipping.
struct DisplayLine {
    text: String,
    chars: Vec<DisplayChar>,
    width: usize,
}

struct DisplayChar {
    source_start: usize,
    source_end: usize,
    output_start: usize,
}

impl DisplayLine {
    fn new(
        line: &str,
        span_cells: (usize, usize),
        available: usize,
        tab_width: usize,
    ) -> DisplayLine {
        let tab_width = tab_width.max(1);
        let mut expanded: Vec<(String, usize, usize, usize)> = Vec::new();
        let mut cells = 0;
        for ch in line.chars() {
            let start = cells;
            let (text, width) = display_char(ch, cells, tab_width);
            cells += width;
            expanded.push((text, width, start, cells));
        }
        let total = cells;
        let (start_cell, end_cell, prefix, suffix) =
            clip_window(total, span_cells.0, span_cells.1, available);
        let mut text = if prefix {
            String::from("...")
        } else {
            String::new()
        };
        let mut width = if prefix { 3 } else { 0 };
        let mut chars = Vec::new();
        for (rendered, width_of_char, source_start, source_end) in expanded {
            if source_end <= start_cell {
                continue;
            }
            if source_start >= end_cell {
                break;
            }
            let output_start = width;
            text.push_str(&rendered);
            width += width_of_char;
            chars.push(DisplayChar {
                source_start,
                source_end,
                output_start,
            });
        }
        if suffix {
            text.push_str("...");
            width += 3;
        }
        DisplayLine { text, chars, width }
    }

    /// The output cell of a display-cell boundary on the unlclipped line.
    fn out_cell(&self, source_cell: usize) -> usize {
        for character in &self.chars {
            if source_cell <= character.source_start {
                return character.output_start;
            }
            if source_cell < character.source_end {
                return character.output_start;
            }
        }
        self.width
    }
}

/// The part of one source line a block underlines, in display cells.
struct UnderlineRole {
    start_cell: usize,
    end_cell: usize,
    start_utf16: u32,
    zero_width: bool,
    label: Option<&'static str>,
}

fn underline_role(
    span: &DiagnosticSpan,
    line: u32,
    text: &str,
    tab_width: usize,
) -> Option<UnderlineRole> {
    let start_line = span.start.line;
    let end_line = span.end_line();
    if line < start_line || line > end_line {
        return None;
    }
    let line_len = line_utf16_len(text);
    // `end_line()` deliberately returns the last line the range covers, so a
    // range ending at the next line's column 1 collapses to the previous line.
    // For the underline, the same-line branch must use the raw end line: a
    // collapsed multi-line range that covers the newline underlines the start
    // line through its end, not from its start column to column 1.
    let same_line = start_line == span.end.line;
    let (start_utf16, end_utf16) = if same_line {
        (
            span.start.column,
            if span.is_empty() {
                span.start.column
            } else {
                span.end.column
            },
        )
    } else if line == start_line {
        (span.start.column, line_len + 1)
    } else if line == end_line {
        (
            1,
            if span.end.column == 1 {
                line_len + 1
            } else {
                span.end.column
            },
        )
    } else {
        (1, line_len + 1)
    };
    Some(UnderlineRole {
        start_cell: display_cell_at(text, start_utf16, tab_width),
        end_cell: display_cell_at(text, end_utf16, tab_width),
        start_utf16,
        zero_width: start_utf16 == end_utf16,
        label: None,
    })
}

fn line_utf16_len(text: &str) -> u32 {
    text.chars().map(|ch| ch.len_utf16() as u32).sum()
}

/// The display-cell boundary of a 1-based UTF-16 column.
///
/// A column inside a character (which a validated range never names, but a
/// degenerate external one could) resolves to that character's start, so the
/// answer is always a real display boundary.
fn display_cell_at(text: &str, column: u32, tab_width: usize) -> usize {
    let target = column.saturating_sub(1);
    let mut units = 0;
    let mut cells = 0;
    for ch in text.chars() {
        if units >= target {
            break;
        }
        let len = ch.len_utf16() as u32;
        if units + len > target {
            break;
        }
        let (_, width) = display_char(ch, cells, tab_width.max(1));
        cells += width;
        units += len;
    }
    cells
}

fn display_char(ch: char, column: usize, tab_width: usize) -> (String, usize) {
    if ch == '\t' {
        let width = tab_width - (column % tab_width);
        (" ".repeat(width), width)
    } else if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
        let text = format!("\\u{{{:x}}}", ch as u32);
        let width = text.chars().count();
        (text, width)
    } else {
        (ch.to_string(), UnicodeWidthChar::width(ch).unwrap_or(0))
    }
}

fn clip_window(
    total: usize,
    span_start: usize,
    span_end: usize,
    available: usize,
) -> (usize, usize, bool, bool) {
    if total <= available {
        return (0, total, false, false);
    }
    let available = available.max(1);
    let marker = 3;

    // A zero-width span still needs one visible cell, and a span past the
    // line's last cell (EOF) is clamped to the last cell so the caret remains
    // paint-able.
    let span_start = span_start.min(total.saturating_sub(1));
    let span_end = span_end
        .max(span_start.saturating_add(1))
        .min(total)
        .max(span_start.saturating_add(1));
    let span_width = span_end.saturating_sub(span_start);

    // A span wider than the room left after two elisions cannot be shown
    // whole; keep its beginning and mark the cut. The caret may then extend
    // into the suffix, which is the honest representation of a clipped span.
    let content = available.saturating_sub(marker * 2).max(1);
    if span_width >= content {
        let start = span_start;
        let end = (start + content).min(total);
        return (start, end, start > 0, end < total);
    }

    // Centre the span in the room we would have with an ellipsis at each end,
    // then pull the window back inside the line. The `end < span_end` and
    // `start > span_start` checks are what guarantee the diagnostic never
    // disappears behind either marker.
    let extra = content - span_width;
    let mut start = span_start.saturating_sub(extra / 2);
    let mut end = start + content;
    if end > total {
        end = total;
        start = end.saturating_sub(content);
    }
    if start > span_start {
        start = span_start;
        end = (start + content).min(total);
    }
    if end < span_end {
        end = span_end;
        start = end.saturating_sub(content);
    }

    let mut prefix = start > 0;
    let mut suffix = end < total;
    let budget = available
        .saturating_sub(usize::from(prefix) * marker + usize::from(suffix) * marker)
        .max(1);
    if end.saturating_sub(start) > budget {
        if span_width <= budget {
            let extra = budget - span_width;
            start = span_start.saturating_sub(extra / 2);
            end = (start + budget).min(total);
            if end > total {
                end = total;
                start = end.saturating_sub(budget);
            }
            if start > span_start {
                start = span_start;
                end = (start + budget).min(total);
            }
        } else {
            start = span_start;
            end = (start + budget).min(total);
        }
    } else if end.saturating_sub(start) < budget {
        // Use slack on the side with no elision, then the other side. This
        // keeps a span near the right edge visible while still printing the
        // leading `...` that says text was omitted.
        if !suffix {
            end = (start + budget).min(total);
        }
        if end.saturating_sub(start) < budget && !prefix {
            start = end.saturating_sub(budget);
        }
    }
    prefix = start > 0;
    suffix = end < total;
    (start, end, prefix, suffix)
}

fn digits(number: u32) -> usize {
    number.to_string().len().max(1)
}

/// Make a path, message and severity safe for a terminal: every control
/// character (including ESC) is shown as its `\u{...}` spelling, so user text
/// cannot inject an SGR sequence or move the cursor.
fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            out.push_str(&format!("\\u{{{:x}}}", ch as u32));
        } else {
            out.push(ch);
        }
    }
    out
}

struct Painter {
    color: bool,
}

impl Painter {
    fn new(color: bool) -> Painter {
        Painter { color }
    }

    fn paint(&self, prefix: &str, text: &str) -> String {
        if self.color {
            format!("{prefix}{text}{RESET}")
        } else {
            text.to_owned()
        }
    }

    fn title(&self, severity: &str, text: &str) -> String {
        match severity_code(severity) {
            Some(code) => self.paint(&format!("{BOLD}{code}"), text),
            None => self.paint(BOLD, text),
        }
    }

    fn severity(&self, severity: &str, text: &str) -> String {
        match severity_code(severity) {
            Some(code) => self.paint(code, text),
            None => text.to_owned(),
        }
    }

    fn blue(&self, text: &str) -> String {
        self.paint(BLUE, text)
    }

    fn note(&self, gutter: usize, text: &str) -> String {
        self.paint(
            BLUE,
            &format!("{}= note: {}", " ".repeat(gutter + 1), sanitize(text)),
        )
    }

    fn blank_gutter(&self, gutter: usize) -> String {
        format!("{}{}", " ".repeat(gutter + 1), self.blue("|"))
    }
}

const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const BLUE: &str = "\x1b[34m";
const RED: &str = "\x1b[31m";
const YELLOW: &str = "\x1b[33m";
const CYAN: &str = "\x1b[36m";
const MAGENTA: &str = "\x1b[35m";

fn severity_code(severity: &str) -> Option<&'static str> {
    match severity {
        "error" => Some(RED),
        "warning" => Some(YELLOW),
        "information" => Some(CYAN),
        "hint" => Some(MAGENTA),
        _ => None,
    }
}

fn render_short(report: &CheckReport) -> String {
    let mut out = String::new();
    for diagnostic in report.diagnostics() {
        out.push_str(&format!(
            "{}:{}:{}\n",
            diagnostic.path, diagnostic.line, diagnostic.column
        ));
    }
    out
}

fn render_json(report: &CheckReport) -> String {
    if report.diagnostics().is_empty() && report.is_complete() {
        return String::new();
    }
    let document = JsonReport {
        schema: JSON_SCHEMA,
        profile: profile_name(report.profile()),
        targets: report.targets(),
        checked: report.checked(),
        truncated: report.truncated(),
        load_failures: report.failures(),
        unreadable: report.unreadable().to_vec(),
        api_gate: api_gate_name(report.api_gate()),
        watcher_degraded: report.watcher_degraded(),
        cancelled: report.cancelled(),
        internal_failure: report.internal_failure().map(ToOwned::to_owned),
        project_issues: report
            .issues()
            .iter()
            .map(|issue| JsonIssue {
                severity: project_severity_name(issue.severity),
                message: issue.message.clone(),
            })
            .collect(),
        diagnostics: report
            .diagnostics()
            .iter()
            .map(JsonDiagnostic::from)
            .collect(),
    };
    let mut out = serde_json::to_string_pretty(&document).expect("the report document serializes");
    out.push('\n');
    out
}

/// The `arkts-check/1` document. Field order is stable and load-bearing.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonReport {
    schema: &'static str,
    profile: &'static str,
    targets: usize,
    checked: usize,
    truncated: bool,
    load_failures: usize,
    unreadable: Vec<String>,
    api_gate: &'static str,
    /// The watcher policy had degraded when this run happened
    /// ([`CheckReport::watcher_degraded`]); one more reason the report is not a
    /// whole-project claim.
    watcher_degraded: bool,
    /// The run was cancelled before it reached every target
    /// ([`CheckReport::cancelled`]); the other reason the report covers only a
    /// prefix of the project. A cancelled run's unreached targets are **not**
    /// listed in `unreadable` — nothing asked the snapshot about them.
    cancelled: bool,
    /// Why the run could not produce a complete report for a reason that is
    /// neither cancellation nor a read failure
    /// ([`CheckReport::internal_failure`]), or absent on a run without one.
    ///
    /// Omitted when `None` so the document of a run that never hit the term is
    /// byte-identical to the pre-field schema; an incomplete run that *does*
    /// carry it states the reason here instead of leaving a `checked` shortfall
    /// with no explanation.
    #[serde(skip_serializing_if = "Option::is_none")]
    internal_failure: Option<String>,
    project_issues: Vec<JsonIssue>,
    diagnostics: Vec<JsonDiagnostic>,
}

#[derive(Debug, Serialize)]
struct JsonIssue {
    severity: &'static str,
    message: String,
}

#[derive(Debug, Serialize)]
struct JsonDiagnostic {
    path: String,
    line: u32,
    column: u32,
    offset: u32,
    severity: &'static str,
    code: u32,
    message: String,
}

impl From<&CheckDiagnostic> for JsonDiagnostic {
    fn from(diagnostic: &CheckDiagnostic) -> JsonDiagnostic {
        JsonDiagnostic {
            path: diagnostic.path.clone(),
            line: diagnostic.line,
            column: diagnostic.column,
            offset: diagnostic.offset,
            severity: severity_name(diagnostic.severity),
            code: diagnostic.code_number(),
            message: diagnostic.message.clone(),
        }
    }
}

/// The CLI and JSON spelling of a profile.
pub fn profile_name(profile: CheckProfile) -> &'static str {
    match profile {
        CheckProfile::SyntaxOnly => "syntax",
        CheckProfile::Semantic => "semantic",
        CheckProfile::Full => "full",
    }
}

/// The JSON spelling of a diagnostic severity.
pub fn severity_name(severity: Severity) -> &'static str {
    match severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
        Severity::Information => "information",
        Severity::Hint => "hint",
    }
}

/// The JSON spelling of a soft project issue's severity.
fn project_severity_name(severity: crate::project::model::ProjectSeverity) -> &'static str {
    match severity {
        crate::project::model::ProjectSeverity::Warning => "warning",
        crate::project::model::ProjectSeverity::Error => "error",
    }
}

/// The JSON spelling of the report's SDK gate term.
///
/// `unknown-level` is the one value that means the run is incomplete: the
/// profile reaches an API-gated rule and the SDK declared no readable API
/// level for it to run against.
pub fn api_gate_name(gate: ApiGate) -> &'static str {
    match gate {
        ApiGate::Applied => "applied",
        ApiGate::NotRequired => "not-required",
        ApiGate::Unavailable => "unavailable",
        ApiGate::UnknownLevel => "unknown-level",
    }
}

#[cfg(test)]
mod block_tests {
    use super::*;
    use crate::check::excerpt::SourceExcerpt;
    use crate::text::TextRange;
    use text_size::TextSize;

    fn facts(source: &str, start: u32, end: u32) -> (DiagnosticSpan, SourceExcerpt) {
        let index = crate::text::LineIndex::new(source);
        let span = DiagnosticSpan::from_range(
            source,
            &index,
            TextRange::new(TextSize::new(start), TextSize::new(end)),
        )
        .expect("the fixture range is valid");
        let excerpt =
            SourceExcerpt::build("entry/src/main/ets/pages/Index.ets", source, &index, [span])
                .expect("the fixture has source");
        (span, excerpt)
    }

    fn block<'a>(
        severity: &'a str,
        code: u32,
        message: &'a str,
        line: u32,
        column: u32,
        span: Option<&'a DiagnosticSpan>,
        excerpt: Option<&'a SourceExcerpt>,
    ) -> DiagnosticBlock<'a> {
        DiagnosticBlock {
            severity,
            rule: Cow::Owned(code.to_string()),
            message,
            path: "entry/src/main/ets/pages/Index.ets",
            line,
            column,
            span,
            excerpt,
            label: None,
        }
    }

    #[test]
    fn an_error_renders_the_documented_block_without_color() {
        let source = "const broken: number = ;\n";
        let (span, excerpt) = facts(source, 23, 24);
        let rendered = render_diagnostic(
            &block(
                "error",
                1109,
                "Expression expected.",
                1,
                24,
                Some(&span),
                Some(&excerpt),
            ),
            &RenderOptions::default(),
        );
        let expected = format!(
            "error[1109]: Expression expected.\n \
             --> entry/src/main/ets/pages/Index.ets:1:24\n  |\n1 | const broken: number = ;\n  | {}^\n  |\n",
            " ".repeat(23)
        );
        assert_eq!(rendered, expected);
        assert!(!rendered.contains('\u{1b}'), "no ANSI when color is off");
    }

    #[test]
    fn warning_and_other_severities_have_distinct_colors_but_the_same_shape() {
        let source = "const x = 1;\n";
        let (span, excerpt) = facts(source, 6, 7);
        for (severity, code) in [
            ("error", 31),
            ("warning", 33),
            ("information", 36),
            ("hint", 35),
        ] {
            let options = RenderOptions::colored(true);
            let rendered = render_diagnostic(
                &block(
                    severity,
                    1109,
                    "Expression expected.",
                    1,
                    7,
                    Some(&span),
                    Some(&excerpt),
                ),
                &options,
            );
            assert!(
                rendered.contains(&format!("\u{1b}[{code}m")),
                "{severity} uses its own color: {rendered:?}"
            );
            assert!(rendered.contains("--> entry/src/main/ets/pages/Index.ets:1:7"));
            assert!(rendered.contains('^'));
        }
    }

    #[test]
    fn a_cjk_emoji_and_combining_line_underlines_display_cells_not_utf16_columns() {
        let source = "const 值 = '😀' + e\u{0301};\n";
        let semicolon = source.find(';').unwrap() as u32;
        let (span, excerpt) = facts(source, semicolon, semicolon + 1);
        let rendered = render_diagnostic(
            &block(
                "error",
                1109,
                "Expression expected.",
                1,
                20,
                Some(&span),
                Some(&excerpt),
            ),
            &RenderOptions::default(),
        );
        // Display cells before `;`: 6 + 2 (CJK) + 4 + 2 (emoji) + 5 + 0
        // (combining mark) = 19, although the UTF-16 column is 20.
        assert!(
            rendered.contains(&format!("  | {}^", " ".repeat(19))),
            "{rendered}"
        );
        assert!(rendered.contains("const 值 = '😀' + e\u{0301};"));
    }

    #[test]
    fn a_tab_expands_to_fixed_stops_without_changing_the_reported_column() {
        let source = "\tconst x = ;\n";
        let semicolon = source.find(';').unwrap() as u32;
        let (span, excerpt) = facts(source, semicolon, semicolon + 1);
        for width in [4usize, 8] {
            let rendered = render_diagnostic(
                &block(
                    "error",
                    1109,
                    "Expression expected.",
                    1,
                    12,
                    Some(&span),
                    Some(&excerpt),
                ),
                &RenderOptions {
                    tab_width: width,
                    ..RenderOptions::default()
                },
            );
            assert!(rendered.contains("--> entry/src/main/ets/pages/Index.ets:1:12"));
            assert!(rendered.contains(&" ".repeat(width)));
            assert!(
                rendered.contains(&format!("  | {}^", " ".repeat(width + 10))),
                "tab width {width}: {rendered}"
            );
        }
    }

    #[test]
    fn a_bom_and_crlf_do_not_shift_the_underline() {
        let source = "\u{feff}const x = 1;\r\nconst y = ;\r\n";
        let second = source.find("const y").unwrap() as u32;
        let semicolon = second + "const y = ".len() as u32;
        let (span, excerpt) = facts(source, semicolon, semicolon + 1);
        let rendered = render_diagnostic(
            &block(
                "error",
                1109,
                "Expression expected.",
                2,
                11,
                Some(&span),
                Some(&excerpt),
            ),
            &RenderOptions::default(),
        );
        assert!(rendered.contains("2 | const y = ;"));
        assert!(!rendered.contains('\r'));
        assert!(rendered.contains(&format!("  | {}^", " ".repeat(10))));
    }

    #[test]
    fn a_bom_on_the_diagnostic_line_is_zero_display_cells() {
        let source = "\u{feff}const x = ;\n";
        let semicolon = source.find(';').unwrap() as u32;
        let (span, excerpt) = facts(source, semicolon, semicolon + 1);
        let rendered = render_diagnostic(
            &block(
                "error",
                1109,
                "Expression expected.",
                1,
                12,
                Some(&span),
                Some(&excerpt),
            ),
            &RenderOptions::default(),
        );
        // The BOM is one UTF-16 unit (so the reported column is 12) but no
        // display cell, and it is not painted into the line: the reported
        // location and the caret stay aligned with the visible source.
        assert!(rendered.contains("1 | const x = ;"));
        assert!(
            rendered.contains(&format!("  | {}^", " ".repeat(10))),
            "the BOM is one UTF-16 unit but zero display cells: {rendered}"
        );
    }

    #[test]
    fn a_very_narrow_width_keeps_the_anchor_and_a_caret() {
        let source = format!("{}target{}\n", "x".repeat(80), "y".repeat(80));
        let start = source.find("target").unwrap() as u32;
        let (span, excerpt) = facts(&source, start, start + 6);
        let options = RenderOptions {
            width: 12,
            ..RenderOptions::default()
        };
        let rendered = render_diagnostic(
            &block(
                "error",
                1109,
                "Expression expected.",
                1,
                81,
                Some(&span),
                Some(&excerpt),
            ),
            &options,
        );
        assert!(
            rendered.contains("--> entry/src/main/ets/pages/Index.ets:1:81"),
            "the location is never clipped: {rendered}"
        );
        assert!(rendered.contains('^'), "{rendered}");
    }

    #[test]
    fn a_zero_width_range_draws_one_caret() {
        let source = "const x = 1;\n";
        let (span, excerpt) = facts(source, 6, 6);
        let rendered = render_diagnostic(
            &block(
                "error",
                1109,
                "Expression expected.",
                1,
                7,
                Some(&span),
                Some(&excerpt),
            ),
            &RenderOptions::default(),
        );
        assert!(rendered.contains(&format!("  | {}^", " ".repeat(6))));
        assert!(!rendered.contains("insertion point"));
    }

    #[test]
    fn an_eof_range_names_the_insertion_point() {
        let source = "const x = 1;\n";
        let end = source.len() as u32;
        let (span, excerpt) = facts(source, end, end);
        let rendered = render_diagnostic(
            &block(
                "error",
                1109,
                "Expression expected.",
                2,
                1,
                Some(&span),
                Some(&excerpt),
            ),
            &RenderOptions::default(),
        );
        assert!(rendered.contains("2 | "));
        assert!(rendered.contains("^ insertion point"), "{rendered}");
    }

    #[test]
    fn a_multiline_range_underlines_each_covered_line() {
        let source = "foo(\n  bar,\n  baz\n);\n";
        let start = source.find("bar").unwrap() as u32;
        let end = source.find("baz").unwrap() as u32 + 3;
        let (span, excerpt) = facts(source, start, end);
        let rendered = render_diagnostic(
            &block(
                "error",
                1109,
                "Expression expected.",
                2,
                3,
                Some(&span),
                Some(&excerpt),
            ),
            &RenderOptions::default(),
        );
        assert!(rendered.contains("1 | foo("));
        assert!(rendered.contains("2 |   bar,"));
        assert!(rendered.contains("3 |   baz"));
        assert!(rendered.contains("4 | );"));
        assert!(rendered.matches('^').count() >= 4, "{rendered}");
    }

    #[test]
    fn a_tall_range_keeps_its_head_and_tail_with_an_ellipsis() {
        let source = (1..=20)
            .map(|line| format!("line {line}\n"))
            .collect::<String>();
        let start = source.find("line 3").unwrap() as u32;
        let end = source.find("line 18").unwrap() as u32 + 5;
        let (span, excerpt) = facts(&source, start, end);
        let rendered = render_diagnostic(
            &block(
                "error",
                1109,
                "Expression expected.",
                3,
                6,
                Some(&span),
                Some(&excerpt),
            ),
            &RenderOptions::default(),
        );
        assert!(rendered.contains("3 | line 3"), "{rendered}");
        assert!(rendered.contains("18 | line 18"), "{rendered}");
        assert!(rendered.contains("..."), "{rendered}");
        assert!(!rendered.contains("10 | line 10"), "{rendered}");
    }

    #[test]
    fn a_long_line_is_clipped_around_the_diagnostic_span() {
        let source = format!("{}target{}\n", "x".repeat(120), "y".repeat(120));
        let start = source.find("target").unwrap() as u32;
        let (span, excerpt) = facts(&source, start, start + 6);
        let options = RenderOptions {
            width: 50,
            ..RenderOptions::default()
        };
        let rendered = render_diagnostic(
            &block(
                "error",
                1109,
                "Expression expected.",
                1,
                121,
                Some(&span),
                Some(&excerpt),
            ),
            &options,
        );
        assert!(rendered.contains("target"), "{rendered}");
        assert!(
            rendered.starts_with("error[1109]") && rendered.contains("\n1 | ..."),
            "{rendered}"
        );
        assert!(rendered.contains('^'), "{rendered}");
        assert!(
            rendered.lines().all(|line| line.chars().count() <= 64),
            "{rendered}"
        );
    }

    #[test]
    fn a_missing_or_invalid_range_degrades_to_a_position_only_block() {
        let rendered = render_diagnostic(
            &block("error", 1109, "Expression expected.", 1, 24, None, None),
            &RenderOptions::default(),
        );
        assert!(rendered.contains("error[1109]: Expression expected."));
        assert!(rendered.contains("--> entry/src/main/ets/pages/Index.ets:1:24"));
        assert!(rendered.contains("= note: the diagnostic has no usable source range"));
        assert!(!rendered.contains('^'));

        let rendered = render_diagnostic(
            &block("error", 1109, "Expression expected.", 1, 24, None, None),
            &RenderOptions::default(),
        );
        assert!(!rendered.contains("panic"));

        let source = "const broken: number = ;\n";
        let (span, _) = facts(source, 23, 24);
        let rendered = render_diagnostic(
            &block(
                "error",
                1109,
                "Expression expected.",
                1,
                24,
                Some(&span),
                None,
            ),
            &RenderOptions::default(),
        );
        assert!(
            rendered.contains("= note: source excerpt unavailable"),
            "{rendered}"
        );
    }

    fn source_line_of(rendered: &str, number: u32) -> &str {
        rendered
            .lines()
            .find(|line| line.trim_start().starts_with(&format!("{number} | ")))
            .unwrap_or_else(|| panic!("no source line {number} in:\n{rendered}"))
    }

    fn first_caret_line(rendered: &str) -> &str {
        rendered
            .lines()
            .find(|line| line.contains('^') && line.contains('|'))
            .unwrap_or_else(|| panic!("no underline in:\n{rendered}"))
    }

    fn assert_gutter_aligned(rendered: &str) {
        let bars: Vec<usize> = rendered.lines().filter_map(|line| line.find('|')).collect();
        assert!(bars.len() >= 3, "{rendered}");
        assert!(
            bars.windows(2).all(|pair| pair[0] == pair[1]),
            "gutter bars shifted: {bars:?}\n{rendered}"
        );
    }

    #[test]
    fn a_span_near_the_right_edge_of_the_first_window_stays_visible() {
        let source = format!("{}Z{}\n", "a".repeat(48), "b".repeat(60));
        let start = source.find('Z').unwrap() as u32;
        let (span, excerpt) = facts(&source, start, start + 1);
        let options = RenderOptions {
            width: 54,
            ..RenderOptions::default()
        };
        let rendered = render_diagnostic(
            &block(
                "error",
                1109,
                "Expression expected.",
                1,
                49,
                Some(&span),
                Some(&excerpt),
            ),
            &options,
        );
        let line = source_line_of(&rendered, 1);
        assert!(line.contains('Z'), "span was hidden: {rendered}");
        assert!(
            line.starts_with("1 | ..."),
            "omitted prefix keeps its marker: {rendered}"
        );
        assert_eq!(
            line.find('Z'),
            first_caret_line(&rendered).find('^'),
            "the caret must point at the visible span: {rendered}"
        );
    }

    #[test]
    fn a_span_at_the_end_of_a_long_line_stays_visible() {
        let source = format!("{}Z\n", "a".repeat(100));
        let start = source.find('Z').unwrap() as u32;
        let (span, excerpt) = facts(&source, start, start + 1);
        let options = RenderOptions {
            width: 50,
            ..RenderOptions::default()
        };
        let rendered = render_diagnostic(
            &block(
                "error",
                1109,
                "Expression expected.",
                1,
                101,
                Some(&span),
                Some(&excerpt),
            ),
            &options,
        );
        let line = source_line_of(&rendered, 1);
        assert!(line.ends_with('Z'), "span was hidden: {rendered}");
        assert!(
            !line.ends_with("..."),
            "the line ends with the span, not an elision: {rendered}"
        );
        assert_eq!(
            line.find('Z'),
            first_caret_line(&rendered).find('^'),
            "the caret must point at the final span: {rendered}"
        );
    }

    #[test]
    fn a_range_ending_at_next_line_column_one_underlines_the_covered_line() {
        let source = "abcdefgh\nfgh\n";
        let (span, excerpt) = facts(source, 4, 9);
        let rendered = render_diagnostic(
            &block(
                "error",
                1109,
                "Expression expected.",
                1,
                5,
                Some(&span),
                Some(&excerpt),
            ),
            &RenderOptions::default(),
        );
        assert!(
            rendered.contains(&format!("  | {}^^^^", " ".repeat(4))),
            "efgh must be underlined: {rendered}"
        );
    }

    #[test]
    fn a_range_covering_a_whole_line_and_its_newline_underlines_every_cell() {
        let source = "abcdefgh\nfgh\n";
        let (span, excerpt) = facts(source, 0, 9);
        let rendered = render_diagnostic(
            &block(
                "error",
                1109,
                "Expression expected.",
                1,
                1,
                Some(&span),
                Some(&excerpt),
            ),
            &RenderOptions::default(),
        );
        assert!(
            rendered.contains("  | ^^^^^^^^"),
            "the whole first line must be underlined: {rendered}"
        );
    }

    #[test]
    fn a_range_spanning_three_lines_marks_start_middle_and_end() {
        let source = "aaa\nbbb\nccc\n";
        let (span, excerpt) = facts(source, 0, 12);
        let rendered = render_diagnostic(
            &block(
                "error",
                1109,
                "Expression expected.",
                1,
                1,
                Some(&span),
                Some(&excerpt),
            ),
            &RenderOptions::default(),
        );
        assert!(rendered.contains("1 | aaa"), "{rendered}");
        assert!(rendered.contains("2 | bbb"), "{rendered}");
        assert!(rendered.contains("3 | ccc"), "{rendered}");
        assert_eq!(rendered.matches('^').count(), 9, "{rendered}");
    }

    #[test]
    fn a_zero_width_range_at_a_line_end_draws_one_caret_after_the_last_cell() {
        let source = "abcdefgh\n";
        let (span, excerpt) = facts(source, 8, 8);
        let rendered = render_diagnostic(
            &block(
                "error",
                1109,
                "Expression expected.",
                1,
                9,
                Some(&span),
                Some(&excerpt),
            ),
            &RenderOptions::default(),
        );
        assert!(
            rendered.contains(&format!("  | {}^", " ".repeat(8))),
            "{rendered}"
        );
    }

    #[test]
    fn the_gutter_widens_for_a_context_line_at_nine_to_ten() {
        let source = (1..=10)
            .map(|line| format!("line {line}\n"))
            .collect::<String>();
        let start = source.find("line 9").unwrap() as u32;
        let (span, excerpt) = facts(&source, start, start + 4);
        let rendered = render_diagnostic(
            &block(
                "error",
                1109,
                "Expression expected.",
                9,
                1,
                Some(&span),
                Some(&excerpt),
            ),
            &RenderOptions::default(),
        );
        assert!(rendered.contains(" 9 | line 9"), "{rendered}");
        assert!(rendered.contains("10 | line 10"), "{rendered}");
        assert_gutter_aligned(&rendered);
    }

    #[test]
    fn the_gutter_widens_for_a_context_line_at_ninety_nine_to_one_hundred() {
        let source = (1..=100)
            .map(|line| format!("l{line}\n"))
            .collect::<String>();
        let start = source.find("l99\n").unwrap() as u32;
        let (span, excerpt) = facts(&source, start, start + 3);
        let rendered = render_diagnostic(
            &block(
                "error",
                1109,
                "Expression expected.",
                99,
                1,
                Some(&span),
                Some(&excerpt),
            ),
            &RenderOptions::default(),
        );
        assert!(rendered.contains(" 99 | l99"), "{rendered}");
        assert!(rendered.contains("100 | l100"), "{rendered}");
        assert_gutter_aligned(&rendered);
    }

    #[test]
    fn control_characters_in_paths_messages_and_source_cannot_inject_styles() {
        let source = "const x = \"\u{1b}[31m\";\n";
        let esc = source.find('\u{1b}').unwrap() as u32;
        let (span, excerpt) = facts(source, esc, esc + 1);
        let mut view = block(
            "error",
            1109,
            "bad \u{1b}[31mmessage",
            1,
            12,
            Some(&span),
            Some(&excerpt),
        );
        view.path = "bad\u{1b}]0;title\u{7}.ets";
        let rendered = render_diagnostic(&view, &RenderOptions::default());
        assert!(!rendered.contains('\u{1b}'), "no raw escape: {rendered:?}");
        assert!(rendered.contains("\\u{1b}"));
        assert!(rendered.contains("bad \\u{1b}[31mmessage"));
    }

    #[test]
    fn a_block_missing_a_position_or_path_omits_only_that_part() {
        // A path with no 1-based position: the file alone is shown, never
        // `path:0:0`.
        let path_only = block("error", 1109, "Expression expected.", 0, 0, None, None);
        let rendered = render_diagnostic(&path_only, &RenderOptions::default());
        assert!(
            rendered.contains("--> entry/src/main/ets/pages/Index.ets\n"),
            "{rendered}"
        );
        assert!(!rendered.contains(":0:0"), "{rendered}");
        assert!(
            rendered.contains("the report carries no usable position; only the file is shown"),
            "{rendered}"
        );

        // A position with no path keeps the reported position.
        let mut position_only = block("error", 1109, "Expression expected.", 2, 3, None, None);
        position_only.path = "";
        let rendered = render_diagnostic(&position_only, &RenderOptions::default());
        assert!(rendered.contains("--> 2:3\n"), "{rendered}");
        assert!(
            rendered
                .contains("the report carries no file path; only the reported position is shown"),
            "{rendered}"
        );

        // Neither: no anchor at all, and the note says why.
        let mut neither = block("error", 1109, "Expression expected.", 0, 0, None, None);
        neither.path = "";
        let rendered = render_diagnostic(&neither, &RenderOptions::default());
        assert!(!rendered.contains("-->"), "{rendered}");
        assert!(
            rendered
                .contains("the report carries no file path or position; only the message is shown"),
            "{rendered}"
        );
    }

    #[test]
    fn a_block_missing_a_severity_or_rule_claims_only_the_facts_it_has() {
        // A report that carries no severity (the Code Linter shape) must not be
        // promoted to error/warning; the rule still anchors the block.
        let rendered = render_diagnostic(
            &block("", 1109, "Expression expected.", 1, 24, None, None),
            &RenderOptions::colored(true),
        );
        assert!(
            rendered.contains("1109: Expression expected."),
            "{rendered:?}"
        );
        assert!(
            !rendered.contains("[]"),
            "no empty severity claim: {rendered:?}"
        );
        for code in [31, 33, 36, 35] {
            assert!(
                !rendered.contains(&format!("\u{1b}[{code}m")),
                "an unknown severity claims no severity colour: {rendered:?}"
            );
        }

        let mut no_rule = block("warning", 1109, "Expression expected.", 1, 24, None, None);
        no_rule.rule = Cow::Borrowed("");
        let rendered = render_diagnostic(&no_rule, &RenderOptions::default());
        assert!(
            rendered.starts_with("warning: Expression expected.\n"),
            "{rendered:?}"
        );

        let mut no_facts = block("", 1109, "Expression expected.", 1, 24, None, None);
        no_facts.rule = Cow::Borrowed("");
        let rendered = render_diagnostic(&no_facts, &RenderOptions::default());
        assert!(
            rendered.starts_with("Expression expected.\n"),
            "{rendered:?}"
        );

        // A severity the vocabulary does not know is shown verbatim and is not
        // coloured as one of the four known levels.
        let rendered = render_diagnostic(
            &block("fatal", 1109, "Expression expected.", 1, 24, None, None),
            &RenderOptions::colored(true),
        );
        assert!(rendered.contains("fatal[1109]: Expression expected."));
        for code in [31, 33, 36, 35] {
            assert!(
                !rendered.contains(&format!("\u{1b}[{code}m")),
                "{rendered:?}"
            );
        }
    }
}
