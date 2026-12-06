//! Literal source coordinates and their protocol encodings.
//!
//! # The two coordinate systems
//!
//! The CLI accepts `--at LINE:COL` as a **1-based line and 1-based Unicode
//! scalar column**. That is the coordinate a human or an editor gutter means:
//! line 1 is the first line, column 1 is the first Unicode scalar of that line,
//! and column `len + 1` is the position after the last scalar (end of line).
//!
//! LSP positions are **0-based lines** whose `character` is an offset in a
//! negotiated encoding (UTF-16 by default, UTF-8/UTF-32 when the client offers
//! them and the server picks one). This module is the single conversion between
//! the two: every caller resolves a [`SourcePosition`] once and records both the
//! original and the protocol position.
//!
//! # Lines
//!
//! Lines are terminated by `\n`, `\r\n` or a lone `\r`. The terminator belongs
//! to no line: the last position on `abc\r\n` is column 4, and the following
//! line starts after the two terminator bytes. A trailing terminator creates a
//! final empty line, so the end of file is always a legal position on the last
//! line (column 1 for an empty file, `len + 1` otherwise).
//!
//! # Invalid positions are refused, not clamped
//!
//! [`LineIndex::resolve`] rejects a line or column outside the text. The plan
//! builder only accepts positions the caller named explicitly, so a rejected
//! position is a caller bug or bad `--at`/`--point` input; it is never silently
//! moved to the nearest legal spot.
//!
//! # Explicit request targets
//!
//! A [`SourcePoint`] binds one coordinate to one file. The CLI accepts either
//! `--file FILE` plus `--at LINE:COL` (a single file) or a self-contained
//! `--point FILE:LINE:COL`; the latter can repeat and name several files. The
//! syntax is parsed here so the same grammar validates CLI input and JSONL plan
//! records.

use std::path::PathBuf;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// The encoding of an LSP `Position.character` offset.
///
/// LSP 3.17 lets the client offer `general.positionEncodings` and the server
/// answer with one of them. The protocol default is UTF-16, which is also what
/// a server that does not answer with `positionEncoding` uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ProtocolEncoding {
    #[serde(rename = "utf-8")]
    Utf8,
    #[serde(rename = "utf-16")]
    Utf16,
    #[serde(rename = "utf-32")]
    Utf32,
}

impl ProtocolEncoding {
    pub const ALL: [ProtocolEncoding; 3] = [
        ProtocolEncoding::Utf8,
        ProtocolEncoding::Utf16,
        ProtocolEncoding::Utf32,
    ];

    /// The LSP spelling of the encoding.
    pub fn as_str(self) -> &'static str {
        match self {
            ProtocolEncoding::Utf8 => "utf-8",
            ProtocolEncoding::Utf16 => "utf-16",
            ProtocolEncoding::Utf32 => "utf-32",
        }
    }

    /// The negotiated encoding, or the protocol default (UTF-16).
    ///
    /// An unknown value is the server's mistake; it is recorded as the default
    /// with [`ProtocolEncodingChoice::unknown`] rather than guessing.
    pub fn from_lsp(value: Option<&str>) -> Option<ProtocolEncoding> {
        match value {
            None | Some("utf-16") => Some(ProtocolEncoding::Utf16),
            Some("utf-8") => Some(ProtocolEncoding::Utf8),
            Some("utf-32") => Some(ProtocolEncoding::Utf32),
            Some(_) => None,
        }
    }

    /// How many encoding units `character` occupies for `scalar`.
    pub fn units(self, scalar: char) -> u32 {
        match self {
            ProtocolEncoding::Utf8 => scalar.len_utf8() as u32,
            ProtocolEncoding::Utf16 => scalar.len_utf16() as u32,
            ProtocolEncoding::Utf32 => 1,
        }
    }
}

impl std::fmt::Display for ProtocolEncoding {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A negotiated position encoding plus where the choice came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtocolEncodingChoice {
    /// The encoding used for every protocol position in the run.
    pub encoding: ProtocolEncoding,
    /// `offered`, `server`, `default`, or `unknown`.
    pub source: String,
    /// The value the server reported verbatim, when it reported one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_value: Option<String>,
}

impl ProtocolEncodingChoice {
    pub fn negotiated(offered: &[ProtocolEncoding], server_value: Option<&str>) -> Self {
        match server_value {
            None => Self {
                encoding: ProtocolEncoding::Utf16,
                source: "default".to_owned(),
                server_value: None,
            },
            Some(value) => match ProtocolEncoding::from_lsp(Some(value)) {
                Some(encoding) if offered.contains(&encoding) => Self {
                    encoding,
                    source: "server".to_owned(),
                    server_value: Some(value.to_owned()),
                },
                // A server that answers with an encoding the client did not
                // offer violates the negotiation contract. Record the value and
                // the default, and let the run report it as a protocol fault.
                Some(_) | None => Self {
                    encoding: ProtocolEncoding::Utf16,
                    source: "unknown".to_owned(),
                    server_value: Some(value.to_owned()),
                },
            },
        }
    }
}

/// A 1-based line and 1-based Unicode scalar column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SourcePosition {
    pub line: u32,
    pub column: u32,
}

