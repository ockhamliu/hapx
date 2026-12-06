//! Mapping between byte offsets and UTF-16 LSP positions.
//!
//! LSP positions are `(line, character)` where `character` counts UTF-16
//! code units from the start of the line. All conversion happens here so the
//! rest of the crate can work with byte offsets.

use crate::text::TextPosition;
use text_size::TextSize;

/// Maps byte offsets to `(line, utf16 column)` pairs in O(log n).
///
/// A line is terminated by `\n`; a preceding `\r` is not part of the line text
/// returned by [`LineIndex::line_text`].
///
/// # The `u32` offset model and the input size cap
///
/// A line start is a [`TextSize`], so the index is exact only for text whose
/// byte length fits a `u32`. The boundaries that keep every text there: the
/// loader seam refuses a file past
/// [`MAX_INPUT_FILE_BYTES`](crate::base_db::MAX_INPUT_FILE_BYTES) (64 MiB)
/// before reading it and re-checks what a provider returned; the notification
/// boundary refuses a `didOpen` text past the same cap; and the edit path
/// bounds **every text a change touches**, including the text a batch's changes
/// pass through, which a result-only check misses.
///
/// The cap is not re-checked here. For a caller that builds an index over text
/// past `u32::MAX` bytes anyway, the primitives saturate at `u32::MAX` and the
/// accessors an edit uses refuse what the model cannot name:
/// [`LineIndex::line_text`]/[`LineIndex::line_bounds`] answer `None`, and
/// [`LineIndex::offset_exact`] refuses such a position instead of saturating
/// it. Queries degrade, exactly where an edit names a byte it is exact, and
/// never a wrapped offset, a wrong slice or a panic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineIndex {
    /// Byte offset of the first character of each line (line 0 starts at 0).
    line_starts: Vec<TextSize>,
}

impl LineIndex {
    /// Build the index for `text`; lines split on `\n`.
    ///
    /// Starts are pushed by [`push_line_start`], the one place a start is
    /// computed, so the arithmetic saturates at `u32::MAX` instead of
    /// overflowing. [`Document::apply_changes`] refuses a document past the cap
    /// before any position is resolved, so an index over such a text is
    /// discarded unread.
    ///
    /// [`Document::apply_changes`]: crate::text::Document::apply_changes
    pub fn new(text: &str) -> LineIndex {
        let mut line_starts = Vec::with_capacity(text.len() / 16 + 1);
        line_starts.push(TextSize::new(0));
        for (i, b) in text.bytes().enumerate() {
            if b == b'\n' {
                push_line_start(&mut line_starts, i);
            }
        }
        LineIndex { line_starts }
    }

    pub fn line_count(&self) -> u32 {
        // At most one line per byte, so a capped text has at most `2^26` lines
        // and the count fits by the same argument as the offsets. The
        // saturated case needs 16 GiB of line starts before this could wrap;
        // it saturates at the model's maximum rather than wrapping there.
        u32::try_from(self.line_starts.len()).unwrap_or(u32::MAX)
    }

    /// Byte offset of the first character of `line` (0-based count of lines).
    pub fn line_start(&self, line: u32) -> Option<TextPosition> {
        self.line_starts.get(line as usize).copied()
    }

    /// Line (0-based) containing `offset`; clamps to the last line.
    pub fn line_of(&self, offset: TextSize) -> u32 {
        match self.line_starts.binary_search(&offset) {
            Ok(line) => line as u32,
            Err(next) => next.saturating_sub(1) as u32,
        }
    }

