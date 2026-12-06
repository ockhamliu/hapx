// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Coordinate conversion between the command line, the analysis core and the
//! negotiated LSP wire encoding.
//!
//! # The three systems
//!
//! * **CLI / JSON**: 1-based lines, 1-based columns counted in Unicode scalar
//!   values (`--at 3:14`). A column of `len + 1` is the position after the last
//!   scalar of the line, which is a valid caret position.
//! * **Internal analysis**: byte offsets into UTF-8 (`arkts_lsp`'s
//!   `TextPosition`). The native feature entry points take an LSP position,
//!   which they convert to a byte offset through the file's own line index.
//! * **Wire**: whatever `positionEncoding` the LSP server negotiated. LSP
//!   defaults to UTF-16; this client offers UTF-16, UTF-8 and UTF-32 and
//!   refuses an encoding it did not offer instead of guessing.
//!
//! Every conversion clamps at the end of the line, and the input validator
//! rejects an out-of-range line/column before any query runs. A position that
//! falls *inside* a multi-unit scalar (a UTF-16 surrogate pair or a multi-byte
//! UTF-8 scalar) is clamped to that scalar's start, which is the only position
//! the text model can name.

use std::sync::Arc;

use arkts_lsp::text::LineIndex;
use serde::Serialize;

use super::target::ScalarPosition;

/// The position encoding negotiated with an LSP server.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) enum WireEncoding {
    #[serde(rename = "utf-8")]
    Utf8,
    #[serde(rename = "utf-16")]
    Utf16,
    #[serde(rename = "utf-32")]
    Utf32,
}

impl WireEncoding {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Utf16 => "utf-16",
            Self::Utf32 => "utf-32",
        }
    }

    /// The encodings this client offers in `general.positionEncodings`.
    pub(crate) fn offered() -> [&'static str; 3] {
        ["utf-16", "utf-8", "utf-32"]
    }

    /// Interpret the server's `capabilities.positionEncoding`.
    ///
    /// An absent value is the protocol default (UTF-16). A value this client
    /// did not offer is refused: using a different unit would silently shift
    /// every column.
    pub(crate) fn negotiated(server: Option<&str>) -> Result<Self, String> {
        match server {
            None | Some("utf-16") => Ok(Self::Utf16),
            Some("utf-8") => Ok(Self::Utf8),
            Some("utf-32") => Ok(Self::Utf32),
            Some(other) => Err(format!(
                "the language server reported positionEncoding {other:?}, which hapx did not offer \
                 (utf-16, utf-8, utf-32)"
            )),
        }
    }

    /// How many wire units `ch` occupies.
    fn units(self, ch: char) -> u32 {
        match self {
            Self::Utf8 => ch.len_utf8() as u32,
            Self::Utf16 => ch.len_utf16() as u32,
            Self::Utf32 => 1,
        }
    }
}

/// A 0-based wire position in the negotiated encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WirePosition {
    pub line: u32,
    pub character: u32,
}

/// A 0-based wire range, the protocol's own range shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WireRange {
    pub start: WirePosition,
    pub end: WirePosition,
}

/// A 1-based scalar range, the CLI/JSON range shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ScalarRange {
    pub start: ScalarPosition,
    pub end: ScalarPosition,
}

/// A position the target text cannot answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PositionError {
    LineOutOfRange {
        line: u32,
        lines: u32,
    },
    ColumnOutOfRange {
        line: u32,
        column: u32,
        scalars: u32,
    },
}

impl std::fmt::Display for PositionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LineOutOfRange { line, lines } => write!(
                formatter,
                "--at line {line} is outside the file: it has {lines} line(s) (lines are 1-based)"
            ),
            Self::ColumnOutOfRange {
                line,
                column,
                scalars,
            } => write!(
                formatter,
                "--at column {column} is outside line {line}: it has {scalars} Unicode scalar(s), \
                 so the last valid column is {} (columns are 1-based scalar positions)",
                scalars.saturating_add(1)
            ),
        }
    }
}