impl SourcePosition {
    pub const fn new(line: u32, column: u32) -> Self {
        Self { line, column }
    }
}

impl std::fmt::Display for SourcePosition {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}:{}", self.line, self.column)
    }
}

/// One explicit request coordinate bound to one file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourcePoint {
    /// The file as the caller named it; resolution against the project happens
    /// through the selection owner.
    pub file: PathBuf,
    pub position: SourcePosition,
}

impl SourcePoint {
    pub fn new(file: impl Into<PathBuf>, position: SourcePosition) -> Self {
        Self {
            file: file.into(),
            position,
        }
    }
}

impl std::fmt::Display for SourcePoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}:{}", self.file.display(), self.position)
    }
}

/// Parse the `LINE:COL` grammar used by `--at`.
pub fn parse_source_position(raw: &str) -> std::result::Result<SourcePosition, String> {
    let (line, column) = raw
        .split_once(':')
        .ok_or_else(|| format!("expects LINE:COL, got {raw:?}"))?;
    parse_line_and_column(line, column, raw)
}

/// Parse the `FILE:LINE:COL` grammar used by `--point`.
///
/// The split is from the right so a path may contain `:`; a `FILE` that is
/// empty or a coordinate that is not a positive integer is refused.
pub fn parse_source_point(raw: &str) -> std::result::Result<SourcePoint, String> {
    let mut parts = raw.rsplitn(3, ':');
    let column = parts.next();
    let line = parts.next();
    let file = parts.next();
    let (Some(file), Some(line), Some(column)) = (file, line, column) else {
        return Err(format!("expects FILE:LINE:COL, got {raw:?}"));
    };
    if file.is_empty() {
        return Err(format!(
            "expects a non-empty file before FILE:LINE:COL, got {raw:?}"
        ));
    }
    Ok(SourcePoint::new(
        file,
        parse_line_and_column(line, column, raw)?,
    ))
}

fn parse_line_and_column(
    line: &str,
    column: &str,
    raw: &str,
) -> std::result::Result<SourcePosition, String> {
    let parse = |value: &str, name: &str| {
        value
            .parse::<u32>()
            .ok()
            .filter(|value| *value > 0)
            .ok_or_else(|| {
                format!("{name} must be a positive 1-based integer in {raw:?}, got {value:?}")
            })
    };
    Ok(SourcePosition::new(
        parse(line, "line")?,
        parse(column, "column")?,
    ))
}

/// A 0-based LSP position, `character` counted in [`ProtocolEncoding`] units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ProtocolPosition {
    pub line: u32,
    pub character: u32,
}

/// A resolved source position: the offset it names and the protocol spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedPosition {
    /// The original 1-based scalar coordinate.
    pub source: SourcePosition,
    /// Byte offset in the UTF-8 text.
    pub byte_offset: usize,
    /// The position to put on the wire.
    pub protocol: ProtocolPosition,
    /// The encoding `protocol.character` is counted in.
    pub encoding: ProtocolEncoding,
}

/// One line's byte layout: `start..end` is the content, `next` starts the
/// following line (past the terminator).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Line {
    start: usize,
    end: usize,
    next: usize,
}

/// A pre-split view of one text, used for both directions of conversion.
#[derive(Debug)]
pub struct LineIndex<'a> {
    text: &'a str,
    lines: Vec<Line>,
}

impl<'a> LineIndex<'a> {
    pub fn new(text: &'a str) -> Self {
        let bytes = text.as_bytes();
        let mut lines = Vec::new();
        let mut start = 0;
        let mut index = 0;
        while index < bytes.len() {
            match bytes[index] {
                b'\n' => {
                    lines.push(Line {
                        start,
                        end: index,
                        next: index + 1,
                    });
                    start = index + 1;
                    index += 1;
                }
                b'\r' => {
                    let next = if bytes.get(index + 1) == Some(&b'\n') {
                        index + 2
                    } else {
                        index + 1
                    };
                    lines.push(Line {
                        start,
                        end: index,
                        next,
                    });
                    start = next;
                    index = next;
                }
                _ => index += 1,
            }
        }
        lines.push(Line {
            start,
            end: bytes.len(),
            next: bytes.len(),
        });
        Self { text, lines }
    }