    /// The `[start, end)` byte bounds of `line`'s **text** in `text`, terminator
    /// excluded, when this index can vouch for them.
    ///
    /// Vouching means both bounds are character boundaries of `text` at or
    /// before its end, and neither is the saturated stand-in: `u32::MAX` is both
    /// a real offset and what a start past the model saturates to, so a declared
    /// bound of `u32::MAX` need not be the line's real end and `None` is the
    /// honest answer. `None` is shared by every unanswerable case (line past the
    /// last, bound past the text, non-boundary, saturated bound), so
    /// [`line_text`](Self::line_text) and [`offset_exact`](Self::offset_exact)
    /// agree about a line's extent.
    fn line_bounds(&self, text: &str, line: u32) -> Option<(usize, usize)> {
        let start = u32::from(self.line_start(line)?) as usize;
        let mut end = match self.line_start(line + 1) {
            Some(next) => {
                let next = u32::from(next) as usize;
                if next == u32::MAX as usize && text.len() > u32::MAX as usize {
                    return None;
                }
                next
            }
            None => text.len(),
        };
        if start > end || end > text.len() {
            return None;
        }
        if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            return None;
        }
        let bytes = text.as_bytes();
        if end > start && bytes[end - 1] == b'\n' {
            end -= 1;
            if end > start && bytes[end - 1] == b'\r' {
                end -= 1;
            }
        }
        Some((start, end))
    }

    /// The text of `line` without its terminator (`\r\n` strips the `\r` too),
    /// or `None` for a line this index cannot vouch for (see
    /// [`line_bounds`](Self::line_bounds)).
    pub fn line_text<'a>(&self, text: &'a str, line: u32) -> Option<&'a str> {
        let (start, end) = self.line_bounds(text, line)?;
        text.get(start..end)
    }

    /// LSP position (0-based line, UTF-16 code-unit column) for a byte
    /// offset. `offset` is clamped into `[0, len]`.
    pub fn position(&self, text: &str, offset: TextSize) -> lsp_types::Position {
        // Saturates at `u32::MAX` rather than wrapping: exact for capped text,
        // and past `u32::MAX` bytes the answer describes the first 4 GiB.
        let mut offset = u32::from(offset).min(u32_len(text.len())) as usize;
        while offset > 0 && !text.is_char_boundary(offset) {
            offset -= 1;
        }
        let line = self.line_of(TextSize::new(offset as u32));
        // The clamp (and the `get` below) is for the saturated case, where the
        // index's start can be past the text.
        let line_start = (u32::from(self.line_start(line).unwrap()) as usize).min(offset);
        let mut character = 0u32;
        if let Some(prefix) = text.get(line_start..offset) {
            for ch in prefix.chars() {
                character += ch.len_utf16() as u32;
            }
        }
        lsp_types::Position { line, character }
    }

    /// Byte offset for an LSP position, clamping: an out-of-range line clamps to
    /// the last line, a `character` past the end of its line clamps to the
    /// line's end, and a `character` inside a UTF-16 surrogate pair clamps to the
    /// start of that code point.
    ///
    /// A query wants an answer even for a position past the end of the text, so
    /// it clamps. An **edit** must not: it asks
    /// [`offset_exact`](Self::offset_exact), which applies only the one clamp
    /// LSP 3.17 defines for a `character` past its line's length (and reports
    /// it) and refuses every other position.
    pub fn offset(&self, text: &str, position: lsp_types::Position) -> TextSize {
        let line = position.line.min(self.line_count().saturating_sub(1));
        // The clamps keep the walk in range for a saturated index, which then
        // answers the text's end instead of slicing past it.
        let line_start = (u32::from(self.line_start(line).unwrap()) as usize).min(text.len());
        let line_end = self
            .line_start(line + 1)
            .map(u32::from)
            .map(|p| p as usize)
            .unwrap_or(text.len())
            .min(text.len());
        let mut byte = line_start;
        let mut utf16 = 0u32;
        if let Some(line_text) = text.get(line_start..line_end) {
            for (i, ch) in line_text.char_indices() {
                let len = ch.len_utf16() as u32;
                if utf16 + len > position.character {
                    break;
                }
                utf16 += len;
                byte = line_start + i + ch.len_utf8();
            }
        }
        // `byte <= line_end <= text.len()`; `u32_len` saturates at
        // `u32::MAX` for text the cap does not cover, so the conversion is
        // exact for every text a route delivers (module docs).
        TextSize::new(u32_len(byte))
    }

    /// Byte offset for an LSP position, or `None` when the text does not
    /// **contain** that position — or contains it at an offset the model cannot
    /// express (past `u32::MAX`; module docs).
    ///
    /// "Contains" is exact with one exception: the line must exist, the
    /// `character` must be a UTF-16 code-unit offset inside it or at its end
    /// (a `character` past the end is LSP 3.17's clamp, resolved to the line's
    /// text end and reported as [`PositionResolution::Clamped`]), and a position
    /// inside a surrogate pair is refused.
    ///
    /// Every `Some` is a character boundary of `text` at or before its end, so
    /// it is usable as a slice bound. This is the **edit** accessor: a change
    /// applied at a guessed position writes a document neither side sent.
    pub(crate) fn offset_exact(
        &self,
        text: &str,
        position: lsp_types::Position,
    ) -> Option<PositionResolution> {
        let (line_start, line_end) = self.line_bounds(text, position.line)?;
        let line = text.get(line_start..line_end)?;
        let mut byte = line_start;
        let mut utf16 = 0u32;
        for (i, ch) in line.char_indices() {
            if utf16 == position.character {
                return exact_offset(line_start + i).map(PositionResolution::Exact);
            }
            let len = ch.len_utf16() as u32;
            if utf16 + len > position.character {
                // The position names a UTF-16 code unit inside this code
                // point's surrogate pair: no byte offset is that position.
                return None;
            }
            utf16 += len;
            byte = line_start + i + ch.len_utf8();
        }
        // The walk consumed the whole line, so `utf16` is the line's length in
        // UTF-16 units and `byte` the byte its text ends at (before the
        // newline) — the byte `character == line_length` resolves to.
        if utf16 == position.character {
            exact_offset(byte).map(PositionResolution::Exact)
        } else {
            // `utf16 < position.character` here: the loop returns above for a
            // character inside the line, and the mid-pair arm for one inside a
            // pair, so this is exactly `character > line_length` — the shape
            // LSP 3.17 defines as "defaults back to the line length".
            exact_offset(byte).map(|offset| PositionResolution::Clamped {
                offset,
                line_length: utf16,
            })
        }
    }
}