/// One file's text together with its line index.
#[derive(Clone, Debug)]
pub(crate) struct TextCoordinates {
    text: Arc<str>,
    lines: LineIndex,
}

impl TextCoordinates {
    pub(crate) fn new(text: impl Into<Arc<str>>) -> Self {
        let text = text.into();
        let lines = LineIndex::new(&text);
        Self { text, lines }
    }

    #[cfg(test)]
    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    /// Validate a CLI position and return its UTF-8 byte offset.
    pub(crate) fn byte_offset(&self, at: ScalarPosition) -> Result<usize, PositionError> {
        let lines = self.lines.line_count();
        if at.line == 0 || at.line > lines {
            return Err(PositionError::LineOutOfRange {
                line: at.line,
                lines,
            });
        }
        let line = at.line - 1;
        let text = self.lines.line_text(&self.text, line).unwrap_or_default();
        let scalars = text.chars().count() as u32;
        if at.column == 0 || at.column > scalars.saturating_add(1) {
            return Err(PositionError::ColumnOutOfRange {
                line: at.line,
                column: at.column,
                scalars,
            });
        }
        let start = self
            .lines
            .line_start(line)
            .map(u32::from)
            .unwrap_or_default() as usize;
        let prefix = text
            .char_indices()
            .take(at.column.saturating_sub(1) as usize)
            .last()
            .map(|(index, ch)| index + ch.len_utf8())
            .unwrap_or(0);
        Ok(start + prefix)
    }

    /// The byte offset of a wire position, or `None` when the position names
    /// no scalar boundary.
    ///
    /// A plan must never clamp: a wire column inside a surrogate pair or past
    /// the line's end means the edit was computed against different text, so
    /// it is reported as stale rather than reinterpreted.
    pub(crate) fn wire_byte_offset(
        &self,
        position: WirePosition,
        encoding: WireEncoding,
    ) -> Option<usize> {
        let line_count = self.lines.line_count();
        if position.line >= line_count {
            return None;
        }
        let text = self.lines.line_text(&self.text, position.line)?;
        let start = self
            .lines
            .line_start(position.line)
            .map(u32::from)
            .unwrap_or_default() as usize;
        let mut units = 0u32;
        for (index, ch) in text.char_indices() {
            if units == position.character {
                return Some(start + index);
            }
            units = units.checked_add(encoding.units(ch))?;
            if units > position.character {
                return None;
            }
        }
        (units == position.character).then_some(start + text.len())
    }

    /// The protocol's 0-based position for a byte offset.
    pub(crate) fn wire_position(&self, offset: usize, encoding: WireEncoding) -> WirePosition {
        let line = self.lines.line_of(arkts_lsp::text::TextPosition::new(
            u32::try_from(offset).unwrap_or(u32::MAX),
        ));
        let start = self
            .lines
            .line_start(line)
            .map(u32::from)
            .unwrap_or_default() as usize;
        let prefix = self.text.get(start..offset).unwrap_or_default();
        WirePosition {
            line,
            character: prefix.chars().map(|ch| encoding.units(ch)).sum(),
        }
    }

    /// The CLI scalar range for a wire range.
    pub(crate) fn scalar_range(&self, range: WireRange, encoding: WireEncoding) -> ScalarRange {
        ScalarRange {
            start: self.scalar_position(range.start, encoding),
            end: self.scalar_position(range.end, encoding),
        }
    }