    /// Number of lines. A text always has at least one (possibly empty) line.
    pub fn line_count(&self) -> u32 {
        self.lines.len() as u32
    }

    /// Number of Unicode scalars on the 1-based `line`, or `None`.
    pub fn scalar_len(&self, line: u32) -> Option<u32> {
        let line = self.lines.get(line.checked_sub(1)? as usize)?;
        Some(self.text[line.start..line.end].chars().count() as u32)
    }

    /// Resolve a 1-based scalar position to its byte offset and wire position.
    pub fn resolve(
        &self,
        source: SourcePosition,
        encoding: ProtocolEncoding,
    ) -> Result<ResolvedPosition> {
        let line = self
            .lines
            .get(source.line.checked_sub(1).unwrap_or(u32::MAX) as usize)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "line {} is outside the text (it has {} line(s))",
                    source.line,
                    self.lines.len()
                )
            })?;
        if source.column == 0 {
            bail!("column 0 is not a position; columns are 1-based");
        }
        let content = &self.text[line.start..line.end];
        let scalar_count = content.chars().count() as u32;
        if source.column > scalar_count + 1 {
            bail!(
                "line {} has {} scalar column(s); column {} is outside it",
                source.line,
                scalar_count + 1,
                source.column
            );
        }
        let mut byte_offset = line.start;
        let mut character = 0u32;
        for (index, scalar) in content.chars().enumerate() {
            if index as u32 == source.column - 1 {
                break;
            }
            byte_offset += scalar.len_utf8();
            character += encoding.units(scalar);
        }
        Ok(ResolvedPosition {
            source,
            byte_offset,
            protocol: ProtocolPosition {
                line: source.line - 1,
                character,
            },
            encoding,
        })
    }

    /// The 1-based scalar position of a byte offset.
    ///
    /// The offset must be a UTF-8 char boundary inside the text.
    pub fn source_at(&self, byte_offset: usize) -> Result<SourcePosition> {
        if byte_offset > self.text.len() || !self.text.is_char_boundary(byte_offset) {
            bail!(
                "byte offset {byte_offset} is not a character boundary in {} bytes",
                self.text.len()
            );
        }
        let line_index = self
            .lines
            .partition_point(|line| line.start <= byte_offset)
            .saturating_sub(1);
        let line = &self.lines[line_index];
        // A legal position is on a line's content or exactly at the start of
        // the next line; an offset between `end` and `next` is inside a
        // terminator (`\r`, `\n` or `\r\n`) and names no scalar position.
        if byte_offset > line.end {
            bail!(
                "byte offset {byte_offset} is inside the line terminator that ends line {}",
                line_index + 1
            );
        }
        let column = self.text[line.start..byte_offset].chars().count() as u32 + 1;
        Ok(SourcePosition {
            line: line_index as u32 + 1,
            column,
        })
    }

    /// The protocol position of a byte offset.
    pub fn protocol_at(
        &self,
        byte_offset: usize,
        encoding: ProtocolEncoding,
    ) -> Result<ProtocolPosition> {
        let source = self.source_at(byte_offset)?;
        Ok(self.resolve(source, encoding)?.protocol)
    }

    /// The byte offset named by a protocol position.
    pub fn byte_offset_at(
        &self,
        position: ProtocolPosition,
        encoding: ProtocolEncoding,
    ) -> Result<usize> {
        let line = self.lines.get(position.line as usize).ok_or_else(|| {
            anyhow::anyhow!(
                "line {} is outside the text (it has {} line(s))",
                position.line,
                self.lines.len()
            )
        })?;
        let mut byte_offset = line.start;
        let mut character = 0u32;
        for scalar in self.text[line.start..line.end].chars() {
            if character == position.character {
                return Ok(byte_offset);
            }
            let units = encoding.units(scalar);
            if character.saturating_add(units) > position.character {
                bail!(
                    "character {} is inside a {}-unit scalar on line {}",
                    position.character,
                    units,
                    position.line
                );
            }
            character += units;
            byte_offset += scalar.len_utf8();
        }
        if character == position.character {
            Ok(byte_offset)
        } else {
            bail!(
                "line {} has {} {encoding} unit(s); character {} is outside it",
                position.line,
                character,
                position.character
            )
        }
    }
}