/// How an **edit** position resolves: exactly, by the one clamp LSP 3.17
/// defines, or not at all ([`LineIndex::offset_exact`] answers `None`).
///
/// The clamp is the specification's rule for `Position.character`: *"If the
/// character value is greater than the line length it defaults back to the line
/// length."* The accessor clamps that shape and **says** it clamped, because the
/// resolved byte alone cannot tell a caller that the client's position was not
/// the byte it named.
///
/// Everything else is `None`: a `line` past the last (unspecified, and the shape
/// that proves the two texts differ), a `character` inside a surrogate pair
/// (also unspecified), and a bound the `u32` model cannot name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PositionResolution {
    /// The text contains the position: this byte is where it points.
    Exact(TextSize),
    /// The `character` is past the end of a line the text has: the offset is the
    /// line's text end (before the terminator), and `line_length` is that length
    /// in UTF-16 code units, for the caller to report.
    Clamped { offset: TextSize, line_length: u32 },
}

impl PositionResolution {
    /// The byte offset the position resolved to, exact or clamped.
    pub(crate) fn offset(self) -> TextSize {
        match self {
            PositionResolution::Exact(offset) | PositionResolution::Clamped { offset, .. } => {
                offset
            }
        }
    }
}

/// A byte offset as a [`TextSize`], or `None` when it is past `u32::MAX`.
///
/// Saturating here would answer `u32::MAX` for a position past the model's
/// maximum, which need not be a character boundary; `None` says the model cannot
/// name it. The query accessor keeps the saturating [`u32_len`].
fn exact_offset(byte: usize) -> Option<TextSize> {
    u32::try_from(byte).ok().map(TextSize::new)
}

/// Push the line start a `\n` at byte `newline_offset` begins: `offset + 1`
/// through [`line_start_after`], which saturates rather than overflowing.
fn push_line_start(starts: &mut Vec<TextSize>, newline_offset: usize) {
    starts.push(line_start_after(newline_offset));
}

/// The line start after a `\n` at byte `offset`: `offset + 1`, saturating at
/// `u32::MAX` instead of overflowing.
///
/// Unreachable for text within the cap (`offset < text.len() <=
/// MAX_INPUT_FILE_BYTES < u32::MAX`); without it a `\n` at `2^32 - 1` panics a
/// debug build and wraps to `0` in release, and every later start is wrong.
fn line_start_after(offset: usize) -> TextSize {
    TextSize::new(offset.saturating_add(1).min(u32::MAX as usize) as u32)
}

