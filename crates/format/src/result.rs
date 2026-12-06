//! The render result and its degradation report.

use crate::budget::RenderStatistics;

/// A completed render.
///
/// A `Rendered` value owns its text; it borrows neither the document nor the
/// options. Its construction is the only way the renderer reports success, so
/// the presence of a `Rendered` means every budget was respected and no
/// structural error was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rendered {
    /// The rendered text.
    pub text: String,
    /// Whether the text differs from the document's attached source image.
    ///
    /// `false` when the document carries no source image: the renderer has
    /// nothing to compare against and never guesses. Attach the original text
    /// with [`Doc::with_source`](crate::Doc::with_source) to make this
    /// meaningful.
    pub changed: bool,
    /// What the render did.
    pub statistics: RenderStatistics,
    /// Every line that had to exceed [`FormatOptions::line_width`](crate::FormatOptions::line_width).
    ///
    /// The renderer cannot split a single [`Doc::text`](crate::Doc::text) leaf
    /// or reinterpret a [`Doc::verbatim`](crate::Doc::verbatim) region, so a
    /// line containing one of those may be wider than the configured limit.
    /// Each such line is reported here, in output order, with its 1-based line
    /// number. A successful render with an empty vector kept every line within
    /// the limit.
    pub degradations: Vec<Degradation>,
}

/// One line that exceeded the configured line width.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Degradation {
    /// Why the line is too wide.
    pub kind: DegradationKind,
    /// 1-based line number in the rendered text.
    pub line: usize,
    /// The line's width in layout columns, the unit
    /// [`FormatOptions::line_width`](crate::FormatOptions::line_width) uses:
    /// one per Unicode scalar value, with a tab counting as
    /// [`FormatOptions::indent_width`](crate::FormatOptions::indent_width).
    ///
    /// The width is measured on the line as [`str::lines`] exposes it. A `\r`
    /// that is part of a CRLF terminator — including one supplied by a
    /// verbatim region immediately before the renderer's `\n` ending — is a
    /// line-ending character, not a content column. A lone `\r` with no
    /// following `\n` is content and is counted.
    pub columns: usize,
}

/// The reason a line exceeded the configured line width.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DegradationKind {
    /// The line contains an unbreakable text leaf that alone is wider than the
    /// space available; the renderer cannot split a text leaf.
    UnbreakableToken,
    /// The line contains a verbatim region; verbatim content is emitted
    /// byte-for-byte and is never re-flowed.
    Verbatim,
    /// Indentation alone pushed the line past the limit because
    /// [`FormatOptions::indent_width`](crate::FormatOptions::indent_width)
    /// times the nesting level is wider than
    /// [`FormatOptions::line_width`](crate::FormatOptions::line_width).
    Indentation,
}