/// Resolve a `--at`-style 1-based position against `text`.
pub fn resolve(
    text: &str,
    source: SourcePosition,
    encoding: ProtocolEncoding,
) -> Result<ResolvedPosition> {
    LineIndex::new(text).resolve(source, encoding)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENCODINGS: [ProtocolEncoding; 3] = ProtocolEncoding::ALL;

    #[test]
    fn empty_text_has_one_empty_line_and_eof_at_one_one() {
        let index = LineIndex::new("");
        assert_eq!(index.line_count(), 1);
        let resolved = index
            .resolve(SourcePosition::new(1, 1), ProtocolEncoding::Utf16)
            .unwrap();
        assert_eq!(resolved.byte_offset, 0);
        assert_eq!(
            resolved.protocol,
            ProtocolPosition {
                line: 0,
                character: 0
            }
        );
        assert!(
            index
                .resolve(SourcePosition::new(1, 2), ProtocolEncoding::Utf16)
                .is_err()
        );
        assert!(
            index
                .resolve(SourcePosition::new(2, 1), ProtocolEncoding::Utf16)
                .is_err()
        );
    }

    #[test]
    fn crlf_terminators_are_not_part_of_the_line() {
        let index = LineIndex::new("abc\r\nde");
        assert_eq!(index.line_count(), 2);
        assert_eq!(index.scalar_len(1), Some(3));
        let end_of_first = index
            .resolve(SourcePosition::new(1, 4), ProtocolEncoding::Utf16)
            .unwrap();
        assert_eq!(end_of_first.byte_offset, 3);
        // Column 5 of the first line would be inside the CRLF terminator.
        assert!(
            index
                .resolve(SourcePosition::new(1, 5), ProtocolEncoding::Utf16)
                .is_err()
        );
        let second = index
            .resolve(SourcePosition::new(2, 1), ProtocolEncoding::Utf16)
            .unwrap();
        assert_eq!(second.byte_offset, 5);
        assert_eq!(index.source_at(5).unwrap(), SourcePosition::new(2, 1));
        assert_eq!(
            index.protocol_at(5, ProtocolEncoding::Utf16).unwrap(),
            ProtocolPosition {
                line: 1,
                character: 0
            }
        );
    }

    #[test]
    fn a_lone_cr_terminates_a_line_and_a_trailing_newline_adds_an_empty_line() {
        let index = LineIndex::new("a\rb\n");
        assert_eq!(index.line_count(), 3);
        assert_eq!(
            index
                .resolve(SourcePosition::new(2, 1), ProtocolEncoding::Utf16)
                .unwrap()
                .byte_offset,
            2
        );
        assert_eq!(
            index
                .resolve(SourcePosition::new(3, 1), ProtocolEncoding::Utf16)
                .unwrap()
                .byte_offset,
            4
        );
        assert_eq!(index.scalar_len(3), Some(0));
    }

    #[test]
    fn utf16_utf8_and_utf32_count_different_units_for_astral_scalars() {
        let text = "a😀b\n";
        let index = LineIndex::new(text);
        // Byte offsets: a=0, emoji starts at 1 (4 bytes), b at 5, EOL at 6.
        let after_emoji = SourcePosition::new(1, 3);
        assert_eq!(
            index
                .resolve(after_emoji, ProtocolEncoding::Utf8)
                .unwrap()
                .protocol,
            ProtocolPosition {
                line: 0,
                character: 5
            }
        );
        assert_eq!(
            index
                .resolve(after_emoji, ProtocolEncoding::Utf16)
                .unwrap()
                .protocol,
            ProtocolPosition {
                line: 0,
                character: 3
            }
        );
        assert_eq!(
            index
                .resolve(after_emoji, ProtocolEncoding::Utf32)
                .unwrap()
                .protocol,
            ProtocolPosition {
                line: 0,
                character: 2
            }
        );
        // The emoji is one scalar column but two UTF-16 units: column 2 is the
        // emoji's own start, never the middle of a surrogate pair.
        assert_eq!(
            index
                .resolve(SourcePosition::new(1, 2), ProtocolEncoding::Utf16)
                .unwrap()
                .protocol,
            ProtocolPosition {
                line: 0,
                character: 1
            }
        );
        assert_eq!(
            index
                .resolve(SourcePosition::new(1, 2), ProtocolEncoding::Utf16)
                .unwrap()
                .byte_offset,
            1
        );
        assert_eq!(
            index
                .resolve(SourcePosition::new(1, 1), ProtocolEncoding::Utf16)
                .unwrap()
                .byte_offset,
            0
        );
        assert_eq!(
            index
                .resolve(SourcePosition::new(1, 2), ProtocolEncoding::Utf16)
                .unwrap()
                .byte_offset,
            1
        );
    }

    #[test]
    fn every_explicit_coordinate_round_trips_in_every_encoding() {
        for text in [
            "",
            "abc",
            "a😀b\nimport { x } from './y';",
            "😀😀\n😀b\r\n",
            "\n",
            "\r\n",
            "tab\there\n",
        ] {
            let index = LineIndex::new(text);
            let mut positions = vec![SourcePosition::new(1, 1)];
            for line in 1..=index.line_count() {
                let length = index.scalar_len(line).unwrap();
                for column in 1..=length + 1 {
                    positions.push(SourcePosition::new(line, column));
                }
            }
            for encoding in ENCODINGS {
                for position in &positions {
                    let resolved = index.resolve(*position, encoding).unwrap();
                    assert_eq!(
                        index.source_at(resolved.byte_offset).unwrap(),
                        *position,
                        "{text:?} {position} {encoding}"
                    );
                    assert_eq!(
                        index.protocol_at(resolved.byte_offset, encoding).unwrap(),
                        resolved.protocol,
                        "{text:?} {position} {encoding}"
                    );
                    assert_eq!(
                        index.byte_offset_at(resolved.protocol, encoding).unwrap(),
                        resolved.byte_offset,
                        "{text:?} {position} {encoding}"
                    );
                    assert!(text.is_char_boundary(resolved.byte_offset));
                }
            }
        }
    }

    #[test]
    fn invalid_columns_are_rejected_not_clamped() {
        let index = LineIndex::new("abc\n");
        assert!(
            index
                .resolve(SourcePosition::new(1, 0), ProtocolEncoding::Utf16)
                .is_err()
        );
        assert!(
            index
                .resolve(SourcePosition::new(1, 5), ProtocolEncoding::Utf16)
                .is_err()
        );
        assert!(
            index
                .resolve(SourcePosition::new(3, 1), ProtocolEncoding::Utf16)
                .is_err()
        );
        assert!(index.source_at(1).is_ok());
        // The end-of-line boundary is the byte before the terminator; a byte
        // between `\r` and `\n` is not a scalar boundary and has no position.
        let crlf = LineIndex::new("abc\r\n");
        assert_eq!(crlf.source_at(3).unwrap(), SourcePosition::new(1, 4));
        assert!(
            crlf.source_at(4).is_err(),
            "between CR and LF is not a boundary"
        );
        assert_eq!(crlf.source_at(5).unwrap(), SourcePosition::new(2, 1));
    }

    #[test]
    fn position_and_point_grammar_is_strict_and_points_may_name_a_file_with_colons() {
        assert_eq!(
            parse_source_position("18:26").unwrap(),
            SourcePosition::new(18, 26)
        );
        for raw in ["18", "0:1", "1:0", "a:1", "-1:2", "1:2:3"] {
            assert!(parse_source_position(raw).is_err(), "{raw} was accepted");
        }
        assert_eq!(
            parse_source_point("entry/Index.ets:18:26").unwrap(),
            SourcePoint::new("entry/Index.ets", SourcePosition::new(18, 26))
        );
        assert_eq!(
            parse_source_point("dir:name/Index.ets:1:2").unwrap().file,
            PathBuf::from("dir:name/Index.ets"),
            "the path side is split from the right"
        );
        assert_eq!(
            parse_source_point("C:\\project\\a.ets:2:3").unwrap(),
            SourcePoint::new("C:\\project\\a.ets", SourcePosition::new(2, 3))
        );
        for raw in [":1:2", "a.ets:1", "a.ets:0:1", "a.ets:1:0", "a.ets:x:1"] {
            assert!(parse_source_point(raw).is_err(), "{raw} was accepted");
        }
    }

    #[test]
    fn encoding_negotiation_records_the_source_and_rejects_unoffered_values() {
        let offered = ProtocolEncoding::ALL;
        let server = ProtocolEncodingChoice::negotiated(&offered, Some("utf-8"));
        assert_eq!(server.encoding, ProtocolEncoding::Utf8);
        assert_eq!(server.source, "server");
        let absent = ProtocolEncodingChoice::negotiated(&offered, None);
        assert_eq!(absent.encoding, ProtocolEncoding::Utf16);
        assert_eq!(absent.source, "default");
        let unknown = ProtocolEncodingChoice::negotiated(&offered, Some("utf-7"));
        assert_eq!(unknown.encoding, ProtocolEncoding::Utf16);
        assert_eq!(unknown.source, "unknown");
        let unoffered =
            ProtocolEncodingChoice::negotiated(&[ProtocolEncoding::Utf16], Some("utf-8"));
        assert_eq!(unoffered.encoding, ProtocolEncoding::Utf16);
        assert_eq!(unoffered.source, "unknown");
    }
}