    /// The CLI scalar position for a wire position.
    ///
    /// A wire column inside a multi-unit scalar clamps to that scalar's start;
    /// a column past the line clamps to the line end.
    pub(crate) fn scalar_position(
        &self,
        position: WirePosition,
        encoding: WireEncoding,
    ) -> ScalarPosition {
        let line = position.line;
        let text = self.lines.line_text(&self.text, line).unwrap_or_default();
        let mut units = 0u32;
        let mut scalars = 0u32;
        for ch in text.chars() {
            let width = encoding.units(ch);
            if units + width > position.character {
                break;
            }
            units += width;
            scalars += 1;
        }
        ScalarPosition {
            line: line.saturating_add(1),
            column: scalars.saturating_add(1),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(line: u32, column: u32) -> ScalarPosition {
        ScalarPosition { line, column }
    }

    #[test]
    fn crlf_and_unicode_scalars_map_to_the_expected_byte_offsets() {
        // Line 1: "const 😀x = 1;" — the emoji is one scalar, four UTF-8 bytes.
        let text = TextCoordinates::new("const 😀x = 1;\r\nconst y = x;\r\n");
        let line1 = text.byte_offset(at(1, 1)).unwrap();
        assert_eq!(line1, 0);
        let after_emoji = text.byte_offset(at(1, 8)).unwrap();
        assert_eq!(&text.text()[after_emoji..after_emoji + 1], "x");
        // Column 1 + scalars is the end-of-line caret, before `\r`.
        let end = text.byte_offset(at(1, 14)).unwrap();
        assert_eq!(&text.text()[end..end + 2], "\r\n");
        assert_eq!(text.byte_offset(at(2, 1)).unwrap(), 18);
    }

    #[test]
    fn out_of_range_lines_and_columns_are_rejected() {
        let text = TextCoordinates::new("a\nbc");
        assert_eq!(
            text.byte_offset(at(0, 1)).unwrap_err(),
            PositionError::LineOutOfRange { line: 0, lines: 2 }
        );
        assert_eq!(
            text.byte_offset(at(3, 1)).unwrap_err(),
            PositionError::LineOutOfRange { line: 3, lines: 2 }
        );
        assert_eq!(
            text.byte_offset(at(2, 4)).unwrap_err(),
            PositionError::ColumnOutOfRange {
                line: 2,
                column: 4,
                scalars: 2
            }
        );
        assert!(text.byte_offset(at(2, 3)).is_ok());
    }

    #[test]
    fn wire_columns_follow_the_negotiated_encoding() {
        let text = TextCoordinates::new("const 😀x = 1;");
        // The `x` is at scalar column 8; its byte offset is 10.
        let offset = text.byte_offset(at(1, 8)).unwrap();
        assert_eq!(text.wire_position(offset, WireEncoding::Utf16).character, 8);
        assert_eq!(text.wire_position(offset, WireEncoding::Utf8).character, 10);
        assert_eq!(text.wire_position(offset, WireEncoding::Utf32).character, 7);
    }

    #[test]
    fn scalar_projection_clamps_inside_a_surrogate_pair_and_past_the_line() {
        let text = TextCoordinates::new("a😀b");
        let utf16 = text.wire_position(text.byte_offset(at(1, 2)).unwrap(), WireEncoding::Utf16);
        assert_eq!(utf16.character, 1);
        // Column 2 is the second UTF-16 unit of the surrogate pair; it clamps
        // back to the emoji's scalar start (column 2).
        assert_eq!(
            text.scalar_position(
                WirePosition {
                    line: 0,
                    character: 2
                },
                WireEncoding::Utf16
            ),
            at(1, 2)
        );
        assert_eq!(
            text.scalar_position(
                WirePosition {
                    line: 0,
                    character: 999
                },
                WireEncoding::Utf16
            ),
            at(1, 4)
        );
    }

    #[test]
    fn an_unoffered_encoding_is_refused() {
        assert_eq!(WireEncoding::negotiated(None).unwrap(), WireEncoding::Utf16);
        assert_eq!(
            WireEncoding::negotiated(Some("utf-8")).unwrap(),
            WireEncoding::Utf8
        );
        assert!(WireEncoding::negotiated(Some("utf-7")).is_err());
    }
}
