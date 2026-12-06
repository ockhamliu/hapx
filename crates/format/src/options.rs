//! Renderer options: the complete style input of the renderer.

/// How one indentation level is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IndentStyle {
    /// One level is [`FormatOptions::indent_width`] spaces.
    Spaces,
    /// One level is one tab character.
    Tabs,
}

/// The line ending written for every line break the renderer emits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LineEnding {
    /// `\n`.
    #[default]
    Lf,
    /// `\r\n`.
    Crlf,
}

impl LineEnding {
    /// The string written for one line break.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::Crlf => "\r\n",
        }
    }
}

/// Everything the renderer needs to know about style.
///
/// The options contain no path, language, project or style-file information;
/// they are plain values with public fields so a backend can derive them from
/// whatever configuration it owns.
///
/// # Defaults
///
/// ```
/// use hapx_format::{FormatOptions, IndentStyle, LineEnding};
///
/// let options = FormatOptions::default();
/// assert_eq!(options.indent_style, IndentStyle::Spaces);
/// assert_eq!(options.indent_width, 4);
/// assert_eq!(options.line_width, 80);
/// assert_eq!(options.line_ending, LineEnding::Lf);
/// assert!(options.final_newline);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FormatOptions {
    /// How one indentation level is written.
    pub indent_style: IndentStyle,
    /// Columns per indentation level.
    ///
    /// For [`IndentStyle::Spaces`] this is also the number of spaces written.
    /// For [`IndentStyle::Tabs`] exactly one tab is written per level, but the
    /// level still counts as `indent_width` columns when the renderer decides
    /// whether content fits on a line, so line breaking does not depend on how
    /// a terminal displays a tab.
    pub indent_width: usize,
    /// Maximum line width in layout columns.
    ///
    /// Every Unicode scalar value counts as one column, except a tab, which is
    /// as wide as one indentation level
    /// ([`FormatOptions::indent_width`]). Width is never counted in bytes and
    /// never in terminal display cells, so the decision is deterministic for
    /// every caller and locale. A limit of `0` is allowed and simply makes
    /// every non-empty line overflow.
    pub line_width: usize,
    /// The line ending written for every emitted line break.
    ///
    /// Verbatim regions keep their own line endings.
    pub line_ending: LineEnding,
    /// Whether the rendered text ends with exactly one line ending.
    ///
    /// When `true` the final text ends with [`FormatOptions::line_ending`]
    /// unless the document is empty. When `false` the renderer adds no trailing
    /// line ending. A trailing hard line never materialises by itself, so it
    /// does not produce a blank last line in either mode. A verbatim region
    /// that already ends with `\n` is kept byte-for-byte; the renderer does not
    /// append a second line ending in that case.
    pub final_newline: bool,
}

impl Default for FormatOptions {
    fn default() -> Self {
        Self {
            indent_style: IndentStyle::Spaces,
            indent_width: 4,
            line_width: 80,
            line_ending: LineEnding::Lf,
            final_newline: true,
        }
    }
}