/// `len` as a `u32` offset bound, saturating at `u32::MAX` instead of wrapping:
/// exact for capped text, and the model's maximum for text past it — an
/// in-range bound rather than a wrapped one.
fn u32_len(len: usize) -> u32 {
    len.min(u32::MAX as usize) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An LSP position, spelled short: these tests are about the mapping, not
    /// about the protocol type's fields.
    fn position(line: u32, character: u32) -> lsp_types::Position {
        lsp_types::Position { line, character }
    }

    #[test]
    fn lines_splits_on_newline() {
        let text = "ab\ncd\n\n";
        let index = LineIndex::new(text);
        assert_eq!(index.line_count(), 4);
        assert_eq!(index.line_start(0), Some(TextSize::new(0)));
        assert_eq!(index.line_start(1), Some(TextSize::new(3)));
        assert_eq!(index.line_start(2), Some(TextSize::new(6)));
        assert_eq!(index.line_start(3), Some(TextSize::new(7)));
        assert_eq!(index.line_start(4), None);
    }

    #[test]
    fn line_of_offsets() {
        let text = "ab\ncd\n\nef";
        let index = LineIndex::new(text);
        assert_eq!(index.line_of(TextSize::new(0)), 0);
        assert_eq!(index.line_of(TextSize::new(2)), 0);
        assert_eq!(index.line_of(TextSize::new(3)), 1);
        assert_eq!(index.line_of(TextSize::new(6)), 2);
        assert_eq!(index.line_of(TextSize::new(7)), 3);
    }

    #[test]
    fn line_text_strips_newline_and_crlf() {
        let text = "ab\r\ncd\n\n";
        let index = LineIndex::new(text);
        assert_eq!(index.line_text(text, 0), Some("ab"));
        assert_eq!(index.line_text(text, 1), Some("cd"));
        assert_eq!(index.line_text(text, 2), Some(""));
        assert_eq!(index.line_text(text, 3), Some(""));
        assert_eq!(index.line_text(text, 4), None);
    }

    #[test]
    fn utf16_position_counts_code_units() {
        // '😀' is one astral char = 2 UTF-16 units.
        let text = "a😀b\nxy";
        let index = LineIndex::new(text);
        let p = index.position(text, TextSize::new(5)); // after a😀
        assert_eq!(p.line, 0);
        assert_eq!(p.character, 3);
        assert_eq!(index.position(text, TextSize::new(0)).character, 0);
        let start_line1 = TextSize::new(7); // "xy" begins after "a😀b\n".
        assert_eq!(index.position(text, start_line1).line, 1);
        assert_eq!(index.position(text, start_line1).character, 0);
    }

    #[test]
    fn offsets_detect_surrogate_pair_boundaries() {
        let text = "a😀b";
        let index = LineIndex::new(text);
        // character 2 points into the middle of the surrogate pair -> clamp back.
        let offset = index.offset(
            text,
            lsp_types::Position {
                line: 0,
                character: 2,
            },
        );
        assert_eq!(u32::from(offset), 1); // start of '😀'
    }

    /// The two `u32` conversions saturate at the boundary the module docs
    /// describe: a `\n` at byte `2^32 - 1` is an in-range saturated start rather
    /// than a debug panic or a release wrap.
    ///
    /// A real 4 GiB text is not a hermetic fixture; the arithmetic is the whole
    /// of what this boundary can get wrong and is pinned here.
    #[test]
    fn the_u32_conversions_saturate_at_the_boundary() {
        assert_eq!(u32_len(0), 0);
        assert_eq!(u32_len(3), 3);
        assert_eq!(u32_len(u32::MAX as usize), u32::MAX);
        assert_eq!(u32_len(u32::MAX as usize + 1), u32::MAX);
        assert_eq!(u32_len(usize::MAX), u32::MAX);

        assert_eq!(u32::from(line_start_after(4)), 5);
        // The measured panic site: a newline at byte `2^32 - 1`.
        assert_eq!(u32::from(line_start_after(u32::MAX as usize - 1)), u32::MAX);
        assert_eq!(u32::from(line_start_after(u32::MAX as usize)), u32::MAX);
        assert_eq!(u32::from(line_start_after(usize::MAX)), u32::MAX);
    }

    /// The index a text past `u32::MAX` bytes builds, driven through the same
    /// [`push_line_start`] [`LineIndex::new`] calls, so the two boundary inputs
    /// are pinned without the allocation: a `\n` at `2^32 - 1` and one past
    /// 4 GiB. Both saturate at `u32::MAX` instead of wrapping to `0` (a panic, or
    /// a wrong 1000-byte line).
    #[test]
    fn a_newline_past_the_u32_boundary_saturates_instead_of_wrapping() {
        let mut starts = vec![TextSize::new(0)];
        // A `\n` at byte `2^32 - 1`.
        push_line_start(&mut starts, u32::MAX as usize);
        // A `\n` past 4 GiB: a wrapped start would make the line look 1000
        // bytes long.
        push_line_start(&mut starts, u32::MAX as usize + 999);
        let index = LineIndex {
            line_starts: starts,
        };
        assert_eq!(index.line_count(), 3);
        assert_eq!(
            index.line_start(1),
            Some(TextSize::new(u32::MAX)),
            "the `+ 1` saturates instead of wrapping to 0"
        );
        assert_eq!(
            index.line_start(2),
            Some(TextSize::new(u32::MAX)),
            "a start past 4 GiB saturates instead of truncating to 1000"
        );
        assert!(
            index.line_of(TextSize::new(u32::MAX)) > 0,
            "an offset at the model's maximum is not answered as line 0"
        );
    }

    /// A saturated index answers in range instead of panicking, constructed by
    /// hand because reaching it through [`LineIndex::new`] needs a 4 GiB text.
    /// Line 0's own start is fine, but the index says line 1 starts at
    /// `u32::MAX`, which the text never reaches: the index cannot say where line
    /// 0 ends, so `None` is the answer ([`LineIndex::line_bounds`]).
    #[test]
    fn a_saturated_index_answers_in_range_instead_of_panicking() {
        let index = LineIndex {
            line_starts: vec![TextSize::new(0), TextSize::new(u32::MAX)],
        };
        let text = "ab\ncd";
        assert_eq!(index.line_of(TextSize::new(1)), 0);
        assert_eq!(
            index.line_text(text, 0),
            None,
            "the index's declared end of line 0 is past the text: it cannot say where \
             line 0 ends, and the answer used to be the whole text as `line 0`"
        );
        assert_eq!(
            index.line_text(text, 1),
            None,
            "the text cannot honour the saturated start"
        );
        assert_eq!(index.position(text, TextSize::new(2)).line, 0);
        assert_eq!(
            index.offset(
                text,
                lsp_types::Position {
                    line: 1,
                    character: 1
                }
            ),
            TextSize::new(5)
        );
        assert_eq!(
            index.offset_exact(
                text,
                lsp_types::Position {
                    line: 1,
                    character: 1
                }
            ),
            None,
            "the exact accessor refuses what the index cannot express"
        );
    }

    /// The one shape the specification defines as a clamp: a `character` greater
    /// than its line's length defaults back to the line length, i.e. the byte
    /// before the terminator. The resolution says it clamped, so the caller can
    /// report it.
    #[test]
    fn offset_exact_clamps_the_character_the_spec_defines_and_says_so() {
        // Line 0 is 12 UTF-16 units, and a client that counts the terminator
        // spells its end as character 13.
        let text = "const x = 1;\nconst x = 2;\n";
        let index = LineIndex::new(text);
        assert_eq!(
            index.offset_exact(text, position(0, 13)),
            Some(PositionResolution::Clamped {
                offset: TextSize::new(12),
                line_length: 12
            }),
            "character 13 on a 12-unit line is the spec's clamp, and it is reported"
        );
        assert_eq!(
            index.offset_exact(text, position(0, 12)),
            Some(PositionResolution::Exact(TextSize::new(12))),
            "the equal spelling resolves to the same byte, exactly"
        );
        // The clamp is the line's *text* end, not the byte after its newline
        // (the query accessor counts the terminator and answers byte 13).
        assert_eq!(u32::from(index.offset(text, position(0, 13))), 13);
        assert_eq!(
            index.offset_exact(text, position(1, 13)),
            Some(PositionResolution::Clamped {
                offset: TextSize::new(25),
                line_length: 12
            }),
            "the last line the text has clamps the same way"
        );
        assert_eq!(
            index.offset_exact(text, position(0, u32::MAX)),
            Some(PositionResolution::Clamped {
                offset: TextSize::new(12),
                line_length: 12
            }),
            "any character past the length defaults back, however far past"
        );
        // An empty line is a line: length 0, so character 1 defaults to its
        // start — which is also its end.
        assert_eq!(
            index.offset_exact(text, position(2, 1)),
            Some(PositionResolution::Clamped {
                offset: TextSize::new(26),
                line_length: 0
            })
        );

        let empty = "";
        let index = LineIndex::new(empty);
        assert_eq!(
            index.offset_exact(empty, position(0, 1)),
            Some(PositionResolution::Clamped {
                offset: TextSize::new(0),
                line_length: 0
            }),
            "the empty document's only line is empty, so character 1 defaults to 0"
        );

        // The length the resolution reports counts UTF-16 code units, not
        // bytes or chars: `a😀b` is 4 units.
        let astral = "a😀b";
        let index = LineIndex::new(astral);
        assert_eq!(
            index.offset_exact(astral, position(0, 5)),
            Some(PositionResolution::Clamped {
                offset: TextSize::new(6),
                line_length: 4
            })
        );
    }

    /// The shapes the specification does not define are still refused, each for
    /// a stated reason: a line the text does not have, a character inside a
    /// surrogate pair, and a position the `u32` model cannot name.
    #[test]
    fn offset_exact_refuses_the_shapes_the_spec_does_not_clamp() {
        let text = "ab\ncd";
        let index = LineIndex::new(text);
        // A line past the last: the texts' line counts differ.
        assert_eq!(index.offset_exact(text, position(2, 0)), None);
        assert_eq!(index.offset_exact(text, position(u32::MAX, u32::MAX)), None);
        // Inside a surrogate pair: no byte is that position.
        let astral = "a😀b";
        let astral_index = LineIndex::new(astral);
        assert_eq!(
            astral_index.offset_exact(astral, position(0, 2)),
            None,
            "character 2 is the pair's second unit, which is not a boundary"
        );
        // The saturated index cannot vouch for a line's extent.
        let saturated = LineIndex {
            line_starts: vec![TextSize::new(0), TextSize::new(u32::MAX)],
        };
        assert_eq!(
            saturated.offset_exact(text, position(1, 1)),
            None,
            "the exact accessor refuses what the index cannot express"
        );
        // The query accessor answers where the exact one refuses: an out-of-range
        // line clamps to the last line's start. Right for a query, wrong for an
        // edit, which is why an edit never applies it.
        assert_eq!(u32::from(index.offset(text, position(2, 0))), 3);
    }

    /// A `character` inside a UTF-16 surrogate pair names no byte offset, so
    /// the exact accessor refuses it; the two units either side of the pair,
    /// and the pair as a whole range, are positions the text has.
    #[test]
    fn offset_exact_refuses_a_position_inside_a_surrogate_pair() {
        let text = "a😀b";
        let index = LineIndex::new(text);
        assert_eq!(
            index.offset_exact(text, position(0, 1)),
            Some(PositionResolution::Exact(TextSize::new(1)))
        );
        assert_eq!(
            index.offset_exact(text, position(0, 2)),
            None,
            "character 2 is the pair's second unit, which is not a boundary"
        );
        assert_eq!(
            index.offset_exact(text, position(0, 3)),
            Some(PositionResolution::Exact(TextSize::new(5)))
        );
        assert_eq!(
            index.offset_exact(text, position(0, 4)),
            Some(PositionResolution::Exact(TextSize::new(6)))
        );
        assert_eq!(
            index.offset_exact(text, position(0, 5)),
            Some(PositionResolution::Clamped {
                offset: TextSize::new(6),
                line_length: 4
            }),
            "past the whole line is the spec's clamp, not a refusal"
        );
    }

    /// An empty document has exactly one position, and a text that ends with a
    /// newline has one on its empty last line.
    #[test]
    fn offset_exact_on_the_empty_and_trailing_newline_shapes() {
        let empty = "";
        let index = LineIndex::new(empty);
        assert_eq!(
            index.offset_exact(empty, position(0, 0)),
            Some(PositionResolution::Exact(TextSize::new(0)))
        );
        assert_eq!(
            index.offset_exact(empty, position(0, 1)),
            Some(PositionResolution::Clamped {
                offset: TextSize::new(0),
                line_length: 0
            })
        );
        assert_eq!(index.offset_exact(empty, position(1, 0)), None);

        let text = "ab\n";
        let index = LineIndex::new(text);
        assert_eq!(
            index.offset_exact(text, position(0, 2)),
            Some(PositionResolution::Exact(TextSize::new(2)))
        );
        assert_eq!(
            index.offset_exact(text, position(1, 0)),
            Some(PositionResolution::Exact(TextSize::new(3)))
        );
        assert_eq!(
            index.offset_exact(text, position(1, 1)),
            Some(PositionResolution::Clamped {
                offset: TextSize::new(3),
                line_length: 0
            })
        );
    }

    #[test]
    fn offset_clamps_out_of_range_lines() {
        let text = "ab";
        let index = LineIndex::new(text);
        let offset = index.offset(
            text,
            lsp_types::Position {
                line: 99,
                character: 99,
            },
        );
        assert_eq!(u32::from(offset), 2);
    }
}
